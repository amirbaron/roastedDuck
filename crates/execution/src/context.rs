use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use roastedduck_buffer::{BufferManager, BufferManagerConfig};
use roastedduck_common::{Error, ErrorKind, Result};

use crate::parallel::TaskScheduler;

/// Per-database resources shared by every query (the parts of DuckDB's `ClientContext`
/// and `DatabaseInstance` that execution needs).
#[derive(Debug)]
pub struct ClientEnv {
    /// The database's buffer manager; operators allocate buffer-managed memory from it.
    pub buffer_manager: BufferManager,
    /// The thread pool running queries; its size is the `threads` setting.
    pub scheduler: TaskScheduler,
}

impl ClientEnv {
    /// An environment with its own buffer manager and one thread per core, DuckDB's
    /// defaults (for tests and standalone use).
    pub fn standalone() -> Result<Arc<Self>> {
        Ok(Arc::new(Self::new(BufferManager::new(
            BufferManagerConfig::default(),
        )?)))
    }

    /// An environment over `buffer_manager` with one thread per core.
    pub fn new(buffer_manager: BufferManager) -> Self {
        Self {
            buffer_manager,
            scheduler: TaskScheduler::new(default_threads()),
        }
    }

    /// The `threads` setting: how many threads may work on one query.
    pub fn threads(&self) -> usize {
        self.scheduler.number_of_threads()
    }
}

/// The default `threads` setting: the number of hardware threads.
pub fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// What operators read from the client running the query (the parts of DuckDB's
/// `ClientContext` beyond the database): `ClientConfig::force_external`, the client's
/// logger and the planner's estimates the operators' `ParamsToString` shows.
#[derive(Clone, Debug, Default)]
pub struct QueryClient {
    /// `debug_force_external`: operators that can work out of core start out of core
    /// (`ClientConfig::force_external`).
    pub force_external: bool,
    /// `PRAGMA verify_parallelism`: parallel work is split as finely as it can be
    /// (`ClientConfig::verify_parallelism`).
    pub verify_parallelism: bool,
    /// `debug_force_fetch_row`: table scans fetch every row on its own
    /// (`TableScanOptions::force_fetch_row`).
    pub force_fetch_row: bool,
    /// `debug_enable_caching_operators`: filters and joins combine chunks of a few rows.
    pub combine_small_chunks: bool,
    /// The `preserve_insertion_order` setting.
    pub preserve_insertion_order: bool,
    /// The connection's loggers (`Logger::Get(context)`).
    pub logger: Option<Arc<dyn roastedduck_function::logging::ClientLogger>>,
    /// The estimated cardinality of the plan's operators.
    pub estimates: crate::CardinalityEstimates,
    /// When the query runs out of time (`max_execution_time`).
    pub deadline: Option<std::time::Instant>,
    /// `debug_verify_vector`: with `dictionary_expression`, the query's expression
    /// executors turn their flat results into dictionary vectors.
    pub debug_verify_vector: crate::operators::DebugVectorVerification,
    /// Session casts for expression verification through VARIANT.
    pub verification_casts: Option<Arc<roastedduck_function::cast::CastFunctionSet>>,
}

/// `ClientContext::QUERY_DEADLINE_ERROR`.
pub const QUERY_DEADLINE_ERROR: &str = "Query exceeded maximum execution time";

/// Per-thread execution context handed to every operator call (DuckDB's
/// `ExecutionContext` with its `ThreadContext`).
#[derive(Debug, Clone)]
pub struct ExecutionContext {
    pub env: Arc<ClientEnv>,
    /// The client running the query.
    pub client: Arc<QueryClient>,
    /// Index of the task running the current pipeline.
    pub thread_index: usize,
    /// Collects per-operator rows and timings under `EXPLAIN ANALYZE`.
    pub profiler: Option<Arc<crate::QueryProfiler>>,
    /// Set when the query fails on another thread: work stops at the next chunk (DuckDB's
    /// `ClientContext::interrupted` as `Executor::PushError` sets it).
    interrupted: Arc<AtomicBool>,
    /// Set when the client interrupts the query (`duckdb_interrupt`, DuckDB's
    /// `ClientContext::Interrupt`).
    client_interrupted: Option<Arc<AtomicBool>>,
    /// How a sink or source that returns `Blocked` gets its task rescheduled
    /// (`OperatorSinkInput::interrupt_state`).
    pub interrupt_state: crate::parallel::InterruptState,
    /// The batch of the sink's input and the lowest batch still in progress, for sinks
    /// that require batch indices (the local sink state's `partition_info`).
    pub partition_info: crate::operator::PartitionInfo,
    /// Preferred rows in an ordered source batch, negotiated with the sink.
    pub(crate) source_batch_size: Option<u64>,
}

impl ExecutionContext {
    pub fn new(env: Arc<ClientEnv>) -> Self {
        Self {
            env,
            client: Arc::default(),
            thread_index: 0,
            profiler: None,
            interrupted: Arc::default(),
            client_interrupted: None,
            interrupt_state: crate::parallel::InterruptState::default(),
            partition_info: crate::operator::PartitionInfo::default(),
            source_batch_size: None,
        }
    }

    /// A context for one task of a query whose interruption flags are `interrupted` (the
    /// query's) and `client_interrupted` (the client's).
    pub(crate) fn for_task(
        env: Arc<ClientEnv>,
        client: Arc<QueryClient>,
        profiler: Option<Arc<crate::QueryProfiler>>,
        interrupted: Arc<AtomicBool>,
        client_interrupted: Option<Arc<AtomicBool>>,
        thread_index: usize,
    ) -> Self {
        Self {
            env,
            client,
            thread_index,
            profiler,
            interrupted,
            client_interrupted,
            interrupt_state: crate::parallel::InterruptState::default(),
            partition_info: crate::operator::PartitionInfo::default(),
            source_batch_size: None,
        }
    }

    /// Whether the query was interrupted, by a failure or by the client.
    fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Relaxed)
            || self
                .client_interrupted
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Fails with DuckDB's `InterruptException` once the query was interrupted or ran past
    /// its deadline (`ClientContext::InterruptCheck`).
    pub fn check_interrupted(&self) -> Result<()> {
        if self.is_interrupted() {
            return Err(Error::new(ErrorKind::Interrupt, "Interrupted!"));
        }
        if self
            .client
            .deadline
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(Error::new(ErrorKind::Interrupt, QUERY_DEADLINE_ERROR));
        }
        Ok(())
    }

    /// `ClientConfig::force_external` (`debug_force_external`).
    pub fn force_external(&self) -> bool {
        self.client.force_external
    }

    /// `ClientConfig::verify_parallelism` (`PRAGMA verify_parallelism`).
    pub fn verify_parallelism(&self) -> bool {
        self.client.verify_parallelism
    }

    /// `debug_force_fetch_row` (`TableScanOptions::force_fetch_row`).
    pub fn force_fetch_row(&self) -> bool {
        self.client.force_fetch_row
    }

    /// The logger of `PhysicalOperator` entries about `op`, if the query writes them
    /// (`DUCKDB_LOG(context, PhysicalOperatorLogType, op, ...)` with its `ShouldLog`
    /// checked once, where the operator starts).
    pub fn operator_logger(
        &self,
        op: &dyn crate::PhysicalOperator,
    ) -> Option<roastedduck_function::logging::OperatorLogger> {
        roastedduck_function::logging::OperatorLogger::new(self.client.logger.clone(), op.name(), || {
            let estimate = self.client.estimates.get_by_key(crate::operator_key(op));
            op.params_to_string(estimate)
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
    }
}
