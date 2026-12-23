mod preaggregate;
pub(crate) use preaggregate::Preaggregation;
mod distinct;
mod key_join;

use distinct::Groups;

use key_join::{IndexedRows, RecurringLookup};
pub(crate) use key_join::{ProbeMetrics, try_key_join};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use roastedduck_buffer::MemoryTag;
use roastedduck_common::{Error, Result};
use roastedduck_row::hash::hash_columns;
use roastedduck_row::{ColumnDataAppendState, ColumnDataCollection, ColumnDataScanState};
use roastedduck_types::{DataChunk, LogicalType, STANDARD_VECTOR_SIZE, Value, Vector};

use crate::aggregate_hashtable::{AggregateObject, GroupedAggregateHashTable, initial_capacity};
use roastedduck_planner::{Expression, ExpressionKind};
use crate::ExpressionExecutor;
use crate::parallel::RecursiveExecution;
use crate::window::collection::copy_into;
use roastedduck_common::tree_renderer::RenderParams;

use crate::operator::{
    ErasedSink, ErasedSource, OperatorPartitionData, OperatorPartitionInfo, OrderPreservationType,
    PhysicalOperator, PhysicalRef, SinkData, SinkState, set_estimated_cardinality,
};
use crate::operators::scan_batches::batch_offsets;
use crate::operators::{CollectedRows, CollectorKind, PhysicalResultCollector};
use crate::{ExecutionContext, Executor, QueryOptions, Sink, SinkFinalize, SinkResult, Source, SourceResult};

/// The rows of a CTE.
#[derive(Debug)]
pub enum CteRows {
    /// Chunks on the heap: a recursive CTE's recurring table and small working tables, and a
    /// materialised CTE of columns the collection cannot hold (none, or `BIT`).
    Chunks(Vec<DataChunk>),
    /// The working table of a materialised CTE (`PhysicalCTE::working_table`) or a large one of
    /// a recursive CTE, on the buffer manager: counted against `memory_limit`, and
    /// spilled to the temporary directory when memory runs short.
    Collection(ColumnDataCollection),
}

impl Default for CteRows {
    fn default() -> Self {
        Self::Chunks(Vec::new())
    }
}

impl CteRows {
    pub(crate) fn chunk_count(&self) -> usize {
        match self {
            Self::Chunks(chunks) => chunks.len(),
            Self::Collection(collection) => collection.chunk_count(),
        }
    }

    pub(crate) fn count(&self) -> usize {
        match self {
            Self::Chunks(chunks) => chunks.iter().map(DataChunk::len).sum(),
            Self::Collection(collection) => collection.count(),
        }
    }

    /// Reads chunk `index`, which exists, for the thread that owns `scan`.
    fn read(&self, scan: &mut CteRowsScan, index: usize, chunk: &mut DataChunk) -> Result<()> {
        match self {
            Self::Chunks(chunks) => {
                let source = &chunks[index];
                chunk.set_columns(source.columns().to_vec(), source.len());
                Ok(())
            }
            Self::Collection(collection) => {
                if scan.columns.is_empty() {
                    scan.columns = (0..collection.column_count()).collect();
                }
                collection.fetch_chunk(&mut scan.state, index, &scan.columns, chunk)
            }
        }
    }
}

/// One thread's reads of [`CteRows`] (`ColumnDataLocalScanState`): the blocks of the chunk it
/// read last, pinned until it reads the next.
#[derive(Debug, Default)]
struct CteRowsScan {
    state: ColumnDataScanState,
    /// The indexes of all columns.
    columns: Vec<usize>,
}

/// The rows a CTE reference reads: the materialised CTE, or a recursive CTE's working
/// table for the current iteration.
#[derive(Debug, Default)]
pub struct CteData {
    /// A definition or reader containing recursion needs a completed table.
    allow_exchange: bool,
    lookup: Option<Arc<RecurringLookup>>,
    /// Recursive working tables have no materialized definition.
    order: Option<OrderPreservationType>,
    batches: bool,
    rows: Mutex<Arc<CteRows>>,
    /// Includes scans in other pipeline graphs (e.g. a recursive CTE).
    consumers: AtomicUsize,
    /// The CTE operator materialising these rows (unset for recursive working tables),
    /// so scans can make their pipelines wait for it.
    sink: OnceLock<Weak<PhysicalCte>>,
}

impl SinkData for CteData {
    fn sink(&self) -> Option<PhysicalRef> {
        self.sink
            .get()
            .and_then(Weak::upgrade)
            .map(|sink| sink as PhysicalRef)
    }
}

impl CteData {
    pub(crate) fn recurring(plan: Option<&RecursiveKeys>) -> Self {
        Self {
            lookup: plan.map(|plan| Arc::new(RecurringLookup::new(plan))),
            ..Self::default()
        }
    }

    pub(crate) fn materialized(order: OrderPreservationType, batches: bool, allow_exchange: bool) -> Self {
        Self {
            allow_exchange,
            order: Some(order),
            batches,
            ..Self::default()
        }
    }

    fn set(&self, chunks: Vec<DataChunk>) {
        self.set_rows(CteRows::Chunks(chunks));
    }

    fn set_rows(&self, rows: CteRows) {
        *self.rows.lock().unwrap_or_else(PoisonError::into_inner) = Arc::new(rows);
    }

    fn snapshot(&self) -> Arc<CteRows> {
        Arc::clone(&self.rows.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// A materialised CTE (DuckDB's `PhysicalCTE`): sinks the CTE definition (its first
/// input) into [`CteData`], then the query using it (its second input) runs in the
/// pipeline above, after the materialisation.
#[derive(Debug)]
pub struct PhysicalCte {
    types: Vec<LogicalType>,
    data: Arc<CteData>,
    children: [PhysicalRef; 2],
    ctename: roastedduck_common::ByteString,
    table_index: u64,
    /// Whether the definition writes (a data-modifying CTE): everything the query side
    /// runs waits for it (`cte_body_has_side_effects`).
    body_has_side_effects: bool,
}

impl PhysicalCte {
    pub(crate) fn consumer_count(&self) -> usize {
        self.data.consumers.load(Ordering::Relaxed)
    }

    pub fn new(
        ctename: roastedduck_common::ByteString,
        table_index: u64,
        data: &Arc<CteData>,
        definition: PhysicalRef,
        query: PhysicalRef,
        body_has_side_effects: bool,
    ) -> Arc<Self> {
        let cte = Arc::new(Self {
            types: query.types().to_vec(),
            data: Arc::clone(data),
            children: [definition, query],
            ctename,
            table_index,
            body_has_side_effects,
        });
        let _ = data.sink.set(Arc::downgrade(&cte));
        cte
    }
}

impl PhysicalOperator for PhysicalCte {
    fn name(&self) -> &'static str {
        "CTE"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        Some(self)
    }
    fn parallel_sink(&self) -> bool {
        !self.sink_order_dependent() || self.data.batches
    }
    fn sink_order_dependent(&self) -> bool {
        self.data
            .order
            .is_some_and(|order| order != OrderPreservationType::NoOrder)
    }
    fn required_partition_info(&self) -> OperatorPartitionInfo {
        if self.data.batches {
            OperatorPartitionInfo::batch_index()
        } else {
            OperatorPartitionInfo::no_partition_info()
        }
    }
    fn is_cte(&self) -> bool {
        true
    }
    fn cte_allows_exchange(&self) -> bool {
        self.data.allow_exchange && !self.body_has_side_effects
    }
    fn cte_body_has_side_effects(&self) -> bool {
        self.body_has_side_effects
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        result.insert("CTE Name".to_owned(), self.ctename.clone());
        result.insert("Table Index".to_owned(), self.table_index.to_string());
        result.insert("Execution Mode".to_owned(), "PIPELINE_DEPENDENT".to_owned());
        if self.body_has_side_effects {
            result.insert("Run To Completion".to_owned(), "true");
        }
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

/// The chunks one thread materialised. Small input chunks (e.g. behind a selective
/// join) are packed into chunks of up to `STANDARD_VECTOR_SIZE` rows, as DuckDB's
/// `ColumnDataCollection` does, so that the CTE's scans do not produce tiny chunks.
#[derive(Debug, Default)]
pub struct CteLocal {
    chunks: Vec<DataChunk>,
    /// The chunk being packed.
    packing: Option<DataChunk>,
}

impl CteLocal {
    /// A recursive scan reads collection-sized chunks. Partition
    /// boundaries in the previous aggregation must not turn into
    /// separate tiny inputs to the next join.
    fn pack_frontier(chunks: Vec<DataChunk>) -> Result<Vec<DataChunk>> {
        if !chunks
            .windows(2)
            .any(|pair| pair.iter().all(|chunk| chunk.len() <= STANDARD_VECTOR_SIZE / 2))
        {
            return Ok(chunks);
        }
        let types: Vec<_> = chunks[0]
            .columns()
            .iter()
            .map(|column| column.logical_type().clone())
            .collect();
        let mut packed = Self::default();
        for chunk in &chunks {
            packed.push(chunk, &types)?;
        }
        packed.flush();
        Ok(packed.chunks)
    }


    /// Adds the rows of `chunk`, whose columns have `types`.
    fn push(&mut self, chunk: &DataChunk, types: &[LogicalType]) -> Result<()> {
        let count = chunk.len();
        if count == 0 {
            return Ok(());
        }
        let packed = self.packing.as_ref().map_or(0, DataChunk::len);
        if count > STANDARD_VECTOR_SIZE / 2 || packed + count > STANDARD_VECTOR_SIZE {
            self.flush();
        }
        if count > STANDARD_VECTOR_SIZE / 2 {
            self.chunks.push(chunk.compacted());
            return Ok(());
        }
        let packing = self.packing.get_or_insert_with(|| {
            DataChunk::new(
                types
                    .iter()
                    .map(|ty| Vector::flat(ty.clone(), STANDARD_VECTOR_SIZE))
                    .collect(),
                0,
            )
        });
        let offset = packing.len();
        // Compacting first copies the rows' strings into a heap of their own, which the
        // packed chunk then references (rather than the input's, e.g. a table block's).
        let compacted = chunk.compacted();
        for (index, column) in compacted.columns().iter().enumerate() {
            if column.logical_type().is_nested() {
                roastedduck_types::vector_ops::copy_rows(
                    column,
                    0,
                    count,
                    packing.column_mut(index),
                    offset,
                )?;
            } else {
                copy_into(column, count, packing.column_mut(index), offset)?;
            }
        }
        packing.set_len(offset + count);
        Ok(())
    }

    fn flush(&mut self) {
        if let Some(packing) = self.packing.take() {
            self.chunks.push(packing);
        }
    }
}

impl PhysicalCte {
    /// Whether the working table is a buffer-managed collection: unless the collection cannot
    /// hold the columns (none, or a type without a copy function), or blocks cannot be spilled
    /// (no temporary directory).
    ///
    /// Direct consumers receive the input chunks synchronously. If other
    /// readers require a copy and spilling is unavailable, retain the existing
    /// in-memory chunk fallback for those readers.
    fn buffer_managed(&self, ctx: &ExecutionContext) -> bool {
        let types = self.children[0].types();
        !types.is_empty()
            && ColumnDataCollection::supports(types)
            && ctx.env.buffer_manager.has_temporary_directory()
    }
}

/// Materialized rows from one worker, or one batch for order-sensitive
/// CTEs. A streamed CTE with no retained readers never allocates a batch.
#[derive(Debug)]
enum CteBatch {
    Collection(ColumnDataCollection, ColumnDataAppendState),
    Chunks(CteLocal),
}

impl CteBatch {
    /// Finish the append before queuing this batch. An earlier worker may
    /// need the buffer manager to evict these blocks in order to finish.
    fn finish(self) -> CteRows {
        match self {
            Self::Collection(collection, mut append) => {
                collection.finalize_append(&mut append);
                CteRows::Collection(collection)
            }
            Self::Chunks(mut local) => {
                local.flush();
                CteRows::Chunks(local.chunks)
            }
        }
    }
}

impl CteRows {
    fn append_to(self, rows: &mut Self) -> Result<()> {
        match (rows, self) {
            (Self::Collection(table), Self::Collection(batch)) => table.combine(batch),
            (Self::Chunks(chunks), Self::Chunks(mut batch)) => {
                chunks.append(&mut batch);
                Ok(())
            }
            _ => Err(Error::internal("CTE sink states of different kinds")),
        }
    }
}

#[derive(Debug, Default)]
pub struct CteSinkLocal {
    index: u64,
    batch: Option<CteBatch>,
}

#[derive(Debug, Default)]
pub struct CteGlobal {
    rows: CteRows,
    /// Preserve gaps and UNION arm ordering without allocating empty batches.
    batches: BTreeMap<u64, CteRows>,
}

impl PhysicalCte {
    fn start_batch(&self, ctx: &ExecutionContext) -> Result<CteBatch> {
        if !self.buffer_managed(ctx) {
            return Ok(CteBatch::Chunks(CteLocal::default()));
        }
        let mut collection = ColumnDataCollection::new(
            ctx.env.buffer_manager.clone(),
            self.children[0].types().to_vec(),
            MemoryTag::ColumnData,
        )?;
        let mut append = ColumnDataAppendState::default();
        collection.initialize_append(&mut append)?;
        Ok(CteBatch::Collection(collection, append))
    }

    fn flush_batch(&self, global: &Mutex<CteGlobal>, local: &mut CteSinkLocal) -> Result<()> {
        let Some(batch) = local.batch.take() else {
            return Ok(());
        };
        let batch = batch.finish();
        let mut state = global.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.data.batches {
            return batch.append_to(&mut state.rows);
        }
        if state.batches.insert(local.index, batch).is_some() {
            return Err(Error::internal("Multiple writers for one materialized CTE batch"));
        }
        Ok(())
    }
}

impl Sink for PhysicalCte {
    type Global = Mutex<CteGlobal>;
    type Local = CteSinkLocal;

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<Self::Global> {
        let mut state = CteGlobal::default();
        if self.buffer_managed(ctx) {
            state.rows = CteRows::Collection(ColumnDataCollection::new(
                ctx.env.buffer_manager.clone(),
                self.children[0].types().to_vec(),
                MemoryTag::ColumnData,
            )?);
        }
        Ok(Mutex::new(state))
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<CteSinkLocal> {
        Ok(CteSinkLocal::default())
    }

    fn next_batch(
        &self,
        _: &ExecutionContext,
        global: &Self::Global,
        local: &mut Self::Local,
        partition: &crate::PartitionInfo,
    ) -> Result<()> {
        self.flush_batch(global, local)?;
        local.index = partition.batch_index;
        Ok(())
    }

    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        _: &Self::Global,
        local: &mut CteSinkLocal,
    ) -> Result<SinkResult> {
        let batch = match &mut local.batch {
            Some(batch) => batch,
            None => local.batch.insert(self.start_batch(ctx)?),
        };
        match batch {
            CteBatch::Collection(collection, append) => collection.append(append, chunk)?,
            CteBatch::Chunks(local) => local.push(chunk, self.children[0].types())?,
        }
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(&self, _: &ExecutionContext, global: &Self::Global, mut local: CteSinkLocal) -> Result<()> {
        self.flush_batch(global, &mut local)
    }

    fn finalize(&self, _: &ExecutionContext, global: &mut Self::Global) -> Result<SinkFinalize> {
        let state = global.get_mut().unwrap_or_else(PoisonError::into_inner);
        for batch in std::mem::take(&mut state.batches).into_values() {
            batch.append_to(&mut state.rows)?;
        }
        self.data.set_rows(std::mem::take(&mut state.rows));
        Ok(SinkFinalize::Ready)
    }
}

/// Scans a CTE's rows (DuckDB's `CTE_SCAN` / `RECURSIVE_CTE_SCAN`).
#[derive(Debug)]
pub struct PhysicalCteScan {
    pub(crate) consumer_index: usize,
    types: Vec<LogicalType>,
    data: Arc<CteData>,
    /// Whether the scan is inside a recursive CTE that the CTE it reads is outside of
    /// (the recursive CTE then waits for the materialisation instead).
    external: bool,
    cte_index: u64,
    /// Whether it reads a recursive CTE's working table (`RECURSIVE_CTE_SCAN`).
    recursive: bool,
    recurring: bool,
}

impl PhysicalCteScan {
    pub(crate) fn recursive_input(&self, index: u64) -> Option<(usize, usize)> {
        if !self.recursive || self.cte_index != index {
            return None;
        }
        let rows = self.data.snapshot();
        Some((rows.chunk_count(), rows.count()))
    }

    pub fn new(types: Vec<LogicalType>, data: Arc<CteData>, external: bool, cte_index: u64) -> Self {
        let consumer_index = data.consumers.fetch_add(1, Ordering::Relaxed);
        Self {
            consumer_index,
            types,
            data,
            external,
            cte_index,
            recursive: false,
            recurring: false,
        }
    }

    /// A scan of a recursive CTE's working table.
    pub fn working_table(
        types: Vec<LogicalType>,
        data: Arc<CteData>,
        cte_index: u64,
        recurring: bool,
    ) -> Self {
        Self {
            recurring,
            consumer_index: 0,
            recursive: true,
            ..Self::new(types, data, false, cte_index)
        }
    }
}

impl PhysicalOperator for PhysicalCteScan {
    fn name(&self) -> &'static str {
        if self.recurring {
            "REC_REC_CTE_SCAN"
        } else if self.recursive {
            "REC_CTE_SCAN"
        } else {
            "CTE_SCAN"
        }
    }
    fn profiler_name(&self) -> String {
        if self.recurring {
            "RECURSIVE_RECURRING_CTE_SCAN"
        } else if self.recursive {
            "RECURSIVE_CTE_SCAN"
        } else {
            "CTE_SCAN"
        }
        .to_owned()
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        result.insert("CTE Index".to_owned(), self.cte_index.to_string());
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &[]
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn parallel_source(&self) -> bool {
        true
    }
    fn supports_partitioning(&self, partition: &OperatorPartitionInfo) -> bool {
        self.data.batches && partition.batch_index && !partition.requires_partition_columns()
    }
    fn source_order(&self) -> OrderPreservationType {
        self.data.order.unwrap_or(OrderPreservationType::InsertionOrder)
    }
    fn source_dependencies(&self) -> Vec<PhysicalRef> {
        if self.external {
            return Vec::new();
        }
        self.data.sink().into_iter().collect()
    }
}

/// One thread's scan of a CTE, with the chunks it claimed and has not read yet.
#[derive(Debug, Default)]
pub struct CteScanLocal {
    scan: CteRowsScan,
    batch_index: u64,
    claimed: std::ops::Range<usize>,
}

/// How many consecutive chunks a thread claims at once: a few, once there are enough to go
/// round, so that it reads on in the blocks it has pinned rather than every thread pinning
/// every block.
fn chunks_per_claim(chunk_count: usize) -> usize {
    (chunk_count / 64).clamp(1, 8)
}

/// Rows captured at scan start. Each ordered batch is owned by one worker,
/// even when its collection spans multiple chunks or segments.
#[derive(Debug)]
pub struct CteScanGlobal {
    rows: Arc<CteRows>,
    next: AtomicUsize,
    offsets: Option<Vec<usize>>,
}

impl CteScanGlobal {
    fn claims(&self) -> usize {
        self.offsets
            .as_ref()
            .map_or_else(|| self.rows.chunk_count(), |offsets| offsets.len() - 1)
    }
}

impl Source for PhysicalCteScan {
    type Global = CteScanGlobal;
    type Local = CteScanLocal;

    fn global_source_state(&self, ctx: &ExecutionContext, _: Option<&SinkState>) -> Result<Self::Global> {
        let rows = self.data.snapshot();
        let offsets = ctx.source_batch_size.map(|size| {
            let threads = ctx.env.threads();
            match &*rows {
                CteRows::Chunks(chunks) => {
                    let sizes = chunks.iter().map(DataChunk::len);
                    batch_offsets(sizes.clone(), sizes.sum(), size, threads)
                }
                CteRows::Collection(collection) => {
                    batch_offsets(collection.chunk_row_counts(), collection.count(), size, threads)
                }
            }
        });
        Ok(CteScanGlobal {rows, next: AtomicUsize::new(0), offsets})
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<Self::Local> {
        Ok(CteScanLocal::default())
    }

    fn progress(&self, global: &Self::Global) -> Option<f64> {
        Some(crate::operator::progress_fraction(
            global.next.load(Ordering::Relaxed),
            global.claims(),
        ))
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        global: &Self::Global,
        local: &mut Self::Local,
    ) -> Result<SourceResult> {
        let count = global.claims();
        if local.claimed.is_empty() {
            if let Some(offsets) = &global.offsets {
                let index = global.next.fetch_add(1, Ordering::Relaxed);
                if index >= count {
                    return Ok(SourceResult::Finished);
                }
                local.batch_index = index as u64;
                local.claimed = offsets[index]..offsets[index + 1];
            } else {
                let start = global
                    .next
                    .fetch_add(chunks_per_claim(count), Ordering::Relaxed)
                    .min(count);
                local.claimed = start..(start + chunks_per_claim(count)).min(count);
            }
        }
        if let Some(index) = local.claimed.next() {
            let start = self
                .data
                .lookup
                .as_ref()
                .map(|lookup| (lookup, std::time::Instant::now()));
            global.rows.read(&mut local.scan, index, chunk)?;
            if let Some((lookup, start)) = start {
                lookup.record_scan(chunk.len(), start);
            }
        }
        Ok(
            if !local.claimed.is_empty() || global.next.load(Ordering::Relaxed) < count {
                SourceResult::HaveMoreOutput
            } else {
                SourceResult::Finished
            },
        )
    }

    fn partition_data(
        &self,
        _: &Self::Global,
        local: &Self::Local,
        _: &OperatorPartitionInfo,
    ) -> Result<OperatorPartitionData> {
        Ok(OperatorPartitionData {
            batch_index: local.batch_index,
            partition_data: Vec::new(),
        })
    }

    fn max_threads(&self, global: &Self::Global) -> usize {
        global.claims().max(1)
    }
}

/// `WITH RECURSIVE` (DuckDB's `PhysicalRecursiveCTE`): runs the anchor once, then the
/// recursive part repeatedly over the rows the previous iteration produced (the working
/// table), until an iteration produces no new rows. Without `ALL`, rows already produced
/// are discarded.
///
/// With `USING KEY`, rows contribute to their key's payload aggregates
/// (LAST by default). The final state is returned once recursion ends. `recurring.<name>` reads the recurring table: the rows of
/// all iterations so far, or the keyed table with `USING KEY`.
///
/// Both parts run as nested executions; data they read from outside the CTE (delim
/// joins, materialised CTEs) is produced by the outer plan first.
#[derive(Debug)]
pub struct PhysicalRecursiveCte {
    changing: Arc<std::collections::HashSet<usize>>,
    invocations: AtomicU64,
    types: Vec<LogicalType>,
    union_all: bool,
    working_table: Arc<CteData>,
    /// The anchor and the recursive part.
    parts: [PhysicalRef; 2],
    external: Vec<Arc<dyn SinkData>>,
    ctename: roastedduck_common::ByteString,
    table_index: u64,
    /// The key columns of `USING KEY` (`distinct_idx`), if any.
    key_columns: Option<RecursiveKeys>,
    /// The table `recurring.<name>` reads, when the recursive part reads it.
    recurring_table: Option<Arc<CteData>>,
}

impl PhysicalRecursiveCte {
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the fields of DuckDB's operator"
    )]
    pub(crate) fn new(
        (ctename, table_index): (roastedduck_common::ByteString, u64),
        types: Vec<LogicalType>,
        union_all: bool,
        working_table: Arc<CteData>,
        parts: [PhysicalRef; 2],
        external: Vec<Arc<dyn SinkData>>,
        key_columns: Option<RecursiveKeys>,
        recurring_table: Option<Arc<CteData>>,
        changing: std::collections::HashSet<usize>,
    ) -> Self {
        Self {
            changing: Arc::new(changing),
            invocations: AtomicU64::new(0),
            types,
            union_all,
            working_table,
            parts,
            external,
            ctename,
            table_index,
            key_columns,
            recurring_table,
        }
    }

    /// Runs `plan` to completion in a nested executor and returns its rows: small results in
    /// chunks, which cost less for the many short iterations of most recursions, and large ones
    /// in a collection (`PhysicalRecursiveCTE::working_table`).
    fn run(
        &self,
        plan: &PhysicalRef,
        ctx: &ExecutionContext,
        recursive: Option<&mut RecursiveExecution>,
    ) -> Result<CteRows> {
        // Each worker buffers its result privately. The collector
        // publishes the chunks at combine, before the next epoch starts.
        let mut collector = PhysicalResultCollector::with_kind(
            Arc::clone(plan),
            CollectorKind::Materialized { parallel: recursive.is_some() },
        );
        if self.supports_collections() {
            collector = collector.with_max_heap_chunks(MAX_HEAP_CHUNKS);
        }
        let root: PhysicalRef = Arc::new(collector);
        let options = QueryOptions {
            profiler: ctx.profiler.clone(),
            estimates: ctx.client.estimates.clone(),
            deadline: ctx.client.deadline,
            force_external: ctx.client.force_external,
            verify_parallelism: ctx.client.verify_parallelism,
            force_fetch_row: ctx.client.force_fetch_row,
            combine_small_chunks: ctx.client.combine_small_chunks,
            debug_verify_vector: ctx.client.debug_verify_vector,
            verification_casts: ctx.client.verification_casts.clone(),
            ..QueryOptions::default()
        };
        let state = match recursive {
            Some(cache) => Executor::execute_recursive(root, Arc::clone(&ctx.env), &options, cache)?,
            None => Executor::execute_with(&root, Arc::clone(&ctx.env), &options)?,
        };
        Ok(match PhysicalResultCollector::take_rows(&state)? {
            CollectedRows::Chunks(chunks) => CteRows::Chunks(CteLocal::pack_frontier(chunks)?),
            CollectedRows::Collection(collection) => CteRows::Collection(collection),
        })
    }

    /// Whether iterations may be kept in collections. The rows of a recurring table and of
    /// `USING KEY` are collected over all iterations, in chunks and values on the heap.
    fn supports_collections(&self) -> bool {
        self.key_columns.is_none()
            && self.recurring_table.is_none()
            && !self.types.is_empty()
            && ColumnDataCollection::supports(&self.types)
    }

    /// The rows of `produced` that no earlier iteration produced (`ProbeHT`).
    fn new_rows(
        &self,
        ctx: &ExecutionContext,
        seen: &mut Groups,
        produced: CteRows,
        execution: &RecursiveExecution,
    ) -> Result<CteRows> {
        let collection = match produced {
            CteRows::Chunks(chunks) => {
                return Ok(CteRows::Chunks(seen.new_rows(ctx, &self.types, chunks, execution)?));
            }
            CteRows::Collection(collection) => collection,
        };
        let mut rows = ColumnDataCollection::new(
            ctx.env.buffer_manager.clone(),
            self.types.clone(),
            MemoryTag::ColumnData,
        )?;
        let mut append = ColumnDataAppendState::default();
        rows.initialize_append(&mut append)?;
        let mut scan = collection.initialize_scan();
        loop {
            let mut chunks = Vec::with_capacity(MAX_HEAP_CHUNKS);
            while chunks.len() < MAX_HEAP_CHUNKS
                && let Some(chunk) = collection.scan(&mut scan)?
            {
                chunks.push(chunk);
            }
            if chunks.is_empty() {
                break;
            }
            for chunk in seen.new_rows(ctx, &self.types, chunks, execution)? {
                rows.append(&mut append, &chunk)?;
            }
        }
        rows.finalize_append(&mut append);
        Ok(CteRows::Collection(rows))
    }
}

/// How many chunks of an iteration a thread keeps on the heap (up to 128K rows).
const MAX_HEAP_CHUNKS: usize = 64;

impl PhysicalOperator for PhysicalRecursiveCte {
    fn name(&self) -> &'static str {
        "REC_CTE"
    }
    fn profiler_name(&self) -> String {
        "RECURSIVE_CTE".to_owned()
    }
    fn explain_children(&self) -> &[PhysicalRef] {
        &self.parts
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        result.insert("CTE Name".to_owned(), self.ctename.clone());
        result.insert("Table Index".to_owned(), self.table_index.to_string());
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &[]
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn source_dependencies(&self) -> Vec<PhysicalRef> {
        self.external.iter().filter_map(|data| data.sink()).collect()
    }
}

/// The rows of the current iteration and those produced so far (without `ALL`).
#[derive(Debug, Default)]
pub struct RecursiveCteState {
    iteration: Mutex<Option<Iteration>>,
    // The iteration lock remains held during recursive execution. A progress
    // poll must not block on the inner query or hold it up.
    progress: AtomicU64,
}

#[derive(Debug, Default)]
struct RecursiveProgress {
    anchor: usize,
    previous: usize,
    current: usize,
    start: usize,
    emitted: usize,
}

impl RecursiveProgress {
    fn begin(&mut self, rows: &CteRows) {
        self.previous = self.current;
        self.current = rows.count();
        self.start = self.emitted;
    }

    /// DuckDB's `RecursiveCTEGlobalSourceState::GetProgress`. A shrinking
    /// iteration can predict the remaining work as a geometric series.
    #[allow(clippy::cast_precision_loss, reason = "estimated progress")]
    fn fraction(&self, draining: bool) -> f64 {
        if draining {
            return crate::operator::progress_fraction(self.emitted, self.start.saturating_add(self.current));
        }
        let emitted = self.emitted as f64;
        let anchor = self.anchor.max(1) as f64;
        let mut fraction = 1.0 - 1.0 / (1.0 + (1.0 + emitted / anchor).log2());
        if self.current < self.previous {
            let current = self.current as f64;
            let ratio = current / self.previous as f64;
            let total = self.start as f64 + current / (1.0 - ratio);
            if total > 0.0 {
                fraction = fraction.max(emitted / total);
            }
        }
        fraction.min(0.999)
    }
}

/// An iteration's result being returned (DuckDB's `RecursiveCTEState`).
#[derive(Debug)]
struct Iteration {
    execution: RecursiveExecution,
    progress: RecursiveProgress,
    /// Distinct rows for UNION or persistent aggregate states by key slot.
    seen: Groups,
    /// The non-empty chunks this iteration produced; the next iteration's working table.
    rows: CteRows,
    /// The next chunk of `rows` to return.
    next: usize,
    scan: CteRowsScan,
    /// The rows of the recurring table without `USING KEY`.
    recurring: Vec<DataChunk>,
    /// The keyed table of `USING KEY`.
    keyed: KeyedRows,
    /// Whether the recursion ended; `rows` then holds the keyed table's rows.
    finished: bool,
}

/// The rows of a `USING KEY` recursion, one per key in the order the keys first
/// appeared (DuckDB's hash table grouped on the keys with `LAST` of the other columns).
#[derive(Debug)]
struct KeyedRows {
    keys: ExpressionExecutor,
    arguments: Vec<ExpressionExecutor>,
    state: IndexedRows,
}

/// A key may change several times (even back to its original value) before
/// the iteration finishes. Compare its final payload against the snapshot.
#[derive(Default)]
struct KeyDelta {
    slots: Vec<usize>,
    before: HashMap<usize, Option<Vec<Value>>>,
}

impl KeyDelta {
    fn record(&mut self, slot: usize, previous: impl FnOnce() -> Option<Vec<Value>>) {
        self.before.entry(slot).or_insert_with(|| {
            self.slots.push(slot);
            previous()
        });
    }

    /// Compare finalized values under the same equality rules as GROUP BY.
    /// Keep the actual value in the recurring table even if it compares
    /// equal and therefore does not trigger another iteration.
    fn changed(self, keyed: &KeyedRows, plan: &RecursiveKeys) -> Result<Vec<usize>> {
        let mut changed = Vec::new();
        let mut comparisons: Vec<_> = plan.comparisons.iter().map(|expr| {
            expr.as_ref().map(|e| ExpressionExecutor::new(vec![e.clone()]))
        }).collect();
        for batch in self.slots.chunks(STANDARD_VECTOR_SIZE / 2) {
            let mut dirty: Vec<_> = batch.iter().map(|slot| self.before[slot].is_none()).collect();
            for (&index, comparison) in plan.payload.iter().zip(&mut comparisons) {
                let mut pairs = Vec::new();
                for (row, &slot) in batch.iter().enumerate() {
                    if dirty[row] {
                        continue;
                    }
                    let Some(old) = &self.before[&slot] else { continue };
                    let a = &old[index];
                    let b = &keyed.state.rows[slot][index];
                    if a.compare_not_distinct(b) != Some(std::cmp::Ordering::Equal) {
                        if comparison.is_none() {
                            dirty[row] = true;
                        } else {
                            pairs.push((row, a, b));
                        }
                    }
                }
                if let Some(executor) = comparison
                    && !pairs.is_empty()
                {
                    let count = 2 * pairs.len();
                    let mut input = Vector::flat(pairs[0].1.logical_type().clone(), count);
                    for (i, (_, a, b)) in pairs.iter().enumerate() {
                        input.set_value(2 * i, a)?;
                        input.set_value(2 * i + 1, b)?;
                    }
                    let mut output = DataChunk::default();
                    executor.execute(&DataChunk::new(vec![input], count), &mut output)?;
                    let keys = output.column(0);
                    for (i, (row, _, _)) in pairs.into_iter().enumerate() {
                        dirty[row] = keys
                            .get_value(2 * i)
                            .compare_not_distinct(&keys.get_value(2 * i + 1))
                            != Some(std::cmp::Ordering::Equal);
                    }
                }
            }
            changed.extend(
                batch
                    .iter()
                    .zip(dirty)
                    .filter_map(|(&slot, dirty)| dirty.then_some(slot)),
            );
        }
        Ok(changed)
    }
}

/// The working table sees the original rows under UNION ALL. Only
/// recurring reads, UNION feedback and the final drain need the results
/// of the accumulated states. Key slots stay stable across iterations.
#[derive(Debug)]
pub(crate) struct RecursiveKeys {
    columns: Vec<usize>,
    keys: Vec<Expression>,
    payload: Vec<usize>,
    comparisons: Vec<Option<Expression>>,
    aggregates: Vec<AggregateObject>,
    arguments: Vec<Vec<Expression>>,
}

impl RecursiveKeys {
    pub(crate) fn new(
        client: Option<&roastedduck_planner::ClientContext>,
        columns: &[usize],
        keys: Vec<Expression>,
        types: &[LogicalType],
        expressions: Vec<Expression>,
    ) -> Result<Self> {
        let payload: Vec<_> = (0..types.len()).filter(|i| !columns.contains(i)).collect();
        if !expressions.is_empty() && expressions.len() != payload.len() {
            return Err(Error::invalid_input("Invalid number of USING KEY aggregates"));
        }
        let comparisons = payload
            .iter()
            .map(|&index| {
                let key = crate::plan_generator::collated_reference(client, &types[index], 0)?;
                Ok((!matches!(key.kind, ExpressionKind::Reference(_))).then_some(key))
            })
            .collect::<Result<_>>()?;
        let mut aggregates = Vec::new();
        let mut arguments = Vec::new();
        let mut direct = true;
        for (expression, &index) in expressions.into_iter().zip(&payload) {
            let ExpressionKind::Aggregate(aggregate) = expression.kind else {
                return Err(Error::invalid_input("Expected a USING KEY aggregate"));
            };
            direct &= aggregate.function.name.as_ref() == "last"
                && aggregate.children.len() == 1
                && matches!(&aggregate.children[0].kind, ExpressionKind::Reference(r) if r.index == index as u64);
            aggregates.push(AggregateObject {
                function: aggregate.function,
                bind_data: aggregate.bind_info,
                child_count: aggregate.children.len(),
            });
            arguments.push(aggregate.children);
        }
        // The implicit LAST of each input needs no separate aggregate state.
        if direct {
            aggregates.clear();
            arguments.clear();
        }
        Ok(Self { columns: columns.to_vec(), keys, payload, comparisons, aggregates, arguments })
    }
}

fn slot_groups(slots: &[usize]) -> Result<(DataChunk, Vector)> {
    let mut column = Vector::flat(LogicalType::UBIGINT, slots.len());
    for (i, &slot) in slots.iter().enumerate() {
        column.set_value(i, &Value::ubigint(slot as u64))?;
    }
    let hashes = hash_columns(&[&column], slots.len())?;
    Ok((DataChunk::new(vec![column], slots.len()), hashes))
}

impl KeyedRows {
    /// Capture a slot's previous value once, even if many candidates
    /// update it across input chunks. Keep the first spelling of its keys.
    fn assign(
        &mut self,
        chunk: &DataChunk,
        plan: &RecursiveKeys,
        mut delta: Option<&mut KeyDelta>,
    ) -> Result<Vec<usize>> {
        let mut keys = DataChunk::default();
        self.keys.execute(chunk, &mut keys)?;
        let slots = self.state.assign_slots(&keys)?;
        for (row, &slot) in slots.iter().enumerate() {
            if slot == self.state.rows.len() {
                self.state.rows.push(
                    chunk
                        .columns()
                        .iter()
                        .map(|column| column.get_value(row))
                        .collect(),
                );
                if let Some(changes) = delta.as_deref_mut() {
                    changes.record(slot, || None);
                }
            } else {
                if let Some(changes) = delta.as_deref_mut() {
                    changes.record(slot, || Some(self.state.rows[slot].clone()));
                }
                if plan.aggregates.is_empty() {
                    for &index in &plan.payload {
                        self.state.rows[slot][index] = chunk.column(index).get_value(row);
                    }
                }
            }
        }
        Ok(slots)
    }

    fn materialize(
        &mut self,
        table: &mut GroupedAggregateHashTable,
        plan: &RecursiveKeys,
        slots: &[usize],
    ) -> Result<()> {
        if plan.aggregates.is_empty() {
            return Ok(());
        }
        for batch in slots.chunks(STANDARD_VECTOR_SIZE) {
            let (groups, hashes) = slot_groups(batch)?;
            let results = table.fetch_aggregates(&groups, &hashes)?;
            for (&index, values) in plan.payload.iter().zip(results) {
                for (row, &slot) in batch.iter().enumerate() {
                    self.state.rows[slot][index] = values.get_value(row);
                }
            }
        }
        Ok(())
    }

    /// The rows as chunks of `types`.
    fn chunks(&self, types: &[LogicalType]) -> Result<Vec<DataChunk>> {
        self.selected_chunks(types, 0..self.state.rows.len())
    }

    fn selected_chunks(
        &self,
        types: &[LogicalType],
        mut slots: impl ExactSizeIterator<Item = usize>,
    ) -> Result<Vec<DataChunk>> {
        let mut result = Vec::with_capacity(slots.len().div_ceil(STANDARD_VECTOR_SIZE));
        while slots.len() != 0 {
            let count = slots.len().min(STANDARD_VECTOR_SIZE);
            let mut columns: Vec<Vector> = types.iter().map(|ty| Vector::flat(ty.clone(), count)).collect();
            for (row, slot) in slots.by_ref().take(count).enumerate() {
                for (column, value) in columns.iter_mut().zip(&self.state.rows[slot]) {
                    column.set_value(row, value)?;
                }
            }
            result.push(DataChunk::new(columns, count));
        }
        Ok(result)
    }
}

impl PhysicalRecursiveCte {
    /// The non-empty chunks of an iteration's output, without rows produced before
    /// unless `ALL`.
    fn iteration_rows(
        &self,
        ctx: &ExecutionContext,
        seen: &mut Groups,
        keyed: &mut KeyedRows,
        mut produced: CteRows,
        execution: &mut RecursiveExecution,
    ) -> Result<CteRows> {
        if let CteRows::Chunks(chunks) = &mut produced {
            chunks.retain(|chunk| !chunk.is_empty());
        }
        if let Some(keys) = &self.key_columns {
            let CteRows::Chunks(produced) = produced else {
                return Err(Error::internal("USING KEY iterations are collected in chunks"));
            };
            let seen = seen.single()?;
            let count = produced.iter().map(DataChunk::len).sum();
            let start = execution.hash_input(count);
            let mut delta = (!self.union_all || self.recurring_table.is_some()).then(KeyDelta::default);
            keyed.apply_candidates(
                ctx,
                seen,
                &produced,
                keys,
                delta.as_mut(),
                (!self.union_all).then_some(&mut *execution),
            )?;
            if let Some(start) = start {
                execution.commit(start);
            }
            if let Some(changes) = delta {
                keyed.materialize(seen, keys, &changes.slots)?;
                if !self.union_all {
                    let touched = changes.slots.len();
                    let new_keys = if start.is_some() {
                        changes.before.values().filter(|old| old.is_none()).count()
                    } else {
                        0
                    };
                    let changed = changes.changed(keyed, keys)?;
                    if let Some(start) = start {
                        execution.delta(
                            start,
                            count,
                            touched,
                            new_keys,
                            changed.len(),
                        );
                    }
                    return keyed
                        .selected_chunks(&self.types, changed.into_iter())
                        .map(CteRows::Chunks);
                }
            }
            return Ok(CteRows::Chunks(produced));
        }
        if self.union_all {
            Ok(produced)
        } else {
            let start = execution.hash_input(produced.count());
            let rows = self.new_rows(ctx, seen, produced, execution)?;
            if let Some(start) = start {
                execution.distinct(start, rows.count());
            }
            Ok(rows)
        }
    }
}

impl Source for PhysicalRecursiveCte {
    type Global = RecursiveCteState;
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, _: Option<&SinkState>) -> Result<RecursiveCteState> {
        Ok(RecursiveCteState::default())
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &RecursiveCteState) -> Result<()> {
        Ok(())
    }

    /// Returns each iteration's rows before running the next one, so a `LIMIT` above
    /// stops an unbounded recursion (`PhysicalRecursiveCTE::GetData`).
    fn progress(&self, global: &RecursiveCteState) -> Option<f64> {
        Some(f64::from_bits(global.progress.load(Ordering::Relaxed)))
    }

    fn get_data(
        &self,
        ctx: &ExecutionContext,
        chunk: &mut DataChunk,
        state: &RecursiveCteState,
        (): &mut (),
    ) -> Result<SourceResult> {
        let mut guard = state.iteration.lock().unwrap_or_else(PoisonError::into_inner);
        let mut anchor = guard.is_none();
        if anchor {
            let (groups, aggregates) = match &self.key_columns {
                Some(plan) => (vec![LogicalType::UBIGINT], plan.aggregates.as_slice()),
                None => (self.types.clone(), &[][..]),
            };
            let mut seen = Groups::Single(Box::new(GroupedAggregateHashTable::new(
                ctx.env.buffer_manager.clone(),
                groups,
                aggregates,
                initial_capacity(),
                0,
            )?));
            let mut keyed = KeyedRows {
                keys: ExpressionExecutor::new(
                    self.key_columns
                        .as_ref()
                        .map(|plan| plan.keys.clone())
                        .unwrap_or_default(),
                ),
                arguments: self
                    .key_columns
                    .iter()
                    .flat_map(|plan| plan.arguments.iter().cloned())
                    .map(ExpressionExecutor::new)
                    .collect(),
                state: IndexedRows::new(
                    self.recurring_table
                        .as_ref()
                        .and_then(|data| data.lookup.as_deref()),
                ),
            };
            let mut execution = RecursiveExecution::new(
                Arc::clone(&self.changing),
                self.table_index,
                self.union_all && self.key_columns.is_none(),
                self.invocations.fetch_add(1, Ordering::Relaxed) + 1,
                ctx.operator_logger(self),
            );
            keyed.state.metrics.enabled = execution.timer().is_some();
            let anchor = self.run(&self.parts[0], ctx, None)?;
            let rows = self.iteration_rows(ctx, &mut seen, &mut keyed, anchor, &mut execution)?;
            let mut progress = RecursiveProgress::default();
            progress.begin(&rows);
            progress.anchor = progress.current;
            *guard = Some(Iteration {
                execution,
                progress,
                seen,
                rows,
                next: 0,
                scan: CteRowsScan::default(),
                recurring: Vec::new(),
                keyed,
                finished: false,
            });
        }
        let Some(iteration) = guard.as_mut() else {
            return Err(Error::internal("recursive CTE without an iteration"));
        };
        // With `USING KEY` the rows are only returned once the recursion ends.
        let returns_iterations = self.key_columns.is_none();
        loop {
            if (returns_iterations || iteration.finished)
                && iteration.next < iteration.rows.chunk_count()
            {
                iteration.rows.read(&mut iteration.scan, iteration.next, chunk)?;
                iteration.next += 1;
                iteration.progress.emitted += chunk.len();
                if iteration.finished {
                    iteration.execution.drained(chunk.len());
                }
                let fraction = iteration.progress.fraction(iteration.finished);
                // Positive IEEE fractions have the same bit ordering as u64.
                state.progress.fetch_max(fraction.to_bits(), Ordering::Relaxed);
                return Ok(SourceResult::HaveMoreOutput);
            }
            if iteration.finished {
                iteration.keyed.state.finish_metrics();
                iteration.execution.complete(&iteration.keyed.state.metrics)?;
                state.progress.store(1.0_f64.to_bits(), Ordering::Relaxed);
                return Ok(SourceResult::Finished);
            }
            // Even an empty anchor can seed a recursive aggregate such as
            // count(*). Only an empty result of the recursive term ends it.
            if !anchor && iteration.rows.count() == 0 {
                iteration.finished = true;
                if let Some(plan) = &self.key_columns {
                    let start = iteration.execution.timer();
                    if self.union_all && self.recurring_table.is_none() && !plan.aggregates.is_empty() {
                        for start in (0..iteration.keyed.state.rows.len()).step_by(STANDARD_VECTOR_SIZE) {
                            let end = (start + STANDARD_VECTOR_SIZE).min(iteration.keyed.state.rows.len());
                            iteration.keyed.materialize(
                                iteration.seen.single()?,
                                plan,
                                &(start..end).collect::<Vec<_>>(),
                            )?;
                        }
                    }
                    iteration.rows = CteRows::Chunks(iteration.keyed.chunks(&self.types)?);
                    if let Some(start) = start {
                        iteration.execution.finish_drain(start);
                    }
                    iteration.progress.begin(&iteration.rows);
                    iteration.next = 0;
                }
                continue;
            }
            if let Some(recurring) = &self.recurring_table {
                if returns_iterations {
                    if let CteRows::Chunks(chunks) = &iteration.rows {
                        iteration.recurring.extend(chunks.iter().cloned());
                    }
                    recurring.set(iteration.recurring.clone());
                } else if recurring.consumers.load(Ordering::Relaxed) != 0 {
                    recurring.set(iteration.keyed.chunks(&self.types)?);
                }
            }
            anchor = false;
            iteration.execution.begin(&iteration.rows);
            iteration.scan = CteRowsScan::default();
            self.working_table.set_rows(std::mem::take(&mut iteration.rows));
            let mut run = || self.run(&self.parts[1], ctx, Some(&mut iteration.execution));
            let produced = match self
                .recurring_table
                .as_ref()
                .and_then(|data| data.lookup.as_ref())
            {
                Some(lookup) => lookup.with_snapshot(&mut iteration.keyed.state, run)?,
                None => run()?,
            };
            iteration.rows = self.iteration_rows(
                ctx,
                &mut iteration.seen,
                &mut iteration.keyed,
                produced,
                &mut iteration.execution,
            )?;
            iteration.progress.begin(&iteration.rows);
            iteration.next = 0;
        }
    }
}
