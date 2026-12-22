//! Statistics of `GROUP BY` (DuckDB's `ExtractAggregationStats`).

use roastedduck_planner::operator::LogicalAggregate;
use roastedduck_planner::{ClientContext, LogicalKind, LogicalOperator, LogicalOperatorType};

use super::estimate::group_count;
use super::{
    ColumnLookup, ColumnStats, DistinctCount, DomainEvidence, RelationStats, RelationStatsExtractor,
};

/// Follows output columns through projections that only pass columns on, as far as all of them
/// can be followed.
fn trace_through_projections(
    mut op: &LogicalOperator,
    mut columns: Vec<usize>,
) -> (&LogicalOperator, Vec<usize>) {
    while let (LogicalKind::Projection { .. }, [child]) = (&op.kind, op.children.as_slice()) {
        let bindings = child.column_bindings();
        let Some(mapped) = columns
            .iter()
            .map(|&column| {
                let source = op.expressions.get(column)?.as_column_ref()?.binding;
                bindings.iter().position(|binding| *binding == source)
            })
            .collect::<Option<_>>()
        else {
            break;
        };
        columns = mapped;
        op = child;
    }
    (op, columns)
}

/// The groups of a UNION, summed up over its arms (DuckDB's `EstimateUnionGroups`): the
/// product of the domains of the whole UNION would count combinations of keys that come from
/// different arms.
fn union_groups(
    input: &LogicalOperator,
    groups: Vec<usize>,
    maximum: u64,
    context: &ClientContext,
) -> Option<u64> {
    let mut extractor = RelationStatsExtractor::new(context);
    let mut pending = vec![(input, groups)];
    let mut result = 0u64;
    let mut found_union = false;
    while let Some((op, columns)) = pending.pop() {
        let (op, columns) = trace_through_projections(op, columns);
        if op.operator_type() == LogicalOperatorType::LogicalUnion {
            found_union = true;
            pending.extend(op.children.iter().map(|child| (child, columns.clone())));
            continue;
        }
        if !found_union {
            return None;
        }
        let stats = extractor.extract(op)?;
        let rows = op.estimated_cardinality.unwrap_or(stats.cardinality);
        let groups = columns.iter().fold(rows.min(1), |groups, &column| {
            groups
                .saturating_mul(stats.columns[column].current.max(1))
                .min(rows)
        });
        result = result.saturating_add(groups).min(maximum);
    }
    Some(result)
}

/// DuckDB's `ExtractAggregationStats`.
pub fn extract_aggregation_stats(
    op: &LogicalOperator,
    aggregate: &LogicalAggregate,
    child: &RelationStats,
    context: &ClientContext,
) -> Option<RelationStats> {
    let relations = [child];
    let lookup = ColumnLookup::new(&relations);
    let sources = aggregate
        .groups
        .iter()
        .map(|group| match group.as_column_ref() {
            Some(column) => lookup.find(column.binding).map(Some),
            None => Some(None),
        })
        .collect::<Option<Vec<_>>>()?;
    let mut counts = Vec::new();
    for set in &aggregate.grouping_sets {
        let set_counts: Vec<_> = set
            .iter()
            .filter_map(|&group| sources.get(group as usize).copied().flatten())
            .map(|column| column.current.max(1))
            .collect();
        if set_counts.len() > counts.len() {
            counts = set_counts;
        }
    }
    let mut rows = if aggregate.groups.is_empty() {
        1
    } else {
        group_count(&counts, child.cardinality)
    };
    let all_groups =
        aggregate.grouping_sets.len() == 1 && aggregate.grouping_sets[0].len() == aggregate.groups.len();
    if all_groups
        && !sources.is_empty()
        && let [input] = op.children.as_slice()
        && let Some(groups) = sources
            .iter()
            .map(|source| child.position((*source)?.binding))
            .collect()
        && let Some(groups) = union_groups(input, groups, child.cardinality, context)
    {
        rows = rows.min(groups);
    }

    let mut result = RelationStats::new(rows);
    for (index, binding) in op.column_bindings().into_iter().enumerate() {
        let mut column = match sources.get(index) {
            Some(Some(source)) if all_groups => ColumnStats { binding, ..**source },
            Some(Some(source)) => source.without_evidence(binding),
            _ if binding.table_index == aggregate.groupings_index => {
                let sets = aggregate.grouping_sets.len().max(1) as u64;
                ColumnStats::new(binding, DistinctCount::fallback(rows.min(sets)))
            }
            _ => ColumnStats::new(binding, DistinctCount::fallback(rows)),
        };
        if all_groups && sources.len() == 1 && index == 0 {
            column.evidence = DomainEvidence {
                unique: true,
                ..column.evidence
            };
        }
        result.columns.push(column);
    }
    result.cap_current_domains();
    Some(result)
}
