//! Python objects registered as tables of a database, under generated names.

use crate::arrow::source::SourceKind;
use crate::class::{self, opaque_class};
use crate::connection::PyConnection;
use crate::engine::connection::Session;
use crate::engine::sources::SourceRegistry;
use crate::error::Result;
use crate::function::{Target, native_functions};
use crate::python::{ARROW_MESSAGE_READER, ARROW_RECORD_BATCH_READER};
use crate::replacement_scan;
use pyo3::prelude::*;
use pyo3::types::{PyCapsule, PyWeakrefMethods, PyWeakrefReference};
use roastedduck_ast::TableRef;
use roastedduck_types::LogicalType;
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

/// Keeps a registered source alive: the name answers statements until this is dropped.
#[pyclass(module = "_duckdb", name = "SourceHandle", frozen, weakref)]
pub struct SourceHandle {
    name: String,
    registry: Weak<SourceRegistry>,
    /// What the name stands for when it is not in the registry: a file of the object store.
    _keep_alive: Option<Box<dyn Any + Send + Sync>>,
    /// The record of the object it was registered for, if that can be read only once.
    remembered: Mutex<Option<(Weak<SourceIdentity>, usize)>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

opaque_class!(SourceHandle, "SourceHandle");

impl SourceHandle {
    /// Registers a table under a new name. `subject` is the name the object is known by.
    pub fn of_table(session: &Session, table: TableRef, subject: &str) -> Result<Self> {
        let name = SourceRegistry::next_name();
        session.registry().register(&name, table, subject)?;
        Ok(Self {
            name,
            registry: Arc::downgrade(session.registry()),
            _keep_alive: None,
            remembered: Mutex::default(),
        })
    }

    pub fn of_file(name: String, keep_alive: Option<Box<dyn Any + Send + Sync>>) -> Self {
        Self {
            name,
            registry: Weak::new(),
            _keep_alive: keep_alive,
            remembered: Mutex::default(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Drop for SourceHandle {
    fn drop(&mut self) {
        if let Some((identity, object)) = lock(&self.remembered).take()
            && let Some(identity) = identity.upgrade()
        {
            identity.forget(object, &self.name);
        }
        let table = self
            .registry
            .upgrade()
            .and_then(|registry| registry.unregister(&self.name));
        drop(table);
    }
}

impl std::fmt::Debug for SourceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<SourceHandle {}>", self.name)
    }
}

struct Identity {
    name: String,
    handle: Py<PyWeakrefReference>,
    /// The object, weakly unless its type takes no weak reference.
    object: Object,
}

enum Object {
    Weak(Py<PyWeakrefReference>),
    Strong { _object: Py<PyAny> },
}

/// The live source of each object that can be read only once, by the object's address, so that
/// registering it again gives the same source.
#[derive(Default)]
pub struct SourceIdentity {
    entries: Mutex<HashMap<usize, Identity>>,
}

impl std::fmt::Debug for SourceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceIdentity").finish_non_exhaustive()
    }
}

impl SourceIdentity {
    fn lookup<'py>(&self, object: &Bound<'py, PyAny>) -> Option<Bound<'py, SourceHandle>> {
        let py = object.py();
        let address = object.as_ptr() as usize;
        let mut entries = lock(&self.entries);
        let entry = entries.get(&address)?;
        let same = match &entry.object {
            Object::Weak(object) => object
                .bind(py)
                .upgrade()
                .is_some_and(|object| object.as_ptr() as usize == address),
            Object::Strong { .. } => true,
        };
        let handle = entry.handle.bind(py).upgrade_as::<SourceHandle>().ok().flatten();
        if same && handle.is_some() {
            return handle;
        }
        // The source is gone, or the address belongs to another object by now.
        let gone = entries.remove(&address);
        drop(entries);
        drop(gone);
        None
    }

    fn remember(self: &Arc<Self>, object: &Bound<'_, PyAny>, handle: &Bound<'_, SourceHandle>) -> Result<()> {
        let address = object.as_ptr() as usize;
        let entry = Identity {
            name: handle.get().name.clone(),
            handle: PyWeakrefReference::new(handle)?.unbind(),
            object: match PyWeakrefReference::new(object) {
                Ok(weak) => Object::Weak(weak.unbind()),
                Err(_) => Object::Strong {
                    _object: object.clone().unbind(),
                },
            },
        };
        *lock(&handle.get().remembered) = Some((Arc::downgrade(self), address));
        let replaced = lock(&self.entries).insert(address, entry);
        drop(replaced);
        Ok(())
    }

    fn forget(&self, address: usize, name: &str) {
        let mut entries = lock(&self.entries);
        // The address may name another object, or a later registration of this one.
        if entries.get(&address).is_some_and(|entry| entry.name == name) {
            let gone = entries.remove(&address);
            drop(entries);
            drop(gone);
        }
    }
}

/// Whether reading the object uses it up.
fn is_read_once(object: &Bound<'_, PyAny>) -> Result<bool> {
    Ok(object.is_instance_of::<PyCapsule>()
        || ARROW_RECORD_BATCH_READER.has_loaded_instance(object)?
        || ARROW_MESSAGE_READER.has_loaded_instance(object)?)
}

/// Registers a Python object. One that can be read only once is one source however often it is
/// registered, so that its stream is never taken twice; any other object is read as it is now.
pub fn register_object<'py>(
    connection: &PyConnection,
    object: &Bound<'py, PyAny>,
    subject: &str,
    declared_types: Vec<LogicalType>,
) -> Result<Bound<'py, SourceHandle>> {
    let session = connection.open_session()?;
    let identity = connection.source_identity();
    let once = is_read_once(object)?;
    if once && let Some(handle) = identity.lookup(object) {
        return Ok(handle);
    }
    let table = {
        // Adapting the object runs its own code, which must not use this connection.
        let _claim = session.claim()?;
        let (name, kind) = if subject.is_empty() {
            ("source", SourceKind::Nameless)
        } else {
            (subject, SourceKind::Registered)
        };
        replacement_scan::table_of(object, name, session.registry(), kind, declared_types)?
    };
    let handle = Bound::new(object.py(), SourceHandle::of_table(&session, table, subject)?)?;
    if once {
        identity.remember(object, &handle)?;
    }
    Ok(handle)
}

native_functions! {
    name = c"name" "(self) -> str" "The name statements read the source by" => |call| {
        Ok(call.this::<SourceHandle>().name.clone())
    };
    __repr__ = c"__repr__" "(self) -> str" "" => |call| Ok(format!("{:?}", call.this::<SourceHandle>()));
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let class = module.py().get_type::<SourceHandle>();
    class.property::<name>()?;
    class.method::<__repr__>()?;
    class::add(module, &class)
}
