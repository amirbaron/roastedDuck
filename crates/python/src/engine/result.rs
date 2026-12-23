//! A submitted statement and its rows.
//!
//! The first consumer settles how the rows are kept: a fetch opens a stream, retaining and
//! taking keep every row. Every call that drives the query claims the connection and may wait for
//! running tasks, so callers must not hold the GIL.

use super::connection::{Claim, InterruptCheck, Session, repeat};
use super::sources::SourceRegistry;
use crate::arrow::format::{self, ArrowFormat, BatchWriter};
use crate::error::{Failure, Result, invalid_input};
use crate::gil;
use roastedduck::{
    Connection, DataChunk, FetchStep, FormattedUnit, LogicalType, MaterializedResult, PendingExecutionResult,
    PendingQuery, QueryResult, ResultFormat, ResultUnit, StatementReturnType, StreamQueryResult, UnitWriter,
};
use roastedduck_arrow::ClientProperties;
use roastedduck_arrow::ffi::{ArrowArrayWrapper, ArrowSchemaWrapper};
use roastedduck_common::{ByteString, Error, ErrorKind};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicPtr, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::time::{Duration, Instant};

/// The unit a result is read in, fixed when the statement is submitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Chunks,
    /// Arrow arrays of at most this many rows.
    Arrow(usize),
}

impl Format {
    pub fn arrow(batch_size: u64) -> Result<Self> {
        if batch_size == 0 {
            return Err(invalid_input("The Arrow batch size must be larger than 0"));
        }
        Ok(Self::Arrow(usize::try_from(batch_size).unwrap_or(usize::MAX)))
    }

    /// What the threads of the query make of its rows.
    pub(super) fn of_units(self, properties: &ClientProperties) -> Option<Arc<dyn ResultFormat>> {
        match self {
            Self::Chunks => None,
            Self::Arrow(batch_size) => Some(Arc::new(ArrowFormat {
                batch_size,
                properties: properties.clone(),
            })),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum State {
    Pending,
    Streaming,
    Retained,
    Drained,
    Closed,
}

/// The columns of a result and what its statement returns.
#[derive(Clone, Debug)]
pub struct Metadata {
    pub names: Vec<ByteString>,
    pub types: Vec<LogicalType>,
    pub return_type: StatementReturnType,
}

/// What a result reads from: guarded so that another thread can close it during a fetch.
#[derive(Default)]
struct Source {
    /// The connection of a query that can still run, which keeps the connection open.
    session: Option<Arc<Session>>,
    pending: Option<PendingQuery>,
    stream: Option<StreamQueryResult>,
    /// The rows of a retained result, and how many of its chunks were fetched.
    rows: Option<MaterializedResult>,
    fetched: usize,
    /// The rows of a retained result that the query made in the client's format.
    formatted: VecDeque<FormattedUnit>,
    /// Makes Arrow arrays of rows that the query gave as chunks.
    writer: Option<BatchWriter>,
}

pub struct StatementResult {
    state: AtomicU8,
    source: Mutex<Source>,
    failure: OnceLock<Failure>,
    metadata: OnceLock<Metadata>,
    format: Format,
    completes_before_returning: bool,
    may_write: bool,
    client_properties: ClientProperties,
    /// Weak: a result never keeps a connection open once its rows are in the client.
    session: Weak<Session>,
    /// The database's, which tells two databases apart.
    registry: Arc<SourceRegistry>,
}

type LiveResults = Mutex<HashMap<usize, Weak<StatementResult>>>;

/// The results that exist. Never freed: results are still dropped while the process exits.
static LIVE: AtomicPtr<LiveResults> = AtomicPtr::new(std::ptr::null_mut());

fn live() -> &'static LiveResults {
    let mut current = LIVE.load(Ordering::Acquire);
    if current.is_null() {
        let fresh = Box::into_raw(Box::default());
        match LIVE.compare_exchange(current, fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => current = fresh,
            Err(first) => {
                // SAFETY: made above and never shared.
                drop(unsafe { Box::from_raw(fresh) });
                current = first;
            }
        }
    }
    // SAFETY: a leaked box.
    unsafe { &*current }
}

/// Forgets the results of the parent process, whose lock a thread the child does not have may hold.
pub fn after_fork_in_child() {
    LIVE.store(Box::into_raw(Box::default()), Ordering::Release);
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn live_results() -> Vec<Arc<StatementResult>> {
    lock(live()).values().filter_map(Weak::upgrade).collect()
}

fn closed() -> Failure {
    Failure::Engine(Error::invalid_input(
        "Attempting to fetch from an unsuccessful or closed streaming query result",
    ))
}

impl StatementResult {
    pub(super) fn new(
        session: &Arc<Session>,
        client_properties: ClientProperties,
        pending: PendingQuery,
        format: Format,
    ) -> Arc<Self> {
        let metadata = OnceLock::new();
        if let Some(return_type) = pending.return_type() {
            let _ = metadata.set(Metadata {
                names: pending.names().to_vec(),
                types: pending.types().to_vec(),
                return_type,
            });
        }
        let result = Arc::new(Self {
            state: AtomicU8::new(State::Pending as u8),
            failure: OnceLock::new(),
            metadata,
            format,
            completes_before_returning: !pending.streams(),
            may_write: pending.may_write(),
            client_properties,
            session: Arc::downgrade(session),
            registry: Arc::clone(session.registry()),
            source: Mutex::new(Source {
                session: Some(Arc::clone(session)),
                pending: Some(pending),
                ..Source::default()
            }),
        });
        lock(live()).insert(Arc::as_ptr(&result).addr(), Arc::downgrade(&result));
        result
    }

    fn state(&self) -> State {
        match self.state.load(Ordering::SeqCst) {
            0 => State::Pending,
            1 => State::Streaming,
            2 => State::Retained,
            3 => State::Drained,
            _ => State::Closed,
        }
    }

    fn set_state(&self, state: State) {
        self.state.store(state as u8, Ordering::SeqCst);
    }

    fn source(&self) -> MutexGuard<'_, Source> {
        lock(&self.source)
    }

    /// `None` for a statement that expands into several until it completed.
    pub fn metadata_if_available(&self) -> Option<&Metadata> {
        self.metadata.get()
    }

    pub fn metadata(&self) -> Result<&Metadata> {
        self.check_failed()?;
        self.metadata.get().ok_or_else(|| {
            Failure::Engine(Error::internal(
                "The metadata of a result was read before the statement that produces it was bound",
            ))
        })
    }

    pub fn client_properties(&self) -> &ClientProperties {
        &self.client_properties
    }

    pub fn format(&self) -> Format {
        self.format
    }

    pub fn is_retained(&self) -> bool {
        self.state() == State::Retained
    }

    /// Only a SELECT that returns rows streams; any other statement runs to its end before its
    /// result is returned.
    pub fn completes_before_returning(&self) -> bool {
        self.completes_before_returning
    }

    /// Whether the statement may change a database, `nextval` included, and still has work left
    /// to run. Waits for the connection's current task.
    pub fn has_writes_to_run(&self) -> bool {
        self.may_write && self.is_running()
    }

    /// The connection the query ran on, unless it was closed.
    pub fn session(&self) -> Result<Arc<Session>> {
        self.session.upgrade().ok_or_else(|| {
            Failure::Engine(Error::new(
                ErrorKind::Connection,
                "Connection has already been closed",
            ))
        })
    }

    /// Whether the query still runs on the connection with rows left to produce.
    pub(super) fn holds(&self, connection: &Connection) -> bool {
        matches!(self.state(), State::Pending | State::Streaming)
            && self
                .source()
                .pending
                .as_ref()
                .is_some_and(|pending| connection.pending_is_open(pending))
    }

    /// Whether the query still runs on its connection. Waits for the connection's current task.
    pub fn is_running(&self) -> bool {
        let session = self.source().session.clone();
        session.is_some_and(|session| self.holds(&session.lock()))
    }

    /// Reports the failure that ended the result instead of reading as empty.
    pub fn check_failed(&self) -> Result<()> {
        self.failure.get().map_or(Ok(()), |failure| Err(repeat(failure)))
    }

    /// The connection's claim while the query can still run engine work. Rows already in the
    /// client need none, so that they can be fetched anywhere.
    fn claim_while_running(&self) -> Result<Option<Claim>> {
        if !matches!(self.state(), State::Pending | State::Streaming) {
            return Ok(None);
        }
        Ok(Some(self.session()?.claim()?))
    }

    /// The query of a result that can still run.
    fn query(&self) -> Result<(Arc<Session>, PendingQuery)> {
        let source = self.source();
        match (&source.session, &source.pending) {
            (Some(session), Some(pending)) => Ok((Arc::clone(session), pending.clone())),
            _ => Err(closed()),
        }
    }

    /// Runs tasks until the query ends (true) or, when asked, until it waits for its rows to be
    /// read (false).
    fn drive(&self, check: InterruptCheck<'_>, stop_when_ready: bool) -> Result<bool> {
        let (session, pending) = self.query()?;
        loop {
            {
                let mut connection = session.lock();
                match connection.execute_task(&pending)? {
                    PendingExecutionResult::ExecutionFinished => return Ok(true),
                    PendingExecutionResult::ResultReady => {
                        if !connection.pending_is_open(&pending) {
                            return Ok(true);
                        }
                        if stop_when_ready {
                            return Ok(false);
                        }
                        connection.wait_for_task(&pending)?;
                    }
                    PendingExecutionResult::ResultNotReady => {}
                    PendingExecutionResult::NoTasksAvailable | PendingExecutionResult::Blocked => {
                        connection.wait_for_task(&pending)?;
                    }
                }
            }
            check()?;
        }
    }

    /// Keeps every row: runs the query to its end unless it already ended. A failure ends it.
    pub fn retain(&self, check: InterruptCheck<'_>) -> Result<()> {
        let _claim = self.claim_while_running()?;
        self.retain_claimed(check)
    }

    pub fn retain_claimed(&self, check: InterruptCheck<'_>) -> Result<()> {
        if self.state() != State::Pending {
            return Ok(());
        }
        self.closing_on_failure(|| {
            let (session, pending) = self.query()?;
            session.lock().retain_pending(&pending)?;
            self.drive(check, false)?;
            let QueryResult::Materialized(rows) = session.lock().execute_pending(&pending)? else {
                return Err(Failure::Engine(Error::internal(
                    "A retained result still streams",
                )));
            };
            let _ = self.metadata.set(Metadata {
                names: rows.names().to_vec(),
                types: rows.types().to_vec(),
                return_type: rows.return_type(),
            });
            let ended = std::mem::replace(
                &mut *self.source(),
                Source {
                    rows: Some(rows),
                    formatted: pending.take_formatted().into(),
                    ..Source::default()
                },
            );
            drop(ended);
            self.set_state(State::Retained);
            Ok(())
        })
    }

    /// Runs the statement until its first rows are ready or it ends, without deciding how they
    /// are read. A failure ends the query.
    pub fn settle(&self, check: InterruptCheck<'_>) -> Result<()> {
        let _claim = self.claim_while_running()?;
        self.settle_claimed(check)
    }

    pub fn settle_claimed(&self, check: InterruptCheck<'_>) -> Result<()> {
        if self.state() != State::Pending {
            return Ok(());
        }
        if self.completes_before_returning {
            return self.retain_claimed(check);
        }
        if self.closing_on_failure(|| self.drive(check, true))? {
            // A query without rows ends undecided.
            return self.retain_claimed(check);
        }
        Ok(())
    }

    /// The number of rows, all of them kept.
    pub fn row_count(&self, check: InterruptCheck<'_>) -> Result<usize> {
        self.check_failed()?;
        self.retain(check)?;
        self.source()
            .rows
            .as_ref()
            .map(MaterializedResult::row_count)
            .ok_or_else(|| {
                Failure::Engine(Error::internal(
                    "The rows of a result that is not retained were counted",
                ))
            })
    }

    /// Reads the next unit under the connection's claim, opening a stream unless the result is
    /// retained.
    fn fetch<T>(
        &self,
        check: InterruptCheck<'_>,
        next: impl FnOnce() -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.check_failed()?;
        let _claim = self.claim_while_running()?;
        if self.state() == State::Pending {
            if self.completes_before_returning {
                self.retain_claimed(check)?;
            } else {
                self.set_state(State::Streaming);
            }
        }
        next()
    }

    /// The next chunk, or None at the end.
    pub fn fetch_chunk(&self, check: InterruptCheck<'_>) -> Result<Option<DataChunk>> {
        self.fetch(check, || self.next_chunk(check))
    }

    /// The next Arrow array, or None at the end.
    pub fn fetch_array(&self, check: InterruptCheck<'_>) -> Result<Option<ArrowArrayWrapper>> {
        self.fetch(check, || self.next_array(check))
    }

    fn next_chunk(&self, check: InterruptCheck<'_>) -> Result<Option<DataChunk>> {
        match self.next_unit(check)? {
            Some(ResultUnit::Chunk(chunk)) => Ok(Some(chunk)),
            Some(ResultUnit::Formatted(_)) => Err(Failure::Engine(Error::internal(
                "Rows fetched from a result submitted in the Arrow format",
            ))),
            None => Ok(None),
        }
    }

    fn next_unit(&self, check: InterruptCheck<'_>) -> Result<Option<ResultUnit>> {
        match self.state() {
            State::Streaming => self.next_streamed(check),
            State::Retained => {
                let mut source = self.source();
                if let Some(unit) = source.formatted.pop_front() {
                    return Ok(Some(ResultUnit::Formatted(unit)));
                }
                let index = source.fetched;
                match &source.rows {
                    Some(rows) if index < rows.chunk_count() => {
                        let chunk = rows.chunk(index)?.into_owned();
                        source.fetched += 1;
                        Ok(Some(ResultUnit::Chunk(chunk)))
                    }
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    fn next_streamed(&self, check: InterruptCheck<'_>) -> Result<Option<ResultUnit>> {
        let (session, pending) = self.query()?;
        loop {
            let step = {
                let mut connection = session.lock();
                let known = self.source().stream.clone();
                let stream = match known {
                    Some(stream) => stream,
                    None => self.open_stream(&mut connection, &pending)?,
                };
                connection.fetch_step(&stream)?
            };
            match step {
                FetchStep::Chunk(chunk) => return Ok(Some(ResultUnit::Chunk(chunk))),
                FetchStep::Formatted(unit) => return Ok(Some(ResultUnit::Formatted(unit))),
                FetchStep::Finished => {
                    self.end_stream();
                    return Ok(None);
                }
                FetchStep::NotReady => check()?,
            }
        }
    }

    fn open_stream(&self, connection: &mut Connection, pending: &PendingQuery) -> Result<StreamQueryResult> {
        match connection.submit_pending(pending)? {
            QueryResult::Stream(stream) => {
                self.source().stream = Some(stream.clone());
                Ok(stream)
            }
            QueryResult::Materialized(_) => Err(closed()),
        }
    }

    fn end_stream(&self) {
        let ended = std::mem::take(&mut *self.source());
        self.set_state(State::Drained);
        drop(ended);
    }

    fn next_array(&self, check: InterruptCheck<'_>) -> Result<Option<ArrowArrayWrapper>> {
        let Format::Arrow(batch_size) = self.format else {
            return Err(Failure::Engine(Error::internal(
                "Arrow arrays of a result in chunks",
            )));
        };
        // The query gives arrays unless its rows are not those of a stream, as for a statement
        // that writes.
        let mut writer = match self.source().writer.take() {
            Some(writer) => writer,
            None => BatchWriter::new(
                self.metadata()?.types.clone(),
                batch_size,
                self.client_properties.clone(),
            ),
        };
        let unit = loop {
            if let Some(unit) = writer.next_complete() {
                break Some(unit);
            }
            match self.next_unit(check)? {
                Some(ResultUnit::Chunk(chunk)) => writer.append(&chunk)?,
                Some(ResultUnit::Formatted(unit)) => break Some(unit),
                None => break writer.flush()?,
            }
        };
        self.source().writer = Some(writer);
        Ok(unit.map(format::array).transpose()?)
    }

    /// Every remaining row; the result is empty afterwards.
    pub fn take_chunks(&self, check: InterruptCheck<'_>) -> Result<Vec<DataChunk>> {
        self.check_failed()?;
        let _claim = self.claim_while_running()?;
        self.retain_claimed(check)?;
        if self.state() == State::Retained {
            let source = std::mem::take(&mut *self.source());
            self.set_state(State::Drained);
            let Some(rows) = source.rows else {
                return Ok(Vec::new());
            };
            let mut chunks = rows.collect_chunks()?;
            chunks.drain(..source.fetched);
            return Ok(chunks);
        }
        let mut chunks = Vec::new();
        while let Some(chunk) = self.next_chunk(check)? {
            chunks.push(chunk);
        }
        Ok(chunks)
    }

    /// The rows of a retained result.
    pub fn retained_rows(&self) -> Option<MaterializedResult> {
        self.source().rows.clone()
    }

    /// Whether the connection it ran on is one to the database of this one.
    pub fn is_of_database(&self, session: &Session) -> bool {
        Arc::ptr_eq(&self.registry, session.registry())
    }

    /// Refuses what is done on the connection once that is closed or its transaction failed.
    pub fn require_transaction(&self) -> Result<()> {
        let session = self.session()?;
        Ok(session.with(|connection| connection.run_in_transaction(true, |_| Ok(())))?)
    }

    /// The Arrow schema of the result's columns under these names.
    pub fn arrow_schema(&self, names: &[ByteString]) -> Result<ArrowSchemaWrapper> {
        let mut schema = ArrowSchemaWrapper::default();
        roastedduck_arrow::to_arrow_schema(
            &mut schema.arrow_schema,
            &self.metadata()?.types,
            names,
            &self.client_properties,
        )?;
        Ok(schema)
    }

    /// The rows a completed write changed, or -1.
    pub fn changed_rows(&self) -> Result<i64> {
        self.check_failed()?;
        if self.state() != State::Retained || self.metadata()?.return_type != StatementReturnType::ChangedRows
        {
            return Ok(-1);
        }
        match &self.source().rows {
            Some(rows) if rows.row_count() > 0 => Ok(rows.value(0, 0).as_i64().unwrap_or(-1)),
            _ => Ok(-1),
        }
    }

    /// Ends the query if it is still running. Safe while another thread is fetching.
    pub fn close(&self) {
        if self.state() == State::Closed {
            return;
        }
        let ended = std::mem::take(&mut *self.source());
        if let (Some(session), Some(pending)) = (&ended.session, &ended.pending) {
            // Ending a query waits for its tasks, which may need the GIL.
            gil::without(|| session.lock().close_query(pending.id()));
        }
        self.set_state(State::Closed);
        gil::without(|| drop(ended));
    }

    fn closing_on_failure<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        work().inspect_err(|failure| self.close_after_failure(repeat(failure)))
    }

    /// Ends the query of a call that failed under the claim, and keeps its failure for every
    /// later use of the result. The claim makes Python code the close runs, such as a file's
    /// `close`, refuse to reenter the connection.
    fn close_after_failure(&self, failure: Failure) {
        let _ = self.failure.set(failure);
        self.close();
    }

    pub fn close_with_failure(&self, failure: Failure) {
        // A busy or closed connection ends the query without the claim, as `close` does.
        let _claim = self.claim_while_running();
        self.close_after_failure(failure);
    }

    /// Ends a query that still runs when the interpreter exits.
    pub fn end_if_running(&self) {
        let Some(session) = self.session.upgrade() else {
            return;
        };
        let mut claim = session.claim().ok();
        if claim.is_none() {
            // Another thread has the connection: it gets one second to end after an interrupt.
            // Past that, closing without the claim is better than hanging the exit.
            let deadline = Instant::now() + Duration::from_secs(1);
            while claim.is_none() && Instant::now() < deadline {
                session.client().interrupt();
                std::thread::sleep(Duration::from_millis(1));
                claim = session.claim().ok();
            }
        }
        if matches!(self.state(), State::Pending | State::Streaming) {
            self.close();
        }
    }
}

impl Drop for StatementResult {
    fn drop(&mut self) {
        lock(live()).remove(&std::ptr::from_ref(self).addr());
        self.close();
    }
}

impl std::fmt::Debug for StatementResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatementResult")
            .field("state", &self.state())
            .finish_non_exhaustive()
    }
}
