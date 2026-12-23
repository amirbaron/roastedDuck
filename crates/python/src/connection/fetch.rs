//! Reading the result of `execute()`.

use super::{PyConnection, check_signals};
use crate::arrow;
use crate::engine::result::{Format, StatementResult};
use crate::error::{Result, invalid_input};
use crate::function::{Arguments, Nothing};
use crate::numpy::result as numpy;
use crate::result::ClientResult;
use crate::seam::inline::select_all;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyTuple};
use roastedduck::{ParameterValues, SqlStatement};
use roastedduck_ast::{ColumnDataRef, SqlStatementKind, TableRefKind};
use roastedduck_common::ByteString;
use roastedduck_parser::build;
use roastedduck_planner::deduplicate_columns;
use roastedduck_types::{ColumnDataCollection, DataChunk, LogicalType};
use std::sync::Arc;

type Connection<'py> = Bound<'py, PyConnection>;

/// Runs a fetch that uses up every row; None once they are used up.
fn consume<T>(
    connection: &Connection<'_>,
    fetch: impl FnOnce(&ClientResult) -> Result<T>,
) -> Result<Option<T>> {
    let this = connection.get();
    let _call = this.begin_call(connection.py())?;
    this.open_result()?.consume(fetch)
}

pub fn fetchone<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Option<Bound<'py, PyTuple>>> {
    let this = connection.get();
    let _call = this.begin_call(call.py)?;
    match this.open_result()?.result() {
        Some(result) => result.fetch_one(call.py),
        None => Ok(None),
    }
}

pub fn fetchmany<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Bound<'py, PyList>> {
    let size = call.index_or(0, 1)?;
    let this = connection.get();
    let _call = this.begin_call(call.py)?;
    match this.open_result()?.result() {
        Some(result) => result.fetch_many(call.py, size),
        None => Ok(PyList::empty(call.py)),
    }
}

pub fn fetchall<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Bound<'py, PyList>> {
    let rows = consume(connection, |result| result.fetch_all(call.py))?;
    Ok(rows.unwrap_or_else(|| PyList::empty(call.py)))
}

pub fn fetchnumpy<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Option<Bound<'py, PyDict>>> {
    consume(connection, |result| numpy::fetch_numpy(call.py, result))
}

pub fn fetchdf<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Option<Bound<'py, PyAny>>> {
    let date_as_object = call.flag(0, false)?;
    consume(connection, |result| {
        numpy::fetch_data_frame(call.py, result, None, date_as_object)
    })
}

pub fn fetch_df_chunk<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Option<Bound<'py, PyAny>>> {
    let vectors = call.index_or(0, 1)?;
    let date_as_object = call.flag(1, false)?;
    let this = connection.get();
    let _call = this.begin_call(call.py)?;
    match this.open_result()?.result() {
        Some(result) => numpy::fetch_data_frame(call.py, &result, Some(vectors), date_as_object).map(Some),
        None => Ok(None),
    }
}

pub fn torch<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Option<Bound<'py, PyDict>>> {
    consume(connection, |result| numpy::fetch_torch(call.py, result))
}

pub fn tf<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Option<Bound<'py, PyDict>>> {
    consume(connection, |result| numpy::fetch_tensorflow(call.py, result))
}

pub fn description<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Option<Bound<'py, PyList>>> {
    let this = connection.get();
    let _call = this.begin_call(call.py)?;
    this.result()
        .map(|result| result.description(call.py))
        .transpose()
}

pub fn rowcount<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<i64> {
    let this = connection.get();
    let _call = this.begin_call(call.py)?;
    Ok(this.result().map_or(-1, |result| result.rowcount()))
}

pub fn complete<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    let this = connection.get();
    let _call = this.begin_call(call.py)?;
    if let Some(result) = this.result() {
        result.complete(call.py)?;
    }
    Ok(Nothing)
}

pub fn abort<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    let this = connection.get();
    let _call = this.begin_call(call.py)?;
    if let Some(result) = this.result() {
        result.abort(call.py);
    }
    Ok(Nothing)
}

/// `SELECT *` over rows the client holds. The binder refuses duplicate names, so the statement has
/// its own; the caller keeps the originals.
fn select_rows(rows: Vec<DataChunk>, types: Vec<LogicalType>, names: &[ByteString]) -> SqlStatement {
    let mut expected_names = names.to_vec();
    deduplicate_columns(&mut expected_names);
    let table = build::table_ref(TableRefKind::ColumnData(ColumnDataRef {
        expected_names,
        collection: Some(Box::new(ColumnDataCollection::new(types, rows))),
    }));
    SqlStatement::new(SqlStatementKind::Select(select_all(table)))
}

/// The rows the result of `execute()` still holds as Arrow, read back through a statement over
/// them on this connection; None once they are used up.
pub fn result_as_arrow<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Option<Bound<'py, PyAny>>> {
    let py = call.py;
    let (batch_size, reader) = (call.index(0)?, call.flag(1, false)?);
    let this = connection.get();
    let _call = this.begin_call(py)?;
    // Asked before the result, so that a closed connection reports itself.
    let session = this.session()?;
    let held = this.open_result()?;
    // While CONNECT-ed the engine sends every statement to the remote as text, and one over rows
    // held here has none.
    if py.detach(|| session.lock().is_connected()) {
        return Err(invalid_input(
            "Arrow output on a DB-API result is not available while CONNECT-ed; DISCONNECT first, or use con.sql(query).to_arrow_table() or to_arrow_reader()",
        ));
    }
    // Everything that can refuse does so before the rows are taken, so that a refused call costs
    // no rows. The import is one of them: no Python code runs between the checks and the take.
    if reader {
        arrow::export::check_batch_size(batch_size)?;
    }
    let format = Format::arrow(batch_size)?;
    py.import("pyarrow")?;
    let running = held.result().and_then(|result| result.engine_result());
    py.detach(|| -> Result<()> {
        // The engine refuses an aborted transaction here. A running result keeps its transaction
        // active, so this neither begins nor ends anything the result depends on.
        session.with(|connection| connection.run_in_transaction(true, |_| Ok(())))?;
        // Another open result would refuse the statement over the rows once they are taken; a
        // running result of the DB-API is itself the open one, and the take reads it to its end.
        if running.is_some_and(|result| !result.is_running()) {
            session.check_no_open_result()?;
        }
        Ok(())
    })?;
    let Some(taken) = held.take_rows(py)? else {
        return Ok(None);
    };
    let statement = select_rows(taken.rows, taken.types, &taken.names);
    let result = py.detach(|| -> Result<Arc<StatementResult>> {
        let result = session.submit(statement, ParameterValues::default(), format)?;
        if reader {
            result.settle(&check_signals)?;
        } else {
            result.retain(&check_signals)?;
        }
        Ok(result)
    })?;
    let result = ClientResult::with_names(result, taken.names);
    if reader {
        arrow::export::reader(py, &result).map(Some)
    } else {
        arrow::export::table(py, &result, false).map(Some)
    }
}
