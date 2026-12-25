//! `switch` (DuckDB's `core_functions/scalar/map/switch.cpp`): a CASE written as a call,
//! `switch(x, MAP {key: value, ...}, default)`, which the binder replaces by the CASE.

use roastedduck_ast::ExpressionType;
use roastedduck_common::{Error, Result};
use roastedduck_function::{NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_planner::ClientContext;
use roastedduck_planner::expression::{BoundCaseCheck, BoundCaseExpression, Expression, ExpressionKind};
use roastedduck_planner::function_binder::{RewriteExpression, add_cast_to_type, max_logical_type};
use roastedduck_types::{LogicalType, LogicalTypeId, TemplateTypeInfo, TypeInfo, Value};

/// `LogicalType::TEMPLATE(name)`.
fn template(name: &str) -> LogicalType {
    LogicalType::with_info(
        LogicalTypeId::Template,
        TypeInfo::Template(TemplateTypeInfo {
            name: name.to_owned(),
        }),
    )
}

/// `SwitchFun::GetFunctions`.
pub(crate) fn switch_functions() -> ScalarFunctionSet {
    let key = template("K");
    let value = template("V");
    let map = LogicalType::map(key.clone(), value.clone());
    let mut set = ScalarFunctionSet::new("switch");
    for (map_index, arguments) in [
        (1, vec![key.clone(), map.clone()]),
        (1, vec![key.clone(), map.clone(), value.clone()]),
        (0, vec![map.clone(), value.clone()]),
        (0, vec![map.clone()]),
    ] {
        let mut function = ScalarFunction::new("switch", arguments, value.clone(), |_, _, _| {
            Err(Error::internal("switch is replaced by a CASE when bound"))
        });
        // A NULL base or default must still evaluate the CASE. Only the
        // resolved overload knows which argument is the cases map.
        function.null_handling = NullHandling::Special;
        function.rewrite_expression = Some(RewriteExpression::erased(move |context, bound| {
            switch_bind_expression(context, bound, map_index)
        }));
        set.add(function);
    }
    set
}

/// Evaluate the foldable cases map once, after the binder has applied
/// the overload's casts. Every entry becomes a WHEN/THEN pair.
fn switch_bind_expression(
    context: &ClientContext,
    bound: Expression,
    map_index: usize,
) -> Result<Expression> {
    let ExpressionKind::Function(function) = bound.kind else {
        return Err(Error::internal("switch did not bind to a function call"));
    };
    let mut children = function.children;
    let cases = children.remove(map_index);
    if !cases.is_foldable() {
        return Err(Error::binder("SWITCH expected a constant map for the cases"));
    }
    let cases = context.evaluator.evaluate_scalar(&cases)?;
    let entries = cases
        .children()
        .ok_or_else(|| Error::binder("SWITCH expected a constant map for the cases"))?;
    if entries.is_empty() {
        return Err(Error::binder("No values provided for SWITCH expression"));
    }
    let return_type = cases
        .logical_type()
        .map_key_value()
        .ok_or_else(|| Error::binder("SWITCH expected a constant map for the cases"))?
        .1
        .clone();
    let mut children = children.into_iter();
    let base = if map_index == 1 { children.next() } else { None };
    let default = children.next();
    let mut case_checks = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some([key, value]) = entry.children() else {
            return Err(Error::internal("Invalid entry in SWITCH cases map"));
        };
        let key = Expression::constant(key.clone());
        let when_expr = match &base {
            Some(base) => {
                let ty = max_logical_type(context, &base.return_type, &key.return_type)?;
                Expression::comparison(
                    ExpressionType::CompareEqual,
                    base.clone(),
                    add_cast_to_type(context, key, &ty, false)?,
                )
            }
            None => add_cast_to_type(context, key, &LogicalType::BOOLEAN, false)?,
        };
        case_checks.push(BoundCaseCheck {
            when_expr,
            then_expr: Expression::constant(value.clone()),
        });
    }
    let else_expr = default.unwrap_or_else(|| Expression::constant(Value::null(return_type.clone())));
    Ok(Expression::new(
        ExpressionType::CaseExpr,
        return_type,
        ExpressionKind::Case(Box::new(BoundCaseExpression {
            case_checks,
            else_expr,
        })),
    ))
}
