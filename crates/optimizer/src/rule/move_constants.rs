//! Moving constants across a comparison: `x + 1 = 10` becomes `x = 9` (DuckDB's
//! `MoveConstantsRule`).

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_function::cast::ValueCast;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::{LogicalType, Value};

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;
use crate::expression_util::{constant_or_null, flip_comparison};

/// The position of the integral constant child of an integral `+`, `-` or `*` call
/// whose other child is integral too (the rule's arithmetic matcher).
fn arithmetic_constant_child(expression: &Expression) -> Option<usize> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return None;
    };
    if !matches!(&*function.function.name, b"+" | b"-" | b"*")
        || !expression.return_type.is_integral()
        || function.children.len() != 2
    {
        return None;
    }
    let constant = function.children.iter().position(|child| {
        matches!(child.kind, ExpressionKind::Constant(_)) && child.return_type.is_integral()
    })?;
    function.children[1 - constant]
        .return_type
        .is_integral()
        .then_some(constant)
}

/// `value` cast to `ty`, or `None` if it does not fit (DuckDB's in-place
/// `Value::DefaultTryCastAs`).
fn try_cast(value: i128, ty: &LogicalType) -> Option<Value> {
    Value::hugeint(value).try_cast(ty).ok()
}

pub fn move_constants(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let comparison_type = expression.expression_type;
    let return_type = expression.return_type.clone();
    let ExpressionKind::Comparison(comparison) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    // UNORDERED policy: one side a constant, the other the arithmetic (left tried first).
    let outer_left = if matches!(comparison.left.kind, ExpressionKind::Constant(_))
        && arithmetic_constant_child(&comparison.right).is_some()
    {
        true
    } else if matches!(comparison.right.kind, ExpressionKind::Constant(_))
        && arithmetic_constant_child(&comparison.left).is_some()
    {
        false
    } else {
        return Ok(RuleOutcome::Unchanged);
    };
    let (outer, arithmetic) = if outer_left {
        (&mut comparison.left, &mut comparison.right)
    } else {
        (&mut comparison.right, &mut comparison.left)
    };
    let Some(inner_index) = arithmetic_constant_child(arithmetic) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let arithmetic_child_index = 1 - inner_index;
    let (Some(outer_constant), ExpressionKind::Function(function)) =
        (outer.as_constant().cloned(), &mut arithmetic.kind)
    else {
        return Ok(RuleOutcome::Unchanged);
    };
    let Some(inner_constant) = function.children[inner_index].as_constant().cloned() else {
        return Ok(RuleOutcome::Unchanged);
    };
    if inner_constant.is_null() || outer_constant.is_null() {
        if matches!(
            comparison_type,
            ExpressionType::CompareDistinctFrom | ExpressionType::CompareNotDistinctFrom
        ) {
            return Ok(RuleOutcome::Unchanged);
        }
        return Ok(RuleOutcome::Replaced(Expression::constant(Value::null(
            return_type,
        ))));
    }
    let constant_type = outer.return_type.clone();
    let (Some(outer_value), Some(inner_value)) = (outer_constant.as_i128(), inner_constant.as_i128()) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let mut new_comparison = comparison_type;
    let impossible = |function: &mut roastedduck_planner::expression::BoundFunctionExpression,
                      result: bool| {
        let child = function.children.swap_remove(arithmetic_child_index);
        constant_or_null(context.client, vec![child], Value::boolean(result)).map(RuleOutcome::Replaced)
    };
    let name = function.function.name.clone();
    let result_value = match &*name {
        b"+" => {
            let Some(value) = outer_value.checked_sub(inner_value) else {
                return Ok(RuleOutcome::Unchanged);
            };
            match try_cast(value, &constant_type) {
                Some(value) => value,
                None if comparison_type == ExpressionType::CompareEqual => {
                    return impossible(function, false);
                }
                None => return Ok(RuleOutcome::Unchanged),
            }
        }
        b"-" if arithmetic_child_index == 0 => {
            let Some(value) = outer_value.checked_add(inner_value) else {
                return Ok(RuleOutcome::Unchanged);
            };
            match try_cast(value, &constant_type) {
                Some(value) => value,
                None if comparison_type == ExpressionType::CompareEqual => {
                    return impossible(function, false);
                }
                None => return Ok(RuleOutcome::Unchanged),
            }
        }
        b"-" => {
            let Some(value) = inner_value.checked_sub(outer_value) else {
                return Ok(RuleOutcome::Unchanged);
            };
            let value = match try_cast(value, &constant_type) {
                Some(value) => value,
                None if comparison_type == ExpressionType::CompareEqual => {
                    return impossible(function, false);
                }
                None => return Ok(RuleOutcome::Unchanged),
            };
            new_comparison = flip_comparison(comparison_type);
            value
        }
        _ => {
            if inner_value == 0 {
                // `x * 0` is left to the arithmetic simplification.
                return Ok(RuleOutcome::Unchanged);
            }
            if (outer_value == i128::MIN && inner_value == -1) || outer_value % inner_value != 0 {
                let is_equality = comparison_type == ExpressionType::CompareEqual;
                let is_inequality = comparison_type == ExpressionType::CompareNotequal;
                if is_equality || is_inequality {
                    return impossible(function, is_inequality);
                }
                return Ok(RuleOutcome::Unchanged);
            }
            if inner_value < 0 {
                new_comparison = flip_comparison(comparison_type);
            }
            match try_cast(outer_value / inner_value, &constant_type) {
                Some(value) => value,
                None if matches!(
                    comparison_type,
                    ExpressionType::CompareEqual | ExpressionType::CompareNotequal
                ) =>
                {
                    return impossible(function, comparison_type == ExpressionType::CompareNotequal);
                }
                // Division by -1 can move the constant above the type's
                // maximum. An ordered comparison must keep its direction
                // and still raise any overflow of the original product.
                None => return Ok(RuleOutcome::Unchanged),
            }
        }
    };
    let arithmetic_child = function.children.swap_remove(arithmetic_child_index);
    *outer = Expression::constant(result_value);
    *arithmetic = arithmetic_child;
    expression.expression_type = new_comparison;
    Ok(RuleOutcome::Changed)
}

/// DuckDB's `MoveUnaryMinusRule`. Move a negation to the constant side and
/// reverse the ordering. NaN sorts last even after negation.
pub fn move_unary_minus(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    use ExpressionType as E;
    use roastedduck_types::LogicalTypeId as L;
    let op = expression.expression_type;
    let ExpressionKind::Comparison(comparison) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let (outer, negation, oriented) = if comparison.left.as_constant().is_some() {
        (&mut comparison.left, &mut comparison.right, flip_comparison(op))
    } else {
        (&mut comparison.right, &mut comparison.left, op)
    };
    let (Some(value), ExpressionKind::Function(function)) = (outer.as_constant(), &mut negation.kind) else {
        return Ok(RuleOutcome::Unchanged);
    };
    if &*function.function.name != b"-"
        || !negation.return_type.is_numeric()
        || matches!(
            negation.return_type.id(),
            L::UTinyInt | L::USmallInt | L::UInteger | L::UBigInt | L::UHugeInt
        )
    {
        return Ok(RuleOutcome::Unchanged);
    }
    let [input] = function.children.as_slice() else {
        return Ok(RuleOutcome::Unchanged);
    };
    if value.is_null() {
        return Ok(
            if matches!(op, E::CompareDistinctFrom | E::CompareNotDistinctFrom) {
                RuleOutcome::Unchanged
            } else {
                RuleOutcome::Replaced(Expression::constant(Value::null(LogicalType::BOOLEAN)))
            },
        );
    }
    let ty = value.logical_type();
    let mut guard = None;
    let negated = if let Some(number) = value.as_f64() {
        if flip_comparison(op) != op {
            // Duplicating a volatile or throwing expression to test for NaN is unsafe.
            if number.is_nan()
                || !matches!(
                    input.kind,
                    ExpressionKind::ColumnRef(_) | ExpressionKind::Reference(_)
                )
            {
                return Ok(RuleOutcome::Unchanged);
            }
            let isnan =
                crate::optimizer::bind_scalar_function(context.client, "isnan", vec![input.clone()], false)?;
            guard = Some(
                if matches!(oriented, E::CompareGreaterthan | E::CompareGreaterthanorequalto) {
                    (E::ConjunctionOr, isnan)
                } else {
                    (
                        E::ConjunctionAnd,
                        Expression::operator(E::OperatorNot, LogicalType::BOOLEAN, vec![isnan]),
                    )
                },
            );
        }
        let Ok(result) = Value::double(-number).try_cast(ty) else {
            return Ok(RuleOutcome::Unchanged);
        };
        result
    } else {
        let Some(number) = value.as_i128().and_then(i128::checked_neg) else {
            return Ok(RuleOutcome::Unchanged);
        };
        if ty.id() == L::Decimal {
            let Some((width, scale)) = ty.decimal_properties() else {
                return Ok(RuleOutcome::Unchanged);
            };
            Value::decimal(number, width, scale)
        } else if let Some(result) = try_cast(number, ty) {
            result
        } else if matches!(op, E::CompareEqual | E::CompareNotequal) {
            return Ok(RuleOutcome::Replaced(constant_or_null(
                context.client,
                vec![input.clone()],
                Value::boolean(op == E::CompareNotequal),
            )?));
        } else {
            return Ok(RuleOutcome::Unchanged);
        }
    };
    *outer = Expression::constant(negated);
    *negation = function.children.swap_remove(0);
    expression.expression_type = flip_comparison(op);
    if let Some((conjunction, predicate)) = guard {
        return Ok(RuleOutcome::Replaced(Expression::conjunction(
            conjunction,
            vec![expression.clone(), predicate],
        )));
    }
    Ok(RuleOutcome::Changed)
}
