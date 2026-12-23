//! Splitting large aggregates, sorts and windows into ranges of a column (DuckDB's
//! `PartitionedExecution`).
//!
//! When the row groups of a table hardly overlap on a column, each range of that column can
//! be grouped, sorted or partitioned on its own, reading only its row groups. The operator
//! becomes a UNION ALL of one copy per range, which needs less memory at a time.

use std::cmp::Ordering;

use roastedduck_ast::OrderType;
use roastedduck_common::Result;
use roastedduck_planner::operator::LogicalGet;
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, ExpressionType, LogicalKind, LogicalOperator,
    LogicalOperatorType,
};
use roastedduck_storage::DEFAULT_ROW_GROUP_SIZE;
use roastedduck_storage::statistics::BaseStatistics;
use roastedduck_types::{ColumnIndex, LogicalTypeId, Value};

use crate::Optimizer;
use crate::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};
use crate::expression_util::compare_values;
use crate::filter_pushdown::FilterPushdown;
use crate::join_order::relation_statistics::table_column_statistics;
use crate::logical_operator_deep_copy::deep_copy;
use crate::partition_stats::{Partition, PartitionColumn, partitions};

/// The most columns to try for splitting; more would read many statistics from storage.
const MAXIMUM_COLUMNS: usize = 3;
/// The fewest row groups per thread a range should have.
const MIN_ROW_GROUPS_PER_THREAD_PER_PARTITION: usize = 32;
/// The largest part of a range's rows that may also belong to the next range.
const MAX_OVERLAP_RATIO: f64 = 0.1;
/// Smaller results are not worth splitting.
const MINIMUM_RESULT_CARDINALITY: u64 = 4_194_304;

/// Splits the operators below and including `op` that are worth it.
pub fn optimize(optimizer: &Optimizer, op: &mut LogicalOperator) -> Result<()> {
    let num_threads = optimizer
        .context()
        .function_client
        .scheduler()
        .map_or(1, |scheduler| scheduler.parallelism());
    PartitionedExecution {
        optimizer,
        num_threads,
    }
    .optimize(op)
    .map(drop)
}

/// A column the operator can be split on (`PartitionedExecutionColumn`).
struct Column {
    /// Its position among the operator's candidates.
    original_index: usize,
    binding: ColumnBinding,
    order_type: OrderType,
    /// The column in the scan, once traced there.
    source: Option<(ColumnIndex, PartitionColumn)>,
}

/// Drops candidates that are not usable (`PartitionedExecutionHandleColumnRemoval`): any
/// column of a GROUP BY or PARTITION BY will do, but an ORDER BY can only be split on what
/// precedes the first unusable one.
fn retain_columns(
    op: LogicalOperatorType,
    columns: &mut Vec<Column>,
    mut keep: impl FnMut(&mut Column) -> bool,
) {
    if op == LogicalOperatorType::LogicalOrderBy {
        let usable = columns.iter_mut().position(|column| !keep(column));
        columns.truncate(usable.unwrap_or(columns.len()));
    } else {
        columns.retain_mut(keep);
    }
}

/// The columns `op` can be split on (`PartitionedExecutionGetColumns`).
fn candidate_columns(op: &LogicalOperator) -> Vec<Column> {
    let column = |(original_index, binding, order_type)| Column {
        original_index,
        binding,
        order_type,
        source: None,
    };
    let binding = |expression: &Expression| match &expression.kind {
        ExpressionKind::ColumnRef(column) => Some(column.binding),
        _ => None,
    };
    let references = |expressions: &[Expression]| {
        expressions
            .iter()
            .filter_map(binding)
            .enumerate()
            .map(|(index, binding)| column((index, binding, OrderType::Ascending)))
            .collect()
    };
    match &op.kind {
        LogicalKind::Aggregate(aggregate) => {
            if aggregate.grouping_sets.len() > 1 || !aggregate.grouping_functions.is_empty() {
                return Vec::new();
            }
            references(&aggregate.groups)
        }
        LogicalKind::Order { orders, .. } => orders
            .iter()
            .map_while(|order| Some((binding(&order.expression)?, order.order_type)))
            .enumerate()
            .map(|(index, (binding, order_type))| column((index, binding, order_type)))
            .collect(),
        LogicalKind::Window { .. } => {
            let mut windows = op.expressions.iter().map(|expression| match &expression.kind {
                ExpressionKind::Window(window) => Some(window),
                _ => None,
            });
            let Some(Some(first)) = windows.next() else {
                return Vec::new();
            };
            if !windows.all(|window| window.is_some_and(|window| first.partitions_are_equivalent(window))) {
                return Vec::new();
            }
            references(&first.partitions)
        }
        _ => Vec::new(),
    }
}

/// Follows `columns` through projections and filters to the scan below `op`
/// (`PartitionedExecutionTraceColumns`).
fn trace_columns<'a>(op: &'a LogicalOperator, columns: &mut Vec<Column>) -> Option<&'a LogicalGet> {
    let [child] = op.children.as_slice() else {
        return None;
    };
    let mut child = child;
    let get = loop {
        match &child.kind {
            LogicalKind::Get(get) if child.children.is_empty() => break get,
            LogicalKind::Projection { .. } => {
                retain_columns(op.operator_type(), columns, |column| {
                    let source = child.expressions.get(column.binding.column_index as usize);
                    let Some(ExpressionKind::ColumnRef(source)) = source.map(|expression| &expression.kind)
                    else {
                        return false;
                    };
                    column.binding = source.binding;
                    true
                });
            }
            LogicalKind::Filter { .. } => {}
            _ => return None,
        }
        child = child.children.first()?;
    };
    retain_columns(op.operator_type(), columns, |column| {
        column.source = get
            .column_ids
            .get(column.binding.column_index as usize)
            .and_then(|index| Some((index.clone(), PartitionColumn::new(get, index)?)));
        column.source.is_some()
    });
    Some(get)
}

/// The bounds of `stats`, if they can delimit ranges (`PartitionedExecutionCanUseStats`):
/// of a number or a string without NULLs.
fn usable_bounds(stats: &BaseStatistics) -> Option<(Value, Value)> {
    if stats.can_have_null() {
        return None;
    }
    if stats.numeric().is_some() {
        return Some((stats.numeric_min()?, stats.numeric_max()?));
    }
    let string = stats.string()?;
    if stats.logical_type().id() != LogicalTypeId::Varchar {
        return None;
    }
    // A bound cut inside a multibyte character is not a string.
    Some((
        Value::try_varchar(string.min()?).ok()?,
        Value::try_varchar(string.max()?).ok()?,
    ))
}

/// The start or the end of a row group on the axis of a column's values
/// (`PartitionedExecutionStatsNode`).
struct StatsNode {
    value: Value,
    /// The row group's rows, negative at its end.
    count_delta: i64,
}

impl StatsNode {
    /// By value, the starts of row groups before the ends.
    fn compare(&self, other: &Self) -> Ordering {
        compare_values(&self.value, &other.value)
            .unwrap_or(Ordering::Equal)
            .then_with(|| other.count_delta.cmp(&self.count_delta))
    }
}

/// The bounds of every row group on each of `columns`, dropping the columns without usable
/// ones (`PartitionedExecutionCollectStatsNodes`).
fn collect_stats_nodes(
    op: LogicalOperatorType,
    columns: &mut Vec<Column>,
    partitions: &[Partition],
) -> Vec<Vec<StatsNode>> {
    let mut nodes = Vec::new();
    retain_columns(op, columns, |column| {
        if nodes.len() == MAXIMUM_COLUMNS {
            return false;
        }
        let Some((_, source)) = &column.source else {
            return false;
        };
        let column_nodes: Option<Vec<[StatsNode; 2]>> = partitions
            .iter()
            .map(|partition| {
                let (min, max) = usable_bounds(&partition.column_statistics(source)?)?;
                let count = i64::try_from(partition.count).ok()?;
                Some([
                    StatsNode {
                        value: min,
                        count_delta: count,
                    },
                    StatsNode {
                        value: max,
                        count_delta: -count,
                    },
                ])
            })
            .collect();
        let Some(column_nodes) = column_nodes else {
            return false;
        };
        let mut column_nodes: Vec<StatsNode> = column_nodes.into_iter().flatten().collect();
        column_nodes.sort_by(StatsNode::compare);
        nodes.push(column_nodes);
        true
    });
    nodes
}

/// A range being grown along the row group bounds of a column.
#[derive(Clone, Copy)]
struct RangeCursor {
    /// The next bound.
    index: usize,
    /// The rows of the row groups that started and did not end before `index`.
    overlap: i64,
    /// The rows of the row groups that start in the range.
    count: u64,
}

impl RangeCursor {
    /// The part of the range's rows that may continue after it.
    fn overlap_ratio(self) -> f64 {
        if self.count == 0 {
            1.0
        } else {
            self.overlap as f64 / self.count as f64
        }
    }

    /// Takes in bounds until `stop` holds (`PartitionedExecutionGrowPartition`).
    fn grow(&mut self, nodes: &[StatsNode], mut stop: impl FnMut(Self) -> bool) {
        while self.index < nodes.len() && !stop(*self) {
            let node = &nodes[self.index];
            self.index += 1;
            self.overlap += node.count_delta;
            self.count += u64::try_from(node.count_delta).unwrap_or(0);
        }
    }
}

/// A range of a column's values: from `min`, below `max`, both unbounded if unset
/// (`PartitionedExecutionRange`).
struct Range {
    min: Option<Value>,
    max: Option<Value>,
    count: u64,
}

/// Cuts the values of a column into ranges of at least `min_row_groups` row groups that
/// hardly share any (the loop of `PartitionedExecutionComputeRanges`).
fn compute_ranges(nodes: &[StatsNode], min_row_groups: usize) -> Vec<Range> {
    let min_count = min_row_groups as u64 * DEFAULT_ROW_GROUP_SIZE;
    let mut ranges = Vec::new();
    let mut cursor = RangeCursor {
        index: 0,
        overlap: 0,
        count: 0,
    };
    while cursor.index < nodes.len() {
        let start = cursor.index;
        cursor.count = 0;
        cursor.grow(nodes, |cursor| cursor.count >= min_count);
        cursor.grow(nodes, |cursor| cursor.overlap_ratio() <= MAX_OVERLAP_RATIO);
        if cursor.overlap != 0 {
            // Look a bit further for a bound with less overlap.
            let end = cursor.count + min_count / 2;
            let mut best = (cursor.overlap_ratio(), cursor.index);
            let mut ahead = cursor;
            let look = |cursor: RangeCursor, best: &mut (f64, usize)| {
                if cursor.overlap_ratio() < best.0 {
                    *best = (cursor.overlap_ratio(), cursor.index);
                }
            };
            ahead.grow(nodes, |cursor| {
                look(cursor, &mut best);
                cursor.count >= end
            });
            look(ahead, &mut best);
            cursor.grow(nodes, |cursor| cursor.index == best.1);
            // A range starts with a row group.
            if cursor.overlap != 0 {
                cursor.grow(nodes, |cursor| nodes[cursor.index].count_delta > 0);
            }
        }
        // Do not leave a small remainder.
        if nodes.len() - cursor.index < min_row_groups / 2 {
            cursor.grow(nodes, |_| false);
        }
        ranges.push(Range {
            min: (start != 0).then(|| nodes[start].value.clone()),
            max: nodes.get(cursor.index).map(|node| node.value.clone()),
            count: cursor.count,
        });
    }
    ranges
}

struct PartitionedExecution<'a> {
    optimizer: &'a Optimizer,
    num_threads: usize,
}

impl PartitionedExecution<'_> {
    /// Splits the operators below `op`, then `op` itself. Returns the bindings that changed,
    /// which the operators above have to follow.
    fn optimize(&self, op: &mut LogicalOperator) -> Result<Vec<ReplacementBinding>> {
        let mut replacements = Vec::new();
        for child in &mut op.children {
            replacements.extend(self.optimize(child)?);
        }
        if !replacements.is_empty() {
            let replacer = ColumnBindingReplacer {
                replacement_bindings: replacements,
            };
            replacer.visit_operator_expressions(op);
            replacements = replacer.replacement_bindings;
        }
        if op.estimate_cardinality() < MINIMUM_RESULT_CARDINALITY {
            return Ok(replacements);
        }
        let Some((column, ranges)) = self.ranges(op)? else {
            return Ok(replacements);
        };
        let Some(union) = self.split(op, column, &ranges)? else {
            return Ok(replacements);
        };
        replacements.extend(
            op.column_bindings()
                .into_iter()
                .zip(union.column_bindings())
                .map(|(old, new)| ReplacementBinding::new(old, new)),
        );
        *op = union;
        Ok(replacements)
    }

    /// The ranges to split `op` into, on the candidate column with the returned index.
    fn ranges(&self, op: &LogicalOperator) -> Result<Option<(usize, Vec<Range>)>> {
        let mut columns = candidate_columns(op);
        if columns.is_empty() {
            return Ok(None);
        }
        let Some(get) = trace_columns(op, &mut columns) else {
            return Ok(None);
        };
        if !get.is_native_table()
            && (get.function.statistics.is_none() || get.function.get_partition_stats.is_none())
        {
            return Ok(None);
        }
        // The statistics of the whole table first: they are at hand
        // (`PartitionedExecutionHandleGlobalStats`).
        let mut constant = Vec::new();
        retain_columns(op.operator_type(), &mut columns, |column| {
            let bounds = column
                .source
                .as_ref()
                .and_then(|(index, _)| table_column_statistics(self.optimizer.context(), get, index))
                .and_then(|stats| usable_bounds(&stats));
            let Some((min, max)) = bounds else {
                return false;
            };
            if compare_values(&min, &max) == Some(Ordering::Equal) {
                constant.push(column.original_index);
            }
            true
        });
        // A constant orders nothing.
        columns.retain(|column| !constant.contains(&column.original_index));
        if op.operator_type() == LogicalOperatorType::LogicalOrderBy {
            // The order of the ranges is the order of the first column.
            columns.truncate(1);
        }
        if columns.is_empty() {
            return Ok(None);
        }
        let partitions = partitions(self.optimizer, get)?;
        if partitions.len() <= 1 {
            return Ok(None);
        }
        let nodes = collect_stats_nodes(op.operator_type(), &mut columns, &partitions);
        let min_row_groups = self.num_threads * MIN_ROW_GROUPS_PER_THREAD_PER_PARTITION;
        let mut best: Option<(&Column, Vec<Range>)> = None;
        for (column, nodes) in columns.iter().zip(&nodes) {
            let ranges = compute_ranges(nodes, min_row_groups);
            if best.as_ref().is_none_or(|(_, best)| ranges.len() > best.len()) {
                best = Some((column, ranges));
            }
        }
        Ok(best
            .filter(|(_, ranges)| ranges.len() >= 2)
            .map(|(column, mut ranges)| {
                if column.order_type == OrderType::Descending {
                    ranges.reverse();
                }
                (column.original_index, ranges)
            }))
    }

    /// The UNION ALL of a copy of `op` per range of candidate column `column`
    /// (`PartitionedExecutionSplitPipeline`); `None` when the existing filters leave fewer
    /// than two of them.
    fn split(
        &self,
        op: &LogicalOperator,
        column: usize,
        ranges: &[Range],
    ) -> Result<Option<LogicalOperator>> {
        let mut children = Vec::with_capacity(ranges.len());
        for range in ranges {
            let Some(mut copy) = deep_copy(self.optimizer, op) else {
                return Ok(None);
            };
            let Some(binding) = candidate_columns(&copy).get(column).map(|column| column.binding) else {
                return Ok(None);
            };
            let bound = |comparison, value: &Value| {
                Expression::comparison(
                    comparison,
                    Expression::column_ref("", value.logical_type().clone(), binding, 0),
                    Expression::constant(value.clone()),
                )
            };
            let mut filters = Vec::with_capacity(2);
            filters.extend(
                range
                    .min
                    .as_ref()
                    .map(|min| bound(ExpressionType::CompareGreaterthanorequalto, min)),
            );
            filters.extend(
                range
                    .max
                    .as_ref()
                    .map(|max| bound(ExpressionType::CompareLessthan, max)),
            );
            let filter = LogicalOperator::new(LogicalKind::Filter {
                projection_map: Vec::new(),
            })
            .with_expressions(filters)
            .with_children(std::mem::take(&mut copy.children));
            copy.children = vec![filter];
            let mut copy = FilterPushdown::new(self.optimizer, false).rewrite(copy)?;
            let mut leaf = &mut copy;
            while !leaf.children.is_empty() {
                leaf = &mut leaf.children[0];
            }
            if leaf.operator_type() == LogicalOperatorType::LogicalEmptyResult {
                // The existing filters exclude the range.
                continue;
            }
            leaf.estimated_cardinality = Some(range.count);
            children.push(copy);
        }
        if children.len() < 2 {
            return Ok(None);
        }
        let union = LogicalKind::SetOperation {
            operator_type: LogicalOperatorType::LogicalUnion,
            table_index: self.optimizer.generate_table_index(),
            column_count: op.column_bindings().len() as u64,
            setop_all: true,
            allow_out_of_order: op.operator_type() != LogicalOperatorType::LogicalOrderBy,
        };
        Ok(Some(LogicalOperator::new(union).with_children(children)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bounds of row groups `(min, max)` of full size.
    fn nodes(row_groups: &[(i64, i64)]) -> Vec<StatsNode> {
        let count_delta = DEFAULT_ROW_GROUP_SIZE as i64;
        let mut nodes: Vec<StatsNode> = row_groups
            .iter()
            .flat_map(|&(min, max)| {
                [
                    StatsNode {
                        value: Value::bigint(min),
                        count_delta,
                    },
                    StatsNode {
                        value: Value::bigint(max),
                        count_delta: -count_delta,
                    },
                ]
            })
            .collect();
        nodes.sort_by(StatsNode::compare);
        nodes
    }

    #[test]
    fn disjoint_row_groups_split_at_their_starts() {
        let row_groups: Vec<_> = (0..64).map(|group| (group * 10, group * 10 + 9)).collect();
        let ranges = compute_ranges(&nodes(&row_groups), 32);
        assert_eq!(ranges.len(), 2);
        assert_eq!(ranges[0].min, None);
        assert_eq!(ranges[0].max, Some(Value::bigint(320)));
        assert_eq!(ranges[1].min, Some(Value::bigint(320)));
        assert_eq!(ranges[1].max, None);
        assert_eq!(ranges[0].count + ranges[1].count, 64 * DEFAULT_ROW_GROUP_SIZE);
    }

    #[test]
    fn overlapping_row_groups_stay_together() {
        let ranges = compute_ranges(&nodes(&[(0, 9); 64]), 32);
        assert_eq!(ranges.len(), 1);
        assert!(ranges[0].min.is_none() && ranges[0].max.is_none());
    }
}
