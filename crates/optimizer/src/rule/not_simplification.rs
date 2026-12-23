//! `NOT` over a comparison or a conjunction (DuckDB 2.0.1's
//! `NotComparisonSimplificationRule` and `NotConjunctionSimplificationRule`): `NOT (a < b)`
//! becomes `a >= b`, and `NOT (x AND y)` becomes `NOT x OR NOT y` (De Morgan) when the
//! conjunction neither is volatile nor can throw.

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::LogicalType;

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;
use crate::expression_util::can_throw;

/// `NegateComparisonExpression`.
pub(super) const fn negate_comparison(expression_type: ExpressionType) -> Option<ExpressionType> {
    use ExpressionType as E;
    Some(match expression_type {
        E::CompareEqual => E::CompareNotequal,
        E::CompareNotequal => E::CompareEqual,
        E::CompareLessthan => E::CompareGreaterthanorequalto,
        E::CompareGreaterthan => E::CompareLessthanorequalto,
        E::CompareLessthanorequalto => E::CompareGreaterthan,
        E::CompareGreaterthanorequalto => E::CompareLessthan,
        E::CompareDistinctFrom => E::CompareNotDistinctFrom,
        E::CompareNotDistinctFrom => E::CompareDistinctFrom,
        _ => return None,
    })
}

/// The only child of a `NOT`, if `expression` is one.
fn not_child(expression: &mut Expression) -> Option<&mut Expression> {
    if expression.expression_type != ExpressionType::OperatorNot {
        return None;
    }
    match &mut expression.kind {
        ExpressionKind::Operator(operator) if operator.children.len() == 1 => operator.children.first_mut(),
        _ => None,
    }
}

/// `NotComparisonSimplificationRule`: the negated comparison replaces the `NOT`.
pub fn not_comparison_simplification(
    _: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let Some(child) = not_child(expression) else {
        return Ok(RuleOutcome::Unchanged);
    };
    if !matches!(child.kind, ExpressionKind::Comparison(_)) {
        return Ok(RuleOutcome::Unchanged);
    }
    let Some(negated) = negate_comparison(child.expression_type) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let mut comparison = std::mem::replace(child, Expression::constant(roastedduck_types::Value::boolean(true)));
    comparison.expression_type = negated;
    Ok(RuleOutcome::Replaced(comparison))
}

/// `NotConjunctionSimplificationRule`: `NOT` moves into the terms and the conjunction
/// flips.
pub fn not_conjunction_simplification(
    _: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let Some(child) = not_child(expression) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let negated_type = match child.expression_type {
        ExpressionType::ConjunctionAnd => ExpressionType::ConjunctionOr,
        ExpressionType::ConjunctionOr => ExpressionType::ConjunctionAnd,
        _ => return Ok(RuleOutcome::Unchanged),
    };
    if child.is_volatile() || can_throw(child) {
        return Ok(RuleOutcome::Unchanged);
    }
    let ExpressionKind::Conjunction(conjunction) = &mut child.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let children = std::mem::take(&mut conjunction.children)
        .into_iter()
        .map(|term| Expression::operator(ExpressionType::OperatorNot, LogicalType::BOOLEAN, vec![term]))
        .collect();
    Ok(RuleOutcome::Replaced(Expression::conjunction(negated_type, children)))
}
