//! Python values and types as SQL text and as Arrow types.

use crate::arrow;
use crate::connection::{PyConnection, default, parameter_value};
use crate::error::{Result, invalid_input};
use crate::function::{add, native_functions};
use crate::python::{self, text};
use crate::sqltype;
use pyo3::prelude::*;
use pyo3::types::PyString;
use roastedduck_arrow::ffi::ArrowSchemaWrapper;
use roastedduck_common::{ByteString, byte_format};
use roastedduck_types::{LogicalType, LogicalTypeId as Id, Value};

/// The value as SQL text that reads back as a value of its type.
fn value_literal(value: &Value) -> ByteString {
    let kind = value.logical_type();
    if kind.id() == Id::SqlNull {
        return "NULL".into();
    }
    let (literal, name) = (value.to_sql_string(), kind.to_bytes());
    // The text alone reads 5 for a TINYINT, 1.5 for a DOUBLE and NULL for any typed NULL, which
    // are of other types, unless it ends in the cast already.
    if literal
        .strip_suffix(name.as_bytes())
        .is_some_and(|rest| rest.ends_with(b"::"))
    {
        return literal;
    }
    byte_format!("CAST({literal} AS {name})")
}

fn temporal_literal(value: &Value) -> Result<ByteString> {
    match value.logical_type().id() {
        Id::Date
        | Id::Time
        | Id::TimeNs
        | Id::TimeTz
        | Id::Timestamp
        | Id::TimestampSec
        | Id::TimestampMs
        | Id::TimestampNs
        | Id::TimestampTz
        | Id::Interval => Ok(value.to_sql_string()),
        _ => Err(roastedduck_common::Error::invalid_input(byte_format!(
            "Expected a date, time, datetime, timedelta or numpy temporal value, got {}",
            value.logical_type().to_bytes()
        ))
        .into()),
    }
}

fn resolve_type(object: &Bound<'_, PyAny>, refusal: &str) -> Result<LogicalType> {
    sqltype::try_resolve(object)?.ok_or_else(|| match object.get_type().str() {
        Ok(name) => invalid_input(format!("{refusal}, got '{name}'")),
        Err(error) => error.into(),
    })
}

fn has_collation(kind: &LogicalType) -> bool {
    kind.contains_type(|kind| sqltype::collation(kind).is_some())
}

/// The collation of a VARCHAR; None where a VARCHAR inside another type carries one, which the
/// type's text cannot write.
fn collation(kind: &LogicalType) -> Option<ByteString> {
    if kind.id() == Id::Varchar {
        return Some(sqltype::collation(kind).cloned().unwrap_or_default());
    }
    (!has_collation(kind)).then(ByteString::new)
}

fn arrow_schema<'py>(
    names: &Bound<'py, PyAny>,
    types: &Bound<'py, pyo3::types::PyList>,
    owner: &PyConnection,
) -> Result<Bound<'py, PyAny>> {
    let py = types.py();
    let mut columns = Vec::new();
    for name in names.try_iter()? {
        columns.push(ByteString::from(python::string(name?.cast::<PyString>()?)?));
    }
    if columns.len() != types.len() {
        return Err(invalid_input(format!(
            "_arrow_schema needs one type per name, got {} names and {} types",
            columns.len(),
            types.len()
        )));
    }
    let columns = crate::result::unique_names(&columns);
    let types = types
        .iter()
        .map(|kind| resolve_type(&kind, "_arrow_schema types must be DuckDB types"))
        .collect::<Result<Vec<_>>>()?;
    let session = owner.open_session()?;
    let mut schema = py.detach(|| {
        session.with(|connection| {
            let properties = connection.client_properties();
            connection.run_in_transaction(true, |_| {
                let mut schema = ArrowSchemaWrapper::default();
                roastedduck_arrow::to_arrow_schema(&mut schema.arrow_schema, &types, &columns, &properties)?;
                Ok(schema)
            })
        })
    })?;
    arrow::export::to_pyarrow_schema(py, &mut schema)
}

native_functions! {
    _literal_type = c"_literal_type" "(value: object | None) -> str" "The SQL type a Python value binds as" => |call| {
        Ok(text(call.py, &parameter_value(&call.object(0))?.logical_type().to_bytes())?)
    };
    _value_literal = c"_value_literal" "(value: object | None) -> str" "A Python value as the SQL literal it binds as" => |call| {
        Ok(text(call.py, &value_literal(&parameter_value(&call.object(0))?))?)
    };
    _collation = c"_collation" "(type: object) -> object" "The collation of a VARCHAR type, empty for none" => |call| {
        let kind = resolve_type(&call.object(0), "_collation takes a DuckDB type")?;
        Ok(collation(&kind).map(|collation| text(call.py, &collation)).transpose()?)
    };
    _temporal_literal = c"_temporal_literal" "(value: object | None) -> str" "A temporal Python value as a SQL literal" => |call| {
        Ok(text(call.py, &temporal_literal(&parameter_value(&call.object(0))?)?)?)
    };
    _arrow_schema = c"_arrow_schema" "(names: collections.abc.Sequence[str], types: list, *, connection: object | None = None) -> object" "The pyarrow schema a result of these columns has, under the Arrow settings of the connection, or of the default connection" => |call| {
        let types = call.list(1)?;
        let owner = match call.some(2) {
            Some(connection) => connection.cast::<PyConnection>()?.clone(),
            None => default(call.py)?,
        };
        let names = call.sequence(0)?;
        if names.try_iter()?.any(|name| name.is_ok_and(|name| !name.is_instance_of::<PyString>())) {
            return Err(call.mismatch());
        }
        arrow_schema(names.as_any(), &types, owner.get())
    };
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    add::<_literal_type>(module)?;
    add::<_value_literal>(module)?;
    add::<_collation>(module)?;
    add::<_temporal_literal>(module)?;
    add::<_arrow_schema>(module)
}
