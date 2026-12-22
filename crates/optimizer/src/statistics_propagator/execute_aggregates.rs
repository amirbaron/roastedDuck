//! Answering `count(*)`, `min` and `max` over a whole table from row group statistics
//! (DuckDB's `StatisticsPropagator::TryExecuteAggregates`): the aggregate becomes a
//! single row of constants.

use std::cmp::Ordering;

use roastedduck_common::Result;
use roastedduck_function::cast::ValueCast as _;
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
};
use roastedduck_storage::TableFilter;
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult, NumericStats, StringStatsType};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::StatisticsPropagator;
use crate::partition_stats::{Partition, PartitionColumn, partitions};

/// Track the stored type separately from the type requested by the aggregate.
struct MinMax {
    binding: ColumnBinding,
    input_type: LogicalType,
    result_type: LogicalType,
    is_min: bool,
}

/// DuckDB's `IsSafeMinMaxCast`. Both `CAST` and `TRY_CAST` preserve every value
/// and its order for an integral widening. An endpoint check alone is insufficient.
fn safe_min_max_cast(source: &LogicalType, target: &LogicalType) -> bool {
    source == target
        || (source.is_integral()
            && target.is_integral()
            && LogicalType::try_max_logical_type(source, target).as_ref() == Some(target))
}

impl MinMax {
    fn from_expression(expression: &Expression, is_min: bool) -> Option<Self> {
        let input = match &expression.kind {
            ExpressionKind::Cast(cast) => &cast.child,
            _ => expression,
        };
        let ExpressionKind::ColumnRef(column) = &input.kind else {
            return None;
        };
        if !safe_min_max_cast(&input.return_type, &expression.return_type) {
            return None;
        }
        Some(Self {
            binding: column.binding,
            input_type: input.return_type.clone(),
            result_type: expression.return_type.clone(),
            is_min,
        })
    }
}

/// Whether min/max statistics of `ty` can answer the aggregate (DuckDB's `GetComparator`).
fn has_comparator(ty: &LogicalType) -> bool {
    ty.id() == LogicalTypeId::Varchar
        || ty.is_numeric()
        || matches!(
            ty.id(),
            LogicalTypeId::Date
                | LogicalTypeId::Time
                | LogicalTypeId::Timestamp
                | LogicalTypeId::TimestampTz
                | LogicalTypeId::TimestampTzNs
                | LogicalTypeId::TimestampSec
                | LogicalTypeId::TimestampMs
                | LogicalTypeId::TimestampNs
                | LogicalTypeId::Interval
                | LogicalTypeId::TimeTz
        )
}

/// The exact minimum or maximum of a partition's column (DuckDB's `TryGetValueFromStats`).
fn value_from_stats(partition: &Partition, column: &PartitionColumn, entry: &MinMax) -> Option<Value> {
    let stats = partition.column_statistics(column)?;
    if stats.logical_type() != &entry.input_type
        || !partition.min_max_is_exact(column)
        || partition.has_pending_writes()
        || !bounds_are_values(&stats)
    {
        return None;
    }
    let value = if stats.numeric().is_some() {
        if entry.is_min {
            stats.numeric_min()?
        } else {
            stats.numeric_max()?
        }
    } else {
        let string = stats.string()?;
        let bytes = if entry.is_min { string.min() } else { string.max() }?;
        Value::try_varchar(bytes).ok()?
    };
    if value.logical_type() == &entry.result_type {
        Some(value)
    } else {
        value.default_cast_as(&entry.result_type).ok()
    }
}

/// The checks of `TryGetValueFromStats` on the bounds: numeric bounds must be set, string
/// bounds both exact values, not prefixes.
fn bounds_are_values(stats: &BaseStatistics) -> bool {
    if let Some(string) = stats.string() {
        return string.has_min_max()
            && string.min_type() == StringStatsType::ExactStats
            && string.max_type() == StringStatsType::ExactStats;
    }
    stats.numeric().is_some_and(NumericStats::has_min_max)
}

/// `left` is better than `right` for the aggregate.
fn better(left: &Value, right: &Value, is_min: bool) -> bool {
    let ordering = match (left.as_bytes(), right.as_bytes()) {
        (Some(left), Some(right)) => left.cmp(right),
        _ => crate::expression_util::compare_values(left, right).unwrap_or(Ordering::Equal),
    };
    if is_min {
        ordering == Ordering::Less
    } else {
        ordering == Ordering::Greater
    }
}

impl StatisticsPropagator<'_> {
    /// DuckDB's `TryExecuteAggregates`.
    pub(super) fn try_execute_aggregates(&self, node: &mut LogicalOperator) -> Result<()> {
        if let Some((types, values)) = self.aggregates_from_statistics(node)? {
            let LogicalKind::Aggregate(aggregate) = &node.kind else {
                return Ok(());
            };
            let (group_index, aggregate_index) = (aggregate.group_index, aggregate.aggregate_index);
            *node = LogicalOperator::new(LogicalKind::ExpressionGet {
                table_index: aggregate_index,
                expr_types: types,
                expressions: vec![values],
            })
            .with_children(vec![LogicalOperator::new(LogicalKind::DummyScan {
                table_index: group_index,
            })]);
        }
        Ok(())
    }

    /// The results of the aggregates of `node` with their types, if the statistics of the
    /// scanned partitions have them all.
    #[allow(clippy::too_many_lines)]
    fn aggregates_from_statistics(
        &self,
        node: &LogicalOperator,
    ) -> Result<Option<(Vec<LogicalType>, Vec<Expression>)>> {
        let LogicalKind::Aggregate(aggregate) = &node.kind else {
            return Ok(None);
        };
        if !aggregate.groups.is_empty() || node.expressions.is_empty() {
            return Ok(None);
        }
        let mut count_star = Vec::new();
        let mut min_max = Vec::new();
        for (index, expression) in node.expressions.iter().enumerate() {
            let ExpressionKind::Aggregate(aggregate) = &expression.kind else {
                return Ok(None);
            };
            if aggregate.filter.is_some() {
                return Ok(None);
            }
            // An aggregate in state export mode cannot be replaced with a constant.
            if aggregate.function.return_type.is_aggregate_state() {
                return Ok(None);
            }
            match &*aggregate.function.name {
                name @ ("min" | "max") => {
                    let [child] = aggregate.children.as_slice() else {
                        return Ok(None);
                    };
                    let Some(entry) = MinMax::from_expression(child, name == "min") else {
                        return Ok(None);
                    };
                    if !has_comparator(&entry.input_type) {
                        return Ok(None);
                    }
                    min_max.push(entry);
                }
                "count_star" => count_star.push(index),
                _ => return Ok(None),
            }
        }
        // Skip projections down to the scan.
        let Some(mut child) = node.children.first() else {
            return Ok(None);
        };
        while child.operator_type() == LogicalOperatorType::LogicalProjection {
            for entry in &mut min_max {
                let Some(source) = child
                    .expressions
                    .get(entry.binding.column_index as usize)
                    .and_then(|expr| MinMax::from_expression(expr, entry.is_min))
                else {
                    return Ok(None);
                };
                if !safe_min_max_cast(&source.result_type, &entry.input_type) {
                    return Ok(None);
                }
                entry.binding = source.binding;
                entry.input_type = source.input_type;
            }
            let Some(next) = child.children.first() else {
                return Ok(None);
            };
            child = next;
        }
        let LogicalKind::Get(get) = &child.kind else {
            return Ok(None);
        };
        if get.sample_options.is_some() {
            // Only the statistics of the whole table are usable.
            return Ok(None);
        }
        let mut partitions = partitions(self.optimizer, get)?;
        if partitions.is_empty() {
            return Ok(None);
        }
        let mut min_max_columns = Vec::with_capacity(min_max.len());
        for entry in &min_max {
            let Some(column) = get
                .column_ids
                .get(entry.binding.column_index as usize)
                .and_then(|column| PartitionColumn::new(get, column))
            else {
                return Ok(None);
            };
            min_max_columns.push(column);
        }
        if !get.table_filters.filters.is_empty() {
            let mut filters = Vec::with_capacity(get.table_filters.filters.len());
            for (&column, filter) in &get.table_filters.filters {
                let Some(column) = get
                    .column_ids
                    .get(column)
                    .and_then(|column| PartitionColumn::new(get, column))
                else {
                    return Ok(None);
                };
                filters.push((column, filter));
            }
            // Every partition must pass or fail the filters entirely.
            let mut remaining = Vec::with_capacity(partitions.len());
            for partition in partitions {
                match self.partition_filter_result(&partition, &filters) {
                    Some(FilterPropagateResult::FilterAlwaysTrue) => remaining.push(partition),
                    Some(FilterPropagateResult::FilterAlwaysFalse) => {}
                    _ => return Ok(None),
                }
            }
            partitions = remaining;
        }
        if partitions.is_empty() {
            return Ok(None);
        }
        let mut results = Vec::with_capacity(node.expressions.len());
        for (entry, column) in min_max.iter().zip(&min_max_columns) {
            let mut result: Option<Value> = None;
            for partition in &partitions {
                let Some(value) = value_from_stats(partition, column, entry) else {
                    return Ok(None);
                };
                result = match result {
                    Some(current) if !better(&value, &current, entry.is_min) => Some(current),
                    _ => Some(value),
                };
            }
            results.extend(result);
        }
        if !count_star.is_empty() {
            if partitions.iter().any(|partition| !partition.count_is_exact) {
                return Ok(None);
            }
            let count: u64 = partitions.iter().map(|partition| partition.count).sum();
            let value = Value::bigint(i64::try_from(count).unwrap_or(i64::MAX));
            for &index in &count_star {
                results.insert(index, value.clone());
            }
        }
        let types = results.iter().map(|value| value.logical_type().clone()).collect();
        let values = results
            .into_iter()
            .zip(&node.expressions)
            .map(|(value, expression)| {
                let mut constant = Expression::constant(value);
                constant.alias.clone_from(&expression.alias);
                constant
            })
            .collect();
        Ok(Some((types, values)))
    }

    /// What the statistics of `partition` say about its rows under `filters`; `None` when
    /// they are unknown.
    fn partition_filter_result(
        &self,
        partition: &Partition,
        filters: &[(PartitionColumn, &TableFilter)],
    ) -> Option<FilterPropagateResult> {
        let settings = super::DivisionSettings::from_client(self.optimizer.context());
        let mut result = FilterPropagateResult::FilterAlwaysTrue;
        for (column, filter) in filters {
            let stats = partition.column_statistics(column)?;
            if !partition.min_max_is_exact(column) || partition.has_pending_writes() {
                return Some(FilterPropagateResult::NoPruningPossible);
            }
            let mut column_result = filter.check_statistics(&stats);
            if column_result == FilterPropagateResult::NoPruningPossible
                && let TableFilter::Expression(filter) = filter
                && let Some(predicate) = filter
                    .bound_predicate()
                    .and_then(|expr| expr.downcast_ref::<Expression>())
            {
                column_result = super::check_scan_filter(predicate, std::slice::from_ref(&stats), settings);
            }
            if column_result == FilterPropagateResult::FilterAlwaysFalse {
                return Some(column_result);
            }
            if column_result != FilterPropagateResult::FilterAlwaysTrue {
                result = column_result;
            }
        }
        Some(result)
    }
}
