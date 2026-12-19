//! Physical planning of comparison joins (DuckDB's `plan_comparison_join.cpp`,
//! `plan_delim_join.cpp`) and the cardinality estimates that choose between them
//! (`LogicalOperator::EstimateCardinality`).

use std::sync::Arc;

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_common::{Error, Result};
use roastedduck_planner::operator::{JoinCondition, LogicalComparisonJoin};
use roastedduck_planner::{BoundLimitNode, Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_types::LogicalType;

use super::{PlanGenerator, table_storage};
use crate::operator::PhysicalRef;
use crate::operators::{
    PhysicalBlockwiseNLJoin, PhysicalCrossProduct, PhysicalHashJoin, PhysicalIEJoin, PhysicalNestedLoopJoin,
    PhysicalPiecewiseMergeJoin,
};

/// The settings that steer join planning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JoinPlanSettings {
    /// `nested_loop_join_threshold`: below this many rows on either side, range joins
    /// use a nested loop join.
    pub nested_loop_join_threshold: u64,
    /// `merge_join_threshold`: below this many rows on either side, a piecewise merge
    /// join is preferred over an `IEJoin`.
    pub merge_join_threshold: u64,
    /// `prefer_range_joins`: plan range joins even with an equality condition.
    pub prefer_range_joins: bool,
    /// `scalar_subquery_error_on_multiple_rows`.
    pub scalar_subquery_error_on_multiple_rows: bool,
    /// `asof_loop_join_threshold`: ASOF joins with fewer left rows use a nested loop join.
    pub asof_loop_join_threshold: u64,
    /// `dynamic_or_filter_threshold`: up to this many build rows, a hash join also
    /// filters its probe scans on the IN list of its keys.
    pub dynamic_or_filter_threshold: u64,
    /// `perfect_ht_threshold`: the slot index bits a perfect hash aggregate may use.
    pub perfect_ht_threshold: u64,
}

impl Default for JoinPlanSettings {
    fn default() -> Self {
        Self {
            nested_loop_join_threshold: 5,
            merge_join_threshold: 1000,
            prefer_range_joins: false,
            scalar_subquery_error_on_multiple_rows: true,
            asof_loop_join_threshold: 64,
            dynamic_or_filter_threshold: 50,
            perfect_ht_threshold: 12,
        }
    }
}

/// DuckDB's `LogicalOperator::EstimateCardinality` and its overrides: the larger
/// estimate of the children unless the operator knows better.
pub(crate) fn estimate_cardinality(op: &LogicalOperator) -> u64 {
    if let Some(estimate) = op.estimated_cardinality {
        return estimate;
    }
    let children_max = || op.children.iter().map(estimate_cardinality).max().unwrap_or(0);
    match &op.kind {
        LogicalKind::Get(get) => {
            if let Some(rows) = get
                .table
                .as_ref()
                .and_then(|entry| table_storage(entry).ok())
                .map(|storage| storage.total_rows())
            {
                return rows;
            }
            op.children.first().map_or(1, estimate_cardinality)
        }
        LogicalKind::Aggregate(aggregate) if aggregate.groups.is_empty() => 1,
        LogicalKind::Limit { limit, .. } => {
            let child = children_max();
            match limit {
                BoundLimitNode::ConstantValue(value) => child.min(*value),
                BoundLimitNode::ConstantPercentage(percentage) => (child as f64 * percentage) as u64,
                _ => child,
            }
        }
        LogicalKind::TopN { limit, .. } => children_max().min(*limit),
        LogicalKind::Sample { sample_options } => {
            let child = children_max();
            if sample_options.is_percentage {
                let percentage = sample_options.sample_size.as_f64().unwrap_or(100.0);
                let sampled = child as f64 * (percentage / 100.0);
                if sampled > child as f64 {
                    child
                } else {
                    sampled as u64
                }
            } else {
                let size = sample_options
                    .sample_size
                    .as_i128()
                    .and_then(|size| u64::try_from(size).ok())
                    .unwrap_or(u64::MAX);
                child.min(size)
            }
        }
        LogicalKind::Set { .. }
        | LogicalKind::Reset { .. }
        | LogicalKind::Pragma { .. }
        | LogicalKind::Prepare { .. }
        | LogicalKind::CreateTable(_)
        | LogicalKind::Create { .. } => 1,
        _ => children_max(),
    }
}

/// Whether the conditions contain an equality, and how many range comparisons
/// (`LogicalComparisonJoin::HasEquality`).
fn has_equality(conditions: &[JoinCondition]) -> Result<(bool, usize)> {
    let mut equality = false;
    let mut ranges = 0;
    for condition in conditions {
        match condition.comparison {
            ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom => equality = true,
            ExpressionType::CompareLessthan
            | ExpressionType::CompareGreaterthan
            | ExpressionType::CompareLessthanorequalto
            | ExpressionType::CompareGreaterthanorequalto => ranges += 1,
            ExpressionType::CompareNotequal | ExpressionType::CompareDistinctFrom => {}
            _ => return Err(Error::not_implemented("Unimplemented comparison join")),
        }
    }
    Ok((equality, ranges))
}

/// Maps the column references of `expression` through `map`.
pub(super) fn remap_references(expression: &mut Expression, map: &[u64]) {
    if let ExpressionKind::Reference(reference) = &mut expression.kind
        && let Some(&index) = map.get(reference.index as usize)
    {
        reference.index = index;
    }
    expression.for_each_child_mut(|child| remap_references(child, map));
}

/// Adds `offset` to every column reference in `expression` (`RewriteJoinCondition`).
fn rewrite_join_condition(expression: &mut Expression, offset: u64) {
    if let ExpressionKind::Reference(reference) = &mut expression.kind {
        reference.index += offset;
    }
    expression.for_each_child_mut(|child| rewrite_join_condition(child, offset));
}

/// The physical join for a comparison join of the planned `left` and `right` inputs
/// with the given cardinality estimates (DuckDB's `PlanComparisonJoin` after planning
/// the children).
/// The output of a join of `left` and `right` without projection maps, and the
/// references that select the columns the projection maps keep from it: a join operator
/// that emits whole input rows gets a projection on top.
pub(crate) fn projection_map_selection(
    join_type: JoinType,
    left_types: &[LogicalType],
    right_types: &[LogicalType],
    left_projection_map: &[u64],
    right_projection_map: &[u64],
) -> Result<(Vec<LogicalType>, Vec<Expression>)> {
    let select = |types: &[LogicalType], map: &[u64], offset: usize| -> Result<Vec<Expression>> {
        let indexes: Vec<u64> = if map.is_empty() {
            (0..types.len() as u64).collect()
        } else {
            map.to_vec()
        };
        indexes
            .iter()
            .map(|&index| {
                types
                    .get(index as usize)
                    .map(|ty| Expression::reference("", ty.clone(), offset as u64 + index))
                    .ok_or_else(|| Error::internal("join projection map out of range"))
            })
            .collect()
    };
    let mut join_types = left_types.to_vec();
    let mut select_list = select(left_types, left_projection_map, 0)?;
    match join_type {
        JoinType::Semi | JoinType::Anti => {}
        JoinType::Mark => {
            join_types.push(LogicalType::BOOLEAN);
            select_list.push(Expression::reference("", LogicalType::BOOLEAN, left_types.len() as u64));
        }
        JoinType::RightSemi | JoinType::RightAnti => {
            join_types = right_types.to_vec();
            select_list = select(right_types, right_projection_map, 0)?;
        }
        _ => {
            join_types.extend(right_types.iter().cloned());
            select_list.extend(select(right_types, right_projection_map, left_types.len())?);
        }
    }
    Ok((join_types, select_list))
}

pub(crate) fn create_comparison_join(
    generator: &PlanGenerator,
    mut join: LogicalComparisonJoin,
    types: Vec<LogicalType>,
    left: PhysicalRef,
    right: PhysicalRef,
    cardinalities: (u64, u64),
) -> Result<PhysicalRef> {
    let settings = generator.join_settings();
    let (equality, ranges) = has_equality(&join.conditions)?;
    let mut can_merge = ranges > 0;
    let mut can_iejoin = ranges >= 2 && generator.working_tables.is_empty();
    match join.join_type {
        JoinType::Semi | JoinType::Anti => {
            can_merge &= join.conditions.len() == 1 && join.predicate.is_none();
        }
        JoinType::RightAnti | JoinType::RightSemi | JoinType::Mark => {
            can_merge &= join.conditions.len() == 1 && join.predicate.is_none();
            can_iejoin = false;
        }
        _ => {}
    }
    let prefer_range_joins = settings.prefer_range_joins && can_iejoin;
    let has_projection_maps = !join.left_projection_map.is_empty() || !join.right_projection_map.is_empty();
    if has_projection_maps && (!equality || prefer_range_joins) {
        // A non-hash join works on complete rows. Restore the candidate
        // columns used by the predicate before projecting the result.
        if let Some(predicate) = &mut join.predicate {
            let columns = |width: usize, map: &[u64]| {
                if map.is_empty() {
                    (0..width as u64).collect::<Vec<_>>()
                } else {
                    map.to_vec()
                }
            };
            let mut map = columns(left.types().len(), &join.left_projection_map);
            map.extend(
                columns(right.types().len(), &join.right_projection_map)
                    .into_iter()
                    .map(|i| i + left.types().len() as u64),
            );
            remap_references(predicate, &map);
        }
        let (join_types, select_list) = projection_map_selection(
            join.join_type,
            left.types(),
            right.types(),
            &std::mem::take(&mut join.left_projection_map),
            &std::mem::take(&mut join.right_projection_map),
        )?;
        let plan = create_comparison_join(generator, join, join_types, left, right, cardinalities)?;
        return Ok(Arc::new(crate::operators::PhysicalProjection::new(
            types,
            select_list,
            plan,
        )));
    }
    if join.conditions.is_empty() && join.predicate.is_none() {
        return Ok(Arc::new(PhysicalCrossProduct::new(types, left, right)));
    }
    if equality && !prefer_range_joins {
        return Ok(Arc::new(
            PhysicalHashJoin::new_with_residual(
                types,
                join.join_type,
                join.conditions,
                &join.left_projection_map,
                &join.right_projection_map,
                join.mark_types,
                settings.scalar_subquery_error_on_multiple_rows,
                left,
                right,
                join.predicate,
            )?
            .with_join_filters(
                join.join_filters,
                settings.dynamic_or_filter_threshold,
                cardinalities.0,
            ),
        ));
    }
    let (lhs_cardinality, rhs_cardinality) = cardinalities;
    if lhs_cardinality < settings.nested_loop_join_threshold
        || rhs_cardinality < settings.nested_loop_join_threshold
    {
        can_iejoin = false;
        can_merge = false;
    }
    if can_merge
        && can_iejoin
        && (lhs_cardinality < settings.merge_join_threshold
            || rhs_cardinality < settings.merge_join_threshold)
    {
        can_iejoin = false;
    }
    if can_iejoin {
        return Ok(Arc::new(
            PhysicalIEJoin::new(types, join.join_type, join.conditions, left, right)?
                .with_predicate(join.predicate),
        ));
    }
    if can_merge {
        return Ok(Arc::new(
            PhysicalPiecewiseMergeJoin::with_filters(
                types,
                join.join_type,
                join.conditions,
                left,
                right,
                join.join_filters,
            )?
            .with_predicate(join.predicate),
        ));
    }
    let needs_pair_filter =
        join.predicate.is_some() && matches!(join.join_type, JoinType::Semi | JoinType::Anti);
    if !join.conditions.is_empty()
        && !needs_pair_filter
        && PhysicalNestedLoopJoin::is_supported(&join.conditions, join.join_type)
    {
        return Ok(Arc::new(
            PhysicalNestedLoopJoin::new(
                types,
                join.join_type,
                join.conditions,
                join.predicate,
                left,
                right,
            )
            .with_join_filters(join.join_filters),
        ));
    }
    let offset = left.types().len() as u64;
    let mut conditions = join.conditions;
    for condition in &mut conditions {
        rewrite_join_condition(&mut condition.right, offset);
    }
    let condition = conditions
        .into_iter()
        .map(JoinCondition::into_expression)
        .chain(join.predicate)
        .reduce(|left, right| Expression::conjunction(ExpressionType::ConjunctionAnd, vec![left, right]))
        .ok_or_else(|| Error::internal("blockwise join without conditions"))?;
    Ok(Arc::new(PhysicalBlockwiseNLJoin::new(
        types,
        join.join_type,
        condition,
        left,
        right,
    )?))
}

impl PlanGenerator {
    /// Plans a `LOGICAL_COMPARISON_JOIN` (`PlanComparisonJoin`).
    pub(crate) fn plan_comparison_join(
        &mut self,
        join: LogicalComparisonJoin,
        children: Vec<LogicalOperator>,
        types: Vec<LogicalType>,
    ) -> Result<PhysicalRef> {
        let mut children = children.into_iter();
        let (Some(left), Some(right)) = (children.next(), children.next()) else {
            return Err(Error::internal("comparison join must have two inputs"));
        };
        let cardinalities = (estimate_cardinality(&left), estimate_cardinality(&right));
        let left = self.plan(left)?;
        let right = self.plan(right)?;
        // The children's plans carry the estimates computed here (DuckDB sets
        // `left.estimated_cardinality = lhs_cardinality`).
        self.estimates
            .insert(super::explain::operator_key(left.as_ref()), cardinalities.0);
        self.estimates
            .insert(super::explain::operator_key(right.as_ref()), cardinalities.1);
        if let Some(lookup) = crate::operators::try_key_join(
            self.context.as_ref().map(|ctx| &*ctx.client),
            &join,
            &types,
            &left,
            &right,
        )? {
            // The recurring state is no longer an explicit scan input.
            self.recursive_changes
                .insert(super::explain::operator_key(lookup.as_ref()));
            return Ok(lookup);
        }
        create_comparison_join(self, join, types, left, right, cardinalities)
    }
}
