//! Connections that a user keeps across transactions (`postgres_pin_connection.cpp`).
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::{FunctionState, NullHandling, ScalarFunction, Stability};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};
use std::sync::Arc;

use super::auth::with_oauth;
use super::catalog::PgCatalog;

/// The database that the first argument names in `row`.
fn database(
    arguments: &DataChunk,
    row: usize,
    null_error: &str,
) -> Result<(Arc<ClientContext>, Arc<PgCatalog>)> {
    let names = arguments.column(0);
    if names.is_null(row) {
        return Err(Error::invalid_input(null_error));
    }
    let client = roastedduck_function::file_system::opener()
        .ok_or_else(|| Error::internal("a pinned connection requires a client"))?;
    let context = super::client_context(&client)?;
    let catalog = super::find(&context, &ByteString::from(names.string_bytes(row)))?;
    Ok((context, catalog))
}

fn pin(arguments: &DataChunk, _: &mut FunctionState, result: &mut Vector) -> Result<()> {
    *result = Vector::flat(LogicalType::UBIGINT, arguments.len());
    for row in 0..arguments.len() {
        let error = "Specified attached database name must be not null";
        let (context, catalog) = database(arguments, row, error)?;
        let client = &context.function_client;
        let interrupted = client.interrupt_flag();
        let lease = with_oauth(client, || catalog.pool.force_acquire(interrupted.as_deref()))?;
        result.set_value(row, &Value::ubigint(catalog.pool.pin(lease)?))?;
    }
    Ok(())
}

fn close(arguments: &DataChunk, _: &mut FunctionState, result: &mut Vector) -> Result<()> {
    *result = Vector::flat(LogicalType::BOOLEAN, arguments.len());
    for row in 0..arguments.len() {
        let (_, catalog) = database(arguments, row, "Specified catalog name must be not null")?;
        let id = arguments
            .column(1)
            .get_value(row)
            .as_u64()
            .ok_or_else(|| Error::invalid_input("Specified connection ID must be not null"))?;
        drop(catalog.pool.unpin(id)?);
        result.set_value(row, &Value::null(LogicalType::BOOLEAN))?;
    }
    Ok(())
}

pub(super) fn functions() -> [ScalarFunction; 2] {
    let mut pin = ScalarFunction::new(
        "postgres_pin_connection",
        vec![LogicalType::VARCHAR],
        LogicalType::UBIGINT,
        pin,
    );
    let mut close = ScalarFunction::new(
        "postgres_close_pinned_connection",
        vec![LogicalType::VARCHAR, LogicalType::UBIGINT],
        LogicalType::BOOLEAN,
        close,
    );
    for function in [&mut pin, &mut close] {
        function.null_handling = NullHandling::Special;
        function.stability = Stability::Volatile;
    }
    [pin.fallible(), close.fallible()]
}
