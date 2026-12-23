//! Comparisons with constants (DuckDB's `ComparisonSimplificationRule`): a comparison
//! with NULL is NULL or a check for NULL, a comparison with a comparison's outcome is that
//! comparison or its negation, and `CAST(x AS T) <op> constant` compares `x` with the constant
//! cast back when the cast is invertible. Also `CAST(x AS T) IN (constants)` (DuckDB's
//! `InClauseSimplificationRule`).

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_function::cast::ValueCast;
use roastedduck_planner::{Expression, ExpressionKind, LogicalOperatorType};
use roastedduck_types::{Date, LogicalType, LogicalTypeId, Value};

use super::RuleOutcome;
use super::not_simplification::negate_comparison;
use crate::expression_rewriter::RuleContext;
use roastedduck_planner::expression::cast_is_invertible;

use crate::expression_util::{constant_or_null, evaluate_scalar, try_evaluate_scalar};

/// The microseconds in a day.
const MICROS_PER_DAY: i64 = 86_400_000_000;

/// What comparing a DATE column against a non-midnight TIMESTAMP constant amounts to
/// (DuckDB's `DateTimestampComparisonIsInvertible`): `Err(expression)` replaces the whole
/// comparison; `Ok(Some(date))` is the date to compare with; `Ok(None)` gives up.
fn date_timestamp_comparison(
    context: &RuleContext<'_>,
    comparison_type: ExpressionType,
    column: &Expression,
    constant: &Value,
    cast_constant: &Value,
    column_ref_left: bool,
) -> Result<std::result::Result<Option<Value>, Expression>> {
    use ExpressionType as E;
    let Some(timestamp) = constant.as_timestamp() else {
        return Ok(Ok(Some(cast_constant.clone())));
    };
    if !timestamp.is_finite() {
        return Ok(Ok(None));
    }
    if timestamp.0.rem_euclid(MICROS_PER_DAY) == 0 {
        return Ok(Ok(Some(cast_constant.clone())));
    }
    let add_one_day = match comparison_type {
        E::CompareEqual => {
            return Ok(Err(constant_or_null(
                context.client,
                vec![column.clone()],
                Value::boolean(false),
            )?));
        }
        E::CompareNotequal => {
            return Ok(Err(constant_or_null(
                context.client,
                vec![column.clone()],
                Value::boolean(true),
            )?));
        }
        E::CompareDistinctFrom => return Ok(Err(Expression::constant(Value::boolean(true)))),
        E::CompareNotDistinctFrom => return Ok(Err(Expression::constant(Value::boolean(false)))),
        E::CompareLessthan | E::CompareGreaterthanorequalto => column_ref_left,
        E::CompareLessthanorequalto | E::CompareGreaterthan => !column_ref_left,
        _ => return Ok(Ok(None)),
    };
    if add_one_day {
        let Some(date) = cast_constant.as_date() else {
            return Ok(Ok(None));
        };
        return Ok(Ok(Some(Value::date(Date(date.0 + 1)))));
    }
    Ok(Ok(Some(cast_constant.clone())))
}

/// Whether every value of the integral `source_type` survives a cast to the floating point
/// `target_type` (DuckDB's `IsLosslessIntegralToFloatingCast`).
fn is_lossless_integral_to_floating_cast(source_type: &LogicalType, target_type: &LogicalType) -> bool {
    use LogicalTypeId as L;
    match target_type.id() {
        L::Double => matches!(
            source_type.id(),
            L::TinyInt | L::SmallInt | L::Integer | L::UTinyInt | L::USmallInt | L::UInteger
        ),
        L::Float => matches!(
            source_type.id(),
            L::TinyInt | L::SmallInt | L::UTinyInt | L::USmallInt
        ),
        _ => false,
    }
}

/// The side of a comparison that replaces it.
fn take(side: &mut Expression) -> Expression {
    std::mem::replace(side, Expression::constant(Value::default()))
}

pub fn comparison_simplification(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    is_root: bool,
) -> Result<RuleOutcome> {
    let comparison_type = expression.expression_type;
    let ExpressionKind::Comparison(comparison) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    // SOME policy with one foldable matcher: the left side if foldable, else the right.
    let column_ref_left = if comparison.left.is_foldable() {
        false
    } else if comparison.right.is_foldable() {
        true
    } else {
        return Ok(RuleOutcome::Unchanged);
    };
    let constant_expr = if column_ref_left {
        &comparison.right
    } else {
        &comparison.left
    };
    let Some(constant_value) = try_evaluate_scalar(context.client, constant_expr) else {
        return Ok(RuleOutcome::Unchanged);
    };
    if constant_value.is_null()
        && !matches!(
            comparison_type,
            ExpressionType::CompareNotDistinctFrom | ExpressionType::CompareDistinctFrom
        )
    {
        return Ok(RuleOutcome::Replaced(Expression::constant(Value::null(
            LogicalType::BOOLEAN,
        ))));
    }
    let column_ref_expr = if column_ref_left {
        &mut comparison.left
    } else {
        &mut comparison.right
    };
    if constant_value.is_null() && matches!(column_ref_expr.kind, ExpressionKind::ColumnRef(_)) {
        let check = if comparison_type == ExpressionType::CompareNotDistinctFrom {
            ExpressionType::OperatorIsNull
        } else {
            ExpressionType::OperatorIsNotNull
        };
        let column = take(column_ref_expr);
        return Ok(RuleOutcome::Replaced(Expression::operator(
            check,
            LogicalType::BOOLEAN,
            vec![column],
        )));
    }
    if let (ExpressionKind::Comparison(_), Some(outcome)) = (&column_ref_expr.kind, constant_value.as_bool())
    {
        // Where only true passes, NULL and false are the same.
        let in_filter = is_root && context.op_type == LogicalOperatorType::LogicalFilter;
        if comparison_type == ExpressionType::CompareEqual
            || (comparison_type == ExpressionType::CompareNotDistinctFrom && in_filter)
        {
            if !outcome && let Some(negated) = negate_comparison(column_ref_expr.expression_type) {
                column_ref_expr.expression_type = negated;
            }
            return Ok(RuleOutcome::Replaced(take(column_ref_expr)));
        }
    }
    let ExpressionKind::Cast(cast) = &column_ref_expr.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    // The comparison can move to the uncast side when the cast is invertible: a cast that
    // can lose values (a narrowing integer cast, ...) would also lose its error.
    let target_type = cast.child.return_type.clone();
    let cast_type = &column_ref_expr.return_type;
    if !cast_is_invertible(&target_type, cast_type)
        && !is_lossless_integral_to_floating_cast(&target_type, cast_type)
    {
        return Ok(RuleOutcome::Unchanged);
    }
    let Ok(cast_constant) = constant_value.try_cast_as(&context.client.casts, &target_type, true) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let mut new_constant = cast_constant.clone();
    // DuckDB's `ConstantCastIsInvertible`: the constant must survive the cast back.
    let round_trips = || {
        cast_constant
            .try_cast_as(&context.client.casts, cast_type, true)
            .is_ok_and(|round_trip| round_trip == constant_value)
    };
    let constant_invertible = cast_constant.is_null()
        || cast_is_invertible(cast_type, &target_type)
        || (cast_type.is_integral() && target_type.is_integral())
        || (is_lossless_integral_to_floating_cast(&target_type, cast_type) && round_trips())
        || (target_type.id() == LogicalTypeId::Decimal
            && cast_type.id() == LogicalTypeId::Decimal
            && round_trips());
    if !constant_invertible {
        if target_type.id() != LogicalTypeId::Date || cast_type.id() != LogicalTypeId::Timestamp {
            return Ok(RuleOutcome::Unchanged);
        }
        match date_timestamp_comparison(
            context,
            comparison_type,
            &cast.child,
            &constant_value,
            &cast_constant,
            column_ref_left,
        )? {
            Err(replacement) => return Ok(RuleOutcome::Replaced(replacement)),
            Ok(None) => return Ok(RuleOutcome::Unchanged),
            Ok(Some(value)) => new_constant = value,
        }
    }
    let column_side = if column_ref_left {
        &mut comparison.left
    } else {
        &mut comparison.right
    };
    let ExpressionKind::Cast(cast) = std::mem::replace(&mut column_side.kind, ExpressionKind::Default) else {
        return Ok(RuleOutcome::Unchanged);
    };
    *column_side = cast.child;
    let constant_side = if column_ref_left {
        &mut comparison.right
    } else {
        &mut comparison.left
    };
    *constant_side = Expression::constant(new_constant);
    Ok(RuleOutcome::Changed)
}

/// `CAST(x AS T) IN (c1, c2, ...)` as `x IN (c1', c2', ...)` when every cast is invertible.
pub fn in_clause_simplification(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    if expression.expression_type != ExpressionType::CompareIn {
        return Ok(RuleOutcome::Unchanged);
    }
    let ExpressionKind::Operator(operator) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let Some(probe) = operator.children.first() else {
        return Ok(RuleOutcome::Unchanged);
    };
    let ExpressionKind::Cast(cast) = &probe.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    if cast.try_cast {
        // A TRY_CAST turns failing values into NULL, which is lost when the cast is removed.
        return Ok(RuleOutcome::Unchanged);
    }
    if !matches!(cast.child.kind, ExpressionKind::ColumnRef(_)) {
        return Ok(RuleOutcome::Unchanged);
    }
    let target_type = cast.child.return_type.clone();
    if !cast_is_invertible(&target_type, &probe.return_type) {
        return Ok(RuleOutcome::Unchanged);
    }
    let mut cast_list = Vec::with_capacity(operator.children.len() - 1);
    for child in &operator.children[1..] {
        if !matches!(child.kind, ExpressionKind::Constant(_)) {
            return Ok(RuleOutcome::Unchanged);
        }
        let constant_value = evaluate_scalar(context.client, child)?;
        if !cast_is_invertible(constant_value.logical_type(), &target_type) {
            return Ok(RuleOutcome::Unchanged);
        }
        let Ok(new_constant) = constant_value.try_cast(&target_type) else {
            return Ok(RuleOutcome::Unchanged);
        };
        cast_list.push(Expression::constant(new_constant));
    }
    for (slot, constant) in operator.children[1..].iter_mut().zip(cast_list) {
        *slot = constant;
    }
    let probe = take(&mut operator.children[0]);
    if let ExpressionKind::Cast(cast) = probe.kind {
        operator.children[0] = cast.child;
    }
    // DuckDB changes the expression in place without reporting it.
    Ok(RuleOutcome::Unchanged)
}

/// DuckDB's `RowComparisonSimplificationRule`. In a filter, equal rows can
/// be split into null-safe predicates on same-typed scalar columns.
pub fn row_comparison_simplification(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    is_root: bool,
) -> Result<RuleOutcome> {
    if !is_root
        || context.op_type != LogicalOperatorType::LogicalFilter
        || expression.expression_type != ExpressionType::CompareEqual
    {
        return Ok(RuleOutcome::Unchanged);
    }
    let ExpressionKind::Comparison(cmp) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let (ExpressionKind::Function(left), ExpressionKind::Function(right)) =
        (&mut cmp.left.kind, &mut cmp.right.kind)
    else {
        return Ok(RuleOutcome::Unchanged);
    };
    if &*left.function.name != b"row"
        || &*right.function.name != b"row"
        || left.children.is_empty()
        || left.children.len() != right.children.len()
        || left.children.iter().zip(&right.children).any(|(a, b)| {
            a.as_column_ref().is_none()
                || b.as_column_ref().is_none()
                || a.return_type.is_nested()
                || a.return_type != b.return_type
        })
    {
        return Ok(RuleOutcome::Unchanged);
    }
    let conditions = left
        .children
        .drain(..)
        .zip(right.children.drain(..))
        .map(|(a, b)| Expression::comparison(ExpressionType::CompareNotDistinctFrom, a, b))
        .collect();
    Ok(RuleOutcome::Replaced(Expression::conjunction(
        ExpressionType::ConjunctionAnd,
        conditions,
    )))
}
