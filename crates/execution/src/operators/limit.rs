use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_common::{Error, Result};
use roastedduck_planner::{BoundLimitNode, Expression};
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, Value};

use super::kept_rows::{KeptRows, KeptRowsScan, RowKeeper};
use crate::operator::{
    ErasedOperator, ErasedSink, ErasedSource, OperatorPartitionInfo, OrderPreservationType, PartitionInfo,
    PhysicalOperator, PhysicalRef, SinkState,
};
use crate::{
    ExecutionContext, ExpressionExecutor, Operator, OperatorResult, Sink, SinkFinalize, SinkResult, Source,
    SourceResult,
};

/// The largest LIMIT/OFFSET (`PhysicalLimit::MAX_LIMIT_VALUE`).
const MAX_LIMIT_VALUE: u64 = 1 << 62;

/// Evaluates a LIMIT/OFFSET expression on the first row of `input`
/// (`PhysicalLimit::GetDelimiter`).
fn delimiter(input: &DataChunk, expression: &Expression) -> Result<Value> {
    let first_row = DataChunk::new(input.columns().to_vec(), 1);
    let mut result = DataChunk::default();
    ExpressionExecutor::new(vec![expression.clone()]).execute(&first_row, &mut result)?;
    Ok(result.columns()[0].get_value(0))
}

/// `Value::GetValue<T>`: `value` cast to `target`, failures as Invalid Input errors.
fn get_value_as(value: &Value, target: &LogicalType) -> Result<Value> {
    use roastedduck_function::cast::ValueCast;
    // `GetValueInternal` reads a DECIMAL as a DOUBLE first.
    let value = if value.logical_type().id() == roastedduck_types::LogicalTypeId::Decimal {
        value.try_cast(&LogicalType::DOUBLE)?
    } else {
        value.clone()
    };
    value.try_cast(target).map_err(|error| {
        if error.kind() == roastedduck_common::ErrorKind::Conversion {
            Error::new_bytes(
                roastedduck_common::ErrorKind::InvalidInput,
                error.raw_message_bytes().to_vec(),
            )
        } else {
            error
        }
    })
}

/// A LIMIT or OFFSET value: the BIGINT result as an unsigned count (`GetValue<idx_t>`),
/// `null` when NULL.
fn count_value(input: &DataChunk, expression: &Expression, null: u64) -> Result<u64> {
    let value = delimiter(input, expression)?;
    if value.is_null() {
        return Ok(null);
    }
    // `Value::GetValue<idx_t>`: the value cast to UBIGINT (a LIMIT subquery keeps its own
    // type).
    let count = get_value_as(&value, &LogicalType::UBIGINT)?
        .as_i128()
        .and_then(|count| u64::try_from(count).ok())
        .unwrap_or_default();
    if count > MAX_LIMIT_VALUE {
        return Err(Error::binder(format!(
            "Max value {count} for LIMIT/OFFSET is {MAX_LIMIT_VALUE}"
        )));
    }
    Ok(count)
}

/// `PhysicalLimit::ParamsToString` and its streaming and percentage forms: constant limits
/// and offsets, then the estimate.
fn limit_params(limit: &BoundLimitNode, offset: &BoundLimitNode, estimated_cardinality: u64) -> RenderParams {
    let mut result = RenderParams::new();
    match limit {
        BoundLimitNode::ConstantValue(value) => {
            result.insert("Limit".to_owned(), value.to_string());
        }
        // `StringUtil::ToString(double)` is `%f`.
        BoundLimitNode::ConstantPercentage(percentage) => {
            result.insert("Limit".to_owned(), format!("{percentage:.6}%"));
        }
        _ => {}
    }
    if let BoundLimitNode::ConstantValue(offset) = offset
        && *offset > 0
    {
        result.insert("Offset".to_owned(), offset.to_string());
    }
    crate::operator::set_estimated_cardinality(&mut result, estimated_cardinality);
    result
}

/// The initial limit or offset: known when constant or unset (`SetInitialLimits`).
fn initial(bound: &BoundLimitNode, unset: u64) -> Option<u64> {
    match bound {
        BoundLimitNode::Unset => Some(unset),
        BoundLimitNode::ConstantValue(value) => Some(*value),
        _ => None,
    }
}

/// Resolves a limit or offset from the first input chunk if it is an expression.
fn resolve(known: &mut Option<u64>, bound: &BoundLimitNode, input: &DataChunk, null: u64) -> Result<u64> {
    if let Some(value) = *known {
        return Ok(value);
    }
    let BoundLimitNode::ExpressionValue(expression) = bound else {
        return Err(Error::internal("unexpected LIMIT/OFFSET kind"));
    };
    let value = count_value(input, expression, null)?;
    *known = Some(value);
    Ok(value)
}

/// Rows `[first, last)` of `input` as `output`.
fn slice_into(input: &DataChunk, output: &mut DataChunk, first: u64, last: u64) {
    let count = input.len() as u64;
    if first == 0 && last == count {
        output.set_columns(input.columns().to_vec(), input.len());
    } else if first < last {
        let sel = SelectionVector::new((first as u32..last as u32).collect::<Vec<_>>());
        output.set_columns(
            input.columns().iter().map(|c| c.slice(&sel)).collect(),
            (last - first) as usize,
        );
    }
}

/// LIMIT/OFFSET over a stream (DuckDB's `PhysicalStreamingLimit`). Expression bounds
/// are evaluated on the first input chunk. It runs on several threads when the order of
/// its input does not matter (`parallel`), on one otherwise.
#[derive(Debug)]
pub struct PhysicalStreamingLimit {
    types: Vec<LogicalType>,
    limit: BoundLimitNode,
    offset: BoundLimitNode,
    parallel: bool,
    children: [PhysicalRef; 1],
}

impl PhysicalStreamingLimit {
    pub fn new(
        types: Vec<LogicalType>,
        limit: BoundLimitNode,
        offset: BoundLimitNode,
        parallel: bool,
        child: PhysicalRef,
    ) -> Self {
        Self {
            types,
            limit,
            offset,
            parallel,
            children: [child],
        }
    }
}

impl PhysicalOperator for PhysicalStreamingLimit {
    fn name(&self) -> &'static str {
        "STREAMING_LIMIT"
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        limit_params(&self.limit, &self.offset, estimated_cardinality)
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn preallocate_output(&self) -> bool {
        false
    }
    fn as_operator(&self) -> Option<&dyn ErasedOperator> {
        Some(self)
    }
    fn parallel_operator(&self) -> bool {
        self.parallel
    }
    fn operator_order(&self) -> OrderPreservationType {
        OrderPreservationType::FixedOrder
    }
}

/// The limit and offset of one thread, once known (`StreamingLimitOperatorState`).
#[derive(Debug)]
pub struct LimitBounds {
    limit: Option<u64>,
    offset: Option<u64>,
}

impl Operator for PhysicalStreamingLimit {
    /// Rows seen so far across all threads.
    type Global = AtomicU64;
    type Local = LimitBounds;

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<AtomicU64> {
        Ok(AtomicU64::new(0))
    }

    fn local_operator_state(&self, _: &ExecutionContext, _: &AtomicU64) -> Result<LimitBounds> {
        Ok(LimitBounds {
            limit: initial(&self.limit, MAX_LIMIT_VALUE),
            offset: initial(&self.offset, 0),
        })
    }

    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        seen: &AtomicU64,
        bounds: &mut LimitBounds,
    ) -> Result<OperatorResult> {
        let count = input.len() as u64;
        let start = seen.fetch_add(count, Ordering::Relaxed);
        let limit = resolve(&mut bounds.limit, &self.limit, input, MAX_LIMIT_VALUE)?;
        let offset = resolve(&mut bounds.offset, &self.offset, input, 0)?;
        let end = offset.saturating_add(limit);
        if limit == 0 || start >= end {
            return Ok(OperatorResult::Finished);
        }
        // Rows [first, last) of this chunk fall inside [offset, offset + limit).
        let first = offset.saturating_sub(start).min(count);
        let last = (end - start).min(count);
        slice_into(input, output, first, last);
        Ok(if start + count >= end {
            OperatorResult::Finished
        } else {
            OperatorResult::NeedMoreInput
        })
    }
}

/// The most rows a batch limit keeps per thread: it only runs for limits up to this
/// (`UseBatchLimit`'s `BATCH_LIMIT_THRESHOLD`).
pub const BATCH_LIMIT_THRESHOLD: u64 = 10_000;

/// LIMIT/OFFSET over an ordered stream on several threads (DuckDB's `PhysicalLimit`):
/// every thread keeps the first `limit + offset` rows it sees, by batch, and the source
/// applies the bounds to the batches in order.
#[derive(Debug)]
pub struct PhysicalLimit {
    types: Vec<LogicalType>,
    limit: BoundLimitNode,
    offset: BoundLimitNode,
    children: [PhysicalRef; 1],
}

impl PhysicalLimit {
    pub fn new(
        types: Vec<LogicalType>,
        limit: BoundLimitNode,
        offset: BoundLimitNode,
        child: PhysicalRef,
    ) -> Self {
        Self {
            types,
            limit,
            offset,
            children: [child],
        }
    }
}

impl PhysicalOperator for PhysicalLimit {
    fn name(&self) -> &'static str {
        "LIMIT"
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        limit_params(&self.limit, &self.offset, estimated_cardinality)
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn preallocate_output(&self) -> bool {
        false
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
        true
    }
    fn required_partition_info(&self) -> OperatorPartitionInfo {
        OperatorPartitionInfo::batch_index()
    }
}

/// The rows kept by all threads, by batch, and the bounds (`LimitGlobalState`).
#[derive(Debug, Default)]
pub struct LimitGlobal {
    limit: u64,
    offset: u64,
    batches: BTreeMap<u64, Vec<DataChunk>>,
}

/// The rows one thread kept (`LimitLocalState`).
#[derive(Debug)]
pub struct LimitLocal {
    /// Rows kept so far.
    current_offset: u64,
    bounds: LimitBounds,
    batch_index: u64,
    batches: BTreeMap<u64, Vec<DataChunk>>,
}

impl Sink for PhysicalLimit {
    type Global = Mutex<LimitGlobal>;
    type Local = LimitLocal;

    fn global_sink_state(&self, _: &ExecutionContext) -> Result<Self::Global> {
        Ok(Mutex::default())
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<LimitLocal> {
        Ok(LimitLocal {
            current_offset: 0,
            bounds: LimitBounds {
                limit: initial(&self.limit, MAX_LIMIT_VALUE),
                offset: initial(&self.offset, 0),
            },
            batch_index: 0,
            batches: BTreeMap::new(),
        })
    }

    fn next_batch(
        &self,
        _: &ExecutionContext,
        _: &Self::Global,
        local: &mut LimitLocal,
        partition: &PartitionInfo,
    ) -> Result<()> {
        local.batch_index = partition.batch_index;
        Ok(())
    }

    fn sink(
        &self,
        _: &ExecutionContext,
        chunk: &DataChunk,
        _: &Self::Global,
        local: &mut LimitLocal,
    ) -> Result<SinkResult> {
        let limit = resolve(&mut local.bounds.limit, &self.limit, chunk, MAX_LIMIT_VALUE)?;
        let offset = resolve(&mut local.bounds.offset, &self.offset, chunk, 0)?;
        let max_element = limit.saturating_add(offset);
        if limit == 0 || local.current_offset >= max_element {
            return Ok(SinkResult::Finished);
        }
        let count = (chunk.len() as u64).min(max_element - local.current_offset);
        let mut kept = DataChunk::default();
        slice_into(chunk, &mut kept, 0, count);
        let batch = local.batches.entry(local.batch_index).or_default();
        batch.push(kept.compacted());
        local.current_offset += count;
        Ok(if local.current_offset == max_element {
            SinkResult::Finished
        } else {
            SinkResult::NeedMoreInput
        })
    }

    fn combine(&self, _: &ExecutionContext, global: &Self::Global, local: LimitLocal) -> Result<()> {
        let mut global = global.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(limit) = local.bounds.limit {
            global.limit = limit;
        }
        if let Some(offset) = local.bounds.offset {
            global.offset = offset;
        }
        for (batch_index, chunks) in local.batches {
            global.batches.entry(batch_index).or_default().extend(chunks);
        }
        Ok(())
    }

    fn finalize(&self, _: &ExecutionContext, _: &mut Self::Global) -> Result<SinkFinalize> {
        Ok(SinkFinalize::Ready)
    }
}

impl Source for PhysicalLimit {
    type Global = BufferedChunks;
    type Local = ();

    /// The kept rows in batch order, within the bounds (`GetData` with `HandleOffset`).
    fn global_source_state(&self, _: &ExecutionContext, sink: Option<&SinkState>) -> Result<BufferedChunks> {
        let sink = sink
            .and_then(|state| state.downcast_ref::<Mutex<LimitGlobal>>())
            .ok_or_else(|| Error::internal("LIMIT source without its sink state"))?;
        let mut state = sink.lock().unwrap_or_else(PoisonError::into_inner);
        let (offset, end) = (state.offset, state.offset.saturating_add(state.limit));
        let mut start = 0u64;
        let mut chunks = Vec::new();
        for chunk in std::mem::take(&mut state.batches).into_values().flatten() {
            if start >= end {
                break;
            }
            let count = chunk.len() as u64;
            let first = offset.saturating_sub(start).min(count);
            let last = (end - start).min(count);
            if first < last {
                let mut kept = DataChunk::default();
                slice_into(&chunk, &mut kept, first, last);
                chunks.push(kept);
            }
            start += count;
        }
        Ok(BufferedChunks {
            chunks,
            next: AtomicUsize::new(0),
        })
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &BufferedChunks) -> Result<()> {
        Ok(())
    }

    fn progress(&self, global: &BufferedChunks) -> Option<f64> {
        Some(crate::operator::progress_fraction(
            global.next.load(Ordering::Relaxed),
            global.chunks.len(),
        ))
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        state: &BufferedChunks,
        (): &mut (),
    ) -> Result<SourceResult> {
        Ok(state.emit(chunk))
    }
}

/// `LIMIT n%` (DuckDB's `PhysicalLimitPercent`): buffers the rows after the offset, then
/// emits the requested share of them.
#[derive(Debug)]
pub struct PhysicalLimitPercent {
    types: Vec<LogicalType>,
    limit: BoundLimitNode,
    offset: BoundLimitNode,
    children: [PhysicalRef; 1],
}

impl PhysicalLimitPercent {
    pub fn new(
        types: Vec<LogicalType>,
        limit: BoundLimitNode,
        offset: BoundLimitNode,
        child: PhysicalRef,
    ) -> Self {
        Self {
            types,
            limit,
            offset,
            children: [child],
        }
    }
}

impl PhysicalOperator for PhysicalLimitPercent {
    fn name(&self) -> &'static str {
        "LIMIT_PERCENT"
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        limit_params(&self.limit, &self.offset, estimated_cardinality)
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn preallocate_output(&self) -> bool {
        false
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        Some(self)
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn sink_order_dependent(&self) -> bool {
        true
    }
}

/// The buffered rows and the bounds, once known (`LimitPercentGlobalState`).
#[derive(Debug)]
pub struct LimitPercentGlobal {
    /// Rows seen, including those skipped by the offset.
    seen: u64,
    percent: Option<f64>,
    offset: Option<u64>,
    rows: RowKeeper,
}

impl Sink for PhysicalLimitPercent {
    type Global = Mutex<LimitPercentGlobal>;
    type Local = ();

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<Self::Global> {
        let percent = match &self.limit {
            BoundLimitNode::ConstantPercentage(percent) => Some(*percent),
            BoundLimitNode::ExpressionPercentage(_) => None,
            _ => {
                return Err(Error::internal(
                    "Unsupported type for limit value in PhysicalLimitPercent",
                ));
            }
        };
        Ok(Mutex::new(LimitPercentGlobal {
            percent,
            offset: initial(&self.offset, 0),
            seen: 0,
            rows: RowKeeper::new(&ctx.env.buffer_manager),
        }))
    }

    fn local_sink_state(&self, _: &ExecutionContext, _: &Self::Global) -> Result<()> {
        Ok(())
    }

    fn sink(
        &self,
        _: &ExecutionContext,
        chunk: &DataChunk,
        global: &Self::Global,
        (): &mut (),
    ) -> Result<SinkResult> {
        let mut state = global.lock().unwrap_or_else(PoisonError::into_inner);
        if state.percent.is_none() {
            let BoundLimitNode::ExpressionPercentage(expression) = &self.limit else {
                return Err(Error::internal("unexpected LIMIT kind"));
            };
            let value = delimiter(chunk, expression)?;
            let percent = if value.is_null() {
                100.0
            } else {
                // `Value::GetValue<double>`.
                get_value_as(&value, &LogicalType::DOUBLE)?
                    .as_f64()
                    .unwrap_or_default()
            };
            if percent < 0.0 {
                return Err(Error::binder(format!(
                    "Percentage value({percent:.6}) can't be negative"
                )));
            }
            state.percent = Some(percent);
        }
        let mut offset = state.offset;
        let offset = resolve(&mut offset, &self.offset, chunk, 0)?;
        state.offset = Some(offset);
        // `HandleOffset` without a limit: keep the rows past the offset.
        let count = chunk.len() as u64;
        let start = state.seen;
        state.seen += count;
        let first = offset.saturating_sub(start);
        if first < count {
            let mut kept = DataChunk::default();
            slice_into(chunk, &mut kept, first, count);
            state.rows.push(&kept)?;
        }
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(&self, _: &ExecutionContext, _: &Self::Global, (): ()) -> Result<()> {
        Ok(())
    }

    fn finalize(&self, _: &ExecutionContext, _: &mut Self::Global) -> Result<SinkFinalize> {
        Ok(SinkFinalize::Ready)
    }
}

/// The rows `LIMIT n%` emits: the first `emitted` of `rows`.
#[derive(Debug)]
pub struct LimitPercentRows {
    rows: KeptRows,
    emitted: u64,
    /// The next chunk to read, the number of rows before it and the read's state.
    position: Mutex<(usize, u64, KeptRowsScan)>,
}

impl Source for PhysicalLimitPercent {
    type Global = LimitPercentRows;
    type Local = ();

    fn global_source_state(
        &self,
        _: &ExecutionContext,
        sink: Option<&SinkState>,
    ) -> Result<LimitPercentRows> {
        let sink = sink
            .and_then(|state| state.downcast_ref::<Mutex<LimitPercentGlobal>>())
            .ok_or_else(|| Error::internal("LIMIT % source without its sink state"))?;
        let mut state = sink.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = state.rows.take();
        let mut emitted = 0;
        // Without a percentage the input of LIMIT % with an expression was empty.
        if let Some(percent) = state.percent {
            let mut count = rows.count() as u64;
            if count > 0 {
                count += state.offset.unwrap_or_default();
            }
            if percent.is_nan() || !(0.0..=100.0).contains(&percent) {
                return Err(Error::out_of_range(
                    "Limit percent out of range, should be between 0% and 100%",
                ));
            }
            // Truncating like C++'s `idx_t(double)`.
            emitted = ((percent / 100.0 * count as f64) as u64).min(rows.count() as u64);
        }
        Ok(LimitPercentRows {
            rows,
            emitted,
            position: Mutex::default(),
        })
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &LimitPercentRows) -> Result<()> {
        Ok(())
    }

    fn progress(&self, state: &LimitPercentRows) -> Option<f64> {
        let (_, start, _) = *state.position.lock().unwrap_or_else(PoisonError::into_inner);
        Some(crate::operator::progress_fraction(
            start as usize,
            state.emitted as usize,
        ))
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        state: &LimitPercentRows,
        (): &mut (),
    ) -> Result<SourceResult> {
        let mut position = state.position.lock().unwrap_or_else(PoisonError::into_inner);
        let (index, start, scan) = &mut *position;
        if *start >= state.emitted {
            return Ok(SourceResult::Finished);
        }
        let mut source = DataChunk::default();
        state.rows.read(scan, *index, &mut source)?;
        let count = (state.emitted - *start).min(source.len() as u64);
        slice_into(&source, chunk, 0, count);
        *index += 1;
        *start += count;
        Ok(if *start < state.emitted {
            SourceResult::HaveMoreOutput
        } else {
            SourceResult::Finished
        })
    }
}

/// The rows a batch limit emits and the next chunk.
#[derive(Debug)]
pub struct BufferedChunks {
    chunks: Vec<DataChunk>,
    next: AtomicUsize,
}

impl BufferedChunks {
    /// Emits the next chunk.
    fn emit(&self, chunk: &mut DataChunk) -> SourceResult {
        let index = self.next.fetch_add(1, Ordering::Relaxed);
        if let Some(source) = self.chunks.get(index) {
            chunk.set_columns(source.columns().to_vec(), source.len());
        }
        if index + 1 < self.chunks.len() {
            SourceResult::HaveMoreOutput
        } else {
            SourceResult::Finished
        }
    }
}
