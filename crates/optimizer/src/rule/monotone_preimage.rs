//! DuckDB's `MonotonePreimageRule`. Turn a predicate such as year(d) = 2020
//! into bounds on d so the scan can prune row groups using column statistics.

use std::cmp::Ordering;

use roastedduck_ast::ExpressionType as E;
use roastedduck_common::Result;
use roastedduck_function::cast::ValueCast;
use roastedduck_function::{Monotonicity, Stability};
use roastedduck_planner::{Expression, ExpressionKind, LogicalOperatorType};
use roastedduck_types::{Date, LogicalTypeId as L, Timestamp, Value};

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;
use crate::expression_util::{constant_or_null, flip_comparison, try_evaluate_scalar};

/// The finite ordered domain. Dates and timestamps reserve ±MAX as infinities.
/// MIN, which lies below the negative sentinel, needs a separate check.
struct Domain {
    low: i64,
    high: i64,
    temporal: bool,
    value: fn(i64) -> Value,
}

impl Domain {
    fn for_type(id: L) -> Option<Self> {
        let (low, high, value): (_, _, fn(i64) -> Value) = match id {
            L::TinyInt => (i64::from(i8::MIN), i64::from(i8::MAX), |n| {
                Value::tinyint(n as i8)
            }),
            L::SmallInt => (i64::from(i16::MIN), i64::from(i16::MAX), |n| {
                Value::smallint(n as i16)
            }),
            L::Integer => (i64::from(i32::MIN), i64::from(i32::MAX), |n| {
                Value::integer(n as i32)
            }),
            L::Date => (i64::from(i32::MIN) + 2, i64::from(i32::MAX) - 1, |n| {
                Value::date(Date(n as i32))
            }),
            L::Timestamp => (i64::MIN + 2, i64::MAX - 1, |n| Value::timestamp(Timestamp(n))),
            L::TimestampTz => (i64::MIN + 2, i64::MAX - 1, |n| Value::timestamp_tz(Timestamp(n))),
            _ => return None,
        };
        Some(Self {
            low,
            high,
            temporal: matches!(id, L::Date | L::Timestamp | L::TimestampTz),
            value,
        })
    }
}

/// First input satisfying an increasing predicate. An error or NULL at any
/// probe abandons the rewrite. Every supported domain leaves room for high+1.
fn first_true(mut lo: i64, mut hi: i64, mut predicate: impl FnMut(i64) -> Option<bool>) -> Option<i64> {
    if !predicate(hi)? {
        return Some(hi + 1);
    }
    if predicate(lo)? {
        return Some(lo);
    }
    while lo + 1 < hi {
        let mid = lo.midpoint(hi);
        if predicate(mid)? {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    Some(hi)
}

fn preimage(context: &RuleContext<'_>, expr: &Expression, is_root: bool) -> Option<Expression> {
    let ExpressionKind::Comparison(comparison) = &expr.kind else {
        return None;
    };
    let (call, constant, mut op) = if comparison.left.is_foldable() {
        (
            &comparison.right,
            &comparison.left,
            flip_comparison(expr.expression_type),
        )
    } else {
        (&comparison.left, &comparison.right, expr.expression_type)
    };
    let ExpressionKind::Function(function) = &call.kind else {
        return None;
    };
    let [column] = function.children.as_slice() else {
        return None;
    };
    let reversed = function.function.unary_monotonicity? == Monotonicity::NonIncreasing;
    if function.function.stability == Stability::Volatile
        || column.as_column_ref().is_none()
        || !constant.is_foldable()
    {
        return None;
    }
    let domain = Domain::for_type(column.return_type.id())?;
    // The function may be NULL on infinity. Excluding those rows is valid
    // only at the root of a filter, where false and NULL both reject a row.
    if domain.temporal && (!is_root || context.op_type != LogicalOperatorType::LogicalFilter) {
        return None;
    }
    let mut target = try_evaluate_scalar(context.client, constant)?;
    if target.is_null() {
        return None;
    }
    if target.logical_type() != &call.return_type {
        target = target.try_cast(&call.return_type).ok()?;
    }
    if reversed {
        op = flip_comparison(op);
    }
    let mut probe = call.clone();
    let mut compare = |n: i64| {
        let ExpressionKind::Function(f) = &mut probe.kind else {
            return None;
        };
        f.children[0] = Expression::constant((domain.value)(n));
        let result = try_evaluate_scalar(context.client, &probe)?;
        if result.is_null() {
            return None;
        }
        let order = result.compare_not_distinct(&target)?;
        Some(if reversed { order.reverse() } else { order })
    };

    // Search only the boundaries needed by this operator.
    let mut boundary = |strict: bool| {
        first_true(domain.low, domain.high, |i| {
            let order = compare(i)?;
            Some(if strict { order.is_gt() } else { order.is_ge() })
        })
    };
    let (lo, hi) = match op {
        E::CompareEqual => (boundary(false)?, boundary(true)? - 1),
        E::CompareLessthan => (domain.low, boundary(false)? - 1),
        E::CompareLessthanorequalto => (domain.low, boundary(true)? - 1),
        E::CompareGreaterthan => (boundary(true)?, domain.high),
        E::CompareGreaterthanorequalto => (boundary(false)?, domain.high),
        _ => return None,
    };
    if lo > hi {
        if domain.temporal {
            return None;
        }
        return constant_or_null(context.client, vec![column.clone()], Value::boolean(false)).ok();
    }
    let bound =
        |kind, n| Expression::comparison(kind, column.clone(), Expression::constant((domain.value)(n)));
    let mut bounds = Vec::new();
    if lo > domain.low {
        bounds.push(bound(E::CompareGreaterthanorequalto, lo));
    } else if domain.temporal {
        let below = compare(domain.low - 2)?;
        let matches = match op {
            E::CompareEqual => below == Ordering::Equal,
            E::CompareLessthan => below.is_lt(),
            E::CompareLessthanorequalto => below.is_le(),
            E::CompareGreaterthan => below.is_gt(),
            E::CompareGreaterthanorequalto => below.is_ge(),
            _ => return None,
        };
        let kind = if matches {
            E::CompareNotequal
        } else {
            E::CompareGreaterthan
        };
        bounds.push(bound(kind, domain.low - 1));
    }
    if hi < domain.high {
        bounds.push(bound(E::CompareLessthanorequalto, hi));
    } else if domain.temporal {
        bounds.push(bound(E::CompareLessthan, domain.high + 1));
    }
    match bounds.len() {
        0 => None,
        1 => bounds.pop(),
        _ => Some(Expression::conjunction(E::ConjunctionAnd, bounds)),
    }
}

pub fn rewrite(context: &RuleContext<'_>, expr: &mut Expression, is_root: bool) -> Result<RuleOutcome> {
    Ok(preimage(context, expr, is_root).map_or(RuleOutcome::Unchanged, RuleOutcome::Replaced))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bisection_handles_extreme_timestamps_and_failed_probes() {
        let (low, high) = (i64::MIN + 2, i64::MAX - 1);
        for boundary in [low, -1, 0, 1, high, high + 1] {
            assert_eq!(first_true(low, high, |n| Some(n >= boundary)), Some(boundary));
        }
        assert_eq!(first_true(low, high, |_| None), None);
        assert_eq!(first_true(-20, 20, |n| (n != 0).then_some(n > 0)), None);
    }
}
