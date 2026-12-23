//! A source → operators → sink chain and its run-time state (DuckDB's `Pipeline`,
//! `pipeline.cpp`).

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{Error, Result};

use super::cte_exchange::CteExchange;
use crate::operator::{OrderPreservationType, PhysicalRef};

/// A type-erased operator state shared by the threads of a pipeline.
pub(crate) type SharedState = Arc<dyn Any + Send + Sync>;

/// The range of batch indices reserved for each pipeline feeding one sink, so that
/// batches of different pipelines (e.g. `UNION ALL` branches) never collide
/// (`PipelineBuildState::BATCH_INCREMENT`).
pub(crate) const BATCH_INCREMENT: u64 = 10_000_000_000_000;

/// How operators may hold rows back to combine small chunks (`OperatorCachingMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CachingMode {
    None,
    /// The rows of the pipeline keep their order.
    Ordered,
    Unordered,
}

/// One pipeline of a query (DuckDB's `Pipeline`): its operators are fixed once the plan
/// is built; the source state and the batch indices in flight change while it runs.
#[derive(Debug)]
pub(crate) struct Pipeline {
    pub source: PhysicalRef,
    /// Streaming operators in execution order (source side first).
    pub operators: Vec<PhysicalRef>,
    pub sink: PhysicalRef,
    /// Direct CTE consumers use their producer's tasks. Their own pipeline
    /// events stay in the graph to finalize the sinks after the producer.
    pub direct_consumers: Vec<Arc<Pipeline>>,
    pub materialized_consumers: usize,
    pub preferred_batch_size: Option<u64>,
    pub(super) cte_materialization: Option<super::cte_delivery::Reason>,
    pub external_input: bool,
    pub(super) buffered_output: Option<Arc<CteExchange>>,
    pub(super) buffered_input: Option<(Arc<CteExchange>, usize)>,
    /// The first batch index of this pipeline's batches.
    pub base_batch_index: u64,
    /// Pipelines of other meta pipelines that must be complete before this one starts.
    pub dependencies: Vec<usize>,
    /// Pipelines of the same meta pipeline that must have pushed all their input into the
    /// sink before this one starts.
    pub intra_dependencies: Vec<usize>,
    /// The source's global state, created when the pipeline is scheduled.
    source_state: Mutex<Option<SharedState>>,
    pub(super) progress_trace: std::sync::OnceLock<Mutex<super::progress::Run>>,
    /// The batch index every thread is working on, with multiplicity (`batch_indexes`).
    batch_indexes: Mutex<BTreeMap<u64, usize>>,
}

impl Pipeline {
    pub fn new(
        source: PhysicalRef,
        operators: Vec<PhysicalRef>,
        sink: PhysicalRef,
        base_batch_index: u64,
        dependencies: Vec<usize>,
        intra_dependencies: Vec<usize>,
    ) -> Self {
        Self {
            source,
            operators,
            sink,
            direct_consumers: Vec::new(),
            materialized_consumers: 0,
            preferred_batch_size: None,
            cte_materialization: None,
            external_input: false,
            buffered_input: None,
            buffered_output: None,
            base_batch_index,
            dependencies,
            intra_dependencies,
            source_state: Mutex::new(None),
            progress_trace: std::sync::OnceLock::new(),
            batch_indexes: Mutex::default(),
        }
    }

    /// Only advertise fan-out after resolving actual pipeline dependencies.
    pub fn profile_cte(&self, profiler: &crate::QueryProfiler) {
        let direct = self.direct_consumers.len();
        let buffered = self.buffered_output.as_ref().map_or(0, |exchange| exchange.count);
        let count = direct + buffered;
        let materialized = self.materialized_consumers;
        let mode = if count == 0 {
            "MATERIALIZED"
        } else if materialized == 0 {
            "STREAMING_FANOUT"
        } else {
            "HYBRID_FANOUT"
        };
        let mut params = vec![("Execution Mode".into(), mode.into())];
        if count > 0 {
            let mode = if direct == 0 {
                "BUFFERED"
            } else if buffered == 0 {
                "DIRECT"
            } else {
                "MIXED"
            };
            params.extend([
                ("Fanout Mode".into(), mode.into()),
                ("Consumers".into(), count.to_string().into()),
                ("Direct Consumers".into(), direct.to_string().into()),
                ("Buffered Consumers".into(), buffered.to_string().into()),
                (
                    "Chunk Storage".into(),
                    if buffered == 0 { "NONE" } else { "CHUNK" }.into(),
                ),
            ]);
            if self.sink.required_partition_info().batch_index {
                params.push(("Order Mode".into(), "BATCH_INDEX".into()));
                if let Some(size) = self.preferred_batch_size {
                    params.push(("Preferred Batch Size".into(), size.to_string().into()));
                }
            }
            for consumer in &self.direct_consumers {
                profiler.record_extra_info(
                    crate::profiler::operator_key(consumer.source.as_ref()),
                    vec![("CTE Mode".into(), "DIRECT".into())],
                );
            }
        }
        if materialized > 0 {
            params.push(("Materialized Consumers".into(), materialized.to_string().into()));
        }
        profiler.record_extra_info(crate::profiler::operator_key(self.sink.as_ref()), params);
    }

    pub fn batch_sink_size(&self) -> Option<u64> {
        self.sink
            .as_ref()
            .as_any()
            .downcast_ref::<crate::operators::PhysicalBatchInsert>()
            .map(crate::operators::PhysicalBatchInsert::preferred_batch_size)
            .or_else(|| {
                self.sink
                    .as_ref()
                    .as_any()
                    .downcast_ref::<crate::operators::PhysicalCopyToFile>()?
                    .preferred_batch_size()
            })
    }

    /// A batch insert or COPY can block. It can be attached directly only when
    /// retrying a push cannot repeat delivery to any other consumer.
    pub fn can_push_batches(&self) -> bool {
        self.batch_sink_size().is_some()
            && self.intra_dependencies.is_empty()
            && self
                .operators
                .iter()
                .all(|op| op.supports_external_input() && op.parallel_operator())
    }

    /// Whether operators of this pipeline may hold rows back to combine small chunks
    /// (`PhysicalOperator::SelectOperatorCachingMode`).
    pub fn caching_mode(&self, client: &crate::QueryClient) -> CachingMode {
        // DuckDB also caches within a batch of a sink that needs batch indices, between two
        // outputs of a join for the same input. Our joins fill their chunks themselves.
        if !client.combine_small_chunks
            || self.can_stop_source_early()
            || self.sink.required_partition_info().any_required()
        {
            return CachingMode::None;
        }
        let ordered = is_order_dependent(
            Some(&self.source),
            &self.operators,
            Some(&self.sink),
            client.preserve_insertion_order,
        );
        if ordered {
            CachingMode::Ordered
        } else {
            CachingMode::Unordered
        }
    }

    pub fn can_stop_source_early(&self) -> bool {
        self.sink
            .as_ref()
            .as_any()
            .is::<crate::operators::PhysicalLimit>()
            || self.operators.iter().any(|op| {
                op.as_ref()
                    .as_any()
                    .is::<crate::operators::PhysicalStreamingLimit>()
            })
    }

    /// A single reader can stream even when its sink needs its own task.
    /// For shared scans buffer only readers that may stop early.
    pub fn can_buffer_cte(&self, single_reader: bool) -> bool {
        use crate::operators::{
            PhysicalCrossProduct, PhysicalExplainAnalyze, PhysicalInsert, PhysicalLimit,
            PhysicalResultCollector, PhysicalStreamingLimit, PhysicalTopN,
        };
        let sink = self.sink.as_ref().as_any();
        let limit = |op: &PhysicalRef| op.as_ref().as_any().is::<PhysicalStreamingLimit>();
        (single_reader || self.can_stop_source_early())
            && !self.sink.required_partition_info().requires_partition_columns()
            && self.intra_dependencies.is_empty()
            && (self.sink.supports_external_input()
                || sink.is::<PhysicalTopN>()
                || sink.is::<crate::operators::PhysicalWindow>()
                || sink.is::<PhysicalCrossProduct>()
                || sink.is::<PhysicalLimit>()
                || self.batch_sink_size().is_some()
                || sink.is::<PhysicalInsert>()
                || sink.is::<PhysicalExplainAnalyze>()
                || self.sink.is_cte()
                || sink.is::<PhysicalResultCollector>())
            && self
                .operators
                .iter()
                .all(|op| op.supports_external_input() || limit(op))
    }

    pub fn can_use_external_input(&self) -> bool {
        self.sink.supports_external_input()
            && self.sink.parallel_sink()
            && !self.sink.sink_order_dependent()
            && !self.sink.required_partition_info().any_required()
            && self.intra_dependencies.is_empty()
            && self.operators.iter().all(|op| {
                op.supports_external_input()
                    && op.parallel_operator()
                    && op
                        .as_operator()
                        .is_some_and(|role| !role.requires_final_execute())
            })
    }

    /// The source's global state, if the pipeline was scheduled.
    pub fn source_state(&self) -> Option<SharedState> {
        self.source_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Release execution data after the query's tasks have drained. A worker may
    /// still hold the pipeline's metadata while its task's fields are dropped.
    pub fn clear_source(&self) {
        let state = self
            .source_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        drop(state);
    }

    /// Creates the source's global state unless it exists (`ResetSource(false)`).
    pub fn reset_source(&self, create: impl FnOnce() -> Result<SharedState>) -> Result<SharedState> {
        let mut state = self.source_state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = &*state {
            return Ok(Arc::clone(state));
        }
        let created = create()?;
        *state = Some(Arc::clone(&created));
        Ok(created)
    }

    fn uses_exchange_batches(&self) -> bool {
        self.external_input
            || self.buffered_input.is_some()
            || self.buffered_output.is_some()
            || !self.direct_consumers.is_empty()
    }

    /// Reserve all batch claims before scheduling an exchange. An early
    /// LIMIT may finish one task before another has even been constructed.
    /// Without its reservation the late task can start at the end marker.
    pub fn reserve_exchange_workers(&self, count: usize) {
        if self.uses_exchange_batches() && self.sink.required_partition_info().batch_index {
            let mut indexes = self.batch_indexes.lock().unwrap_or_else(PoisonError::into_inner);
            debug_assert!(indexes.is_empty());
            indexes.insert(self.base_batch_index, count);
        }
    }

    /// Registers a thread starting on the pipeline and returns its first batch index:
    /// the lowest one still in flight (`RegisterNewBatchIndex`).
    pub fn register_new_batch_index(&self) -> u64 {
        if self.uses_exchange_batches() {
            return self.base_batch_index;
        }
        let mut indexes = self.batch_indexes.lock().unwrap_or_else(PoisonError::into_inner);
        let minimum = indexes.keys().next().copied().unwrap_or(self.base_batch_index);
        *indexes.entry(minimum).or_default() += 1;
        minimum
    }

    /// The oldest active claim, including workers that have not started.
    pub fn minimum_batch_index(&self) -> u64 {
        let indexes = self.batch_indexes.lock().unwrap_or_else(PoisonError::into_inner);
        indexes.keys().next().copied().unwrap_or(self.base_batch_index)
    }

    /// Moves a thread from batch `old_index` to `new_index` and returns the lowest batch
    /// index still in flight (`UpdateBatchIndex`).
    pub fn update_batch_index(&self, old_index: u64, new_index: u64) -> Result<u64> {
        let mut indexes = self.batch_indexes.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(&minimum) = indexes.keys().next()
            && new_index < minimum
        {
            return Err(Error::internal(format!(
                "Processing batch index {new_index}, but previous min batch index was {minimum}"
            )));
        }
        let Some(count) = indexes.get_mut(&old_index) else {
            return Err(Error::internal(format!(
                "Batch index {old_index} was not found in set of active batch indexes"
            )));
        };
        *count -= 1;
        if *count == 0 {
            indexes.remove(&old_index);
        }
        *indexes.entry(new_index).or_default() += 1;
        Ok(indexes.keys().next().copied().unwrap_or(new_index))
    }
}

/// Whether the order in which rows reach the sink matters (`Pipeline::IsOrderDependent`),
/// for a pipeline that may still be under construction.
/// `operators` may be in either order: the first operator that fixes or drops the order
/// decides, as in DuckDB (which calls it both while building and after `Ready`).
pub(crate) fn is_order_dependent(
    source: Option<&PhysicalRef>,
    operators: &[PhysicalRef],
    sink: Option<&PhysicalRef>,
    preserve_insertion_order: bool,
) -> bool {
    if let Some(source) = source {
        match source.source_order() {
            OrderPreservationType::FixedOrder => return true,
            OrderPreservationType::NoOrder => return false,
            OrderPreservationType::InsertionOrder => {}
        }
    }
    for op in operators {
        match op.operator_order() {
            OrderPreservationType::NoOrder => return false,
            OrderPreservationType::FixedOrder => return true,
            OrderPreservationType::InsertionOrder => {}
        }
    }
    if !preserve_insertion_order {
        return false;
    }
    sink.is_some_and(|sink| sink.sink_order_dependent())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::operators::PhysicalDummyScan;

    fn pipeline() -> Pipeline {
        let op: PhysicalRef = Arc::new(PhysicalDummyScan::new(Vec::new()));
        Pipeline::new(Arc::clone(&op), Vec::new(), op, 5, Vec::new(), Vec::new())
    }

    #[test]
    fn batch_indexes_track_the_minimum_in_flight() {
        let pipeline = pipeline();
        assert_eq!(pipeline.register_new_batch_index(), 5);
        assert_eq!(pipeline.register_new_batch_index(), 5);
        assert_eq!(pipeline.update_batch_index(5, 7).unwrap(), 5);
        assert_eq!(pipeline.update_batch_index(5, 6).unwrap(), 6);
        assert_eq!(pipeline.update_batch_index(6, 9).unwrap(), 7);
        assert!(pipeline.update_batch_index(6, 10).is_err());
        assert!(pipeline.update_batch_index(7, 3).is_err());
    }
}
