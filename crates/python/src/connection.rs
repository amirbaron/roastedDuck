//! `DuckDBPyConnection`: a connection of the engine, the result of its last `execute()`, and what
//! Python handed it that has to live as long as it does.

pub mod api;
mod calls;
mod default;
mod execute;
mod extensions;
mod fetch;
pub mod functions;
mod methods;
mod open;
mod parameters;
mod register;
mod udf;

pub use default::{DefaultConnection, default};
pub use execute::type_name;
pub use open::{connect, register_connect, register_default};
pub use parameters::{parameter_values, value as parameter_value};

use crate::class::{self, opaque_class};
use crate::engine::connection::Session;
use crate::engine::sources::SourceRegistry;
use crate::error::{Failure, Result};
use crate::files::ObjectStore;
use crate::result::DbapiResult;
use crate::seam::source::{SourceHandle, SourceIdentity};
use calls::{CallGuard, CallLock};
use pyo3::exceptions::PyRuntimeError;
use pyo3::prelude::*;
use pyo3::types::PyWeakrefReference;
use register::RegisteredNames;
use roastedduck::Database;
use roastedduck_common::{Error, ErrorKind};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// The engine's side of an open connection. The connection goes first, then the database it reads.
struct Open {
    session: Arc<Session>,
    database: Database,
}

/// Every mutex here is held for single reads and writes under the GIL, never while Python code or
/// the engine runs. What they guard is moved out before it is dropped: dropping a Python object
/// can run a finalizer that uses the connection again.
#[pyclass(module = "_duckdb", name = "DuckDBPyConnection", frozen, subclass, weakref)]
#[derive(Default)]
pub struct PyConnection {
    open: Mutex<Option<Open>>,
    result: Mutex<Option<Arc<DbapiResult>>>,
    calls: CallLock,
    cursors: Mutex<Vec<Py<PyWeakrefReference>>>,
    /// The functions `create_function` made, by lower case name.
    functions: Mutex<HashMap<String, Py<PyAny>>>,
    registered: Mutex<RegisteredNames>,
    /// The sources kept alive for a view, by its lower case name, until `unregister()` or a
    /// replacement.
    owned_sources: Mutex<HashMap<String, Vec<Py<SourceHandle>>>>,
    /// The sources this connection registered for objects that can be read only once.
    source_identity: Mutex<Option<Arc<SourceIdentity>>>,
    object_store: Mutex<Option<Arc<ObjectStore>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn already_closed() -> Failure {
    Error::new(ErrorKind::Connection, "Connection already closed!").into()
}

/// Abandons a blocking call of the engine when a signal handler of Python raised.
pub fn check_signals() -> Result<()> {
    // Nothing raises any more once the interpreter is gone.
    Python::try_attach(|py| match py.check_signals() {
        Ok(()) => Ok(()),
        Err(_) => Err(PyRuntimeError::new_err("Query interrupted").into()),
    })
    .unwrap_or(Ok(()))
}

opaque_class!(PyConnection, "DuckDBPyConnection");

impl PyConnection {
    fn opened(session: Arc<Session>, database: Database) -> Self {
        let connection = Self::default();
        *lock(&connection.open) = Some(Open { session, database });
        connection
    }

    pub fn is_closed(&self) -> bool {
        lock(&self.open).is_none()
    }

    /// The connection, also while it works: for interrupting it and reading its progress.
    pub fn session_while_busy(&self) -> Result<Arc<Session>> {
        lock(&self.open)
            .as_ref()
            .map(|open| Arc::clone(&open.session))
            .ok_or_else(already_closed)
    }

    /// The connection for a new piece of work. Refused while the engine works on it, so that a
    /// call from inside that work raises instead of waiting for it.
    pub fn session(&self) -> Result<Arc<Session>> {
        let session = self.session_while_busy()?;
        session.state().check_free()?;
        Ok(session)
    }

    /// The connection for a call of the relational layer, which words a closed one its own way.
    pub fn open_session(&self) -> Result<Arc<Session>> {
        self.check_open()?;
        self.session()
    }

    pub fn check_open(&self) -> Result<()> {
        if self.is_closed() {
            return Err(Error::new(ErrorKind::Connection, "Connection has already been closed").into());
        }
        Ok(())
    }

    pub fn database(&self) -> Result<Database> {
        lock(&self.open)
            .as_ref()
            .map(|open| open.database.clone())
            .ok_or_else(already_closed)
    }

    /// How the database names itself in an error: its file, or that it has none.
    pub fn describe_database(&self) -> Result<String> {
        let database = self.database()?;
        let path = String::from_utf8_lossy(database.path());
        Ok(if path.is_empty() || path.starts_with(":memory:") {
            "an in-memory database".to_owned()
        } else {
            format!("the database \"{path}\"")
        })
    }

    pub fn registry(&self) -> Result<Arc<SourceRegistry>> {
        self.check_open()?;
        Ok(Arc::clone(self.session_while_busy()?.registry()))
    }

    /// Serializes the calls that use the result of `execute()`. Waits without the GIL, which the
    /// call it waits for may need, and refuses while that call runs a query that may wait for
    /// this one.
    fn begin_call(&self, py: Python<'_>) -> Result<CallGuard<'_>> {
        if let Ok(session) = self.session_while_busy() {
            session.state().check_free()?;
        }
        Ok(self.calls.lock(py))
    }

    fn result(&self) -> Option<Arc<DbapiResult>> {
        lock(&self.result).clone()
    }

    fn open_result(&self) -> Result<Arc<DbapiResult>> {
        self.result()
            .ok_or_else(|| crate::error::invalid_input("No open result set"))
    }

    fn set_result(&self, result: Option<DbapiResult>) {
        let running = result
            .as_ref()
            .and_then(DbapiResult::result)
            .and_then(|result| result.engine_result());
        if let Ok(session) = self.session_while_busy() {
            session.state().set_dbapi_result(running.as_ref());
        }
        let replaced = std::mem::replace(&mut *lock(&self.result), result.map(Arc::new));
        drop(replaced);
    }

    /// The identities of this connection's sources that can be read only once.
    pub fn source_identity(&self) -> Arc<SourceIdentity> {
        Arc::clone(lock(&self.source_identity).get_or_insert_default())
    }

    pub fn own_sources(&self, name: &str, handles: Vec<Py<SourceHandle>>) {
        let replaced = lock(&self.owned_sources).insert(name.to_lowercase(), handles);
        drop(replaced);
    }

    /// The database's store of file-like objects, kept once the connection found it.
    pub fn object_store(&self, py: Python<'_>) -> Result<Arc<ObjectStore>> {
        if let Some(store) = &*lock(&self.object_store) {
            return Ok(Arc::clone(store));
        }
        let store = ObjectStore::of(py, &*self.session()?)?;
        *lock(&self.object_store) = Some(Arc::clone(&store));
        Ok(store)
    }

    fn release_owned_sources(&self) {
        let owned = std::mem::take(&mut *lock(&self.owned_sources));
        let identity = lock(&self.source_identity).take();
        drop(owned);
        drop(identity);
    }

    fn close(&self, py: Python<'_>) -> Result<()> {
        let _call = self.begin_call(py)?;
        self.set_result(None);
        self.release_owned_sources();
        let released = lock(&self.open).take();
        py.detach(|| drop(released));
        let cursors = std::mem::take(&mut *lock(&self.cursors));
        for cursor in cursors {
            if let Some(cursor) = cursor.bind(py).upgrade_as::<Self>()? {
                cursor.get().close(py)?;
            }
        }
        let functions = std::mem::take(&mut *lock(&self.functions));
        drop(functions);
        Ok(())
    }
}

impl Drop for PyConnection {
    fn drop(&mut self) {
        self.release_owned_sources();
        let released = lock(&self.open).take();
        let result = lock(&self.result).take();
        crate::gil::without(move || {
            drop(result);
            drop(released);
        });
    }
}

impl std::fmt::Debug for PyConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DuckDBPyConnection").finish_non_exhaustive()
    }
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let class = module.py().get_type::<PyConnection>();
    methods::add_to_class(&class)?;
    class::add(module, &class)
}
