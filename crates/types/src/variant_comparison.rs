//! The logical comparison of VARIANT values (DuckDB 2.0.1's `common/types/variant/variant_comparison.cpp`
//! and `variant_comparison.hpp`): values are grouped into comparison ranks (all integers, decimals and
//! bignums are one NUMBER rank, FLOAT and DOUBLE one REAL rank, DATE and the non-tz timestamps one
//! TIMESTAMP rank, ...) and compared by rank first and logical value second.

use roastedduck_common::{Error, Result};

use crate::variant::{VariantData, VariantLogicalType};

/// The sort-key rank of a variant value (`VariantComparisonType`). Ranks start at 1 so every rank
/// is greater than the LIST/STRING delimiter (0).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum VariantComparisonType {
    Boolean = 1,
    Number,
    Real,
    Varchar,
    Blob,
    Uuid,
    /// DATE and all non-tz TIMESTAMP precisions, compared as nanoseconds since the epoch.
    Timestamp,
    /// TIMESTAMP WITH TIME ZONE (all precisions), compared as nanoseconds since the epoch (UTC).
    TimestampTz,
    /// TIME (all precisions), compared as nanoseconds since midnight.
    Time,
    TimeTz,
    Interval,
    Geometry,
    Bitstring,
    Array,
    Object,
    /// `VARIANT_NULL` ranks last, so a nested NULL element orders after all non-null values.
    NullValue,
}

/// `GetVariantComparisonType`.
pub fn comparison_type(type_id: VariantLogicalType) -> VariantComparisonType {
    use VariantComparisonType as C;
    use VariantLogicalType as V;
    match type_id {
        V::VariantNull => C::NullValue,
        V::BoolTrue | V::BoolFalse => C::Boolean,
        V::Int8
        | V::Int16
        | V::Int32
        | V::Int64
        | V::Int128
        | V::Uint8
        | V::Uint16
        | V::Uint32
        | V::Uint64
        | V::Uint128
        | V::Decimal
        | V::Bignum => C::Number,
        V::Float | V::Double => C::Real,
        V::Varchar => C::Varchar,
        V::Blob => C::Blob,
        V::Uuid => C::Uuid,
        V::Date | V::TimestampSec | V::TimestampMilis | V::TimestampMicros | V::TimestampNanos => C::Timestamp,
        V::TimestampMicrosTz | V::TimestampNanosTz => C::TimestampTz,
        V::TimeMicros | V::TimeNanos => C::Time,
        V::TimeMicrosTz => C::TimeTz,
        V::Interval => C::Interval,
        V::Bitstring => C::Bitstring,
        V::Geometry => C::Geometry,
        V::Array => C::Array,
        V::Object => C::Object,
    }
}

/// A value of the NUMBER rank in decimal-scientific form (`VariantNumberKey`):
/// `sign * d1.d2...dk * 10^adjusted_exponent`, leading digit non-zero, trailing zeros stripped, so
/// numerically equal values of any width and scale have equal keys.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariantNumberKey {
    /// 0 = negative, 1 = zero, 2 = positive.
    pub number_class: u8,
    pub adjusted_exponent: i64,
    /// The significant decimal digits (`'0'..='9'`).
    pub digits: Vec<u8>,
}

/// `BuildNumberKey`: the key of `±magnitude / 10^scale`, the magnitude given as decimal digits.
fn build_number_key(negative: bool, magnitude_digits: &[u8], scale: i64) -> VariantNumberKey {
    let first = magnitude_digits
        .iter()
        .position(|&digit| digit != b'0')
        .unwrap_or(magnitude_digits.len());
    if first == magnitude_digits.len() {
        return VariantNumberKey {
            number_class: 1,
            adjusted_exponent: 0,
            digits: Vec::new(),
        };
    }
    let mut last = magnitude_digits.len();
    while last > first + 1 && magnitude_digits[last - 1] == b'0' {
        last -= 1;
    }
    VariantNumberKey {
        number_class: if negative { 0 } else { 2 },
        adjusted_exponent: (magnitude_digits.len() - first) as i64 - 1 - scale,
        digits: magnitude_digits[first..last].to_vec(),
    }
}

/// `IntegerNumberKey` and the 128-bit cases of `VariantGetNumberKey`.
fn integer_number_key(value: i128) -> VariantNumberKey {
    build_number_key(value < 0, value.unsigned_abs().to_string().as_bytes(), 0)
}

/// `VariantGetNumberKey`.
pub fn number_key(data: &VariantData, index: u32) -> Result<VariantNumberKey> {
    use VariantLogicalType as V;
    let type_id = data.type_id(index)?;
    Ok(match type_id {
        V::Decimal => {
            let (_, scale, unscaled) = data.decimal(index)?;
            build_number_key(
                unscaled < 0,
                unscaled.unsigned_abs().to_string().as_bytes(),
                i64::from(scale),
            )
        }
        V::Bignum => {
            let mut text = Vec::new();
            crate::bignum::write_text(data.string(index)?, &mut text).map_err(Error::invalid_input)?;
            let negative = text.first() == Some(&b'-');
            build_number_key(negative, &text[usize::from(negative)..], 0)
        }
        V::Int8 => integer_number_key(i128::from(i8::from_le_bytes(data.fixed_payload(index)?))),
        V::Int16 => integer_number_key(i128::from(i16::from_le_bytes(data.fixed_payload(index)?))),
        V::Int32 => integer_number_key(i128::from(i32::from_le_bytes(data.fixed_payload(index)?))),
        V::Int64 => integer_number_key(i128::from(i64::from_le_bytes(data.fixed_payload(index)?))),
        V::Uint8 => integer_number_key(i128::from(u8::from_le_bytes(data.fixed_payload(index)?))),
        V::Uint16 => integer_number_key(i128::from(u16::from_le_bytes(data.fixed_payload(index)?))),
        V::Uint32 => integer_number_key(i128::from(u32::from_le_bytes(data.fixed_payload(index)?))),
        V::Uint64 => integer_number_key(i128::from(u64::from_le_bytes(data.fixed_payload(index)?))),
        V::Int128 => integer_number_key(i128::from_le_bytes(data.fixed_payload(index)?)),
        V::Uint128 => build_number_key(
            false,
            u128::from_le_bytes(data.fixed_payload(index)?).to_string().as_bytes(),
            0,
        ),
        other => {
            return Err(Error::internal(format!(
                "VariantGetNumberKey called on non-number type {}",
                other.name()
            )));
        }
    })
}

/// `VariantGetRealValue`: FLOAT widens to DOUBLE.
pub fn real_value(data: &VariantData, index: u32) -> Result<f64> {
    match data.type_id(index)? {
        VariantLogicalType::Float => Ok(f64::from(f32::from_le_bytes(data.fixed_payload(index)?))),
        VariantLogicalType::Double => Ok(f64::from_le_bytes(data.fixed_payload(index)?)),
        _ => Err(Error::internal("VariantGetRealValue called on non-REAL type")),
    }
}

const NANOS_PER_MICRO: i128 = 1_000;
const NANOS_PER_MILLI: i128 = 1_000_000;
const NANOS_PER_SEC: i128 = 1_000_000_000;
const NANOS_PER_DAY: i128 = 86_400 * NANOS_PER_SEC;

/// `VariantGetTimestampValue`: nanoseconds since the epoch of a TIMESTAMP-rank value.
pub fn timestamp_value(data: &VariantData, index: u32) -> Result<i128> {
    use VariantLogicalType as V;
    let i64_at = || data.fixed_payload::<8>(index).map(i64::from_le_bytes).map(i128::from);
    Ok(match data.type_id(index)? {
        V::Date => i128::from(i32::from_le_bytes(data.fixed_payload(index)?)) * NANOS_PER_DAY,
        V::TimestampSec => i64_at()? * NANOS_PER_SEC,
        V::TimestampMilis => i64_at()? * NANOS_PER_MILLI,
        V::TimestampMicros => i64_at()? * NANOS_PER_MICRO,
        V::TimestampNanos => i64_at()?,
        _ => return Err(Error::internal("VariantGetTimestampValue called on non-TIMESTAMP type")),
    })
}

/// `VariantGetTimestampTZValue`: nanoseconds since the epoch (UTC) of a TIMESTAMP_TZ-rank value.
pub fn timestamp_tz_value(data: &VariantData, index: u32) -> Result<i128> {
    let value = i128::from(i64::from_le_bytes(data.fixed_payload(index)?));
    match data.type_id(index)? {
        VariantLogicalType::TimestampMicrosTz => Ok(value * NANOS_PER_MICRO),
        VariantLogicalType::TimestampNanosTz => Ok(value),
        _ => Err(Error::internal("VariantGetTimestampTZValue called on non-TIMESTAMP_TZ type")),
    }
}

/// `VariantGetTimeValue`: nanoseconds since midnight of a TIME-rank value.
pub fn time_value(data: &VariantData, index: u32) -> Result<i64> {
    let value = i64::from_le_bytes(data.fixed_payload(index)?);
    match data.type_id(index)? {
        VariantLogicalType::TimeMicros => Ok(value * NANOS_PER_MICRO as i64),
        VariantLogicalType::TimeNanos => Ok(value),
        _ => Err(Error::internal("VariantGetTimeValue called on non-TIME type")),
    }
}
