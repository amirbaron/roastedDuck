//! Statistics of scans (DuckDB's `relation_statistics_scan.cpp`).

use roastedduck_ast::ExpressionType;
use roastedduck_catalog::EntryKind;
use roastedduck_common::Result;
use roastedduck_planner::operator::{
    COLUMN_IDENTIFIER_ROW_ID, ColumnIndex, ExpressionTableFilter, LogicalGet,
};
use roastedduck_planner::{ClientContext, Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult};
use roastedduck_storage::{StorageIndex, TableFilter};
use roastedduck_types::PhysicalType;
use roastedduck_types::compare::CompareOp;

use super::filter_domain::table_filter_bound;
use super::{ColumnLookup, ColumnStats, DEFAULT_SELECTIVITY, DistinctCount, DomainSource, RelationStats};

/// A table function's statistics of `column` (`get.function.statistics(context, bind_data,
/// column)`), with its error: corrupt statistics in a file fail the query, as C++'s callback
/// throws.
pub fn try_table_function_statistics(
    get: &LogicalGet,
    column: &ColumnIndex,
) -> Result<Option<BaseStatistics>> {
    let Some(statistics) = get.function.statistics.as_ref() else {
        return Ok(None);
    };
    let stats = statistics(get.bind_data.as_deref(), column.index)?
        .and_then(|stats| stats.downcast::<BaseStatistics>().ok())
        .map(|stats| *stats);
    Ok(stats.and_then(|stats| projected_statistics(stats, column)))
}

/// Both storage and table functions report statistics for a root column.
/// Once the scan produces a field, its bounds must follow the same path.
fn projected_statistics(stats: BaseStatistics, column: &ColumnIndex) -> Option<BaseStatistics> {
    if column.is_pushdown_extract() {
        let field = column.child_indexes.first()?;
        return stats.pushdown_extract(&StorageIndex::from_column_index(field, field.index));
    }
    Some(stats)
}

/// Statistics of a scanned column, excluding row identifiers and generated columns (DuckDB's
/// `GetColumnStatistics`).
pub fn table_column_statistics(
    context: &ClientContext,
    get: &LogicalGet,
    column_index: &ColumnIndex,
) -> Option<BaseStatistics> {
    let column = column_index.index;
    if column == COLUMN_IDENTIFIER_ROW_ID {
        return None;
    }
    if !get.is_native_table() {
        // A table function's own statistics (`get.function.statistics`). Join ordering only
        // estimates with them; the statistics propagator, which runs on every plan with
        // such a scan, raises their errors (`try_table_function_statistics`).
        return try_table_function_statistics(get, column_index).ok().flatten();
    }
    let entry = get.table.as_ref()?;
    let EntryKind::Table(table) = &entry.kind else {
        return None;
    };
    let storage = table.storage.as_ref()?;
    let physical = table.logical_to_physical(usize::try_from(column).ok()?)?;
    let stats = storage.visible_column_statistics(context.transaction.local_storage(), physical)?;
    projected_statistics(stats, column_index)
}

/// The number of values from the minimum to the maximum of an integer or BOOLEAN column of
/// `rows` rows (DuckDB's `GetMinMaxDistinctCount`).
fn span(stats: &BaseStatistics, rows: u64) -> Option<u64> {
    use PhysicalType as P;
    let low = stats.numeric_min()?;
    let high = stats.numeric_max()?;
    let count = match stats.logical_type().physical_type() {
        P::Bool => 1 + u64::from(low.as_bool()? != high.as_bool()?),
        P::Int8 | P::Int16 | P::Int32 | P::Int64 | P::UInt8 | P::UInt16 | P::UInt32 | P::UInt64 => {
            u64::try_from(high.as_i128()?.checked_sub(low.as_i128()?)?)
                .ok()?
                .checked_add(1)?
        }
        _ => return None,
    }
    .min(rows);
    (count > 0 && count != u64::MAX).then_some(count)
}

/// The value domain of a column from its statistics (DuckDB's `GetDistinctCountFromStats`).
fn column_domain(stats: &BaseStatistics, rows: u64) -> Option<DistinctCount> {
    if stats.distinct_count() > 0 {
        return Some(DistinctCount::observed(stats.distinct_count()));
    }
    span(stats, rows).map(|count| DistinctCount {
        count,
        source: DomainSource::MinMax,
    })
}

fn default_selection(rows: u64, selectivity: f64) -> u64 {
    ((rows as f64 * selectivity) as u64).max(1)
}

/// The rows an equality with the column keeps.
fn equality_rows(rows: u64, stats: &BaseStatistics) -> u64 {
    column_domain(stats, rows).map_or(rows, |domain| rows.div_ceil(domain.count))
}

/// The rows an expression over the scanned column keeps.
fn inspect_filter_expression(rows: u64, expression: &Expression, stats: &BaseStatistics) -> u64 {
    match (&expression.kind, expression.expression_type) {
        // A NULL satisfies neither LIKE nor NOT LIKE, so only a column without NULLs may use
        // the complement of LIKE's selectivity.
        (ExpressionKind::Function(function), _)
            if function.function.name.as_bytes() == b"!~~" && !stats.can_have_null() =>
        {
            if rows == 0 {
                0
            } else {
                default_selection(rows, 1.0 - DEFAULT_SELECTIVITY)
            }
        }
        (ExpressionKind::Conjunction(conjunction), ExpressionType::ConjunctionAnd) => conjunction
            .children
            .iter()
            .map(|child| inspect_filter_expression(rows, child, stats))
            .fold(rows, u64::min),
        (ExpressionKind::Comparison(_), ExpressionType::CompareEqual) => equality_rows(rows, stats),
        _ => rows,
    }
}

/// The rows a filter pushed into a scan of `rows` rows keeps (DuckDB's `InspectTableFilter`).
fn inspect_table_filter(rows: u64, filter: &TableFilter, stats: &BaseStatistics) -> u64 {
    match filter {
        TableFilter::Expression(filter) => filter
            .as_any()
            .downcast_ref::<ExpressionTableFilter>()
            .map_or(rows, |filter| {
                inspect_filter_expression(rows, &filter.expression, stats)
            }),
        TableFilter::And(children) => children
            .iter()
            .map(|child| inspect_table_filter(rows, child, stats))
            .fold(rows, u64::min),
        TableFilter::ConstantComparison {
            op: CompareOp::Equal, ..
        } => equality_rows(rows, stats),
        _ => rows,
    }
}

/// The rows of the scan before and after its filters.
fn scan_rows(get: &LogicalGet, input: Option<u64>, context: &ClientContext) -> (u64, u64) {
    let rows = get.table_cardinality().or(input).unwrap_or(1);
    let mut filtered = rows;
    let mut has_filter = false;
    for (&index, filter) in &get.table_filters.filters {
        let stats = get
            .column_ids
            .get(index)
            .and_then(|column| table_column_statistics(context, get, column));
        if let Some(stats) = stats {
            if filter.check_statistics(&stats) == FilterPropagateResult::FilterAlwaysTrue {
                continue;
            }
            filtered = filtered.min(inspect_table_filter(rows, filter, &stats));
        }
        has_filter |= !filter.is_optional();
    }
    if rows > 0 && filtered == rows && has_filter {
        filtered = default_selection(rows, DEFAULT_SELECTIVITY);
    }
    (rows, filtered)
}

/// The statistics of a scan (DuckDB's `ExtractGetStats`), `child` those of the input of a
/// table function that takes one (`ExtractGetWithChildStats`): it outputs its own columns and
/// the projected ones of its input.
pub fn extract_get_stats(
    op: &LogicalOperator,
    child: Option<&RelationStats>,
    context: &ClientContext,
) -> Option<RelationStats> {
    let LogicalKind::Get(get) = &op.kind else {
        return None;
    };
    let input = op
        .children
        .first()
        .and_then(|input| input.estimated_cardinality)
        .or(child.map(|child| child.cardinality));
    let (rows, filtered) = scan_rows(get, input, context);
    let mut result = RelationStats::new(rows);
    let (own, projected): (Vec<_>, Vec<_>) = op
        .column_bindings()
        .into_iter()
        .partition(|binding| binding.table_index == get.table_index);
    for binding in own {
        let column = usize::try_from(binding.column_index)
            .ok()
            .and_then(|index| get.column_ids.get(index));
        let domain = column
            .and_then(|column| table_column_statistics(context, get, column))
            .and_then(|stats| column_domain(&stats, rows))
            .unwrap_or(DistinctCount::fallback(rows));
        result.columns.push(ColumnStats::new(binding, domain));
    }
    result.apply_cardinality(filtered);
    if rows == 0 {
        result.row_retention = 0.0;
    }
    for column in &mut result.columns {
        let Some(id) = usize::try_from(column.binding.column_index)
            .ok()
            .and_then(|index| get.column_ids.get(index))
        else {
            continue;
        };
        for (&index, filter) in &get.table_filters.filters {
            if !filter.is_optional()
                && get.column_ids.get(index) == Some(id)
                && let Some(bound) = table_filter_bound(filter)
            {
                column.tighten(bound);
            }
        }
    }
    if let Some(child) = child {
        let relations = [child];
        let lookup = ColumnLookup::new(&relations);
        for binding in projected {
            result
                .columns
                .push(lookup.find(binding)?.without_evidence(binding));
        }
        result.cardinality = child.cardinality;
        result.cap_current_domains();
    }
    Some(result)
}

/// The duplicate-free input of a delim join: nothing is known of its values (DuckDB's
/// `ExtractDelimGetStats`).
pub fn extract_delim_get_stats(op: &LogicalOperator) -> RelationStats {
    RelationStats::uniform(op.column_bindings(), op.estimated_cardinality.unwrap_or(0), 1)
}

/// DuckDB's `ExtractDummyScanStats`.
pub fn extract_dummy_scan_stats(op: &LogicalOperator) -> RelationStats {
    RelationStats::uniform(op.column_bindings(), 1, 1)
}

/// The rows of `VALUES` (DuckDB's `ExtractExpressionGetStats`).
pub fn extract_expression_get_stats(op: &LogicalOperator, rows: usize) -> RelationStats {
    RelationStats::uniform(op.column_bindings(), rows as u64, rows as u64)
}

/// Rows held in memory (DuckDB's `ExtractColumnDataGetStats`).
pub fn extract_chunk_get_stats(
    op: &LogicalOperator,
    collection: &[roastedduck_types::DataChunk],
) -> RelationStats {
    let rows = collection.iter().map(|chunk| chunk.len() as u64).sum();
    RelationStats::uniform(op.column_bindings(), rows, rows)
}
