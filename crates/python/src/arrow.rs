//! Arrow data in and out of the engine.

pub mod export;
pub mod format;
pub mod predicate;
pub mod probe;
pub mod scan;
mod single_use;
pub mod source;
pub mod source_call;

use crate::error::Result;
use crate::function::{Nothing, add, native_functions};
use crate::python;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use std::sync::Mutex;

/// What `duckdb._sources` gave the module: how it adapts an object and the nodes of a filter.
struct Package {
    adapt: Py<PyAny>,
    nodes: Py<PyAny>,
}

static PACKAGE: Mutex<Option<Package>> = Mutex::new(None);

native_functions! {
    set_arrow_sources = c"_set_arrow_sources" "(sources: object) -> None" "" => |call| {
        set_package(&call.object(0))?;
        Ok(Nothing)
    };
    translate_predicate = c"_translate_predicate" "(connection: _duckdb.DuckDBPyConnection, predicate: str, columns: object | None = None, schema: object | None = None, select: str = '*') -> list" "" => |call| probe::translate(call);
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    add::<set_arrow_sources>(module)?;
    add::<translate_predicate>(module)
}

fn set_package(sources: &Bound<'_, PyAny>) -> Result<()> {
    let package = Package {
        adapt: sources.getattr("adapt")?.unbind(),
        nodes: sources.getattr("nodes")?.unbind(),
    };
    let previous = package_state().replace(package);
    // Dropping it can run Python, which must not happen under the lock.
    drop(previous);
    Ok(())
}

/// Forgets the package at the end of the module; a program that goes on finds it again.
pub fn release_package() {
    let previous = package_state().take();
    drop(previous);
}

fn package_state() -> std::sync::MutexGuard<'static, Option<Package>> {
    PACKAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn package_part(py: Python<'_>, part: impl Fn(&Package) -> &Py<PyAny>) -> Result<Bound<'_, PyAny>> {
    let current = || {
        package_state()
            .as_ref()
            .map(|package| part(package).clone_ref(py).into_bound(py))
    };
    if let Some(object) = current() {
        return Ok(object);
    }
    // Never imported anew: this can run while the interpreter exits.
    if python::is_loaded(py, "duckdb._sources")? {
        set_package(py.import("duckdb._sources")?.as_any())?;
    }
    current().ok_or_else(|| {
        crate::error::invalid_input(
            "Python Arrow objects cannot be scanned: the duckdb package did not set up duckdb._sources",
        )
    })
}

/// The object as a source `python_arrow_scan` reads, or None when it is no Arrow data.
pub fn adapt<'py>(object: &Bound<'py, PyAny>) -> Result<Bound<'py, PyAny>> {
    Ok(package_part(object.py(), |package| &package.adapt)?.call1((object,))?)
}

/// The module with the classes a translated filter is made of.
pub fn filter_nodes(py: Python<'_>) -> Result<Bound<'_, PyAny>> {
    package_part(py, |package| &package.nodes)
}

/// The dict that records which readers a scan has used up.
fn consumed_readers(py: Python<'_>) -> &Bound<'_, pyo3::types::PyDict> {
    static READERS: PyOnceLock<Py<pyo3::types::PyDict>> = PyOnceLock::new();
    READERS
        .get_or_init(py, || pyo3::types::PyDict::new(py).unbind())
        .bind(py)
}
