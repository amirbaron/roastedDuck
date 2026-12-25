//! DuckDB 2.0.1's `ConstantOrNullSimplification` pass runs after the expression
//! rewriter. Only a filter can discard an always-true predicate or become empty.

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_planner::expression_nullability::NotNullExpressionAnalyzer;
use roastedduck_planner::{ClientContext, Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_types::{LogicalType, Value};

pub(super) fn optimize(context: &ClientContext, plan: LogicalOperator) -> Result<LogicalOperator> {
    // A data-modifying CTE may append NULLs that the table statistics cannot see yet.
    // Volatility of an unrelated expression does not invalidate that proof.
    let allow_folding = !plan.has_side_effects();
    simplify_filters(context, plan, allow_folding)
}

fn simplify_filters(
    context: &ClientContext,
    mut op: LogicalOperator,
    allow_folding: bool,
) -> Result<LogicalOperator> {
    op.children = std::mem::take(&mut op.children)
        .into_iter()
        .map(|child| simplify_filters(context, child, allow_folding))
        .collect::<Result<_>>()?;
    let (LogicalKind::Filter { projection_map }, [input]) = (&op.kind, op.children.as_slice()) else {
        return Ok(op);
    };
    let analyzer = NotNullExpressionAnalyzer::new(None).with_context(context);
    for predicate in &mut op.expressions {
        simplify(context, predicate, input, &analyzer, allow_folding)?;
        if boolean_constant(predicate) == Some(false) {
            return crate::filter_pushdown::empty_result(op);
        }
    }
    op.expressions.retain(|expr| boolean_constant(expr) != Some(true));
    if op.expressions.is_empty() {
        if projection_map.is_empty() {
            return Ok(op.children.remove(0));
        }
        op.expressions.push(Expression::constant(Value::boolean(true)));
    }
    Ok(op)
}

fn boolean_constant(expr: &Expression) -> Option<bool> {
    expr.as_constant()?.as_bool()
}

fn constant_or_null(expr: &Expression) -> Option<(bool, &[Expression])> {
    let ExpressionKind::Function(function) = &expr.kind else {
        return None;
    };
    if expr.return_type != LogicalType::BOOLEAN || &*function.function.name != b"constant_or_null" {
        return None;
    }
    let (constant, args) = function.children.split_first()?;
    if args.is_empty() {
        return None;
    }
    Some((boolean_constant(constant)?, args))
}

fn simplify(
    context: &ClientContext,
    expr: &mut Expression,
    input: &LogicalOperator,
    analyzer: &NotNullExpressionAnalyzer<'_>,
    allow_folding: bool,
) -> Result<()> {
    expr.try_for_each_child_mut(|child| simplify(context, child, input, analyzer, allow_folding))?;
    if allow_folding
        && let Some((value, args)) = constant_or_null(expr)
        && args.iter().all(|arg| {
            !arg.is_volatile()
                && (arg.as_constant().is_some_and(|v| !v.is_null()) || analyzer.is_not_null(input, arg))
        })
    {
        *expr = Expression::constant(Value::boolean(value));
    } else if expr.expression_type == ExpressionType::OperatorNot
        && let ExpressionKind::Operator(op) = &expr.kind
        && let [child] = op.children.as_slice()
    {
        if let Some(value) = boolean_constant(child) {
            *expr = Expression::constant(Value::boolean(!value));
        } else if let Some((value, args)) = constant_or_null(child) {
            // Rebind the inverted constant since the execution kernel reads bind data.
            *expr = crate::expression_util::constant_or_null(context, args.to_vec(), Value::boolean(!value))?;
        }
    }
    Ok(())
}
