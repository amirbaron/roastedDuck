use crate::operator::aggregate_names;
use roastedduck_common::tree_renderer::RenderParams;
use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use roastedduck_buffer::BufferManager;
use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::{AggregateInput, StateMemory};
use roastedduck_function::{AggregateOps, StatePtr};
use roastedduck_planner::expression::BoundAggregateExpression as BoundAggregate;
use roastedduck_row::hash::hash_columns;
use roastedduck_row::{PartitionedTupleData, TupleDataCollection};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use crate::aggregate_hashtable::{GroupedAggregateHashTable, initial_capacity};
use crate::operator::{
    ErasedSink, ErasedSource, PhysicalOperator, PhysicalRef, SinkState, set_estimated_cardinality,
};
use crate::operators::hash_aggregate::{
    abandon_table, external_radix_bits, finalize_capacity, partition_bytes, partition_rows, repartitioned,
    table_data,
};
use crate::operators::radix_sink::{RadixMemory, RadixSinkConfig, RadixSinkTable, initial_radix_bits};
use crate::{ExecutionContext, ExpressionExecutor, Sink, SinkFinalize, SinkResult, Source, SourceResult};

/// One state per aggregate, allocated together in a single aligned buffer.
pub struct AggregateStates {
    memory: NonNull<u8>,
    layout: Layout,
    offsets: Vec<usize>,
    ops: Vec<std::sync::Arc<dyn AggregateOps>>,
    /// The memory the states allocate as they grow (DuckDB's `ArenaAllocator` of the
    /// states), released after the states are destroyed.
    state_memory: Option<StateMemory>,
    /// The memory of states combined into these, which may now own it (DuckDB's
    /// `stored_allocators`).
    stored_memory: Vec<StateMemory>,
    /// The rows aggregated into each state (`UngroupedAggregateState::counts`).
    counts: Vec<AtomicU64>,
}

// SAFETY: the buffer is uniquely owned; states are only touched through `&mut self` or
// under the global state's mutex.
unsafe impl Send for AggregateStates {}

impl std::fmt::Debug for AggregateStates {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AggregateStates")
            .field("layout", &self.layout)
            .field("offsets", &self.offsets)
            .finish_non_exhaustive()
    }
}

impl AggregateStates {
    /// The initialised states of `aggregates`, whose growth is charged to `buffer_manager`.
    pub(crate) fn new(aggregates: &[BoundAggregate], buffer_manager: Option<&BufferManager>) -> Self {
        let mut layout = Layout::new::<()>();
        let mut offsets = Vec::with_capacity(aggregates.len());
        for aggregate in aggregates {
            let (extended, offset) = layout
                .extend(aggregate.function.ops.state_layout())
                .unwrap_or_else(|_| handle_alloc_error(layout));
            layout = extended;
            offsets.push(offset);
        }
        let layout = layout.pad_to_align();
        let memory = if layout.size() == 0 {
            NonNull::<u8>::dangling()
        } else {
            // SAFETY: non-zero size.
            NonNull::new(unsafe { alloc_zeroed(layout) }).unwrap_or_else(|| handle_alloc_error(layout))
        };
        let states = Self {
            memory,
            layout,
            offsets,
            ops: aggregates.iter().map(|a| a.function.ops.clone()).collect(),
            state_memory: buffer_manager.map(|manager| StateMemory::new(manager.clone())),
            stored_memory: Vec::new(),
            counts: aggregates.iter().map(|_| AtomicU64::new(0)).collect(),
        };
        for (index, ops) in states.ops.iter().enumerate() {
            // SAFETY: each offset is within the buffer and aligned for that state.
            unsafe { ops.initialize(states.state(index)) };
        }
        states
    }

    fn state(&self, index: usize) -> StatePtr {
        // SAFETY: offsets come from `Layout::extend` over this buffer's layout.
        unsafe { StatePtr::new(self.memory.add(self.offsets[index])) }
    }

    /// The input of `aggregate`'s calls on these states.
    fn input<'a>(&'a self, aggregate: &'a BoundAggregate) -> AggregateInput<'a> {
        AggregateInput {
            bind_data: aggregate.bind_info.as_deref().map(|d| d as _),
            memory: self.state_memory.as_ref(),
        }
    }

    /// Adds `count` rows of the arguments of aggregate `index` to its state.
    fn simple_update(
        &self,
        aggregate: &BoundAggregate,
        index: usize,
        arguments: &[Vector],
        count: usize,
    ) -> Result<()> {
        self.counts[index].fetch_add(count as u64, Ordering::Relaxed);
        let data = self.input(aggregate);
        // SAFETY: the state was initialised for this aggregate; its owner is the only one
        // updating it.
        unsafe {
            aggregate
                .function
                .ops
                .simple_update(arguments, data, self.state(index), count)
        }
    }

    /// Combines these states of the non-DISTINCT `aggregates` into `target` and destroys them
    /// (DuckDB's `GlobalUngroupedAggregateState::Combine`): the combine may take over their
    /// memory (`ALLOW_DESTRUCTIVE`), whose charge `target` keeps (`stored_allocators`).
    pub(crate) fn combine_into(mut self, aggregates: &[BoundAggregate], target: &mut Self) -> Result<()> {
        for (index, aggregate) in aggregates.iter().enumerate() {
            if aggregate.is_distinct() {
                continue;
            }
            *target.counts[index].get_mut() += *self.counts[index].get_mut();
            // The target's growth is charged to the target's memory.
            let data = target.input(aggregate);
            // SAFETY: both states are initialised; the caller holds `target` exclusively, and
            // these states are destroyed right after.
            unsafe {
                aggregate.function.ops.combine_destructive(
                    &[self.state(index)],
                    &[target.state(index)],
                    data,
                )?;
            }
        }
        target.stored_memory.extend(self.state_memory.take());
        target.stored_memory.append(&mut self.stored_memory);
        Ok(())
    }

    /// The result of each aggregate, as a vector of one row (DuckDB's
    /// `GlobalUngroupedAggregateState::Finalize`).
    pub(crate) fn finalize(&self, aggregates: &[BoundAggregate]) -> Result<Vec<Vector>> {
        let mut columns = Vec::with_capacity(aggregates.len());
        for (index, aggregate) in aggregates.iter().enumerate() {
            let mut result = Vector::flat(aggregate.function.return_type.clone(), 1);
            let data = self.input(aggregate);
            // SAFETY: the state is initialised and not updated concurrently.
            unsafe {
                aggregate
                    .function
                    .ops
                    .finalize(&[self.state(index)], data, &mut result, 0)?;
            };
            if self.counts[index].load(Ordering::Relaxed) == 0
                && roastedduck_function::verification::verify_functions()
            {
                roastedduck_function::verification::verify_empty_aggregate(
                    aggregate.function.name.as_bytes(),
                    aggregate.function.null_handling,
                    &result,
                )?;
            }
            columns.push(result);
        }
        Ok(columns)
    }
}

/// Evaluates the arguments and filters of a set of aggregates (DuckDB's
/// `UngroupedAggregateExecuteState`).
#[derive(Debug)]
pub(crate) struct UngroupedAggregateExecuteState {
    arguments: Vec<ExpressionExecutor>,
    filters: Vec<Option<ExpressionExecutor>>,
    selection: Vec<u32>,
}

impl UngroupedAggregateExecuteState {
    pub(crate) fn new(aggregates: &[BoundAggregate]) -> Result<Self> {
        Ok(Self {
            arguments: aggregates
                .iter()
                .map(|a| ExpressionExecutor::try_new(a.children.clone()))
                .collect::<Result<_>>()?,
            filters: aggregates
                .iter()
                .map(|a| {
                    a.filter
                        .as_ref()
                        .map(|f| ExpressionExecutor::try_new(vec![f.clone()]))
                        .transpose()
                })
                .collect::<Result<_>>()?,
            selection: Vec::new(),
        })
    }

    /// The arguments of aggregate `index` over the rows of `chunk` that pass its filter,
    /// with their count; `None` when no row passes (the state stays as it is: constant
    /// arguments must not be counted for zero rows).
    fn aggregate_input(&mut self, index: usize, chunk: &DataChunk) -> Result<Option<(DataChunk, usize)>> {
        let mut filtered = None;
        if let Some(filter) = &mut self.filters[index] {
            let passed = filter.select(chunk, &mut self.selection)?;
            if passed == 0 {
                return Ok(None);
            }
            let sel = roastedduck_types::SelectionVector::new(std::mem::take(&mut self.selection));
            filtered = Some(DataChunk::new(
                chunk.columns().iter().map(|c| c.slice(&sel)).collect(),
                passed,
            ));
        }
        let input = filtered.as_ref().unwrap_or(chunk);
        let mut arguments = DataChunk::default();
        self.arguments[index].execute(input, &mut arguments)?;
        Ok(Some((arguments, input.len())))
    }

    /// Adds the rows of `chunk` to the states of the non-DISTINCT `aggregates` (DuckDB's
    /// `UngroupedAggregateExecuteState::Sink`).
    pub(crate) fn sink(
        &mut self,
        aggregates: &[BoundAggregate],
        states: &AggregateStates,
        chunk: &DataChunk,
    ) -> Result<()> {
        for (index, aggregate) in aggregates.iter().enumerate() {
            if aggregate.is_distinct() {
                continue;
            }
            if let Some((arguments, count)) = self.aggregate_input(index, chunk)? {
                states.simple_update(aggregate, index, arguments.columns(), count)?;
            }
        }
        Ok(())
    }
}

impl Drop for AggregateStates {
    fn drop(&mut self) {
        for (index, ops) in self.ops.iter().enumerate() {
            if ops.needs_destructor() {
                // SAFETY: initialised in `new`, destroyed exactly once here.
                unsafe { ops.destroy(&[self.state(index)]) };
            }
        }
        if self.layout.size() != 0 {
            // SAFETY: allocated in `new` with this layout.
            unsafe { dealloc(self.memory.as_ptr(), self.layout) };
        }
    }
}

/// Aggregates without GROUP BY (DuckDB's `PhysicalUngroupedAggregate`): each thread
/// aggregates into local states, which are combined into the global states.
#[derive(Debug)]
pub struct PhysicalUngroupedAggregate {
    types: Vec<LogicalType>,
    aggregates: Vec<BoundAggregate>,
    children: [PhysicalRef; 1],
}

impl PhysicalUngroupedAggregate {
    pub fn new(types: Vec<LogicalType>, aggregates: Vec<BoundAggregate>, child: PhysicalRef) -> Result<Self> {
        if let Some(aggregate) = aggregates.iter().find(|a| a.order_bys.is_some()) {
            return Err(Error::not_implemented(format!(
                "ordered aggregate {}",
                aggregate.function.name
            )));
        }
        Ok(Self {
            types,
            aggregates,
            children: [child],
        })
    }
}

impl PhysicalOperator for PhysicalUngroupedAggregate {
    fn supports_external_input(&self) -> bool {
        true
    }
    fn name(&self) -> &'static str {
        "UNGROUPED_AGGREGATE"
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
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn sink_order_dependent(&self) -> bool {
        self.aggregates.iter().any(|aggregate| {
            aggregate.function.order_dependence
                == roastedduck_function::aggregate::OrderDependence::OrderDependent
        })
    }

    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        result.insert("Aggregates".to_owned(), aggregate_names(&self.aggregates));
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

/// The global aggregate states, and for each `DISTINCT` aggregate the threads'
/// partitioned tables of its distinct argument tuples (DuckDB's `DistinctAggregateData`),
/// which parallel finalize tasks deduplicate partition by partition and feed into its
/// state (`UngroupedDistinctAggregateFinalizeEvent`).
#[derive(Debug)]
pub struct UngroupedGlobal {
    states: Mutex<AggregateStates>,
    /// Per aggregate: the threads' distinct tuples (`None` unless DISTINCT), and whether
    /// each thread's are distinct (none were set aside).
    distinct: Vec<Option<Mutex<Vec<ThreadTuples>>>>,
    /// Per aggregate: how the threads fill their tables of distinct tuples (`None` unless
    /// DISTINCT).
    distinct_configs: Vec<Option<RadixSinkConfig>>,
    /// Per aggregate: the claim of its distinct table on memory (`None` unless DISTINCT;
    /// the distinct radix table's `temporary_memory_state`).
    distinct_memory: Vec<Option<RadixMemory>>,
    /// After `finalize`: one unit of work per DISTINCT aggregate and radix partition.
    distinct_partitions: Vec<DistinctPartition>,
    /// The next distinct partition a finalize task takes.
    next_distinct_partition: AtomicUsize,
    /// Whether the distinct partitions were handed out as finalize tasks.
    distinct_scheduled: AtomicBool,
}

/// One thread's distinct tuples of an aggregate, and whether they are distinct (none were
/// set aside).
type ThreadTuples = (PartitionedTupleData, bool);

/// The tuples of one radix partition of one DISTINCT aggregate's arguments, from every
/// thread.
#[derive(Debug)]
struct DistinctPartition {
    aggregate: usize,
    data: Mutex<Vec<TupleDataCollection>>,
    /// Whether the tuples are distinct already (they came from one thread's table).
    unique: bool,
}

/// Per-thread state: local aggregate states, the DISTINCT tables, and executors for
/// arguments and filters.
#[derive(Debug)]
pub struct UngroupedLocal {
    states: AggregateStates,
    /// Per aggregate: the thread's table of distinct argument tuples.
    distinct: Vec<Option<RadixSinkTable>>,
    /// Per aggregate: distinct tuples set aside once the table outgrew the thread's share
    /// of its reservation, unpinned so that they can be spilled.
    abandoned: Vec<Option<PartitionedTupleData>>,
    execute_state: UngroupedAggregateExecuteState,
}

fn poisoned() -> Error {
    Error::internal("aggregate state lock poisoned")
}

impl Sink for PhysicalUngroupedAggregate {
    type Global = UngroupedGlobal;
    type Local = UngroupedLocal;

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<Self::Global> {
        let external_bits = external_radix_bits(ctx, initial_radix_bits(ctx));
        // Every distinct table registers with the temporary memory manager like a grouped
        // table (`RadixHTGlobalSinkState`).
        let (distinct_configs, distinct_memory): (Vec<_>, Vec<_>) = self
            .aggregates
            .iter()
            .map(|aggregate| {
                if !aggregate.is_distinct() {
                    return Ok((None, None));
                }
                let table = Self::distinct_table(ctx, aggregate, initial_capacity(), 0)?;
                let layout = table.layout();
                let config = RadixSinkConfig::new(ctx, layout.row_width(), external_bits);
                let memory = RadixMemory::new(ctx, &config, layout.row_width(), layout.all_constant());
                Ok((Some(config), Some(memory)))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .unzip();
        Ok(UngroupedGlobal {
            states: Mutex::new(AggregateStates::new(
                &self.aggregates,
                Some(&ctx.env.buffer_manager),
            )),
            distinct: self
                .aggregates
                .iter()
                .map(|aggregate| aggregate.is_distinct().then(Mutex::default))
                .collect(),
            distinct_configs,
            distinct_memory,
            distinct_partitions: Vec::new(),
            next_distinct_partition: AtomicUsize::new(0),
            distinct_scheduled: AtomicBool::new(false),
        })
    }

    fn local_sink_state(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<UngroupedLocal> {
        // Radix partitioned so that threads can deduplicate partitions independently.
        let distinct = self
            .aggregates
            .iter()
            .zip(&global.distinct_configs)
            .map(|(aggregate, config)| {
                config
                    .as_ref()
                    .map(|config| {
                        let bits = config.radix_bits.load(Ordering::Acquire);
                        let table = Self::distinct_table(ctx, aggregate, config.sink_capacity, bits)?;
                        Ok(RadixSinkTable::new(config, table))
                    })
                    .transpose()
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(UngroupedLocal {
            states: AggregateStates::new(&self.aggregates, Some(&ctx.env.buffer_manager)),
            abandoned: self.aggregates.iter().map(|_| None).collect(),
            distinct,
            execute_state: UngroupedAggregateExecuteState::new(&self.aggregates)?,
        })
    }

    fn sink(
        &self,
        _: &ExecutionContext,
        chunk: &DataChunk,
        global: &Self::Global,
        local: &mut UngroupedLocal,
    ) -> Result<SinkResult> {
        for (index, aggregate) in self.aggregates.iter().enumerate() {
            let Some((arguments, count)) = local.execute_state.aggregate_input(index, chunk)? else {
                continue;
            };
            if let Some(distinct) = &mut local.distinct[index] {
                let arguments = DataChunk::new(arguments.columns().to_vec(), count);
                add_distinct(&mut distinct.table, &arguments)?;
                if let (Some(config), Some(memory)) =
                    (&global.distinct_configs[index], &global.distinct_memory[index])
                {
                    distinct.after_add_chunk(config)?;
                    // A table that outgrew the thread's share of its reservation sets its
                    // tuples aside, and the aggregation goes out of core (`MaybeRepartition`).
                    let external = config.external.load(Ordering::Acquire);
                    if memory.over_thread_limit(external, distinct.table.size_in_bytes()) {
                        let current_bits = config.radix_bits.load(Ordering::Acquire);
                        if !config.external.swap(true, Ordering::AcqRel)
                            && config.external_radix_bits > current_bits
                        {
                            // `SetRadixBitsInternal`: the threads fill more partitions now.
                            memory.scale_minimum_reservation(
                                1u64 << (config.external_radix_bits - current_bits),
                            );
                        }
                        config
                            .radix_bits
                            .fetch_max(config.external_radix_bits, Ordering::AcqRel);
                        abandon_table(
                            &mut distinct.table,
                            &mut local.abandoned[index],
                            config.external_radix_bits,
                        )?;
                    }
                }
                continue;
            }
            local
                .states
                .simple_update(aggregate, index, arguments.columns(), count)?;
        }
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(&self, _: &ExecutionContext, global: &Self::Global, mut local: UngroupedLocal) -> Result<()> {
        for ((table, abandoned), collected) in local
            .distinct
            .iter_mut()
            .zip(&mut local.abandoned)
            .zip(&global.distinct)
        {
            if let (Some(table), Some(collected)) = (table, collected) {
                let abandoned = abandoned.take();
                let distinct = abandoned.is_none() && table.table.is_deduplicated();
                let data = table_data(&mut table.table, abandoned)?;
                collected.lock().map_err(|_| poisoned())?.push((data, distinct));
            }
        }
        let mut global = global.states.lock().map_err(|_| poisoned())?;
        local.states.combine_into(&self.aggregates, &mut global)
    }

    /// Splits the threads' distinct tuples into one unit per DISTINCT aggregate and radix
    /// partition, for the finalize tasks.
    fn finalize(&self, _: &ExecutionContext, global: &mut Self::Global) -> Result<SinkFinalize> {
        let UngroupedGlobal {
            distinct,
            distinct_memory,
            distinct_partitions,
            ..
        } = global;
        for (aggregate, collected) in distinct.iter_mut().enumerate() {
            let Some(collected) = collected else { continue };
            let parts = std::mem::take(collected.get_mut().map_err(|_| poisoned())?);
            // A single thread's tuples (none set aside) are distinct already.
            let mut filled = parts.iter().filter(|(part, _)| part.count() > 0);
            let unique = matches!((filled.next(), filled.next()), (Some((_, true)), None));
            let parts: Vec<PartitionedTupleData> = parts.into_iter().map(|(part, _)| part).collect();
            // Threads that set tuples aside have more partitions than the others.
            let radix_bits = parts
                .iter()
                .map(PartitionedTupleData::radix_bits)
                .max()
                .unwrap_or(0);
            let parts = parts
                .into_iter()
                .map(|part| repartitioned(part, radix_bits))
                .collect::<Result<Vec<_>>>()?;
            let partition_count = parts
                .iter()
                .map(PartitionedTupleData::partition_count)
                .max()
                .unwrap_or(0);
            let mut partitions: Vec<Vec<TupleDataCollection>> =
                (0..partition_count).map(|_| Vec::new()).collect();
            for mut part in parts {
                for (partition, collection) in part.take_partitions().into_iter().enumerate() {
                    if collection.count() > 0 {
                        partitions[partition].push(collection);
                    }
                }
            }
            let partitions: Vec<Vec<TupleDataCollection>> =
                partitions.into_iter().filter(|data| !data.is_empty()).collect();
            // `Finalize` of the distinct table: combining a partition at a time is the least
            // it needs.
            if let Some(Some(memory)) = distinct_memory.get(aggregate) {
                memory.finalize(
                    partitions
                        .iter()
                        .map(|data| (partition_bytes(data), partition_rows(data), unique)),
                );
            }
            distinct_partitions.extend(partitions.into_iter().map(|data| DistinctPartition {
                aggregate,
                data: Mutex::new(data),
                unique,
            }));
        }
        Ok(SinkFinalize::Ready)
    }

    /// `UngroupedDistinctAggregateFinalizeEvent::Schedule`: as many tasks as the distinct
    /// tables' partitions can be combined at once, at most one per thread.
    fn finalize_tasks(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<usize> {
        if global.distinct_scheduled.swap(true, Ordering::AcqRel) || global.distinct_partitions.is_empty() {
            return Ok(0);
        }
        let threads = ctx.env.threads().max(1);
        let tasks: usize = global
            .distinct_memory
            .iter()
            .flatten()
            .map(|memory| memory.max_threads(threads))
            .sum();
        Ok(tasks.max(1).min(threads))
    }

    /// Works through the partitions of the DISTINCT aggregates' tuples until none is left.
    fn execute_finalize_task(&self, ctx: &ExecutionContext, global: &Self::Global, _: usize) -> Result<()> {
        loop {
            let next = global.next_distinct_partition.fetch_add(1, Ordering::AcqRel);
            let Some(partition) = global.distinct_partitions.get(next) else {
                return Ok(());
            };
            self.finalize_distinct_partition(ctx, global, partition)?;
            if !partition.unique
                && let Some(Some(memory)) = global.distinct_memory.get(partition.aggregate)
            {
                memory.partition_finalized();
            }
        }
    }
}

impl PhysicalUngroupedAggregate {
    /// Deduplicates one partition of a DISTINCT aggregate's tuples, aggregates them into a
    /// fresh state and combines that into the global state.
    fn finalize_distinct_partition(
        &self,
        ctx: &ExecutionContext,
        global: &UngroupedGlobal,
        partition: &DistinctPartition,
    ) -> Result<()> {
        let index = partition.aggregate;
        let aggregate = &self.aggregates[index];
        let data = std::mem::take(&mut *partition.data.lock().map_err(|_| poisoned())?);
        let states = AggregateStates::new(&self.aggregates, Some(&ctx.env.buffer_manager));
        let input = || states.input(aggregate);
        let mut update = |tuples: DataChunk| {
            // SAFETY: the state is initialised and owned by this task.
            unsafe {
                aggregate.function.ops.simple_update(
                    tuples.columns(),
                    input(),
                    states.state(index),
                    tuples.len(),
                )
            }
        };
        if partition.unique {
            for collection in &data {
                let tuple_columns = collection.layout().column_count() - 1;
                // SAFETY: distinct tables hold no aggregate states.
                unsafe {
                    GroupedAggregateHashTable::finalize_collection(
                        collection.layout(),
                        tuple_columns,
                        collection,
                        &mut update,
                    )?;
                }
            }
        } else {
            let mut table = Self::distinct_table(ctx, aggregate, finalize_capacity(ctx, &data), 0)?;
            for collection in &data {
                table.combine(collection)?;
            }
            table.finalize_into(&mut update)?;
        }
        drop(data);
        let global_states = global.states.lock().map_err(|_| poisoned())?;
        // SAFETY: both states are initialised; the global one is protected by the lock.
        unsafe {
            aggregate
                .function
                .ops
                .combine(&[states.state(index)], &[global_states.state(index)], input())
        }
    }
}

impl PhysicalUngroupedAggregate {
    /// An empty table of the distinct argument tuples of `aggregate`.
    fn distinct_table(
        ctx: &ExecutionContext,
        aggregate: &BoundAggregate,
        capacity: usize,
        radix_bits: usize,
    ) -> Result<GroupedAggregateHashTable> {
        let types = aggregate.children.iter().map(|c| c.return_type.clone()).collect();
        GroupedAggregateHashTable::new(ctx.env.buffer_manager.clone(), types, &[], capacity, radix_bits)
    }
}

/// Adds the argument tuples of one chunk to a distinct table.
fn add_distinct(distinct: &mut GroupedAggregateHashTable, arguments: &DataChunk) -> Result<()> {
    if arguments.is_empty() {
        return Ok(());
    }
    let hashes = if arguments.column_count() == 0 {
        Vector::constant(&Value::ubigint(0))?
    } else {
        let columns: Vec<&Vector> = arguments.columns().iter().collect();
        hash_columns(&columns, arguments.len())?
    };
    distinct.add_chunk(arguments, &hashes, &[], &[])?;
    Ok(())
}

impl Source for PhysicalUngroupedAggregate {
    /// The finalized sink state and whether the result row was emitted.
    type Global = (SinkState, AtomicBool);
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, sink: Option<&SinkState>) -> Result<Self::Global> {
        let sink =
            sink.ok_or_else(|| Error::internal("ungrouped aggregate source requires its sink state"))?;
        Ok((Arc::clone(sink), AtomicBool::new(false)))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<()> {
        Ok(())
    }

    fn progress(&self, (_, emitted): &Self::Global) -> Option<f64> {
        Some(f64::from(emitted.load(Ordering::Relaxed)))
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        (sink, emitted): &Self::Global,
        (): &mut (),
    ) -> Result<SourceResult> {
        if !emitted.swap(true, Ordering::Relaxed) {
            let states = sink
                .downcast_ref::<UngroupedGlobal>()
                .ok_or_else(|| Error::internal("ungrouped aggregate sink state has the wrong type"))?;
            finalize_ungrouped(self, &states.states, chunk)?;
        }
        Ok(SourceResult::Finished)
    }
}

/// Emits the single result row of an ungrouped aggregate.
fn finalize_ungrouped(
    op: &PhysicalUngroupedAggregate,
    states: &Mutex<AggregateStates>,
    chunk: &mut DataChunk,
) -> Result<()> {
    let states = states.lock().map_err(|_| poisoned())?;
    chunk.set_columns(states.finalize(&op.aggregates)?, 1);
    Ok(())
}
