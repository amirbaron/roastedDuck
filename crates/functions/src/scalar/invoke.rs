//! `invoke(lambda x, ...: body, arg, ...)` executes a scalar lambda once
//! per input row. The binder has moved the body into the bound function
//! and appended captured columns after the explicit arguments.
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{
    BindInput, FunctionData, FunctionState, InvokeBindData, NullHandling, ScalarFunction, ScalarFunctionSet,
};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Vector};

fn arity_error(expected: &str, actual: usize) -> Error {
    Error::binder(format!(
        "The number of lambda parameters does not match the number of arguments passed to the \
         'invoke' function, expected {expected}, got {actual}."
    ))
}

fn parameter_type(types: &[LogicalType], index: usize) -> Result<LogicalType> {
    types
        .get(index + 1)
        .cloned()
        .ok_or_else(|| arity_error(&format!("at least {}", index + 1), types.len().saturating_sub(1)))
}

fn bind(function: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    let lambda = input
        .lambda
        .as_ref()
        .ok_or_else(|| Error::binder("Invalid lambda expression passed to 'invoke' function."))?;
    let count = input.argument_types.len().saturating_sub(1);
    if count != lambda.parameter_count {
        return Err(arity_error(&lambda.parameter_count.to_string(), count));
    }
    function.return_type = lambda.return_type.clone();
    Ok(Some(Arc::new(InvokeBindData {
        parameter_count: count,
        parameter_names: lambda.parameter_names.clone(),
    })))
}

fn execute(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let count = state
        .bind_data
        .as_deref()
        .and_then(|data| data.as_any().downcast_ref::<InvokeBindData>())
        .ok_or_else(|| Error::internal("invoke requires bound parameters"))?
        .parameter_count;
    if count > args.column_count() {
        return Err(Error::internal("invoke parameter count exceeds input width"));
    }
    // The innermost lambda's parameters occupy reversed slots. Outer
    // parameters and ordinary column captures already have their final order.
    let (parameters, captures) = args.columns().split_at(count);
    let columns = parameters.iter().rev().chain(captures).cloned().collect();
    let lambda = state
        .lambda
        .as_mut()
        .ok_or_else(|| Error::internal("invoke requires a bound lambda"))?;
    *result = lambda.execute(&DataChunk::new(columns, args.len()))?;
    Ok(())
}

pub fn functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "invoke",
        vec![LogicalType::simple(LogicalTypeId::Lambda), LogicalType::ANY],
        LogicalType::ANY,
        execute,
    )
    .with_bind(bind);
    function.varargs = Some(LogicalType::ANY);
    function.null_handling = NullHandling::Special;
    function.bind_lambda = Some(parameter_type);
    let mut set = ScalarFunctionSet::new("invoke");
    set.add(function);
    set.fallible()
}
