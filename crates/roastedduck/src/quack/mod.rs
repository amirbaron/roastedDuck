//! The quack extension: a DuckDB that serves its clients over HTTP, and one that is such a
//! client. The protocol is in the crate `roastedduck_quack`; this is what connects it to the
//! database.

mod attach;
mod callbacks;
pub(crate) mod catalog;
mod client;
mod client_functions;
mod client_streams;
mod fetch;
mod fetch_collector;
mod functions;
mod helpers;
mod insert;
mod log;
pub(crate) mod optimizer;
mod rebalancer;
mod result_stream;
mod scan;
pub(crate) mod secret;
mod send;
mod serve;
mod server;
mod session;
pub(crate) mod settings;
mod transaction;

use std::sync::Arc;
use std::time::Duration;

use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::{FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, Value};

pub(crate) use attach::attach;
pub(crate) use functions::register;
pub(crate) use log::log_type;
pub(crate) use serve::Servers;

use crate::database::DatabaseInstance;

/// How often a wait looks whether its query was cancelled.
const INTERRUPT_INTERVAL: Duration = Duration::from_millis(10);

pub(crate) const EXTENSION_NAME: &str = "quack";

/// The client a function is bound for.
fn client_context<'a>(input: &'a TableFunctionBindInput<'_>, function: &str) -> Result<&'a ClientContext> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref())
        .ok_or_else(|| Error::internal(format!("{function} requires a client context")))
}

fn instance(context: &ClientContext) -> Result<Arc<DatabaseInstance>> {
    crate::database::instance_state(context)?
        .instance()
        .upgrade()
        .ok_or_else(|| Error::invalid_input("Database was closed"))
}

/// The value given for a named parameter, if any.
fn named_parameter<'a>(input: &'a TableFunctionBindInput<'_>, name: &str) -> Option<&'a Value> {
    input
        .named_parameters
        .iter()
        .find(|(given, _)| given.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
        .map(|(_, value)| value)
}

/// Whether an address names no server, so that a secret has to (`IsBareQuackPath`).
fn is_bare_uri(uri: &str) -> bool {
    matches!(uri.trim_ascii(), "quack:" | "quack://")
}

/// A random wait before a message goes out, to test that messages may come in any order.
#[derive(Clone, Copy, Debug)]
struct DebugDelay {
    max_millis: u64,
}

impl DebugDelay {
    fn of_client(setting: settings::Number) -> Self {
        Self {
            max_millis: settings::client_number(setting),
        }
    }

    /// Waits, unless the query of `caller` is over before.
    fn wait(self, caller: &client::Caller) -> Result<()> {
        if self.max_millis > 0 {
            let mut random = [0; 8];
            roastedduck_crypto::generate_random_data(&mut random)?;
            let mut left = Duration::from_millis(u64::from_le_bytes(random) % self.max_millis);
            while !left.is_zero() {
                caller.check()?;
                let step = left.min(INTERRUPT_INTERVAL);
                std::thread::sleep(step);
                left -= step;
            }
        }
        Ok(())
    }
}

type Rows = Vec<Vec<Value>>;

/// What a call does when it runs, and the rows it returns.
struct Action(Box<dyn Fn() -> Result<Rows> + Send + Sync>);

impl std::fmt::Debug for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Action")
    }
}

/// A bound call of a function that does something and tells about it in a few rows.
#[derive(Debug)]
struct ActionCall {
    types: Vec<LogicalType>,
    action: Action,
}

impl FunctionData for ActionCall {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// A table function that acts once when it runs. `bind` checks the arguments.
fn action_function(
    name: &'static str,
    arguments: Vec<LogicalType>,
    columns: impl Fn() -> Vec<(&'static str, LogicalType)> + Send + Sync + 'static,
    bind: impl Fn(&TableFunctionBindInput<'_>) -> Result<Action> + Send + Sync + 'static,
) -> TableFunction {
    TableFunction::new(name, arguments)
        .with_bind(move |input| {
            let action = bind(input)?;
            let (names, types): (Vec<ByteString>, Vec<_>) =
                columns().into_iter().map(|(name, ty)| (name.into(), ty)).unzip();
            Ok(TableFunctionBindOutput {
                return_types: types.clone(),
                names,
                bind_data: Some(Arc::new(ActionCall { types, action })),
            })
        })
        .with_scan(|data, _, state, output| {
            let call = data
                .and_then(|data| data.as_any().downcast_ref::<ActionCall>())
                .ok_or_else(|| Error::internal("a quack function without its bind data"))?;
            let rows = match &state.local {
                Some(rows) => rows,
                None => state.local.insert(Box::new((call.action.0)()?)),
            };
            let rows = rows
                .downcast_ref::<Rows>()
                .ok_or_else(|| Error::internal("a quack function with the state of another one"))?;
            let done = usize::try_from(state.position).unwrap_or(usize::MAX);
            let rest = rows.get(done..).unwrap_or_default();
            let count = rest.len().min(STANDARD_VECTOR_SIZE);
            *output = DataChunk::with_types(&call.types, count);
            for (row, values) in rest[..count].iter().enumerate() {
                for (column, value) in values.iter().enumerate() {
                    output.column_mut(column).set_value(row, value)?;
                }
            }
            output.set_len(count);
            state.position += count as u64;
            Ok(rest.len() > count)
        })
}
