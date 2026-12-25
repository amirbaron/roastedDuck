//! Queries the caller executes step by step, and streaming results (DuckDB's
//! `PendingQueryResult`, `StreamQueryResult` and the `ActiveQueryContext` of the
//! `ClientContext`).
//!
//! A connection has at most one active query. [`Connection::pending_query`] starts a
//! statement and leaves its physical plan to the caller: [`Connection::execute_task`] works
//! on it a task at a time, [`Connection::execute_pending`] runs it to completion and returns
//! its result, which may be a [`StreamQueryResult`] whose rows are produced as
//! [`Connection::fetch`] asks for them. An open result holds the connection until it
//! is finished or explicitly closed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use roastedduck_ast::{SqlStatement, SqlStatementKind, StatementType};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_execution::operators::buffered_data::BufferedData;
use roastedduck_execution::operators::result_unit::{FormattedUnit, ResultFormat, ResultUnit};
use roastedduck_execution::operators::{PhysicalResultCollector, QueryResultMemoryType, SinkOrder};
use roastedduck_execution::{ExecutionStep, PhysicalRef, QueryExecution, QueryProfiler};
use roastedduck_planner::StatementReturnType;
use roastedduck_types::{DataChunk, LogicalType};

use super::ParameterValues;
use crate::progress_bar::ProgressBar;
use crate::{Connection, MaterializedResult};

/// Whether a client takes a pending statement's result as a stream (the choice DuckDB
/// 2.0.1's readers make for their client with `StreamsByDefault`).
///
/// Closing a stream before its end abandons the statement, which is then rolled back, so a
/// statement that writes streams only for a client that reads its result to the end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Streaming {
    /// The result is materialized before it is handed out.
    Off,
    /// A query's result streams; the client reads it to its end (`reads_to_the_end`): the
    /// C API's streaming pending results, the Python client.
    ToTheEnd,
    /// Only a query that writes nothing streams; the client may stop reading: the shell, a
    /// streaming execution whose result is not kept.
    ReadOnly,
}

impl Streaming {
    /// `StreamsByDefault`: whether the statement as written (`written_type`; an `EXECUTE` is
    /// not a SELECT), which returns `return_type` and `writes` or not, streams. Only a SELECT
    /// that returns rows does: a data-modifying CTE body without `RETURNING` makes its
    /// statement return changed rows.
    pub(crate) fn streams(
        self,
        written_type: StatementType,
        return_type: StatementReturnType,
        writes: bool,
    ) -> bool {
        if written_type != StatementType::SelectStatement || return_type != StatementReturnType::QueryResult {
            return false;
        }
        match self {
            Self::Off => false,
            Self::ToTheEnd => true,
            Self::ReadOnly => !writes,
        }
    }
}

/// How the plan of a statement is run (DuckDB's `QueryResultOutputType`, and whether the
/// caller drives the execution).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RunMode {
    /// Run to completion, materializing the result as `memory_type` says
    /// (`Connection::Query`).
    Materialize(QueryResultMemoryType),
    /// Run to completion, handing the rows to the connection's [`ResultCollector`]; its own
    /// result is empty.
    Collect,
    /// Initialize the executor and return; the caller runs the tasks (`PendingQuery`).
    /// If the statement streams as `stream` asks, the result is handed out while the query
    /// runs; otherwise it is materialized as `memory_type` says.
    Pending {
        stream: Streaming,
        memory_type: QueryResultMemoryType,
    },
}

impl RunMode {
    /// Run to completion with the result on the heap (`Connection::Query(string)`).
    pub(crate) const MATERIALIZE: Self = Self::Materialize(QueryResultMemoryType::InMemory);

    /// Where a materialized result keeps its rows.
    pub(crate) fn memory_type(self) -> QueryResultMemoryType {
        match self {
            Self::Materialize(memory_type) | Self::Pending { memory_type, .. } => memory_type,
            Self::Collect => QueryResultMemoryType::InMemory,
        }
    }

    /// Whether the result streams, once the statement decided ([`Streaming::streams`]).
    pub(crate) fn streams(self) -> bool {
        matches!(self, Self::Pending { stream, .. } if stream != Streaming::Off)
    }
}

/// Takes the rows of a query in place of its result (DuckDB's
/// `ClientConfig::get_result_collector`), see [`Connection::query_into`].
pub(crate) trait ResultCollector: std::fmt::Debug + Send + Sync {
    /// The root of the query that runs `plan`, whose columns are called `names`: a sink of its
    /// rows that keeps them as `order` says.
    fn collect(&self, plan: PhysicalRef, names: &[ByteString], order: SinkOrder) -> Result<PhysicalRef>;
}

/// The steps of a statement that expands into several which are still to run (the rest of
/// `ActiveQueryContext::statements`), each bound only once the one before it finished. They
/// share the transaction and the deadline of the query.
#[derive(Debug)]
pub(crate) struct ExpansionSteps {
    /// Whether the plan is a step of such a statement at all.
    expands: bool,
    statements: std::vec::IntoIter<SqlStatement>,
    /// The values of the statement's parameters, if it is the only one.
    values: ParameterValues,
    /// How the last step, whose result is the statement's, runs.
    mode: RunMode,
}

impl Default for ExpansionSteps {
    fn default() -> Self {
        Self {
            expands: false,
            statements: std::vec::IntoIter::default(),
            values: ParameterValues::default(),
            mode: RunMode::MATERIALIZE,
        }
    }
}

impl ExpansionSteps {
    fn is_empty(&self) -> bool {
        self.statements.len() == 0
    }

    /// `ClientContext::TakeFinishedResultInternal`: only a step that returns rows gives the
    /// statement a result; without one it reports nothing, as a statement that returns
    /// nothing does.
    fn result(&self, last: MaterializedResult) -> MaterializedResult {
        if !self.expands || last.return_type() == StatementReturnType::QueryResult {
            return last;
        }
        MaterializedResult::new(vec!["Success".into()], vec![LogicalType::BOOLEAN], Vec::new())
            .with_return_type(StatementReturnType::Nothing)
    }
}

/// A statement submitted to run (`ClientContext::SubmitStatement`).
#[derive(Debug)]
pub(crate) struct Submitted {
    /// The text its next error is shown in: the statement's as written until it started,
    /// then that of the step that runs.
    pub(super) query: ByteString,
    pub(super) statement_type: StatementType,
    pub(super) started: Result<StatementRun>,
}

/// A started statement.
#[derive(Debug)]
pub(crate) enum StatementRun {
    /// The statement completed while it was started: statements the connection runs
    /// itself, and every statement run in [`RunMode::Materialize`].
    Done(MaterializedResult),
    /// The statement's physical plan runs in an executor.
    Executing(Box<PlanExecution>),
}

impl StatementRun {
    /// The result of a statement run in [`RunMode::Materialize`].
    pub(crate) fn into_materialized(self) -> Result<MaterializedResult> {
        match self {
            Self::Done(result) => Ok(result),
            Self::Executing(_) => Err(Error::internal("a materialized statement left its plan running")),
        }
    }

    /// Records what the statement returns and whether it writes.
    #[must_use]
    pub(crate) fn with_statement(self, return_type: StatementReturnType, writes: bool) -> Self {
        match self {
            Self::Done(result) => Self::Done(result.with_return_type(return_type)),
            Self::Executing(mut run) => {
                run.return_type = return_type;
                run.writes = writes;
                Self::Executing(run)
            }
        }
    }
}

/// A physical plan being executed for a statement (DuckDB's `ActiveQueryContext::executor`
/// with the prepared statement's names and types).
///
/// Running the plan's tasks, filling and reading a streaming result and dropping the plan
/// recurse along it, so each of them runs on the stack the statement measured (`stack`):
/// where the caller's stack continues if that much is left, else on a new segment of it.
/// A client thread with a small stack thus keeps a streaming result streaming, whatever
/// the statement's depth.
#[derive(Debug)]
pub(crate) struct PlanExecution {
    /// Always set until [`PlanExecution::into_parts`] takes it; else dropped on the plan's
    /// stack.
    execution: Option<QueryExecution>,
    names: Vec<roastedduck_common::ByteString>,
    types: Vec<LogicalType>,
    return_type: StatementReturnType,
    /// Whether the statement writes to a database (`!StatementProperties::IsReadOnly`):
    /// abandoning it before its end then aborts the transaction.
    writes: bool,
    /// The rest of the statement this plan is a step of.
    following: ExpansionSteps,
    /// Records what every operator did (EXPLAIN ANALYZE, profiling).
    profiler: Option<Arc<QueryProfiler>>,
    /// Whether the root is a streaming collector.
    streaming: bool,
    /// The streaming collector's buffer, once its pipeline started
    /// (`StreamQueryResult::buffered_data`).
    buffered: Option<Arc<BufferedData>>,
    /// Whether the client keeps the streaming result ([`Connection::retain_pending`]).
    retained: bool,
    /// Whether the plan ran to completion.
    finished: bool,
    /// The planner's view of the connection the plan was created in. Functions that
    /// resolve the transaction at execution time, such as HNSW scans, reach it through
    /// the connection's function client, which holds it only weakly. Worker threads can
    /// initialize a pending plan before the running query installs its own context, so
    /// the plan keeps this one valid for as long as it executes.
    context: Option<Arc<roastedduck_planner::ClientContext>>,
    /// The stack every step of the plan needs ([`Connection::on_stack`]).
    stack: usize,
}

impl Drop for PlanExecution {
    /// Dropping the executor drops the physical plan, recursively.
    fn drop(&mut self) {
        self.report_streaming_peak();
        if let Some(execution) = self.execution.take() {
            roastedduck_common::stack::grow_to(self.stack, move || drop(execution));
        }
    }
}

/// What a step of filling a streaming result's buffer reports (DuckDB's
/// `StreamExecutionResult`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamExecutionResult {
    ChunkReady,
    ChunkNotReady,
    ExecutionFinished,
    Blocked,
}

impl PlanExecution {
    pub(crate) fn new(
        execution: QueryExecution,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
        profiler: Option<Arc<QueryProfiler>>,
        streaming: bool,
        stack: usize,
    ) -> Self {
        Self {
            execution: Some(execution),
            names,
            types,
            return_type: StatementReturnType::QueryResult,
            writes: false,
            following: ExpansionSteps::default(),
            profiler,
            streaming,
            buffered: None,
            retained: false,
            finished: false,
            context: None,
            stack,
        }
    }

    /// Tells the profile how much the streaming result buffered.
    fn report_streaming_peak(&self) {
        if let (Some(profiler), Some(buffered)) = (&self.profiler, &self.buffered) {
            profiler.set_peak_streaming_buffer_size(buffered.peak_bytes());
        }
    }

    /// The stack every step of the plan needs.
    pub(crate) fn stack(&self) -> usize {
        self.stack
    }

    fn execution(&self) -> &QueryExecution {
        self.execution
            .as_ref()
            .unwrap_or_else(|| unreachable!("the executor is only taken by into_parts"))
    }

    fn execution_mut(&mut self) -> &mut QueryExecution {
        self.execution
            .as_mut()
            .unwrap_or_else(|| unreachable!("the executor is only taken by into_parts"))
    }

    /// Keeps the context the plan was created in valid while it executes.
    pub(crate) fn with_context(mut self, context: Arc<roastedduck_planner::ClientContext>) -> Self {
        self.context = Some(context);
        self
    }

    /// The executor, names, types and return type, to finish a materialized run.
    /// The caller runs on the plan's stack.
    pub(crate) fn into_parts(
        mut self,
    ) -> (
        QueryExecution,
        Vec<roastedduck_common::ByteString>,
        Vec<LogicalType>,
        StatementReturnType,
    ) {
        let execution = self
            .execution
            .take()
            .unwrap_or_else(|| unreachable!("the executor is only taken once"));
        self.report_streaming_peak();
        (
            execution,
            std::mem::take(&mut self.names),
            std::mem::take(&mut self.types),
            self.return_type,
        )
    }

    /// Works on the query's tasks for a step (`Executor::ExecuteTask`), on the plan's
    /// stack.
    fn execute_step(&mut self) -> Result<ExecutionStep> {
        roastedduck_common::stack::grow_to(self.stack, || self.execute_step_here())
    }

    fn execute_step_here(&mut self) -> Result<ExecutionStep> {
        if self.finished {
            return Ok(ExecutionStep::Finished);
        }
        if self.retained && self.buffered.is_none() {
            // The buffer exists once the collector's pipeline started.
            if let Some(buffered) = self.buffered_data()? {
                buffered.decide_retaining();
            }
        }
        let step = self.execution_mut().execute_task()?;
        if step == ExecutionStep::Finished {
            self.finished = true;
        }
        Ok(step)
    }

    /// Runs the query's tasks until its streaming result is ready (DuckDB's
    /// `PendingQueryResult::ExecuteInternal`): the query finished, or the collector's
    /// buffer is full and its sink blocked. An error in the first rows thus fails the
    /// query before the caller reads any of them.
    fn execute_until_ready(&mut self) -> Result<()> {
        roastedduck_common::stack::grow_to(self.stack, || {
            loop {
                match self.execute_step_here()? {
                    ExecutionStep::Finished | ExecutionStep::ResultReady => return Ok(()),
                    ExecutionStep::NotReady => {}
                    ExecutionStep::NoTasksAvailable => self.execution().wait_for_task(),
                    ExecutionStep::Blocked => self.execution().wait_for_blocked_task(),
                }
            }
        })
    }

    /// The streaming collector's buffer, once the collector's pipeline was initialized.
    fn buffered_data(&mut self) -> Result<Option<Arc<BufferedData>>> {
        if self.buffered.is_none() {
            self.buffered = self
                .execution()
                .with_root_sink_state(PhysicalResultCollector::buffered_data)
                .transpose()?
                .flatten();
        }
        Ok(self.buffered.clone())
    }

    /// One step of filling the buffer (`BufferedData::ExecuteTaskInternal`): ready if the
    /// buffer has a chunk for the client, else the query runs for a step, sinks blocked
    /// on the buffer being let go first.
    fn execute_task_internal(&mut self, interrupted: bool) -> Result<StreamExecutionResult> {
        let buffered = self.buffered_data()?;
        if let Some(buffered) = &buffered {
            if interrupted && matches!(buffered.as_ref(), BufferedData::Simple(_)) {
                // Even with a full buffer, a cancel request is seen right away.
                return Err(interrupted_error());
            }
            buffered.decide_draining();
            if buffered.chunk_ready_before_execution() {
                return Ok(StreamExecutionResult::ChunkReady);
            }
            buffered.unblock_sinks();
        }
        let step = self.execute_step_here()?;
        let buffered = match buffered {
            Some(buffered) => Some(buffered),
            None => self.buffered_data()?,
        };
        if buffered
            .as_ref()
            .is_some_and(|buffered| buffered.chunk_ready_after_execution())
        {
            return Ok(StreamExecutionResult::ChunkReady);
        }
        Ok(match step {
            ExecutionStep::Blocked | ExecutionStep::ResultReady => StreamExecutionResult::Blocked,
            ExecutionStep::NoTasksAvailable => {
                // DuckDB polls again; waiting for a task, a blocked task or a chunk does
                // not burn the thread.
                self.execution().wait_for_task();
                StreamExecutionResult::ChunkNotReady
            }
            ExecutionStep::NotReady => StreamExecutionResult::ChunkNotReady,
            ExecutionStep::Finished => StreamExecutionResult::ExecutionFinished,
        })
    }

    /// One step towards the next chunk (`TryFetch`, then `ExecuteTask`): takes the first one
    /// buffered, however few there are, else runs the query for a step. Runs on the plan's stack.
    fn step_to_chunk(&mut self, interrupted: bool) -> Result<FetchStep> {
        roastedduck_common::stack::grow_to(self.stack, || {
            // A failure comes before the chunks buffered until it.
            let state = self.execution_mut().poll()?;
            if interrupted {
                return Err(interrupted_error());
            }
            if let Some(buffered) = self.buffered_data()? {
                buffered.decide_draining();
                if let Some(unit) = buffered.scan() {
                    return Ok(unit.into());
                }
            }
            if state == ExecutionStep::Finished {
                return Ok(FetchStep::Finished);
            }
            if self.execute_task_internal(interrupted)? == StreamExecutionResult::Blocked {
                self.wait_while_blocked();
            }
            Ok(FetchStep::NotReady)
        })
    }

    fn wait_while_blocked(&self) {
        if let Some(buffered) = &self.buffered {
            buffered.unblock_sinks();
        }
        self.execution().wait_for_blocked_task();
    }

    /// Runs the query until its buffer is full or it finished (`BufferedData::ReplenishBuffer`),
    /// then takes the first chunk (`Scan`). Runs on the plan's stack.
    fn next_chunk(&mut self, interrupted: bool) -> Result<FetchStep> {
        roastedduck_common::stack::grow_to(self.stack, || {
            loop {
                match self.execute_task_internal(interrupted)? {
                    StreamExecutionResult::ChunkReady | StreamExecutionResult::ExecutionFinished => break,
                    StreamExecutionResult::ChunkNotReady => {}
                    StreamExecutionResult::Blocked => self.wait_while_blocked(),
                }
            }
            Ok(self
                .buffered
                .as_ref()
                .and_then(|buffered| buffered.scan())
                .map_or(FetchStep::Finished, FetchStep::from))
        })
    }
}

fn interrupted_error() -> Error {
    Error::new(roastedduck_common::ErrorKind::Interrupt, "Interrupted!")
}

/// What a step of fetching from a stream gives.
#[derive(Debug)]
pub enum FetchStep {
    Chunk(DataChunk),
    /// The next rows of a query submitted with [`Connection::with_result_format`].
    Formatted(FormattedUnit),
    /// The query ran for a step without producing the next chunk.
    NotReady,
    /// The query finished and every chunk was handed out.
    Finished,
}

impl From<ResultUnit> for FetchStep {
    fn from(unit: ResultUnit) -> Self {
        match unit {
            ResultUnit::Chunk(chunk) => Self::Chunk(chunk),
            ResultUnit::Formatted(unit) => Self::Formatted(unit),
        }
    }
}

/// What a step of a pending query reports (DuckDB's `PendingExecutionResult`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingExecutionResult {
    /// The result can be fetched (`RESULT_READY`).
    ResultReady,
    /// The query ran to completion (`EXECUTION_FINISHED`), as a check without working on
    /// it reports.
    ExecutionFinished,
    /// More work remains (`RESULT_NOT_READY`).
    ResultNotReady,
    /// The remaining tasks run on other threads (`NO_TASKS_AVAILABLE`).
    NoTasksAvailable,
    /// Every remaining task is blocked (`BLOCKED`): wait with
    /// [`Connection::wait_for_task`].
    Blocked,
}

/// The progress of a connection's running query (DuckDB's `QueryProgress`): a percentage
/// of -1 when nothing runs or the progress is unknown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QueryProgress {
    pub percentage: f64,
    pub rows_processed: u64,
    pub total_rows_to_process: u64,
}

impl QueryProgress {
    /// No query, or no progress known (`QueryProgress::Initialize`).
    const NONE: Self = Self {
        percentage: -1.0,
        rows_processed: 0,
        total_rows_to_process: 0,
    };
    /// A query that just started with the progress bar enabled (`QueryProgress::Restart`).
    const STARTED: Self = Self {
        percentage: 0.0,
        rows_processed: 0,
        total_rows_to_process: 0,
    };
}

/// What other threads may use of a connection while it runs a query: interrupting it and
/// reading its progress (DuckDB's `ClientContext::Interrupt` and `GetQueryProgress`).
#[derive(Debug)]
pub struct ClientHandle {
    interrupted: Arc<AtomicBool>,
    progress: Mutex<QueryProgress>,
}

impl Default for ClientHandle {
    fn default() -> Self {
        Self {
            interrupted: Arc::default(),
            progress: Mutex::new(QueryProgress::NONE),
        }
    }
}

impl ClientHandle {
    /// A handle whose interrupt flag is `interrupted`, another connection's: an internal
    /// connection is interrupted with the client it runs for (DuckDB 2.0.1's
    /// `ClientContext::IsInterrupted` through `base_context`).
    pub(crate) fn sharing(interrupted: Arc<AtomicBool>) -> Self {
        Self {
            interrupted,
            progress: Mutex::new(QueryProgress::NONE),
        }
    }

    /// Interrupts the running query, which then fails with `INTERRUPT Error: Interrupted!`
    /// (`ClientContext::Interrupt`).
    pub fn interrupt(&self) {
        self.interrupted.store(true, Ordering::Release);
    }

    /// Whether the running query was interrupted (`ClientContext::IsInterrupted`).
    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }

    /// The progress of the running query (`ClientContext::GetQueryProgress`).
    pub fn query_progress(&self) -> QueryProgress {
        *self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn interrupt_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.interrupted)
    }

    fn set_progress(&self, progress: QueryProgress) {
        *self.progress.lock().unwrap_or_else(PoisonError::into_inner) = progress;
    }
}

/// A started query whose result is not fetched yet (DuckDB's `PendingQueryResult`). It
/// holds the connection until execution completes or the caller closes the query.
#[derive(Clone, Debug)]
pub struct PendingQuery {
    /// Stepping can end a statement before the caller asks for its result.
    /// The result must remain accessible after the connection is reused.
    completed: Arc<OnceLock<MaterializedResult>>,
    /// The rows of a kept result in the format they were asked for in; its own then has none.
    formatted: Arc<Mutex<Vec<FormattedUnit>>>,
    id: u64,
    names: Vec<roastedduck_common::ByteString>,
    types: Vec<LogicalType>,
    statement_type: StatementType,
    streams: bool,
    may_write: bool,
    return_type: Option<StatementReturnType>,
}

impl PendingQuery {
    /// Whether the statement still has something to write to a database: always for one that
    /// expands into several, which only running it tells.
    pub fn may_write(&self) -> bool {
        self.may_write
    }


    /// Whether the rows are produced while they are read, unless
    /// [`Connection::retain_pending`] keeps them all.
    pub fn streams(&self) -> bool {
        self.streams
    }

    /// Takes the rows of a kept result that was submitted with [`Connection::with_result_format`].
    pub fn take_formatted(&self) -> Vec<FormattedUnit> {
        std::mem::take(&mut *self.formatted.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// What the statement returns, `None` for one that expands into several until it ran.
    pub fn return_type(&self) -> Option<StatementReturnType> {
        self.return_type
    }

    pub fn names(&self) -> &[roastedduck_common::ByteString] {
        &self.names
    }

    pub fn types(&self) -> &[LogicalType] {
        &self.types
    }

    pub fn statement_type(&self) -> StatementType {
        self.statement_type
    }
}

/// A result whose rows are produced while they are fetched (DuckDB's `StreamQueryResult`).
/// Drain the stream or close its query before reusing the connection.
#[derive(Clone, Debug)]
pub struct StreamQueryResult {
    id: u64,
    names: Vec<roastedduck_common::ByteString>,
    types: Vec<LogicalType>,
    return_type: StatementReturnType,
    statement_type: StatementType,
}

impl StreamQueryResult {
    pub fn names(&self) -> &[roastedduck_common::ByteString] {
        &self.names
    }

    pub fn types(&self) -> &[LogicalType] {
        &self.types
    }

    pub fn return_type(&self) -> StatementReturnType {
        self.return_type
    }

    pub fn statement_type(&self) -> StatementType {
        self.statement_type
    }
}

/// The result of a query (DuckDB's `QueryResult` subclasses).
#[derive(Debug)]
pub enum QueryResult {
    Materialized(MaterializedResult),
    Stream(StreamQueryResult),
}

/// The statement a pending or streaming result belongs to (DuckDB's
/// `ActiveQueryContext`).
#[derive(Debug)]
pub(crate) struct ActiveQuery {
    id: u64,
    query: roastedduck_common::ByteString,
    statement_type: StatementType,
    run: Box<PlanExecution>,
    /// Whether the progress of the query is tracked (`enable_progress_bar`).
    progress_bar: bool,
    /// The bar starts unknown even while the public client reports restarted at0.
    /// Unsupported pipeline updates retain this last known internal progress.
    progress: QueryProgress,
    /// Prints the progress of the running plan, if that is asked for.
    printed: Option<ProgressBar>,
    /// Read-only catalog/transaction view for callbacks. It outlives planning and
    /// is dropped with the active query, including cancellation and stream close.
    pub(super) callback_context: Option<Arc<roastedduck_planner::ClientContext>>,
}

/// "Attempting to execute an unsuccessful or closed pending query result".
fn closed_pending_error() -> Error {
    Error::invalid_input("Attempting to execute an unsuccessful or closed pending query result")
}

/// "Attempting to fetch from an unsuccessful or closed streaming query result".
fn closed_stream_error() -> Error {
    Error::invalid_input("Attempting to fetch from an unsuccessful or closed streaming query result")
}

impl Connection {
    /// The handle other threads use to interrupt this connection's query or read its
    /// progress.
    pub fn client_handle(&self) -> Arc<ClientHandle> {
        Arc::clone(&self.client)
    }

    /// The connection's state as its functions see it (the parts of DuckDB's
    /// `ClientContext` that function callbacks reach), usable from any thread.
    pub fn function_client(&self) -> Arc<roastedduck_function::FunctionClient> {
        Arc::clone(&self.function_client)
    }

    /// Refusing a second statement must leave the first statement's transaction
    /// and interrupt state untouched (`ClientContext::VerifyNoOpenResult`).
    pub fn verify_no_open_result(&self) -> Result<()> {
        if self.active_query.is_some() {
            return Err(Error::new(
                roastedduck_common::ErrorKind::ResourceInUse,
                "connection has an open result; drain or destroy it before starting a new query",
            ));
        }
        Ok(())
    }

    pub(crate) fn initial_cleanup(&mut self) -> Result<()> {
        self.verify_no_open_result()?;
        self.client.set_progress(QueryProgress::NONE);
        // An internal connection's flag is its client's, which only that client clears.
        if !self.shares_interrupt {
            self.client.interrupted.store(false, Ordering::Release);
        }
        Ok(())
    }

    /// Abandons the active query, if one is running: its results are closed and nothing it
    /// ran is committed (DuckDB's `AbortInternal`). A statement that may write is
    /// unfinished: the auto-commit transaction is rolled back and an explicit one
    /// aborted, since no savepoint isolates a statement.
    pub(crate) fn cleanup_active_query(&mut self) {
        let Some(active) = self.active_query.take() else {
            return;
        };
        // Cancel the executor before ending its transaction.
        let may_write = active.run.writes;
        drop(active.run);
        let closed = Err(Error::invalid_input("query result was closed"));
        let _ = self.end_query_internal(&active.query, closed, may_write);
        self.client.set_progress(QueryProgress::NONE);
    }

    /// Starts `statement` of `query` without running its plan (DuckDB's
    /// `ClientContext::PendingQuery`); the result streams if the statement does as `stream`
    /// asks ([`Streaming`]).
    pub fn pending_query(
        &mut self,
        query: impl AsRef<[u8]>,
        statement: SqlStatement,
        stream: Streaming,
    ) -> Result<PendingQuery> {
        let query = query.as_ref();
        self.pending_query_with(query, statement, stream, QueryResultMemoryType::InMemory)
    }

    /// [`Connection::pending_query`] whose result, if materialized, keeps its rows as
    /// `memory_type` says (`QueryParameters::memory_type`).
    pub fn pending_query_with(
        &mut self,
        query: impl AsRef<[u8]>,
        statement: SqlStatement,
        stream: Streaming,
        memory_type: QueryResultMemoryType,
    ) -> Result<PendingQuery> {
        self.pending_query_with_values(query, statement, ParameterValues::default(), stream, memory_type)
    }

    /// [`Connection::pending_query_with`] with `values` for the statement's parameters, which it
    /// binds as constants (`ClientContext::Submit(statement, values, parameters)`).
    pub fn pending_query_with_values(
        &mut self,
        query: impl AsRef<[u8]>,
        statement: SqlStatement,
        values: ParameterValues,
        stream: Streaming,
        memory_type: QueryResultMemoryType,
    ) -> Result<PendingQuery> {
        let mode = RunMode::Pending { stream, memory_type };
        let submitted = self.submit_statement(query.as_ref(), statement, values, mode)?;
        self.activate(submitted)
    }

    /// `ClientContext::SubmitStatement`: a pragma or a multi-statement (a `PIVOT` that reads
    /// its values from the data) is replaced by the statements it stands for, which run as
    /// one query in one transaction.
    pub(super) fn submit_statement(
        &mut self,
        query: &[u8],
        statement: SqlStatement,
        values: ParameterValues,
        mode: RunMode,
    ) -> Result<Submitted> {
        self.initial_cleanup()?;
        if self.is_connected() && !values.is_empty() {
            return Err(self.process_error(super::connect::connected_parameters_error(), query));
        }
        let statement = self
            .route_statement(statement)
            .map_err(|error| self.process_error(error, query))?;
        let written_type = statement.statement_type();
        let expandable = match &statement.kind {
            SqlStatementKind::Pragma(_) | SqlStatementKind::Multi(_) => true,
            // Its deprecation is reported when it is submitted.
            SqlStatementKind::Set(set) => set.from_pragma,
            _ => false,
        };
        if !expandable {
            let mut statement = statement;
            self.verify_statement(&mut statement, true)?;
            self.begin_query(query, &statement)?;
            let started = self.in_query_scope(|connection| {
                connection.begin_query_logging(query)?;
                connection.start_statement(statement, &values, mode)
            });
            return Ok(Submitted {
                query: query.into(),
                statement_type: written_type,
                started,
            });
        }
        let has_parameters = !statement.named_param_map.is_empty() || !values.is_empty();
        let mut statements = self
            .expand_statement(statement)
            .map_err(|error| self.process_error(error, query))?;
        if statements.len() > 1 && has_parameters {
            let error = Error::invalid_input(super::prepared_statement::EXPANDING_PARAMETERS_ERROR);
            self.apply_invalidation_policy(&error);
            return Err(self.process_error(error, query));
        }
        let single = statements.len() == 1;
        for statement in &mut statements {
            self.verify_statement(statement, single)?;
        }
        let Some(first) = statements.first() else {
            return Ok(Submitted {
                query: query.into(),
                statement_type: written_type,
                started: Ok(StatementRun::Done(
                    MaterializedResult::default().with_return_type(StatementReturnType::Nothing),
                )),
            });
        };
        let statement_type = if single { first.statement_type() } else { written_type };
        let first_query = first.query.clone();
        self.begin_query(&first_query, first)?;
        let steps = ExpansionSteps {
            expands: !single,
            statements: statements.into_iter(),
            values,
            mode,
        };
        let mut query = query.into();
        let started = self.in_query_scope(|connection| {
            connection.begin_query_logging(&first_query)?;
            connection.start_expansion(steps, true, &mut query)
        });
        Ok(Submitted {
            query,
            statement_type,
            started,
        })
    }

    /// Makes a started statement the active query and returns its pending result; a
    /// statement that failed or completed when it started ends right away.
    pub(crate) fn activate(&mut self, submitted: Submitted) -> Result<PendingQuery> {
        let Submitted {
            query,
            statement_type,
            started,
        } = submitted;
        self.next_query_id += 1;
        let completed = Arc::new(OnceLock::new());
        let mut streams = false;
        let mut may_write = false;
        let mut return_type = None;
        let (names, types) = match started {
            Ok(StatementRun::Executing(run)) => {
                let schema = (run.names.clone(), run.types.clone());
                streams = run.streaming;
                may_write = run.writes || run.following.expands;
                if !run.following.expands {
                    return_type = Some(run.return_type);
                }
                let progress_bar = self.settings.enable_progress_bar();
                if progress_bar {
                    self.client.set_progress(QueryProgress::STARTED);
                }
                let transaction = self.transactions.current();
                self.active_query = Some(ActiveQuery {
                    id: self.next_query_id,
                    query,
                    statement_type,
                    run,
                    progress_bar,
                    progress: QueryProgress::NONE,
                    printed: self.printed_progress(),
                    callback_context: Some(self.client_context(transaction)),
                });
                schema
            }
            Ok(StatementRun::Done(result)) => {
                let result = self.end_query(&query, Ok(result.with_statement_type(statement_type)))?;
                let schema = (result.names().to_vec(), result.types().to_vec());
                return_type = Some(result.return_type());
                let _ = completed.set(result);
                schema
            }
            Err(error) => return self.end_query(&query, Err(error)).map(|_| unreachable!()),
        };
        Ok(PendingQuery {
            completed,
            formatted: Arc::default(),
            id: self.next_query_id,
            names,
            types,
            statement_type,
            streams,
            may_write,
            return_type,
        })
    }

    /// The active query with id `id`, if it is still open.
    fn active(&mut self, id: u64) -> Option<&mut ActiveQuery> {
        self.active_query.as_mut().filter(|active| active.id == id)
    }

    /// Ends the active query with the failure `error`: the executor is cancelled and the
    /// query ends in its transaction. Returns the error as the client sees it.
    fn fail_active_query(&mut self, error: Error) -> Error {
        let Some(active) = self.active_query.take() else {
            return error;
        };
        drop(active.run);
        let error = match self.end_query(&active.query, Err(error)) {
            Ok(_) => Error::internal("a failed query ended successfully"),
            Err(error) => error,
        };
        self.client.set_progress(QueryProgress::NONE);
        error
    }

    /// Starts the next step that has a physical plan, running the catalog statements before
    /// it. A step can depend on the objects the earlier ones created.
    fn start_expansion(
        &mut self,
        mut steps: ExpansionSteps,
        first: bool,
        query: &mut ByteString,
    ) -> Result<StatementRun> {
        let mut first = first;
        let mut last = MaterializedResult::default().with_return_type(StatementReturnType::Nothing);
        while let Some(statement) = steps.statements.next() {
            if self.client.is_interrupted() {
                return Err(Error::new(
                    roastedduck_common::ErrorKind::Interrupt,
                    "Interrupted!",
                ));
            }
            let step_query = statement.query.clone();
            if !first {
                self.begin_expansion_step(&statement)?;
                query.clone_from(&step_query);
            }
            first = false;
            let mode = match steps.mode {
                // A statement that expands into several is no SELECT, so it does not stream
                // ([`Streaming::streams`]).
                RunMode::Pending { memory_type, .. } if steps.expands => RunMode::Pending {
                    stream: Streaming::Off,
                    memory_type,
                },
                mode => mode,
            };
            // The step's own metrics are active while it starts.
            let started = self.in_query_scope(|connection| connection.start_statement(statement, &steps.values, mode))?;
            *query = step_query;
            let return_type = match &started {
                StatementRun::Done(result) => result.return_type(),
                StatementRun::Executing(run) => run.return_type,
            };
            if return_type == StatementReturnType::QueryResult && !steps.is_empty() {
                return Err(Error::not_implemented(
                    "A statement that expands into a row-returning statement followed by others cannot be served \
                     as one result",
                ));
            }
            match started {
                StatementRun::Done(result) => {
                    // A catalog operation the connection ran itself may have modified state.
                    self.expansion_wrote |= steps.expands;
                    last = result;
                }
                StatementRun::Executing(mut run) => {
                    self.expansion_wrote |= steps.expands && run.writes;
                    // Abandoning the statement leaves the steps after this one unapplied.
                    run.writes |= self.expansion_wrote || !steps.is_empty();
                    run.following = steps;
                    return Ok(StatementRun::Executing(run));
                }
            }
        }
        Ok(StatementRun::Done(steps.result(last)))
    }

    /// Runs the plan to its end, as the last step of its statement if it is one.
    fn finish_last_step(&mut self, mut run: PlanExecution) -> Result<MaterializedResult> {
        let steps = std::mem::take(&mut run.following);
        self.finish_execution(run).map(|result| steps.result(result))
    }

    /// Finishes the running step and starts the next one, within the same result handle. A
    /// step never drives a second physical plan to completion while the caller is stepping
    /// the first one.
    fn advance_expansion(&mut self, pending: &PendingQuery) -> Result<PendingExecutionResult> {
        let mut active = self.active_query.take().ok_or_else(closed_pending_error)?;
        let mut run = *active.run;
        let steps = std::mem::take(&mut run.following);
        let next = self
            .in_query_scope(|connection| connection.finish_execution(run))
            .and_then(|_| self.start_expansion(steps, false, &mut active.query));
        let outcome = match next {
            Ok(StatementRun::Executing(run)) => {
                active.run = run;
                active.printed = self.printed_progress();
                let transaction = self.transactions.current();
                active.callback_context = Some(self.client_context(transaction));
                self.active_query = Some(active);
                return Ok(PendingExecutionResult::ResultNotReady);
            }
            Ok(StatementRun::Done(result)) => Ok(result),
            Err(error) => Err(error),
        };
        self.client.set_progress(QueryProgress::NONE);
        let result = self
            .end_query(&active.query, outcome)?
            .with_statement_type(active.statement_type);
        let _ = pending.completed.set(result);
        Ok(PendingExecutionResult::ResultReady)
    }

    /// Works on the pending query for a while (DuckDB's `PendingQueryResult::ExecuteTask`).
    pub fn execute_task(&mut self, pending: &PendingQuery) -> Result<PendingExecutionResult> {
        self.step_pending(pending, false)
    }

    fn step_pending(&mut self, pending: &PendingQuery, poll: bool) -> Result<PendingExecutionResult> {
        if pending.completed.get().is_some() {
            return Ok(PendingExecutionResult::ExecutionFinished);
        }
        let scope = self.query_scope();
        let active = self.active(pending.id).ok_or_else(closed_pending_error)?;
        let progress_bar = active.progress_bar;
        let has_next = !active.run.following.is_empty();
        let step = if poll {
            active.run.execution_mut().poll()
        } else {
            active.run.execute_step().and_then(|step| {
                self.apply_checkpoint_requests()?;
                Ok(step)
            })
        };
        drop(scope);
        let step = step.map_err(|error| self.fail_active_query(error))?;
        if progress_bar {
            self.update_progress(matches!(
                step,
                ExecutionStep::Finished | ExecutionStep::ResultReady
            ))
            .map_err(|error| self.fail_active_query(error))?;
        }
        match step {
            ExecutionStep::Finished if has_next => self.advance_expansion(pending),
            // Poll observes completion but does not collect the result or commit.
            ExecutionStep::Finished if poll => Ok(PendingExecutionResult::ExecutionFinished),
            ExecutionStep::Finished => {
                self.finish_stepped(pending)?;
                Ok(PendingExecutionResult::ResultReady)
            }
            ExecutionStep::ResultReady => Ok(PendingExecutionResult::ResultReady),
            ExecutionStep::NotReady => Ok(PendingExecutionResult::ResultNotReady),
            ExecutionStep::NoTasksAvailable => Ok(PendingExecutionResult::NoTasksAvailable),
            ExecutionStep::Blocked => Ok(PendingExecutionResult::Blocked),
        }
    }

    /// Keeps the whole result of a pending query whose client has not read any of it
    /// (`QueryResult::Materialize`): a query that would stream runs to its end without
    /// waiting for the client. The caller steps it there with [`Connection::execute_task`]
    /// and takes the result with [`Connection::execute_pending`].
    pub fn retain_pending(&mut self, pending: &PendingQuery) -> Result<()> {
        let Some(active) = self.active(pending.id) else {
            return Ok(());
        };
        if !active.run.streaming {
            return Ok(());
        }
        active.run.retained = true;
        let buffered = active.run.buffered_data().map_err(|error| self.fail_active_query(error))?;
        if let Some(buffered) = buffered {
            buffered.decide_retaining();
        }
        Ok(())
    }

    /// `QueryResult::EndFinishedInternal`. A streaming producer normally parks
    /// on its first row. An empty stream can finish without a single fetch.
    fn finish_stepped(&mut self, pending: &PendingQuery) -> Result<()> {
        let active = self.active(pending.id).ok_or_else(closed_pending_error)?;
        if active.run.streaming && !active.run.retained {
            let buffer = active
                .run
                .buffered_data()
                .map_err(|e| self.fail_active_query(e))?;
            if buffer.is_some_and(|data| !data.is_empty()) {
                return Ok(());
            }
        }
        let active = self.active_query.take().ok_or_else(closed_pending_error)?;
        let run = *active.run;
        let outcome = self.in_query_scope(|connection| {
            if run.streaming {
                let (mut chunks, mut formatted) = (Vec::new(), Vec::new());
                while let Some(unit) = run.buffered.as_ref().and_then(|buffer| buffer.scan()) {
                    match unit {
                        ResultUnit::Chunk(chunk) => chunks.push(chunk),
                        ResultUnit::Formatted(unit) => formatted.push(unit),
                    }
                }
                *pending.formatted.lock().unwrap_or_else(PoisonError::into_inner) = formatted;
                let result = MaterializedResult::new(run.names.clone(), run.types.clone(), chunks)
                    .with_return_type(run.return_type);
                connection.finish_stream(run).map(|_| result)
            } else {
                connection.finish_last_step(run)
            }
        });
        self.client.set_progress(QueryProgress::NONE);
        let result = self
            .end_query(&active.query, outcome)?
            .with_statement_type(active.statement_type);
        let _ = pending.completed.set(result);
        Ok(())
    }

    /// Waits for a task of the pending query to be rescheduled after
    /// [`PendingExecutionResult::Blocked`] (`PendingQueryResult::WaitForTask`).
    pub fn wait_for_task(&mut self, pending: &PendingQuery) -> Result<()> {
        let active = self.active(pending.id).ok_or_else(closed_pending_error)?;
        active.run.execution().wait_for_blocked_task();
        Ok(())
    }

    /// Whether the active query's execution finished, completing or failing; `false`
    /// without an active query (`ClientContext::ExecutionIsFinished`).
    pub fn execution_is_finished(&self) -> bool {
        self.active_query
            .as_ref()
            .is_some_and(|active| active.run.following.is_empty()
                && (active.run.finished || active.run.execution().execution_is_finished()))
    }

    /// Observe worker progress without taking a task or committing the statement.
    pub fn check_pending(&mut self, pending: &PendingQuery) -> Result<PendingExecutionResult> {
        self.step_pending(pending, true)
    }

    /// Submits a query whose rows, if it streams, are made in `format` by the threads that run it.
    pub fn with_result_format<T>(
        &mut self,
        format: Option<Arc<dyn ResultFormat>>,
        submit: impl FnOnce(&mut Self) -> T,
    ) -> T {
        self.result_format = format;
        let submitted = submit(self);
        self.result_format = None;
        submitted
    }

    /// Return a stream as soon as its schema is known, as in DuckDB 2.0's
    /// `Connection::Submit`. The first fetch drives execution. A statement
    /// that cannot stream still runs to completion before the caller sees it.
    pub fn submit_pending(&mut self, pending: &PendingQuery) -> Result<QueryResult> {
        self.start_pending_result(pending, false)
    }

    /// Runs the pending query to completion and returns its result (DuckDB's
    /// `PendingQueryResult::Execute`): materialized, or a [`StreamQueryResult`] if the query
    /// streams its result.
    pub fn execute_pending(&mut self, pending: &PendingQuery) -> Result<QueryResult> {
        self.start_pending_result(pending, true)
    }

    fn start_pending_result(&mut self, pending: &PendingQuery, prefetch: bool) -> Result<QueryResult> {
        // The steps before the last one only run.
        while self
            .active(pending.id)
            .is_some_and(|active| !active.run.following.is_empty())
        {
            self.advance_expansion(pending)?;
        }
        if let Some(result) = pending.completed.get() {
            return Ok(QueryResult::Materialized(result.clone()));
        }
        let streaming = self
            .active(pending.id)
            .ok_or_else(closed_pending_error)?
            .run
            .streaming;
        if streaming {
            if prefetch {
                let scope = self.query_scope();
                let active = self.active(pending.id).ok_or_else(closed_pending_error)?;
                let filled = active.run.execute_until_ready();
                drop(scope);
                if let Err(error) = filled {
                    return Err(self.fail_active_query(error));
                }
            }
            let active = self.active(pending.id).ok_or_else(closed_pending_error)?;
            let run = &active.run;
            return Ok(QueryResult::Stream(StreamQueryResult {
                id: pending.id,
                names: run.names.clone(),
                types: run.types.clone(),
                return_type: run.return_type,
                statement_type: active.statement_type,
            }));
        }
        let Some(active) = self.active_query.take() else {
            return Err(closed_pending_error());
        };
        let run = active.run;
        let outcome = self.in_query_scope(|connection| connection.finish_last_step(*run));
        self.client.set_progress(QueryProgress::NONE);
        self.end_query(&active.query, outcome)
            .map(|result| QueryResult::Materialized(result.with_statement_type(active.statement_type)))
    }

    /// Whether the pending query still holds the connection.
    pub fn pending_is_open(&self, pending: &PendingQuery) -> bool {
        self.active_query
            .as_ref()
            .is_some_and(|active| active.id == pending.id)
    }

    /// Whether this stream is still the connection's open result.
    pub fn stream_is_open(&self, stream: &StreamQueryResult) -> bool {
        self.active_query
            .as_ref()
            .is_some_and(|active| active.id == stream.id)
    }

    /// The next chunk of a streaming result, `None` once it is exhausted (DuckDB's
    /// `StreamQueryResult::Fetch`). The query ends when its last chunk was fetched.
    pub fn fetch(&mut self, stream: &StreamQueryResult) -> Result<Option<DataChunk>> {
        match self.fetch_with(stream, PlanExecution::next_chunk)? {
            FetchStep::Chunk(chunk) => Ok(Some(chunk)),
            FetchStep::NotReady | FetchStep::Finished => Ok(None),
            FetchStep::Formatted(_) => Err(Error::internal("Chunks fetched from a result in another format")),
        }
    }

    /// As [`Self::fetch`], but returns after a step of the query, so that the client can look
    /// for a cancel request of its own between two steps.
    pub fn fetch_step(&mut self, stream: &StreamQueryResult) -> Result<FetchStep> {
        self.fetch_with(stream, PlanExecution::step_to_chunk)
    }

    fn fetch_with(
        &mut self,
        stream: &StreamQueryResult,
        fetch: impl FnOnce(&mut PlanExecution, bool) -> Result<FetchStep>,
    ) -> Result<FetchStep> {
        let interrupted = self.client.is_interrupted();
        let scope = self.query_scope();
        let active = self.active(stream.id).ok_or_else(closed_stream_error)?;
        let fetched = fetch(&mut active.run, interrupted);
        let shown = if active.progress_bar && matches!(fetched, Ok(FetchStep::Chunk(_) | FetchStep::Formatted(_))) {
            self.update_progress(true)
        } else {
            Ok(())
        };
        drop(scope);
        shown.map_err(|error| self.fail_active_query(error))?;
        match fetched {
            Ok(FetchStep::Finished) => {
                // The stream is exhausted: the query ends (`StreamQueryResult::FetchInternal`).
                if let Some(active) = self.active_query.take() {
                    let run = active.run;
                    let outcome = self.in_query_scope(|connection| connection.finish_stream(*run));
                    self.client.set_progress(QueryProgress::NONE);
                    self.end_query(&active.query, outcome)?;
                }
                Ok(FetchStep::Finished)
            }
            Ok(step) => Ok(step),
            Err(error) => Err(self.fail_active_query(error)),
        }
    }

    /// Fetches the remaining rows of a streaming result into a materialized one
    /// (`StreamQueryResult::Materialize`).
    pub fn materialize(&mut self, stream: &StreamQueryResult) -> Result<MaterializedResult> {
        let mut chunks = Vec::new();
        while let Some(chunk) = self.fetch(stream)? {
            chunks.push(chunk);
        }
        Ok(
            MaterializedResult::new(stream.names.clone(), stream.types.clone(), chunks)
                .with_return_type(stream.return_type)
                .with_statement_type(stream.statement_type),
        )
    }

    /// Closes a pending or streaming result: if its query is still the active one, it
    /// ends (`PendingQueryResult::Close`, `StreamQueryResult::Close`).
    pub fn close_query(&mut self, id: QueryId) {
        if self.active_query.as_ref().is_some_and(|active| active.id == id.0) {
            self.cleanup_active_query();
        }
    }

    /// Updates the progress of the active query after a step (`ProgressBar::Update`).
    fn update_progress(&mut self, observable: bool) -> Result<()> {
        let Some(active) = &mut self.active_query else {
            return Ok(());
        };
        let run = &active.run;
        if run.finished && !run.streaming {
            self.client.set_progress(QueryProgress::NONE);
            return match &mut active.printed {
                Some(printed) => printed.update(100.0, true),
                None => Ok(()),
            };
        }
        if let Some(progress) = run.execution().progress() {
            active.progress.rows_processed = progress.done as u64;
            active.progress.total_rows_to_process = progress.total as u64;
            let percentage = progress.percentage();
            if percentage > active.progress.percentage {
                active.progress.percentage = percentage;
            }
        }
        // Observable results have at least zero progress, including a
        // stream whose source had no progress callback.
        if observable {
            active.progress.percentage = active.progress.percentage.max(0.0);
        }
        self.client.set_progress(active.progress);
        match &mut active.printed {
            Some(printed) => printed.update(active.progress.percentage, observable),
            None => Ok(()),
        }
    }

    fn printed_progress(&self) -> Option<ProgressBar> {
        if !self.settings.enable_progress_bar() {
            return None;
        }
        let show_after = self.settings.progress_bar_wait()?;
        Some(ProgressBar::start(&self.progress_bar_displays, show_after))
    }
}

/// Identifies the query a pending or streaming result belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueryId(u64);

impl PendingQuery {
    pub fn id(&self) -> QueryId {
        QueryId(self.id)
    }
}

impl StreamQueryResult {
    pub fn id(&self) -> QueryId {
        QueryId(self.id)
    }
}
