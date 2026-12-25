//! Python objects as views of a connection, and appending a `DataFrame` to a table.

use super::{PyConnection, check_signals, lock};
use crate::arrow::source::{ArrowSource, SourceKind};
use crate::engine::connection::Session;
use crate::error::{Result, invalid_input};
use crate::function::Arguments;
use crate::python;
use crate::seam::source::{self, SourceHandle};
use crate::seam::{names, view};
use crate::sqltype::PySqlType;
use pyo3::prelude::*;
use pyo3::types::PyString;
use roastedduck_ast::QualifiedName;
use roastedduck_common::{Error, ErrorKind};
use roastedduck_types::LogicalType;
use roastedduck_types::identifier::sql_identifier_bytes;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

type Connection<'py> = Bound<'py, PyConnection>;

/// How many names are remembered, so that a long session does not grow this without bound.
const REMEMBERED: usize = 4096;

/// The view a `DataFrame` is appended through.
const APPENDED: &str = "__append_df";

/// The names `register()` gave a view on this connection.
#[derive(Default)]
pub struct RegisteredNames {
    names: HashSet<String>,
    order: VecDeque<String>,
}

impl RegisteredNames {
    fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    fn remember(&mut self, name: &str) {
        if !self.names.insert(name.to_owned()) {
            return;
        }
        self.order.push_back(name.to_owned());
        if self.order.len() > REMEMBERED
            && let Some(oldest) = self.order.pop_front()
        {
            self.names.remove(&oldest);
        }
    }
}

fn is_registered(session: &Session, name: &str) -> Result<bool> {
    Ok(session.with_claimed(|connection| {
        connection.run_in_transaction(true, |context| view::is_registered(context, name.as_bytes()))
    })?)
}

impl PyConnection {
    fn register_view(&self, py: Python<'_>, name: &str, source: &SourceHandle) -> Result<()> {
        let session = self.session()?;
        let sql = format!("SELECT * FROM {}", names::quote(source.name().as_bytes()));
        py.detach(|| -> Result<()> {
            // Held from the check to the change, so that no result opens in between.
            let _claim = session.claim()?;
            session.check_no_open_result()?;
            // Only a view `register()` made is replaced: one the user made fails the create.
            let request = view::ViewRequest {
                name: &QualifiedName::new(name),
                sql: &sql,
                temporary: true,
                replace: is_registered(&session, name)?,
                registered: true,
            };
            let statement = session
                .with_claimed(|connection| view::statement(connection, session.registry(), &request, None))?;
            session.run_claimed(statement, &check_signals)
        })?;
        // Only now, so that a failed `register()` leaves `unregister()` of the name without effect.
        lock(&self.registered).remember(name);
        Ok(())
    }

    fn register_object(
        &self,
        name: &str,
        object: &Bound<'_, PyAny>,
        declared_types: Vec<LogicalType>,
    ) -> Result<()> {
        self.session()?;
        let source = source::register_object(self, object, name, declared_types)?;
        self.register_view(object.py(), name, source.get())
    }
}

pub fn register<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Connection<'py>> {
    let name = call.text(0)?;
    connection
        .get()
        .register_object(&name, &call.object(1), Vec::new())?;
    Ok(connection.clone())
}

pub fn register_declared<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Connection<'py>> {
    let name = call.text(0)?;
    let frame = data_frame(call, 1)?;
    let types = call.list(2)?;
    let columns = frame.getattr("columns")?.len()?;
    if types.len() != columns {
        return Err(invalid_input(format!(
            "declared types: {} types given for a DataFrame of {columns} columns",
            types.len()
        )));
    }
    let types = types
        .iter()
        .map(|kind| {
            if kind.is_none() {
                return Ok(LogicalType::INVALID);
            }
            Ok(kind.cast::<PySqlType>()?.get().0.clone())
        })
        .collect::<Result<_>>()?;
    connection.get().register_object(&name, &frame, types)?;
    Ok(connection.clone())
}

pub fn register_arrow_source<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Connection<'py>> {
    let name = call.text(0)?;
    let session = connection.get().session()?;
    let source = ArrowSource::new(call.object(1).unbind(), &name, SourceKind::Registered);
    let table = crate::arrow::scan::table_of(source);
    let handle = SourceHandle::of_table(&session, table, &name)?;
    connection.get().register_view(call.py, &name, &handle)?;
    Ok(connection.clone())
}

/// A pandas `DataFrame` argument.
fn data_frame<'py>(call: &Arguments<'_, 'py>, index: usize) -> Result<Bound<'py, PyAny>> {
    let value = call.object(index);
    if python::PANDAS_DATA_FRAME.has_loaded_instance(&value)? {
        return Ok(value);
    }
    Err(call.mismatch())
}

pub fn unregister<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Connection<'py>> {
    let name = call.text(0)?;
    let this = connection.get();
    let session = this.session()?;
    let key = name.to_lowercase();
    let owned = lock(&this.owned_sources).contains_key(&key);
    let known = owned || lock(&this.registered).contains(&name);
    let done = call.py.detach(|| drop_view(&session, &name, owned, known))?;
    if done && owned {
        let released = lock(&this.owned_sources).remove(&key);
        drop(released);
    }
    Ok(connection.clone())
}

/// Drops the view of a registered object; false when the name was left alone.
fn drop_view(session: &Arc<Session>, name: &str, owned: bool, known: bool) -> Result<bool> {
    let _claim = session.claim()?;
    match session.check_no_open_result() {
        // A name this connection did not register here, such as a view renamed in SQL, is asked of
        // the catalog only when that disturbs nothing.
        Err(error) if !known && error.kind() == ErrorKind::ResourceInUse => return Ok(false),
        checked => checked?,
    }
    let quoted = names::quote(name.as_bytes());
    // The catalog says whether `register()` made the view, so one the user dropped, or one a
    // rolled back transaction took away, is no error.
    let sql = if is_registered(session, name)? {
        // Named in the temporary schema, so that a stored view of the name is never the one dropped.
        format!("DROP VIEW IF EXISTS temp.main.{quoted}")
    } else if owned {
        format!("DROP VIEW IF EXISTS {quoted}")
    } else {
        return Ok(true);
    };
    let statement = session
        .with_claimed(|connection| connection.parse_query(sql.as_bytes()))?
        .pop()
        .ok_or_else(|| Error::internal("No DROP VIEW statement"))?;
    session.run_claimed(statement, &check_signals)?;
    Ok(true)
}

/// The type of the table column each column of the frame goes to: by position, or by the name
/// the INSERT matches. One without a column has none, and the INSERT reports it.
fn target_types(
    table: &[(roastedduck_common::ByteString, LogicalType)],
    frame: &[String],
    by_name: bool,
) -> Vec<LogicalType> {
    frame
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let column = if by_name {
                table.iter().find(|(column, _)| column.eq_ignore_ascii_case(name))
            } else {
                table.get(index)
            };
            column.map_or(LogicalType::INVALID, |(_, kind)| kind.clone())
        })
        .collect()
}

pub fn append<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Connection<'py>> {
    let py = call.py;
    let table = call.text(0)?;
    let frame = data_frame(call, 1)?;
    let by_name = call.flag(2, false)?;
    let this = connection.get();
    let columns = frame
        .getattr("columns")?
        .try_iter()?
        .map(|column| python::string(&column?.str()?))
        .collect::<Result<Vec<_>>>()?;
    let session = this.open_session()?;
    let name = QualifiedName::new(table.as_str());
    let known = py.detach(|| {
        session.with(|connection| {
            connection.run_in_transaction(true, |context| names::insertable_columns(context, &name))
        })
    })?;
    let types = if known.is_empty() {
        Vec::new()
    } else {
        target_types(&known, &columns, by_name)
    };
    let source = source::register_object(this, &frame, APPENDED, types)?;
    this.register_view(py, APPENDED, source.get())?;
    let identifier =
        |name: &str| String::from_utf8_lossy(&sql_identifier_bytes(name.as_bytes())).into_owned();
    let mut listed = String::new();
    if by_name {
        let columns: Vec<_> = columns.iter().map(|column| identifier(column)).collect();
        listed = format!("({})", columns.join(", "));
    }
    let sql = format!(
        "INSERT INTO {} {listed} SELECT * FROM {APPENDED}",
        identifier(&table)
    );
    this.execute(PyString::new(py, &sql).as_any(), None)?;
    Ok(connection.clone())
}
