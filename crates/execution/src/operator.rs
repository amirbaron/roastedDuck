use std::any::Any;
use std::fmt;
use std::sync::Arc;

use roastedduck_common::tree_renderer::{RenderParams, RenderTreeNode};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::ScanMetrics;
use roastedduck_types::{DataChunk, LogicalType, Value};

use crate::ExecutionContext;

/// A shared handle to a physical operator.
pub type PhysicalRef = Arc<dyn PhysicalOperator>;

/// Outcome of [`Source::get_data`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceResult {
    HaveMoreOutput,
    Finished,
    /// The source has nothing to do until other tasks progress: the task is parked until
    /// the source reschedules it through its interrupt state (DuckDB's `BLOCKED`). Only
    /// returned when the context's interrupt state can block, with an empty chunk.
    Blocked,
}

/// Outcome of [`Operator::execute`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatorResult {
    /// The input chunk is fully processed.
    NeedMoreInput,
    /// Call again with the same input to get more output.
    HaveMoreOutput,
    /// No more output will ever be produced; the pipeline can stop.
    Finished,
}

/// Outcome of [`Sink::sink`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkResult {
    NeedMoreInput,
    /// The sink needs no more input (e.g. a satisfied LIMIT).
    Finished,
    /// The sink cannot take the chunk now (`BLOCKED`): it keeps the interrupt state of the
    /// task (`ExecutionContext::interrupt_state`) and calls it back once it can; the chunk
    /// is sunk again then.
    Blocked,
}

/// Outcome of [`Sink::finalize`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SinkFinalize {
    Ready,
    /// The sink is known to produce no rows; dependent pipelines can be skipped.
    NoOutputPossible,
}

/// Outcome of [`Sink::poll_finalize_task`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinalizeTaskResult {
    Finished,
    /// The task waits for something other than the query's own threads: it kept the
    /// interrupt state of the task and runs again once that is called back.
    Blocked,
}

/// The row order an operator produces (DuckDB's `OrderPreservationType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderPreservationType {
    /// The rows come in no particular order.
    NoOrder,
    /// The rows keep the order of the operator's input (the default).
    InsertionOrder,
    /// The rows come in an order that must be kept (e.g. `ORDER BY`).
    FixedOrder,
}

/// The batch a sink's current input belongs to (DuckDB's `SourcePartitionInfo` in the
/// local sink state): sinks that require partition information see their input split into
/// batches numbered in source order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartitionInfo {
    /// The batch the next chunks belong to.
    pub batch_index: u64,
    /// The lowest batch index any thread of the pipeline is still working on: every batch
    /// below it is complete.
    pub min_batch_index: u64,
    /// The value of each required partition column in the batch (DuckDB's
    /// `ColumnPartitionData`, whose minimum and maximum are the same value here).
    pub partition_data: Vec<Value>,
}

/// The partition information a sink requires of its input, or a source is asked to
/// provide (DuckDB's `OperatorPartitionInfo`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OperatorPartitionInfo {
    pub batch_index: bool,
    /// The columns, by position in the source's output, whose value each batch reports.
    pub partition_columns: Vec<u64>,
}

impl OperatorPartitionInfo {
    pub const fn no_partition_info() -> Self {
        Self {
            batch_index: false,
            partition_columns: Vec::new(),
        }
    }

    pub const fn batch_index() -> Self {
        Self {
            batch_index: true,
            partition_columns: Vec::new(),
        }
    }

    pub const fn partition_columns(columns: Vec<u64>) -> Self {
        Self {
            batch_index: false,
            partition_columns: columns,
        }
    }

    pub const fn requires_partition_columns(&self) -> bool {
        !self.partition_columns.is_empty()
    }

    pub const fn any_required(&self) -> bool {
        self.requires_partition_columns() || self.batch_index
    }
}

/// The batch of the chunk a source just produced, and the values of the requested
/// partition columns in it (DuckDB's `OperatorPartitionData`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OperatorPartitionData {
    pub batch_index: u64,
    pub partition_data: Vec<Value>,
}

/// Fraction of the available units consumed by a source. Claim counters
/// can run past the end when the remaining workers all observe exhaustion.
#[allow(clippy::cast_precision_loss, reason = "a progress fraction")]
pub(crate) fn progress_fraction(done: usize, total: usize) -> f64 {
    if total == 0 {
        1.0
    } else {
        done.min(total) as f64 / total as f64
    }
}

/// A node of a physical plan. Its roles (source, streaming operator, sink) are exposed
/// through the typed traits below and erased for the executor.
///
/// The `parallel_*`, `*_order` and batch index methods tell the executor how a pipeline
/// may be split across threads; their defaults are DuckDB's `PhysicalOperator` defaults
/// (sequential, insertion order, no batch indices).
pub trait PhysicalOperator: OperatorAny + Send + Sync + fmt::Debug + 'static {
    fn name(&self) -> &'static str;
    fn types(&self) -> &[LogicalType];
    fn children(&self) -> &[PhysicalRef];

    /// Whether pipeline output vectors need writable row storage before execution.
    /// Operators returning complete replacement vectors can start with typed empty
    /// vectors instead of allocating buffers that they immediately discard.
    fn preallocate_output(&self) -> bool {
        true
    }

    fn as_source(&self) -> Option<&dyn ErasedSource> {
        None
    }
    fn as_operator(&self) -> Option<&dyn ErasedOperator> {
        None
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        None
    }
    /// Whether this pipeline role accepts a chunk pushed by another pipeline.
    /// The direct path requires synchronous consumption, with no blocking or
    /// final flush, and a local state per producer task.
    fn supports_external_input(&self) -> bool {
        false
    }
    /// Whether several threads may read from the source role at once, each with its own
    /// local state (DuckDB's `ParallelSource`).
    fn parallel_source(&self) -> bool {
        false
    }
    /// Whether several threads may run the operator role at once (`ParallelOperator`).
    fn parallel_operator(&self) -> bool {
        false
    }
    /// Whether several threads may feed the sink role at once (`ParallelSink`).
    fn parallel_sink(&self) -> bool {
        false
    }
    /// The order of the rows the source role emits (`SourceOrder`).
    fn source_order(&self) -> OrderPreservationType {
        OrderPreservationType::InsertionOrder
    }
    /// The order of the rows the operator role emits relative to its input
    /// (`OperatorOrder`).
    fn operator_order(&self) -> OrderPreservationType {
        OrderPreservationType::InsertionOrder
    }
    /// Whether the sink's result depends on the order of its input (`SinkOrderDependent`).
    fn sink_order_dependent(&self) -> bool {
        false
    }
    /// Whether the source role can describe its output as `partition_info` asks: batches
    /// that follow its row order, and the values of partition columns in each
    /// (`SupportsPartitioning`).
    fn supports_partitioning(&self, partition_info: &OperatorPartitionInfo) -> bool {
        let _ = partition_info;
        false
    }
    /// A sink normally reports the normalized progress of its input
    /// (`PhysicalOperator::GetSinkProgress`).
    fn sink_progress(&self, source: f64) -> Option<f64> {
        Some(source)
    }
    /// What the sink role needs to know about the batches of its input
    /// (`RequiredPartitionInfo`).
    fn required_partition_info(&self) -> OperatorPartitionInfo {
        OperatorPartitionInfo::no_partition_info()
    }
    /// Filters this join can publish once its build side is complete.
    fn join_filters(&self) -> &[roastedduck_planner::operator::JoinFilter] {
        &[]
    }

    /// Dynamic filter publications received by this source, if any.
    fn dynamic_filters(&self) -> Option<&roastedduck_storage::table_filter::DynamicTableFilterSet> {
        None
    }

    /// The filters pushed into a table scan (`PhysicalTableScan::table_filters`); `None`
    /// for other operators and scans without filters.
    fn table_filters(&self) -> Option<&roastedduck_storage::TableFilterSet> {
        None
    }
    /// Whether this is a `UNION ALL`, whose children feed the same pipeline sink.
    fn is_union(&self) -> bool {
        false
    }
    /// Whether this is a materialised CTE: a sink for its first input whose second input
    /// continues the current pipeline once the sink has finished.
    fn is_cte(&self) -> bool {
        false
    }
    /// Whether a materialized CTE may pass chunks directly to its consumers.
    fn cte_allows_exchange(&self) -> bool {
        false
    }
    /// Whether this materialised CTE's definition writes (a data-modifying CTE).
    fn cte_body_has_side_effects(&self) -> bool {
        false
    }
    /// Whether all chunks may have output column `column` as a dictionary vector over the same
    /// dictionary: a build column of a join, or one that is passed on unchanged.
    fn passes_dictionary(&self, _column: usize) -> bool {
        false
    }
    /// Whether every child (not only the first) feeds this sink, each in its own
    /// pipeline, the last child first (DuckDB's `PhysicalIEJoin::BuildPipelines`).
    fn sinks_all_children(&self) -> bool {
        false
    }
    /// Sinks outside this source's subtree whose pipelines must finish first (delim
    /// scans read the data of their delim join, CTE scans that of their CTE).
    fn source_dependencies(&self) -> Vec<PhysicalRef> {
        Vec::new()
    }
    /// The operator's name in `EXPLAIN` output (DuckDB's `PhysicalOperator::GetName`).
    fn explain_name(&self) -> String {
        self.name().to_owned()
    }
    /// The operator's name in `EXPLAIN ANALYZE` output (DuckDB's `PhysicalOperatorType`
    /// name in the query profiler).
    fn profiler_name(&self) -> String {
        self.explain_name()
    }
    /// The operator's children in `EXPLAIN` output: its children, plus inputs that run
    /// as nested executions rather than pipelines (a recursive CTE's parts).
    fn explain_children(&self) -> &[PhysicalRef] {
        self.children()
    }
    /// The operator's key-value lines in `EXPLAIN` output (DuckDB's `ParamsToString`);
    /// `estimated_cardinality` is the planner's estimate of the operator's output rows.
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let _ = estimated_cardinality;
        RenderParams::new()
    }
}

/// The concrete type behind a [`PhysicalOperator`], for [`cast`](trait.PhysicalOperator.html#method.cast).
pub trait OperatorAny: Any {
    fn as_any(&self) -> &dyn Any;
}

impl<T: Any> OperatorAny for T {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl dyn PhysicalOperator {
    /// The operator as a `T`, if it is one (DuckDB's `PhysicalOperator::Cast`).
    pub fn cast<T: PhysicalOperator>(&self) -> Option<&T> {
        OperatorAny::as_any(self).downcast_ref()
    }
}

/// Adds the estimated cardinality to `EXPLAIN` lines (DuckDB's
/// `PhysicalOperator::SetEstimatedCardinality`).
pub fn set_estimated_cardinality(result: &mut RenderParams, estimated_cardinality: u64) {
    result.insert(
        RenderTreeNode::ESTIMATED_CARDINALITY.to_owned(),
        estimated_cardinality.to_string(),
    );
}

/// The names of aggregates with their filters, one per line (the aggregate loops of
/// DuckDB's aggregate `ParamsToString`).
pub fn aggregate_names(
    aggregates: &[roastedduck_planner::expression::BoundAggregateExpression],
) -> ByteString {
    ByteString::join(
        &aggregates
            .iter()
            .map(|aggregate| {
                let filter = aggregate
                    .filter
                    .as_ref()
                    .map(roastedduck_planner::Expression::name);
                let expression = roastedduck_planner::Expression::new(
                    roastedduck_planner::ExpressionType::BoundAggregate,
                    aggregate.function.return_type.clone(),
                    roastedduck_planner::ExpressionKind::Aggregate(Box::new(aggregate.clone())),
                );
                match filter {
                    Some(filter) => {
                        roastedduck_common::byte_format!("{} Filter: {filter}", expression.name())
                    }
                    None => expression.name(),
                }
            })
            .collect::<Vec<_>>(),
        b"\n",
    )
}

/// Sort keys as `expression ASC|DESC`, one per line (DuckDB's `PhysicalOrder::ParamsToString`).
pub fn order_names(orders: &[roastedduck_planner::expression::BoundOrderByNode]) -> ByteString {
    ByteString::join(
        &orders
            .iter()
            .map(|order| {
                let direction = if order.order_type == roastedduck_ast::OrderType::Descending {
                    "DESC"
                } else {
                    "ASC"
                };
                roastedduck_common::byte_format!("{} {direction}", order.expression.to_bytes())
            })
            .collect::<Vec<_>>(),
        b"\n",
    )
}

/// The names of expressions, one per line (the `GetName` loops of `ParamsToString`).
pub fn expression_names(expressions: &[roastedduck_planner::Expression]) -> ByteString {
    ByteString::join(
        &expressions
            .iter()
            .map(roastedduck_planner::Expression::name)
            .collect::<Vec<_>>(),
        b"\n",
    )
}

/// Data materialised by a sink and read by scans elsewhere in the plan.
pub trait SinkData: std::fmt::Debug + Send + Sync {
    /// The sink producing the data, while the plan is alive.
    fn sink(&self) -> Option<PhysicalRef>;
}

/// An operator that produces chunks at the start of a pipeline.
pub trait Source: PhysicalOperator {
    type Global: Send + Sync + 'static;
    type Local: Send + 'static;

    /// `sink_state` is this operator's finalized sink state when it is also a sink.
    fn global_source_state(
        &self,
        ctx: &ExecutionContext,
        sink_state: Option<&SinkState>,
    ) -> Result<Self::Global>;
    fn local_source_state(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<Self::Local>;
    fn get_data(
        &self,
        ctx: &ExecutionContext,
        chunk: &mut DataChunk,
        global: &Self::Global,
        local: &mut Self::Local,
    ) -> Result<SourceResult>;

    /// How many threads can usefully read the source at once
    /// (`GlobalSourceState::MaxThreads`); only consulted for parallel sources.
    fn max_threads(&self, global: &Self::Global) -> usize {
        let _ = global;
        1
    }

    /// What `EXPLAIN ANALYZE` adds to the operator's parameters once a thread has
    /// exhausted the source (`ExtraSourceParams`).
    fn extra_source_params(
        &self,
        global: &Self::Global,
        local: &Self::Local,
    ) -> Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)> {
        let _ = (global, local);
        Vec::new()
    }

    /// The share of its rows the source produced so far, in `[0, 1]`, or `None` if it
    /// cannot tell (DuckDB's `GetProgress`, whose default is invalid progress).
    fn progress(&self, global: &Self::Global) -> Option<f64> {
        let _ = global;
        None
    }

    /// What a thread's table scan read, for the profiler (`PhysicalTableScan::GetMetrics`);
    /// `None` for other sources.
    fn scan_metrics(&self, global: &Self::Global, local: &Self::Local) -> Option<ScanMetrics> {
        let _ = (global, local);
        None
    }

    /// The batch index of the chunk `get_data` just returned, counted from 0 in the
    /// source's row order, and the values of the partition columns `partition_info` asks
    /// for (DuckDB's `GetPartitionData`); only called on sources that
    /// [support](PhysicalOperator::supports_partitioning) `partition_info`.
    fn partition_data(
        &self,
        global: &Self::Global,
        local: &Self::Local,
        partition_info: &OperatorPartitionInfo,
    ) -> Result<OperatorPartitionData> {
        let _ = (global, local, partition_info);
        Err(Error::internal(format!(
            "{} does not support batch indices",
            self.name()
        )))
    }
}

/// A streaming operator in the middle of a pipeline.
pub trait Operator: PhysicalOperator {
    type Global: Send + Sync + 'static;
    type Local: Send + 'static;

    fn global_operator_state(&self, ctx: &ExecutionContext) -> Result<Self::Global>;
    /// Like [`Operator::global_operator_state`], for operators that are also sinks (joins):
    /// `sink_state` is the operator's finalized sink state.
    fn global_operator_state_with_sink(
        &self,
        ctx: &ExecutionContext,
        sink_state: Option<&SinkState>,
    ) -> Result<Self::Global> {
        let _ = sink_state;
        self.global_operator_state(ctx)
    }
    fn local_operator_state(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<Self::Local>;
    fn execute(
        &self,
        ctx: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        global: &Self::Global,
        local: &mut Self::Local,
    ) -> Result<OperatorResult>;

    /// Whether the operator holds back rows that [`Operator::final_execute`] must emit
    /// once its input is exhausted (DuckDB's `RequiresFinalExecute`).
    fn requires_final_execute(&self) -> bool {
        false
    }

    /// Whether chunks of a few rows are combined before the next operator sees them, as
    /// those of DuckDB's `CachingPhysicalOperator`s: filters and joins.
    fn combines_small_chunks(&self) -> bool {
        false
    }

    /// Emits held-back rows after the last input chunk (DuckDB's `FinalExecute`).
    /// Returns whether it must be called again for more output.
    fn final_execute(
        &self,
        ctx: &ExecutionContext,
        output: &mut DataChunk,
        global: &Self::Global,
        local: &mut Self::Local,
    ) -> Result<bool> {
        let _ = (ctx, output, global, local);
        Ok(false)
    }
}

/// An operator that consumes a pipeline's output (and may act as the source of a parent
/// pipeline afterwards).
pub trait Sink: PhysicalOperator {
    type Global: Send + Sync + 'static;
    type Local: Send + 'static;

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<Self::Global>;
    fn local_sink_state(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<Self::Local>;
    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        global: &Self::Global,
        local: &mut Self::Local,
    ) -> Result<SinkResult>;
    /// Merges a thread's local state into the global state.
    fn combine(&self, ctx: &ExecutionContext, global: &Self::Global, local: Self::Local) -> Result<()>;
    /// Runs after all input tasks combine, before sibling sinks may finalize.
    fn prepare_finalize(&self, _ctx: &ExecutionContext, _global: &Self::Global) -> Result<()> {
        Ok(())
    }
    /// Called once after every thread has combined.
    fn finalize(&self, ctx: &ExecutionContext, global: &mut Self::Global) -> Result<SinkFinalize> {
        let _ = (ctx, global);
        Ok(SinkFinalize::Ready)
    }

    /// How many threads may feed the sink at once, given that the source allows
    /// `source_max` (`GlobalSinkState::MaxThreads`).
    fn max_threads(&self, global: &Self::Global, source_max: usize) -> usize {
        let _ = global;
        source_max
    }

    /// The input moves on to the batch `partition.batch_index` (DuckDB's `NextBatch`);
    /// only called on sinks that [require partition
    /// information](PhysicalOperator::required_partition_info), once before the first chunk
    /// and whenever the batch changes.
    fn next_batch(
        &self,
        ctx: &ExecutionContext,
        global: &Self::Global,
        local: &mut Self::Local,
        partition: &PartitionInfo,
    ) -> Result<()> {
        let _ = (ctx, global, local, partition);
        Ok(())
    }

    /// The number of tasks of the sink's next parallel finalize stage, or 0 once the sink
    /// is completely finalized. Called after [`Sink::finalize`] and after every stage;
    /// each stage's tasks run concurrently (DuckDB's sink-specific finalize events such as
    /// `HashJoinFinalizeEvent`).
    fn finalize_tasks(&self, ctx: &ExecutionContext, global: &Self::Global) -> Result<usize> {
        let _ = (ctx, global);
        Ok(0)
    }

    /// Runs task `task` of the current finalize stage.
    fn execute_finalize_task(
        &self,
        ctx: &ExecutionContext,
        global: &Self::Global,
        task: usize,
    ) -> Result<()> {
        let _ = (ctx, global, task);
        Err(Error::internal(format!(
            "{} has no parallel finalize tasks",
            self.name()
        )))
    }

    /// [`Sink::execute_finalize_task`] for sinks whose finalize tasks may have to wait, as
    /// for a peer to take what the sink sends it. Such a sink implements this instead.
    fn poll_finalize_task(
        &self,
        ctx: &ExecutionContext,
        global: &Self::Global,
        task: usize,
    ) -> Result<FinalizeTaskResult> {
        self.execute_finalize_task(ctx, global, task)?;
        Ok(FinalizeTaskResult::Finished)
    }
}

/// A sink's global state after finalisation, shared with the operator's source role.
pub type SinkState = Arc<dyn Any + Send + Sync>;

type AnyGlobal = Box<dyn Any + Send + Sync>;
type AnyLocal = Box<dyn Any + Send>;

fn state_type_error(op: &str) -> Error {
    Error::internal(format!("operator state of the wrong type passed to {op}"))
}

fn downcast<'a, T: 'static>(state: &'a (dyn Any + Send + Sync), op: &str) -> Result<&'a T> {
    state.downcast_ref::<T>().ok_or_else(|| state_type_error(op))
}

fn downcast_local<'a, T: 'static>(state: &'a mut (dyn Any + Send), op: &str) -> Result<&'a mut T> {
    state.downcast_mut::<T>().ok_or_else(|| state_type_error(op))
}

/// Object-safe view of [`Source`] used by the executor.
pub trait ErasedSource {
    fn global_source_state(
        &self,
        ctx: &ExecutionContext,
        sink_state: Option<&SinkState>,
    ) -> Result<AnyGlobal>;
    fn local_source_state(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
    ) -> Result<AnyLocal>;
    fn get_data(
        &self,
        ctx: &ExecutionContext,
        chunk: &mut DataChunk,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
    ) -> Result<SourceResult>;
    fn max_threads(&self, global: &(dyn Any + Send + Sync)) -> Result<usize>;
    fn partition_data(
        &self,
        global: &(dyn Any + Send + Sync),
        local: &(dyn Any + Send),
        partition_info: &OperatorPartitionInfo,
    ) -> Result<OperatorPartitionData>;
    fn progress(&self, global: &(dyn Any + Send + Sync)) -> Result<Option<f64>>;
    fn extra_source_params(
        &self,
        global: &(dyn Any + Send + Sync),
        local: &(dyn Any + Send),
    ) -> Result<Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)>>;
    fn scan_metrics(
        &self,
        global: &(dyn Any + Send + Sync),
        local: &(dyn Any + Send),
    ) -> Result<Option<ScanMetrics>>;
}

impl<T: Source> ErasedSource for T {
    fn global_source_state(
        &self,
        ctx: &ExecutionContext,
        sink_state: Option<&SinkState>,
    ) -> Result<AnyGlobal> {
        Ok(Box::new(Source::global_source_state(self, ctx, sink_state)?))
    }
    fn local_source_state(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
    ) -> Result<AnyLocal> {
        Ok(Box::new(Source::local_source_state(
            self,
            ctx,
            downcast(global, self.name())?,
        )?))
    }
    fn get_data(
        &self,
        ctx: &ExecutionContext,
        chunk: &mut DataChunk,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
    ) -> Result<SourceResult> {
        let name = self.name();
        Source::get_data(
            self,
            ctx,
            chunk,
            downcast(global, name)?,
            downcast_local(local, name)?,
        )
    }
    fn max_threads(&self, global: &(dyn Any + Send + Sync)) -> Result<usize> {
        Ok(Source::max_threads(self, downcast(global, self.name())?))
    }
    fn partition_data(
        &self,
        global: &(dyn Any + Send + Sync),
        local: &(dyn Any + Send),
        partition_info: &OperatorPartitionInfo,
    ) -> Result<OperatorPartitionData> {
        let name = self.name();
        let local = local
            .downcast_ref::<T::Local>()
            .ok_or_else(|| state_type_error(name))?;
        Source::partition_data(self, downcast(global, name)?, local, partition_info)
    }
    fn progress(&self, global: &(dyn Any + Send + Sync)) -> Result<Option<f64>> {
        Ok(Source::progress(self, downcast(global, self.name())?))
    }
    fn extra_source_params(
        &self,
        global: &(dyn Any + Send + Sync),
        local: &(dyn Any + Send),
    ) -> Result<Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)>> {
        let name = self.name();
        let local = local
            .downcast_ref::<T::Local>()
            .ok_or_else(|| state_type_error(name))?;
        Ok(Source::extra_source_params(self, downcast(global, name)?, local))
    }
    fn scan_metrics(
        &self,
        global: &(dyn Any + Send + Sync),
        local: &(dyn Any + Send),
    ) -> Result<Option<ScanMetrics>> {
        let name = self.name();
        let local = local
            .downcast_ref::<T::Local>()
            .ok_or_else(|| state_type_error(name))?;
        Ok(Source::scan_metrics(self, downcast(global, name)?, local))
    }
}

/// Object-safe view of [`Operator`] used by the executor.
pub trait ErasedOperator {
    fn global_operator_state(
        &self,
        ctx: &ExecutionContext,
        sink_state: Option<&SinkState>,
    ) -> Result<AnyGlobal>;
    fn local_operator_state(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
    ) -> Result<AnyLocal>;
    fn execute(
        &self,
        ctx: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
    ) -> Result<OperatorResult>;
    fn requires_final_execute(&self) -> bool;
    fn combines_small_chunks(&self) -> bool;
    fn final_execute(
        &self,
        ctx: &ExecutionContext,
        output: &mut DataChunk,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
    ) -> Result<bool>;
}

impl<T: Operator> ErasedOperator for T {
    fn global_operator_state(
        &self,
        ctx: &ExecutionContext,
        sink_state: Option<&SinkState>,
    ) -> Result<AnyGlobal> {
        Ok(Box::new(Operator::global_operator_state_with_sink(
            self, ctx, sink_state,
        )?))
    }
    fn local_operator_state(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
    ) -> Result<AnyLocal> {
        Ok(Box::new(Operator::local_operator_state(
            self,
            ctx,
            downcast(global, self.name())?,
        )?))
    }
    fn execute(
        &self,
        ctx: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
    ) -> Result<OperatorResult> {
        let name = self.name();
        Operator::execute(
            self,
            ctx,
            input,
            output,
            downcast(global, name)?,
            downcast_local(local, name)?,
        )
    }
    fn requires_final_execute(&self) -> bool {
        Operator::requires_final_execute(self)
    }
    fn combines_small_chunks(&self) -> bool {
        Operator::combines_small_chunks(self)
    }
    fn final_execute(
        &self,
        ctx: &ExecutionContext,
        output: &mut DataChunk,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
    ) -> Result<bool> {
        let name = self.name();
        Operator::final_execute(
            self,
            ctx,
            output,
            downcast(global, name)?,
            downcast_local(local, name)?,
        )
    }
}

/// Object-safe view of [`Sink`] used by the executor.
pub trait ErasedSink {
    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<AnyGlobal>;
    fn local_sink_state(&self, ctx: &ExecutionContext, global: &(dyn Any + Send + Sync)) -> Result<AnyLocal>;
    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
    ) -> Result<SinkResult>;
    fn combine(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
        local: AnyLocal,
    ) -> Result<()>;
    fn prepare_finalize(&self, ctx: &ExecutionContext, global: &(dyn Any + Send + Sync)) -> Result<()>;
    fn finalize(&self, ctx: &ExecutionContext, global: &mut (dyn Any + Send + Sync)) -> Result<SinkFinalize>;
    fn max_threads(&self, global: &(dyn Any + Send + Sync), source_max: usize) -> Result<usize>;
    fn next_batch(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
        partition: &PartitionInfo,
    ) -> Result<()>;
    fn finalize_tasks(&self, ctx: &ExecutionContext, global: &(dyn Any + Send + Sync)) -> Result<usize>;
    fn poll_finalize_task(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
        task: usize,
    ) -> Result<FinalizeTaskResult>;
}

impl<T: Sink> ErasedSink for T {
    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<AnyGlobal> {
        Ok(Box::new(Sink::global_sink_state(self, ctx)?))
    }
    fn local_sink_state(&self, ctx: &ExecutionContext, global: &(dyn Any + Send + Sync)) -> Result<AnyLocal> {
        Ok(Box::new(Sink::local_sink_state(
            self,
            ctx,
            downcast(global, self.name())?,
        )?))
    }
    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
    ) -> Result<SinkResult> {
        let name = self.name();
        Sink::sink(
            self,
            ctx,
            chunk,
            downcast(global, name)?,
            downcast_local(local, name)?,
        )
    }
    fn combine(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
        local: AnyLocal,
    ) -> Result<()> {
        let local = local
            .downcast::<T::Local>()
            .map_err(|_| state_type_error(self.name()))?;
        Sink::combine(self, ctx, downcast(global, self.name())?, *local)
    }
    fn prepare_finalize(&self, ctx: &ExecutionContext, global: &(dyn Any + Send + Sync)) -> Result<()> {
        Sink::prepare_finalize(self, ctx, downcast(global, self.name())?)
    }
    fn finalize(&self, ctx: &ExecutionContext, global: &mut (dyn Any + Send + Sync)) -> Result<SinkFinalize> {
        let name = self.name();
        let global = global
            .downcast_mut::<T::Global>()
            .ok_or_else(|| state_type_error(name))?;
        Sink::finalize(self, ctx, global)
    }
    fn max_threads(&self, global: &(dyn Any + Send + Sync), source_max: usize) -> Result<usize> {
        Ok(Sink::max_threads(
            self,
            downcast(global, self.name())?,
            source_max,
        ))
    }
    fn next_batch(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
        local: &mut (dyn Any + Send),
        partition: &PartitionInfo,
    ) -> Result<()> {
        let name = self.name();
        Sink::next_batch(
            self,
            ctx,
            downcast(global, name)?,
            downcast_local(local, name)?,
            partition,
        )
    }
    fn finalize_tasks(&self, ctx: &ExecutionContext, global: &(dyn Any + Send + Sync)) -> Result<usize> {
        Sink::finalize_tasks(self, ctx, downcast(global, self.name())?)
    }
    fn poll_finalize_task(
        &self,
        ctx: &ExecutionContext,
        global: &(dyn Any + Send + Sync),
        task: usize,
    ) -> Result<FinalizeTaskResult> {
        Sink::poll_finalize_task(self, ctx, downcast(global, self.name())?, task)
    }
}
