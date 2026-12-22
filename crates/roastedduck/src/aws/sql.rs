//! SQL that functions run over other functions of this extension. A macro of the same name can
//! take the place of one of those, as DuckDB's tests do.

use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::Value;

use super::client;
use crate::Database;
use crate::action_function::Rows;
use crate::external_resources::sql_literal;

/// Runs a query on a connection of its own. `task` says in an error what failed.
pub(super) fn run(task: &str, sql: &str) -> Result<Rows> {
    let instance = client::instance(&*client::context()?)?;
    let database = Database::from_instance(&Arc::downgrade(&instance))
        .ok_or_else(|| Error::invalid_input("Database was closed"))?;
    let result = database
        .connect_internal(Some(&*client::function_client()?))?
        .query(sql)
        .map_err(|error| {
            if error.kind() == ErrorKind::Interrupt {
                return error;
            }
            let text = String::from_utf8_lossy(&error.to_bytes()).into_owned();
            Error::new(ErrorKind::Io, format!("{task} failed: {text}"))
        })?;
    let mut rows = Rows::with_capacity(result.row_count());
    for chunk in result.chunks() {
        let chunk = chunk?;
        let columns = 0..chunk.column_count();
        rows.extend((0..chunk.len()).map(|row| {
            let columns = columns.clone();
            columns
                .map(|column| chunk.column(column).get_value(row))
                .collect()
        }));
    }
    Ok(rows)
}

pub(super) fn first_value(rows: Rows) -> Option<Value> {
    rows.into_iter().next()?.into_iter().next()
}

pub(super) fn literal(text: &str) -> String {
    sql_literal(&Value::varchar(text))
}

/// The argument that names a secret to a function, if there is one; `before` goes in front.
pub(super) fn secret_argument(secret: &str, before: &str) -> String {
    if secret.is_empty() {
        return String::new();
    }
    format!("{before}secret := {}", literal(secret))
}
