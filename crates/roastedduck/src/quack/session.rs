//! What a server keeps for one client that connected (`QuackConnection`): a database
//! connection, the statement that runs on it, its lease, and the last result for a client
//! that reconnects.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_quack::message::PrepareRequest;
use roastedduck_quack::payload::PayloadWriter;

use super::client_streams::ClientStreams;
use super::fetch_collector::StreamCollector;
use super::result_stream::{Columns, ResultStream, Served};
use super::settings;
use crate::database::{ClientHandle, DatabaseInstance};
use crate::result::MaterializedResult;
use crate::{Connection, Database};

/// How often an abort interrupts a statement that does not end.
const INTERRUPT_INTERVAL: Duration = Duration::from_millis(10);

/// What a client's last statement is doing (`QuackQueryState`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum QueryState {
    #[default]
    Idle,
    Active,
    Finished,
    Cancelled,
}

impl QueryState {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Active => "active",
            Self::Finished => "finished",
            Self::Cancelled => "cancelled",
        }
    }
}

/// The statement of a session, one at a time (`QuackStatementState`).
#[derive(Debug, Default)]
struct Statement {
    query_uuid: i128,
    running: Option<Running>,
    /// Why the statement with `query_uuid` was ended, for a request that comes too late.
    abort_error: Option<Error>,
    /// Set when the session ends: it starts no more statements.
    is_closed: bool,
}

#[derive(Debug)]
struct Running {
    stream: Arc<ResultStream>,
    thread: JoinHandle<()>,
}

/// The last result of the client, kept whole in case it reconnects (`QuackResultCache`).
#[derive(Debug)]
struct CachedResult {
    query_uuid: i128,
    stream: Arc<ResultStream>,
    rows: u64,
    last_served: Instant,
}

/// What `quack_active_connections()` shows of a session.
#[derive(Debug, Default)]
struct Activity {
    query: Vec<u8>,
    state: QueryState,
    started_micros: i64,
    cache: Option<CachedResult>,
}

/// A row of `quack_active_connections()`.
#[derive(Debug)]
pub(super) struct Snapshot {
    pub connection_id: String,
    pub client_id_hash: String,
    pub query: Vec<u8>,
    pub state: QueryState,
    pub started_micros: i64,
    pub cached_rows: Option<u64>,
}

#[derive(Debug)]
pub(super) struct Session {
    pub id: String,
    /// Tells apart clients without telling who they are; empty for a client without an id.
    pub client_id_hash: String,
    heartbeat_timeout: Duration,
    /// When the client was last heard of; `None` once it was given up.
    lease: Mutex<Option<Instant>>,
    /// Held by a statement from its start to its end; gone once the session is closed.
    connection: Mutex<Option<Connection>>,
    client: Arc<ClientHandle>,
    pub client_streams: Arc<ClientStreams>,
    /// Held while a statement is ended or started, so that ending one cannot hit the next.
    turn: Mutex<()>,
    statement: Mutex<Statement>,
    activity: Mutex<Activity>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The answer to PREPARE, before it is encoded.
#[derive(Debug)]
pub(super) struct Prepared {
    pub columns: Columns,
    pub batches: Vec<roastedduck_quack::payload::ChunkPayload>,
    pub needs_more_fetch: bool,
    stream: Arc<ResultStream>,
}

impl Session {
    /// `QuackServer::CreateNewConnection`.
    pub(super) fn new(
        database: &Database,
        id: String,
        client_id_hash: String,
        heartbeat_timeout: Duration,
    ) -> Result<Self> {
        let connection = database.connect()?;
        let client_streams = Arc::new(ClientStreams::new(id.clone()));
        client_streams.register(&connection.function_client());
        Ok(Self {
            id,
            client_id_hash,
            heartbeat_timeout,
            lease: Mutex::new(Some(Instant::now())),
            client: connection.client_handle(),
            connection: Mutex::new(Some(connection)),
            client_streams,
            turn: Mutex::default(),
            statement: Mutex::default(),
            activity: Mutex::default(),
        })
    }

    /// Notes that the client is there. Returns `false` if it was away for longer than its
    /// lease, which then cannot be renewed (`TryRenewLease`).
    pub(super) fn renew_lease(&self) -> bool {
        let mut lease = lock(&self.lease);
        *lease = lease
            .filter(|renewed| renewed.elapsed() < self.heartbeat_timeout)
            .map(|_| Instant::now());
        lease.is_some()
    }

    /// Whether the lease ran out, which is then final.
    pub(super) fn has_expired(&self) -> bool {
        let mut lease = lock(&self.lease);
        *lease = lease.filter(|renewed| renewed.elapsed() < self.heartbeat_timeout);
        lease.is_none()
    }

    /// Ends the statement for this `reason`, which the client gets if it asks for more of the
    /// result (`AbortStatement`). On return the statement is over and the connection free.
    pub(super) fn abort(&self, reason: &str) {
        let _turn = lock(&self.turn);
        self.end_statement(None, reason);
    }

    /// Ends the statement if its result is `stream`; returns whether it was.
    fn abort_only(&self, stream: &Arc<ResultStream>, reason: &str) -> bool {
        let _turn = lock(&self.turn);
        self.end_statement(Some(stream), reason)
    }

    /// Only while holding `turn`.
    fn end_statement(&self, only: Option<&Arc<ResultStream>>, reason: &str) -> bool {
        let interrupted = || Error::new(ErrorKind::Interrupt, reason.to_owned());
        let running = {
            let mut statement = lock(&self.statement);
            let running = statement
                .running
                .take_if(|running| only.is_none_or(|only| Arc::ptr_eq(only, &running.stream)));
            if let Some(running) = &running {
                // The reason must not hide a failure of the statement.
                statement.abort_error = Some(running.stream.buffer.error().unwrap_or_else(interrupted));
            }
            running
        };
        let Some(Running { stream, thread }) = running else {
            return false;
        };
        stream.fail(interrupted());
        self.client_streams.clear(reason);
        // The text of the client can hold several statements, and each forgets an interrupt
        // that came before it started. So the interrupt is repeated until the last one ends.
        while !stream.wait_for_end(Duration::ZERO) {
            self.client.interrupt();
            self.client_streams.clear(reason);
            stream.wait_for_end(INTERRUPT_INTERVAL);
        }
        let _ = thread.join();
        true
    }

    /// Ends the session, its statement and its transaction.
    pub(super) fn close(&self, reason: &str) {
        lock(&self.statement).is_closed = true;
        self.abort(reason);
        drop(lock(&self.connection).take());
        lock(&self.activity).cache = None;
    }

    /// Runs `sql`, and waits for the first rows (the PREPARE part of `HandleMessageInternal`).
    pub(super) fn prepare(
        self: &Arc<Self>,
        instance: &DatabaseInstance,
        request: &PrepareRequest,
        sql: Vec<u8>,
    ) -> Result<Prepared> {
        let turn = lock(&self.turn);
        self.end_statement(None, "superseded by a new query");
        // Queries the client's catalog sends have no id, and leave the result of the last
        // query of the user alone.
        let is_user_query = request.query_uuid != 0;
        {
            let mut activity = lock(&self.activity);
            if is_user_query {
                activity.cache = None;
            }
            activity.query = request.sql.to_vec();
            activity.state = QueryState::Active;
            activity.started_micros = crate::logging::now_micros();
        }
        let keeps_result = is_user_query && settings::reconnects_enabled(instance);
        let stream = Arc::new(ResultStream::new(
            settings::stream_buffer_bytes(instance),
            keeps_result,
        ));
        self.start(Arc::clone(&stream), request.query_uuid, sql)?;
        drop(turn);
        let inline_rows = request
            .inline_rows
            .unwrap_or_else(|| settings::PREPARE_INLINE_ROWS.for_database(instance));
        let batches = stream
            .wait_until_running()
            .and_then(|()| stream.take_inline(inline_rows))
            .inspect_err(|_| {
                if self.abort_only(&stream, "query failed") {
                    let mut activity = lock(&self.activity);
                    activity.query.clear();
                    activity.state = QueryState::Cancelled;
                }
            })?;
        if keeps_result {
            lock(&self.activity).cache = Some(CachedResult {
                query_uuid: request.query_uuid,
                stream: Arc::clone(&stream),
                rows: 0,
                last_served: Instant::now(),
            });
        }
        // An error that came after the batches is left for the next request to find.
        let needs_more_fetch = !stream.buffer.is_exhausted() || stream.buffer.error().is_some();
        if !needs_more_fetch {
            self.mark_finished();
        }
        Ok(Prepared {
            columns: stream.columns(),
            batches,
            needs_more_fetch,
            stream,
        })
    }

    /// Keeps the rows that went out with the answer to PREPARE, if the client may ask for them
    /// again.
    pub(super) fn keep_inline(&self, instance: &DatabaseInstance, prepared: Prepared) -> Result<()> {
        let keeps_result = lock(&self.activity)
            .cache
            .as_ref()
            .is_some_and(|cache| Arc::ptr_eq(&cache.stream, &prepared.stream));
        if keeps_result {
            prepared.stream.keep_inline(prepared.batches)?;
            self.update_cache(instance, &prepared.stream);
        }
        Ok(())
    }

    /// Starts the thread that runs a statement; only while holding `turn`.
    fn start(self: &Arc<Self>, stream: Arc<ResultStream>, query_uuid: i128, sql: Vec<u8>) -> Result<()> {
        let mut statement = lock(&self.statement);
        if statement.is_closed {
            return Err(Error::invalid_input("Invalid connection id"));
        }
        let session = Arc::clone(self);
        let result = Arc::clone(&stream);
        self.client_streams.set_statement(&stream);
        let thread = std::thread::Builder::new()
            .name("quack-query".to_owned())
            .stack_size(roastedduck_common::stack::WORKER_STACK)
            .spawn(move || session.run(&result, &sql))
            .map_err(|error| {
                Error::new(
                    ErrorKind::Io,
                    format!("Failed to start a thread for the query: {error}"),
                )
            })?;
        *statement = Statement {
            query_uuid,
            running: Some(Running { stream, thread }),
            abort_error: None,
            is_closed: false,
        };
        Ok(())
    }

    /// Runs the client's text to its end (`DriveQuery`).
    fn run(&self, stream: &Arc<ResultStream>, sql: &[u8]) {
        /// Ends the stream even if the query panics, or the client would wait forever.
        struct End<'a>(&'a ResultStream);
        impl Drop for End<'_> {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    self.0.fail(Error::internal("The query thread panicked"));
                }
                self.0.end();
            }
        }
        let mut connection = lock(&self.connection);
        let _end = End(stream);
        let outcome = match connection.as_mut() {
            Some(connection) => connection
                .query_into(sql, Arc::new(StreamCollector(Arc::clone(stream))))
                .and_then(|result| send_result(stream, &result)),
            None => Err(Error::invalid_input("Invalid connection id")),
        };
        if let Err(error) = outcome {
            // Also for the client's rows, which nobody reads any more.
            self.client_streams.fail(&error);
            stream.fail(error);
        }
    }

    /// Serves batch `index` of the statement `query_uuid`.
    pub(super) fn fetch(
        &self,
        instance: &DatabaseInstance,
        query_uuid: i128,
        index: u64,
        acknowledged: u64,
    ) -> Result<Served> {
        let stream = {
            let statement = lock(&self.statement);
            let is_current = statement.query_uuid == query_uuid;
            match (&statement.running, &statement.abort_error) {
                (Some(running), _) if is_current => Arc::clone(&running.stream),
                (None, Some(error)) if is_current => return Err(error.clone()),
                _ => return Err(Error::invalid_input("Result has been closed")),
            }
        };
        if index == 0 {
            return Err(Error::invalid_input("FETCH_REQUEST is missing its batch index"));
        }
        let served = stream.serve(index, acknowledged)?;
        match served {
            Served::Batch(_) => self.update_cache(instance, &stream),
            Served::End { .. } => self.mark_finished(),
        }
        Ok(served)
    }

    /// The error the running statement ended with.
    pub(super) fn statement_error(&self) -> Option<Error> {
        let statement = lock(&self.statement);
        statement.running.as_ref()?.stream.buffer.error()
    }

    /// Cancels the statement `query_uuid`, or whatever runs if that is 0.
    pub(super) fn cancel(&self, query_uuid: i128) -> Result<()> {
        let active = lock(&self.statement).query_uuid;
        if query_uuid != 0 && active != query_uuid {
            return Err(Error::invalid_input(format!(
                "Attempted to cancel a different query with id '{query_uuid}' instead of '{active}'"
            )));
        }
        self.abort("Interrupted: query was cancelled");
        let mut activity = lock(&self.activity);
        activity.state = QueryState::Cancelled;
        activity.cache = None;
        Ok(())
    }

    /// The client has the whole result `query_uuid`, so it is no longer kept.
    pub(super) fn acknowledge(&self, query_uuid: i128) -> Result<()> {
        let mut activity = lock(&self.activity);
        let Some(cache) = &activity.cache else {
            return Ok(());
        };
        if cache.query_uuid != query_uuid {
            return Err(Error::invalid_input(format!(
                "Attempted to acknowledge a different query with id '{query_uuid}' instead of '{}'",
                cache.query_uuid
            )));
        }
        cache.stream.stop_keeping();
        activity.cache = None;
        Ok(())
    }

    /// Only a running query can finish, so that a cancelled one stays so.
    fn mark_finished(&self) {
        let mut activity = lock(&self.activity);
        if activity.state == QueryState::Active {
            activity.state = QueryState::Finished;
        }
    }

    /// Counts what the cache holds, and gives up a result that is too large to keep
    /// (`SyncResultCache`).
    fn update_cache(&self, instance: &DatabaseInstance, stream: &Arc<ResultStream>) {
        let mut activity = lock(&self.activity);
        let Some(cache) = &mut activity.cache else {
            return;
        };
        if !Arc::ptr_eq(&cache.stream, stream) {
            return;
        }
        cache.last_served = Instant::now();
        cache.rows = stream.kept_rows();
        let max_rows = settings::CACHE_MAX_ROWS.limit_for_database(instance);
        if max_rows.is_some_and(|max_rows| cache.rows > max_rows) {
            stream.stop_keeping();
            activity.cache = None;
        }
    }

    /// Drops the result kept for a client that has not asked for it for longer than
    /// `time_to_live`, and ends its query. A client that asks after all gets an error rather
    /// than the end of the result (`ExpireCacheIfStale`).
    pub(super) fn expire_cache(&self, time_to_live: Duration) {
        let expired = lock(&self.activity)
            .cache
            .take_if(|cache| cache.last_served.elapsed() > time_to_live);
        let Some(CachedResult { stream, .. }) = expired else {
            return;
        };
        let was_read = stream.buffer.is_exhausted();
        if self.abort_only(&stream, "Query was interrupted") && !was_read {
            lock(&self.activity).state = QueryState::Cancelled;
        }
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        let activity = lock(&self.activity);
        Snapshot {
            connection_id: self.id.clone(),
            client_id_hash: self.client_id_hash.clone(),
            query: activity.query.clone(),
            state: activity.state,
            started_micros: activity.started_micros,
            cached_rows: activity.cache.as_ref().map(|cache| cache.rows),
        }
    }
}

/// Sends the result of a text in which no statement returned rows: what its last one did.
fn send_result(stream: &ResultStream, result: &MaterializedResult) -> Result<()> {
    if stream.has_columns() {
        return Ok(());
    }
    if result.names().is_empty() {
        return Err(Error::invalid_input("Query did not return any columns"));
    }
    stream.set_columns(Columns {
        types: result.types().to_vec(),
        names: result.names().to_vec(),
    });
    let mut writer = PayloadWriter::new(0)?;
    for chunk in result.chunks() {
        let chunk = chunk?;
        if !chunk.is_empty() {
            writer.append(&chunk)?;
        }
    }
    let batch = writer.finish();
    let total = u64::from(batch.rows() > 0);
    if total > 0 {
        let bytes = batch.size() as u64;
        stream.buffer.push(1, batch, bytes);
    }
    stream.announce_total(total);
    Ok(())
}
