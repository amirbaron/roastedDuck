//! The functions that act on attached servers.

use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::{FunctionState, ScalarFunction, Stability, TableFunction};
use roastedduck_functions::scalar::executor::{Str, StrOut, unary};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use super::catalog::QuackCatalog;
use super::client::Caller;
use super::{Action, action_function, client_context, instance};

/// `quack_cancel(database, connection_id)`: ends what another connection to the same server
/// runs.
pub(super) fn cancel_function() -> TableFunction {
    action_function(
        "quack_cancel",
        vec![LogicalType::VARCHAR; 2],
        || {
            vec![
                ("connection_id", LogicalType::VARCHAR),
                ("cancelled", LogicalType::BOOLEAN),
            ]
        },
        |input| {
            let context = client_context(input, "quack_cancel")?;
            let [catalog, id] = input.inputs else {
                return Err(Error::internal("quack_cancel takes two arguments"));
            };
            if catalog.is_null() || id.is_null() {
                return Err(Error::binder("quack_cancel arguments cannot be NULL"));
            }
            let catalog = QuackCatalog::find(context, &catalog.to_varchar_bytes()?)?;
            let connection = Arc::clone(catalog.connection());
            let id = id.to_varchar()?;
            Ok(Action(Box::new(move || {
                connection.cancel_other(&Caller::current(), &id)?;
                Ok(vec![vec![Value::varchar(id.as_str()), Value::boolean(true)]])
            })))
        },
    )
}

/// `quack_clear_cache()`: loads the catalogs of all attached servers again.
pub(super) fn clear_cache_function() -> TableFunction {
    action_function(
        "quack_clear_cache",
        Vec::new(),
        || vec![("Success", LogicalType::BOOLEAN)],
        |input| {
            let context = client_context(input, "quack_clear_cache")?;
            let instance = Arc::downgrade(&instance(context)?);
            let client = Arc::clone(&context.function_client);
            Ok(Action(Box::new(move || {
                let databases = instance.upgrade().map(|instance| instance.databases.all());
                for database in databases.unwrap_or_default() {
                    if let Some(catalog) = database.quack() {
                        catalog.refresh(&client)?;
                    }
                }
                Ok(Vec::new())
            })))
        },
    )
}

/// `quack_connection_id(database)`: the session of an attached server.
fn connection_id(input: &DataChunk, _: &mut FunctionState, output: &mut Vector) -> Result<()> {
    let context = roastedduck_function::file_system::opener()
        .and_then(|client| client.transaction_context())
        .and_then(|context| context.downcast::<ClientContext>().ok())
        .ok_or_else(|| Error::internal("quack_connection_id requires a client context"))?;
    unary::<Str, StrOut>(input, output, |name, out| {
        let catalog = QuackCatalog::find(&context, &ByteString::from(name))?;
        out.extend_from_slice(catalog.connection().id().as_bytes());
        Ok(true)
    })
}

pub(super) fn connection_id_function() -> ScalarFunction {
    let mut function = ScalarFunction::new(
        "quack_connection_id",
        vec![LogicalType::VARCHAR],
        LogicalType::VARCHAR,
        connection_id,
    );
    function.stability = Stability::Volatile;
    function.fallible()
}
