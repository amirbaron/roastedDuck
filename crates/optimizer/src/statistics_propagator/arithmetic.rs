//! Numeric statistics shared by optimizer rewrites and scan pruning.
use super::{has_min_max, numeric_max, numeric_min, set_max, set_min};
use roastedduck_function::{FunctionState, ScalarKernel};
use roastedduck_planner::{ClientContext, Expression, ExpressionKind};
use roastedduck_storage::statistics::{BaseStatistics, NumericValue};
use roastedduck_types::kernels::binary;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, PhysicalType, Vector};
use std::sync::Arc;

/// The value of an integer bound.
pub(super) fn integer(value: NumericValue) -> Option<i128> {
    match value {
        NumericValue::I8(v) => Some(i128::from(v)),
        NumericValue::I16(v) => Some(i128::from(v)),
        NumericValue::I32(v) => Some(i128::from(v)),
        NumericValue::I64(v) => Some(i128::from(v)),
        NumericValue::I128(v) => Some(v),
        _ => None,
    }
}

/// The bound of a value of `physical` type, if it fits in `range`.
fn bound(physical: PhysicalType, range: (i128, i128), value: i128) -> Option<NumericValue> {
    if value < range.0 || value > range.1 {
        return None;
    }
    Some(match physical {
        PhysicalType::Int8 => NumericValue::I8(i8::try_from(value).ok()?),
        PhysicalType::Int16 => NumericValue::I16(i16::try_from(value).ok()?),
        PhysicalType::Int32 => NumericValue::I32(i32::try_from(value).ok()?),
        PhysicalType::Int64 => NumericValue::I64(i64::try_from(value).ok()?),
        PhysicalType::Int128 => NumericValue::I128(value),
        _ => return None,
    })
}

/// The range of results the arithmetic of `ty` accepts without an overflow error:
/// the physical type's range, or for decimals the values of its maximum width
/// (DuckDB's `TryDecimalAdd`/`TryDecimalMultiply` bounds).
fn result_range(ty: &LogicalType) -> Option<(PhysicalType, (i128, i128))> {
    let physical = ty.physical_type();
    let range = match (ty.id(), physical) {
        (LogicalTypeId::Decimal, PhysicalType::Int16) => (-9999, 9999),
        (LogicalTypeId::Decimal, PhysicalType::Int32) => (-999_999_999, 999_999_999),
        (LogicalTypeId::Decimal, PhysicalType::Int64) => (-999_999_999_999_999_999, 999_999_999_999_999_999),
        (LogicalTypeId::Decimal, PhysicalType::Int128) => {
            let max = 10_i128.pow(38) - 1;
            (-max, max)
        }
        (LogicalTypeId::Decimal, _) => return None,
        (_, PhysicalType::Int8) => (i128::from(i8::MIN), i128::from(i8::MAX)),
        (_, PhysicalType::Int16) => (i128::from(i16::MIN), i128::from(i16::MAX)),
        (_, PhysicalType::Int32) => (i128::from(i32::MIN), i128::from(i32::MAX)),
        (_, PhysicalType::Int64) => (i128::from(i64::MIN), i128::from(i64::MAX)),
        _ => return None,
    };
    Some((physical, range))
}

/// Sets the range of `result`, unknown without `bounds`.
fn set_bounds(
    result: &mut BaseStatistics,
    physical: PhysicalType,
    range: (i128, i128),
    bounds: Option<(i128, i128)>,
) {
    let (min, max) = bounds.map_or((None, None), |(min, max)| {
        (bound(physical, range, min), bound(physical, range, max))
    });
    set_min(result, min);
    set_max(result, max);
}

pub(super) fn is_nan(v: NumericValue) -> bool {
    match v {
        NumericValue::F32(n) => n.is_nan(),
        NumericValue::F64(n) => n.is_nan(),
        _ => false,
    }
}

/// Checked corner arithmetic in the actual column type. In particular
/// UHUGEINT has values that cannot be represented in a signed i128.
fn arithmetic_bounds(
    op: &[u8],
    left: &BaseStatistics,
    right: &BaseStatistics,
) -> Option<(NumericValue, NumericValue)> {
    if !has_min_max(left) || !has_min_max(right) {
        return None;
    }
    let bounds = (
        numeric_min(left)?,
        numeric_max(left)?,
        numeric_min(right)?,
        numeric_max(right)?,
    );
    macro_rules! integer_bounds {
        ($variant:ident) => {
            if let (
                NumericValue::$variant(a),
                NumericValue::$variant(b),
                NumericValue::$variant(c),
                NumericValue::$variant(d),
            ) = bounds
            {
                let (lo, hi) = match op {
                    b"+" => (a.checked_add(c)?, b.checked_add(d)?),
                    b"-" => (a.checked_sub(d)?, b.checked_sub(c)?),
                    b"*" | b"//" => {
                        if op == b"//" && (c..=d).contains(&0) {
                            return None;
                        }
                        let values = if op == b"*" {
                            [
                                a.checked_mul(c)?,
                                a.checked_mul(d)?,
                                b.checked_mul(c)?,
                                b.checked_mul(d)?,
                            ]
                        } else {
                            [
                                a.checked_div(c)?,
                                a.checked_div(d)?,
                                b.checked_div(c)?,
                                b.checked_div(d)?,
                            ]
                        };
                        (*values.iter().min()?, *values.iter().max()?)
                    }
                    _ => return None,
                };
                return Some((NumericValue::$variant(lo), NumericValue::$variant(hi)));
            }
        };
    }
    integer_bounds!(I8);
    integer_bounds!(I16);
    integer_bounds!(I32);
    integer_bounds!(I64);
    integer_bounds!(I128);
    integer_bounds!(U8);
    integer_bounds!(U16);
    integer_bounds!(U32);
    integer_bounds!(U64);
    integer_bounds!(U128);
    macro_rules! float_bounds {
        ($variant:ident) => {
            if let (
                NumericValue::$variant(a),
                NumericValue::$variant(b),
                NumericValue::$variant(c),
                NumericValue::$variant(d),
            ) = bounds
            {
                if ![a, b, c, d].iter().all(|v| v.is_finite()) || (op == b"/" && c <= 0.0 && d >= 0.0) {
                    return None;
                }
                let eval = |x, y| match op {
                    b"+" => x + y,
                    b"-" => x - y,
                    b"*" => x * y,
                    b"/" => x / y,
                    _ => unreachable!(),
                };
                let mut low = eval(a, c);
                let mut high = low;
                for value in [low, eval(a, d), eval(b, c), eval(b, d)] {
                    if !value.is_finite() {
                        return None;
                    }
                    low = low.min(value);
                    high = high.max(value);
                }
                // Widen by one representable value on each side as in
                // DuckDB's WidenFloatingBounds.
                return Some((
                    NumericValue::$variant(low.next_down()),
                    NumericValue::$variant(high.next_up()),
                ));
            }
        };
    }
    if op != b"//" {
        float_bounds!(F32);
        float_bounds!(F64);
    }
    None
}

pub(super) fn propagate_arithmetic(
    expression: &mut Expression,
    child_stats: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let ty = &expression.return_type;
    let ExpressionKind::Function(call) = &mut expression.kind else {
        return None;
    };
    let decimal = ty.id() == LogicalTypeId::Decimal;
    if !ty.is_numeric()
        || !call.children.iter().all(|arg| {
            if decimal {
                arg.return_type.id() == LogicalTypeId::Decimal
                    && arg.return_type.physical_type() == ty.physical_type()
            } else {
                arg.return_type == *ty
            }
        })
    {
        return None;
    }
    let [left, right] = child_stats else { return None };
    let name = &*call.function.name;
    let physical = ty.physical_type();
    let floating = matches!(physical, PhysicalType::Float | PhysicalType::Double);
    let bounds = arithmetic_bounds(name, left, right).filter(|&(lo, hi)| {
        if !decimal {
            return true;
        }
        let Some((_, (min, max))) = result_range(ty) else {
            return false;
        };
        integer(lo).is_some_and(|n| n >= min) && integer(hi).is_some_and(|n| n <= max)
    });
    // A zero divisor may create NULLs that the inputs did not contain.
    // Keep the checked path when any corner could overflow.
    if bounds.is_none() && (floating || matches!(name, b"//" | b"/")) {
        return None;
    }
    if bounds.is_some() && !floating {
        if let Some(kernel) = unchecked_kernel(name, physical) {
            call.function.kernel = kernel;
        }
        call.function.errors = roastedduck_function::FunctionErrors::CannotError;
        if call.bind_info.as_ref().is_some_and(|data| {
            data.as_any()
                .is::<roastedduck_function::DecimalArithmeticBindData>()
        }) {
            call.bind_info = Some(Arc::new(roastedduck_function::DecimalArithmeticBindData {
                check_overflow: false,
            }));
        }
    }
    let mut result = BaseStatistics::create_empty(ty.clone());
    set_min(&mut result, bounds.map(|(min, _)| min));
    set_max(&mut result, bounds.map(|(_, max)| max));
    result.set_validity(
        left.can_have_null() || right.can_have_null(),
        left.can_have_no_null() && right.can_have_no_null(),
    );
    Some(result)
}

/// The kernel of `+`, `-` or `*` over two columns of `physical` without overflow checks
/// (DuckDB's `GetScalarIntegerFunction<OP>`).
fn unchecked_kernel(name: impl AsRef<[u8]>, physical: PhysicalType) -> Option<ScalarKernel> {
    let name = name.as_ref();
    macro_rules! kernel {
        ($t:ty, $op:ident) => {{
            let kernel: ScalarKernel =
                Arc::new(|args: &DataChunk, _: &mut FunctionState, result: &mut Vector| {
                    binary::<$t, $t, $t>(args.column(0), args.column(1), args.len(), result, |l, r| {
                        l.$op(r)
                    });
                    Ok(())
                });
            Some(kernel)
        }};
    }
    macro_rules! by_type {
        ($op:ident) => {
            match physical {
                PhysicalType::Int8 => kernel!(i8, $op),
                PhysicalType::Int16 => kernel!(i16, $op),
                PhysicalType::Int32 => kernel!(i32, $op),
                PhysicalType::Int64 => kernel!(i64, $op),
                PhysicalType::Int128 => kernel!(i128, $op),
                PhysicalType::UInt8 => kernel!(u8, $op),
                PhysicalType::UInt16 => kernel!(u16, $op),
                PhysicalType::UInt32 => kernel!(u32, $op),
                PhysicalType::UInt64 => kernel!(u64, $op),
                PhysicalType::UInt128 => kernel!(u128, $op),
                _ => None,
            }
        };
    }
    match name {
        b"+" => by_type!(wrapping_add),
        b"-" => by_type!(wrapping_sub),
        b"*" => by_type!(wrapping_mul),
        _ => None,
    }
}

/// DuckDB's `PropagateAbsStats`: `abs` of non-negative values is removed.
pub(super) fn propagate_abs(
    expression: &mut Expression,
    child_stats: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let ty = expression.return_type.clone();
    if matches!(ty.id(), LogicalTypeId::Float | LogicalTypeId::Double) {
        let child = &child_stats[0];
        if !has_min_max(child) {
            return None;
        }
        let mut stats = BaseStatistics::create_empty(ty);
        stats.copy_base(child);
        macro_rules! float_abs {
            ($v:ident,$l:ident,$h:ident) => {{
                if $l.is_nan() || $h.is_nan() {
                    return None;
                }
                let low = if $l <= 0.0 && $h >= 0.0 {
                    0.0
                } else {
                    $l.abs().min($h.abs())
                };
                let high = $l.abs().max($h.abs());
                set_min(&mut stats, Some(NumericValue::$v(low)));
                set_max(&mut stats, Some(NumericValue::$v(high)));
            }};
        }
        match (numeric_min(child)?, numeric_max(child)?) {
            (NumericValue::F32(lo), NumericValue::F32(hi)) => float_abs!(F32, lo, hi),
            (NumericValue::F64(lo), NumericValue::F64(hi)) => float_abs!(F64, lo, hi),
            _ => return None,
        }
        return Some(stats);
    }
    if !matches!(
        ty.id(),
        LogicalTypeId::TinyInt | LogicalTypeId::SmallInt | LogicalTypeId::Integer | LogicalTypeId::BigInt
    ) {
        return None;
    }
    let (physical, range) = result_range(&ty)?;
    let stats = &child_stats[0];
    let mut new_bounds = None;
    if has_min_max(stats) {
        let (Some(current_min), Some(current_max)) = (
            numeric_min(stats).and_then(integer),
            numeric_max(stats).and_then(integer),
        ) else {
            return None;
        };
        if current_min != range.0 {
            if current_min < 0 && current_max < 0 {
                new_bounds = Some((current_max.abs(), current_min.abs()));
            } else if current_min < 0 {
                new_bounds = Some((0, current_min.abs().max(current_max)));
            } else {
                // abs of non-negative values is a no-op.
                if let ExpressionKind::Function(function) = &mut expression.kind
                    && let Some(child) = function.children.pop()
                {
                    *expression = child;
                }
                return Some(stats.clone());
            }
        }
    }
    let mut result = BaseStatistics::create_empty(ty);
    set_bounds(&mut result, physical, range, new_bounds);
    result.set_validity(stats.can_have_null(), stats.can_have_no_null());
    Some(result)
}

/// Query settings that affect the validity of a remainder with a zero
/// divisor. Capture these for a scan without retaining the transaction.
#[derive(Clone, Copy, Debug)]
pub struct DivisionSettings {
    ieee: bool,
    error: bool,
}

impl Default for DivisionSettings {
    fn default() -> Self {
        Self {
            ieee: true,
            error: true,
        }
    }
}

impl DivisionSettings {
    pub fn from_client(client: &ClientContext) -> Self {
        let enabled = |name: &str| {
            client
                .function_client
                .settings()
                .and_then(|s| s.current_setting(name).ok())
                .and_then(|v| v.as_bool())
                .unwrap_or(true)
        };
        Self {
            ieee: enabled("ieee_floating_point_ops"),
            error: enabled("error_on_division_by_zero"),
        }
    }
}

/// A % B has the sign of A. Its magnitude never exceeds |A|, and
/// cannot reach |B| for integer types. If all |A| < |B| the result is A.
pub(super) fn propagate_modulo(
    ty: &LogicalType,
    children: &[BaseStatistics],
    settings: DivisionSettings,
) -> Option<BaseStatistics> {
    let [left, right] = children else { return None };
    if !ty.is_numeric() || !has_min_max(right) || right.logical_type().physical_type() != ty.physical_type() {
        return None;
    }
    let dividend = if has_min_max(left) {
        Some((numeric_min(left)?, numeric_max(left)?))
    } else if matches!(
        ty.id(),
        LogicalTypeId::Decimal | LogicalTypeId::Float | LogicalTypeId::Double
    ) {
        return None;
    } else {
        None
    };
    let (low, high, zero) = modulo_bounds(dividend, numeric_min(right)?, numeric_max(right)?)?;
    let float = matches!(low, NumericValue::F32(_) | NumericValue::F64(_));
    // Neither an error nor IEEE NaN may be hidden by pruning.
    if zero && (settings.error || (float && settings.ieee)) {
        return None;
    }
    let mut result = BaseStatistics::create_empty(ty.clone());
    result.set_validity(
        zero || left.can_have_null() || right.can_have_null(),
        left.can_have_no_null() && right.can_have_no_null(),
    );
    set_min(&mut result, Some(low));
    set_max(&mut result, Some(high));
    Some(result)
}

fn modulo_bounds(
    dividend: Option<(NumericValue, NumericValue)>,
    min: NumericValue,
    max: NumericValue,
) -> Option<(NumericValue, NumericValue, bool)> {
    use NumericValue as N;
    macro_rules! inputs {
        ($variant:ident,$t:ty) => {
            match dividend {
                Some((N::$variant(a), N::$variant(b))) => (a, b),
                Some(_) => return None,
                None => (<$t>::MIN, <$t>::MAX),
            }
        };
    }
    macro_rules! signed {
        ($variant:ident,$t:ty,$c:ident,$d:ident) => {{
            let (a, b) = inputs!($variant, $t);
            let zero = ($c..=$d).contains(&0);
            if $c == 0 && $d == 0 {
                return None;
            }
            let (mut lo, mut hi) = (a.min(0), b.max(0));
            // The minimum divisor has no representable positive magnitude.
            if $c != <$t>::MIN {
                let smaller = $c.abs().min($d.abs());
                if !zero && -smaller < a && b < smaller {
                    (lo, hi) = (a, b);
                } else {
                    let limit = $c.abs().max($d.abs()) - 1;
                    lo = lo.max(-limit);
                    hi = hi.min(limit);
                }
            }
            (N::$variant(lo), N::$variant(hi), zero)
        }};
    }
    macro_rules! unsigned {
        ($variant:ident,$t:ty,$c:ident,$d:ident) => {{
            let (a, b) = inputs!($variant, $t);
            if $d == 0 {
                return None;
            }
            let (lo, hi) = if b < $c { (a, b) } else { (0, b.min($d - 1)) };
            (N::$variant(lo), N::$variant(hi), $c == 0)
        }};
    }
    macro_rules! floating {
        ($variant:ident,$t:ty,$c:ident,$d:ident) => {{
            let (a, b) = inputs!($variant, $t);
            if ![a, b, $c, $d].iter().all(|n| n.is_finite()) || ($c == 0.0 && $d == 0.0) {
                return None;
            }
            let zero = ($c..=$d).contains(&0.0);
            let smaller = $c.abs().min($d.abs());
            let limit = $c.abs().max($d.abs());
            let (lo, hi) = if !zero && -smaller < a && b < smaller {
                (a, b)
            } else {
                (a.min(0.0).max(-limit), b.max(0.0).min(limit))
            };
            (N::$variant(lo), N::$variant(hi), zero)
        }};
    }
    Some(match (min, max) {
        (N::I8(c), N::I8(d)) => signed!(I8, i8, c, d),
        (N::I16(c), N::I16(d)) => signed!(I16, i16, c, d),
        (N::I32(c), N::I32(d)) => signed!(I32, i32, c, d),
        (N::I64(c), N::I64(d)) => signed!(I64, i64, c, d),
        (N::I128(c), N::I128(d)) => signed!(I128, i128, c, d),
        (N::U8(c), N::U8(d)) => unsigned!(U8, u8, c, d),
        (N::U16(c), N::U16(d)) => unsigned!(U16, u16, c, d),
        (N::U32(c), N::U32(d)) => unsigned!(U32, u32, c, d),
        (N::U64(c), N::U64(d)) => unsigned!(U64, u64, c, d),
        (N::U128(c), N::U128(d)) => unsigned!(U128, u128, c, d),
        (N::F32(c), N::F32(d)) => floating!(F32, f32, c, d),
        (N::F64(c), N::F64(d)) => floating!(F64, f64, c, d),
        _ => return None,
    })
}
