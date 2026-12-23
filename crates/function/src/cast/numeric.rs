//! Casts from BOOLEAN, integer and floating point types (DuckDB's `numeric_casts.cpp`,
//! `numeric_cast.hpp` and the `TryCastWithOverflowCheck` family).

use roastedduck_common::ContractedMulAdd;
use roastedduck_types::bit::{self, BitNumeric};
use roastedduck_types::format;
use roastedduck_types::{LogicalType, LogicalTypeId, NativeType, PhysicalType, StringHeap, StringT};

use super::BoundCastInfo;
use super::decimal::{ToDecimal, to_decimal_kernel};
use super::executor::{addressable, cast_rows, try_cast_values, values_to_string};

/// A numeric value that takes part in casts.
pub trait CastNumber: NativeType + Copy {
    /// Appends the VARCHAR text of the value (DuckDB's `StringCast`).
    fn write_text(self, out: &mut Vec<u8>);

    /// The kernel rendering values of this type as VARCHAR.
    fn varchar_kernel() -> BoundCastInfo {
        BoundCastInfo::new(|source, result, count, params| {
            values_to_string::<Self>(source, result, count, params, Self::write_text)
        })
    }

    /// The text used in error messages (DuckDB's `ConvertToString`).
    fn to_text(self) -> String {
        let mut out = Vec::new();
        self.write_text(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }
}

macro_rules! cast_number {
    ($($ty:ty => $write:expr),* $(,)?) => {$(
        impl CastNumber for $ty {
            #[inline]
            fn write_text(self, out: &mut Vec<u8>) {
                let write: fn($ty, &mut Vec<u8>) = $write;
                write(self, out);
            }
        }
    )*};
}

cast_number! {
    bool => |v, out| out.extend_from_slice(if v { b"true" } else { b"false" }),
    i128 => format::write_i128,
    u128 => format::write_u128,
    f32 => format::write_f32,
    f64 => format::write_f64,
}

/// Integers of at most 64 bits render straight into the result strings (most fit inline).
macro_rules! small_integer_number {
    ($($ty:ty),*) => {$(
        impl CastNumber for $ty {
            #[inline]
            #[allow(unused_comparisons)]
            fn write_text(self, out: &mut Vec<u8>) {
                let mut buf = [0u8; 21];
                out.extend_from_slice(format::integer_text(self < 0, i64::from(self).unsigned_abs(), &mut buf));
            }

            fn varchar_kernel() -> BoundCastInfo {
                BoundCastInfo::new(|source, result, count, params| {
                    let source = addressable(source, count);
                    let values = source.values::<$ty>();
                    let mut heap = StringHeap::default();
                    let converted = cast_rows::<StringT>(&source, result, count, params, |slot| {
                        let mut buf = [0u8; 21];
                        let value = values[slot];
                        #[allow(unused_comparisons)]
                        let text = format::integer_text(value < 0, i64::from(value).unsigned_abs(), &mut buf);
                        Ok(heap.add(text))
                    })?;
                    result.add_heap(heap);
                    Ok(converted)
                })
            }
        }
    )*};
}
small_integer_number!(i8, i16, i32, i64, u8, u16, u32);

impl CastNumber for u64 {
    #[inline]
    fn write_text(self, out: &mut Vec<u8>) {
        format::write_u64(self, out);
    }

    fn varchar_kernel() -> BoundCastInfo {
        BoundCastInfo::new(|source, result, count, params| {
            let source = addressable(source, count);
            let values = source.values::<u64>();
            let mut heap = StringHeap::default();
            let converted = cast_rows::<StringT>(&source, result, count, params, |slot| {
                let mut buf = [0u8; 21];
                Ok(heap.add(format::integer_text(false, values[slot], &mut buf)))
            })?;
            result.add_heap(heap);
            Ok(converted)
        })
    }
}

/// A checked numeric conversion (DuckDB's `TryCastWithOverflowCheck`).
pub trait TryCastTo<D>: Sized {
    fn try_cast_to(self) -> Option<D>;
}

/// Integer to integer: value-preserving or failing.
macro_rules! int_to_int {
    ($src:ty => $($dst:ty),*) => {$(
        impl TryCastTo<$dst> for $src {
            #[inline]
            fn try_cast_to(self) -> Option<$dst> {
                <$dst>::try_from(self).ok()
            }
        }
    )*};
}

macro_rules! int_casts {
    ($($src:ty),*) => {$(
        int_to_int!($src => i8, i16, i32, i64, i128, u8, u16, u32, u64, u128);
        impl TryCastTo<bool> for $src {
            #[inline]
            fn try_cast_to(self) -> Option<bool> {
                Some(self != 0)
            }
        }
    )*};
}
int_casts!(i8, i16, i32, i64, i128, u8, u16, u32, u64, u128);

/// Integers of at most 64 bits convert to floating point with one correct rounding.
macro_rules! small_int_to_float {
    ($($src:ty),*) => {$(
        impl TryCastTo<f32> for $src {
            #[inline]
            fn try_cast_to(self) -> Option<f32> {
                Some(self as f32)
            }
        }
        impl TryCastTo<f64> for $src {
            #[inline]
            fn try_cast_to(self) -> Option<f64> {
                Some(self as f64)
            }
        }
    )*};
}
small_int_to_float!(i8, i16, i32, i64, i128, u8, u16, u32, u64, u128);

/// Convert all 128 bits in one rounding step. Splitting at bit 64
/// loses low bits that decide which side of a midpoint the input lies on.
pub fn i128_to_f64(value: i128) -> f64 {
    value as f64
}

pub fn u128_to_f64(value: u128) -> f64 {
    value as f64
}

/// DuckDB rounds half to even before testing the integer range. Use
/// exclusive upper bounds because large integer maxima round up in FLOAT.
macro_rules! float_to_int {
    ($float:ty => $($dst:ty: $min:expr, $max:expr);* $(;)?) => {$(
        impl TryCastTo<$dst> for $float {
            #[inline]
            fn try_cast_to(self) -> Option<$dst> {
                let rounded = self.round_ties_even();
                ($min..$max).contains(&rounded).then_some(rounded as $dst)
            }
        }
    )*};
}

float_to_int!(f32 =>
    i8: -128.0, 128.0;
    i16: -32768.0, 32768.0;
    i32: -2_147_483_648.0, 2_147_483_648.0;
    i64: -9_223_372_036_854_775_808.0, 9_223_372_036_854_775_808.0;
    u8: 0.0, 256.0;
    u16: 0.0, 65536.0;
    u32: 0.0, 4_294_967_296.0;
    u64: 0.0, 18_446_744_073_709_551_616.0;
);

float_to_int!(f64 =>
    i8: -128.0, 128.0;
    i16: -32768.0, 32768.0;
    i32: -2_147_483_648.0, 2_147_483_648.0;
    i64: -9_223_372_036_854_775_808.0, 9_223_372_036_854_775_808.0;
    u8: 0.0, 256.0;
    u16: 0.0, 65536.0;
    u32: 0.0, 4_294_967_296.0;
    u64: 0.0, 18_446_744_073_709_551_616.0;
);

/// The caller supplies the rounded input for SQL casts. Native API
/// conversions use truncation. The signed lower bound is representable
/// and the upper bound is exclusive in both cases.
pub fn f64_to_i128(value: f64) -> Option<i128> {
    let minimum = i128::MIN as f64;
    (minimum..-minimum).contains(&value).then_some(value as i128)
}

/// The generic `InterpolateOperator::Operation`: `lo + (hi - lo) * d` in DOUBLE, with the
/// reference build's fused multiply-add. The caller narrows the sum, not the displacement.
#[inline]
pub fn interpolate_f64(lo: f64, d: f64, hi: f64) -> f64 {
    (hi - lo).contracted_mul_add(d, lo)
}

/// DuckDB's HUGEINT `InterpolateOperator` for fill, quantiles and MAD.
pub fn interpolate_i128(lo: i128, d: f64, hi: i128) -> roastedduck_common::Result<i128> {
    use roastedduck_common::Error;
    let convert = |value: f64| {
        f64_to_i128(value)
            .ok_or_else(|| Error::out_of_range(format!("Value {value} is out of range for HUGEINT")))
    };
    // Retain the exact base even when its delta is inexact in DOUBLE.
    // If the endpoints span more than an i128, weight them separately.
    if let Some(delta) = hi.checked_sub(lo) {
        let offset = convert(delta as f64 * d)?;
        lo.checked_add(offset).ok_or_else(|| {
            Error::out_of_range(format!("Overflow in HUGEINT addition: {lo} + {offset}"))
        })
    } else {
        convert((lo as f64).contracted_mul_add(1.0 - d, hi as f64 * d))
    }
}

pub fn f64_to_u128(value: f64) -> Option<u128> {
    // The unsigned maximum rounds up to exactly 2^128 in binary64.
    (0.0..u128::MAX as f64).contains(&value).then_some(value as u128)
}

impl TryCastTo<i128> for f64 {
    fn try_cast_to(self) -> Option<i128> {
        f64_to_i128(self.round_ties_even())
    }
}

impl TryCastTo<i128> for f32 {
    fn try_cast_to(self) -> Option<i128> {
        f64_to_i128(f64::from(self.round_ties_even()))
    }
}

impl TryCastTo<u128> for f64 {
    fn try_cast_to(self) -> Option<u128> {
        f64_to_u128(self.round_ties_even())
    }
}

impl TryCastTo<u128> for f32 {
    fn try_cast_to(self) -> Option<u128> {
        f64_to_u128(f64::from(self.round_ties_even()))
    }
}

impl TryCastTo<bool> for f32 {
    fn try_cast_to(self) -> Option<bool> {
        Some(self != 0.0)
    }
}

impl TryCastTo<bool> for f64 {
    fn try_cast_to(self) -> Option<bool> {
        Some(self != 0.0)
    }
}

impl TryCastTo<f32> for f32 {
    fn try_cast_to(self) -> Option<f32> {
        Some(self)
    }
}

impl TryCastTo<f64> for f64 {
    fn try_cast_to(self) -> Option<f64> {
        Some(self)
    }
}

impl TryCastTo<f64> for f32 {
    fn try_cast_to(self) -> Option<f64> {
        Some(self.into())
    }
}

impl TryCastTo<f32> for f64 {
    /// Finite doubles must stay finite; infinities and NaN pass through.
    fn try_cast_to(self) -> Option<f32> {
        let narrowed = self as f32;
        (!self.is_finite() || narrowed.is_finite()).then_some(narrowed)
    }
}

macro_rules! bool_casts {
    ($($dst:ty),*) => {$(
        impl TryCastTo<$dst> for bool {
            #[inline]
            fn try_cast_to(self) -> Option<$dst> {
                Some(u8::from(self).into())
            }
        }
    )*};
}
bool_casts!(i16, i32, i64, i128, u8, u16, u32, u64, u128, f32, f64);

impl TryCastTo<bool> for bool {
    fn try_cast_to(self) -> Option<bool> {
        Some(self)
    }
}

impl TryCastTo<i8> for bool {
    fn try_cast_to(self) -> Option<i8> {
        Some(i8::from(self))
    }
}

/// `Type INT64 with value 300 can't be cast because the value is out of range for the
/// destination type INT8` (DuckDB's `CastExceptionText` for numbers).
pub(super) fn out_of_range_message<S: CastNumber, D: NativeType>(value: S) -> String {
    format!(
        "Type {} with value {} can't be cast because the value is out of range for the destination type {}",
        S::PHYSICAL.name(),
        value.to_text(),
        D::PHYSICAL.name()
    )
}

/// A numeric source type with every numeric conversion.
pub(super) trait NumericSource:
    CastNumber
    + TryCastTo<bool>
    + TryCastTo<i8>
    + TryCastTo<i16>
    + TryCastTo<i32>
    + TryCastTo<i64>
    + TryCastTo<i128>
    + TryCastTo<u8>
    + TryCastTo<u16>
    + TryCastTo<u32>
    + TryCastTo<u64>
    + TryCastTo<u128>
    + TryCastTo<f32>
    + TryCastTo<f64>
    + ToDecimal
    + BitNumeric
{
}

impl<T> NumericSource for T where
    T: CastNumber
        + TryCastTo<bool>
        + TryCastTo<i8>
        + TryCastTo<i16>
        + TryCastTo<i32>
        + TryCastTo<i64>
        + TryCastTo<i128>
        + TryCastTo<u8>
        + TryCastTo<u16>
        + TryCastTo<u32>
        + TryCastTo<u64>
        + TryCastTo<u128>
        + TryCastTo<f32>
        + TryCastTo<f64>
        + ToDecimal
        + BitNumeric
{
}

/// The kernel converting `S` values to `D` values with overflow checks.
pub(super) fn numeric_kernel<S, D>() -> BoundCastInfo
where
    S: CastNumber + TryCastTo<D>,
    D: NativeType,
{
    BoundCastInfo::new(|source, result, count, params| {
        try_cast_values(
            source,
            result,
            count,
            params,
            S::try_cast_to,
            out_of_range_message::<S, D>,
        )
    })
}

/// DuckDB's `InternalNumericCastSwitch<SRC>`.
fn switch_from<S: NumericSource>(target: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    Some(match target.id() {
        L::Boolean => numeric_kernel::<S, bool>(),
        L::TinyInt => numeric_kernel::<S, i8>(),
        L::SmallInt => numeric_kernel::<S, i16>(),
        L::Integer => numeric_kernel::<S, i32>(),
        L::BigInt => numeric_kernel::<S, i64>(),
        L::HugeInt => numeric_kernel::<S, i128>(),
        L::UTinyInt => numeric_kernel::<S, u8>(),
        L::USmallInt => numeric_kernel::<S, u16>(),
        L::UInteger => numeric_kernel::<S, u32>(),
        L::UBigInt => numeric_kernel::<S, u64>(),
        L::UHugeInt => numeric_kernel::<S, u128>(),
        L::Float => numeric_kernel::<S, f32>(),
        L::Double => numeric_kernel::<S, f64>(),
        L::Decimal => to_decimal_kernel::<S>(target)?,
        L::Varchar => S::varchar_kernel(),
        L::Bit => BoundCastInfo::new(|source, result, count, params| {
            values_to_string::<S>(source, result, count, params, |value, out| {
                bit::from_numeric(value, out);
            })
        }),
        _ => return None,
    })
}

/// DuckDB's `NumericCastSwitch`: casts from BOOLEAN, integers, FLOAT and DOUBLE.
pub(super) fn cast_switch(source: &LogicalType, target: &LogicalType) -> Option<BoundCastInfo> {
    match source.physical_type() {
        PhysicalType::Bool => switch_from::<bool>(target),
        PhysicalType::Int8 => switch_from::<i8>(target),
        PhysicalType::Int16 => switch_from::<i16>(target),
        PhysicalType::Int32 => switch_from::<i32>(target),
        PhysicalType::Int64 => switch_from::<i64>(target),
        PhysicalType::Int128 => switch_from::<i128>(target),
        PhysicalType::UInt8 => switch_from::<u8>(target),
        PhysicalType::UInt16 => switch_from::<u16>(target),
        PhysicalType::UInt32 => switch_from::<u32>(target),
        PhysicalType::UInt64 => switch_from::<u64>(target),
        PhysicalType::UInt128 => switch_from::<u128>(target),
        PhysicalType::Float => switch_from::<f32>(target),
        PhysicalType::Double => switch_from::<f64>(target),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_to_int_matches_reference_rounding() {
        assert_eq!(TryCastTo::<i8>::try_cast_to(127.6f32), None);
        assert_eq!(TryCastTo::<i8>::try_cast_to(127.5f64), None);
        assert_eq!(TryCastTo::<u8>::try_cast_to(255.7f64), None);
        assert_eq!(TryCastTo::<i32>::try_cast_to(2_147_483_647.6f64), None);
        assert_eq!(TryCastTo::<u32>::try_cast_to(4_294_967_295.7f64), None);
        assert_eq!(TryCastTo::<i32>::try_cast_to(2.5f64), Some(2));
        assert_eq!(TryCastTo::<i32>::try_cast_to(-2.5f64), Some(-2));
        assert_eq!(TryCastTo::<u8>::try_cast_to(-0.5f64), Some(0));
        assert_eq!(TryCastTo::<i64>::try_cast_to(9.223_372_036_854_776e18_f64), None);
        assert_eq!(TryCastTo::<f32>::try_cast_to(1e39f64), None);
        assert!(TryCastTo::<f32>::try_cast_to(f64::NAN).is_some_and(f32::is_nan));
    }

    #[test]
    fn wide_integer_float_conversions() {
        assert_eq!(i128_to_f64(-1), -1.0);
        assert_eq!(i128_to_f64(1 << 64), 18_446_744_073_709_551_616.0);
        assert_eq!(
            TryCastTo::<i128>::try_cast_to(1e30f64),
            Some(1_000_000_000_000_000_019_884_624_838_656)
        );
        assert_eq!(TryCastTo::<i128>::try_cast_to(-2.5f64), Some(-2));
        assert_eq!(
            TryCastTo::<i128>::try_cast_to(1.701_411_834_604_692_3e38_f64),
            None
        );
        assert_eq!(TryCastTo::<u128>::try_cast_to(-1.0f64), None);
    }

    #[test]
    fn messages_use_physical_type_names() {
        assert_eq!(
            out_of_range_message::<f64, i32>(1e30),
            "Type DOUBLE with value 1e+30 can't be cast because the value is out of range for the destination type INT32"
        );
    }
}
