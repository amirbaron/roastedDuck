//! The predicates and original joins of a join tree (DuckDB's `ExtractEdges`).
//!
//! Expressions are copied: the plan stays as it is until a new order has been found.

use std::collections::HashMap;

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_common::{Error, Result};
use roastedduck_planner::operator::{JoinCondition, LogicalComparisonJoin, split_predicates};
use roastedduck_planner::{Expression, LogicalKind, LogicalOperator};

use super::join_operator::{JoinOperator, OperatorType};
use super::predicate::{Predicate, PredicateSource};
use super::relation_manager::{RelationManager, node};
use super::relation_set::{RelationSets, SetId};
use crate::expression_util::flip_comparison;

/// What the conditions of one join became.
#[derive(Default)]
struct JoinConditions {
    comparisons: Vec<JoinCondition>,
    residuals: Vec<Expression>,
    predicates: Vec<usize>,
}

/// The predicates and joins below `plan`, the latter bottom-up.
pub fn extract_edges(
    plan: &LogicalOperator,
    relations: &RelationManager,
    sets: &mut RelationSets,
) -> Result<(Vec<Predicate>, Vec<JoinOperator>)> {
    let mut extraction = Extraction {
        relations,
        sets,
        predicates: Vec::new(),
        inner_predicates: HashMap::new(),
        conditions: HashMap::new(),
        operators: Vec::new(),
    };
    for path in &relations.filter_operators {
        extraction.add_conditions(node(plan, path))?;
    }
    extraction.add_operators(plan)?;
    Ok((extraction.predicates, extraction.operators))
}

struct Extraction<'a> {
    relations: &'a RelationManager,
    sets: &'a mut RelationSets,
    predicates: Vec<Predicate>,
    /// Filters and conditions of inner joins, to skip those that occur twice.
    inner_predicates: HashMap<(SetId, ExpressionType), Vec<usize>>,
    /// The conditions of the joins, by the node id of the operator.
    conditions: HashMap<u64, JoinConditions>,
    operators: Vec<JoinOperator>,
}

impl Extraction<'_> {
    fn add_conditions(&mut self, op: &LogicalOperator) -> Result<()> {
        let LogicalKind::ComparisonJoin(join) = &op.kind else {
            self.filter(&op.expressions);
            return Ok(());
        };
        let conditions = match join.join_type {
            JoinType::Inner => self.inner_join(join),
            JoinType::Left | JoinType::Semi | JoinType::Anti => {
                let right = op
                    .children
                    .get(1)
                    .and_then(|child| self.relations.relation_of(child));
                let right = right.ok_or_else(|| Error::internal("right side of a join is not a relation"))?;
                self.other_join(join, right)
            }
            _ => return Err(Error::internal("Unexpected reorderable join type")),
        };
        self.conditions.insert(op.node_id(), conditions);
        Ok(())
    }

    fn filter(&mut self, expressions: &[Expression]) {
        for expression in expressions {
            // Filters on columns of no relation (such as the row number of a LIMIT) stay in the
            // plan.
            let Some(relations) = self.relations.filter_relations(expression) else {
                continue;
            };
            let source = if expression.contains_barrier() {
                PredicateSource::RootFilter
            } else {
                PredicateSource::Filter
            };
            let set = self.sets.of(relations);
            self.add_inner_predicate(expression, source, set);
        }
    }

    /// Every condition of an inner join can be applied on its own.
    fn inner_join(&mut self, join: &LogicalComparisonJoin) -> JoinConditions {
        let mut result = JoinConditions {
            comparisons: join.conditions.clone(),
            residuals: residuals(join),
            predicates: Vec::new(),
        };
        let comparisons = join
            .conditions
            .iter()
            .map(|condition| (condition.clone().into_expression(), PredicateSource::Comparison));
        let residuals = result
            .residuals
            .iter()
            .map(|expression| (expression.clone(), PredicateSource::Residual));
        for (expression, source) in comparisons.chain(residuals) {
            let set = self.sets.of(self.relations.referenced_relations(&expression));
            result
                .predicates
                .extend(self.add_inner_predicate(&expression, source, set));
        }
        result
    }

    /// Adds a filter or a condition of an inner join unless there is an equal one.
    fn add_inner_predicate(
        &mut self,
        expression: &Expression,
        source: PredicateSource,
        set: SetId,
    ) -> Option<usize> {
        let predicates = &mut self.predicates;
        let similar = self
            .inner_predicates
            .entry((set, expression.expression_type))
            .or_default();
        let is_equal = |&index: &usize| {
            let existing: &Predicate = &predicates[index];
            existing
                .expression
                .as_ref()
                .is_some_and(|existing| existing.equals(expression))
        };
        if similar.iter().any(is_equal) {
            return None;
        }
        let index = predicates.len();
        similar.push(index);
        predicates.push(Predicate::new(expression.clone(), source, JoinType::Inner, set));
        Some(index)
    }

    /// The conditions of a LEFT, SEMI or ANTI join belong together. All its predicates have
    /// the relations of all of them, so that it is not applied before these are there.
    fn other_join(&mut self, join: &LogicalComparisonJoin, right: usize) -> JoinConditions {
        let mut result = JoinConditions {
            comparisons: Vec::new(),
            residuals: residuals(join),
            predicates: Vec::new(),
        };
        for condition in &join.conditions {
            let sides = [&condition.left, &condition.right].map(|side| self.is_right_side(side, right));
            let condition = condition.clone();
            match sides {
                [Some(false), Some(true)] => result.comparisons.push(condition),
                [Some(true), Some(false)] => result.comparisons.push(JoinCondition {
                    left: condition.right,
                    right: condition.left,
                    comparison: flip_comparison(condition.comparison),
                }),
                _ => result.residuals.push(condition.into_expression()),
            }
        }
        let referenced = self.referenced_relations(&result);
        let right_set = self.sets.single(right);
        let left_set = self.sets.difference(referenced, right_set);
        let first_predicate = self.predicates.len();
        let comparisons = result
            .comparisons
            .iter()
            .map(|condition| (condition.clone().into_expression(), PredicateSource::Comparison));
        // The cardinality estimation reads the other conditions of a LEFT join from the join.
        let residuals = result
            .residuals
            .iter()
            .filter(|_| join.join_type != JoinType::Left)
            .map(|expression| (expression.clone(), PredicateSource::Residual));
        for (expression, source) in comparisons.chain(residuals) {
            result.predicates.push(self.predicates.len());
            let mut predicate = Predicate::new(expression, source, join.join_type, referenced);
            predicate.sides = Some([left_set, right_set]);
            self.predicates.push(predicate);
        }
        if join.join_type == JoinType::Left {
            self.pin_predicates(first_predicate, right_set, referenced);
        }
        result
    }

    /// The predicates above a LEFT join (the first `count`) that refer to its right side see
    /// the NULLs it adds, so they must not be applied without it (`PinFilterAfterLeftJoin`).
    fn pin_predicates(&mut self, count: usize, nullable: SetId, joined: SetId) {
        let sets = &mut *self.sets;
        for predicate in &mut self.predicates[..count] {
            if sets.intersects(predicate.set, nullable) {
                predicate.set = sets.union(predicate.set, joined);
                if predicate.source == PredicateSource::Filter {
                    predicate.source = PredicateSource::PinnedFilter;
                }
            }
            for side in predicate.sides.iter_mut().flatten() {
                if sets.intersects(*side, nullable) {
                    *side = sets.union(*side, joined);
                }
            }
        }
    }

    /// Whether an expression refers to the right relation only (`true`) or to others only
    /// (`false`).
    fn is_right_side(&self, expression: &Expression, right: usize) -> Option<bool> {
        let relations = self.relations.referenced_relations(expression);
        match (relations.contains(&right), relations.len()) {
            (true, 1) => Some(true),
            (_, 0) | (true, _) => None,
            (false, _) => Some(false),
        }
    }

    fn referenced_relations(&mut self, conditions: &JoinConditions) -> SetId {
        let comparisons = conditions
            .comparisons
            .iter()
            .flat_map(|condition| [&condition.left, &condition.right]);
        let relations: Vec<_> = comparisons
            .chain(&conditions.residuals)
            .flat_map(|expression| self.relations.referenced_relations(expression))
            .collect();
        self.sets.of(relations)
    }

    /// Adds the joins below `op` and returns their relations.
    fn add_operators(&mut self, op: &LogicalOperator) -> Result<SetId> {
        if let Some(relation) = self.relations.relation_of(op) {
            return Ok(self.sets.single(relation));
        }
        let [left, right] = match op.children.as_slice() {
            [child] => return self.add_operators(child),
            [left, right] => [left, right],
            _ => return Err(Error::internal("Could not map operator into the join-order tree")),
        };
        let first = self.operators.len();
        let inputs = [self.add_operators(left)?, self.add_operators(right)?];
        let operator_type = match &op.kind {
            LogicalKind::CrossProduct => OperatorType::CrossProduct,
            LogicalKind::ComparisonJoin(join) => match join.join_type {
                JoinType::Inner => OperatorType::Inner,
                JoinType::Left => OperatorType::Left,
                JoinType::Semi => OperatorType::Semi,
                JoinType::Anti => OperatorType::Anti,
                _ => return Err(Error::internal("Unexpected reorderable join type")),
            },
            _ => return Err(Error::internal("Could not map operator into the join-order tree")),
        };
        let conditions = self.conditions.remove(&op.node_id()).unwrap_or_default();
        let referenced = self.referenced_relations(&conditions);
        let below = self.operators[first..].iter();
        let mut operator = JoinOperator::new(operator_type, inputs, referenced, below, self.sets);
        for &predicate in &conditions.predicates {
            self.predicates[predicate].operator = Some(self.operators.len());
        }
        operator.conditions = conditions.comparisons;
        operator.residuals = conditions.residuals;
        operator.predicates = conditions.predicates;
        self.operators.push(operator);
        Ok(self.sets.union(inputs[0], inputs[1]))
    }
}

/// The conditions of a join that are not comparisons.
fn residuals(join: &LogicalComparisonJoin) -> Vec<Expression> {
    let mut residuals: Vec<_> = join.predicate.iter().cloned().collect();
    split_predicates(&mut residuals);
    residuals
}
