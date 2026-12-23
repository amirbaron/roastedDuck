//! Python objects as tables: the names a query uses that are no tables are looked up among the
//! sources the client registered and then among the variables of the code that runs the query.

use crate::arrow::source::{ArrowSource, SourceKind};
use crate::arrow::{self, source};
use crate::connection::PyConnection;
use crate::engine::connection::ConnectionState;
use crate::engine::sources::SourceRegistry;
use crate::error::{Result, explained, invalid_input};
use crate::gil;
use crate::python::{
    self, ARROW_DATASET, ARROW_MESSAGE_READER, ARROW_SCANNER, NUMPY_NDARRAY, PANDAS_ARROW_DTYPE,
    PANDAS_DATA_FRAME, PANDAS_SERIES, POLARS_DATA_FRAME, POLARS_LAZY_FRAME,
};
use crate::scan::FrameSource;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyCFunction, PyCapsule, PyDict, PyList, PyString, PyTuple};
use roastedduck_ast::{ExternalDependency, SqlStatementKind, TableRef};
use roastedduck_common::{Error, ErrorKind};
use roastedduck_parser::build;
use roastedduck_planner::{ReplacementScan, ReplacementScanInput};
use roastedduck_types::LogicalType;
use std::sync::Arc;

/// The client's replacement scan.
pub fn scan() -> ReplacementScan {
    ReplacementScan(Arc::new(replace))
}

fn replace(input: &ReplacementScanInput<'_>) -> Result<Option<TableRef>, Error> {
    let client = &input.context.function_client;
    let name = input.table_name;
    // Ahead of the settings: a registered source is an object the client handed over, not a lookup
    // of Python variables.
    if SourceRegistry::is_source_name(name) {
        let registry = SourceRegistry::of(client);
        let name = String::from_utf8_lossy(name);
        if let Some(table) = registry.lookup(&name) {
            return Ok(Some(table));
        }
        registry.check_released(&name)?;
        return Ok(None);
    }
    let is_on = |setting: &str| {
        client
            .settings()
            .and_then(|settings| settings.current_setting(setting).ok())
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    };
    if !is_on("enable_external_access") {
        return Ok(None);
    }
    let state = ConnectionState::of(client);
    if let Some(table) = state.recall_resolved(name) {
        return Ok(Some(table));
    }
    if state.is_pinned_exclusively() || !is_on("python_enable_replacements") {
        return Ok(None);
    }
    let Ok(variable) = std::str::from_utf8(name) else {
        return Ok(None);
    };
    let found = gil::enter(Some(&state), |py| {
        // The objects looked at run code of their own, such as a property.
        let registry = SourceRegistry::of(client);
        find_variable(py, variable, &registry, is_on("python_scan_all_frames"))
    })?;
    if let Some(table) = &found {
        state.record_resolved(name, table);
    }
    Ok(found)
}

/// Looks through the frame that runs the query, or through its callers too if `all_frames`.
fn find_variable(
    py: Python<'_>,
    name: &str,
    registry: &Arc<SourceRegistry>,
    all_frames: bool,
) -> Result<Option<TableRef>> {
    // No frame may exist, and one that cannot be read has no variable to offer.
    let Ok(mut frame) = py
        .import("inspect")
        .and_then(|inspect| inspect.call_method0("currentframe"))
    else {
        return Ok(None);
    };
    let mut searched = false;
    while !frame.is_none() {
        // The package's own frames stand between the code of the user and the query.
        let Ok(is_package) = is_package_frame(&frame) else {
            return Ok(None);
        };
        if !is_package {
            if searched && !all_frames {
                break;
            }
            searched = true;
            for scope in [intern!(py, "f_locals"), intern!(py, "f_globals")] {
                let Ok(variables) = frame.getattr(scope) else {
                    return Ok(None);
                };
                if variables.is_none() {
                    continue;
                }
                if let Some(table) = table_of_variable(&variables, name, registry, &frame)? {
                    return Ok(Some(table));
                }
            }
        }
        let Ok(caller) = frame.getattr(intern!(py, "f_back")) else {
            return Ok(None);
        };
        frame = caller;
    }
    Ok(None)
}

fn is_package_frame(frame: &Bound<'_, PyAny>) -> PyResult<bool> {
    let py = frame.py();
    let globals = frame.getattr(intern!(py, "f_globals"))?;
    let Ok(globals) = globals.cast::<PyDict>() else {
        return Ok(false);
    };
    let Some(module) = globals.get_item(intern!(py, "__name__"))? else {
        return Ok(false);
    };
    let Ok(module) = module.cast::<PyString>() else {
        return Ok(false);
    };
    let module = module.to_string_lossy();
    Ok(module == "duckdb" || module.starts_with("duckdb."))
}

fn table_of_variable(
    variables: &Bound<'_, PyAny>,
    name: &str,
    registry: &Arc<SourceRegistry>,
    frame: &Bound<'_, PyAny>,
) -> Result<Option<TableRef>> {
    let py = variables.py();
    // From 3.13 on the locals of a function are a mapping that is no dict.
    let variables = if let Ok(variables) = variables.cast::<PyDict>() {
        variables.clone()
    } else {
        let copy = PyDict::new(py);
        copy.update(variables.cast()?)?;
        copy
    };
    let Some(object) = variables.get_item(name)? else {
        return Ok(None);
    };
    if object.is_instance_of::<PyCFunction>() {
        return Ok(None);
    }
    if let Some(table) = table_for(&object, name, registry, SourceKind::Variable, Vec::new())? {
        return Ok(Some(table));
    }
    let file = frame.getattr("f_code")?.getattr("co_filename")?;
    let line = frame.getattr("f_lineno")?;
    Err(unsuitable(&object, name, Some(&format!("{file}:{line}"))))
}

fn unsuitable(object: &Bound<'_, PyAny>, name: &str, location: Option<&str>) -> crate::error::Failure {
    let location = location.map_or_else(String::new, |location| format!(" found on line \"{location}\""));
    invalid_input(format!(
        "Python Object \"{name}\" of type \"{}\"{location} not suitable for replacement scans.\nMake sure that \
         \"{name}\" is either a pandas.DataFrame, duckdb.DuckDBPyRelation, pyarrow Table, Dataset, \
         RecordBatchReader, Scanner, or NumPy ndarrays with supported format",
        object
            .get_type()
            .name()
            .map_or_else(|_| "object".to_owned(), |name| python::escaped(&name))
    ))
}

/// The object as a table, or the error for one that cannot be read. `declared_types` are the types
/// of the columns of a data frame, INVALID for one to find out.
pub fn table_of(
    object: &Bound<'_, PyAny>,
    name: &str,
    registry: &Arc<SourceRegistry>,
    kind: SourceKind,
    declared_types: Vec<LogicalType>,
) -> Result<TableRef> {
    table_for(object, name, registry, kind, declared_types)?.ok_or_else(|| unsuitable(object, name, None))
}

fn table_for(
    object: &Bound<'_, PyAny>,
    name: &str,
    registry: &Arc<SourceRegistry>,
    kind: SourceKind,
    declared_types: Vec<LogicalType>,
) -> Result<Option<TableRef>> {
    let py = object.py();
    if PANDAS_DATA_FRAME.has_loaded_instance(object)? {
        if is_arrow_backed(object)? {
            return arrow_table(&arrow_of_frame(object)?, name, kind).map(Some);
        }
        return Ok(Some(FrameSource::of_frame(object, declared_types)?.table()));
    }
    if is_relation(object)? {
        return relation_table(object, name, registry).map(Some);
    }
    // A dict, list or array is not asked for Arrow data: a dict subclass can answer the lookup of an
    // attribute with KeyError.
    let is_container = object.is_instance_of::<PyDict>()
        || object.is_instance_of::<PyList>()
        || object.is_instance_of::<PyTuple>()
        || NUMPY_NDARRAY.has_loaded_instance(object)?;
    if !is_container {
        if is_arrow_source(object, name, kind)? {
            return arrow_table(object, name, kind).map(Some);
        }
        if ARROW_MESSAGE_READER.has_loaded_instance(object)? {
            return if kind == SourceKind::Nameless {
                Err(nanoarrow_missing())
            } else {
                Ok(None)
            };
        }
    }
    if PANDAS_SERIES.has_loaded_instance(object)? {
        // A Series of pandas 2 exports no stream. It reads as the column pandas 3 exports, without
        // its index.
        let named = PyDict::new(py);
        named.set_item("name", "value")?;
        let dropped = PyDict::new(py);
        dropped.set_item("drop", true)?;
        let frame = object.call_method("to_frame", (), Some(&named))?.call_method(
            "reset_index",
            (),
            Some(&dropped),
        )?;
        return table_for(&frame, name, registry, kind, Vec::new());
    }
    Ok(columns_of_arrays(object)?.map(|columns| FrameSource::of_arrays(object, columns).table()))
}

/// The scan of the extension that reads Arrow IPC messages, which this engine cannot load.
fn nanoarrow_missing() -> crate::error::Failure {
    Error::new(
        ErrorKind::MissingExtension,
        "The nanoarrow community extension is needed to read the Arrow IPC protocol. \n You can install it with \"INSTALL nanoarrow FROM community;\". \n Then you can load it with \"LOAD nanoarrow;\"",
    )
    .into()
}

pub fn is_arrow_backed(frame: &Bound<'_, PyAny>) -> Result<bool> {
    let Some(class) = PANDAS_ARROW_DTYPE.find(frame.py())? else {
        return Ok(false);
    };
    for dtype in frame.getattr("dtypes")?.try_iter()? {
        if dtype?.is_instance(&class)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn arrow_of_frame<'py>(frame: &Bound<'py, PyAny>) -> Result<Bound<'py, PyAny>> {
    let convert = || -> PyResult<_> {
        frame
            .py()
            .import("pyarrow")?
            .getattr("lib")?
            .getattr("Table")?
            .call_method1("from_pandas", (frame,))
    };
    convert().map_err(|_| {
        invalid_input(
            "The dataframe could not be converted to a pyarrow.lib.Table, because a Python exception occurred.",
        )
    })
}

fn arrow_table(object: &Bound<'_, PyAny>, name: &str, kind: SourceKind) -> Result<TableRef> {
    let what = || ArrowSource::describe(name, kind);
    let source = explained(
        object.py(),
        || format!("reading {} as Arrow data failed", what()),
        || arrow::adapt(object),
    )?;
    Ok(arrow::scan::table_of(ArrowSource::new(
        source.unbind(),
        name,
        kind,
    )))
}

fn is_arrow_source(object: &Bound<'_, PyAny>, name: &str, kind: SourceKind) -> Result<bool> {
    if let Ok(capsule) = object.cast::<PyCapsule>() {
        source::check_stream_capsule(capsule)?;
        return Ok(true);
    }
    // A Dataset or Scanner exports no stream of its own.
    for class in [
        &POLARS_DATA_FRAME,
        &POLARS_LAZY_FRAME,
        &ARROW_SCANNER,
        &ARROW_DATASET,
    ] {
        if class.has_loaded_instance(object)? {
            return Ok(true);
        }
    }
    if ARROW_MESSAGE_READER.has_loaded_instance(object)? {
        return Ok(false);
    }
    explained(
        object.py(),
        || {
            format!(
                "reading {} as Arrow data failed",
                ArrowSource::describe(name, kind)
            )
        },
        || {
            Ok(python::has_attribute(object, "__arrow_c_stream__")?
                || python::has_attribute(object, "__arrow_c_array__")?)
        },
    )
}

/// A relation exists only once its module ran, so the module is looked up, never imported.
fn is_relation(object: &Bound<'_, PyAny>) -> Result<bool> {
    let py = object.py();
    if !python::is_loaded(py, "duckdb._relation")? {
        return Ok(false);
    }
    match py.import("duckdb._relation")?.getattr_opt("DuckDBPyRelation")? {
        Some(class) => Ok(object.is_instance(&class)?),
        None => Ok(false),
    }
}

/// A relation is text and the sources it reads, which mean nothing in another database.
fn relation_table(
    relation: &Bound<'_, PyAny>,
    name: &str,
    registry: &Arc<SourceRegistry>,
) -> Result<TableRef> {
    let refuse = |why: &str| {
        invalid_input(format!(
            "Python Object \"{name}\" of type \"DuckDBPyRelation\" not suitable for replacement scan.\n{why}"
        ))
    };
    let owner = relation.getattr_opt("_con")?;
    // The connection of the relation may be the one that runs this query, so it is not refused.
    let session = owner
        .as_ref()
        .and_then(|owner| owner.cast::<PyConnection>().ok())
        .and_then(|owner| Some((owner, owner.get().session_while_busy().ok()?)));
    let Some((owner, session)) = session else {
        return Err(refuse(
            "The connection the relation was built on is closed, so it cannot be read.",
        ));
    };
    if !Arc::ptr_eq(session.registry(), registry) {
        return Err(refuse(&format!(
            "The relation reads {} and cannot be read on a connection to another database.",
            owner.get().describe_database()?
        )));
    }
    // With the values of the parameters written in, as a source has no way to bind them.
    let sql: String = relation.call_method0("_registry_text")?.extract()?;
    let mut statements = roastedduck_parser::parse(&sql)?;
    let count = statements.len();
    let select = match statements.pop().map(|statement| statement.kind) {
        Some(SqlStatementKind::Select(select)) if count == 1 => select,
        _ => {
            return Err(invalid_input(format!(
                "Expected exactly one SELECT statement, found {count} statements"
            )));
        }
    };
    let mut table = build::subquery_ref(select);
    // The handles of the sources and not the relation, which owns its connection, which can own
    // this table.
    let sources = relation.call_method0("_sources")?;
    table.external_dependency = ExternalDependency::new(Arc::new(sources.unbind()));
    Ok(table)
}

/// The columns of NumPy arrays of one length: an array of one or two dimensions, or a list, tuple or
/// dict of arrays of one.
fn columns_of_arrays<'py>(object: &Bound<'py, PyAny>) -> Result<Option<Bound<'py, PyDict>>> {
    let py = object.py();
    if !python::is_loaded(py, "numpy")? {
        return Ok(None);
    }
    let numbered = |items: Bound<'py, PyAny>| -> Result<Bound<'py, PyDict>> {
        let columns = PyDict::new(py);
        for (index, item) in items.try_iter()?.enumerate() {
            columns.set_item(format!("column{index}"), item?)?;
        }
        Ok(columns)
    };
    if NUMPY_NDARRAY.has_loaded_instance(object)? {
        return match object.getattr("shape")?.len()? {
            1 => {
                let columns = PyDict::new(py);
                columns.set_item("column0", object)?;
                Ok(Some(columns))
            }
            2 => numbered(object.clone()).map(Some),
            _ => Ok(None),
        };
    }
    let mut length = None;
    let mut fits = |item: &Bound<'py, PyAny>| -> Result<bool> {
        if !NUMPY_NDARRAY.has_loaded_instance(item)? {
            return Ok(false);
        }
        let shape = item.getattr("shape")?.cast_into::<PyTuple>()?;
        if shape.len() != 1 {
            return Ok(false);
        }
        let rows: usize = shape.get_item(0)?.extract()?;
        Ok(*length.get_or_insert(rows) == rows)
    };
    if let Ok(columns) = object.cast::<PyDict>() {
        for (_, item) in columns {
            if !fits(&item)? {
                return Ok(None);
            }
        }
        return Ok(Some(columns.clone()));
    }
    if object.is_instance_of::<PyList>() || object.is_instance_of::<PyTuple>() {
        for item in object.try_iter()? {
            if !fits(&item?)? {
                return Ok(None);
            }
        }
        return numbered(object.clone()).map(Some);
    }
    Ok(None)
}
