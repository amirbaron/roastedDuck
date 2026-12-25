//! What the optimizer may know of a row group without scanning it (DuckDB's
//! `RowGroup::GetPartitionStats` and `DuckDBPartitionRowGroup`).

use std::sync::Arc;

use roastedduck_common::Result;

use super::row_group::RowGroup;
use super::row_group_collection::RowGroupCollection;
use super::segment_tree::SegmentNode;
use crate::statistics::BaseStatistics;
use crate::transaction::TransactionData;

/// A row group as a partition of its table (`PartitionStatistics`).
#[derive(Clone, Debug)]
pub struct PartitionStatistics {
    /// The id of the first row.
    pub row_start: u64,
    /// The rows the transaction sees.
    pub count: u64,
    /// Whether `count` cannot change before the transaction scans the row group
    /// (`CountType::COUNT_EXACT`).
    pub count_is_exact: bool,
    row_group: Arc<RowGroup>,
    min_max_is_exact: bool,
}

impl PartitionStatistics {
    /// The statistics of `node` as `transaction` sees it (`RowGroup::GetPartitionStats`).
    /// Deletes that were not read from the file yet are not read for this.
    pub(super) fn new(node: SegmentNode<RowGroup>, transaction: TransactionData) -> Result<Self> {
        let row_start = node.row_start;
        let row_group = node.node;
        let total = row_group.count();
        if row_group.has_unloaded_deletes() {
            return Ok(Self {
                row_start,
                count: total,
                count_is_exact: false,
                row_group,
                min_max_is_exact: false,
            });
        }
        let (count, uncommitted, deletes) = match row_group.version_info_if_loaded() {
            Some(info) => (
                row_group.visible_row_count(transaction, 0, total)?,
                info.has_uncommitted_changes(total),
                info.has_deletes(),
            ),
            None => (total, false, false),
        };
        Ok(Self {
            row_start,
            count,
            count_is_exact: !uncommitted,
            row_group,
            min_max_is_exact: count == total && !deletes,
        })
    }

    /// The statistics of physical column `column`.
    pub fn column_statistics(&self, column: usize) -> Option<BaseStatistics> {
        self.row_group.column_statistics(column).ok()
    }

    /// Whether the transaction sees every row the statistics cover (`MinMaxIsExact`).
    pub const fn min_max_is_exact(&self) -> bool {
        self.min_max_is_exact
    }

    /// Whether the row group has changes no checkpoint has written (`HasPendingWrites`):
    /// an update or a reverted append leaves bounds wider than the values.
    pub fn has_pending_writes(&self) -> bool {
        self.row_group.has_changes()
    }
}

impl RowGroupCollection {
    /// Every row group as `transaction` sees it (`GetPartitionStats`).
    pub fn partition_stats(&self, transaction: TransactionData) -> Result<Vec<PartitionStatistics>> {
        self.row_groups()
            .tree()
            .nodes()
            .into_iter()
            .map(|node| PartitionStatistics::new(node, transaction))
            .collect()
    }
}
