mod prefetch;

use crate::operator::set_estimated_cardinality;
use roastedduck_common::tree_renderer::RenderParams;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use roastedduck_common::{Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::ScanMetrics;
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_function::random::RandomEngine;
use roastedduck_storage::table::{
    RowGroupOrderOptions, ScanCasts, ScanRandom, ScanSampling, SystemRowSample,
};
use roastedduck_storage::table_filter::{DynamicTableFilterSet, TableFilter};
use roastedduck_storage::{
    DataTable, ParallelTableScanState, StorageIndex, TableFilterSet, TableScanState, Transaction,
};
use roastedduck_types::{DataChunk, LogicalType};

use crate::operator::{
    ErasedSource, OperatorPartitionData, OperatorPartitionInfo, PhysicalOperator, PhysicalRef, SinkState,
};
use crate::{ExecutionContext, Source, SourceResult};

/// Scans a table's storage in parallel, one row group per morsel (DuckDB's
/// `PhysicalTableScan` running the `seq_scan` table function, `TableScanFunction`).
///
/// Rows are those visible to `transaction`, including its uncommitted inserts. Filters
/// are pushed into the storage scan; columns scanned only for filtering are dropped
/// through `projection`.
///
/// With a single pushed-down filter on a column with an ART index, the scan looks the
/// matching row ids up in the index and fetches them, if fewer than
/// `max(index_scan_max_count, index_scan_percentage * rows)` match (DuckDB's index scan
/// in `TableScanInitGlobal`); the transaction's local rows are scanned as usual.
#[derive(Debug)]
pub struct PhysicalSeqScan {
    types: Vec<LogicalType>,
    table: Arc<DataTable>,
    transaction: Arc<Transaction>,
    column_ids: Vec<StorageIndex>,
    filters: Option<TableFilterSet>,
    /// The filters operators set while the query runs (DuckDB's `dynamic_filters`),
    /// applied with `filters` by scans starting after they were set.
    dynamic_filters: Option<Arc<DynamicTableFilterSet>>,
    /// Positions (into `column_ids`) of the output columns; empty = all, in order
    /// (DuckDB's `projection_ids`).
    projection: Vec<usize>,
    /// `index_scan_max_count` and `index_scan_percentage`; `None` disables index scans.
    index_scan: Option<(u64, f64)>,
    /// What `EXPLAIN` shows about the scan.
    explain: ScanExplainInfo,
    /// SYSTEM sampling pushed into the scan (DuckDB's `extra_info.sample_options`).
    sampling: Option<SystemSampling>,
    /// The order to read the row groups in (DuckDB's `TableScanBindData::order_options`).
    row_group_order: Option<RowGroupOrderOptions>,
    /// The client's casts, for the casts of extracts pushed into the scan (the client
    /// context of DuckDB's scan states).
    casts: Option<Arc<CastFunctionSet>>,
}

#[derive(Clone, Copy, Debug)]
enum SystemSampling {
    Percentage { rate: f64, seed: Option<u64> },
    Rows(SystemRowSample),
}

impl SystemSampling {
    fn initialize(self, committed: bool) -> ScanSampling {
        match self {
            Self::Rows(sample) => ScanSampling::Rows(sample),
            Self::Percentage { rate, seed } => {
                // DuckDB seeds only the committed data's engine.
                let seed = seed.filter(|_| committed);
                let random = seed.map_or_else(RandomEngine::default, RandomEngine::new);
                ScanSampling::Percentage {
                    rate,
                    random: Box::new(SamplingRandom(random)),
                }
            }
        }
    }
}

/// [`RandomEngine`] as the storage's sampling random source.
#[derive(Debug)]
struct SamplingRandom(RandomEngine);

impl ScanRandom for SamplingRandom {
    fn next_random(&mut self) -> f64 {
        self.0.next_random()
    }
}

/// The names `EXPLAIN` shows for a table scan (the bind data and `names` DuckDB's
/// `PhysicalTableScan` keeps).
#[derive(Clone, Debug, Default)]
pub struct ScanExplainInfo {
    /// The qualified table name (`TableScanToString`); empty for table functions.
    pub table: roastedduck_common::ByteString,
    /// The name of each scanned column, by position in the scan's column list.
    pub column_names: Vec<roastedduck_common::ByteString>,
    /// What `Projections` lists for each scanned column, by position in the scan's
    /// column list: its name, or the fields read (`AddProjectionNames`); empty for the
    /// names themselves.
    pub projection_names: Vec<roastedduck_common::ByteString>,
    /// Positions of virtual columns (`rowid`), which DuckDB does not list as projections
    /// (`AddProjectionNames` skips ids past the table's columns).
    pub virtual_columns: Vec<usize>,
    /// The pushed-down sampling (`System: 10%`).
    pub sample_method: Option<String>,
    /// `File Filters` / `Scanning Files`.
    pub file_filters: Vec<(String, String)>,
}

impl ScanExplainInfo {
    /// What `Projections` lists for scanned column `index`.
    pub fn projection_name(&self, index: usize) -> Option<&[u8]> {
        self.projection_names
            .get(index)
            .or_else(|| self.column_names.get(index))
            .map(roastedduck_common::ByteString::as_bytes)
    }

    pub(super) fn filter_info(&self, filters: &TableFilterSet) -> roastedduck_common::ByteString {
        roastedduck_common::ByteString::join(
            &filters
                .filters
                .iter()
                .filter_map(|(&column, filter)| {
                    self.column_names
                        .get(column)
                        .map(|name| filter.to_explain_string(name))
                })
                .collect::<Vec<_>>(),
            b"\n",
        )
    }

    /// Take the publication snapshot once. A sibling may publish more
    /// filters after this point. They were never used by this scan and
    /// must not appear in its runtime profile.
    pub(super) fn applied_filters(
        &self,
        ctx: &ExecutionContext,
        scan: &dyn PhysicalOperator,
        is_supported: impl Fn(usize, &TableFilter) -> bool,
    ) -> Option<TableFilterSet> {
        let mut dynamic = scan.dynamic_filters()?.final_table_filters(None)?;
        dynamic
            .filters
            .retain(|position, filter| is_supported(*position, filter));
        if let Some(profiler) = &ctx.profiler {
            profiler.record_extra_info(
                crate::profiler::operator_key(scan),
                vec![("Dynamic Filters".into(), self.filter_info(&dynamic))],
            );
        }
        let Some(existing) = scan.table_filters() else {
            return Some(dynamic);
        };
        let mut filters = existing.clone();
        for (column, filter) in dynamic.filters {
            filters.push_filter(column, filter);
        }
        Some(filters)
    }

    /// DuckDB's `PhysicalTableScan::ParamsToString` for a scan with projection and filter
    /// pushdown: `projection` is empty if the output of the scan is not narrowed, or nothing
    /// is read from it; neither lists any columns.
    pub fn params(
        &self,
        projection: &[usize],
        filters: Option<&TableFilterSet>,
        dynamic_filters: Option<&TableFilterSet>,
        estimated_cardinality: u64,
    ) -> RenderParams {
        let mut result = RenderParams::new();
        if !self.table.is_empty() {
            result.insert("Table".to_owned(), self.table.clone());
            result.insert("Type".to_owned(), "Sequential Scan".to_owned());
        }
        let projected_name = |index: usize| {
            (!self.virtual_columns.contains(&index))
                .then(|| self.projection_name(index))
                .flatten()
        };
        let projected: Vec<&[u8]> = projection
            .iter()
            .filter_map(|&index| projected_name(index))
            .collect();
        result.insert(
            "Projections".to_owned(),
            roastedduck_common::ByteString::join(&projected, b"\n"),
        );
        if let Some(filters) = filters {
            result.insert("Filters".to_owned(), self.filter_info(filters));
        }
        if let Some(dynamic_filters) = dynamic_filters {
            result.insert("Dynamic Filters".to_owned(), self.filter_info(dynamic_filters));
        }
        if let Some(sample) = &self.sample_method {
            result.insert("Sample Method".to_owned(), sample.clone());
        }
        for (key, value) in &self.file_filters {
            result.insert(key.clone(), value.clone());
        }
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

/// DuckDB's default `index_scan_max_count`.
pub const DEFAULT_INDEX_SCAN_MAX_COUNT: u64 = 2048;
/// DuckDB's default `index_scan_percentage`.
pub const DEFAULT_INDEX_SCAN_PERCENTAGE: f64 = 0.001;

impl PhysicalSeqScan {
    /// A scan of `column_ids` of `table` producing `types`, which are the types of the
    /// projected columns.
    pub fn new(
        types: Vec<LogicalType>,
        table: Arc<DataTable>,
        transaction: Arc<Transaction>,
        column_ids: Vec<StorageIndex>,
        filters: Option<TableFilterSet>,
        projection: Vec<usize>,
    ) -> Self {
        Self {
            types,
            table,
            transaction,
            column_ids,
            dynamic_filters: None,
            filters,
            projection,
            index_scan: Some((DEFAULT_INDEX_SCAN_MAX_COUNT, DEFAULT_INDEX_SCAN_PERCENTAGE)),
            explain: ScanExplainInfo::default(),
            sampling: None,
            row_group_order: None,
            casts: None,
        }
    }

    /// Sets the client's casts, which bind the casts of extracts pushed into the scan.
    #[must_use]
    pub fn with_casts(mut self, casts: Arc<CastFunctionSet>) -> Self {
        self.casts = Some(casts);
        self
    }

    /// Reads the row groups in the order of a column's statistics (DuckDB's
    /// `SetScanOrder`).
    #[must_use]
    pub fn with_row_group_order(mut self, order: Option<RowGroupOrderOptions>) -> Self {
        self.row_group_order = order;
        self
    }

    /// Sets the run-time filters operators above set (DuckDB's `dynamic_filters`), keyed
    /// by position in the scanned columns.
    #[must_use]
    pub fn with_dynamic_filters(mut self, dynamic: Option<Arc<DynamicTableFilterSet>>) -> Self {
        self.dynamic_filters = dynamic;
        self
    }

    /// Sets what `EXPLAIN` shows about the scan.
    #[must_use]
    pub fn with_explain_info(mut self, explain: ScanExplainInfo) -> Self {
        self.explain = explain;
        self
    }

    /// Pushes SYSTEM sampling into the scan: each vector is kept with probability
    /// `sample_rate`, drawn from an engine seeded with `seed` if given.
    #[must_use]
    pub fn with_sampling(mut self, sample_rate: f64, seed: Option<u64>) -> Self {
        self.sampling = Some(SystemSampling::Percentage {
            rate: sample_rate,
            seed,
        });
        self
    }

    #[must_use]
    pub fn with_row_sampling(mut self, rate: f64, seed: Option<u64>) -> Self {
        let phase = seed
            .map_or_else(RandomEngine::default, RandomEngine::new)
            .next_random();
        self.sampling = Some(SystemSampling::Rows(SystemRowSample::new(rate, phase)));
        self
    }

    /// Sets the index scan thresholds (`index_scan_max_count`, `index_scan_percentage`),
    /// or disables index scans with `None`.
    #[must_use]
    pub fn with_index_scan(mut self, thresholds: Option<(u64, f64)>) -> Self {
        self.index_scan = thresholds;
        self
    }

    /// The row ids an index scan applying `filters` yields, if one applies
    /// (`TableScanInitGlobal`).
    fn index_scan_row_ids(&self, filters: Option<&TableFilterSet>) -> Result<Option<Vec<i64>>> {
        let (Some((max_count, percentage)), Some(filters)) = (self.index_scan, filters) else {
            return Ok(None);
        };
        if filters.filters.len() != 1 || !self.table.has_indexes() {
            return Ok(None);
        }
        let from_percentage = (self.table.total_rows() as f64 * percentage) as u64;
        let max_count = max_count.max(from_percentage);
        self.table.try_index_scan(
            &self.column_ids,
            filters,
            usize::try_from(max_count).unwrap_or(usize::MAX),
        )
    }

    pub fn table(&self) -> &Arc<DataTable> {
        &self.table
    }

    pub fn column_ids(&self) -> &[StorageIndex] {
        &self.column_ids
    }

    pub fn filters(&self) -> Option<&TableFilterSet> {
        self.filters.as_ref()
    }
}

impl PhysicalOperator for PhysicalSeqScan {
    fn dynamic_filters(&self) -> Option<&DynamicTableFilterSet> {
        self.dynamic_filters.as_deref()
    }
    fn name(&self) -> &'static str {
        "TABLE_SCAN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &[]
    }
    fn preallocate_output(&self) -> bool {
        // Scans prepare each result vector; indexed fetches grow it before writing.
        false
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn parallel_source(&self) -> bool {
        true
    }
    fn supports_partitioning(&self, partition_info: &OperatorPartitionInfo) -> bool {
        !partition_info.requires_partition_columns()
    }
    fn table_filters(&self) -> Option<&TableFilterSet> {
        self.filters.as_ref().filter(|filters| !filters.is_empty())
    }

    fn explain_name(&self) -> String {
        "SEQ_SCAN".to_owned()
    }
    fn profiler_name(&self) -> String {
        "TABLE_SCAN".to_owned()
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        self.explain.params(
            &self.projection,
            self.filters.as_ref(),
            None,
            estimated_cardinality,
        )
    }
}

/// The shared state of a scan: the parallel table scan, and for an index scan the row
/// ids still to fetch.
#[derive(Debug)]
pub struct SeqScanGlobal {
    prefetch: Option<prefetch::Prefetch>,
    /// Actual work inside assigned row groups, including filtered rows.
    scanned: AtomicU64,
    active: AtomicUsize,
    parallel: ParallelTableScanState,
    index_rows: Option<Vec<i64>>,
    next_index_row: AtomicUsize,
    /// The filters the scan applies, with the run-time filters set when it started.
    filters: Option<TableFilterSet>,
    /// The row groups of the table and the transaction's local rows when the scan
    /// started (`total_row_groups_to_scan`).
    total_row_groups: u64,
    /// The rows of the table when the scan started (`DuckTableScanState::total_rows`).
    total_rows: u64,
    /// `verify_parallelism`: one vector per morsel.
    verify_parallelism: bool,
    /// An index scan holds the database's vacuum lock shared while it fetches the row
    /// ids it found: with `vacuum_rebuild_indexes`, a vacuum moves row ids and rebuilds
    /// the indexes (`IndexScanGlobalState::vacuum_lock`).
    _vacuum_lock: Option<roastedduck_storage::checkpoint_lock::SharedCheckpointGuard>,
}

/// A thread's scan: its storage scan state and, with a projection, the scanned chunk.
#[derive(Debug)]
pub struct SeqScanLocal {
    state: TableScanState,
    has_morsel: bool,
    scan_chunk: DataChunk,
    /// The vector of indexed rows last fetched, while the scan is in its index phase.
    index_batch: Option<u64>,
    /// The row groups this thread scanned (`TableScanLocalState::row_groups_scanned`).
    row_groups_scanned: u64,
    /// The indexed rows this thread fetched (`IndexScanLocalState::rows_scanned`).
    index_rows_scanned: u64,
}

impl PhysicalSeqScan {
    fn new_scan_state(&self, ctx: &ExecutionContext, global: &SeqScanGlobal) -> TableScanState {
        let mut state = TableScanState::default();
        state.initialize(self.column_ids.clone(), global.filters.as_ref());
        // `TableScanInitLocal`: `debug_force_fetch_row`.
        state.set_force_fetch_row(ctx.force_fetch_row());
        state.set_projection(&self.projection);
        if let Some(casts) = &self.casts {
            state.set_casts(ScanCasts(Arc::clone(casts)));
        }
        if let Some(sampling) = self.sampling {
            state.table_state.sampling = Some(sampling.initialize(true));
            state.local_state.sampling = Some(sampling.initialize(false));
        }
        state
    }

    fn next_assignment(
        &self,
        ctx: &ExecutionContext,
        global: &SeqScanGlobal,
        local: &mut SeqScanLocal,
    ) -> Result<bool> {
        if let Some(prefetch) = &global.prefetch
            && prefetch.ahead()
        {
            while let Some(mut next) = prefetch.acquire(ctx, || {
                let mut state = self.new_scan_state(ctx, global);
                Ok(self
                    .table
                    .next_parallel_scan(&self.transaction, &global.parallel, &mut state)?
                    .then_some(state))
            })? {
                if next.recheck_prepared_row_group() {
                    local.state = next;
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        let assigned =
            self.table
                .next_parallel_scan(&self.transaction, &global.parallel, &mut local.state)?;
        if assigned && let Some(prefetch) = &global.prefetch {
            prefetch.current(&local.state)?;
        }
        Ok(assigned)
    }
}

impl Source for PhysicalSeqScan {
    type Global = SeqScanGlobal;
    type Local = SeqScanLocal;

    fn global_source_state(&self, ctx: &ExecutionContext, _: Option<&SinkState>) -> Result<Self::Global> {
        let verify_parallelism = ctx.verify_parallelism();
        let filters = self
            .explain
            .applied_filters(ctx, self, |_, _| true)
            .or_else(|| self.filters.clone());
        let total_row_groups = self.table.row_group_count_with_local_storage(&self.transaction) as u64;
        let total_rows = self.table.total_rows();
        // Taken before the index is read, so the row ids match the row groups they are
        // fetched from.
        let vacuum_lock = self.table.io().index_scan_vacuum_guard();
        if let Some(row_ids) = self.index_scan_row_ids(filters.as_ref())? {
            if let Some(profiler) = &ctx.profiler {
                profiler.record_extra_info(
                    crate::profiler::operator_key(self),
                    vec![("Type".into(), "Index Scan".into())],
                );
            }
            // Fetch the indexed rows, then scan only the transaction-local rows.
            let parallel = self.table.initialize_local_parallel_scan(&self.transaction)?;
            parallel.set_verify_parallelism(verify_parallelism);
            return Ok(SeqScanGlobal {
                prefetch: None,
                parallel,
                index_rows: Some(row_ids),
                scanned: AtomicU64::default(),
                active: AtomicUsize::default(),
                next_index_row: AtomicUsize::new(0),
                filters,
                total_row_groups,
                total_rows,
                verify_parallelism,
                _vacuum_lock: vacuum_lock,
            });
        }
        let parallel = self
            .table
            .initialize_parallel_scan(&self.transaction, self.row_group_order.as_ref())?;
        parallel.set_verify_parallelism(verify_parallelism);
        Ok(SeqScanGlobal {
            prefetch: prefetch::Prefetch::new(self, ctx),
            parallel,
            index_rows: None,
            scanned: AtomicU64::default(),
            active: AtomicUsize::default(),
            next_index_row: AtomicUsize::new(0),
            filters,
            total_row_groups,
            total_rows,
            verify_parallelism,
            _vacuum_lock: None,
        })
    }

    fn local_source_state(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<Self::Local> {
        let state = self.new_scan_state(ctx, global);
        global.active.fetch_add(1, Ordering::Relaxed);
        Ok(SeqScanLocal {
            state,
            has_morsel: false,
            scan_chunk: DataChunk::default(),
            index_batch: None,
            row_groups_scanned: 0,
            index_rows_scanned: 0,
        })
    }

    fn get_data(
        &self,
        ctx: &ExecutionContext,
        chunk: &mut DataChunk,
        global: &Self::Global,
        local: &mut Self::Local,
    ) -> Result<SourceResult> {
        if let Some(row_ids) = &global.index_rows {
            loop {
                let start = global
                    .next_index_row
                    .fetch_add(STANDARD_VECTOR_SIZE, Ordering::Relaxed);
                if start >= row_ids.len() {
                    break;
                }
                let end = (start + STANDARD_VECTOR_SIZE).min(row_ids.len());
                local.index_batch = Some((start / STANDARD_VECTOR_SIZE) as u64);
                local.index_rows_scanned += (end - start) as u64;
                let target = if self.projection.is_empty() {
                    &mut *chunk
                } else {
                    &mut local.scan_chunk
                };
                self.table
                    .fetch(&self.transaction, target, &self.column_ids, &row_ids[start..end])?;
                if target.is_empty() {
                    continue;
                }
                if !self.projection.is_empty() {
                    let columns = self
                        .projection
                        .iter()
                        .map(|&index| local.scan_chunk.column(index).clone())
                        .collect();
                    chunk.set_columns(columns, local.scan_chunk.len());
                }
                return Ok(SourceResult::HaveMoreOutput);
            }
        }
        local.index_batch = None;
        loop {
            if local.has_morsel {
                let target = if self.projection.is_empty() {
                    &mut *chunk
                } else {
                    &mut local.scan_chunk
                };
                let rows =
                    |state: &TableScanState| state.table_state.rows_scanned + state.local_state.rows_scanned;
                let before = rows(&local.state);
                let found = self
                    .table
                    .scan_morsel(&self.transaction, target, &mut local.state)?;
                global
                    .scanned
                    .fetch_add(rows(&local.state).saturating_sub(before), Ordering::Relaxed);
                if found {
                    if !self.projection.is_empty() {
                        let columns = self
                            .projection
                            .iter()
                            .map(|&index| local.scan_chunk.column(index).clone())
                            .collect();
                        chunk.set_columns(columns, local.scan_chunk.len());
                    }
                    return Ok(SourceResult::HaveMoreOutput);
                }
            }
            local.has_morsel = self.next_assignment(ctx, global, local)?;
            if !local.has_morsel {
                if global.active.fetch_sub(1, Ordering::AcqRel) == 1 {
                    // All remaining groups were skipped or exhausted.
                    global.scanned.fetch_max(global.total_rows, Ordering::Relaxed);
                }
                chunk.set_len(0);
                return Ok(SourceResult::Finished);
            }
            local.row_groups_scanned += 1;
        }
    }

    fn max_threads(&self, global: &Self::Global) -> usize {
        self.table
            .max_scan_threads(&self.transaction, global.verify_parallelism)
    }

    /// `TableScanProgress`: the indexed rows fetched, or rows scanned so
    /// far. Claiming a row group does not mean it has already been read.
    fn progress(&self, global: &Self::Global) -> Option<f64> {
        let (scanned, total) = match &global.index_rows {
            Some(row_ids) => (
                global.next_index_row.load(Ordering::Relaxed) as u64,
                row_ids.len() as u64,
            ),
            None => (global.scanned.load(Ordering::Relaxed), global.total_rows),
        };
        if total == 0 {
            return Some(1.0);
        }
        Some((scanned as f64 / total as f64).min(1.0))
    }

    /// `TableScanGetMetrics`: the rows and row groups the thread scanned and the row
    /// groups the table had.
    fn scan_metrics(&self, global: &Self::Global, local: &Self::Local) -> Option<ScanMetrics> {
        let state = &local.state;
        Some(ScanMetrics {
            rows_scanned: state.table_state.rows_scanned
                + state.local_state.rows_scanned
                + local.index_rows_scanned,
            row_groups_scanned: local.row_groups_scanned,
            total_row_groups_to_scan: global.total_row_groups,
            // Tables do not count the bytes of the columns they read.
            bytes_scanned: None,
        })
    }

    fn partition_data(
        &self,
        global: &Self::Global,
        local: &Self::Local,
        _: &OperatorPartitionInfo,
    ) -> Result<OperatorPartitionData> {
        let batch_index = local.index_batch.unwrap_or_else(|| {
            // After an index scan, the local rows' batches follow the indexed rows' vectors.
            let index_batches = global
                .index_rows
                .as_ref()
                .map_or(0, |rows| rows.len().div_ceil(STANDARD_VECTOR_SIZE) as u64);
            index_batches + local.state.batch_index()
        });
        Ok(OperatorPartitionData {
            batch_index,
            partition_data: Vec::new(),
        })
    }
}
