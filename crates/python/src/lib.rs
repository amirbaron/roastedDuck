//! `_duckdb`, the native module of the Python package: duckdb-python's interface over the engine.
//!
//! The package itself is duckdb-python's own Python code, taken as it is. This crate gives it the
//! connection, results, types, scans and functions it calls; `docs/python-bindings.md` has the design.

mod appender;
mod arrow;
mod class;
mod connection;
mod engine;
mod enums;
mod environment;
mod error;
mod files;
mod from_python;
mod function;
mod gil;
mod map;
mod numpy;
mod progress;
mod python;
mod python_udf;
mod replacement_scan;
mod result;
mod rows;
mod scan;
mod seam;
mod shutdown;
mod sqltype;
mod statement;
mod to_python;

/// The entry point the ADBC driver manager looks up in the module's library.
pub use roastedduck_capi::duckdb_adbc_init;

use function::{add, native_functions};
use pyo3::prelude::*;
use roastedduck::Database;

const STATEMENT_TYPES: &[(&str, i64)] = &[
    ("INVALID", 0),
    ("SELECT", 1),
    ("INSERT", 2),
    ("UPDATE", 3),
    ("CREATE", 4),
    ("DELETE", 5),
    ("PREPARE", 6),
    ("EXECUTE", 7),
    ("ALTER", 8),
    ("TRANSACTION", 9),
    ("COPY", 10),
    ("ANALYZE", 11),
    ("VARIABLE_SET", 12),
    ("CREATE_FUNC", 13),
    ("EXPLAIN", 14),
    ("DROP", 15),
    ("EXPORT", 16),
    ("PRAGMA", 17),
    ("VACUUM", 18),
    ("CALL", 19),
    ("SET", 20),
    ("LOAD", 21),
    ("RELATION", 22),
    ("EXTENSION", 23),
    ("LOGICAL_PLAN", 24),
    ("ATTACH", 25),
    ("DETACH", 26),
    ("MULTI", 27),
    ("COPY_DATABASE", 28),
    ("MERGE_INTO", 30),
];

const TOKEN_TYPES: &[(&str, i64)] = &[
    ("identifier", 0),
    ("numeric_const", 1),
    ("string_const", 2),
    ("operator", 3),
    ("keyword", 4),
    ("comment", 5),
];

native_functions! {
    tokenize = c"tokenize" "(query: str) -> list" "Tokenizes a SQL string, returning a list of (position, type) tuples that can be used for e.g., syntax highlighting" => |call| {
        let query = call.text(0)?;
        roastedduck_parser::tokenize(&query)
            .into_iter()
            .map(|token| Ok((token.start, enums::member(call.py, "token_type", token.kind as i64)?)))
            .collect::<PyResult<Vec<_>>>()
            .map_err(Into::into)
    };
    /// nanobind's report of the objects alive at exit, which has no counterpart here.
    set_leak_report = c"_set_leak_report" "(enabled: bool) -> None" "" => |call| {
        call.flag(0, false)?;
        Ok(function::Nothing)
    };
}

fn add_enums(module: &Bound<'_, PyModule>) -> PyResult<()> {
    enums::add(module, "ExplainType", &[("STANDARD", 0), ("ANALYZE", 1)])?;
    enums::add(module, "StatementType", STATEMENT_TYPES)?;
    enums::add(
        module,
        "ExpectedResultType",
        &[("QUERY_RESULT", 0), ("CHANGED_ROWS", 1), ("NOTHING", 2)],
    )?;
    enums::add(
        module,
        "CSVLineTerminator",
        &[("LINE_FEED", 0), ("CARRIAGE_RETURN_LINE_FEED", 1)],
    )?;
    enums::add(
        module,
        "PythonExceptionHandling",
        &[("DEFAULT", 0), ("RETURN_NULL", 1)],
    )?;
    enums::add(module, "RenderMode", &[("ROWS", 0), ("COLUMNS", 1)])
}

fn add_functional(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let functional = PyModule::new(module.py(), "_duckdb._func")?;
    functional.setattr(
        "__doc__",
        "This module contains classes and methods related to functions and udf",
    )?;
    enums::add(&functional, "PythonUDFType", &[("NATIVE", 0), ("ARROW", 1)])?;
    enums::add(
        &functional,
        "FunctionNullHandling",
        &[("DEFAULT", 0), ("SPECIAL", 1)],
    )?;
    class::add_submodule(module, &functional)
}

fn add_facts(module: &Bound<'_, PyModule>) -> error::Result<()> {
    let py = module.py();
    let environment = environment::initialize(py)?;
    module.setattr(
        "__doc__",
        "DuckDB is an embeddable SQL OLAP Database Management System",
    )?;
    module.setattr("__package__", "duckdb")?;
    module.setattr("__version__", Database::library_version().trim_start_matches('v'))?;
    module.setattr(
        "__standard_vector_size__",
        roastedduck_types::STANDARD_VECTOR_SIZE,
    )?;
    module.setattr("__git_revision__", Database::source_id())?;
    module.setattr("__interactive__", environment != environment::Environment::Script)?;
    module.setattr("__jupyter__", environment::is_jupyter())?;
    module.setattr("__formatted_python_version__", environment::python_version(py))?;
    // What our own scripts tell this module from the official one by.
    module.setattr("__rust_engine__", true)?;
    module.setattr("_assertions", cfg!(debug_assertions))?;
    module.setattr("apilevel", "2.0")?;
    module.setattr("threadsafety", 1)?;
    module.setattr("paramstyle", "qmark")?;
    Ok(())
}

#[pymodule]
fn _duckdb(module: &Bound<'_, PyModule>) -> PyResult<()> {
    roastedduck_capi::register_extension_loader();
    add_enums(module)?;
    sqltype::register(module)?;
    add_functional(module)?;
    statement::register(module)?;
    appender::register(module)?;
    seam::register(module)?;
    connection::register(module)?;
    add_facts(module).map_err(|failure| failure.into_python(module.py()))?;
    connection::register_default(module)?;
    connection::functions::add_to_module(module)?;
    error::register(module)?;
    connection::register_connect(module)?;
    add::<tokenize>(module)?;
    arrow::register(module)?;
    add::<set_leak_report>(module)?;
    enums::add(module, "token_type", TOKEN_TYPES)?;
    shutdown::register(module)
}
