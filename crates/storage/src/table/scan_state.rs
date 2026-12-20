//! Scan states of tables and row group collections (DuckDB's `scan_state.hpp`).

use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::adaptive_filter::AdaptiveFilter;
use super::column_data::{ColumnScanState, ScanCasts};
use super::row_group::RowGroup;
use super::row_group_collection::RowGroupSegmentTree;
use super::segment_tree::SegmentNode;
use crate::COLUMN_IDENTIFIER_ROW_ID;
use crate::table_filter::{TableFilter, TableFilterSet};
use roastedduck_types::{ColumnIndex, LogicalType, LogicalTypeId};

/// A column to scan, possibly a field path into a STRUCT or VARIANT (DuckDB's
/// `StorageIndex`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StorageIndex {
    /// The column's physical index in the table (or the field index in a STRUCT), or
    /// [`COLUMN_IDENTIFIER_ROW_ID`].
    pub index: u64,
    /// The field name of a VARIANT path element (DuckDB's `has_index` false).
    pub field: Option<roastedduck_common::ByteString>,
    /// The type the index produces (a pushdown extract), `INVALID` if unset.
    pub ty: LogicalType,
    /// Whether the scan extracts the (single) child path and emits it directly
    /// (`StorageIndexType::PUSHDOWN_EXTRACT`); otherwise the children only say which
    /// fields to read.
    pub pushdown_extract: bool,
    /// Struct fields to scan (all when empty), or the extracted path.
    pub children: Vec<StorageIndex>,
}

impl roastedduck_serde::Serialize for StorageIndex {
    /// `StorageIndex::Serialize`.
    fn serialize(
        &self,
        serializer: &mut dyn roastedduck_serde::Serializer,
    ) -> roastedduck_common::Result<()> {
        let empty = roastedduck_common::ByteString::new();
        serializer.write_object(&crate::generated::nodes::StorageIndex {
            has_index: self.field.is_none(),
            index: self.index,
            field: self.field.as_ref().unwrap_or(&empty),
            ty: &self.ty,
            index_type: if self.pushdown_extract {
                crate::StorageIndexType::PushdownExtract
            } else {
                crate::StorageIndexType::FullRead
            },
            child_indexes: &self.children,
        })
    }
}

impl StorageIndex {
    pub const fn new(index: u64) -> Self {
        Self {
            index,
            field: None,
            ty: LogicalType::INVALID,
            pushdown_extract: false,
            children: Vec::new(),
        }
    }

    /// The `rowid` pseudo column.
    pub const fn row_id() -> Self {
        Self::new(COLUMN_IDENTIFIER_ROW_ID)
    }

    pub const fn is_row_id(&self) -> bool {
        self.field.is_none() && self.index == COLUMN_IDENTIFIER_ROW_ID
    }

    pub const fn is_row_number(&self) -> bool {
        self.field.is_none() && self.index == crate::COLUMN_IDENTIFIER_ROW_NUMBER
    }

    pub(crate) const fn is_virtual(&self) -> bool {
        self.is_row_id() || self.is_row_number()
    }

    /// The physical column index as a `usize`.
    pub fn primary_index(&self) -> usize {
        usize::try_from(self.index).unwrap_or(usize::MAX)
    }

    /// The storage index of a planner column index whose primary index is
    /// `primary_index` (DuckDB's `StorageIndex::FromColumnIndex`, with the logical index
    /// already mapped to the physical one).
    pub fn from_column_index(column: &ColumnIndex, primary_index: u64) -> Self {
        Self {
            index: primary_index,
            field: column.field.clone(),
            ty: column.ty.clone(),
            pushdown_extract: column.is_pushdown_extract(),
            children: column
                .child_indexes
                .iter()
                .map(|child| Self::from_column_index(child, child.index))
                .collect(),
        }
    }

    pub fn has_type(&self) -> bool {
        self.ty.id() != LogicalTypeId::Invalid
    }

    /// The field name of a VARIANT path element.
    pub fn field_name(&self) -> &[u8] {
        self.field.as_deref().unwrap_or_default()
    }

    /// The type a scan of this index produces (`GetScanType`).
    pub fn scan_type(&self) -> &LogicalType {
        if self.pushdown_extract
            && let Some(child) = self.children.first()
        {
            return child.scan_type();
        }
        &self.ty
    }
}

impl Default for StorageIndex {
    /// Column 0, which a scan state reading a whole (child) column refers to
    /// (`ColumnScanState::Initialize` without an index).
    fn default() -> Self {
        Self::new(0)
    }
}

impl From<usize> for StorageIndex {
    fn from(index: usize) -> Self {
        Self::new(index as u64)
    }
}

/// A filter of a scan bound to the scanned columns (DuckDB's `ScanFilter`).
#[derive(Debug)]
pub struct ScanFilter {
    /// Position of the filtered column in the scan's column list.
    pub scan_column_index: usize,
    /// The filtered column in the table.
    pub table_column_index: StorageIndex,
    pub filter: TableFilter,
    /// Set when statistics prove the filter true for the current row group.
    pub always_true: bool,
}

/// The filters of a scan, which of them are still evaluated and in which order (DuckDB's
/// `ScanFilterInfo`).
#[derive(Debug)]
pub struct ScanFilterInfo {
    filters: Vec<ScanFilter>,
    pub(super) row_group_filters: Vec<Arc<dyn crate::table_filter::RowGroupFilter>>,
    /// Per scanned column: whether it has a filter that is still evaluated.
    column_has_filter: Vec<bool>,
    /// Per scanned column: whether it has a filter at all.
    base_column_has_filter: Vec<bool>,
    always_true_filters: usize,
    /// Per scanned column: whether only its filter needs it, not the scan's output
    /// (DuckDB's columns outside `projection_ids`).
    filter_only: Vec<bool>,
    /// The order in which the filters are evaluated.
    adaptive_filter: AdaptiveFilter,
}

impl Default for ScanFilterInfo {
    fn default() -> Self {
        Self::new(None, &[])
    }
}

impl ScanFilterInfo {
    /// Binds `filters` (keyed by scan column) to `column_ids`.
    pub fn new(filters: Option<&TableFilterSet>, column_ids: &[StorageIndex]) -> Self {
        let mut info = Self {
            filters: Vec::new(),
            row_group_filters: filters.map(|f| f.row_group_filters.clone()).unwrap_or_default(),
            column_has_filter: vec![false; column_ids.len()],
            base_column_has_filter: vec![false; column_ids.len()],
            always_true_filters: 0,
            filter_only: Vec::new(),
            adaptive_filter: AdaptiveFilter::new(std::iter::empty()),
        };
        for (&scan_column_index, filter) in filters.map(|set| &set.filters).into_iter().flatten() {
            let Some(table_column_index) = column_ids.get(scan_column_index) else {
                continue;
            };
            info.filters.push(ScanFilter {
                scan_column_index,
                table_column_index: table_column_index.clone(),
                filter: filter.clone(),
                always_true: false,
            });
            info.column_has_filter[scan_column_index] = true;
            info.base_column_has_filter[scan_column_index] = true;
        }
        info.adaptive_filter = AdaptiveFilter::new(info.filters.iter().map(|filter| &filter.filter));
        info
    }

    /// The filters in the order to evaluate them (`GetAdaptiveFilter()->permutation`).
    pub fn permutation(&self) -> &[usize] {
        &self.adaptive_filter.permutation
    }

    /// Starts measuring the filtering of a vector (`BeginFilter`).
    pub fn begin_filter(&self) -> Option<Instant> {
        self.adaptive_filter.begin_filter()
    }

    /// Ends measuring the filtering of a vector, adapting the order of the filters
    /// (`EndFilter`).
    pub fn end_filter(&mut self, start: Option<Instant>) {
        self.adaptive_filter.end_filter(start);
    }

    pub fn filters(&self) -> &[ScanFilter] {
        &self.filters
    }

    /// Marks the scanned columns outside `projection` (positions into the column list;
    /// empty = every column is output) as needed by their filters only.
    pub fn set_projection(&mut self, projection: &[usize]) {
        self.filter_only = (0..self.base_column_has_filter.len())
            .map(|column| !projection.is_empty() && !projection.contains(&column))
            .collect();
    }

    /// Whether scan column `column` is only scanned for its filter: its values need not
    /// be produced.
    pub fn is_filter_only(&self, column: usize) -> bool {
        self.filter_only.get(column).copied().unwrap_or(false)
    }

    /// Whether any filter must still be evaluated.
    pub fn has_filters(&self) -> bool {
        self.always_true_filters < self.filters.len()
    }

    /// Whether scan column `column` has a filter that is evaluated.
    pub fn column_has_filters(&self, column: usize) -> bool {
        self.column_has_filter.get(column).copied().unwrap_or(false)
    }

    /// Re-enables every filter (a new row group starts) (`CheckAllFilters`).
    pub fn check_all_filters(&mut self) {
        self.always_true_filters = 0;
        self.column_has_filter.clone_from(&self.base_column_has_filter);
        for filter in &mut self.filters {
            filter.always_true = false;
        }
    }

    /// Stops evaluating filter `index` for the current row group (`SetFilterAlwaysTrue`).
    pub fn set_filter_always_true(&mut self, index: usize) {
        let Some(filter) = self.filters.get_mut(index) else {
            return;
        };
        if filter.always_true {
            return;
        }
        filter.always_true = true;
        self.always_true_filters += 1;
        let column = filter.scan_column_index;
        let still_filtered = self
            .filters
            .iter()
            .any(|other| other.scan_column_index == column && !other.always_true);
        self.column_has_filter[column] = still_filtered;
    }
}

/// A scan of a row group collection (DuckDB's `CollectionScanState`).
#[derive(Debug, Default)]
pub struct CollectionScanState {
    /// The row group being scanned and its position in the collection.
    pub(crate) row_group: Option<(usize, SegmentNode<RowGroup>)>,
    /// Vector of the row group the scan is at.
    pub(crate) vector_index: usize,
    /// Rows of the row group to scan.
    pub(crate) max_row_group_row: u64,
    pub(crate) column_scans: Vec<ColumnScanState>,
    pub(crate) row_groups: Option<Arc<RowGroupSegmentTree>>,
    /// One past the last row (of the whole collection) to scan.
    pub(crate) max_row: u64,
    pub(crate) batch_index: u64,
    /// Visible rows preceding the next vector in a numbered assignment.
    pub(crate) row_number_base: u64,
    pub(crate) valid_sel: Vec<u32>,
    /// Scratch for the rows that pass the filters of the current vector.
    pub(crate) filter_sel: Vec<u32>,
    /// Rows considered before filters were applied.
    pub rows_scanned: u64,
    /// SYSTEM sampling pushed into the scan (DuckDB's `ScanSamplingInfo`).
    pub sampling: Option<ScanSampling>,
    /// The client's casts, for the casts of extracts pushed into the scan.
    pub casts: Option<ScanCasts>,
    /// `TableScanOptions::force_fetch_row`: the column scans fetch every row on its own.
    pub force_fetch_row: bool,
}

/// A source of random numbers in `[0, 1)` for scan sampling (DuckDB's `RandomEngine`,
/// which lives with the functions).
pub trait ScanRandom: std::fmt::Debug + Send + Sync {
    /// The next random number in `[0, 1)` (`RandomEngine::NextRandom`).
    fn next_random(&mut self) -> f64;
}

/// Percentage samples draw once per vector. Row-count samples use a single
/// seeded phase across the entire relation, independent of scan scheduling.
#[derive(Debug)]
pub enum ScanSampling {
    Percentage { rate: f64, random: Box<dyn ScanRandom> },
    Rows(SystemRowSample),
}

#[derive(Clone, Copy, Debug)]
pub struct SystemRowSample {
    rate: f64,
    phase: f64,
}

impl SystemRowSample {
    pub fn new(rate: f64, phase: f64) -> Self {
        Self {
            rate: rate.clamp(0.0, 1.0),
            phase,
        }
    }

    /// Cross an integer threshold at this row. Computing both products
    /// directly avoids drift from adding a small rate many times.
    #[inline]
    pub fn includes(self, row: u64) -> bool {
        self.rate >= 1.0
            || ((row + 1) as f64 * self.rate + self.phase).floor()
                > (row as f64 * self.rate + self.phase).floor()
    }

    pub fn includes_all(self) -> bool {
        self.rate >= 1.0
    }
}

/// Options of a table scan (DuckDB's `TableScanOptions`).
#[derive(Clone, Copy, Debug, Default)]
pub struct TableScanOptions {
    /// Fetch rows one at a time instead of scanning vectors (a verification mode).
    pub force_fetch_row: bool,
}

/// A scan of a table: its committed data and the transaction-local data (DuckDB's
/// `TableScanState`).
#[derive(Debug, Default)]
pub struct TableScanState {
    pub table_state: CollectionScanState,
    pub local_state: CollectionScanState,
    pub options: TableScanOptions,
    pub(crate) filters: ScanFilterInfo,
    pub(crate) column_ids: Vec<StorageIndex>,
    pub(crate) numbered: bool,
}

impl TableScanState {
    /// Sets the scanned columns and filters (`TableScanState::Initialize`).
    pub fn initialize(&mut self, column_ids: Vec<StorageIndex>, filters: Option<&TableFilterSet>) {
        self.filters = ScanFilterInfo::new(filters, &column_ids);
        self.numbered = column_ids.iter().any(StorageIndex::is_row_number);
        self.column_ids = column_ids;
    }

    /// See [`ScanFilterInfo::set_projection`].
    pub fn set_projection(&mut self, projection: &[usize]) {
        self.filters.set_projection(projection);
    }

    /// `TableScanOptions::force_fetch_row` (`debug_force_fetch_row`): the column scans
    /// read every row through the segments' `FetchRow`.
    pub fn set_force_fetch_row(&mut self, force_fetch_row: bool) {
        self.options.force_fetch_row = force_fetch_row;
        self.table_state.force_fetch_row = force_fetch_row;
        self.local_state.force_fetch_row = force_fetch_row;
    }

    /// Sets the client's casts, which bind the casts of extracts pushed into the scan.
    pub fn set_casts(&mut self, casts: ScanCasts) {
        self.local_state.casts = Some(casts.clone());
        self.table_state.casts = Some(casts);
    }

    pub fn column_ids(&self) -> &[StorageIndex] {
        &self.column_ids
    }

    /// A Top-N boundary may have tightened while this assignment's
    /// reads were queued. Recheck the live filters before decoding it.
    pub fn recheck_prepared_row_group(&mut self) -> bool {
        self.table_state.row_group.as_ref().is_none_or(|(_, group)| {
            group
                .node
                .check_zonemap(&mut self.filters, &self.column_ids, group.row_start)
        })
    }

    /// Plan the assigned row group before decoding. Local storage and
    /// virtual columns require no database reads. Intersect segment
    /// statistics across filters so rejected spans do not trigger I/O.
    pub fn prefetch_runs(&self) -> roastedduck_common::Result<Vec<roastedduck_buffer::PrefetchRun>> {
        use crate::statistics::FilterPropagateResult;
        let state = &self.table_state;
        let Some((_, group)) = &state.row_group else {
            return Ok(Vec::new());
        };
        let start = state.vector_index as u64 * crate::VECTOR_SIZE;
        let mut ranges = Vec::from_iter(std::iter::once(start..state.max_row_group_row));
        for entry in self.filters.filters() {
            if entry.always_true || entry.table_column_index.is_virtual() || entry.filter.checks_null() {
                continue;
            }
            let column = group.node.column(entry.table_column_index.primary_index())?;
            if column.has_updates() || !matches!(column.kind(), super::ColumnKind::Standard { .. }) {
                continue;
            }
            let mut remaining = Vec::new();
            for segment in column.segments().nodes() {
                let first = segment.row_start;
                let end = segment.row_end();
                if !ranges.iter().any(|rows| rows.start < end && first < rows.end)
                    || entry.filter.check_statistics(&segment.node.statistics())
                        == FilterPropagateResult::FilterAlwaysFalse
                {
                    continue;
                }
                for rows in &ranges {
                    let span = rows.start.max(first)..rows.end.min(end);
                    if !span.is_empty() {
                        remaining.push(span);
                    }
                }
            }
            if remaining.is_empty() {
                return Ok(Vec::new());
            }
            ranges = remaining;
        }
        let mut blocks = Vec::new();
        for (column, scan) in self.column_ids.iter().zip(&state.column_scans) {
            if !column.is_virtual() {
                group
                    .node
                    .column(column.primary_index())?
                    .prefetch_blocks(scan, &ranges, &mut blocks);
            }
        }
        Ok(roastedduck_buffer::PrefetchRun::plan(blocks))
    }

    /// The batch index of the morsel being scanned: row groups of the table count from
    /// 1, the transaction-local row groups continue after them
    /// (`TableScanGetPartitionData`).
    pub fn batch_index(&self) -> u64 {
        if self.table_state.row_group.is_some() {
            self.table_state.batch_index
        } else if self.local_state.row_group.is_some() {
            self.table_state.batch_index + self.local_state.batch_index
        } else {
            0
        }
    }
}

/// The shared position of a parallel scan of a collection (DuckDB's
/// `ParallelCollectionScanState`).
#[derive(Debug, Default)]
pub struct ParallelCollectionScanState {
    pub(crate) inner: Mutex<ParallelScanPosition>,
}

impl ParallelCollectionScanState {
    /// Hands out one vector of a row group at a time instead of whole row groups
    /// (`ClientConfig::verify_parallelism` in `NextParallelScan`).
    pub fn set_verify_parallelism(&self, verify: bool) {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .verify_parallelism = verify;
    }

    /// The rows of the row groups handed out so far (`processed_rows`), which a table
    /// scan reports its progress with.
    pub fn processed_rows(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .processed_rows
    }
}

#[derive(Debug, Default)]
pub(crate) struct ParallelScanPosition {
    pub row_groups: Option<Arc<RowGroupSegmentTree>>,
    /// The positions of the row groups in the order to hand them out, when the scan reads
    /// them by a column's statistics (DuckDB's `reorderer`).
    pub order: Option<Vec<usize>>,
    /// The next row group to hand out: its position, or its index in `order`.
    pub next_row_group: usize,
    /// Under `verify_parallelism`: the next vector of the current row group to hand out.
    pub vector_index: usize,
    pub verify_parallelism: bool,
    pub max_row: u64,
    pub batch_index: u64,
    pub processed_rows: u64,
}

/// The shared state of a parallel table scan (DuckDB's `ParallelTableScanState`).
#[derive(Debug, Default)]
pub struct ParallelTableScanState {
    pub scan_state: ParallelCollectionScanState,
    pub local_state: ParallelCollectionScanState,
    /// Both collections reserve from the same counter. The last base
    /// assignment is reserved before any worker can claim local rows.
    pub(crate) visible_rows: std::sync::atomic::AtomicU64,
}

impl ParallelTableScanState {
    /// [`ParallelCollectionScanState::set_verify_parallelism`] for the table's rows and
    /// the transaction's local rows.
    pub fn set_verify_parallelism(&self, verify: bool) {
        self.scan_state.set_verify_parallelism(verify);
        self.local_state.set_verify_parallelism(verify);
    }
}

impl roastedduck_serde::DeserializeObject for StorageIndex {
    fn deserialize_fields(d: &mut dyn roastedduck_serde::Deserializer) -> roastedduck_common::Result<Self> {
        let has_index: bool = d.read_property_with_default(100, "has_index")?;
        let index = d.read_property_with_default(101, "index")?;
        let field: roastedduck_common::ByteString = d.read_property_with_default(102, "field")?;
        let ty = d.read_property(103, "type")?;
        let index_type: crate::StorageIndexType = d.read_property(104, "index_type")?;
        let children = d.read_property_with_default(105, "child_indexes")?;
        Ok(Self {
            index,
            field: (!has_index).then_some(field),
            ty,
            pushdown_extract: index_type == crate::StorageIndexType::PushdownExtract,
            children,
        })
    }
}
impl roastedduck_serde::Deserialize for StorageIndex {
    fn deserialize(d: &mut dyn roastedduck_serde::Deserializer) -> roastedduck_common::Result<Self> {
        d.read_object()
    }
}
