//! One connection of the engine and the state the client keeps on it.
//!
//! A thread that works with the engine claims the connection. A second claim, and any claim from
//! code that runs inside a query of the connection, is refused instead of waiting: the work it
//! would wait for may be waiting for it.

use super::exit;
use super::result::{Format, StatementResult};
use super::sources::SourceRegistry;
use crate::error::{Failure, Result};
use crate::gil;
use roastedduck::{
    ClientHandle, Connection, ConnectionCasts, LogicalType, ParameterValues, PreparedStatement,
    QueryResultMemoryType, SqlStatement, StatementSignature, Streaming,
};
use roastedduck_ast::TableRef;
use roastedduck_common::{ByteString, Error, ErrorKind};
use roastedduck_function::FunctionClient;
use roastedduck_function::cast::CastFunctionSet;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};
use std::thread::ThreadId;

const BUSY: &str = "connection is busy with another call; it refuses instead of waiting, so use a separate connection from cursor()";
const INSIDE_QUERY: &str =
    "code running inside a query cannot use that query's connection; use a separate connection from cursor()";
const UNFINISHED_EXECUTE: &str = "connection has an unfinished result from execute(); call complete() or abort(), or fetch until a fetch returns no rows, before other work on this connection, or use a separate connection from cursor()";

pub fn in_use(message: &'static str) -> Error {
    Error::new(ErrorKind::ResourceInUse, message)
}

/// Runs between the engine's tasks of a blocking call and fails to abandon it.
pub type InterruptCheck<'a> = &'a (dyn Fn() -> Result<()> + Sync);

/// The tables a replacement scan resolved, by the name exactly as the statement used it, which is
/// how the client's scan looks it up.
pub type ResolvedTables = HashMap<ByteString, TableRef>;

thread_local! {
    /// The connections whose queries this thread runs Python code for, innermost last.
    static CALLBACKS: RefCell<Vec<*const ConnectionState>> = const { RefCell::new(Vec::new()) };
}

/// Marks the thread as running Python code for a query of the connection. Calls from that code
/// into the same connection are refused: the query waits for the code, so code that waited for
/// the connection would wait on itself.
pub struct CallbackScope<'a> {
    _state: &'a ConnectionState,
}

impl<'a> CallbackScope<'a> {
    pub fn new(state: &'a ConnectionState) -> Self {
        CALLBACKS.with_borrow_mut(|scopes| scopes.push(std::ptr::from_ref(state)));
        Self { _state: state }
    }
}

impl Drop for CallbackScope<'_> {
    fn drop(&mut self) {
        CALLBACKS.with_borrow_mut(Vec::pop);
    }
}

struct Pinned {
    tables: Arc<ResolvedTables>,
    /// Whether the replacement scan answers no other name.
    exclusive: bool,
    thread: ThreadId,
}

/// The client's state on a connection of the engine. It never owns a result.
#[derive(Default)]
pub struct ConnectionState {
    admitted_during_exit: AtomicBool,
    busy: AtomicBool,
    /// The result of the DB-API's `execute()`. Only the DB-API can end it, so a refusal it causes
    /// says how.
    dbapi_result: Mutex<Weak<StatementResult>>,
    /// Both belong to the thread that binds the statement.
    resolving: Mutex<Option<(ThreadId, ResolvedTables)>>,
    pinned: Mutex<Option<Pinned>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl std::fmt::Debug for ConnectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectionState").finish_non_exhaustive()
    }
}

impl ConnectionState {
    pub fn of(client: &FunctionClient) -> Arc<Self> {
        client
            .connection_cache()
            .get_or_insert_with("python_connection_state", Self::default)
    }

    fn check_callback(&self) -> Result<(), Error> {
        if CALLBACKS.with_borrow(|scopes| scopes.contains(&std::ptr::from_ref(self))) {
            return Err(in_use(INSIDE_QUERY));
        }
        Ok(())
    }

    /// The refusal a claim would get, without claiming.
    pub fn check_free(&self) -> Result<(), Error> {
        self.check_callback()?;
        if self.busy.load(Ordering::SeqCst) {
            return Err(in_use(BUSY));
        }
        Ok(())
    }

    /// Whether the exit thread made the latest claim, after the exit hook.
    pub fn admitted_during_exit(&self) -> bool {
        self.admitted_during_exit.load(Ordering::SeqCst)
    }

    pub fn set_dbapi_result(&self, result: Option<&Arc<StatementResult>>) {
        *lock(&self.dbapi_result) = result.map(Arc::downgrade).unwrap_or_default();
    }

    /// The error with the DB-API's unfinished result named, when the engine refused work because
    /// that result holds the connection.
    fn name_refusal(&self, connection: &Connection, error: Error) -> Error {
        if error.kind() != ErrorKind::ResourceInUse {
            return error;
        }
        let result = lock(&self.dbapi_result).upgrade();
        match result {
            Some(result) if result.holds(connection) => in_use(UNFINISHED_EXECUTE),
            _ => error,
        }
    }

    /// Records every table the client's replacement scan resolves on this thread during `work`.
    fn resolving<T>(&self, work: impl FnOnce() -> T) -> (T, ResolvedTables) {
        *lock(&self.resolving) = Some((std::thread::current().id(), ResolvedTables::new()));
        let value = work();
        let tables = lock(&self.resolving).take();
        (value, tables.map(|(_, tables)| tables).unwrap_or_default())
    }

    pub fn record_resolved(&self, name: &[u8], table: &TableRef) {
        if let Some((thread, tables)) = &mut *lock(&self.resolving)
            && *thread == std::thread::current().id()
        {
            tables.entry(name.into()).or_insert_with(|| table.clone());
        }
    }

    /// Lets the replacement scan answer a recorded name with the recorded table during `work`;
    /// an exclusive pin answers no other name.
    fn pinned<T>(&self, tables: Arc<ResolvedTables>, exclusive: bool, work: impl FnOnce() -> T) -> T {
        *lock(&self.pinned) = Some(Pinned {
            tables,
            exclusive,
            thread: std::thread::current().id(),
        });
        let value = work();
        *lock(&self.pinned) = None;
        value
    }

    pub fn recall_resolved(&self, name: &[u8]) -> Option<TableRef> {
        lock(&self.pinned)
            .as_ref()
            .filter(|pinned| pinned.thread == std::thread::current().id())
            .and_then(|pinned| pinned.tables.get(name).cloned())
    }

    pub fn is_pinned_exclusively(&self) -> bool {
        lock(&self.pinned)
            .as_ref()
            .is_some_and(|pinned| pinned.exclusive && pinned.thread == std::thread::current().id())
    }
}

/// Holds the connection for one stretch of engine work.
#[derive(Debug)]
pub struct Claim(Arc<ConnectionState>);

impl Claim {
    fn new(state: &Arc<ConnectionState>) -> Result<Self, Error> {
        state.check_callback()?;
        if state.busy.swap(true, Ordering::SeqCst) {
            return Err(in_use(BUSY));
        }
        if exit::exiting() {
            state
                .admitted_during_exit
                .store(exit::on_exit_thread(), Ordering::SeqCst);
        }
        Ok(Self(Arc::clone(state)))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}

/// A prepared statement with the tables its replacement scans resolved. A rebind at submission,
/// after the catalog moved, finds the same tables instead of looking the names up again where
/// the result is read.
#[derive(Debug)]
pub struct Prepared {
    pub statement: PreparedStatement,
    tables: Arc<ResolvedTables>,
}

/// A connection of the engine with what other threads may use of it while it works.
pub struct Session {
    connection: Mutex<Connection>,
    state: Arc<ConnectionState>,
    registry: Arc<SourceRegistry>,
    client: Arc<ClientHandle>,
    functions: Arc<FunctionClient>,
    casts: Arc<ConnectionCasts>,
}

impl Session {
    pub fn new(connection: Connection) -> Arc<Self> {
        let functions = connection.function_client();
        Arc::new(Self {
            state: ConnectionState::of(&functions),
            registry: SourceRegistry::of(&functions),
            client: connection.client_handle(),
            casts: connection.shared_casts(),
            functions,
            connection: Mutex::new(connection),
        })
    }

    /// The connection, for one step of the claim's holder. Never waited for with the GIL held:
    /// the thread that has it may be waiting for Python.
    pub fn lock(&self) -> MutexGuard<'_, Connection> {
        lock(&self.connection)
    }

    pub fn state(&self) -> &Arc<ConnectionState> {
        &self.state
    }

    pub fn registry(&self) -> &Arc<SourceRegistry> {
        &self.registry
    }

    pub fn client(&self) -> &Arc<ClientHandle> {
        &self.client
    }

    pub fn functions(&self) -> &Arc<FunctionClient> {
        &self.functions
    }

    pub fn claim(&self) -> Result<Claim, Error> {
        Claim::new(&self.state)
    }

    /// The engine's check that no result holds the connection, with its refusal named.
    pub fn check_no_open_result(&self) -> Result<(), Error> {
        // The connection may be held by a thread whose tasks need the GIL.
        gil::without(|| {
            let connection = self.lock();
            connection
                .verify_no_open_result()
                .map_err(|error| self.state.name_refusal(&connection, error))
        })
    }

    /// Claims the connection for `work` with it, whose refusal is named.
    pub fn with<T>(&self, work: impl FnOnce(&mut Connection) -> Result<T, Error>) -> Result<T, Error> {
        let _claim = self.claim()?;
        self.with_claimed(work)
    }

    /// As [`Session::with`], for a caller that already holds the claim.
    pub fn with_claimed<T>(
        &self,
        work: impl FnOnce(&mut Connection) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut connection = self.lock();
        work(&mut connection).map_err(|error| self.state.name_refusal(&connection, error))
    }

    pub fn prepare(&self, statement: SqlStatement) -> Result<Prepared, Error> {
        self.with(|connection| {
            let (statement, tables) = self.state.resolving(|| connection.prepare_statement(statement));
            Ok(Prepared {
                statement: statement?,
                tables: Arc::new(tables),
            })
        })
    }

    /// Plans a statement as [`Session::prepare`] does and drops the plan, its replacement scans
    /// answered from `tables` and nothing else.
    pub fn plan_with_tables(&self, statement: SqlStatement, tables: ResolvedTables) -> Result<(), Error> {
        self.with(|connection| {
            self.state
                .pinned(Arc::new(tables), true, || connection.prepare_statement(statement))
        })?;
        Ok(())
    }

    pub fn submit(
        self: &Arc<Self>,
        statement: SqlStatement,
        values: ParameterValues,
        format: Format,
    ) -> Result<Arc<StatementResult>, Error> {
        let _claim = self.claim()?;
        self.submit_claimed(statement, values, format)
    }

    /// As [`Session::submit`], for a caller that already holds the claim.
    pub fn submit_claimed(
        self: &Arc<Self>,
        statement: SqlStatement,
        values: ParameterValues,
        format: Format,
    ) -> Result<Arc<StatementResult>, Error> {
        self.registry.count_statement(statement.statement_type());
        let query = statement.query.clone();
        self.with_claimed(|connection| {
            let properties = connection.client_properties();
            let pending = connection.with_result_format(format.of_units(&properties), |connection| {
                let memory_type = QueryResultMemoryType::InMemory;
                connection.pending_query_with_values(
                    &query,
                    statement,
                    values,
                    Streaming::ToTheEnd,
                    memory_type,
                )
            })?;
            Ok(StatementResult::new(self, properties, pending, format))
        })
    }

    pub fn submit_prepared(
        self: &Arc<Self>,
        prepared: &Prepared,
        values: &ParameterValues,
        format: Format,
    ) -> Result<Arc<StatementResult>, Error> {
        let _claim = self.claim()?;
        self.registry.count_statement(prepared.statement.statement_type());
        self.with_claimed(|connection| {
            let properties = connection.client_properties();
            let pending = self.state.pinned(Arc::clone(&prepared.tables), false, || {
                connection.with_result_format(format.of_units(&properties), |connection| {
                    connection.pending_prepared(&prepared.statement, values, Streaming::ToTheEnd)
                })
            })?;
            Ok(StatementResult::new(self, properties, pending, format))
        })
    }

    /// Binds a statement without running it, with the tables its replacement scans resolved.
    /// With values for its parameters the names and types are those of the statement that runs
    /// with them.
    pub fn bind(
        &self,
        statement: SqlStatement,
        values: Option<&ParameterValues>,
    ) -> Result<(StatementSignature, ResolvedTables), Error> {
        self.with(|connection| {
            let (signature, tables) = self.state.resolving(|| match values {
                Some(values) => connection.bind_statement_with(statement, values),
                None => connection.bind_statement(statement),
            });
            Ok((signature?, tables))
        })
    }

    /// The engine's casts with the settings of this connection, also while it runs a query.
    pub fn casts(&self) -> Arc<CastFunctionSet> {
        self.casts.get()
    }

    /// The type a name stands for on this connection, which must be free. Holds the GIL instead
    /// of the claim: a value names its type on the default connection, whose own calls must not be
    /// refused because of that.
    pub fn parse_type_name(&self, name: &str) -> Result<LogicalType, Error> {
        self.state.check_free()?;
        let parse = |mut connection: MutexGuard<'_, Connection>| {
            connection
                .parse_type_name(name.as_bytes())
                .map_err(|error| self.state.name_refusal(&connection, error))
        };
        match self.connection.try_lock() {
            Ok(connection) => parse(connection),
            Err(TryLockError::Poisoned(error)) => parse(error.into_inner()),
            Err(TryLockError::WouldBlock) => gil::without(|| parse(self.lock())),
        }
    }

    /// Runs a statement to its end and drops its rows.
    pub fn run(self: &Arc<Self>, statement: SqlStatement, check: InterruptCheck<'_>) -> Result<()> {
        let _claim = self.claim()?;
        self.run_claimed(statement, check)
    }

    pub fn run_claimed(self: &Arc<Self>, statement: SqlStatement, check: InterruptCheck<'_>) -> Result<()> {
        self.submit_claimed(statement, ParameterValues::default(), Format::Chunks)?
            .retain_claimed(check)
    }

    /// Runs a statement to its end and drops its rows, its replacement scans answered from
    /// `tables` and nothing else.
    pub fn run_with_tables(
        self: &Arc<Self>,
        statement: SqlStatement,
        tables: ResolvedTables,
        check: InterruptCheck<'_>,
    ) -> Result<()> {
        let _claim = self.claim()?;
        self.state
            .pinned(Arc::new(tables), true, || {
                self.submit_claimed(statement, ParameterValues::default(), Format::Chunks)
            })?
            .retain_claimed(check)
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

/// A failure that can be reported again, by every later use of what it ended.
pub fn repeat(failure: &Failure) -> Failure {
    match failure {
        Failure::Engine(error) => Failure::Engine(error.clone()),
        // SAFETY of the attach: the failure was made by Python code of this process.
        Failure::Python(error) => pyo3::Python::try_attach(|py| Failure::Python(error.clone_ref(py)))
            .unwrap_or_else(|| Failure::Engine(Error::invalid_input("Interrupted by a Python exception"))),
    }
}
