//! The methods of a connection that only the relational layer calls.

use super::source::{SourceHandle, register_object};
use super::{check, names, view};
use crate::connection::{PyConnection, check_signals, parameter_value, parameter_values, type_name};
use crate::engine::connection::Session;
use crate::engine::result::Format;
use crate::engine::statements::StatementGroup;
use crate::engine::tables::function_call;
use crate::error::{Result, invalid_input};
use crate::function::{Arguments, Nothing};
use crate::map::{self, MapFunction};
use crate::python::text;
use crate::result::relation::{RelationResult, require_format, return_type_name};
use crate::result::unique_names;
use crate::rows::{Rejected, Rows, cast_to_column};
use crate::sqltype::{self, PySqlType};
use crate::statement::PyStatement;
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString, PyTuple};
use roastedduck::SqlStatement;
use roastedduck_ast::{
    ColumnDataRef, ExpressionType, ParsedExpression, ParsedExpressionKind, SubqueryExpression, SubqueryType,
    TableRef, TableRefKind,
};
use roastedduck_common::Error;
use roastedduck_parser::build;
use roastedduck_planner::function_binder::{max_logical_type, normalize_type};
use roastedduck_types::{ColumnDataCollection, LogicalType, LogicalTypeId, Value};
use std::any::Any;
use std::sync::Arc;

type Connection<'py> = Bound<'py, PyConnection>;

fn parse_one(session: &Arc<Session>, sql: &str, aborts_transaction: bool) -> Result<SqlStatement> {
    let mut statements = StatementGroup::new(session, sql, aborts_transaction)?;
    let mut parsed = Vec::new();
    while let Some(statement) = statements.next()? {
        parsed.push(statement);
    }
    let count = parsed.len();
    match parsed.pop() {
        Some(statement) if count == 1 => Ok(statement),
        _ => Err(invalid_input(format!(
            "Expected exactly one SQL statement, found {count}"
        ))),
    }
}

pub fn statement_count<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<usize> {
    let sql = call.text(0)?;
    let session = connection.get().open_session()?;
    call.py.detach(|| {
        let mut statements = StatementGroup::new(&session, &sql, false)?;
        let mut count = 0;
        while statements.next()?.is_some() {
            count += 1;
        }
        Ok(count)
    })
}

pub fn check_text<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<usize> {
    let (sql, shape) = (call.text(0)?, call.text(1)?);
    let session = connection.get().open_session()?;
    call.py.detach(|| check::check_text(&session, &sql, &shape))
}

pub fn bind<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Bound<'py, PyTuple>> {
    let py = call.py;
    let [capture, with_type, with_writes] = [1, 2, 3].map(|index| call.flag(index, false));
    let (capture, with_type, with_writes) = (capture?, with_type?, with_writes?);
    let session = connection.get().open_session()?;
    let values = call
        .some(4)
        .map(|values| parameter_values(Some(values), None))
        .transpose()?;
    let sql = call.object(0);
    let parsed = match sql.cast::<PyStatement>() {
        // A statement parsed earlier is copied, not parsed again.
        Ok(statement) => Ok(statement.get().statement.clone()),
        Err(_) => Err(crate::python::string(sql.cast::<PyString>()?)?),
    };
    let (kind, signature, tables) = py.detach(|| -> Result<_> {
        let statement = parsed.or_else(|sql| parse_one(&session, &sql, false))?;
        let kind = statement.statement_type();
        let (signature, tables) = session.bind(statement, values.as_ref())?;
        Ok((kind, signature, tables))
    })?;

    let result = PyList::empty(py);
    let names = PyList::empty(py);
    for name in &signature.names {
        names.append(text(py, name)?)?;
    }
    result.append(names)?;
    result.append(PyList::new(
        py,
        signature.types.iter().map(|kind| PySqlType(kind.clone())),
    )?)?;
    let mut ordered = signature.parameters;
    ordered.sort_by_key(|parameter| parameter.index);
    let parameters = PyList::empty(py);
    for parameter in ordered {
        parameters.append((text(py, &parameter.identifier)?, PySqlType(parameter.ty)))?;
    }
    result.append(parameters)?;
    result.append(return_type_name(signature.properties.return_type))?;
    result.append(signature.metadata_deferred)?;
    if capture {
        let captured = PyList::empty(py);
        for (name, table) in tables {
            let subject = String::from_utf8_lossy(&name).into_owned();
            let handle = SourceHandle::of_table(&session, table, &subject)?;
            captured.append((text(py, &name)?, handle))?;
        }
        result.append(captured)?;
    }
    if with_type {
        result.append(type_name(kind))?;
    }
    if with_writes {
        // The engine's own account: a function such as nextval writes as well.
        result.append(signature.writes)?;
    }
    Ok(result.to_tuple())
}

pub fn submit<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<RelationResult> {
    let sql = call.text(0)?;
    let format_name = call.text_or(2, "rows")?;
    let batch_size = call.index_or(3, 131_072)?;
    let (format, retain) = match format_name.as_str() {
        "rows" => (Format::Chunks, true),
        "arrow" => (Format::arrow(batch_size)?, true),
        "stream" => (Format::arrow(batch_size)?, false),
        _ => {
            return Err(invalid_input(format!(
                "format must be 'rows', 'arrow' or 'stream', not '{format_name}'"
            )));
        }
    };
    let session = connection.get().open_session()?;
    let values = parameter_values(call.some(1), None)?;
    let result = call.py.detach(|| -> Result<_> {
        let statement = parse_one(&session, &sql, true)?;
        // One claim from the submission to the last row, or to the first ones of a stream, so
        // that no other call takes the connection while the statement is half run.
        let _claim = session.claim()?;
        let result = session.submit_claimed(statement, values, format)?;
        if retain {
            result.retain_claimed(&check_signals)?;
        } else {
            result.settle_claimed(&check_signals)?;
        }
        Ok(result)
    })?;
    Ok(RelationResult::new(result))
}

pub fn register_source<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<Bound<'py, SourceHandle>> {
    let subject = call.optional_text(1)?.unwrap_or_default();
    register_object(connection.get(), &call.object(0), &subject, Vec::new())
}

fn collection_table(names: Vec<roastedduck_common::ByteString>, rows: ColumnDataCollection) -> TableRef {
    build::table_ref(TableRefKind::ColumnData(ColumnDataRef {
        expected_names: names,
        collection: Some(Box::new(rows)),
    }))
}

pub fn register_collection<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<SourceHandle> {
    let result = call.instance::<RelationResult>(0)?;
    let session = connection.get().open_session()?;
    // A connected session sends every statement to the server as text, which cannot name rows
    // held here.
    if call.py.detach(|| session.lock().is_connected()) {
        return Err(invalid_input(
            "materialize() is not available while CONNECT-ed; DISCONNECT first",
        ));
    }
    let pinned = result.get().0.pin()?;
    require_format(&pinned.pinned, false, "_register_collection")?;
    if !pinned.pinned.is_of_database(&session) {
        return Err(invalid_input("The result belongs to another database"));
    }
    let metadata = pinned.pinned.metadata()?;
    let (names, types) = (unique_names(&metadata.names), metadata.types.clone());
    let chunks = call.py.detach(|| pinned.pinned.take_chunks(&check_signals))?;
    let table = collection_table(names, ColumnDataCollection::new(types, chunks));
    SourceHandle::of_table(&session, table, "")
}

/// The type a VALUES list gives a parameter: a string without a collation stays a literal, which
/// takes the type of the other rows.
fn parameter_type(value: &Value) -> LogicalType {
    let kind = value.logical_type();
    if kind.id() == LogicalTypeId::Varchar && sqltype::collation(kind).is_none() {
        return LogicalType::STRING_LITERAL;
    }
    kind.clone()
}

/// Rows of Python values, each converted once as a parameter is, in columns of the types and
/// names a VALUES list gives them.
pub fn register_values<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<SourceHandle> {
    let rows = call.sequence(0)?;
    let session = connection.get().open_session()?;
    let mut converted: Vec<Vec<Value>> = Vec::new();
    for row in rows.try_iter()? {
        let mut values = Vec::new();
        for item in row?.try_iter()? {
            values.push(parameter_value(&item?)?);
        }
        if let Some(first) = converted.first()
            && first.len() != values.len()
        {
            return Err(invalid_input(format!(
                "Mismatch between length of tuples in input, expected {} but found {}",
                first.len(),
                values.len()
            )));
        }
        converted.push(values);
    }
    let width = converted.first().map_or(0, Vec::len);
    if width == 0 {
        return Err(invalid_input("Please provide a non-empty tuple"));
    }
    let rows = call.py.detach(|| {
        session.with(|connection| {
            // Typing reads the casting settings of the connection.
            let types = connection.run_in_transaction(true, |context| {
                let mut types = vec![LogicalType::SQLNULL; width];
                for row in &converted {
                    for (kind, value) in types.iter_mut().zip(row) {
                        *kind = max_logical_type(context, kind, &parameter_type(value))?;
                    }
                }
                types.iter().map(normalize_type).collect::<Result<Vec<_>, _>>()
            })?;
            let casts = connection.casts();
            let mut rows = Rows::new(connection, types.clone())?;
            for row in converted {
                rows.push(|columns, index| -> Result<(), Error> {
                    for ((column, value), kind) in columns.iter_mut().zip(row).zip(&types) {
                        column.set_value(index, &cast_to_column(value, kind, &casts)?)?;
                    }
                    Ok(())
                })
                .map_err(|rejected| match rejected {
                    Rejected::Row(error) | Rejected::Buffer(error) => error,
                })?;
            }
            rows.collection()
        })
    })?;
    let names = (0..width).map(|index| format!("col{index}").into()).collect();
    SourceHandle::of_table(&session, collection_table(names, rows), "")
}

pub fn register_map<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<SourceHandle> {
    let function = call.object(0);
    if !function.is_callable() {
        return Err(call.mismatch());
    }
    let schema = call.some(1).cloned();
    let sql = call.text(2)?;
    let session = connection.get().open_session()?;
    let input = call
        .py
        .detach(|| session.with(|connection| view::parse_select(connection, &sql)))?;
    let subquery = ParsedExpression::new(
        ExpressionType::Subquery,
        ParsedExpressionKind::Subquery(SubqueryExpression {
            subquery_type: SubqueryType::Scalar,
            subquery: Box::new(input),
            child: None,
            comparison_type: ExpressionType::Invalid,
        }),
    );
    let map = MapFunction::new(function.unbind(), schema.map(Bound::unbind));
    let table = function_call(map::NAME, vec![subquery], Arc::new(Arc::new(map)));
    SourceHandle::of_table(&session, table, "")
}

pub fn register_filelike<'py>(
    connection: &Connection<'py>,
    call: &Arguments<'_, 'py>,
) -> Result<SourceHandle> {
    let object = call.object(0);
    if object.is_instance_of::<PyList>() {
        return Err(invalid_input(
            "_register_filelike takes one file-like object, not a list",
        ));
    }
    connection.get().open_session()?;
    let (name, file) = crate::files::path_of(connection.get(), &object)?;
    Ok(SourceHandle::of_file(name, file))
}

pub fn table_kind<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<&'static str> {
    let name = names::from_python(&call.object(0))?;
    let session = connection.get().open_session()?;
    Ok(call.py.detach(|| {
        session.with(|connection| {
            connection.run_in_transaction(true, |context| names::table_kind(context, &name))
        })
    })?)
}

pub fn name_scope<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<&'static str> {
    let name = call.text(0)?;
    let session = connection.get().open_session()?;
    Ok(call.py.detach(|| {
        session.with(|connection| connection.run_in_transaction(true, |context| names::scope(context, &name)))
    })?)
}

pub fn create_view<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    let name = names::from_python(&call.object(0))?;
    let sql = call.text(1)?;
    let request = view::ViewRequest {
        name: &name,
        sql: &sql,
        temporary: call.flag(2, false)?,
        replace: call.flag(3, false)?,
        registered: false,
    };
    let sources = match call.given(4) {
        Some(_) => call.list(4)?,
        None => PyList::empty(call.py),
    };
    let session = connection.get().open_session()?;
    // A copy of the list keeps the handles, whatever the caller does with the list.
    let owned =
        (!sources.is_empty()).then(|| Arc::new(sources.to_tuple().unbind()) as Arc<dyn Any + Send + Sync>);
    call.py.detach(|| -> Result<()> {
        // One claim from reading the registry to creating the view.
        let _claim = session.claim()?;
        let statement = session
            .with_claimed(|connection| view::statement(connection, session.registry(), &request, owned))?;
        session.run_claimed(statement, &check_signals)
    })?;
    Ok(Nothing)
}

/// Read without a claim and without waiting: a relation asks before every bind.
pub fn catalog_version<'py>(connection: &Connection<'py>, _: &Arguments<'_, 'py>) -> Result<u64> {
    Ok(connection.get().registry()?.catalog_version())
}

pub fn own_sources<'py>(connection: &Connection<'py>, call: &Arguments<'_, 'py>) -> Result<Nothing> {
    let handles = call.instances::<SourceHandle>(1)?;
    connection.get().open_session()?;
    connection
        .get()
        .own_sources(&call.text(0)?, handles.into_iter().map(Bound::unbind).collect());
    Ok(Nothing)
}
