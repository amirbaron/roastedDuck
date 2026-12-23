//! Where the client runs: a script, an interactive interpreter or a notebook.

use crate::engine::connection::Session;
use crate::error::Result;
use crate::progress;
use crate::python::is_loaded;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Environment {
    Script,
    Interactive,
    Notebook,
}

static ENVIRONMENT: OnceLock<Environment> = OnceLock::new();

fn detect(py: Python<'_>) -> Result<Environment> {
    // Only the main module of an interactive interpreter has no file.
    if py.import("__main__")?.hasattr("__file__")? {
        return Ok(Environment::Script);
    }
    if !is_loaded(py, "IPython")? {
        return Ok(Environment::Interactive);
    }
    let Ok(shell) = py
        .import("IPython")
        .and_then(|module| module.getattr("get_ipython"))
    else {
        return Ok(Environment::Interactive);
    };
    let shell = shell.call0()?;
    if !shell.hasattr("config")? {
        return Ok(Environment::Interactive);
    }
    Ok(
        if shell
            .getattr("config")?
            .cast::<PyDict>()?
            .contains("IPKernelApp")?
        {
            Environment::Notebook
        } else {
            Environment::Interactive
        },
    )
}

/// Detected once, when the module is imported.
pub fn initialize(py: Python<'_>) -> Result<Environment> {
    let found = detect(py)?;
    Ok(*ENVIRONMENT.get_or_init(|| found))
}

fn current() -> Environment {
    ENVIRONMENT.get().copied().unwrap_or(Environment::Script)
}

pub fn is_interactive() -> bool {
    current() != Environment::Script
}

pub fn is_jupyter() -> bool {
    current() == Environment::Notebook
}

/// The version of Python as `3.13`.
pub fn python_version(py: Python<'_>) -> String {
    let version = py.version_info();
    format!("{}.{}", version.major, version.minor)
}

/// What the `duckdb_api` setting says, which the user agent carries.
pub fn user_agent(py: Python<'_>) -> String {
    let suffix = if is_jupyter() { " jupyter" } else { "" };
    format!("python/{}{suffix}", python_version(py))
}

/// The settings of a new connection that depend on where the client runs.
pub fn prepare(py: Python<'_>, session: &Session) -> Result<()> {
    if is_interactive() {
        progress::enable(py, session, is_jupyter())?;
    }
    Ok(())
}
