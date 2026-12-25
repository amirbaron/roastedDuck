//! `list_contains` of a constant list (DuckDB 2.0.1's `ContainsToInClauseRule`): a NULL
//! list gives NULL whatever the probe, a list without non-NULL elements gives `false` (or
//! NULL for a NULL probe), and otherwise a non-constant probe becomes an IN clause over the
//! list's elements.

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_function::cast::ValueCast;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;
use crate::expression_util::{can_throw, constant_or_null, try_evaluate_scalar};

/// The functions the rule matches (`ManyFunctionMatcher`).
const FUNCTIONS: [&[u8]; 5] = [b"contains", b"list_contains", b"list_has", b"array_contains", b"array_has"];

pub fn contains_to_in_clause(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    if !FUNCTIONS.contains(&&*function.function.name) || function.children.len() != 2 {
        return Ok(RuleOutcome::Unchanged);
    }
    // `FoldableConstantMatcher` on the list, any expression as the probe.
    let (list_arg, probe_arg) = (&function.children[0], &function.children[1]);
    if !list_arg.is_foldable() {
        return Ok(RuleOutcome::Unchanged);
    }
    let Some(list_value) = try_evaluate_scalar(context.client, list_arg) else {
        return Ok(RuleOutcome::Unchanged);
    };
    // A NULL list: the result is NULL whatever the probe.
    if list_value.is_null() {
        return Ok(RuleOutcome::Replaced(Expression::constant(Value::null(
            LogicalType::BOOLEAN,
        ))));
    }
    // Strings, maps and structs are left alone.
    if list_value.logical_type().id() != LogicalTypeId::List {
        return Ok(RuleOutcome::Unchanged);
    }
    let child_type = list_value
        .logical_type()
        .child_type()
        .cloned()
        .unwrap_or(LogicalType::SQLNULL);
    let elements = list_value.children().unwrap_or_default();
    let mut non_null = Vec::with_capacity(elements.len());
    for element in elements {
        if !element.is_null() {
            non_null.push(element.default_cast_as(&child_type)?);
        }
    }
    if non_null.is_empty() {
        if elements.is_empty() {
            // An empty list never contains anything, not even NULL; a volatile or throwing
            // probe is kept.
            if probe_arg.is_volatile() || can_throw(probe_arg) {
                return Ok(RuleOutcome::Unchanged);
            }
            return Ok(RuleOutcome::Replaced(Expression::constant(Value::boolean(
                false,
            ))));
        }
        let probe = probe_arg.clone();
        return Ok(RuleOutcome::Replaced(constant_or_null(
            context.client,
            vec![probe],
            Value::boolean(false),
        )?));
    }
    // A constant probe is left to constant folding.
    if probe_arg.is_foldable() {
        return Ok(RuleOutcome::Unchanged);
    }
    let mut children = Vec::with_capacity(non_null.len() + 1);
    children.push(probe_arg.clone());
    children.extend(non_null.into_iter().map(Expression::constant));
    Ok(RuleOutcome::Replaced(Expression::operator(
        ExpressionType::CompareIn,
        LogicalType::BOOLEAN,
        children,
    )))
}
