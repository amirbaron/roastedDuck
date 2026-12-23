//! Names of tables and views as the relational layer gives them, and what they stand for.

use crate::error::{Result, invalid_input};
use crate::python;
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString, PyTuple};
use roastedduck_ast::{QualifiedName, SchemaKey};
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::ByteString;
use roastedduck_planner::ClientContext;
use roastedduck_types::LogicalType;
use roastedduck_types::identifier::write_quoted_bytes;

/// One string is one identifier, however many dots it holds; a tuple or list holds the parts of a
/// qualified name, outermost first.
pub fn from_python(name: &Bound<'_, PyAny>) -> Result<QualifiedName> {
    if let Ok(name) = name.cast::<PyString>() {
        return Ok(QualifiedName::new(python::string(name)?));
    }
    if !name.is_instance_of::<PyTuple>() && !name.is_instance_of::<PyList>() {
        return Err(invalid_input(
            "A name is given as a string, or as a tuple of its parts",
        ));
    }
    let mut path = Vec::new();
    for part in name.try_iter()? {
        let part = part?;
        let Ok(part) = part.cast::<PyString>() else {
            return Err(invalid_input("Every part of a name must be a string"));
        };
        path.push(ByteString::from(python::string(part)?));
    }
    if path.is_empty() {
        return Err(invalid_input("A name must have at least one part"));
    }
    Ok(QualifiedName { path })
}

pub fn quoted(name: &QualifiedName) -> String {
    let parts: Vec<String> = name.path.iter().map(|part| quote(part)).collect();
    parts.join(".")
}

/// The identifier in double quotes, whatever it holds.
pub fn quote(name: &[u8]) -> String {
    String::from_utf8_lossy(&write_quoted_bytes(name, b'"')).into_owned()
}

/// The table or view a table reference of this name reads: a lone qualifier names an attached
/// database when there is one, and a schema otherwise.
fn lookup(
    context: &ClientContext,
    name: &QualifiedName,
) -> roastedduck::Result<Option<roastedduck_planner::context::EntryLookup>> {
    let (catalog, schema) = context.bind_schema_or_catalog(name.catalog(), &name.schema_key())?;
    context.get_entry(&catalog, &schema, CatalogType::Table, name.name(), true)
}

pub fn table_kind(context: &ClientContext, name: &QualifiedName) -> roastedduck::Result<&'static str> {
    Ok(match lookup(context, name)? {
        None => "none",
        Some(found) if matches!(found.entry.kind, EntryKind::View(_)) => "view",
        Some(_) => "table",
    })
}

/// Whether a lone qualifier is a database's name or a schema's.
pub fn scope(context: &ClientContext, name: &str) -> roastedduck::Result<&'static str> {
    if context.catalog(name).is_some() {
        return Ok("database");
    }
    let schema = context.get_named_entry(b"", &SchemaKey::default(), CatalogType::Schema, name, true)?;
    Ok(if schema.is_some() { "schema" } else { "none" })
}

/// The columns of the table that an `INSERT` of this name fills; empty when it is no table.
pub fn insertable_columns(
    context: &ClientContext,
    name: &QualifiedName,
) -> roastedduck::Result<Vec<(ByteString, LogicalType)>> {
    let Some(found) = lookup(context, name)? else {
        return Ok(Vec::new());
    };
    let EntryKind::Table(table) = &found.entry.kind else {
        return Ok(Vec::new());
    };
    Ok(table
        .columns
        .iter()
        .filter(|column| column.generated.is_none())
        .map(|column| (column.name.clone(), column.logical_type.clone()))
        .collect())
}
