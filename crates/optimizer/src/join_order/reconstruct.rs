//! Rebuilds the plan with the chosen joins (DuckDB's `QueryGraphManager::Reconstruct` and
//! `GenerateJoins`).

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_common::{Error, Result};
use roastedduck_planner::binding_rewrite::{BindingReplacementGraph, ColumnBindingRewrite};
use roastedduck_planner::operator::{JoinCondition, LogicalComparisonJoin};
use roastedduck_planner::{Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType};

use super::join_model::JoinModel;
use super::join_operator::OperatorType;
use super::plan_enumerator::{JoinPlan, JoinStep};
use super::predicate::{PredicateSource, is_equality};
use super::relation_manager::{RelationManager, node_mut, take_operator};
use super::relation_set::{RelationSets, SetId, SetMap};
use crate::expression_util::flip_comparison;
use crate::relation_statistics::{SemiAntiDomain, estimate_semi_anti_join};

/// A rebuilt part of the join tree (DuckDB's `GenerateJoinRelation`).
struct Joined {
    set: SetId,
    op: LogicalOperator,
    rows: u64,
}

/// The chosen order and what is needed to build it.
pub struct Reconstruction<'a> {
    relations: &'a RelationManager,
    /// Its predicates and joins are taken out as they are used.
    model: JoinModel,
    sets: RelationSets,
    plans: SetMap<JoinPlan>,
    /// The operators of the relations not used yet.
    inputs: Vec<Option<LogicalOperator>>,
    /// Whether each original join has been rebuilt.
    is_rebuilt: Vec<bool>,
}

impl<'a> Reconstruction<'a> {
    pub fn new(
        relations: &'a RelationManager,
        model: JoinModel,
        sets: RelationSets,
        plans: SetMap<JoinPlan>,
    ) -> Self {
        Self {
            is_rebuilt: vec![false; model.operators.len()],
            relations,
            model,
            sets,
            plans,
            inputs: Vec::with_capacity(relations.len()),
        }
    }

    /// Replaces the join tree of `plan`.
    pub fn rebuild(mut self, mut plan: LogicalOperator) -> Result<LogicalOperator> {
        let has_parent = plan.children.len() == 1;
        let old_bindings = if has_parent {
            join_parent(&mut plan).children[0].column_bindings()
        } else {
            Vec::new()
        };
        for path in &self.relations.filter_operators {
            let op = node_mut(&mut plan, path);
            op.expressions
                .retain(|expression| self.relations.filter_relations(expression).is_none());
        }
        for relation in &self.relations.relations {
            self.inputs
                .push(Some(take_operator(node_mut(&mut plan, &relation.path))));
        }
        let all = self.sets.of(0..self.relations.len());
        let joined = self.generate(all)?;
        let must_be_rebuilt = self.model.operators.iter().map(|operator| operator.must_apply);
        if must_be_rebuilt
            .zip(&self.is_rebuilt)
            .any(|(must_apply, &is_rebuilt)| must_apply && !is_rebuilt)
        {
            return Err(Error::internal("Join-order optimizer did not reconstruct a join"));
        }
        let mut join_tree = joined.op;
        for predicate in &mut self.model.predicates {
            if let Some(expression) = predicate.expression.take() {
                join_tree = push_filter(join_tree, expression);
            }
        }
        join_tree.estimated_cardinality = Some(joined.rows);
        if !has_parent {
            return Ok(join_tree);
        }
        let parent = join_parent(&mut plan);
        parent.children[0] = join_tree;
        // The new join tree can emit its columns in another order.
        let replacements = BindingReplacementGraph::default();
        ColumnBindingRewrite::apply_to_child(parent, 0, old_bindings, &replacements, None)?;
        Ok(plan)
    }

    /// Builds the plan of `set`.
    fn generate(&mut self, set: SetId) -> Result<Joined> {
        let plan = self
            .plans
            .get(set)
            .ok_or_else(|| Error::internal("Join Order Optimizer Error: No full plan was created"))?;
        let mut rows = plan.cardinality.rows();
        let Some(step) = plan.step.clone() else {
            let op = self
                .sets
                .first(set)
                .and_then(|relation| self.inputs[relation].take());
            let op = op.ok_or_else(|| Error::internal("join relation used twice"))?;
            return self.place_filters(op, None, set, rows);
        };
        let left = self.generate(step.left)?;
        let right = self.generate(step.right)?;
        let sides = [left.set, right.set];
        let op = match step.operator {
            Some(operator) => {
                rows = self.semi_anti_rows(operator, &left, &right).unwrap_or(rows);
                self.apply_operator(operator, left, right)?
            }
            None => self.apply_predicates(&step, left, right)?,
        };
        self.place_filters(op, Some(sides), set, rows)
    }

    /// Joins two plans by one of the original joins.
    fn apply_operator(&mut self, index: usize, left: Joined, right: Joined) -> Result<LogicalOperator> {
        let operator = &mut self.model.operators[index];
        if operator.operator_type == OperatorType::CrossProduct {
            return Ok(LogicalOperator::cross_product(left.op, right.op));
        }
        if std::mem::replace(&mut self.is_rebuilt[index], true) {
            return Err(Error::internal("A join was reconstructed more than once"));
        }
        for &predicate in &operator.predicates {
            self.model.predicates[predicate].expression = None;
        }
        let mut conditions = std::mem::take(&mut operator.conditions);
        let mut residuals = std::mem::take(&mut operator.residuals);
        if operator.operator_type == OperatorType::Inner {
            let mut oriented = Vec::with_capacity(conditions.len());
            for condition in conditions {
                let sides = [&condition.left, &condition.right]
                    .map(|side| self.sets.of(self.relations.referenced_relations(side)));
                match self.orientation(sides, [left.set, right.set]) {
                    Some(is_inverted) => oriented.push(orient(condition, is_inverted)),
                    None => residuals.push(condition.into_expression()),
                }
            }
            conditions = oriented;
        }
        let join_type = self.model.operators[index].operator_type.join_type();
        let predicate = combine(residuals);
        if conditions.is_empty() && join_type == JoinType::Inner {
            let product = LogicalOperator::cross_product(left.op, right.op);
            return Ok(match predicate {
                Some(predicate) => push_filter(product, predicate),
                None => product,
            });
        }
        if conditions.is_empty() {
            return Err(Error::internal("A join to reconstruct has no conditions"));
        }
        let mut join = LogicalComparisonJoin::new(join_type, LogicalOperatorType::LogicalComparisonJoin);
        join.conditions = conditions;
        join.predicate = predicate;
        Ok(LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join)))
            .with_children(vec![left.op, right.op]))
    }

    /// Joins two plans by the predicates that connect them.
    fn apply_predicates(&mut self, step: &JoinStep, left: Joined, right: Joined) -> Result<LogicalOperator> {
        if step.predicates.is_empty() {
            return Ok(LogicalOperator::cross_product(left.op, right.op));
        }
        let mut join =
            LogicalComparisonJoin::new(JoinType::Inner, LogicalOperatorType::LogicalComparisonJoin);
        for &index in &step.predicates {
            let sides = self.model.predicates[index].sides;
            let is_inverted = sides.and_then(|sides| self.orientation(sides, [left.set, right.set]));
            let expression = self.model.predicates[index].expression.take();
            let (Some(is_inverted), Some(expression)) = (is_inverted, expression) else {
                return Err(Error::internal("Join predicate does not connect its inputs"));
            };
            join.conditions
                .push(orient(into_condition(expression)?, is_inverted));
        }
        Ok(LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join)))
            .with_children(vec![left.op, right.op]))
    }

    /// Whether the sides of a condition are to be exchanged for a join of `inputs`, `None` if
    /// it is not a condition between them.
    fn orientation(&self, sides: [SetId; 2], inputs: [SetId; 2]) -> Option<bool> {
        let fits = |[left, right]: [SetId; 2]| {
            self.sets.contains(inputs[0], left) && self.sets.contains(inputs[1], right)
        };
        if fits(sides) {
            Some(false)
        } else {
            fits([sides[1], sides[0]]).then_some(true)
        }
    }

    /// The rows of a SEMI or ANTI join on keys with known domains
    /// (`EstimateSelectedSemiAntiJoin`). Only this node gets the better estimate; the costs of
    /// the plans were compared without it.
    fn semi_anti_rows(&self, index: usize, left: &Joined, right: &Joined) -> Option<u64> {
        let operator = &self.model.operators[index];
        if !matches!(operator.operator_type, OperatorType::Semi | OperatorType::Anti)
            || (left.set, right.set) != (operator.left_total_set, operator.right_total_set)
        {
            return None;
        }
        let relations = &self.relations.relations;
        let mut domains: Vec<SemiAntiDomain> = Vec::new();
        for &predicate in &operator.predicates {
            let predicate = &self.model.predicates[predicate];
            if !is_equality(predicate.comparison) {
                return None;
            }
            let [preserved, rhs] = predicate
                .key?
                .map(|key| &relations[key.relation].stats.columns[key.column]);
            let domain = SemiAntiDomain {
                total: preserved.total.combine(rhs.total).count,
                rhs_current: rhs.supported_domain()?,
                preserved: preserved.binding,
                rhs: rhs.binding,
            };
            if domain.total == 0 {
                return None;
            }
            let is_known =
                |known: &SemiAntiDomain| (known.preserved, known.rhs) == (domain.preserved, domain.rhs);
            if !domains.iter().any(is_known) {
                domains.push(domain);
            }
        }
        let retention = relations[self.sets.first(right.set)?].stats.row_retention;
        let join_type = operator.operator_type.join_type();
        let estimate = estimate_semi_anti_join(left.rows as f64, right.rows, retention, join_type, &domains);
        estimate.used_domains.then_some(estimate.cardinality as u64)
    }

    /// Puts the unused predicates on the relations of `set` into the join `op` of the two
    /// `inputs`, or into a filter above it.
    fn place_filters(
        &mut self,
        mut op: LogicalOperator,
        inputs: Option<[SetId; 2]>,
        set: SetId,
        rows: u64,
    ) -> Result<Joined> {
        op.estimated_cardinality = Some(rows);
        let is_placed_here = |model: &JoinModel, sets: &RelationSets, index: usize| {
            let predicate = &model.predicates[index];
            predicate.expression.is_some()
                && predicate.source != PredicateSource::RootFilter
                && !predicate.set.is_empty()
                && sets.contains(set, predicate.set)
                && model.applied_with(predicate).is_none()
        };
        let mut filters = Vec::new();
        let mut residuals = Vec::new();
        for index in 0..self.model.predicates.len() {
            if is_placed_here(&self.model, &self.sets, index) {
                let predicate = &mut self.model.predicates[index];
                let Some(expression) = predicate.expression.take() else {
                    continue;
                };
                if predicate.source == PredicateSource::Residual {
                    residuals.push(expression);
                } else {
                    filters.push((expression, predicate.sides));
                }
            }
        }
        if let Some(residual) = combine(residuals) {
            match &mut op.kind {
                LogicalKind::ComparisonJoin(join) if join.join_type == JoinType::Inner => {
                    join.predicate = combine(join.predicate.take().into_iter().chain([residual]).collect());
                }
                _ => op = push_filter(op, residual),
            }
        }
        for (expression, sides) in filters {
            let orientation = inputs
                .zip(sides)
                .and_then(|(inputs, sides)| self.orientation(sides, inputs));
            op = match orientation {
                Some(is_inverted) => add_inner_condition(op, expression, is_inverted)?,
                None => push_filter(op, expression),
            };
        }
        op.estimated_cardinality = Some(rows);
        Ok(Joined { set, op, rows })
    }
}

/// The operator above the first join.
fn join_parent(plan: &mut LogicalOperator) -> &mut LogicalOperator {
    let mut parent = plan;
    while parent.children[0].children.len() == 1 {
        parent = &mut parent.children[0];
    }
    parent
}

/// Adds a comparison to an inner join or cross product, possibly below the filter `op`; a
/// filter above any other join.
fn add_inner_condition(
    mut op: LogicalOperator,
    expression: Expression,
    is_inverted: bool,
) -> Result<LogicalOperator> {
    let join_node = if matches!(op.kind, LogicalKind::Filter { .. }) {
        &mut op.children[0]
    } else {
        &mut op
    };
    match &mut join_node.kind {
        LogicalKind::ComparisonJoin(join) if join.join_type == JoinType::Inner => {
            join.conditions
                .push(orient(into_condition(expression)?, is_inverted));
        }
        LogicalKind::CrossProduct => {
            let mut join =
                LogicalComparisonJoin::new(JoinType::Inner, LogicalOperatorType::LogicalComparisonJoin);
            join.conditions
                .push(orient(into_condition(expression)?, is_inverted));
            let children = std::mem::take(&mut join_node.children);
            *join_node =
                LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join))).with_children(children);
        }
        _ => return Ok(push_filter(op, expression)),
    }
    Ok(op)
}

/// Adds `expression` to the filter on top of `node`, creating one if needed (`PushFilter`).
fn push_filter(node: LogicalOperator, expression: Expression) -> LogicalOperator {
    let mut node = if matches!(node.kind, LogicalKind::Filter { .. }) {
        node
    } else {
        LogicalOperator::new(LogicalKind::Filter {
            projection_map: Vec::new(),
        })
        .with_children(vec![node])
    };
    node.expressions.push(expression);
    node
}

fn combine(mut expressions: Vec<Expression>) -> Option<Expression> {
    if expressions.len() > 1 {
        return Some(Expression::conjunction(
            ExpressionType::ConjunctionAnd,
            expressions,
        ));
    }
    expressions.pop()
}

fn into_condition(expression: Expression) -> Result<JoinCondition> {
    let comparison = expression.expression_type;
    let ExpressionKind::Comparison(sides) = expression.kind else {
        return Err(Error::internal("join condition is not a comparison"));
    };
    Ok(JoinCondition {
        left: sides.left,
        right: sides.right,
        comparison,
    })
}

fn orient(condition: JoinCondition, is_inverted: bool) -> JoinCondition {
    if !is_inverted {
        return condition;
    }
    JoinCondition {
        left: condition.right,
        right: condition.left,
        comparison: flip_comparison(condition.comparison),
    }
}
