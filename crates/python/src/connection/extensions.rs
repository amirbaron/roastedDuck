//! Extensions and profiling.

use super::{PyConnection, check_signals};
use crate::error::{Result, invalid_input};
use crate::function::{Arguments, Nothing};
use crate::python::{self, text};
use pyo3::prelude::*;
use pyo3::types::PyString;
use roastedduck::SqlStatement;
use roastedduck_ast::{LoadInfo, LoadType, OnCreateConflict, SqlStatementKind};
use roastedduck_common::ByteString;

type Connection<'py> = Bound<'py, PyConnection>;

pub fn install_extension<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    // Before the texts: an argument of a wrong type is refused whatever the others hold.
    let force = call.flag(1, false)?;
    let session = connection.get().session()?;
    let string = |index: usize| -> Result<Option<String>> {
        call.some(index)
            .map(|value| python::string(&value.str()?))
            .transpose()
    };
    if call.some(2).is_some() && call.some(3).is_some() {
        return Err(invalid_input(
            "Both 'repository' and 'repository_url' are set which is not allowed, please pick one or the other",
        ));
    }
    let named = string(2)?;
    let is_alias = named.is_some();
    let repository = match named {
        Some(repository) => Some(repository),
        None => string(3)?,
    };
    if repository.as_ref().is_some_and(String::is_empty) {
        return Err(invalid_input(
            "The provided 'repository' or 'repository_url' can not be empty!",
        ));
    }
    let version = string(4)?;
    if version.as_ref().is_some_and(String::is_empty) {
        return Err(invalid_input("The provided 'version' can not be empty!"));
    }
    let statement = SqlStatement::new(SqlStatementKind::Load(LoadInfo {
        filename: call.text(0)?.into(),
        load_type: if force {
            LoadType::ForceInstall
        } else {
            LoadType::Install
        },
        repository: repository.unwrap_or_default().into(),
        version: version.unwrap_or_default().into(),
        repo_is_alias: is_alias,
        alias: ByteString::default(),
        repository_url: String::new(),
        public_keys: Vec::new(),
        on_conflict: OnCreateConflict::ErrorOnConflict,
        missing_ok: false,
        load_after_install: false,
    }));
    call.py.detach(|| session.run(statement, &check_signals))?;
    Ok(Nothing)
}

pub fn load_extension<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    let extension = call.text(0)?;
    let this = connection.get();
    let _call = this.begin_call(call.py)?;
    let session = this.session()?;
    call.py.detach(|| {
        session.with(|connection| {
            // Loading must not end a result that is open.
            connection.verify_no_open_result()?;
            connection.load_extension(&extension)
        })
    })?;
    Ok(Nothing)
}

const PROFILE_FORMATS: [&str; 7] = ["html", "json", "graphviz", "default", "mermaid", "text", "yaml"];

pub fn get_profiling_information<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Bound<'py, PyString>> {
    let format = call.text_or(0, "json")?;
    if !PROFILE_FORMATS.contains(&format.as_str()) {
        return Err(invalid_input(format!(
            "Invalid ProfilerPrintFormat string: {format}. Valid options are: query_tree, json, query_tree_optimizer, no_output, html, graphviz."
        )));
    }
    let session = connection.get().session()?;
    let profile = call.py.detach(|| session.lock().profiling_information(&format))?;
    Ok(text(call.py, &profile)?)
}

pub fn enable_profiling<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    let session = connection.get().session()?;
    call.py.detach(|| session.lock().enable_profiling());
    Ok(Nothing)
}

pub fn disable_profiling<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    let session = connection.get().session()?;
    call.py.detach(|| session.lock().disable_profiling());
    Ok(Nothing)
}
