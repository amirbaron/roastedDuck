//! Whether an expression can raise an error (DuckDB's `Expression::CanThrow`), shared by
//! decorrelation and the optimizer. The cast rules it rests on
//! (`BoundCastExpression::CastCanThrow` and `CastIsInvertible`) are in
//! `roastedduck_function::cast`.
//!
//! As in DuckDB 2.0.1, a function call can throw when its bound overload is marked fallible
//! (`ScalarFunction::errors`, set where DuckDB calls `SetFallible`, and changed by some binds
//! for the call they bind), when its lambda can, or when an argument can; a cast can throw
//! unless its types rule every failure out.

pub use roastedduck_function::cast::{bound_cast_can_throw, cast_can_throw, cast_is_invertible};

use super::{Expression, ExpressionKind};

/// Whether evaluating the expression can raise an error (DuckDB's `Expression::CanThrow`).
pub fn can_throw(expression: &Expression) -> bool {
    match &expression.kind {
        // `BoundFunctionExpression::CanThrow`
        ExpressionKind::Function(function) => {
            if function.function.can_throw() || function.lambda.as_deref().is_some_and(can_throw) {
                return true;
            }
        }
        // 2.0.1's casts are `__cast` functions whose error mode is `BoundCastCanThrow`.
        ExpressionKind::Cast(cast) => {
            if bound_cast_can_throw(
                &cast.bound_cast,
                &cast.child.return_type,
                &expression.return_type,
                cast.try_cast,
            ) {
                return true;
            }
        }
        _ => {}
    }
    expression.children().into_iter().any(can_throw)
}
