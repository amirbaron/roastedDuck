//! Equality of a string prefix with a constant (DuckDB 2.0.1's `StringPrefixRule` and
//! `InstrPrefixRule`, `string_prefix.cpp`): `left(s, n) = 'abc'`,
//! `substring(s, 1, n) = 'abc'` and `s[1:n] = 'abc'` become `prefix(s, 'abc')` when the
//! constant has `n` characters, `s = 'abc'` when it has fewer, and `false` (or NULL) when
//! it has more; `instr(s, 'abc') = 1` becomes `prefix(s, 'abc')`.

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_function::cast::ValueCast;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;
use crate::expression_util::constant_or_null;
use crate::optimizer::bind_scalar_function;

/// The value of a constant expression.
fn constant_value(expression: &Expression) -> Option<&Value> {
    match &expression.kind {
        ExpressionKind::Constant(constant) => Some(&constant.value),
        _ => None,
    }
}

/// A constant as BIGINT (`GetValue<int64_t>`).
fn as_bigint(value: &Value) -> Result<Option<i64>> {
    Ok(value.default_cast_as(&LogicalType::BIGINT)?.as_i64())
}

/// The function and constant sides of an equality (`ComparisonExpressionMatcher` with
/// the UNORDERED policy: the function on the left is tried first).
fn split_equality(
    expression: &mut Expression,
    matches: impl Fn(&Expression) -> bool,
    constant_type: LogicalTypeId,
) -> Option<(&mut Expression, Value)> {
    if expression.expression_type != ExpressionType::CompareEqual {
        return None;
    }
    let ExpressionKind::Comparison(comparison) = &mut expression.kind else {
        return None;
    };
    let is_constant =
        |side: &Expression| constant_value(side).is_some() && side.return_type.id() == constant_type;
    let comparison = &mut **comparison;
    if matches(&comparison.left) && is_constant(&comparison.right) {
        let constant = constant_value(&comparison.right)?.clone();
        return Some((&mut comparison.left, constant));
    }
    if is_constant(&comparison.left) && matches(&comparison.right) {
        let constant = constant_value(&comparison.left)?.clone();
        return Some((&mut comparison.right, constant));
    }
    None
}

/// A function of one of `names` returning `return_type` with any first argument and a
/// constant second one (`SOME_ORDERED` with `exact` false, `ORDERED` with `exact`).
fn is_call(expression: &Expression, names: &[&[u8]], return_type: LogicalTypeId, exact: bool) -> bool {
    let ExpressionKind::Function(function) = &expression.kind else {
        return false;
    };
    names.contains(&&*function.function.name)
        && expression.return_type.id() == return_type
        && if exact {
            function.children.len() == 2
        } else {
            function.children.len() >= 2
        }
        && constant_value(&function.children[1]).is_some()
}

/// The number of characters of a string (`Length<string_t, int64_t>`: bytes that do not
/// continue a UTF-8 sequence).
fn character_count(bytes: &[u8]) -> i64 {
    bytes.iter().filter(|&&byte| byte & 0xC0 != 0x80).count() as i64
}

const PREFIX_FUNCTIONS: [&[u8]; 5] = [b"left", b"array_slice", b"list_slice", b"substring", b"substr"];

/// `StringPrefixRule`.
pub fn string_prefix(context: &RuleContext<'_>, expression: &mut Expression, _: bool) -> Result<RuleOutcome> {
    let comparison_type = expression.return_type.clone();
    let Some((call, constant)) = split_equality(
        expression,
        |side| is_call(side, &PREFIX_FUNCTIONS, LogicalTypeId::Varchar, false),
        LogicalTypeId::Varchar,
    ) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let null = || -> Result<RuleOutcome> {
        Ok(RuleOutcome::Replaced(Expression::constant(Value::null(
            comparison_type.clone(),
        ))))
    };
    if constant.is_null() {
        return null();
    }
    let ExpressionKind::Function(function) = &mut call.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let equality = |input: Expression, constant: &Value| -> Result<RuleOutcome> {
        Ok(RuleOutcome::Replaced(Expression::comparison(
            ExpressionType::CompareEqual,
            input,
            Expression::constant(constant.clone()),
        )))
    };
    let name: &[u8] = &function.function.name;
    let children = &mut function.children;
    let num_characters = match name {
        b"left" => {
            let Some(count) = constant_value(&children[1]) else {
                return Ok(RuleOutcome::Unchanged);
            };
            if count.is_null() {
                return null();
            }
            match as_bigint(count)? {
                Some(count) if (0..=i64::from(u32::MAX)).contains(&count) => count,
                _ => return Ok(RuleOutcome::Unchanged),
            }
        }
        b"substring" | b"substr" => {
            let Some(start) = constant_value(&children[1]) else {
                return Ok(RuleOutcome::Unchanged);
            };
            if start.is_null() {
                return null();
            }
            if as_bigint(start)? != Some(1) {
                return Ok(RuleOutcome::Unchanged);
            }
            if children.len() == 2 {
                return equality(children.swap_remove(0), &constant);
            }
            let Some(length) = children.get(2).and_then(constant_value) else {
                return Ok(RuleOutcome::Unchanged);
            };
            if length.is_null() {
                return null();
            }
            match as_bigint(length)? {
                Some(length) if (0..=i64::from(u32::MAX)).contains(&length) => length,
                _ => return Ok(RuleOutcome::Unchanged),
            }
        }
        _ => {
            // `array_slice` / `list_slice` over a string.
            if children.len() != 3 {
                return Ok(RuleOutcome::Unchanged);
            }
            let Some(end) = constant_value(&children[2]).cloned() else {
                return Ok(RuleOutcome::Unchanged);
            };
            let Some(begin) = constant_value(&children[1]) else {
                return Ok(RuleOutcome::Unchanged);
            };
            if begin.is_null() {
                return null();
            }
            if begin.logical_type().id() != LogicalTypeId::List && !matches!(as_bigint(begin)?, Some(0 | 1)) {
                return Ok(RuleOutcome::Unchanged);
            }
            if end.is_null() {
                return null();
            }
            if end.logical_type().id() == LogicalTypeId::List {
                return equality(children.swap_remove(0), &constant);
            }
            match as_bigint(&end)? {
                Some(end) if end >= 0 => end,
                _ => return Ok(RuleOutcome::Unchanged),
            }
        }
    };
    let constant_length = character_count(constant.as_bytes().unwrap_or_default());
    let input = children.swap_remove(0);
    if constant_length > num_characters {
        return Ok(RuleOutcome::Replaced(constant_or_null(
            context.client,
            vec![input],
            Value::boolean(false),
        )?));
    }
    if constant_length < num_characters {
        return equality(input, &constant);
    }
    Ok(RuleOutcome::Replaced(bind_scalar_function(
        context.client,
        "prefix",
        vec![input, Expression::constant(constant)],
        false,
    )?))
}

/// `InstrPrefixRule`.
pub fn instr_prefix(context: &RuleContext<'_>, expression: &mut Expression, _: bool) -> Result<RuleOutcome> {
    let Some((call, position)) = split_equality(
        expression,
        |side| {
            is_call(
                side,
                &[b"instr", b"position", b"strpos"],
                LogicalTypeId::BigInt,
                true,
            )
        },
        LogicalTypeId::BigInt,
    ) else {
        return Ok(RuleOutcome::Unchanged);
    };
    if position.is_null() || as_bigint(&position)? != Some(1) {
        return Ok(RuleOutcome::Unchanged);
    }
    let ExpressionKind::Function(function) = &mut call.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let Some(needle) = constant_value(&function.children[1]).cloned() else {
        return Ok(RuleOutcome::Unchanged);
    };
    if needle.is_null() {
        return Ok(RuleOutcome::Unchanged);
    }
    let input = function.children.swap_remove(0);
    Ok(RuleOutcome::Replaced(bind_scalar_function(
        context.client,
        "prefix",
        vec![input, Expression::constant(needle)],
        false,
    )?))
}
