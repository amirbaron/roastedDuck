//! Table functions that do something once when they run and tell about it in a few rows.

use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::{FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput};
use roastedduck_types::{DataChunk, LogicalType, Value};

pub(crate) type Rows = Vec<Vec<Value>>;

/// What a call does when it runs, and the rows it returns.
pub(crate) struct Action(pub Box<dyn Fn() -> Result<Rows> + Send + Sync>);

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
pub(crate) fn action_function(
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
                .ok_or_else(|| Error::internal("a table function without its bind data"))?;
            let rows = match &state.local {
                Some(rows) => rows,
                None => state.local.insert(Box::new((call.action.0)()?)),
            };
            let rows = rows
                .downcast_ref::<Rows>()
                .ok_or_else(|| Error::internal("a table function with the state of another one"))?;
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
