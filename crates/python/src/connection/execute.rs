//! Running statements: `execute()`, `executemany()` and what is built on them.

use super::{PyConnection, check_signals, parameters};
use crate::engine::connection::{Prepared, Session};
use crate::engine::result::{Format, StatementResult};
use crate::engine::statements::StatementGroup;
use crate::error::{Result, invalid_input};
use crate::function::Arguments;
use crate::python::{self, text};
use crate::result::relation::RelationResult;
use crate::result::{ClientResult, DbapiResult};
use crate::statement::PyStatement;
use pyo3::prelude::*;
use pyo3::types::{PyList, PySet, PyString};
use roastedduck::{SqlStatement, StatementReturnType, StatementType};
use roastedduck_ast::{SqlStatementKind, TransactionType};
use std::sync::Arc;

/// What a call returns that returns its connection, or None for input without a statement.
type Returned<'py> = Option<Bound<'py, PyConnection>>;

/// The type of a statement as the engine names it, in lower case.
pub fn type_name(kind: StatementType) -> String {
    let name = kind.name();
    name.strip_suffix("_STATEMENT").unwrap_or(name).to_lowercase()
}

/// The statements of the first argument of `execute()`. Parsing a statement needs no GIL and may
/// have to wait for the connection.
fn statements(connection: &PyConnection, query: &Bound<'_, PyAny>) -> Result<StatementGroup> {
    if let Ok(statement) = query.cast::<PyStatement>() {
        let session = &connection.session()?;
        return Ok(StatementGroup::of_statement(
            session,
            statement.get().statement.clone(),
        ));
    }
    let Ok(query) = query.cast::<PyString>() else {
        return Err(invalid_input(
            "Please provide either a DuckDBPyStatement or a string representing the query",
        ));
    };
    let sql = python::string(query)?;
    let session = &connection.session()?;
    query.py().detach(|| StatementGroup::new(session, &sql, true))
}

fn is_rollback(statement: Option<&SqlStatement>) -> bool {
    statement.is_some_and(|statement| {
        matches!(&statement.kind, SqlStatementKind::Transaction(info) if info.transaction_type == TransactionType::Rollback)
    })
}

/// Whether a statement expanded to none, which leaves parameters unused without the engine
/// noticing.
fn expanded_to_nothing(result: &StatementResult) -> bool {
    result.metadata_if_available().is_some_and(|metadata| {
        metadata.return_type == StatementReturnType::Nothing && metadata.names.is_empty()
    })
}

impl PyConnection {
    /// Makes way for the next statement. The result is dropped even when running it to its end
    /// raises, so that the error is reported once.
    fn supersede_result(&self, py: Python<'_>, cancel: bool) -> Result<()> {
        let Some(result) = self.result() else {
            return Ok(());
        };
        let superseded = if cancel {
            result.abort(py);
            Ok(())
        } else {
            result.supersede(py)
        };
        drop(result);
        self.set_result(None);
        superseded
    }

    /// Runs every statement but the last, which it returns.
    fn run_all_but_last(
        &self,
        py: Python<'_>,
        statements: &mut StatementGroup,
        supersede: bool,
    ) -> Result<Option<SqlStatement>> {
        if supersede {
            // A rollback discards what the open result would still write, so running that first
            // could only fail the rollback.
            let rollback = py.detach(|| Ok::<_, crate::error::Failure>(is_rollback(statements.first()?)))?;
            self.supersede_result(py, rollback)?;
        }
        py.detach(|| match statements.next()? {
            Some(statement) => statements.run_all_but_last(statement, &check_signals),
            None => Ok(None),
        })
    }

    fn keep_result(&self, result: Option<Arc<StatementResult>>, changed_rows: Option<i64>) -> Result<bool> {
        let Some(result) = result else {
            return Ok(false);
        };
        let mut result = ClientResult::new(result);
        if let Some(rows) = changed_rows {
            result = result.with_changed_rows(rows);
        }
        self.set_result(Some(DbapiResult::new(result)?));
        Ok(true)
    }

    pub fn execute(&self, query: &Bound<'_, PyAny>, parameters: Option<&Bound<'_, PyAny>>) -> Result<bool> {
        let py = query.py();
        let _call = self.begin_call(py)?;
        let mut statements = statements(self, query)?;
        let session = self.session()?;
        let given = parameters::is_given(parameters)?;
        let last = self.run_all_but_last(py, &mut statements, true)?;
        let result = match last {
            None if given => return Err(py.detach(|| statements.refuse_parameters())),
            None => None,
            Some(statement) => {
                let values = parameters::parameter_values(parameters, None)?;
                Some(py.detach(|| -> Result<_> {
                    let result = session.submit(statement, values, Format::Chunks)?;
                    if given && expanded_to_nothing(&result) {
                        let refusal = statements.refuse_parameters();
                        result.close();
                        return Err(refusal);
                    }
                    statements.release_if_replaced(&result);
                    result.settle(&check_signals)?;
                    Ok(result)
                })?)
            }
        };
        let result = py.detach(|| statements.choose(result));
        self.keep_result(result, None)
    }

    fn execute_many(&self, query: &Bound<'_, PyAny>, parameters: Option<&Bound<'_, PyAny>>) -> Result<bool> {
        let py = query.py();
        let _call = self.begin_call(py)?;
        let mut statements = statements(self, query)?;
        let session = self.session()?;
        let has_statement = py.detach(|| Ok::<_, crate::error::Failure>(statements.first()?.is_some()))?;
        let sets = match parameters {
            None => Some(Vec::new()),
            Some(parameters) if python::is_list_like(parameters)? => {
                Some(parameters.try_iter()?.collect::<PyResult<Vec<_>>>()?)
            }
            Some(_) => None,
        };
        // Input without a statement returns nothing, as `execute()` does, so only a query has
        // parameter sets to check.
        if has_statement {
            match &sets {
                None => {
                    return Err(invalid_input(
                        "executemany requires a list of parameter sets to be provided",
                    ));
                }
                Some(sets) if sets.is_empty() => {
                    return Err(invalid_input(
                        "executemany requires a non-empty list of parameter sets to be provided",
                    ));
                }
                Some(_) => {}
            }
        }
        let mut given = sets.is_none();
        for set in sets.iter().flatten() {
            // Every set is asked, so that a length that raises does so before anything runs.
            given |= parameters::is_given(Some(set).filter(|set| !set.is_none()))?;
        }
        let last = self.run_all_but_last(py, &mut statements, true)?;
        let Some(last) = last else {
            if given {
                return Err(py.detach(|| statements.refuse_parameters()));
            }
            let result = py.detach(|| statements.choose(None));
            return self.keep_result(result, None);
        };
        let prepared = py.detach(|| session.prepare(last))?;
        let mut result = None;
        let mut changed_rows = -1;
        for set in sets.iter().flatten() {
            let latest = run_prepared(&session, &prepared, set, &mut statements)?;
            let changed = latest.changed_rows()?;
            if changed >= 0 {
                changed_rows = changed_rows.max(0) + changed;
            }
            let replaced = result.replace(latest);
            py.detach(|| drop(replaced));
        }
        // The rows are those of the statement chosen, the count that of the prepared one.
        let result = py.detach(|| statements.choose(result));
        self.keep_result(result, Some(changed_rows))
    }

    /// Runs one statement without parameters.
    fn run_text(&self, py: Python<'_>, sql: &str) -> Result<()> {
        self.execute(&PyString::new(py, sql), None).map(|_| ())
    }
}

fn run_prepared(
    session: &Arc<Session>,
    prepared: &Prepared,
    parameters: &Bound<'_, PyAny>,
    statements: &mut StatementGroup,
) -> Result<Arc<StatementResult>> {
    let parameters = Some(parameters).filter(|parameters| !parameters.is_none());
    let given = parameters::is_given(parameters)?;
    // A statement the engine expands has no parameters of its own to count. It refuses them when
    // it expands into several, and the check below when it expands to none.
    let count = prepared.statement.parameter_count();
    let expected = (count > 0 || prepared.statement.metadata_available()).then_some(count);
    let values = parameters::parameter_values(parameters, expected)?;
    crate::gil::without(|| {
        let result = session.submit_prepared(prepared, &values, Format::Chunks)?;
        if given && expanded_to_nothing(&result) {
            let refusal = statements.refuse_parameters();
            result.close();
            return Err(refusal);
        }
        statements.release_if_replaced(&result);
        result.retain(&check_signals)?;
        Ok(result)
    })
}

fn returned<'py>(connection: &Bound<'py, PyConnection>, has_result: bool) -> Returned<'py> {
    has_result.then(|| connection.clone())
}

pub fn execute<'py>(
    connection: &Bound<'py, PyConnection>,
    call: &Arguments<'_, 'py>,
) -> Result<Returned<'py>> {
    let has_result = connection.get().execute(&call.object(0), call.some(1))?;
    Ok(returned(connection, has_result))
}

pub fn executemany<'py>(
    connection: &Bound<'py, PyConnection>,
    call: &Arguments<'_, 'py>,
) -> Result<Returned<'py>> {
    let has_result = connection.get().execute_many(&call.object(0), call.some(1))?;
    Ok(returned(connection, has_result))
}

fn run_and_return<'py>(connection: &Bound<'py, PyConnection>, sql: &str) -> Result<Bound<'py, PyConnection>> {
    connection.get().run_text(connection.py(), sql)?;
    Ok(connection.clone())
}

pub fn begin<'py>(
    connection: &Bound<'py, PyConnection>,
    _: &Arguments<'_, 'py>,
) -> Result<Bound<'py, PyConnection>> {
    run_and_return(connection, "BEGIN TRANSACTION")
}

pub fn commit<'py>(
    connection: &Bound<'py, PyConnection>,
    _: &Arguments<'_, 'py>,
) -> Result<Bound<'py, PyConnection>> {
    let session = connection.get().session()?;
    if connection.py().detach(|| session.lock().is_auto_commit()) {
        return Ok(connection.clone());
    }
    run_and_return(connection, "COMMIT")
}

pub fn rollback<'py>(
    connection: &Bound<'py, PyConnection>,
    _: &Arguments<'_, 'py>,
) -> Result<Bound<'py, PyConnection>> {
    run_and_return(connection, "ROLLBACK")
}

pub fn checkpoint<'py>(
    connection: &Bound<'py, PyConnection>,
    _: &Arguments<'_, 'py>,
) -> Result<Bound<'py, PyConnection>> {
    run_and_return(connection, "CHECKPOINT")
}

pub fn extract_statements<'py>(
    connection: &Bound<'py, PyConnection>,
    call: &Arguments<'_, 'py>,
) -> Result<Bound<'py, PyList>> {
    let session = connection.get().session()?;
    let sql = call.text(0)?;
    let parsed = call.py.detach(|| -> Result<_> {
        let mut statements = StatementGroup::new(&session, &sql, false)?;
        let mut parsed = Vec::new();
        while let Some(statement) = statements.next()? {
            parsed.push(statement);
        }
        Ok(parsed)
    })?;
    let list = PyList::empty(call.py);
    for statement in parsed {
        list.append(PyStatement { statement })?;
    }
    Ok(list)
}

pub fn get_table_names<'py>(
    connection: &Bound<'py, PyConnection>,
    call: &Arguments<'_, 'py>,
) -> Result<Bound<'py, PySet>> {
    let session = connection.get().session()?;
    let (sql, qualified) = (call.text(0)?, call.flag(1, false)?);
    let names = call
        .py
        .detach(|| session.lock().table_names(sql.as_bytes(), qualified))?;
    let set = PySet::empty(call.py)?;
    for name in names {
        set.add(text(call.py, &name)?)?;
    }
    Ok(set)
}

/// The text of the statement alone, without what ends it: it gets embedded in a larger one.
fn own_text(statement: &SqlStatement) -> &[u8] {
    let whole = statement.query.as_bytes();
    let start = statement.location as usize;
    let mut own = whole
        .get(start..start.saturating_add(statement.length as usize))
        .unwrap_or(whole);
    while let Some((b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b';', rest)) = own.split_last() {
        own = rest;
    }
    own
}

/// Runs every statement but the last for the relational layer, which gets the last one's text to
/// embed.
pub fn prepare_script<'py>(
    connection: &Bound<'py, PyConnection>,
    call: &Arguments<'_, 'py>,
) -> Result<Bound<'py, pyo3::types::PyTuple>> {
    let py = call.py;
    let this = connection.get();
    this.check_open()?;
    let with_statement = call.flag(2, false)?;
    let mut statements = statements(this, &call.object(0))?;
    let last = this.run_all_but_last(py, &mut statements, false)?;
    if last.is_none() && parameters::is_given(call.some(1))? {
        return Err(py.detach(|| statements.refuse_parameters()));
    }
    let kept = py.detach(|| statements.choose(None));
    // The group's parser keeps the settings it started with. After an earlier statement, a SET
    // for one, the text can parse to something else than the statement parsed here.
    let earlier_ran = kept.is_some();
    // One that returns no rows only stands in for a last statement that returns none.
    let kept = match kept {
        Some(kept) if kept.metadata()?.return_type == StatementReturnType::QueryResult => {
            Some(RelationResult::new(kept))
        }
        _ => None,
    };
    let mut items = vec![crate::function::returned(py, kept)?];
    match last {
        None => {
            let fields = if with_statement { 3 } else { 2 };
            items.extend((0..fields).map(|_| py.None().into_bound(py)));
        }
        Some(last) => {
            items.push(text(py, own_text(&last))?.into_any());
            items.push(PyString::new(py, &type_name(last.statement_type())).into_any());
            if with_statement {
                let statement = (!earlier_ran).then_some(PyStatement { statement: last });
                items.push(crate::function::returned(py, statement)?);
            }
        }
    }
    Ok(pyo3::types::PyTuple::new(py, items)?)
}
