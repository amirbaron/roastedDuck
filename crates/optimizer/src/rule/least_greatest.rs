//! `least(x, x)` and `greatest(x, x)` are `x` (DuckDB 2.0.1's
//! `LeastGreatestSimplificationRule`), for a non-volatile `x`.

use roastedduck_common::Result;
use roastedduck_planner::{Expression, ExpressionKind};

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;

pub fn least_greatest_simplification(
    _: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let return_type = expression.return_type.clone();
    let ExpressionKind::Function(function) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let name: &[u8] = &function.function.name;
    if !matches!(name, b"least" | b"greatest") || function.children.len() != 2 {
        return Ok(RuleOutcome::Unchanged);
    }
    if function.children[0].is_volatile() || !function.children[0].equals(&function.children[1]) {
        return Ok(RuleOutcome::Unchanged);
    }
    // `Expression::PreserveReturnType`.
    let mut result = function.children.swap_remove(0);
    result.return_type = return_type;
    Ok(RuleOutcome::Replaced(result))
}
