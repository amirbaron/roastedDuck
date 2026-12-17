//! Casts from and to BIGNUM (DuckDB's `bignum_casts.cpp`).

use roastedduck_types::{LogicalType, LogicalTypeId, NativeType, PhysicalType};

use super::BoundCastInfo;
use super::executor::{
    RowError, try_map_strings, try_map_strings_to_string, try_values_to_string, values_to_string,
};
use super::string::could_not_convert;
use crate::bignum;

/// BIGNUM -> integer (2.0.1 `BignumToIntErrorCast`): a value out of the target's range is a
/// conversion error, NULL under `TRY_CAST`.
fn to_integer<T: NativeType>(
    max: u128,
    signed: bool,
    name: &'static str,
    from_bits: fn(u128) -> T,
) -> BoundCastInfo {
    BoundCastInfo::new(move |source, result, count, params| {
        try_map_strings::<T>(source, result, count, params, |bytes| {
            let Some((negative, magnitude)) = bignum::to_integer(bytes, max, signed)? else {
                return Err(RowError::Invalid(format!(
                    "BIGNUM value {} is out of range for type {name}",
                    bignum::to_text(bytes)?
                )));
            };
            let bits = if negative {
                magnitude.wrapping_neg()
            } else {
                magnitude
            };
            Ok(from_bits(bits))
        })
    })
}

/// DuckDB's `BignumCastSwitch`.
#[allow(clippy::cast_possible_truncation, reason = "C integer conversions")]
pub(super) fn from_bignum(target: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    // The error names the physical type (`TypeIdToString(GetTypeId<DST>())`).
    Some(match target.id() {
        L::TinyInt => to_integer::<i8>(i8::MAX as u128, true, "INT8", |bits| bits as i8),
        L::UTinyInt => to_integer::<u8>(u128::from(u8::MAX), false, "UINT8", |bits| bits as u8),
        L::SmallInt => to_integer::<i16>(i16::MAX as u128, true, "INT16", |bits| bits as i16),
        L::USmallInt => to_integer::<u16>(u128::from(u16::MAX), false, "UINT16", |bits| bits as u16),
        L::Integer => to_integer::<i32>(i32::MAX as u128, true, "INT32", |bits| bits as i32),
        L::UInteger => to_integer::<u32>(u128::from(u32::MAX), false, "UINT32", |bits| bits as u32),
        L::BigInt => to_integer::<i64>(i64::MAX as u128, true, "INT64", |bits| bits as i64),
        L::UBigInt => to_integer::<u64>(u128::from(u64::MAX), false, "UINT64", |bits| bits as u64),
        L::HugeInt => to_integer::<i128>(i128::MAX as u128, true, "INT128", |bits| bits as i128),
        L::UHugeInt => to_integer::<u128>(u128::MAX, false, "UINT128", |bits| bits),
        L::Varchar => BoundCastInfo::new(|source, result, count, params| {
            try_map_strings_to_string(source, result, count, params, |bytes, out| {
                out.extend_from_slice(bignum::to_text(bytes)?.as_bytes());
                Ok(())
            })
        }),
        // 2.0.1 `BignumToDoubleErrorCast`.
        L::Double => BoundCastInfo::new(|source, result, count, params| {
            try_map_strings::<f64>(source, result, count, params, |bytes| {
                bignum::to_f64(bytes)?.ok_or_else(|| {
                    RowError::Invalid(format!(
                        "Could not convert bignum '{}' to Double",
                        bignum::to_text(bytes).unwrap_or_default()
                    ))
                })
            })
        }),
        _ => return None,
    })
}

fn from_int<T: NativeType>(convert: fn(T) -> Vec<u8>) -> BoundCastInfo {
    BoundCastInfo::new(move |source, result, count, params| {
        values_to_string::<T>(source, result, count, params, |value, out| {
            out.extend_from_slice(&convert(value));
        })
    })
}

/// FLOAT/DOUBLE -> BIGNUM: infinities and NaN fail with the generic numeric message.
fn from_float<T: NativeType>(to_f64: fn(T) -> f64, name: &'static str) -> BoundCastInfo {
    BoundCastInfo::new(move |source, result, count, params| {
        try_values_to_string::<T>(source, result, count, params, |value, out| {
            let value = to_f64(value);
            let bytes = bignum::from_f64(value).ok_or_else(|| {
                let text = if value.is_nan() {
                    "nan"
                } else if value > 0.0 {
                    "inf"
                } else {
                    "-inf"
                };
                RowError::Invalid(format!(
                    "Type {name} with value {text} can't be cast to the destination type VARCHAR"
                ))
            })?;
            out.extend_from_slice(&bytes);
            Ok(())
        })
    })
}

/// DuckDB's `NumericToBignumCastSwitch` and the VARCHAR -> BIGNUM cast.
pub(super) fn to_bignum(source: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    Some(match source.id() {
        L::TinyInt => from_int::<i8>(|v| bignum::from_i64(i64::from(v))),
        L::UTinyInt => from_int::<u8>(|v| bignum::from_u64(false, u64::from(v))),
        L::SmallInt => from_int::<i16>(|v| bignum::from_i64(i64::from(v))),
        L::USmallInt => from_int::<u16>(|v| bignum::from_u64(false, u64::from(v))),
        L::Integer => from_int::<i32>(|v| bignum::from_i64(i64::from(v))),
        L::UInteger => from_int::<u32>(|v| bignum::from_u64(false, u64::from(v))),
        L::BigInt => from_int::<i64>(bignum::from_i64),
        L::UBigInt => from_int::<u64>(|v| bignum::from_u64(false, v)),
        L::HugeInt => from_int::<i128>(bignum::from_i128),
        L::UHugeInt => from_int::<u128>(bignum::from_u128),
        L::Float => from_float::<f32>(f64::from, "FLOAT"),
        L::Double => from_float::<f64>(|v| v, "DOUBLE"),
        L::Varchar => BoundCastInfo::new(|source, result, count, params| {
            try_map_strings_to_string(source, result, count, params, |text, out| {
                let bytes =
                    bignum::from_text(text).ok_or_else(|| could_not_convert(text, PhysicalType::Varchar))?;
                out.extend_from_slice(&bytes);
                Ok(())
            })
        }),
        _ => return None,
    })
}
