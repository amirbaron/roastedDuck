//! DuckDB 2.0.1's `decimal_division(x, y[, scale])`
//! (`src/function/scalar/operator/decimal_division.cpp`): an exact DECIMAL division,
//! rounded half to even at the result scale.
//!
//! DuckDB computes in BIGINT when the operands and the scale factor fit and in HUGEINT
//! otherwise; the results are the same, so this computes in `i128` throughout, with the
//! HUGEINT path's wrapping numerator and checked divisor.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::{BindInput, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, PhysicalType, Vector};

use crate::scalar::executor::addressable;

/// `Decimal::MAX_WIDTH_DECIMAL`.
const MAX_WIDTH: i32 = 38;

/// `DecimalDivBindData`: `scale(y) + scale(result) - scale(x)`, the power of ten the
/// numerator (positive) or the divisor (negative) is scaled by.
#[derive(Debug, PartialEq, Eq)]
struct DivisionBindData {
    scale_exp: i32,
}

impl FunctionData for DivisionBindData {
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self == other)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn out_of_range() -> Error {
    Error::out_of_range("decimal_division: result out of range for result type")
}

/// `DecimalDivisionResolveTypes` and `DecimalDivisionBind`: the result scale (the third
/// argument, or `max(6, s1 + p2 + 1)`) and width (`p1 - s1 + s2 + scale`).
fn bind_division(function: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    if input.argument_types.iter().any(|ty| ty.id() == LogicalTypeId::Unknown) {
        return Err(crate::parameter_not_resolved());
    }
    let (Some((p1, s1)), Some((p2, s2))) = (
        input.argument_types[0].numeric_decimal_properties(),
        input.argument_types[1].numeric_decimal_properties(),
    ) else {
        return Err(Error::invalid_input("decimal_division: both arguments must be DECIMAL"));
    };
    let (p1, s1, p2, s2) = (i32::from(p1), i32::from(s1), i32::from(p2), i32::from(s2));
    let result_scale = if input.argument_types.len() == 3 {
        let scale = crate::constant_argument(input, 2, "scale", "decimal_division", false)?
            .default_cast_as(&LogicalType::INTEGER)?
            .as_i32()
            .ok_or_else(|| Error::internal("decimal_division: INTEGER scale without a value"))?;
        if !(0..=MAX_WIDTH).contains(&scale) {
            return Err(Error::invalid_input(format!(
                "decimal_division: scale must be between 0 and {MAX_WIDTH}, got {scale}"
            )));
        }
        scale
    } else {
        6.max(s1 + p2 + 1)
    };
    let result_width = p1 - s1 + s2 + result_scale;
    if result_width < 1 {
        return Err(Error::invalid_input(format!(
            "decimal_division: scale {result_scale} produces a zero-width result for these input types"
        )));
    }
    if result_scale > MAX_WIDTH {
        return Err(Error::out_of_range(format!(
            "Needed scale {result_scale} to accurately represent the division result, but this is out of range of \
             the DECIMAL type. Max scale is {MAX_WIDTH}; could not perform an accurate division. Either add a cast \
             to DOUBLE, or add an explicit cast to a decimal with a lower scale."
        )));
    }
    if result_width > MAX_WIDTH {
        return Err(Error::out_of_range(format!(
            "Needed width {result_width} to accurately represent the division result, but this is out of range of \
             the DECIMAL type. Max width is {MAX_WIDTH}; could not perform an accurate division. Either add a cast \
             to DOUBLE, or add an explicit cast to a decimal with a lower scale."
        )));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "checked above")]
    let decimal = |width: i32, scale: i32| LogicalType::decimal(width as u8, scale as u8);
    function.return_type = decimal(result_width, result_scale);
    function.arguments[0] = decimal(p1, s1);
    function.arguments[1] = decimal(p2, s2);
    Ok(Some(Arc::new(DivisionBindData {
        scale_exp: s2 + result_scale - s1,
    })))
}

/// The values of a DECIMAL vector as `i128`, `None` for NULL.
fn decimal_values(vector: &Vector, count: usize) -> Vec<Option<i128>> {
    let vector = addressable(vector, count);
    macro_rules! read {
        ($t:ty) => {{
            let unified = vector.unified::<$t>();
            (0..count).map(|row| unified.get(row).map(i128::from)).collect()
        }};
    }
    match vector.logical_type().physical_type() {
        PhysicalType::Int16 => read!(i16),
        PhysicalType::Int32 => read!(i32),
        PhysicalType::Int64 => read!(i64),
        _ => read!(i128),
    }
}

/// One row of `DecimalDivExecute`: `a * 10^exp / b` (or `a / (b * 10^-exp)`), rounded half
/// to even, checked against the result width.
fn divide(a: i128, b: i128, scale_exp: i32, result_width: u8) -> Result<i128> {
    if b == 0 {
        return Err(Error::invalid_input("decimal_division: division by zero"));
    }
    let factor = 10i128.pow(scale_exp.unsigned_abs());
    let (numerator, divisor) = if scale_exp < 0 {
        let divisor = b
            .checked_mul(factor)
            .ok_or_else(|| Error::out_of_range("decimal_division: scaled divisor overflowed DECIMAL range"))?;
        (a, divisor)
    } else {
        (a.wrapping_mul(factor), b)
    };
    let negative = (numerator < 0) != (divisor < 0);
    let (abs_num, abs_div) = (numerator.unsigned_abs(), divisor.unsigned_abs());
    let mut quotient = abs_num / abs_div;
    let remainder = abs_num % abs_div;
    let distance_to_next = abs_div - remainder;
    if remainder > distance_to_next || (remainder == distance_to_next && quotient % 2 != 0) {
        quotient = quotient.checked_add(1).ok_or_else(out_of_range)?;
    }
    if quotient >= 10u128.pow(u32::from(result_width)) {
        return Err(out_of_range());
    }
    let quotient = i128::try_from(quotient).map_err(|_| out_of_range())?;
    Ok(if negative { -quotient } else { quotient })
}

fn division_kernel(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let scale_exp = state
        .bind_data
        .as_ref()
        .and_then(|data| data.as_any().downcast_ref::<DivisionBindData>())
        .ok_or_else(|| Error::internal("decimal_division without its bind data"))?
        .scale_exp;
    let count = args.len();
    let constant = args.columns().iter().all(Vector::is_constant);
    let rows = if constant { 1 } else { count };
    let lhs = decimal_values(args.column(0), rows);
    let rhs = decimal_values(args.column(1), rows);
    let result_type = result.logical_type().clone();
    let (width, _) = result_type
        .decimal_properties()
        .ok_or_else(|| Error::internal("decimal_division result is not a DECIMAL"))?;
    let mut out = Vector::flat(result_type.clone(), rows.max(1));
    for row in 0..rows {
        let (Some(a), Some(b)) = (lhs[row], rhs[row]) else {
            out.set_null(row);
            continue;
        };
        let value = divide(a, b, scale_exp, width)?;
        #[allow(clippy::cast_possible_truncation, reason = "checked against the result width")]
        match result_type.physical_type() {
            PhysicalType::Int16 => out.values_mut::<i16>()[row] = value as i16,
            PhysicalType::Int32 => out.values_mut::<i32>()[row] = value as i32,
            PhysicalType::Int64 => out.values_mut::<i64>()[row] = value as i64,
            _ => out.values_mut::<i128>()[row] = value,
        }
    }
    if constant {
        out.make_constant();
    }
    *result = out;
    Ok(())
}

/// `DecimalDivisionFun`: `decimal_division(x DECIMAL, y DECIMAL[, scale INTEGER])`.
pub fn decimal_division_functions() -> ScalarFunctionSet {
    let decimal = LogicalType::simple(LogicalTypeId::Decimal);
    let mut set = ScalarFunctionSet::new("decimal_division");
    for arguments in [
        vec![decimal.clone(), decimal.clone()],
        vec![decimal.clone(), decimal.clone(), LogicalType::INTEGER],
    ] {
        let mut function = ScalarFunction::new("decimal_division", arguments, decimal.clone(), division_kernel)
            .with_bind(bind_division)
            .resolving_types();
        function.set_fallible();
        set.add(function);
    }
    set
}
