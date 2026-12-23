//! The row groups of a table or of transaction-local storage (DuckDB's
//! `RowGroupCollection`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, Vector};

use super::chunk_info::{InsertedScanType, ScanOptions, UpdateScanType};
use super::column_data::{ColumnData, ColumnDataType, ColumnScanState};
use super::row_group::{
    ColumnSource, DeleteRecord, RowGroup, RowGroupAppendState, TableScanType, UpdateRecord,
};
use super::row_group_reorderer::{RowGroupOrderOptions, order_row_groups};
use super::scan_state::{CollectionScanState, ParallelCollectionScanState, ScanFilterInfo, StorageIndex};
use super::segment_tree::{SegmentNode, SegmentTree};
use crate::checkpoint::pointers::PersistentCollectionData;
use crate::data_table::TableIoManager;
use crate::statistics::{BaseStatistics, DistinctStatistics, StatsMergeType};
use crate::transaction::TransactionData;
use crate::{MAX_ROW_ID, VECTOR_SIZE};

/// The row groups of a collection, starting at row id `base_row_id`.
#[derive(Debug)]
pub struct RowGroupSegmentTree {
    base_row_id: u64,
    tree: SegmentTree<RowGroup>,
}

impl RowGroupSegmentTree {
    pub fn new(base_row_id: u64) -> Self {
        Self {
            base_row_id,
            tree: SegmentTree::default(),
        }
    }

    pub fn base_row_id(&self) -> u64 {
        self.base_row_id
    }

    pub fn tree(&self) -> &SegmentTree<RowGroup> {
        &self.tree
    }
}

/// Whether appends start a new row group (DuckDB's `RowGroupAppendMode`), from the
/// weakest request to the strongest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RowGroupAppendMode {
    AppendToExisting,
    /// Start a new row group unless that hurts indexes.
    SuggestNew,
    RequireNew,
}

/// The state of an append to a collection (DuckDB's `TableAppendState`).
#[derive(Debug)]
pub struct TableAppendState {
    pub(crate) row_groups: Arc<RowGroupSegmentTree>,
    /// Position of the row group the append started in.
    start_row_group: usize,
    current: SegmentNode<RowGroup>,
    current_position: usize,
    row_group_append: RowGroupAppendState,
    /// First row id of the append.
    pub row_start: u64,
    /// Row id of the next appended row.
    pub current_row: u64,
    pub total_append_count: u64,
    pub(crate) transaction: TransactionData,
    /// The distinct statistics of the appended rows, merged into the collection's when
    /// the append finishes (DuckDB's thread-local `TableAppendState::stats`).
    stats: TableStatistics,
}

/// Per-column statistics of a collection (DuckDB's `TableStatistics`).
#[derive(Debug, Default, Clone)]
pub struct TableStatistics {
    pub columns: Vec<BaseStatistics>,
    /// Per column, the distinct statistics, for types that keep them (DuckDB's
    /// `ColumnStatistics::distinct_stats`).
    pub distinct: Vec<Option<DistinctStatistics>>,
    /// The table sample (`table_sample`), always empty.
    pub sample: crate::statistics::TableSample,
}

impl TableStatistics {
    pub fn empty(types: &[LogicalType]) -> Self {
        Self {
            columns: types.iter().cloned().map(BaseStatistics::create_empty).collect(),
            distinct: types.iter().map(empty_distinct).collect(),
            sample: crate::statistics::TableSample::default(),
        }
    }

    /// Merges the distinct statistics of `other` into the columns that keep them
    /// (`ColumnStatistics::Merge`'s distinct part).
    fn merge_distinct(&mut self, other: &Self) {
        for (own, theirs) in self.distinct.iter_mut().zip(&other.distinct) {
            if let (Some(own), Some(theirs)) = (own, theirs) {
                own.merge(theirs);
            }
        }
    }
}

/// Empty distinct statistics for a column of `ty`, if the type keeps them
/// (`ColumnStatistics::CreateEmptyStats`).
fn empty_distinct(ty: &LogicalType) -> Option<DistinctStatistics> {
    DistinctStatistics::type_is_supported(ty).then(DistinctStatistics::default)
}

/// Whether `ty` is or contains a VARIANT or GEOMETRY (`TypeVisitor::Contains`).
fn contains_shredded_type(ty: &LogicalType) -> bool {
    use roastedduck_types::LogicalTypeId;
    if matches!(ty.id(), LogicalTypeId::Variant | LogicalTypeId::Geometry) {
        return true;
    }
    if let Some(child) = ty.child_type() {
        return contains_shredded_type(child);
    }
    if let Some((child, _)) = ty.array_child() {
        return contains_shredded_type(child);
    }
    ty.struct_children()
        .is_some_and(|children| children.iter().any(|(_, child)| contains_shredded_type(child)))
}

/// Whether row ids of a collection starting at `row_start` are transaction-local.
fn data_type_for(row_start: u64) -> ColumnDataType {
    match row_start.cmp(&MAX_ROW_ID) {
        std::cmp::Ordering::Equal => ColumnDataType::InitialTransactionLocal,
        std::cmp::Ordering::Greater => ColumnDataType::TransactionLocal,
        std::cmp::Ordering::Less => ColumnDataType::MainTable,
    }
}

/// Whether a fetch checks row visibility (DuckDB's `FetchType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchType {
    Transactional,
    Force,
}

/// The row groups of a table.
#[derive(Debug)]
pub struct RowGroupCollection {
    io: Arc<TableIoManager>,
    types: Vec<LogicalType>,
    row_group_size: u64,
    /// The rows of the row groups, deleted ones included.
    total_rows: AtomicU64,
    /// The row id the next append gets, relative to the base row id (`next_row_id`). It
    /// exceeds `total_rows` when checkpoints dropped deleted row groups: from storage
    /// version v2.0.0 on, the row ids of the rows after them do not move (row-id gaps).
    next_row_id: AtomicU64,
    /// The bytes of transient segments appends allocated, never reduced
    /// (`allocation_size`).
    allocation_size: AtomicU64,
    /// Scans keep the tree they started with and walk it by position, so the rows at a
    /// position never change: whatever drops or merges row groups installs a new tree
    /// ([`Self::install_row_groups`]).
    row_groups: RwLock<Arc<RowGroupSegmentTree>>,
    stats: Mutex<TableStatistics>,
    append_mode: Mutex<RowGroupAppendMode>,
    /// Whether appends may go to a row group a checkpoint wrote (not for tables with
    /// shredded VARIANT or GEOMETRY columns, `can_append_to_checkpointed_row_group`).
    can_append_to_checkpointed_row_group: bool,
    /// Where the table's statistics and row group pointers are on disk, with every
    /// metadata block they span (`metadata_pointer` and `metadata_pointers`).
    metadata_pointer: Mutex<Option<TableMetadataPointer>>,
}

/// The table data a checkpoint wrote (DuckDB's `RowGroupCollection::metadata_pointer`
/// and `metadata_pointers`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableMetadataPointer {
    pub pointer: crate::metadata::MetaBlockPointer,
    /// Every metadata block the statistics and row group pointers span.
    pub blocks: Vec<crate::metadata::MetaBlockPointer>,
}

/// Applies an update to the rows of one vector of a row group.
type VectorUpdate<'a> =
    dyn Fn(&SegmentNode<RowGroup>, &DataChunk, &[i64], &mut Vec<UpdateRecord>) -> Result<()> + 'a;

impl RowGroupCollection {
    /// An empty collection whose first row id is `base_row_id`.
    pub fn new(io: Arc<TableIoManager>, types: Vec<LogicalType>, base_row_id: u64) -> Self {
        let row_group_size = io.row_group_size();
        let stats = TableStatistics::empty(&types);
        // Tables with shredded types (VARIANT / GEOMETRY) cannot append to an existing row
        // group.
        let can_append = !types.iter().any(contains_shredded_type);
        Self {
            io,
            types,
            row_group_size,
            total_rows: AtomicU64::new(0),
            next_row_id: AtomicU64::new(0),
            allocation_size: AtomicU64::new(0),
            row_groups: RwLock::new(Arc::new(RowGroupSegmentTree::new(base_row_id))),
            stats: Mutex::new(stats),
            append_mode: Mutex::new(if can_append {
                RowGroupAppendMode::AppendToExisting
            } else {
                RowGroupAppendMode::RequireNew
            }),
            can_append_to_checkpointed_row_group: can_append,
            metadata_pointer: Mutex::default(),
        }
    }

    /// Where the table data is on disk, if it was read from or written to the database
    /// file and is still current.
    pub fn metadata_pointer(&self) -> Option<TableMetadataPointer> {
        self.metadata_pointer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Records where the table data is on disk (`FinalizeCheckpoint`).
    pub fn set_metadata_pointer(&self, pointer: Option<TableMetadataPointer>) {
        *self
            .metadata_pointer
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = pointer;
    }

    /// The statistics of every column (`CopyStats`).
    pub fn statistics(&self) -> TableStatistics {
        self.stats().clone()
    }

    pub fn io(&self) -> &Arc<TableIoManager> {
        &self.io
    }

    pub fn types(&self) -> &[LogicalType] {
        &self.types
    }

    pub fn row_group_size(&self) -> u64 {
        self.row_group_size
    }

    pub fn total_rows(&self) -> u64 {
        self.total_rows.load(Ordering::Acquire)
    }

    /// The row id the next append gets, relative to the base row id (`GetNextRowId`); at
    /// least `total_rows`, more when the table has row-id gaps.
    pub fn next_row_id(&self) -> u64 {
        self.next_row_id.load(Ordering::Acquire)
    }

    /// The bytes appends allocated for transient segments (`GetAllocationSize`).
    pub fn allocation_size(&self) -> u64 {
        self.allocation_size.load(Ordering::Acquire)
    }

    /// The current row groups.
    /// Every segment of every column (DuckDB's `RowGroupCollection::GetColumnSegmentInfo`).
    pub fn column_segment_info(
        &self,
        options: crate::table::column_data::ColumnSegmentInfoScanOptions,
    ) -> Result<Vec<crate::table::column_data::ColumnSegmentInfo>> {
        let mut result = Vec::new();
        for (index, node) in self.row_groups().tree().nodes().iter().enumerate() {
            for column_index in 0..node.node.column_count() {
                // `RowGroup::GetColumnSegmentInfo`: `loaded_segments_only` skips columns
                // that are not loaded yet.
                if options.loaded_segments_only && !node.node.column_object_exists(column_index) {
                    continue;
                }
                let column = node.node.column(column_index)?;
                let mut path = vec![column_index as u64];
                column.column_segment_info(index as u64, &mut path, &mut result, options)?;
            }
        }
        Ok(result)
    }

    pub fn row_groups(&self) -> Arc<RowGroupSegmentTree> {
        Arc::clone(&self.row_groups.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// The row groups with the row id after their last row, which a scan starting now ends
    /// at. Both are read together: the end of one tree would cut a scan of another short.
    fn row_groups_and_end(&self) -> (Arc<RowGroupSegmentTree>, u64) {
        let row_groups = self.row_groups.read().unwrap_or_else(PoisonError::into_inner);
        let end = row_groups.base_row_id + self.next_row_id();
        (Arc::clone(&row_groups), end)
    }

    /// Makes the collection consist of `nodes`, holding `total_rows` rows up to the row id
    /// `next_row_id` relative to the base row id (`SetRowGroups`). Running scans keep the
    /// row groups they started with. The caller holds off appends.
    pub(crate) fn install_row_groups(
        &self,
        nodes: Vec<SegmentNode<RowGroup>>,
        total_rows: u64,
        next_row_id: u64,
    ) {
        debug_assert!(next_row_id >= total_rows);
        let mut row_groups = self.row_groups.write().unwrap_or_else(PoisonError::into_inner);
        self.total_rows.store(total_rows, Ordering::Release);
        self.next_row_id.store(next_row_id, Ordering::Release);
        let installed = RowGroupSegmentTree {
            base_row_id: row_groups.base_row_id,
            tree: SegmentTree::from(nodes),
        };
        let replaced = std::mem::replace(&mut *row_groups, Arc::new(installed));
        drop(row_groups);
        // Dropping the last handle frees every replaced row group: not under the lock.
        drop(replaced);
    }

    pub fn row_group_count(&self) -> usize {
        self.row_groups().tree.len()
    }

    /// The row groups holding rows; an append starts its row group before its first
    /// row, which DuckDB's lazily initialized appends do not.
    pub fn filled_row_group_count(&self) -> usize {
        let row_groups = self.row_groups();
        (0..row_groups.tree.len())
            .filter(|&index| {
                row_groups
                    .tree
                    .get(index)
                    .is_some_and(|node| node.node.count() > 0)
            })
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.row_groups().tree.is_empty()
    }

    fn stats(&self) -> MutexGuard<'_, TableStatistics> {
        self.stats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A copy of the statistics of column `column`, with the distinct count its distinct
    /// statistics estimate (`CopyStats`).
    pub fn column_statistics(&self, column: usize) -> Option<BaseStatistics> {
        let stats = self.stats();
        let mut result = stats.columns.get(column).cloned()?;
        if let Some(Some(distinct)) = stats.distinct.get(column) {
            result.set_distinct_count(distinct.count());
        }
        Some(result)
    }

    /// The distinct statistics of every column (for checkpoints).
    pub fn distinct_statistics(&self) -> Vec<Option<DistinctStatistics>> {
        self.stats().distinct.clone()
    }

    /// Replaces the distinct statistics of `column` (`SetDistinct`).
    pub fn set_distinct(&self, column: usize, distinct: Option<DistinctStatistics>) {
        if let Some(slot) = self.stats().distinct.get_mut(column) {
            *slot = distinct;
        }
    }

    /// Replaces the table statistics.
    pub fn set_statistics(&self, stats: TableStatistics) {
        *self.stats() = stats;
    }

    /// `SetRowGroupAppendMode`: `SuggestNew` becomes `RequireNew` when appends cannot
    /// go to checkpointed row groups. A stronger request stays until a new row group
    /// starts: a checkpoint that finishes suggests one while a commit may already require
    /// one, and rows appended to a row group the checkpoint wrote would be missing from
    /// the statistics it installs.
    pub fn set_append_mode(&self, mode: RowGroupAppendMode) {
        let mode = if mode == RowGroupAppendMode::SuggestNew && !self.can_append_to_checkpointed_row_group {
            RowGroupAppendMode::RequireNew
        } else {
            mode
        };
        let mut current = self.append_mode.lock().unwrap_or_else(PoisonError::into_inner);
        *current = mode.max(*current);
    }

    fn append_mode(&self) -> RowGroupAppendMode {
        *self.append_mode.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Appends an empty row group starting at row id `start_row` (`AppendRowGroup`).
    fn append_row_group(&self, row_groups: &RowGroupSegmentTree, start_row: u64) -> SegmentNode<RowGroup> {
        let row_group = Arc::new(RowGroup::new_empty(
            &self.io,
            &self.types,
            data_type_for(start_row),
        ));
        row_groups.tree.push(start_row, Arc::clone(&row_group));
        *self.append_mode.lock().unwrap_or_else(PoisonError::into_inner) =
            RowGroupAppendMode::AppendToExisting;
        SegmentNode {
            row_start: start_row,
            node: row_group,
        }
    }

    /// Adds an existing row group at the end of the collection, after the last row id.
    pub fn append_existing_row_group(&self, row_group: Arc<RowGroup>) {
        let start = self.row_groups().base_row_id + self.next_row_id();
        self.push_existing_row_group(row_group, start);
    }

    /// Adds an existing row group starting at row id `row_start` at the end of the
    /// collection (`RowGroupSegmentTree::LoadSegment`, which places a checkpointed row
    /// group at its stored `row_start`). Row ids between the previous row group and
    /// `row_start` are a gap: no row has them.
    pub fn append_existing_row_group_at(&self, row_group: Arc<RowGroup>, row_start: u64) -> Result<()> {
        let row_groups = self.row_groups();
        let end = row_groups.base_row_id + self.next_row_id();
        if row_start < end {
            return Err(Error::new(
                roastedduck_common::ErrorKind::DataCorruption,
                format!(
                    "corrupt database file - row group starting at row {row_start} overlaps the rows before it, \
                     which end at row {end}"
                ),
            ));
        }
        self.push_existing_row_group(row_group, row_start);
        Ok(())
    }

    fn push_existing_row_group(&self, row_group: Arc<RowGroup>, row_start: u64) {
        let row_groups = self.row_groups();
        let count = row_group.count();
        self.total_rows.fetch_add(count, Ordering::AcqRel);
        self.next_row_id
            .store(row_start + count - row_groups.base_row_id, Ordering::Release);
        {
            let mut stats = self.stats();
            // Statistics of a whole row group are merged from its columns.
            let _ = row_group.merge_into_statistics(&mut stats.columns);
        }
        row_groups.tree.push(row_start, row_group);
    }

    /// Sets the row id the next append gets, read with a checkpoint (`next_row_id`): at
    /// least the end of the last row group.
    pub fn set_next_row_id(&self, next_row_id: u64) -> Result<()> {
        let current = self.next_row_id();
        if next_row_id < current {
            return Err(Error::new(
                roastedduck_common::ErrorKind::DataCorruption,
                format!(
                    "corrupt database file - next row id {next_row_id} is lower than the end of the last row \
                     group {current}"
                ),
            ));
        }
        self.next_row_id.store(next_row_id, Ordering::Release);
        Ok(())
    }

    // ----------------------------------------------------------------------------------
    // Scans
    // ----------------------------------------------------------------------------------

    /// Starts a scan of the whole collection (`InitializeScan`).
    pub fn initialize_scan(
        &self,
        state: &mut CollectionScanState,
        column_ids: &[StorageIndex],
        filters: &mut ScanFilterInfo,
    ) -> Result<()> {
        let (row_groups, end) = self.row_groups_and_end();
        state.max_row = end;
        state.column_scans = RowGroup::column_scan_states(&self.types, column_ids, state.casts.as_ref())?;
        ColumnScanState::set_force_fetch_row_all(&mut state.column_scans, state.force_fetch_row);
        state.row_group = None;
        let mut position = 0;
        while let Some(node) = row_groups.tree.get(position) {
            if node
                .node
                .initialize_scan(state, column_ids, filters, node.row_start, 0)?
            {
                state.row_group = Some((position, node));
                break;
            }
            position += 1;
        }
        state.row_groups = Some(row_groups);
        Ok(())
    }

    /// Starts a scan of rows `start_row..end_row` (`InitializeScanWithOffset`).
    pub fn initialize_scan_with_offset(
        &self,
        state: &mut CollectionScanState,
        column_ids: &[StorageIndex],
        filters: &mut ScanFilterInfo,
        start_row: u64,
        end_row: u64,
    ) -> Result<()> {
        let row_groups = self.row_groups();
        state.max_row = end_row;
        state.column_scans = RowGroup::column_scan_states(&self.types, column_ids, state.casts.as_ref())?;
        ColumnScanState::set_force_fetch_row_all(&mut state.column_scans, state.force_fetch_row);
        let (position, node) = row_groups
            .tree
            .find(start_row)
            .ok_or_else(|| Error::internal("Failed to initialize row group scan with offset"))?;
        let vector = ((start_row - node.row_start) / VECTOR_SIZE) as usize;
        if !node
            .node
            .initialize_scan(state, column_ids, filters, node.row_start, vector)?
        {
            return Err(Error::internal("Failed to initialize row group scan with offset"));
        }
        state.row_group = Some((position, node));
        state.row_groups = Some(row_groups);
        Ok(())
    }

    /// Scans the next chunk visible under `options`; returns `false` when the scan is
    /// exhausted (`CollectionScanState::Scan`).
    pub fn scan(
        options: ScanOptions,
        state: &mut CollectionScanState,
        column_ids: &[StorageIndex],
        filters: &mut ScanFilterInfo,
        result: &mut DataChunk,
    ) -> Result<bool> {
        while let Some((position, node)) = state.row_group.clone() {
            node.node
                .scan(options, state, column_ids, filters, node.row_start, result)?;
            if !result.is_empty() {
                return Ok(true);
            }
            if state.max_row <= node.row_end() {
                state.row_group = None;
                return Ok(false);
            }
            let Some(row_groups) = state.row_groups.clone() else {
                state.row_group = None;
                return Ok(false);
            };
            let mut next = position + 1;
            state.row_group = None;
            while let Some(candidate) = row_groups.tree.get(next) {
                if candidate.row_start >= state.max_row {
                    break;
                }
                if candidate
                    .node
                    .initialize_scan(state, column_ids, filters, candidate.row_start, 0)?
                {
                    state.row_group = Some((next, candidate));
                    break;
                }
                next += 1;
            }
        }
        Ok(false)
    }

    /// Scans with one of the transaction-less scan types.
    pub fn scan_all(
        &self,
        scan_type: TableScanType,
        transaction: TransactionData,
        state: &mut CollectionScanState,
        column_ids: &[StorageIndex],
        filters: &mut ScanFilterInfo,
        result: &mut DataChunk,
    ) -> Result<bool> {
        Self::scan(
            RowGroup::scan_options(scan_type, transaction),
            state,
            column_ids,
            filters,
            result,
        )
    }

    /// Prepares a parallel scan (`InitializeParallelScan`), reading the row groups in the
    /// order of `order`'s column statistics if given (`RowGroupReorderer`).
    pub fn initialize_parallel_scan(
        &self,
        state: &ParallelCollectionScanState,
        order: Option<(&RowGroupOrderOptions, TransactionData)>,
    ) -> Result<()> {
        let (row_groups, end) = self.row_groups_and_end();
        let mut inner = state.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.max_row = end;
        inner.order = order
            .map(|(options, transaction)| order_row_groups(&row_groups.tree.nodes(), options, transaction))
            .transpose()?;
        inner.row_groups = Some(row_groups);
        inner.next_row_group = 0;
        inner.vector_index = 0;
        inner.batch_index = 0;
        inner.processed_rows = 0;
        Ok(())
    }

    /// Hands the next row group of a parallel scan to `scan_state`; returns `false` when
    /// none is left (`NextParallelScan`).
    pub fn next_parallel_scan(
        &self,
        state: &ParallelCollectionScanState,
        scan_state: &mut CollectionScanState,
        column_ids: &[StorageIndex],
        filters: &mut ScanFilterInfo,
    ) -> Result<bool> {
        self.assign_parallel_scan(None, state, scan_state, column_ids, filters)
    }

    pub(crate) fn assign_parallel_scan(
        &self,
        numbering: Option<(TransactionData, &AtomicU64)>,
        state: &ParallelCollectionScanState,
        scan_state: &mut CollectionScanState,
        column_ids: &[StorageIndex],
        filters: &mut ScanFilterInfo,
    ) -> Result<bool> {
        loop {
            let (position, node, max_row, row_groups, vector_index) = {
                let mut inner = state.inner.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(row_groups) = inner.row_groups.clone() else {
                    return Ok(false);
                };
                let position = match &inner.order {
                    Some(order) => order.get(inner.next_row_group).copied().unwrap_or(usize::MAX),
                    None => inner.next_row_group,
                };
                let Some(node) = row_groups.tree.get(position) else {
                    scan_state.batch_index = inner.batch_index;
                    return Ok(false);
                };
                if node.node.count() == 0 || node.row_start >= inner.max_row {
                    // Empty, or appended after the scan began. In the order of the statistics
                    // it can come before row groups that are still to be scanned.
                    inner.next_row_group += 1;
                    continue;
                }
                let count = node.node.count();
                let (vector_index, max_row) = if inner.verify_parallelism {
                    // One vector per assignment.
                    let vector_index = inner.vector_index;
                    let end = (VECTOR_SIZE * (vector_index as u64 + 1)).min(count);
                    inner.vector_index += 1;
                    if inner.vector_index as u64 * VECTOR_SIZE >= count {
                        inner.next_row_group += 1;
                        inner.vector_index = 0;
                    }
                    inner.processed_rows += end - VECTOR_SIZE * vector_index as u64;
                    (vector_index, node.row_start + end)
                } else {
                    inner.next_row_group += 1;
                    inner.processed_rows += count;
                    (0, node.row_end())
                };
                inner.batch_index += 1;
                scan_state.batch_index = inner.batch_index;
                let max_row = max_row.min(inner.max_row);
                if let Some((transaction, counter)) = numbering {
                    // Reserve in assignment order while holding the scan lock.
                    // A worker may finish later than one handed a subsequent batch.
                    let start = node.row_start + vector_index as u64 * VECTOR_SIZE;
                    let count = node.node.visible_row_count(
                        transaction,
                        vector_index,
                        max_row.saturating_sub(start),
                    )?;
                    scan_state.row_number_base = counter.fetch_add(count, Ordering::Relaxed);
                }
                (position, node, max_row, row_groups, vector_index)
            };
            scan_state.max_row = max_row;
            if scan_state.column_scans.is_empty() {
                scan_state.column_scans =
                    RowGroup::column_scan_states(&self.types, column_ids, scan_state.casts.as_ref())?;
                ColumnScanState::set_force_fetch_row_all(
                    &mut scan_state.column_scans,
                    scan_state.force_fetch_row,
                );
            }
            scan_state.row_groups = Some(row_groups);
            if node
                .node
                .initialize_scan(scan_state, column_ids, filters, node.row_start, vector_index)?
            {
                scan_state.row_group = Some((position, node));
                return Ok(true);
            }
        }
    }

    // ----------------------------------------------------------------------------------
    // Fetches
    // ----------------------------------------------------------------------------------

    /// Reads the rows `row_ids` visible to the transaction (all of them with
    /// [`FetchType::Force`]) into `result` (`Fetch`).
    pub fn fetch(
        &self,
        transaction: TransactionData,
        result: &mut DataChunk,
        column_ids: &[StorageIndex],
        row_ids: &[i64],
        fetch_type: FetchType,
    ) -> Result<()> {
        let row_groups = self.row_groups();
        let mut count = 0;
        // Rows that follow each other in a row group are read together.
        let mut rows = Vec::with_capacity(row_ids.len().min(STANDARD_VECTOR_SIZE));
        let mut remaining = row_ids;
        while let Some(&first) = remaining.first() {
            let Some(node) = row_groups
                .tree
                .index_of(first as u64)
                .and_then(|index| row_groups.tree.get(index))
            else {
                remaining = &remaining[1..];
                continue;
            };
            let range = node.row_start..node.row_start + node.node.count();
            let length = remaining
                .iter()
                .take_while(|&&row_id| range.contains(&(row_id as u64)))
                .count()
                .max(1);
            let (group, rest) = remaining.split_at(length);
            remaining = rest;
            rows.clear();
            for &row_id in group {
                let row = row_id as u64 - node.row_start;
                if fetch_type == FetchType::Force || node.node.fetch(transaction, row)? {
                    rows.push(row);
                }
            }
            node.node
                .fetch_rows(transaction, column_ids, &rows, node.row_start, result, count)?;
            count += rows.len();
        }
        result.set_len(count);
        Ok(())
    }

    /// The rows `row_ids`, deleted or not, if they are a good part of one vector and in order: one
    /// scan is then faster than a read for each of them.
    pub(crate) fn fetch_part_of_vector(
        &self,
        columns: &[usize],
        row_ids: &[i64],
    ) -> Result<Option<DataChunk>> {
        let (Some(&first), Some(&last)) = (row_ids.first(), row_ids.last()) else {
            return Ok(None);
        };
        if row_ids.len() < STANDARD_VECTOR_SIZE / 8 || !row_ids.is_sorted_by(|row, next| row < next) {
            return Ok(None);
        }
        let row_groups = self.row_groups();
        let Some(node) = row_groups
            .tree
            .index_of(first as u64)
            .and_then(|index| row_groups.tree.get(index))
        else {
            return Ok(None);
        };
        let (first, last) = (first as u64 - node.row_start, last as u64 - node.row_start);
        let vector_index = first / VECTOR_SIZE;
        if last / VECTOR_SIZE != vector_index || last >= node.node.count() {
            return Ok(None);
        }
        let start = node.row_start + vector_index * VECTOR_SIZE;
        let rows: Vec<u32> = row_ids.iter().map(|&row| (row as u64 - start) as u32).collect();
        let rows = SelectionVector::new(rows);
        let columns = columns
            .iter()
            .map(|&column| node.node.select_committed(column, vector_index as usize, &rows))
            .collect::<Result<_>>()?;
        Ok(Some(DataChunk::new(columns, row_ids.len())))
    }

    /// Positions of committed-deleted rows retained by an index-build snapshot.
    /// The caller holds the table append/publication lock while classifying them.
    pub(crate) fn committed_deleted_positions(&self, row_ids: &[i64]) -> Result<Vec<u32>> {
        let row_groups = self.row_groups();
        let mut deleted = Vec::new();
        for (position, &row_id) in row_ids.iter().enumerate() {
            let node = row_groups
                .tree
                .index_of(row_id as u64)
                .and_then(|index| row_groups.tree.get(index))
                .ok_or_else(|| Error::internal("index build row disappeared during delete classification"))?;
            if node
                .node
                .version_info()?
                .is_some_and(|versions| versions.is_committed_deleted(row_id as u64 - node.row_start))
            {
                deleted.push(position as u32);
            }
        }
        Ok(deleted)
    }

    /// Whether row `row_id` is visible to the transaction (`CanFetch`).
    pub fn can_fetch(&self, transaction: TransactionData, row_id: i64) -> Result<bool> {
        let row_groups = self.row_groups();
        let Some(index) = row_groups.tree.index_of(row_id as u64) else {
            return Ok(false);
        };
        let Some(node) = row_groups.tree.get(index) else {
            return Ok(false);
        };
        node.node.fetch(transaction, row_id as u64 - node.row_start)
    }

    // ----------------------------------------------------------------------------------
    // Appends
    // ----------------------------------------------------------------------------------

    /// Starts an append (`InitializeAppend`).
    pub fn initialize_append(&self, transaction: TransactionData) -> Result<TableAppendState> {
        self.initialize_append_with_indexes(transaction, false)
    }

    /// `InitializeAppend` of a table whose indexes keep its row ids fixed
    /// (`indexes_keep_row_ids`, `VacuumIndexStrategy::KEEP_ROW_IDS`): `SuggestNew` is
    /// only honored when a vacuum can compact the row groups later, which it cannot when
    /// the indexes can neither be remapped nor rebuilt. The append starts at the next row
    /// id, after any row-id gap.
    pub fn initialize_append_with_indexes(
        &self,
        transaction: TransactionData,
        indexes_keep_row_ids: bool,
    ) -> Result<TableAppendState> {
        let row_groups = self.row_groups();
        let next_row_id = row_groups.base_row_id + self.next_row_id();
        let needs_new = match row_groups.tree.last() {
            None => true,
            // A row group that does not end at the next row id cannot take the rows.
            Some(last) if last.row_end() != next_row_id => true,
            Some(last) => match self.append_mode() {
                RowGroupAppendMode::RequireNew => true,
                RowGroupAppendMode::SuggestNew if !indexes_keep_row_ids => true,
                RowGroupAppendMode::SuggestNew | RowGroupAppendMode::AppendToExisting => {
                    last.node.count() >= self.row_group_size
                }
            },
        };
        let (position, current) = if needs_new {
            let node = self.append_row_group(&row_groups, next_row_id);
            (row_groups.tree.len() - 1, node)
        } else {
            let position = row_groups.tree.len() - 1;
            let node = row_groups
                .tree
                .last()
                .ok_or_else(|| Error::internal("collection without row groups"))?;
            (position, node)
        };
        let row_group_append = current.node.initialize_append()?;
        let row_start = next_row_id;
        Ok(TableAppendState {
            row_groups,
            start_row_group: position,
            current,
            current_position: position,
            row_group_append,
            row_start,
            current_row: row_start,
            total_append_count: 0,
            transaction,
            stats: TableStatistics::empty(&self.types),
        })
    }

    /// Appends `chunk`; returns whether a new row group was started (`Append`). The rows
    /// become visible with [`RowGroupCollection::finalize_append`].
    pub fn append(&self, chunk: &DataChunk, state: &mut TableAppendState) -> Result<bool> {
        let mut remaining = chunk.len();
        let mut offset = 0;
        let mut last_start;
        let mut new_row_group = false;
        state.total_append_count += remaining as u64;
        loop {
            last_start = offset;
            let available = self.row_group_size - state.row_group_append.offset_in_row_group;
            let append_count = (remaining as u64).min(available) as usize;
            if append_count > 0 {
                let piece = if offset == 0 && append_count == chunk.len() {
                    chunk.clone()
                } else {
                    let sel = SelectionVector::new(
                        (offset as u32..(offset + append_count) as u32).collect::<Vec<_>>(),
                    );
                    DataChunk::new(
                        chunk.columns().iter().map(|column| column.slice(&sel)).collect(),
                        append_count,
                    )
                };
                let previous_allocation_size = state.current.node.allocation_size();
                let append_stats =
                    state
                        .current
                        .node
                        .append(&mut state.row_group_append, &piece, append_count)?;
                self.allocation_size.fetch_add(
                    state
                        .current
                        .node
                        .allocation_size()
                        .saturating_sub(previous_allocation_size),
                    Ordering::AcqRel,
                );
                let mut stats = self.stats();
                for (column_stats, appended) in stats.columns.iter_mut().zip(&append_stats) {
                    column_stats.merge(appended);
                }
            }
            remaining -= append_count;
            offset += append_count;
            if remaining == 0 {
                break;
            }
            new_row_group = true;
            let next_start = state.current.row_start + state.row_group_append.offset_in_row_group;
            let node = self.append_row_group(&state.row_groups, next_start);
            state.current_position += 1;
            // DuckDB's `RowGroup::InitializeAppend` replaces the column append states before
            // it initializes the new ones: the full row group's segments are unpinned
            // before the new row group's are allocated.
            state.row_group_append.states.clear();
            state.current.node.pass_transient_to(&node.node);
            state.row_group_append = node.node.initialize_append()?;
            state.current = node;
        }
        state.current_row += chunk.len() as u64;
        // DuckDB samples the chunk after slicing off the rows that went into a full row
        // group: the rows of the last piece.
        let sampled = if last_start == 0 {
            chunk.clone()
        } else {
            let sel = SelectionVector::new((last_start as u32..chunk.len() as u32).collect::<Vec<_>>());
            DataChunk::new(
                chunk.columns().iter().map(|column| column.slice(&sel)).collect(),
                chunk.len() - last_start,
            )
        };
        for (column, distinct) in state.stats.distinct.iter_mut().enumerate() {
            if let Some(distinct) = distinct {
                distinct.update_sample(sampled.column(column), sampled.len())?;
            }
        }
        Ok(new_row_group)
    }

    /// Publishes the appended rows with insert versions of the transaction
    /// (`FinalizeAppend`).
    pub fn finalize_append(&self, transaction: TransactionData, state: &mut TableAppendState) -> Result<()> {
        let mut remaining = state.total_append_count;
        let mut position = state.start_row_group;
        while remaining > 0 {
            let Some(node) = state.row_groups.tree.get(position) else {
                break;
            };
            let append_count = remaining.min(self.row_group_size - node.node.count());
            node.node
                .append_version_info(transaction, append_count, self.row_group_size)?;
            remaining -= append_count;
            position += 1;
        }
        self.total_rows
            .fetch_add(state.total_append_count, Ordering::AcqRel);
        self.next_row_id
            .fetch_add(state.total_append_count, Ordering::AcqRel);
        state.total_append_count = 0;
        let local = std::mem::take(&mut state.stats);
        self.stats().merge_distinct(&local);
        Ok(())
    }

    /// Marks rows `row_start..row_start + count` as committed (`CommitAppend`).
    pub fn commit_append(&self, commit_id: u64, row_start: u64, count: u64) {
        self.for_each_row_group_range(row_start, count, |row_group, start, count| {
            row_group.commit_append(commit_id, start, count);
        });
    }

    /// Drops version info of fully visible appended vectors (`CleanupAppend`).
    pub fn cleanup_append(&self, lowest_transaction: u64, row_start: u64, count: u64) {
        self.for_each_row_group_range(row_start, count, |row_group, start, count| {
            row_group.cleanup_append(lowest_transaction, start, count);
        });
    }

    fn for_each_row_group_range(&self, row_start: u64, count: u64, mut f: impl FnMut(&RowGroup, u64, u64)) {
        let row_groups = self.row_groups();
        let Some((mut position, _)) = row_groups.tree.find(row_start) else {
            return;
        };
        let mut current = row_start;
        let mut remaining = count;
        while remaining > 0 {
            let Some(node) = row_groups.tree.get(position) else {
                break;
            };
            let start = current - node.row_start;
            let rows = (node.node.count() - start).min(remaining);
            f(&node.node, start, rows);
            current += rows;
            remaining -= rows;
            position += 1;
            if rows == 0 {
                break;
            }
        }
    }

    /// During a failed copy, column segments can extend past the published
    /// count of the original tail. Later row groups have no published rows.
    pub(crate) fn revert_failed_append(&self, start: u64) -> Result<()> {
        let groups = self.row_groups();
        if let Some(tail) = groups
            .tree
            .nodes()
            .into_iter()
            .rev()
            .find(|node| node.row_start < start)
            && tail.row_end() == start
        {
            tail.node.revert_append(tail.node.count())?;
        }
        self.revert_append(start)
    }

    /// Removes every row at and after `new_end` (`RevertAppendInternal`).
    pub fn revert_append(&self, new_end: u64) -> Result<()> {
        let row_groups = self.row_groups();
        let nodes = row_groups.tree.nodes();
        let Some(last) = nodes.last() else { return Ok(()) };
        // A failed append may leave an empty group starting at new_end.
        if last.row_end() <= new_end && last.row_start < new_end {
            return Ok(());
        }
        let old_count = nodes.len();
        let mut reverted = Vec::with_capacity(old_count);
        let mut total_rows = 0;
        for node in nodes {
            if node.row_start >= new_end {
                break;
            }
            if node.row_end() > new_end {
                node.node.revert_append(new_end - node.row_start)?;
            }
            total_rows += node.node.count();
            reverted.push(node);
        }
        if reverted.len() < old_count {
            // The previous tail may be checkpointed. In particular, a
            // shredded VARIANT or GEOMETRY cannot take direct appends.
            self.set_append_mode(RowGroupAppendMode::SuggestNew);
        }
        // The rows before `new_end` stay, row-id gaps included.
        self.install_row_groups(reverted, total_rows, new_end - row_groups.base_row_id);
        Ok(())
    }

    /// Moves the row groups of `other` (transaction-local data) to the end of this
    /// collection (`MergeStorage`).
    pub fn merge_storage(&self, other: &Self) -> Result<()> {
        let row_groups = self.row_groups();
        // The row groups go after the last row id, row-id gaps included.
        let mut index = row_groups.base_row_id + self.next_row_id();
        let nodes = other.row_groups().tree.nodes();
        let is_persistent = nodes.last().is_some_and(|node| node.node.is_persistent());
        for node in nodes {
            node.node.set_data_type(ColumnDataType::MainTable);
            node.node.set_has_changes();
            let count = node.node.count();
            row_groups.tree.push(index, node.node);
            index += count;
        }
        {
            let other_stats = other.stats().clone();
            let mut stats = self.stats();
            for (own, theirs) in stats.columns.iter_mut().zip(&other_stats.columns) {
                own.merge(theirs);
            }
            stats.merge_distinct(&other_stats);
        }
        self.total_rows.fetch_add(other.total_rows(), Ordering::AcqRel);
        self.next_row_id
            .store(index - row_groups.base_row_id, Ordering::Release);
        // Appends do not change a row group an optimistic write stored.
        if is_persistent {
            self.set_append_mode(RowGroupAppendMode::SuggestNew);
        }
        Ok(())
    }

    /// The leading row groups of `other` an optimistic write stored, as the commit that
    /// merges `other` into this collection logs them to the WAL: the row id of the first,
    /// their row count and their data (the `PersistentCollectionData` `MergeStorage`
    /// hands to `StorageCommitState::AddRowGroupData`). `None` when there are none, or when
    /// a column has updates, which are not logged this way.
    pub fn optimistically_written(
        &self,
        other: &Self,
    ) -> Result<Option<(u64, u64, PersistentCollectionData)>> {
        let start = self.row_groups().base_row_id + self.next_row_id();
        let mut index = start;
        let mut data = PersistentCollectionData::default();
        for node in other.row_groups().tree.nodes() {
            if !node.node.is_persistent() {
                break;
            }
            let (mut row_group, has_updates) = node.node.serialize_row_group_info(index)?;
            if has_updates {
                return Ok(None);
            }
            row_group.types.clone_from(&self.types);
            index += row_group.count;
            data.row_group_data.push(row_group);
        }
        if index == start {
            return Ok(None);
        }
        Ok(Some((start, index - start, data)))
    }

    /// A collection starting at row id `base_row_id` made of the row groups a WAL entry
    /// logged (`RowGroupCollection::Initialize` from a `PersistentCollectionData`).
    pub fn from_persistent_data(
        io: Arc<TableIoManager>,
        types: Vec<LogicalType>,
        base_row_id: u64,
        data: PersistentCollectionData,
    ) -> Result<Self> {
        let collection = Self::new(io, types, base_row_id);
        let types: Arc<[LogicalType]> = collection.types.iter().cloned().collect();
        for row_group in data.row_group_data {
            let row_group = Arc::new(RowGroup::from_persistent(
                Arc::clone(&collection.io),
                Arc::clone(&types),
                row_group.column_data,
                row_group.count,
            ));
            // The statistics of the row group's columns join the collection's.
            row_group.columns()?;
            collection.append_existing_row_group(row_group);
        }
        Ok(collection)
    }

    // ----------------------------------------------------------------------------------
    // Deletes and updates
    // ----------------------------------------------------------------------------------

    /// Deletes rows `ids` (`Delete`) and appends undo records to `records`, including
    /// changes before a later conflict. The caller must register these even on error.
    pub fn delete(
        &self,
        transaction: TransactionData,
        ids: &[i64],
        records: &mut Vec<DeleteRecord>,
    ) -> Result<u64> {
        let row_groups = self.row_groups();
        let mut deleted = 0;
        let mut position = 0;
        while position < ids.len() {
            let start = position;
            let (_, node) = row_groups
                .tree
                .find(ids[start] as u64)
                .ok_or_else(|| Error::internal("deleting a row id that does not exist"))?;
            let (row_start, row_end) = (node.row_start, node.row_end());
            position += 1;
            while position < ids.len() && (row_start..row_end).contains(&(ids[position] as u64)) {
                position += 1;
            }
            deleted += node
                .node
                .delete(transaction, &ids[start..position], row_start, records)?;
        }
        Ok(deleted)
    }

    /// Updates rows `ids` of columns `column_ids` to `updates` (`Update`). Appends
    /// undo records even on error, so the caller can register every partial write.
    pub fn update<'a>(
        &self,
        transaction: impl Into<crate::transaction::UpdateContext<'a>>,
        ids: &[i64],
        column_ids: &[usize],
        updates: &DataChunk,
        records: &mut Vec<UpdateRecord>,
    ) -> Result<()> {
        let transaction = transaction.into();
        self.update_vectors(
            ids,
            updates,
            column_ids,
            records,
            &|node, slice, slice_ids, records| {
                node.node
                    .update(transaction, slice, slice_ids, column_ids, node.row_start, records)
            },
        )
    }

    /// Updates the sub-column at `column_path` of rows `ids` to `update`
    /// (`UpdateColumn`, used by WAL replay).
    pub fn update_column<'a>(
        &self,
        transaction: impl Into<crate::transaction::UpdateContext<'a>>,
        ids: &[i64],
        column_path: &[usize],
        update: &Vector,
        records: &mut Vec<UpdateRecord>,
    ) -> Result<()> {
        let transaction = transaction.into();
        let updates = DataChunk::new(vec![update.clone()], ids.len());
        let top = column_path.first().copied().into_iter().collect::<Vec<_>>();
        self.update_vectors(
            ids,
            &updates,
            &top,
            records,
            &|node, slice, slice_ids, records| {
                node.node.update_column(
                    transaction,
                    slice.column(0),
                    slice_ids,
                    column_path,
                    node.row_start,
                    records,
                )
            },
        )
    }

    /// Splits an update into one call of `apply` per vector of rows and merges the
    /// statistics of `column_ids` afterwards.
    fn update_vectors(
        &self,
        ids: &[i64],
        updates: &DataChunk,
        column_ids: &[usize],
        records: &mut Vec<UpdateRecord>,
        apply: &VectorUpdate<'_>,
    ) -> Result<()> {
        let row_groups = self.row_groups();
        let mut position = 0;
        while position < ids.len() {
            let start = position;
            let (_, node) = row_groups
                .tree
                .find(ids[start] as u64)
                .ok_or_else(|| Error::internal("updating a row id that does not exist"))?;
            let vector_start =
                node.row_start + (ids[start] as u64 - node.row_start) / VECTOR_SIZE * VECTOR_SIZE;
            let vector_end = (vector_start + VECTOR_SIZE).min(node.row_end());
            position += 1;
            while position < ids.len() && (vector_start..vector_end).contains(&(ids[position] as u64)) {
                position += 1;
            }
            let slice = if start == 0 && position == ids.len() {
                updates.clone()
            } else {
                let sel = SelectionVector::new((start as u32..position as u32).collect::<Vec<_>>());
                DataChunk::new(
                    updates
                        .columns()
                        .iter()
                        .map(|column| column.slice(&sel))
                        .collect(),
                    position - start,
                )
            };
            apply(&node, &slice, &ids[start..position], records)?;
            let mut stats = self.stats();
            for &column in column_ids {
                // The row group's statistics count values the table's already hold: the
                // bounds widen, the totals become unknown until the next checkpoint.
                if let (Some(target), Ok(column_stats)) =
                    (stats.columns.get_mut(column), node.node.column_statistics(column))
                {
                    target.merge_with(&column_stats, StatsMergeType::ExpandBounds);
                }
            }
        }
        Ok(())
    }

    /// Rows whose delete is not committed, summed over row groups.
    pub fn committed_row_count(&self) -> Result<u64> {
        self.row_groups()
            .tree
            .nodes()
            .iter()
            .map(|node| node.node.committed_row_count())
            .sum()
    }

    // ----------------------------------------------------------------------------------
    // ALTER TABLE
    // ----------------------------------------------------------------------------------

    /// A collection with the same row id range and `types`, sharing nothing yet.
    fn derived(&self, types: Vec<LogicalType>, stats: TableStatistics) -> Self {
        let row_groups = self.row_groups();
        let result = Self::new(Arc::clone(&self.io), types, row_groups.base_row_id);
        result.total_rows.store(self.total_rows(), Ordering::Release);
        result.next_row_id.store(self.next_row_id(), Ordering::Release);
        *result.stats() = stats;
        let mode = self.append_mode();
        if mode != RowGroupAppendMode::AppendToExisting || result.can_append_to_checkpointed_row_group {
            result.set_append_mode(mode);
        }
        result
    }

    /// A copy of the collection with a new last column of type `ty`, filled by `default`
    /// (called with a row count, returns that many values) (`AddColumn`).
    pub fn add_column(&self, ty: &LogicalType, default: &dyn Fn(usize) -> Result<Vector>) -> Result<Self> {
        let mut types = self.types.clone();
        types.push(ty.clone());
        let mut stats = self.stats().clone();
        stats.columns.push(BaseStatistics::create_empty(ty.clone()));
        stats.distinct.push(empty_distinct(ty));
        // `InitializeAddColumn`: the sample is destroyed.
        stats.sample.destroyed = true;
        let result = self.derived(types, stats);
        let target = result.row_groups();
        let column_index = self.types.len();
        for node in self.row_groups().tree.nodes() {
            let column = Arc::new(ColumnData::new(
                Arc::clone(&self.io),
                column_index,
                ty.clone(),
                ColumnDataType::MainTable,
            ));
            let mut append = column.initialize_append()?;
            let count = node.node.count();
            let mut written = 0;
            while written < count {
                let rows = (count - written).min(VECTOR_SIZE) as usize;
                let values = default(rows)?;
                // `RowGroup::AddColumn`: `UpdateDistinctStatistics` of the default values.
                if let Some(Some(distinct)) = result.stats().distinct.get_mut(column_index) {
                    distinct.update_sample(&values, rows)?;
                }
                column.append(&mut append, &values, rows)?;
                written += rows as u64;
            }
            let mut sources: Vec<ColumnSource> =
                (0..node.node.column_count()).map(ColumnSource::Kept).collect();
            sources.push(ColumnSource::New(Arc::clone(&column)));
            let row_group = Arc::new(node.node.with_column_sources(&result.types, sources)?);
            row_group.set_metadata(node.node.metadata().with_added_column());
            if let Some(column_stats) = result.stats().columns.get_mut(column_index) {
                column.merge_into_statistics(column_stats)?;
            }
            target.tree.push(node.row_start, row_group);
        }
        Ok(result)
    }

    /// A copy of the collection without column `column` (`RemoveColumn`).
    pub fn remove_column(&self, column: usize) -> Result<Self> {
        let mut types = self.types.clone();
        types.remove(column);
        let mut stats = self.stats().clone();
        // `InitializeRemoveColumn`: the sample is destroyed.
        stats.sample.destroyed = true;
        stats.columns.remove(column);
        if column < stats.distinct.len() {
            stats.distinct.remove(column);
        }
        let result = self.derived(types, stats);
        let target = result.row_groups();
        for node in self.row_groups().tree.nodes() {
            let sources = (0..node.node.column_count())
                .filter(|&index| index != column)
                .map(ColumnSource::Kept)
                .collect();
            let row_group = Arc::new(node.node.with_column_sources(&result.types, sources)?);
            row_group.set_metadata(node.node.metadata().without_column(column));
            target.tree.push(node.row_start, row_group);
        }
        Ok(result)
    }

    /// A copy of the collection where column `changed` has type `target`, computed by
    /// `cast` from the columns `bound_columns` of every row (`AlterType`).
    pub fn alter_type(
        &self,
        transaction: TransactionData,
        changed: usize,
        target: &LogicalType,
        bound_columns: &[StorageIndex],
        cast: &dyn Fn(&DataChunk) -> Result<Vector>,
    ) -> Result<Self> {
        let mut types = self.types.clone();
        types[changed] = target.clone();
        let mut stats = self.stats().clone();
        // `InitializeAlterType`: the sample is destroyed.
        stats.sample.destroyed = true;
        stats.columns[changed] = BaseStatistics::create_empty(target.clone());
        if let Some(distinct) = stats.distinct.get_mut(changed) {
            *distinct = empty_distinct(target);
        }
        let result = self.derived(types, stats);
        let target_tree = result.row_groups();
        let options = RowGroup::scan_options(TableScanType::AllRows, transaction);
        let scan_types: Vec<LogicalType> = bound_columns
            .iter()
            .map(|column| {
                if column.is_row_id() {
                    LogicalType::BIGINT
                } else {
                    self.types[column.primary_index()].clone()
                }
            })
            .collect();
        for (position, node) in self.row_groups().tree.nodes().into_iter().enumerate() {
            let column = Arc::new(ColumnData::new(
                Arc::clone(&self.io),
                changed,
                target.clone(),
                ColumnDataType::MainTable,
            ));
            let mut append = column.initialize_append()?;
            let mut filters = ScanFilterInfo::default();
            let mut state = CollectionScanState {
                max_row: node.row_end(),
                column_scans: RowGroup::column_scan_states(&self.types, bound_columns, None)?,
                ..CollectionScanState::default()
            };
            if node
                .node
                .initialize_scan(&mut state, bound_columns, &mut filters, node.row_start, 0)?
            {
                state.row_group = Some((position, node.clone()));
                let mut chunk = DataChunk::with_types(&scan_types, roastedduck_common::STANDARD_VECTOR_SIZE);
                loop {
                    node.node.scan(
                        options,
                        &mut state,
                        bound_columns,
                        &mut filters,
                        node.row_start,
                        &mut chunk,
                    )?;
                    if chunk.is_empty() {
                        break;
                    }
                    let values = cast(&chunk)?;
                    // `UpdateDistinctStatistics` of the converted values.
                    if let Some(Some(distinct)) = result.stats().distinct.get_mut(changed) {
                        distinct.update_sample(&values, chunk.len())?;
                    }
                    column.append(&mut append, &values, chunk.len())?;
                }
            }
            let sources = (0..node.node.column_count())
                .map(|index| {
                    if index == changed {
                        ColumnSource::New(Arc::clone(&column))
                    } else {
                        ColumnSource::Kept(index)
                    }
                })
                .collect();
            if let Some(column_stats) = result.stats().columns.get_mut(changed) {
                column.merge_into_statistics(column_stats)?;
            }
            let row_group = Arc::new(node.node.with_column_sources(&result.types, sources)?);
            row_group.set_metadata(node.node.metadata().with_changed_column(changed));
            target_tree.tree.push(node.row_start, row_group);
        }
        Ok(result)
    }

    /// Validate all inserted rows except deletes visible to this rewrite.
    /// A delete in the altering transaction is visible to it too.
    pub fn column_has_null(&self, transaction: TransactionData, column: usize) -> Result<bool> {
        if self.total_rows() == 0 {
            return Ok(false);
        }
        let column_ids = [StorageIndex::from(column)];
        let mut filters = ScanFilterInfo::default();
        let mut state = CollectionScanState::default();
        self.initialize_scan(&mut state, &column_ids, &mut filters)?;
        let mut chunk = DataChunk::with_types(
            std::slice::from_ref(&self.types[column]),
            roastedduck_common::STANDARD_VECTOR_SIZE,
        );
        let mut options = ScanOptions::new(transaction);
        options.insert_type = InsertedScanType::AllRows;
        options.update_type = UpdateScanType::DisallowUpdates;
        while Self::scan(options, &mut state, &column_ids, &mut filters, &mut chunk)? {
            let vector = chunk.column(0);
            let validity = vector.validity();
            if !validity.is_all_valid() {
                let sel = vector.sel();
                if (0..chunk.len()).any(|row| !validity.is_valid(sel.slot(row))) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}
