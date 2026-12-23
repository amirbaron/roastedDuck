//! Statistics of operators with one input.

use roastedduck_planner::{BoundLimitNode, ColumnBinding, Expression, ExpressionKind, LogicalOperator};

use super::estimate::group_count;
use super::filter_domain::expression_bound;
use super::{
    ColumnLookup, ColumnStats, DEFAULT_SELECTIVITY, DistinctCount, DomainEvidence, RelationStats,
    project_child,
};

/// Traces an expression to a column it is computed from, unless the expression itself is
/// constant or volatile (DuckDB's `GetChildColumnBinding`).
fn source_binding(expression: &Expression) -> Option<ColumnBinding> {
    if let Some(column) = expression.as_column_ref() {
        return Some(column.binding);
    }
    if expression.is_foldable() || expression.is_volatile() {
        return None;
    }
    expression.children().into_iter().find_map(source_binding)
}

/// DuckDB's `ExtractProjectionStats`: an expression has at most as many values as the column
/// it is computed from.
pub fn extract_projection_stats(op: &LogicalOperator, child: &RelationStats) -> Option<RelationStats> {
    let relations = [child];
    let lookup = ColumnLookup::new(&relations);
    let columns = op
        .column_bindings()
        .into_iter()
        .zip(&op.expressions)
        .map(|(binding, expression)| {
            if let Some(source) = source_binding(expression) {
                let column = lookup.find(source)?;
                return Some(if expression.as_column_ref().is_some() {
                    ColumnStats { binding, ..*column }
                } else {
                    column.without_evidence(binding)
                });
            }
            let domain = if expression.is_foldable() {
                DistinctCount::observed(child.cardinality.min(1))
            } else {
                DistinctCount::fallback(child.cardinality)
            };
            Some(ColumnStats::new(binding, domain))
        })
        .collect::<Option<_>>()?;
    Some(RelationStats { columns, ..*child })
}

/// DuckDB's `ExtractWindowStats`.
pub fn extract_window_stats(
    op: &LogicalOperator,
    window_index: u64,
    child: &RelationStats,
) -> Option<RelationStats> {
    extend_with_computed(op, window_index, child, |column| *column)
}

/// `UNNEST` keeps its input's columns and adds one for each list; how many rows the lists
/// hold is unknown (DuckDB's `ExtractUnnestStats`).
pub fn extract_unnest_stats(
    op: &LogicalOperator,
    unnest_index: u64,
    child: &RelationStats,
) -> Option<RelationStats> {
    let mut result = extend_with_computed(op, unnest_index, child, |column| {
        column.without_evidence(column.binding)
    })?;
    result.row_retention = 1.0;
    Some(result)
}

/// The columns of `child` and computed ones, which have the table index `computed`.
fn extend_with_computed(
    op: &LogicalOperator,
    computed: u64,
    child: &RelationStats,
    keep: impl Fn(&ColumnStats) -> ColumnStats,
) -> Option<RelationStats> {
    let relations = [child];
    let lookup = ColumnLookup::new(&relations);
    let columns = op
        .column_bindings()
        .into_iter()
        .map(|binding| match lookup.find(binding) {
            Some(column) => Some(keep(column)),
            None => (binding.table_index == computed)
                .then(|| ColumnStats::new(binding, DistinctCount::fallback(child.cardinality))),
        })
        .collect::<Option<_>>()?;
    Some(RelationStats { columns, ..*child })
}

/// DuckDB's `ExtractFilterStats`.
pub fn extract_filter_stats(op: &LogicalOperator, child: &RelationStats) -> Option<RelationStats> {
    let mut result = project_child(child, op)?;
    let rows = child.cardinality;
    result.apply_cardinality(if rows == 0 {
        0
    } else {
        ((rows as f64 * DEFAULT_SELECTIVITY) as u64).max(1)
    });
    for column in &mut result.columns {
        for expression in &op.expressions {
            if let Some(bound) = expression_bound(expression, Some(column.binding)) {
                column.tighten(bound);
            }
        }
    }
    Some(result)
}

/// DuckDB's `ExtractLimitStats`.
pub fn extract_limit_stats(
    op: &LogicalOperator,
    limit: &BoundLimitNode,
    offset: &BoundLimitNode,
    child: &RelationStats,
) -> Option<RelationStats> {
    let mut result = project_child(child, op)?;
    let rows = child.cardinality;
    let available = match offset {
        BoundLimitNode::ConstantValue(offset) => rows.saturating_sub(*offset),
        _ => rows,
    };
    let requested = match limit {
        BoundLimitNode::ConstantValue(limit) => *limit,
        BoundLimitNode::ConstantPercentage(percentage) if *percentage < 100.0 => {
            (rows as f64 * percentage / 100.0) as u64
        }
        _ => rows,
    };
    result.apply_cardinality(available.min(requested));
    Some(result)
}

/// The distinct values of a `DISTINCT ON` target and its column.
fn distinct_target(
    target: &Expression,
    child: &RelationStats,
    lookup: &ColumnLookup<'_, '_>,
) -> Option<(u64, Option<ColumnBinding>)> {
    let column = match &target.kind {
        ExpressionKind::ColumnRef(column) => lookup.find(column.binding)?,
        ExpressionKind::Reference(reference) => child.columns.get(usize::try_from(reference.index).ok()?)?,
        ExpressionKind::Constant(_) => return Some((child.cardinality.min(1), None)),
        _ => return None,
    };
    Some((column.current, Some(column.binding)))
}

/// DuckDB's `ExtractDistinctStats`.
pub fn extract_distinct_stats(
    op: &LogicalOperator,
    targets: &[Expression],
    child: &RelationStats,
) -> Option<RelationStats> {
    let mut result = project_child(child, op)?;
    result.row_retention = 1.0;
    let mut unique = None;
    let counts: Vec<_> = if targets.is_empty() {
        if let [column] = result.columns.as_slice() {
            unique = Some(column.binding);
        }
        child.columns.iter().map(|column| column.current).collect()
    } else {
        let relations = [child];
        let lookup = ColumnLookup::new(&relations);
        let Some(targets) = targets
            .iter()
            .map(|target| distinct_target(target, child, &lookup))
            .collect::<Option<Vec<_>>>()
        else {
            return Some(result);
        };
        if let [(_, binding)] = targets.as_slice() {
            unique = *binding;
        }
        targets.into_iter().map(|(count, _)| count).collect()
    };
    result.cardinality = group_count(&counts, child.cardinality);
    result.cap_current_domains();
    if let Some(column) = result
        .columns
        .iter_mut()
        .find(|column| Some(column.binding) == unique)
    {
        column.evidence = DomainEvidence {
            unique: true,
            ..column.evidence
        };
    }
    Some(result)
}

/// DuckDB's `ExtractEmptyResultStats`.
pub fn extract_empty_result_stats(op: &LogicalOperator) -> RelationStats {
    RelationStats::uniform(op.column_bindings(), 0, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_planner::LogicalKind;
    use roastedduck_types::LogicalType;

    #[test]
    fn projections_find_their_columns_by_table_and_column() {
        let column =
            |table| Expression::column_ref("x", LogicalType::INTEGER, ColumnBinding::new(table, 0), 0);
        let mut input = RelationStats::new(1000);
        for (table, count) in [(1, 40), (2, 9)] {
            input.columns.push(ColumnStats::new(
                ColumnBinding::new(table, 0),
                DistinctCount::observed(count),
            ));
        }
        let projection = LogicalOperator::new(LogicalKind::Projection { table_index: 3 })
            .with_expressions(vec![column(2), column(1)]);
        let output = extract_projection_stats(&projection, &input).expect("both columns are known");
        assert_eq!(output.columns[0].current, 9);
        assert_eq!(output.columns[1].current, 40);
        assert_eq!(output.columns[1].binding, ColumnBinding::new(3, 1));
        let unknown = LogicalOperator::new(LogicalKind::Projection { table_index: 3 })
            .with_expressions(vec![column(7)]);
        assert!(extract_projection_stats(&unknown, &input).is_none());
    }
}
