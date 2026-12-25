//! Connection information functions (DuckDB's
//! `core_functions/scalar/generic/system_functions.cpp` and `function/scalar/system`):
//! `current_query`, `txid_current`, `current_connection_id`, `current_transaction_id` and
//! `current_query_id`. The functions of the catalog search path (`current_database`,
//! `current_schema`, `current_schemas`, `in_search_path`) are the database crate's.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_function::{
    BindInput, FunctionClient, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet, Stability,
};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

/// The calling connection, kept from bind time for the kernel.
#[derive(Debug)]
struct Client(Arc<FunctionClient>);

impl FunctionData for Client {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[allow(clippy::unnecessary_wraps, reason = "the signature of a bind callback")]
pub(super) fn bind_client(_: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    Ok(Some(Arc::new(Client(Arc::clone(input.client)))))
}

pub(super) fn client(state: &FunctionState) -> Result<Arc<FunctionClient>> {
    state
        .bind_data
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<Client>())
        .map(|client| Arc::clone(&client.0))
        .ok_or_else(|| roastedduck_common::Error::internal("scalar function without its connection"))
}

/// A function of the connection without arguments whose result is a constant.
fn connection_function(
    name: &str,
    return_type: LogicalType,
    stability: Stability,
    value: fn(&FunctionClient) -> Result<Value>,
) -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        name,
        Vec::new(),
        return_type,
        move |_: &DataChunk, state: &mut FunctionState, result: &mut Vector| {
            let client = client(state)?;
            *result = Vector::constant(&value(&client)?)?;
            Ok(())
        },
    )
    .with_bind(bind_client);
    function.stability = stability;
    let mut set = ScalarFunctionSet::new(name);
    set.add(function);
    set
}

/// The system information functions. `current_database`, `current_schema`,
/// `current_schemas` and `in_search_path` need the catalog and are registered by the
/// database crate.
pub fn system_functions() -> Vec<ScalarFunctionSet> {
    vec![
        connection_function(
            "current_query",
            LogicalType::VARCHAR,
            Stability::Volatile,
            |client| Value::try_varchar(&client.query()),
        ),
        connection_function(
            "txid_current",
            LogicalType::UBIGINT,
            Stability::ConsistentWithinQuery,
            |client| Ok(Value::ubigint(client.transaction_id())),
        ),
        connection_function(
            "current_connection_id",
            LogicalType::UBIGINT,
            Stability::Volatile,
            |client| Ok(Value::ubigint(client.connection_id())),
        ),
        connection_function(
            "current_transaction_id",
            LogicalType::UBIGINT,
            Stability::Volatile,
            |client| Ok(Value::ubigint(client.transaction_id())),
        ),
        connection_function(
            "current_query_id",
            LogicalType::UBIGINT,
            Stability::Volatile,
            |client| Ok(Value::ubigint(client.query_id())),
        ),
    ]
}

#[cfg(test)]
mod native_query_tests {
    use super::*;
    #[test]
    fn query_storage_preserves_bytes_and_current_query_validates_values() {
        let client = Arc::new(FunctionClient::default());
        let function = &system_functions()[0].functions[0];
        for query in [
            b"SELECT 42".as_slice(),
            "SELECT '雪'".as_bytes(),
            b"a\0b",
            b"SELECT \xff",
            b"\xed\xa0\x80",
        ] {
            client.set_query(query);
            assert_eq!(client.query().as_bytes(), query);
            let mut state = FunctionState {
                bind_data: Some(Arc::new(Client(Arc::clone(&client)))),
                ..FunctionState::default()
            };
            let mut result = Vector::constant_null(LogicalType::VARCHAR);
            let actual = (function.kernel)(&DataChunk::default(), &mut state, &mut result);
            match Value::try_varchar(query) {
                Ok(expected) => {
                    actual.unwrap();
                    assert_eq!(result.get_value(0), expected);
                }
                Err(expected) => assert_eq!(actual.unwrap_err(), expected),
            }
        }
        assert_eq!(client.query_id(), 5);
    }
}
