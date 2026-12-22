//! Scanning a table's row groups in the order of a column's statistics (DuckDB's
//! `RowGroupReorderer`).
//!
//! An `ORDER BY column LIMIT n` scans the row groups whose minimum (ascending) or maximum
//! (descending) comes first before the others, so the Top-N boundary tightens early and
//! the zone maps of the remaining row groups prune them. Row groups that cannot hold any
//! of the first `n` rows, because the row groups before them already hold `n` qualifying
//! rows, are left out; row groups that an `OFFSET` skips entirely are left out as well.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use roastedduck_common::Result;
use roastedduck_row::sort::{NullOrder, OrderType};
use roastedduck_types::Value;

use super::partition_stats::PartitionStatistics;
use super::row_group::RowGroup;
use super::segment_tree::SegmentNode;
use crate::statistics::BaseStatistics;
use crate::transaction::TransactionData;

/// The statistic that orders the row groups.
pub use crate::generated::enums::OrderByStatistics;

impl OrderByStatistics {
    fn opposite(self) -> Self {
        match self {
            Self::Min => Self::Max,
            Self::Max => Self::Min,
        }
    }
}

/// How the statistics of the order column are read.
pub use crate::generated::enums::OrderByColumnType;

/// The order a scan reads its row groups in (DuckDB's `RowGroupOrderOptions`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowGroupOrderOptions {
    /// The physical index of the order column.
    pub column: usize,
    pub order_by: OrderByStatistics,
    pub order_type: OrderType,
    pub null_order: NullOrder,
    pub column_type: OrderByColumnType,
    /// LIMIT plus OFFSET, if the rows above the scan are limited.
    pub row_limit: Option<u64>,
    /// Row groups the OFFSET skips entirely.
    pub row_group_offset: u64,
    /// NULL-only row groups the OFFSET skips (`NULLS FIRST`).
    pub leading_null_group_offset: u64,
    /// The first row ids of all row groups the OFFSET skips. DuckDB only has their numbers,
    /// and skips others when row groups are added between planning and the scan.
    pub skipped_row_groups: BTreeSet<u64>,
}

impl roastedduck_serde::SerializeObject for RowGroupOrderOptions {
    /// `RowGroupOrderOptions::Serialize`; the order is written as DuckDB's `OrderType` and
    /// `OrderByNullType`.
    fn serialize_fields(
        &self,
        serializer: &mut dyn roastedduck_serde::Serializer,
    ) -> roastedduck_common::Result<()> {
        let (order_type, order_number) = match self.order_type {
            OrderType::Ascending => ("ASCENDING", 2),
            OrderType::Descending => ("DESCENDING", 3),
        };
        let (null_order, null_number) = match self.null_order {
            NullOrder::NullsFirst => ("NULLS FIRST", 2),
            NullOrder::NullsLast => ("NULLS LAST", 3),
        };
        serializer.write_property(100, "column_idx", &super::StorageIndex::new(self.column as u64))?;
        serializer.write_property(101, "order_by", &self.order_by)?;
        serializer.on_property_begin(102, "order_type");
        roastedduck_serde::write_enum(serializer, order_type, |serializer| {
            serializer.write_u8(order_number);
        });
        serializer.on_property_end();
        serializer.on_property_begin(103, "null_order");
        roastedduck_serde::write_enum(serializer, null_order, |serializer| {
            serializer.write_u8(null_number);
        });
        serializer.on_property_end();
        serializer.write_property(104, "column_type", &self.column_type)?;
        serializer.write_property(105, "row_limit", &roastedduck_serde::OptionalIdx(self.row_limit))?;
        serializer.write_property_with_default(106, "row_group_offset", &self.row_group_offset)?;
        serializer.write_property_with_default(
            107,
            "leading_null_group_offset",
            &self.leading_null_group_offset,
        )
    }
}

impl roastedduck_serde::DeserializeObject for RowGroupOrderOptions {
    fn deserialize_fields(d: &mut dyn roastedduck_serde::Deserializer) -> roastedduck_common::Result<Self> {
        let column: super::StorageIndex = d.read_property(100, "column_idx")?;
        let order_by = d.read_property(101, "order_by")?;
        let order_type = match d.read_property::<roastedduck_ast::OrderType>(102, "order_type")? {
            roastedduck_ast::OrderType::Ascending => OrderType::Ascending,
            roastedduck_ast::OrderType::Descending => OrderType::Descending,
            _ => return Err(roastedduck_common::Error::serialization("Missing scan order")),
        };
        let null_order = match d.read_property::<roastedduck_ast::OrderByNullType>(103, "null_order")? {
            roastedduck_ast::OrderByNullType::NullsFirst => NullOrder::NullsFirst,
            roastedduck_ast::OrderByNullType::NullsLast => NullOrder::NullsLast,
            _ => {
                return Err(roastedduck_common::Error::serialization(
                    "Missing scan null order",
                ));
            }
        };
        Ok(Self {
            column: column.index as usize,
            order_by,
            order_type,
            null_order,
            column_type: d.read_property(104, "column_type")?,
            row_limit: d
                .read_property::<roastedduck_serde::OptionalIdx>(105, "row_limit")?
                .0,
            row_group_offset: d.read_property_with_default(106, "row_group_offset")?,
            leading_null_group_offset: d.read_property_with_default(107, "leading_null_group_offset")?,
            skipped_row_groups: BTreeSet::new(),
        })
    }
}

roastedduck_serde::impl_pointee_serde!(RowGroupOrderOptions);

/// What an OFFSET leaves of the row groups (DuckDB's `OffsetPruningResult`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OffsetPruningResult {
    /// The OFFSET still to apply to the rows of the remaining row groups.
    pub offset_remainder: u64,
    pub pruned_row_group_count: u64,
    pub leading_null_group_offset: u64,
    /// The first row ids of the row groups of both kinds.
    pub skipped_row_groups: BTreeSet<u64>,
}

/// A row group of a table for offset pruning: its row count, exact if no version
/// information can hide rows (DuckDB's `PartitionStatistics`), and the statistics of the
/// order column.
#[derive(Debug)]
pub struct RowGroupPartition {
    pub row_start: u64,
    pub count: u64,
    pub exact: bool,
    pub stats: Option<BaseStatistics>,
}

fn is_null_only(stats: &BaseStatistics) -> bool {
    !stats.can_have_no_null()
}

/// Whether `v1` comes after `v2` in the scan order (`CompareValues`); never for NULLs.
fn compare_values(v1: &Value, v2: Option<&Value>, order: OrderByStatistics) -> bool {
    let Some(v2) = v2 else {
        return false;
    };
    match v1.compare_not_distinct(v2) {
        Some(Ordering::Less) => order == OrderByStatistics::Max,
        Some(Ordering::Greater) => order == OrderByStatistics::Min,
        _ => false,
    }
}

fn equal_values(v1: &Value, v2: &Value) -> bool {
    v1.compare_not_distinct(v2) == Some(Ordering::Equal)
}

/// The minimum or maximum of `stats` (`RowGroupReorderer::RetrieveStat`); `None` when
/// unknown.
pub fn retrieve_stat(
    stats: &BaseStatistics,
    order_by: OrderByStatistics,
    column_type: OrderByColumnType,
) -> Option<Value> {
    match column_type {
        OrderByColumnType::Numeric => {
            if !stats.numeric()?.has_min_max() {
                return None;
            }
            match order_by {
                OrderByStatistics::Min => stats.numeric_min(),
                OrderByStatistics::Max => stats.numeric_max(),
            }
        }
        OrderByColumnType::String => {
            // A row group of NULLs, or with unknown bounds, cannot be ordered.
            let string = stats.string()?;
            Some(Value::blob(match order_by {
                OrderByStatistics::Min => string.min()?,
                OrderByStatistics::Max => string.max()?,
            }))
        }
    }
}

/// How many rows of a row group surely have a non-NULL order value
/// (`GetMinimumQualifyingTupleCount`).
fn minimum_qualifying_tuple_count(
    entry: &OrderedEntry,
    column_type: OrderByColumnType,
    transaction: TransactionData,
) -> Result<u64> {
    let row_group = &entry.row_group.node;
    let stats = &entry.stats;
    if !stats.can_have_null() {
        return row_group.visible_row_count(transaction, 0, row_group.count());
    }
    if !entry.has_exact_bounds {
        return Ok(0);
    }
    if column_type == OrderByColumnType::Numeric {
        let Some(numeric) = stats.numeric() else {
            return Ok(0);
        };
        if !numeric.has_min_max() {
            return Ok(0);
        }
        return Ok(if numeric.is_constant() { 1 } else { 2 });
    }
    // String bounds may be truncated: nothing is known about the values.
    Ok(0)
}

/// A row group with trustworthy statistics, keyed by its order statistic.
struct OrderedEntry {
    key: Value,
    position: usize,
    row_group: SegmentNode<RowGroup>,
    stats: BaseStatistics,
    /// Whether the transaction sees rows with the minimum and the maximum.
    has_exact_bounds: bool,
}

/// Appends the row groups of `entries` (in scan order) until the row groups before one
/// surely hold `row_limit` rows that come before all of its rows (`AddRowGroups`).
///
/// DuckDB counts a row for the bound of each earlier row group, although a deleted or
/// updated row can have left the bound behind, and counts some row groups twice. Both lose
/// rows of the result, so here only exact bounds count, and each row once.
fn add_row_groups(
    entries: &[&OrderedEntry],
    ordered: &mut Vec<usize>,
    row_limit: u64,
    column_type: OrderByColumnType,
    stat_type: OrderByStatistics,
    transaction: TransactionData,
) -> Result<()> {
    let opposite = stat_type.opposite();
    // The leading row groups that end before the current one begins: all their rows count.
    let mut ended = 0;
    let mut ended_rows = 0;
    // Of the others, the first row counts if the bound is exact and the current row group
    // starts after it.
    let mut first_rows = 0;
    let mut same_key_rows = 0;
    let first_row = |entry: &OrderedEntry| u64::from(entry.has_exact_bounds);
    for (index, entry) in entries.iter().enumerate() {
        if let Some(previous) = index.checked_sub(1).map(|index| entries[index]) {
            same_key_rows += first_row(previous);
            if !equal_values(&entry.key, &previous.key) {
                first_rows += std::mem::take(&mut same_key_rows);
            }
        }
        while ended < index {
            let earlier = entries[ended];
            let end = retrieve_stat(&earlier.stats, opposite, column_type);
            if !compare_values(&entry.key, end.as_ref(), stat_type) {
                break;
            }
            ended_rows += minimum_qualifying_tuple_count(earlier, column_type, transaction)?;
            // Its key differs from the current one, so it is among the first rows.
            first_rows -= first_row(earlier);
            ended += 1;
        }
        if ended_rows + first_rows >= row_limit {
            return Ok(());
        }
        ordered.push(entry.position);
    }
    Ok(())
}

/// The positions of the row groups of `row_groups` in the order `options` asks for
/// (`RowGroupReorderer::GetRootSegment`): NULL-only row groups and row groups without
/// usable statistics come last (`NULLS LAST`) or first (`NULLS FIRST`).
pub fn order_row_groups(
    row_groups: &[SegmentNode<RowGroup>],
    options: &RowGroupOrderOptions,
    transaction: TransactionData,
) -> Result<Vec<usize>> {
    let mut null_only = Vec::new();
    let mut ambiguous = Vec::new();
    let mut entries = Vec::new();
    let skipped = &options.skipped_row_groups;
    for (position, row_group) in row_groups.iter().enumerate() {
        if skipped.contains(&row_group.row_start) {
            continue;
        }
        let Ok(stats) = row_group.node.column_statistics(options.column) else {
            ambiguous.push(position);
            continue;
        };
        if is_null_only(&stats) {
            null_only.push(position);
            continue;
        }
        let key = retrieve_stat(&stats, options.order_by, options.column_type);
        let Some(key) =
            key.filter(|_| !(options.null_order == NullOrder::NullsFirst && stats.can_have_null()))
        else {
            // No trustworthy order statistic, or NULLs that NULLS FIRST must scan first.
            ambiguous.push(position);
            continue;
        };
        // Updates and reverted appends leave the bounds wider than the values.
        let has_exact_bounds = options.row_limit.is_some()
            && !row_group.node.has_changes()
            && PartitionStatistics::new(row_group.clone(), transaction)?.min_max_is_exact();
        entries.push(OrderedEntry {
            key,
            position,
            row_group: row_group.clone(),
            stats,
            has_exact_bounds,
        });
    }
    // Equal keys keep the storage order (a multimap's insertion order).
    entries.sort_by(|a, b| a.key.compare_not_distinct(&b.key).unwrap_or(Ordering::Equal));
    let mut scan_order: Vec<&OrderedEntry> = entries.iter().collect();
    if options.order_type == OrderType::Descending {
        scan_order.reverse();
    }
    // A plan that was read from bytes only has the numbers of skipped row groups.
    let [skipped_groups, skipped_null_groups] = if skipped.is_empty() {
        [options.row_group_offset, options.leading_null_group_offset]
    } else {
        [0, 0]
    };
    let remaining = scan_order.get(skipped_groups as usize..).unwrap_or_default();

    let mut ordered = Vec::with_capacity(row_groups.len());
    let add_ordered = |ordered: &mut Vec<usize>| -> Result<()> {
        if remaining.is_empty() {
            return Ok(());
        }
        match options.row_limit {
            Some(row_limit) => add_row_groups(
                remaining,
                ordered,
                row_limit,
                options.column_type,
                options.order_by,
                transaction,
            ),
            None => {
                ordered.extend(remaining.iter().map(|entry| entry.position));
                Ok(())
            }
        }
    };
    if options.null_order == NullOrder::NullsFirst {
        ordered.extend(null_only.iter().skip(skipped_null_groups as usize));
        ordered.extend(&ambiguous);
        add_ordered(&mut ordered)?;
    } else {
        add_ordered(&mut ordered)?;
        ordered.extend(&ambiguous);
        ordered.extend(&null_only);
    }
    Ok(ordered)
}

/// The row groups an OFFSET skips entirely, scanning in the order of `order_by` statistics
/// (`RowGroupReorderer::GetOffsetAfterPruning`).
pub fn offset_after_pruning(
    order_by: OrderByStatistics,
    column_type: OrderByColumnType,
    order_type: OrderType,
    null_order: NullOrder,
    row_offset: u64,
    partitions: Vec<RowGroupPartition>,
) -> OffsetPruningResult {
    let mut result = OffsetPruningResult {
        offset_remainder: row_offset,
        pruned_row_group_count: 0,
        leading_null_group_offset: 0,
        skipped_row_groups: BTreeSet::new(),
    };
    if partitions.iter().any(|partition| !partition.exact) {
        return result;
    }
    let mut entries = Vec::new();
    let mut encountered_maybe_null_group = false;
    for partition in partitions {
        let Some(stats) = &partition.stats else {
            return result;
        };
        if null_order == NullOrder::NullsFirst && is_null_only(stats) {
            if result.offset_remainder < partition.count {
                return result;
            }
            result.offset_remainder -= partition.count;
            result.leading_null_group_offset += 1;
            result.skipped_row_groups.insert(partition.row_start);
            continue;
        }
        let Some(value) = retrieve_stat(stats, order_by, column_type) else {
            if null_order == NullOrder::NullsLast && is_null_only(stats) {
                // Scanned after every row group with values, beyond the offset.
                continue;
            }
            if null_order == NullOrder::NullsFirst {
                encountered_maybe_null_group = true;
                continue;
            }
            return result;
        };
        if null_order == NullOrder::NullsFirst && stats.can_have_null() {
            // Scanned before the row groups without NULLs; their NULL count is unknown.
            encountered_maybe_null_group = true;
            continue;
        }
        entries.push((value, partition));
    }
    if null_order == NullOrder::NullsFirst && encountered_maybe_null_group {
        return result;
    }
    entries.sort_by(|a, b| a.0.compare_not_distinct(&b.0).unwrap_or(Ordering::Equal));
    if order_type == OrderType::Descending {
        entries.reverse();
    }
    skip_leading_row_groups(&entries, order_by, column_type, &mut result);
    result
}

/// Skips the leading row groups (in scan order) that hold only rows before the offset
/// (`FindOffsetPrunableChunks`).
fn skip_leading_row_groups(
    entries: &[(Value, RowGroupPartition)],
    order_by: OrderByStatistics,
    column_type: OrderByColumnType,
    result: &mut OffsetPruningResult,
) {
    let row_offset = result.offset_remainder;
    let end = |partition: &RowGroupPartition| {
        let stats = partition.stats.as_ref()?;
        // Only a prefix of row groups without NULLs can be skipped.
        (!stats.can_have_null()).then(|| retrieve_stat(stats, order_by.opposite(), column_type))?
    };
    let mut unresolved = entries.iter().map(|(_, partition)| partition).peekable();
    let mut seen_rows = 0;
    for (index, (key, partition)) in entries.iter().enumerate() {
        seen_rows += partition.count;
        while (result.pruned_row_group_count as usize) < index
            // Whether the row groups do not overlap.
            && let Some(earlier) =
                unresolved.next_if(|earlier| compare_values(key, end(earlier).as_ref(), order_by))
        {
            result.pruned_row_group_count += 1;
            result.offset_remainder -= earlier.count;
            result.skipped_row_groups.insert(earlier.row_start);
        }
        if seen_rows > row_offset {
            break;
        }
    }
}
