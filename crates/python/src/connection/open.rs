//! `connect()` and the default connection's functions.

use super::{DefaultConnection, PyConnection, default};
use crate::engine::connection::Session;
use crate::environment;
use crate::error::{Result, invalid_input};
use crate::function::{Nothing, add, native_functions};
use crate::python::{self, PATH};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString};
use roastedduck::{AccessMode, Config, ConfigurationSnapshot, Database, InstanceCache};
use roastedduck_function::ExtensionOption;
use roastedduck_types::{LogicalType, Value};
use std::sync::LazyLock;

static INSTANCES: LazyLock<InstanceCache> = LazyLock::new(InstanceCache::default);

/// The settings of the client's scans, which every database it opens has.
fn client_options() -> [ExtensionOption; 3] {
    [
        ExtensionOption::new(
            "pandas_analyze_sample",
            "The maximum number of rows to sample when analyzing a pandas object column.",
            LogicalType::UBIGINT,
            Value::ubigint(1000),
        ),
        ExtensionOption::new(
            "python_enable_replacements",
            "Whether variables visible to the current stack should be used for replacement scans.",
            LogicalType::BOOLEAN,
            Value::boolean(true),
        ),
        ExtensionOption::new(
            "python_scan_all_frames",
            "If set, restores the old behavior of scanning all preceding frames to locate the referenced variable.",
            LogicalType::BOOLEAN,
            Value::boolean(false),
        ),
    ]
}

fn text_of(value: &Bound<'_, PyAny>) -> Result<String> {
    python::string(&value.str()?)
}

fn configuration(
    py: Python<'_>,
    read_only: bool,
    options: &Bound<'_, PyDict>,
) -> Result<ConfigurationSnapshot> {
    let mut configuration = ConfigurationSnapshot::from(Config::default());
    if read_only {
        configuration.config_mut().access_mode = AccessMode::ReadOnly;
    }
    for option in client_options() {
        configuration.add_extension_option(option);
    }
    let mut values = Vec::new();
    for (name, value) in options.iter() {
        // A value may be a number or a bool: the engine casts its text.
        values.push((text_of(&name)?, text_of(&value)?));
    }
    values.retain(|(name, _)| !name.eq_ignore_ascii_case("duckdb_api"));
    values.push(("duckdb_api".to_owned(), environment::user_agent(py)));
    for (name, value) in values {
        configuration
            .config_mut()
            .set_option_by_name(&name, Value::varchar(value))?;
    }
    Ok(configuration)
}

/// What the client adds to a database it opens: the scan that finds Python objects by name, and
/// the table functions that read them.
fn add_scans(database: &Database) -> roastedduck::Result<()> {
    database.add_replacement_scan(crate::replacement_scan::scan());
    let mut connection = database.connect()?;
    connection.replace_table_function_set(crate::map::functions())?;
    connection.replace_table_function_set(crate::scan::functions())?;
    for functions in crate::arrow::scan::functions() {
        connection.replace_table_function_set(functions)?;
    }
    Ok(())
}

impl PyConnection {
    /// A new connection of an open database.
    pub(super) fn connect_to(py: Python<'_>, database: Database) -> Result<Self> {
        let session = py.detach(|| database.connect().map(Session::new))?;
        Ok(Self::opened(session, database))
    }
}

pub fn connect<'py>(
    py: Python<'py>,
    path: &str,
    read_only: bool,
    options: &Bound<'py, PyDict>,
) -> Result<Bound<'py, PyConnection>> {
    let configuration = configuration(py, read_only, options)?;
    let database = py.detach(|| INSTANCES.get_or_create(path.as_bytes(), &configuration, add_scans))?;
    let connection = PyConnection::connect_to(py, database)?;
    environment::prepare(py, &*connection.session()?)?;
    Ok(Bound::new(py, connection)?)
}

fn path_text(path: &Bound<'_, PyAny>) -> Result<String> {
    if path.is_instance_of::<PyString>() || PATH.has_instance(path)? {
        return text_of(path);
    }
    Err(invalid_input(format!(
        "Please provide either a str or a pathlib.Path, not {}",
        path.get_type().str()?
    )))
}

native_functions! {
    default_connection = c"default_connection" "() -> _duckdb.DuckDBPyConnection" "Retrieve the connection currently registered as the default to be used by the module" => |call| {
        default(call.py)
    };
    set_default_connection = c"set_default_connection" "(connection: _duckdb.DuckDBPyConnection) -> None" "Register the provided connection as the default to be used by the module" => |call| {
        DefaultConnection::set(call.instance::<PyConnection>(0)?);
        Ok(Nothing)
    };
    connect_ = c"connect" "(database: object = ':memory:', read_only: bool = False, config: dict = {}) -> _duckdb.DuckDBPyConnection" "Create a DuckDB database instance. Can take a database file name to read/write persistent data and a read_only flag if no changes are desired" => |call| {
        let read_only = call.flag(1, false)?;
        let options = call.dict(2)?.unwrap_or_else(|| PyDict::new(call.py));
        let path = match call.given(0) {
            Some(path) => path_text(path)?,
            None => ":memory:".to_owned(),
        };
        if !path.eq_ignore_ascii_case(":default:") {
            return connect(call.py, &path, read_only, &options);
        }
        if read_only || !options.is_empty() {
            return Err(invalid_input(
                "Default connection fetching is only allowed without additional options",
            ));
        }
        default(call.py)
    };
}

pub fn register_default(module: &Bound<'_, PyModule>) -> PyResult<()> {
    add::<default_connection>(module)?;
    add::<set_default_connection>(module)
}

pub fn register_connect(module: &Bound<'_, PyModule>) -> PyResult<()> {
    add::<connect_>(module)
}
