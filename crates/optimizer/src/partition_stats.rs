//! The partitions of a scan and their statistics (DuckDB's
//! `TableFunction::get_partition_stats`), for table scans and table functions alike.

use std::sync::Arc;

use roastedduck_catalog::EntryKind;
use roastedduck_common::Result;
use roastedduck_function::PartitionRowGroup;
use roastedduck_planner::operator::LogicalGet;
use roastedduck_storage::StorageIndex;
use roastedduck_storage::statistics::BaseStatistics;
use roastedduck_storage::table::PartitionStatistics;
use roastedduck_types::{ColumnIndex, VIRTUAL_COLUMN_START};

use crate::Optimizer;

/// A column whose partition statistics can be looked up (DuckDB's `StorageIndex`).
#[derive(Clone, Debug)]
pub struct PartitionColumn {
    /// The physical column of a table, or the column of a table function.
    pub index: usize,
    /// The field the scan extracts from the column, if any.
    extract: Option<StorageIndex>,
}

impl PartitionColumn {
    /// `LogicalGet::TryGetStorageIndex`: row ids, virtual columns and generated columns
    /// have no statistics.
    pub fn new(get: &LogicalGet, column: &ColumnIndex) -> Option<Self> {
        let index = Self::root(get, column.index)?.index;
        let extract = if column.is_pushdown_extract() {
            let field = column.child_indexes.first()?;
            Some(StorageIndex::from_column_index(field, field.index))
        } else {
            None
        };
        Some(Self { index, extract })
    }

    /// The whole column `column` of the scanned table or table function.
    pub fn root(get: &LogicalGet, column: u64) -> Option<Self> {
        if column >= VIRTUAL_COLUMN_START {
            return None;
        }
        let mut index = usize::try_from(column).ok()?;
        if let Some(entry) = &get.table
            && let EntryKind::Table(table) = &entry.kind
        {
            index = table.logical_to_physical(index)?;
        }
        Some(Self { index, extract: None })
    }
}

enum Source {
    Table(PartitionStatistics),
    /// `None` when only the row count is known.
    Function(Option<Arc<dyn PartitionRowGroup>>),
}

/// One partition of a scan (`PartitionStatistics`).
pub struct Partition {
    pub count: u64,
    /// `CountType::COUNT_EXACT`.
    pub count_is_exact: bool,
    source: Source,
}

impl Partition {
    /// `PartitionRowGroup::GetColumnStatistics`.
    pub fn column_statistics(&self, column: &PartitionColumn) -> Option<BaseStatistics> {
        let stats = match &self.source {
            Source::Table(partition) => partition.column_statistics(column.index)?,
            Source::Function(row_group) => *row_group
                .as_ref()?
                .column_statistics(column.index as u64)?
                .downcast::<BaseStatistics>()
                .ok()?,
        };
        match &column.extract {
            Some(field) => stats.pushdown_extract(field),
            None => Some(stats),
        }
    }

    /// `PartitionRowGroup::MinMaxIsExact`.
    pub fn min_max_is_exact(&self, column: &PartitionColumn) -> bool {
        match &self.source {
            Source::Table(partition) => partition.min_max_is_exact(),
            Source::Function(row_group) => row_group
                .as_ref()
                .is_some_and(|row_group| row_group.min_max_is_exact(column.index as u64)),
        }
    }

    /// The id of the first row in a table.
    pub const fn row_start(&self) -> Option<u64> {
        match &self.source {
            Source::Table(partition) => Some(partition.row_start),
            Source::Function(_) => None,
        }
    }

    /// `PartitionRowGroup::HasPendingWrites`; files have none.
    pub fn has_pending_writes(&self) -> bool {
        match &self.source {
            Source::Table(partition) => partition.has_pending_writes(),
            Source::Function(_) => false,
        }
    }
}

/// The partitions `get` scans; empty when they are unknown. Rows the transaction added
/// itself are partitions of a table, too (`DataTable::GetPartitionStats`).
pub fn partitions(optimizer: &Optimizer, get: &LogicalGet) -> Result<Vec<Partition>> {
    if !get.is_native_table() {
        let Some(partition_stats) = &get.function.get_partition_stats else {
            return Ok(Vec::new());
        };
        return Ok(partition_stats(get.bind_data.as_deref())
            .into_iter()
            .map(|partition| Partition {
                count: partition.count,
                count_is_exact: partition.exact,
                source: Source::Function(partition.row_group),
            })
            .collect());
    }
    let Some(entry) = &get.table else {
        return Ok(Vec::new());
    };
    let EntryKind::Table(table) = &entry.kind else {
        return Ok(Vec::new());
    };
    let Some(storage) = &table.storage else {
        return Ok(Vec::new());
    };
    let transaction = &optimizer.context().transaction;
    let snapshot = transaction.snapshot(storage.database());
    let mut stats = storage.row_groups().partition_stats(snapshot)?;
    if let Some(local) = transaction.local_storage().storage(storage) {
        stats.extend(local.collection().partition_stats(snapshot)?);
    }
    Ok(stats
        .into_iter()
        .map(|partition| Partition {
            count: partition.count,
            count_is_exact: partition.count_is_exact,
            source: Source::Table(partition),
        })
        .collect())
}
