//! File systems written in Python, and file-like objects queries read as files.

mod adapter;

use crate::connection::PyConnection;
use crate::engine::connection::Session;
use crate::error::{Result, invalid_input};
use crate::function::{Arguments, Nothing};
use crate::gil;
use crate::python::{self, MEMORY_FILE_SYSTEM};
use adapter::PythonFileSystem;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBytes, PyString};
use roastedduck_common::Error;
use roastedduck_function::registered_files::Registry;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// The protocol of the files that stand for file-like objects.
pub const OBJECT_STORE_PROTOCOL: &str = "DUCKDB_INTERNAL_OBJECTSTORE";

type Connection<'py> = Bound<'py, PyConnection>;

fn registry(session: &Session) -> Result<Arc<Registry>> {
    let cache = session
        .functions()
        .object_cache()
        .ok_or_else(|| Error::internal("The database has no object cache"))?;
    Ok(Registry::initialize(&cache))
}

/// Reads all the registration needs of a file system, so that registering it runs no Python.
fn wrap(file_system: &Bound<'_, PyAny>) -> Result<PythonFileSystem> {
    let py = file_system.py();
    // Imported before anything else, so that a missing package is the error.
    let class = py.import("fsspec")?.getattr("AbstractFileSystem")?;
    if !file_system.is_instance(&class)? {
        return Err(invalid_input("Bad filesystem instance"));
    }
    let protocol = file_system.getattr("protocol")?;
    if protocol.is_none() || protocol.eq("abstract")? {
        return Err(invalid_input("Must provide concrete fsspec implementation"));
    }
    let protocols = if protocol.is_instance_of::<PyString>() {
        vec![python::to_text(&protocol)?]
    } else {
        protocol
            .try_iter()?
            .map(|protocol| python::to_text(&protocol?))
            .collect::<Result<_>>()?
    };
    Ok(PythonFileSystem::new(protocols, file_system.clone().unbind()))
}

pub fn register_filesystem<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    let wrapped = wrap(&call.object(0))?;
    registry(&*connection.get().session()?)?.register(Arc::new(wrapped))?;
    Ok(Nothing)
}

pub fn unregister_filesystem<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Nothing> {
    registry(&*connection.get().session()?)?.remove(&call.text(0)?);
    Ok(Nothing)
}

pub fn list_filesystems<'py>(connection: &Connection<'py>, _: &Arguments<'_, 'py>) -> Result<Vec<String>> {
    Ok(registry(&*connection.get().session()?)?.names())
}

pub fn filesystem_is_registered<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<bool> {
    let name = call.text(0)?;
    Ok(registry(&*connection.get().session()?)?.names().contains(&name))
}

/// The file system in memory that holds the file-like objects given to a database.
pub struct ObjectStore {
    file_system: PyOnceLock<Py<PyAny>>,
}

impl Default for ObjectStore {
    fn default() -> Self {
        Self {
            file_system: PyOnceLock::new(),
        }
    }
}

impl std::fmt::Debug for ObjectStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectStore").finish_non_exhaustive()
    }
}

impl ObjectStore {
    /// The database's store, made when it is first needed.
    pub fn of(py: Python<'_>, session: &Session) -> Result<Arc<Self>> {
        let cache = session
            .functions()
            .object_cache()
            .ok_or_else(|| Error::internal("The database has no object cache"))?;
        let store = cache.get_or_insert_with("python_object_store", Self::default);
        if store.file_system.get(py).is_some() {
            return Ok(store);
        }
        let Some(class) = MEMORY_FILE_SYSTEM.find(py)? else {
            return Err(invalid_input(
                "This operation could not be completed because required module 'fsspec' is not installed",
            ));
        };
        let built = class.call0()?;
        let wrapped = wrap(&built)?;
        // Building it ran Python code, which may have let another connection do the same.
        if store.file_system.set(py, built.unbind()).is_ok() {
            registry(session)?.register(Arc::new(wrapped))?;
        }
        Ok(store)
    }
}

/// A file of the object store, deleted when nothing reads it any more.
struct StoredFile {
    store: Arc<ObjectStore>,
    name: String,
}

impl Drop for StoredFile {
    fn drop(&mut self) {
        // Nobody is left to tell about a failure, such as the store having been emptied.
        let _ = gil::enter(None, |py| {
            if let Some(file_system) = self.store.file_system.get(py) {
                file_system.bind(py).call_method1("delete", (&self.name,))?;
            }
            Ok(())
        });
    }
}

/// The path a query reads the object by, with what keeps the file there: a path as it is, any
/// other object as a file of the object store.
pub fn path_of(
    connection: &PyConnection,
    object: &Bound<'_, PyAny>,
) -> Result<(String, Option<Box<dyn std::any::Any + Send + Sync>>)> {
    let py = object.py();
    if object.is_instance_of::<PyString>() {
        return Ok((python::to_text(object)?, None));
    }
    if object.is_instance_of::<PyBytes>() || python::has_attribute(object, "__fspath__")? {
        let decoded = py.import("os")?.getattr("fsdecode")?.call1((object,))?;
        return Ok((python::to_text(&decoded)?, None));
    }
    let store = connection.object_store(py)?;
    let name = unique_name();
    let Some(file_system) = store.file_system.get(py) else {
        return Err(Error::internal("The object store has no file system").into());
    };
    file_system.bind(py).call_method1("add_file", (object, &name))?;
    let file = StoredFile {
        store: Arc::clone(&store),
        name: name.clone(),
    };
    Ok((name, Some(Box::new(file))))
}

fn unique_name() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{OBJECT_STORE_PROTOCOL}://{:08x}{count:08x}", std::process::id())
}
