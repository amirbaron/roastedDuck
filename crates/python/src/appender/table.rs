//! The statement an appender for a table runs, and the columns it buffers.

use crate::engine::connection::Session;
use crate::error::{Result, invalid_input};
use pyo3::prelude::*;
use roastedduck_ast::{QualifiedName, QualifiedNameToStringMode};
use roastedduck_catalog::{CatalogType, EntryKind, TableColumn};
use roastedduck_common::{ByteString, Error, ErrorKind, byte_format};
use roastedduck_planner::ClientContext;
use roastedduck_types::LogicalType;
use roastedduck_types::identifier::sql_identifier_bytes;

/// The name the target of a statement goes by, so that its columns stay apart from those of the
/// source whatever the table is called.
const TARGET: &str = "appender_target";

struct Table {
    /// The name with its catalog and schema, as SQL.
    name: ByteString,
    columns: Vec<TableColumn>,
}

pub struct Plan {
    pub columns: Vec<(ByteString, LogicalType)>,
    pub statement: ByteString,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Insert,
    Upsert,
    Update,
    Delete,
}

impl Action {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "insert" => Self::Insert,
            "upsert" => Self::Upsert,
            "update" => Self::Update,
            "delete" => Self::Delete,
            _ => {
                return Err(invalid_input(format!(
                    "action is \"insert\", \"upsert\", \"update\" or \"delete\", not \"{name}\""
                )));
            }
        })
    }

    fn matches_on_key(self) -> bool {
        matches!(self, Self::Update | Self::Delete)
    }
}

fn find_table(context: &ClientContext, name: &QualifiedName) -> roastedduck::Result<Table> {
    let (catalog, schema) = context.bind_schema_or_catalog(name.catalog(), &name.schema_key())?;
    let found = context
        .get_entry(&catalog, &schema, CatalogType::Table, name.name(), false)?
        .ok_or_else(|| Error::internal("A missing table was not reported"))?;
    let EntryKind::Table(table) = &found.entry.kind else {
        return Err(Error::catalog(byte_format!(
            "{} is not an table",
            found.entry.name()
        )));
    };
    let is_read_only = context
        .catalog(&found.catalog)
        .and_then(|catalog| catalog.attach_info().map(|info| info.read_only))
        .unwrap_or_default();
    if is_read_only {
        return Err(Error::invalid_input(byte_format!(
            "cannot append to table \"{}\": database \"{}\" is attached read-only",
            found.entry.name(),
            found.catalog
        )));
    }
    let mut path = vec![found.catalog.clone()];
    path.extend(found.schema.path());
    path.push(found.entry.name().clone());
    Ok(Table {
        name: QualifiedName { path }.to_sql(QualifiedNameToStringMode::Default),
        columns: table.columns.clone(),
    })
}

/// The table's columns of these names, none of them generated or named twice.
fn listed_columns<'a>(table: &'a Table, listed: &[String], argument: &str) -> Result<Vec<&'a TableColumn>> {
    let mut found: Vec<&TableColumn> = Vec::new();
    for name in listed {
        let refuse = |message| Err(Error::invalid_input(message).into());
        let Some(column) = table
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
        else {
            return refuse(byte_format!("{name} is not a column of {}", table.name));
        };
        if column.generated.is_some() {
            return refuse(byte_format!(
                "{name} is a generated column of {}: its value is computed, so {argument} cannot name it",
                table.name
            ));
        }
        if found.iter().any(|known| std::ptr::eq(*known, column)) {
            return refuse(byte_format!("{argument} names {name} twice"));
        }
        found.push(column);
    }
    Ok(found)
}

fn buffered_columns<'a>(table: &'a Table, requested: Option<&[String]>) -> Result<Vec<&'a TableColumn>> {
    match requested {
        None => Ok(table
            .columns
            .iter()
            .filter(|column| column.generated.is_none())
            .collect()),
        Some([]) => Err(Error::invalid_input(byte_format!(
            "columns names none of the columns of {}; leave it out to append to all of them",
            table.name
        ))
        .into()),
        Some(requested) => listed_columns(table, requested, "columns"),
    }
}

/// What an update sets: the buffered columns other than the key, which has to be buffered too.
fn assigned_columns<'a>(
    columns: &[&'a TableColumn],
    key: &[&TableColumn],
    key_names: &[String],
) -> Result<Vec<&'a TableColumn>> {
    for (column, name) in key.iter().zip(key_names) {
        if !columns.iter().any(|buffered| std::ptr::eq(*buffered, *column)) {
            return Err(invalid_input(format!(
                "key column {name} is not one of the appender's columns, so no row has a value to match it on"
            )));
        }
    }
    let assigned: Vec<_> = columns
        .iter()
        .copied()
        .filter(|column| !key.iter().any(|key| std::ptr::eq(*key, *column)))
        .collect();
    if assigned.is_empty() {
        return Err(invalid_input(
            "an update sets the appender's columns other than the key, and there are none",
        ));
    }
    Ok(assigned)
}

fn joined(columns: &[&TableColumn], separator: &str, write: impl Fn(ByteString) -> ByteString) -> ByteString {
    let mut text = ByteString::new();
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            text.push_bytes(separator);
        }
        text.push_bytes(write(sql_identifier_bytes(&column.name)));
    }
    text
}

fn statement(
    action: Action,
    table: &ByteString,
    columns: &[&TableColumn],
    key: &[&TableColumn],
    assigned: &[&TableColumn],
) -> ByteString {
    let source = super::SOURCE;
    let names = joined(columns, ", ", |name| name);
    let matches = joined(key, " AND ", |name| {
        byte_format!("{TARGET}.{name} = {source}.{name}")
    });
    match action {
        Action::Insert => byte_format!("INSERT INTO {table} ({names}) FROM {source}"),
        // The alias also keeps a table called excluded apart from the name an upsert gives its
        // new rows.
        Action::Upsert => byte_format!("INSERT OR REPLACE INTO {table} AS {TARGET} ({names}) FROM {source}"),
        Action::Update => {
            let assignments = joined(assigned, ", ", |name| byte_format!("{name} = {source}.{name}"));
            byte_format!("UPDATE {table} AS {TARGET} SET {assignments} FROM {source} WHERE {matches}")
        }
        Action::Delete => byte_format!("DELETE FROM {table} AS {TARGET} USING {source} WHERE {matches}"),
    }
}

pub fn plan(
    py: Python<'_>,
    session: &Session,
    table: &str,
    requested: Option<&[String]>,
    action_name: &str,
    key: Option<&[String]>,
) -> Result<Plan> {
    let action = Action::parse(action_name)?;
    if key.is_some() && !action.matches_on_key() {
        return Err(invalid_input(format!(
            "key applies to the update and delete actions, not to {action_name}"
        )));
    }
    let key = key.unwrap_or_default();
    if action.matches_on_key() && key.is_empty() {
        return Err(invalid_input(format!(
            "the {action_name} action needs key, the columns that pick the rows to {action_name}"
        )));
    }
    if requested.is_some() && action == Action::Delete {
        return Err(invalid_input(
            "the delete action buffers exactly its key columns, so it takes no columns",
        ));
    }
    let table = py.detach(|| {
        let name = QualifiedName::try_parse(table.as_bytes()).map_err(Error::parser)?;
        session.with(|connection| {
            // A refusal leaves the caller's transaction usable, as a failed bind does.
            connection.run_in_transaction(false, |context| match find_table(context, &name) {
                Err(error) if error.kind() == ErrorKind::Fatal => Err(error),
                outcome => Ok(outcome),
            })?
        })
    })?;
    let key_columns = listed_columns(&table, key, "key")?;
    let columns = if action == Action::Delete {
        key_columns.clone()
    } else {
        buffered_columns(&table, requested)?
    };
    let assigned = if action == Action::Update {
        assigned_columns(&columns, &key_columns, key)?
    } else {
        Vec::new()
    };
    Ok(Plan {
        statement: statement(action, &table.name, &columns, &key_columns, &assigned),
        columns: columns
            .iter()
            .map(|column| (column.name.clone(), column.logical_type.clone()))
            .collect(),
    })
}
