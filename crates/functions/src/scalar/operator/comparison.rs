//! DuckDB 2.0.1's comparison functions (`src/function/scalar/comparison/comparison.cpp`)
//! and `__between` (`between.cpp`).
//!
//! 2.0.1 binds every comparison as one of these functions. roastedDuck keeps its own
//! comparison and BETWEEN expressions; the functions exist so that the catalog lists them
//! and a call such as `"="(a, b)` binds like the operator (the planner's function binder
//! rewrites it into a comparison, see `ComparisonBind`).

use roastedduck_common::Error;
use roastedduck_function::{NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, Vector};

/// The comparison functions in registration order (`OperatorLessThanFun`, ...).
pub const COMPARISON_FUNCTIONS: [&str; 8] = [
    "<",
    "<=",
    "=",
    ">",
    ">=",
    "IS DISTINCT FROM",
    "IS NOT DISTINCT FROM",
    "!=",
];

/// `GetComparisonFunctionInternal`: `(left ANY, right ANY) -> BOOLEAN`. Calls are bound as
/// comparisons, so the function itself never runs.
fn comparison_function(name: &'static str) -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        name,
        vec![LogicalType::ANY, LogicalType::ANY],
        LogicalType::BOOLEAN,
        move |_: &DataChunk, _: &mut roastedduck_function::FunctionState, _: &mut Vector| {
            Err(Error::internal(format!("comparison function {name} executed")))
        },
    );
    if matches!(name, "IS DISTINCT FROM" | "IS NOT DISTINCT FROM") {
        function.null_handling = NullHandling::Special;
    }
    let mut set = ScalarFunctionSet::new(name);
    set.add(function);
    set
}

/// The comparison function sets.
pub fn comparison_functions() -> Vec<ScalarFunctionSet> {
    COMPARISON_FUNCTIONS.into_iter().map(comparison_function).collect()
}

/// `BetweenFun`: `__between(input ANY, lower ANY, upper ANY) -> BOOLEAN`, which users
/// cannot call (`BindBetweenFun`).
pub fn between_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "__between",
        vec![LogicalType::ANY, LogicalType::ANY, LogicalType::ANY],
        LogicalType::BOOLEAN,
        |_: &DataChunk, _: &mut roastedduck_function::FunctionState, _: &mut Vector| {
            Err(Error::internal("__between executed"))
        },
    )
    .with_bind(|_, _| Err(Error::invalid_input("Between function cannot be called directly")));
    function.null_handling = NullHandling::Special;
    let mut set = ScalarFunctionSet::new("__between");
    set.add(function);
    set
}
