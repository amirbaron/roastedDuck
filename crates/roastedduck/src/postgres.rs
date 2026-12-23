//! DuckDB's `postgres_scanner` extension: attached Postgres databases, and functions that
//! run queries there.
#![allow(
    clippy::format_push_string,
    reason = "SQL is written in pieces, a few for each statement"
)]

pub(crate) mod attach;
pub(crate) mod auth;
pub(crate) mod binary_file;
pub(crate) mod catalog;
pub(crate) mod clear_cache;
mod connection;
mod copy;
mod filter;
mod hstore;
pub(crate) mod logging;
mod mutation;
pub(crate) mod optimizer;
mod pin;
pub(crate) mod pool;
mod pushdown;
mod query;
mod reader;
mod row_id;
mod scan;
pub(crate) mod secret_storage;
pub(crate) mod settings;
mod text;
mod transaction;
mod version;

use roastedduck_ast::keyword::{KeywordCategory, requires_quotes};
use roastedduck_catalog::Catalog;
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_function::{FunctionClient, ScalarFunctionSet, TableFunctionBindInput, TableFunctionSet};
use roastedduck_planner::ClientContext;
use std::sync::Arc;

use catalog::PgCatalog;

/// Adds the functions of the extension to the system catalog (`LoadInternal`).
pub(crate) fn register(system: &Catalog) -> Result<()> {
    system.register_copy_function(binary_file::copy_function())?;
    for function in [
        query::query_function(),
        query::execute_function(),
        clear_cache::function(),
        pool::function(),
        binary_file::table_function(),
    ] {
        let mut set = TableFunctionSet::new(function.name.clone());
        set.add(function);
        system.register_table_functions(set)?;
    }
    for function in hstore::functions().into_iter().chain(pin::functions()) {
        let mut set = ScalarFunctionSet::new(function.name.clone());
        set.functions.push(function);
        system.register_scalar_functions(set)?;
    }
    Ok(())
}

/// The attached database that a function names (`PostgresUtils::GetCatalogByName`).
fn find(context: &ClientContext, name: &ByteString) -> Result<Arc<PgCatalog>> {
    let instance = crate::database::instance_state(context)?
        .instance()
        .upgrade()
        .ok_or_else(|| Error::internal("a Postgres function after the end of its database"))?;
    let database = instance
        .databases
        .get(name)
        .ok_or_else(|| Error::binder(byte_format!("Failed to find attached database \"{name}\"")))?;
    database.postgres().cloned().ok_or_else(|| {
        Error::binder(byte_format!(
            "Attached database \"{name}\" does not refer to a Postgres database"
        ))
    })
}

/// The database `name` of a statement that was bound before (`PostgresCatalog::Lookup`).
fn attached(client: &FunctionClient, name: &ByteString) -> Result<Arc<PgCatalog>> {
    let context = client_context(client)?;
    let instance = crate::database::instance_state(&context)?.instance();
    let database = instance
        .upgrade()
        .and_then(|instance| instance.databases.get(name));
    database
        .and_then(|database| database.postgres().cloned())
        .ok_or_else(|| {
            Error::invalid_input(byte_format!(
                "Attached PostgreSQL database not found in the specified client session, name: \"{name}\""
            ))
        })
}

/// The planner's view of the client's transaction.
fn client_context(client: &FunctionClient) -> Result<Arc<ClientContext>> {
    client
        .transaction_context()
        .and_then(|context| context.downcast().ok())
        .ok_or_else(|| Error::internal("a Postgres function without a client context"))
}

fn context<'a>(input: &TableFunctionBindInput<'a>) -> Result<&'a ClientContext> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref())
        .ok_or_else(|| Error::internal("a Postgres function without a client context"))
}

fn identifier(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

/// Words that name something in Postgres, but not in DuckDB.
const POSTGRES_WORDS: [&str; 9] = [
    "current_date",
    "current_role",
    "current_time",
    "current_timestamp",
    "current_user",
    "localtime",
    "localtimestamp",
    "session_user",
    "user",
];

/// A name that is quoted only if that is needed (`PostgresUtils::QuotePostgresIdentifier`).
fn short_identifier(value: &str) -> String {
    if requires_quotes(value, false, KeywordCategory::None) || POSTGRES_WORDS.contains(&value) {
        identifier(value)
    } else {
        value.to_owned()
    }
}

fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn literals(values: &[String]) -> String {
    let values: Vec<_> = values.iter().map(|value| literal(value)).collect();
    values.join(", ")
}

fn literal_bytes(value: &[u8]) -> Vec<u8> {
    let mut literal = Vec::with_capacity(value.len() + 2);
    literal.push(b'\'');
    for byte in value {
        if *byte == b'\'' {
            literal.push(b'\'');
        }
        literal.push(*byte);
    }
    literal.push(b'\'');
    literal
}
