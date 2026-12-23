//! The statistics of an operator from those of its inputs (DuckDB's
//! `relation_statistics_operator.cpp`).

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_planner::operator::LogicalComparisonJoin;
use roastedduck_planner::{ClientContext, Expression, LogicalKind, LogicalOperator, LogicalOperatorType};

use super::estimate::{SemiAntiDomain, SemiAntiEstimate, estimate_semi_anti_join};
use super::scan::{
    extract_chunk_get_stats, extract_delim_get_stats, extract_dummy_scan_stats, extract_expression_get_stats,
    extract_get_stats,
};
use super::unary::{
    extract_distinct_stats, extract_empty_result_stats, extract_filter_stats, extract_limit_stats,
    extract_projection_stats, extract_unnest_stats, extract_window_stats,
};
use super::{ColumnLookup, ColumnStats, DistinctCount, RelationStats, extract_aggregation_stats};

/// The statistics of an operator with `rows` rows that outputs columns of its inputs, whose
/// values it may repeat or drop (DuckDB's `ProjectChildStats`).
fn combine_children(op: &LogicalOperator, children: &[&RelationStats], rows: u64) -> Option<RelationStats> {
    let lookup = ColumnLookup::new(children);
    let mut result = RelationStats::new(rows);
    for binding in op.column_bindings() {
        result
            .columns
            .push(lookup.find(binding)?.without_evidence(binding));
    }
    result.cap_current_domains();
    Some(result)
}

const fn preserves_right(join_type: JoinType) -> bool {
    matches!(join_type, JoinType::RightSemi | JoinType::RightAnti)
}

/// The rows a SEMI or ANTI join keeps (DuckDB's `EstimateSemiAntiJoinCardinality` of a join).
pub fn estimate_semi_anti_join_operator(
    join: &LogicalComparisonJoin,
    left: &RelationStats,
    right: &RelationStats,
) -> SemiAntiEstimate {
    let (preserved, rhs) = if preserves_right(join.join_type) {
        (right, left)
    } else {
        (left, right)
    };
    let domains = if join.predicate.is_none() {
        semi_anti_domains(join, preserved, rhs).unwrap_or_default()
    } else {
        Vec::new()
    };
    estimate_semi_anti_join(
        preserved.cardinality as f64,
        rhs.cardinality,
        rhs.row_retention,
        join.join_type,
        &domains,
    )
}

/// The domains of the join's conditions, if all are equalities of columns whose domains are
/// known well enough.
fn semi_anti_domains(
    join: &LogicalComparisonJoin,
    preserved: &RelationStats,
    rhs: &RelationStats,
) -> Option<Vec<SemiAntiDomain>> {
    fn column<'a>(expression: &Expression, stats: &'a RelationStats) -> Option<&'a ColumnStats> {
        stats.column(expression.as_column_ref()?.binding)
    }
    let mut domains: Vec<SemiAntiDomain> = Vec::new();
    for condition in &join.conditions {
        if !matches!(
            condition.comparison,
            ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
        ) {
            return None;
        }
        let sides =
            |preserved_side, rhs_side| Some((column(preserved_side, preserved)?, column(rhs_side, rhs)?));
        let (left, right) =
            sides(&condition.left, &condition.right).or_else(|| sides(&condition.right, &condition.left))?;
        if domains
            .iter()
            .any(|domain| domain.preserved == left.binding && domain.rhs == right.binding)
        {
            continue;
        }
        let rhs_current = right.supported_domain()?;
        let total = left.total.combine(right.total).count;
        if total == 0 {
            return None;
        }
        domains.push(SemiAntiDomain {
            total,
            rhs_current,
            preserved: left.binding,
            rhs: right.binding,
        });
    }
    Some(domains)
}

/// DuckDB's `ExtractComparisonJoinStats`.
fn extract_join_stats(
    op: &LogicalOperator,
    join: &LogicalComparisonJoin,
    children: &[&RelationStats],
) -> Option<RelationStats> {
    let &[left, right] = children else {
        return None;
    };
    match join.join_type {
        JoinType::Semi | JoinType::Anti | JoinType::RightSemi | JoinType::RightAnti => {
            let preserved = if preserves_right(join.join_type) {
                right
            } else {
                left
            };
            let mut result = combine_children(op, children, preserved.cardinality)?;
            result.row_retention = preserved.row_retention;
            let estimate = estimate_semi_anti_join_operator(join, left, right);
            result.apply_cardinality(estimate.cardinality as u64);
            Some(result)
        }
        JoinType::Mark => {
            let rows = left.cardinality;
            let relations = [left];
            let lookup = ColumnLookup::new(&relations);
            let mut result = RelationStats::new(rows);
            for binding in op.column_bindings() {
                // TRUE, FALSE and NULL.
                const MARKER_VALUES: u64 = 3;
                result.columns.push(match lookup.find(binding) {
                    Some(column) => column.without_evidence(binding),
                    None if binding.table_index == join.mark_index => {
                        ColumnStats::new(binding, DistinctCount::fallback(rows.min(MARKER_VALUES)))
                    }
                    None => return None,
                });
            }
            Some(result)
        }
        JoinType::Single => combine_children(op, children, left.cardinality),
        _ => combine_children(op, children, left.cardinality.max(right.cardinality)),
    }
}

/// DuckDB's `ExtractSetOperationStats`.
fn extract_set_operation_stats(
    op: &LogicalOperator,
    operator_type: LogicalOperatorType,
    children: &[&RelationStats],
) -> Option<RelationStats> {
    use LogicalOperatorType::{LogicalExcept, LogicalIntersect, LogicalUnion};
    let (first, others) = children.split_first()?;
    let combine = |first: u64, other: u64| match operator_type {
        LogicalUnion => first.saturating_add(other),
        LogicalIntersect => first.min(other),
        _ => first,
    };
    if !matches!(operator_type, LogicalUnion | LogicalIntersect | LogicalExcept) {
        return None;
    }
    let mut result = RelationStats::new(
        others
            .iter()
            .fold(first.cardinality, |rows, other| combine(rows, other.cardinality)),
    );
    for (index, binding) in op.column_bindings().into_iter().enumerate() {
        let mut column = first.columns.get(index)?.without_evidence(binding);
        for other in others {
            let other = other.columns.get(index)?;
            if operator_type != LogicalExcept {
                column.total = DistinctCount::fallback(combine(column.total.count, other.total.count));
                column.current = combine(column.current, other.current);
            }
        }
        column.total.count = column.total.count.max(column.current);
        result.columns.push(column);
    }
    result.cap_current_domains();
    Some(result)
}

/// The rows of EXPLAIN: the plan before, after and the physical one (DuckDB's
/// `ExtractExplainStats`).
pub fn extract_explain_stats(op: &LogicalOperator) -> RelationStats {
    const PLANS: u64 = 3;
    RelationStats::uniform(op.column_bindings(), PLANS, PLANS)
}

/// The statistics of `op`, `children` those of its inputs (DuckDB's `ExtractOperatorStats`).
/// `None` if they cannot be estimated.
pub fn extract_operator_stats(
    op: &LogicalOperator,
    children: &[&RelationStats],
    context: &ClientContext,
) -> Option<RelationStats> {
    // The only input of VALUES is the row its expressions are evaluated on.
    if let LogicalKind::ExpressionGet { expressions, .. } = &op.kind {
        return Some(extract_expression_get_stats(op, expressions.len()));
    }
    if children.len() != op.children.len()
        || !children
            .iter()
            .zip(&op.children)
            .all(|(stats, child)| stats.matches_bindings(&child.column_bindings()))
    {
        return None;
    }
    match (&op.kind, children) {
        (LogicalKind::Get(_), [] | [_]) => extract_get_stats(op, children.first().copied(), context),
        (LogicalKind::DelimGet { .. }, _) => Some(extract_delim_get_stats(op)),
        (LogicalKind::DummyScan { .. }, _) => Some(extract_dummy_scan_stats(op)),
        (LogicalKind::ChunkGet { collection, .. }, _) => Some(extract_chunk_get_stats(op, collection)),
        (LogicalKind::EmptyResult { .. }, _) => Some(extract_empty_result_stats(op)),
        (LogicalKind::Explain { .. }, _) => Some(extract_explain_stats(op)),
        (LogicalKind::Projection { .. }, [child]) => extract_projection_stats(op, child),
        (LogicalKind::Aggregate(aggregate), [child]) => {
            extract_aggregation_stats(op, aggregate, child, context)
        }
        (LogicalKind::Window { window_index }, [child]) => extract_window_stats(op, *window_index, child),
        (LogicalKind::Unnest { unnest_index }, [child]) => extract_unnest_stats(op, *unnest_index, child),
        (LogicalKind::Distinct { distinct_targets, .. }, [child]) => {
            extract_distinct_stats(op, distinct_targets, child)
        }
        (LogicalKind::Filter { .. }, [child]) => extract_filter_stats(op, child),
        (LogicalKind::Limit { limit, offset, .. }, [child]) => extract_limit_stats(op, limit, offset, child),
        (LogicalKind::ComparisonJoin(join), _)
            if join.operator_type == LogicalOperatorType::LogicalComparisonJoin =>
        {
            extract_join_stats(op, join, children)
        }
        (LogicalKind::CrossProduct, [left, right]) => {
            combine_children(op, children, left.cardinality.saturating_mul(right.cardinality))
        }
        (LogicalKind::SetOperation { operator_type, .. }, _) => {
            extract_set_operation_stats(op, *operator_type, children)
        }
        _ => None,
    }
}
