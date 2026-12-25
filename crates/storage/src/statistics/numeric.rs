//! Min/max statistics of numeric columns (DuckDB's `NumericStats`).

use std::cmp::Ordering;

use roastedduck_types::compare::{CompareOp, SqlOrd};
use roastedduck_types::{Date, Interval, LogicalType, LogicalTypeId, NativeType, PhysicalType, Value};

use super::FilterPropagateResult;

/// A single value of a numeric physical type (DuckDB's `NumericValueUnion`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NumericValue {
    Bool(bool),
    I8(i8),
    I16(i16),
    I32(i32),
    I64(i64),
    I128(i128),
    U8(u8),
    U16(u16),
    U32(u32),
    U64(u64),
    U128(u128),
    F32(f32),
    F64(f64),
    /// INTERVAL statistics exist from DuckDB 2.0 on; intervals order by their normalized
    /// `(months, days, micros)`.
    Interval(Interval),
}

impl NumericValue {
    /// DuckDB's ordering of two values of the same physical type (NaN is the largest
    /// float). Values of different physical types are unordered.
    pub fn compare(self, other: Self) -> Option<Ordering> {
        fn ord<T: SqlOrd>(left: T, right: T) -> Ordering {
            if left.sql_eq(right) {
                Ordering::Equal
            } else if left.sql_gt(right) {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        Some(match (self, other) {
            (Self::Bool(l), Self::Bool(r)) => ord(l, r),
            (Self::I8(l), Self::I8(r)) => ord(l, r),
            (Self::I16(l), Self::I16(r)) => ord(l, r),
            (Self::I32(l), Self::I32(r)) => ord(l, r),
            (Self::I64(l), Self::I64(r)) => ord(l, r),
            (Self::I128(l), Self::I128(r)) => ord(l, r),
            (Self::U8(l), Self::U8(r)) => ord(l, r),
            (Self::U16(l), Self::U16(r)) => ord(l, r),
            (Self::U32(l), Self::U32(r)) => ord(l, r),
            (Self::U64(l), Self::U64(r)) => ord(l, r),
            (Self::U128(l), Self::U128(r)) => ord(l, r),
            (Self::F32(l), Self::F32(r)) => ord(l, r),
            (Self::F64(l), Self::F64(r)) => ord(l, r),
            (Self::Interval(l), Self::Interval(r)) => ord(l, r),
            _ => return None,
        })
    }

    /// The value of a non-NULL numeric `value`, if it has a numeric physical type.
    pub fn from_value(value: &Value) -> Option<Self> {
        if value.is_null() {
            return None;
        }
        Some(match value.logical_type().physical_type() {
            PhysicalType::Bool => Self::Bool(value.as_bool()?),
            PhysicalType::Int8 => Self::I8(value.as_i8()?),
            PhysicalType::Int16 => Self::I16(value.as_i16()?),
            PhysicalType::Int32 => Self::I32(value.as_i32()?),
            PhysicalType::Int64 => Self::I64(value.as_i64()?),
            PhysicalType::Int128 => Self::I128(value.as_i128()?),
            PhysicalType::UInt8 => Self::U8(value.as_u8()?),
            PhysicalType::UInt16 => Self::U16(value.as_u16()?),
            PhysicalType::UInt32 => Self::U32(value.as_u32()?),
            PhysicalType::UInt64 => Self::U64(value.as_u64()?),
            PhysicalType::UInt128 => Self::U128(value.as_u128()?),
            PhysicalType::Float => Self::F32(value.as_f32()?),
            PhysicalType::Double => Self::F64(value.as_f64()?),
            PhysicalType::Interval => Self::Interval(value.as_interval()?),
            _ => return None,
        })
    }

    /// The value as a `Value` of type `ty`.
    pub fn to_value(self, ty: &LogicalType) -> Value {
        let value = match self {
            Self::Bool(v) => Value::boolean(v),
            Self::I8(v) => Value::tinyint(v),
            Self::I16(v) => Value::smallint(v),
            Self::I32(v) => Value::integer(v),
            Self::I64(v) => Value::bigint(v),
            Self::I128(v) => Value::hugeint(v),
            Self::U8(v) => Value::utinyint(v),
            Self::U16(v) => Value::usmallint(v),
            Self::U32(v) => Value::uinteger(v),
            Self::U64(v) => Value::ubigint(v),
            Self::U128(v) => Value::uhugeint(v),
            Self::F32(v) => Value::float(v),
            Self::F64(v) => Value::double(v),
            Self::Interval(v) => Value::interval(v),
        };
        value.reinterpret(ty.clone())
    }
}

/// A native type whose values can be tracked in numeric statistics.
pub trait StatsNative: NativeType + SqlOrd {
    fn to_numeric(self) -> NumericValue;
    fn from_numeric(value: NumericValue) -> Option<Self>;
    /// For a floating point zero, whether it is negative (`std::signbit`); `None` for any
    /// other value.
    #[inline]
    fn zero_sign(self) -> Option<bool> {
        None
    }
    /// Whether this is a floating point zero.
    #[inline]
    fn is_float_zero(self) -> bool {
        self.zero_sign().is_some()
    }
    /// Widens `min..=max` by one value (`NumericStats::UpdateValue`).
    #[inline]
    fn update_value(value: Self, min: &mut Self, max: &mut Self) {
        (*min, *max) = widen(*min, *max, std::iter::once(value));
    }
    /// Widens `min..=max` by every value of `values`, as [`StatsNative::update_value`] on
    /// each in turn.
    #[inline]
    fn update_range(values: &[Self], min: &mut Self, max: &mut Self) {
        (*min, *max) = widen(*min, *max, values.iter().copied());
    }
}

/// `min..=max` widened by each of `values` in turn (`NumericStats::UpdateValue`). The
/// bounds are carried by value through the loop, which then compiles to vector minima
/// and maxima (and/or reductions for booleans); updated through `&mut` bounds, the
/// boolean loop stayed scalar and appends of integers and booleans were 8-20% slower.
#[inline]
fn widen<T: StatsNative>(mut min: T, mut max: T, values: impl IntoIterator<Item = T>) -> (T, T) {
    for value in values {
        if min.sql_gt(value) {
            min = value;
        }
        if value.sql_gt(max) {
            max = value;
        }
        // `UpdateValue`: -0.0 == 0.0, so -0.0 is preferred as the min and 0.0 as the
        // max, which lets `IsConstant` detect mixed zeros.
        if let Some(negative) = value.zero_sign() {
            if negative {
                if min.is_float_zero() {
                    min = value;
                }
            } else if max.is_float_zero() {
                max = value;
            }
        }
    }
    (min, max)
}

macro_rules! stats_native {
    ($($ty:ty => $variant:ident),* $(,)?) => {$(
        impl StatsNative for $ty {
            #[inline]
            fn to_numeric(self) -> NumericValue {
                NumericValue::$variant(self)
            }
            #[inline]
            fn from_numeric(value: NumericValue) -> Option<Self> {
                match value {
                    NumericValue::$variant(v) => Some(v),
                    _ => None,
                }
            }
        }
    )*};
}

stats_native! {
    bool => Bool, i8 => I8, i16 => I16, i32 => I32, i64 => I64, i128 => I128,
    u8 => U8, u16 => U16, u32 => U32, u64 => U64, u128 => U128,
    Interval => Interval,
}

macro_rules! stats_native_float {
    ($($ty:ty => $variant:ident, $key:ty, $ukey:ty),* $(,)?) => {$(
        impl StatsNative for $ty {
            #[inline]
            fn to_numeric(self) -> NumericValue {
                NumericValue::$variant(self)
            }
            #[inline]
            fn from_numeric(value: NumericValue) -> Option<Self> {
                match value {
                    NumericValue::$variant(v) => Some(v),
                    _ => None,
                }
            }
            #[inline]
            fn zero_sign(self) -> Option<bool> {
                (self == 0.0).then(|| self.is_sign_negative())
            }
            /// [`StatsNative::update_value`] on each value is a minimum and maximum
            /// under one total order: -0.0 below 0.0 (the min prefers -0.0, the max 0.0)
            /// and every NaN equal and above everything. A value replaces a bound only if
            /// strictly beyond it, so the first value of the new bound's class is kept,
            /// as the per-value loop keeps it. The keys are found in one branch-free pass.
            #[inline]
            fn update_range(values: &[Self], min: &mut Self, max: &mut Self) {
                /// The value's place in the total order.
                #[allow(clippy::inline_always, reason = "the key of every value of a vector")]
                #[inline(always)]
                fn total_key(value: $ty) -> $key {
                    if value.is_nan() {
                        return <$key>::MAX;
                    }
                    #[allow(clippy::cast_possible_wrap, reason = "the sign bit orders the key")]
                    let bits = value.to_bits() as $key;
                    #[allow(clippy::cast_sign_loss, clippy::cast_possible_wrap, reason = "bit flipping")]
                    let flipped = bits ^ ((((bits >> (<$key>::BITS - 1)) as $ukey) >> 1) as $key);
                    flipped
                }
                if values.is_empty() {
                    return;
                }
                let (low, high) = values
                    .iter()
                    .fold((<$key>::MAX, <$key>::MIN), |(low, high), &value| {
                        let key = total_key(value);
                        (low.min(key), high.max(key))
                    });
                if low < total_key(*min)
                    && let Some(&value) = values.iter().find(|&&value| total_key(value) == low)
                {
                    *min = value;
                }
                if high > total_key(*max)
                    && let Some(&value) = values.iter().find(|&&value| total_key(value) == high)
                {
                    *max = value;
                }
            }
        }
    )*};
}

stats_native_float! { f32 => F32, i32, u32, f64 => F64, i64, u64 }

/// Minimum and maximum of a numeric column; `None` means unknown.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NumericStats {
    pub min: Option<NumericValue>,
    pub max: Option<NumericValue>,
}

impl NumericStats {
    /// Statistics of no values: `min` is the type's largest value and `max` its smallest,
    /// so that any update replaces both (DuckDB 2.0.1's `NumericStats::CreateEmpty`):
    /// floating point types start at NaN and their minimum, ENUMs at the limits of their
    /// index type.
    pub fn empty(ty: &LogicalType) -> Self {
        match ty.physical_type() {
            PhysicalType::Float => Self {
                min: Some(NumericValue::F32(f32::NAN)),
                max: Some(NumericValue::F32(f32::NEG_INFINITY)),
            },
            PhysicalType::Double => Self {
                min: Some(NumericValue::F64(f64::NAN)),
                max: Some(NumericValue::F64(f64::NEG_INFINITY)),
            },
            _ if ty.id() == LogicalTypeId::Enum => {
                // `GetEmptyStatsLimitType`: an ENUM's dictionary may be empty or hold one
                // entry, so the limits of the index type keep the min above the max.
                let (min, max) = match ty.physical_type() {
                    PhysicalType::UInt8 => (NumericValue::U8(u8::MAX), NumericValue::U8(0)),
                    PhysicalType::UInt16 => (NumericValue::U16(u16::MAX), NumericValue::U16(0)),
                    _ => (NumericValue::U32(u32::MAX), NumericValue::U32(0)),
                };
                Self {
                    min: Some(min),
                    max: Some(max),
                }
            }
            _ => Self {
                min: maximum_value(ty),
                max: minimum_value(ty),
            },
        }
    }

    /// Statistics that say nothing about the values.
    pub const fn unknown() -> Self {
        Self { min: None, max: None }
    }

    /// Whether both bounds are known and form a non-empty range.
    pub fn has_min_max(&self) -> bool {
        match (self.min, self.max) {
            (Some(min), Some(max)) => min.compare(max) != Some(Ordering::Greater),
            _ => false,
        }
    }

    /// Whether every value equals the single bound (2.0.1 `NumericStats::IsConstant`): a
    /// zero range is only constant if both bounds have the same sign (`ZeroSignsMatch`).
    pub fn is_constant(&self) -> bool {
        match (self.min, self.max) {
            (Some(min), Some(max)) if max.compare(min) != Some(Ordering::Greater) => match (min, max) {
                (NumericValue::F32(min), NumericValue::F32(max)) => {
                    min != 0.0 || min.is_sign_negative() == max.is_sign_negative()
                }
                (NumericValue::F64(min), NumericValue::F64(max)) => {
                    min != 0.0 || min.is_sign_negative() == max.is_sign_negative()
                }
                _ => true,
            },
            _ => false,
        }
    }

    /// Widens the range by `values` (DuckDB's `UpdateNumericStats` in a loop).
    #[inline]
    pub fn update<T: StatsNative>(&mut self, values: impl IntoIterator<Item = T>) {
        let (Some(min), Some(max)) = (
            self.min.and_then(T::from_numeric),
            self.max.and_then(T::from_numeric),
        ) else {
            return;
        };
        let (min, max) = widen(min, max, values);
        self.min = Some(min.to_numeric());
        self.max = Some(max.to_numeric());
    }

    /// [`NumericStats::update`] with the values of a slice, which floats scan in one
    /// branch-free pass.
    #[inline]
    pub fn update_slice<T: StatsNative>(&mut self, values: &[T]) {
        let (Some(mut min), Some(mut max)) = (
            self.min.and_then(T::from_numeric),
            self.max.and_then(T::from_numeric),
        ) else {
            return;
        };
        T::update_range(values, &mut min, &mut max);
        self.min = Some(min.to_numeric());
        self.max = Some(max.to_numeric());
    }

    /// Merges the range of `other` into this one (2.0.1 `NumericStats::Merge`): statistics
    /// whose min is above their max (empty ones) take the other's bounds.
    pub fn merge(&mut self, other: &Self) {
        if let (Some(min), Some(max)) = (self.min, self.max)
            && min.compare(max) == Some(Ordering::Greater)
        {
            self.min = other.min;
            self.max = other.max;
            return;
        }
        self.min = match (self.min, other.min) {
            (Some(own), Some(theirs)) if theirs.compare(own) == Some(Ordering::Less) => Some(theirs),
            (Some(own), Some(_)) => Some(own),
            _ => None,
        };
        self.max = match (self.max, other.max) {
            (Some(own), Some(theirs)) if theirs.compare(own) == Some(Ordering::Greater) => Some(theirs),
            (Some(own), Some(_)) => Some(own),
            _ => None,
        };
    }

    /// Whether `x <op> constant` can hold for values in the range (DuckDB's
    /// `NumericStats::CheckZonemap`). Several constants are OR-ed (`IN` lists).
    pub fn check_zonemap(&self, op: CompareOp, constants: &[NumericValue]) -> FilterPropagateResult {
        if !self.has_min_max() {
            return FilterPropagateResult::NoPruningPossible;
        }
        let (Some(min), Some(max)) = (self.min, self.max) else {
            return FilterPropagateResult::NoPruningPossible;
        };
        for &constant in constants {
            match check_range(op, min, max, constant) {
                FilterPropagateResult::FilterAlwaysFalse => {}
                other => return other,
            }
        }
        FilterPropagateResult::FilterAlwaysFalse
    }
}

fn check_range(
    op: CompareOp,
    min: NumericValue,
    max: NumericValue,
    constant: NumericValue,
) -> FilterPropagateResult {
    use FilterPropagateResult::{FilterAlwaysFalse, FilterAlwaysTrue, NoPruningPossible};
    let (Some(min_cmp), Some(max_cmp)) = (constant.compare(min), constant.compare(max)) else {
        return NoPruningPossible;
    };
    let exact = min_cmp == Ordering::Equal && max_cmp == Ordering::Equal;
    let in_range = min_cmp != Ordering::Less && max_cmp != Ordering::Greater;
    match op {
        CompareOp::Equal => {
            if exact {
                FilterAlwaysTrue
            } else if in_range {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
        CompareOp::NotEqual => {
            if !in_range {
                FilterAlwaysTrue
            } else if exact {
                FilterAlwaysFalse
            } else {
                NoPruningPossible
            }
        }
        // x >= C: true everywhere if min >= C, possible if max >= C.
        CompareOp::GreaterThanOrEqual => {
            if min_cmp != Ordering::Greater {
                FilterAlwaysTrue
            } else if max_cmp != Ordering::Greater {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
        CompareOp::GreaterThan => {
            if min_cmp == Ordering::Less {
                FilterAlwaysTrue
            } else if max_cmp == Ordering::Less {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
        CompareOp::LessThanOrEqual => {
            if max_cmp != Ordering::Less {
                FilterAlwaysTrue
            } else if min_cmp != Ordering::Less {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
        CompareOp::LessThan => {
            if max_cmp == Ordering::Greater {
                FilterAlwaysTrue
            } else if min_cmp == Ordering::Greater {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
    }
}

const MICROS_PER_SEC: i64 = 1_000_000;
const MICROS_PER_DAY: i64 = 86_400_000_000;
const NANOS_PER_DAY: i64 = 86_400_000_000_000;
/// `dtime_tz_t::MAX_OFFSET` (±15:59:59).
const TIME_TZ_MAX_OFFSET: i64 = 16 * 60 * 60 - 1;
const TIME_TZ_OFFSET_BITS: u32 = 24;

fn decimal_bound(ty: &LogicalType, positive: bool) -> Option<NumericValue> {
    let (width, _) = ty.decimal_properties()?;
    let bound = 10i128.pow(u32::from(width)) - 1;
    let bound = if positive { bound } else { -bound };
    Some(match ty.physical_type() {
        PhysicalType::Int16 => NumericValue::I16(bound as i16),
        PhysicalType::Int32 => NumericValue::I32(bound as i32),
        PhysicalType::Int64 => NumericValue::I64(bound as i64),
        _ => NumericValue::I128(bound),
    })
}

/// The smallest value of a numeric type (DuckDB's `Value::MinimumValue`).
pub fn minimum_value(ty: &LogicalType) -> Option<NumericValue> {
    use LogicalTypeId as L;
    let timestamp_min = || Date::from_ymd(-290_308, 12, 22).map(|date| i64::from(date.0) * MICROS_PER_DAY);
    Some(match ty.id() {
        L::Boolean => NumericValue::Bool(false),
        L::TinyInt => NumericValue::I8(i8::MIN),
        L::SmallInt => NumericValue::I16(i16::MIN),
        L::Integer | L::SqlNull => NumericValue::I32(i32::MIN),
        L::BigInt => NumericValue::I64(i64::MIN),
        L::HugeInt | L::Uuid => NumericValue::I128(i128::MIN),
        L::UHugeInt => NumericValue::U128(0),
        L::UTinyInt => NumericValue::U8(0),
        L::USmallInt => NumericValue::U16(0),
        L::UInteger => NumericValue::U32(0),
        L::UBigInt => NumericValue::U64(0),
        L::Date => NumericValue::I32(Date::from_ymd(-5_877_641, 6, 25)?.0),
        // TIME_TZ: dtime_tz_t(00:00:00, +15:59:59) encodes the offset as MAX_OFFSET - offset = 0.
        L::Time | L::TimeNs | L::TimeTz => NumericValue::I64(0),
        L::Timestamp | L::TimestampTz => NumericValue::I64(timestamp_min()?),
        L::TimestampSec => NumericValue::I64(timestamp_min()? / MICROS_PER_SEC),
        L::TimestampMs => NumericValue::I64(timestamp_min()? / 1000),
        L::TimestampNs | L::TimestampTzNs => NumericValue::I64(i64::MIN / NANOS_PER_DAY * NANOS_PER_DAY),
        // `NumericLimits<T>::Minimum`: -infinity for types that have it.
        L::Float => NumericValue::F32(f32::NEG_INFINITY),
        L::Double => NumericValue::F64(f64::NEG_INFINITY),
        L::Interval => NumericValue::Interval(Interval {
            months: i32::MIN,
            days: i32::MIN,
            micros: i64::MIN,
        }),
        L::Decimal => return decimal_bound(ty, false),
        L::Enum => match ty.physical_type() {
            PhysicalType::UInt8 => NumericValue::U8(0),
            PhysicalType::UInt16 => NumericValue::U16(0),
            _ => NumericValue::U32(0),
        },
        _ => return None,
    })
}

/// The largest value of a numeric type (DuckDB's `Value::MaximumValue`).
pub fn maximum_value(ty: &LogicalType) -> Option<NumericValue> {
    use LogicalTypeId as L;
    let timestamp_max = i64::MAX - 1;
    Some(match ty.id() {
        L::Boolean => NumericValue::Bool(true),
        L::TinyInt => NumericValue::I8(i8::MAX),
        L::SmallInt => NumericValue::I16(i16::MAX),
        L::Integer | L::SqlNull => NumericValue::I32(i32::MAX),
        L::BigInt => NumericValue::I64(i64::MAX),
        L::HugeInt | L::Uuid => NumericValue::I128(i128::MAX),
        L::UHugeInt => NumericValue::U128(u128::MAX),
        L::UTinyInt => NumericValue::U8(u8::MAX),
        L::USmallInt => NumericValue::U16(u16::MAX),
        L::UInteger => NumericValue::U32(u32::MAX),
        L::UBigInt => NumericValue::U64(u64::MAX),
        L::Date => NumericValue::I32(Date::from_ymd(5_881_580, 7, 10)?.0),
        L::Time => NumericValue::I64(MICROS_PER_DAY),
        L::TimeNs => NumericValue::I64(NANOS_PER_DAY),
        L::Timestamp | L::TimestampTz | L::TimestampNs | L::TimestampTzNs => NumericValue::I64(timestamp_max),
        L::TimestampSec => NumericValue::I64(timestamp_max / MICROS_PER_SEC),
        L::TimestampMs => NumericValue::I64(timestamp_max / 1000),
        // dtime_tz_t(24:00:00, -15:59:59).
        L::TimeTz => NumericValue::I64(
            (MICROS_PER_DAY << TIME_TZ_OFFSET_BITS) | (TIME_TZ_MAX_OFFSET + TIME_TZ_MAX_OFFSET),
        ),
        // `NumericLimits<T>::Maximum`: infinity for types that have it.
        L::Float => NumericValue::F32(f32::INFINITY),
        L::Double => NumericValue::F64(f64::INFINITY),
        L::Interval => NumericValue::Interval(Interval {
            months: i32::MAX,
            days: i32::MAX,
            micros: i64::MAX,
        }),
        L::Decimal => return decimal_bound(ty, true),
        L::Enum => {
            let size = ty.enum_values().map_or(0, <[_]>::len) as u64;
            let last = size.saturating_sub(1);
            match ty.physical_type() {
                PhysicalType::UInt8 => NumericValue::U8(last as u8),
                PhysicalType::UInt16 => NumericValue::U16(last as u16),
                _ => NumericValue::U32(last as u32),
            }
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_slices_update_like_value_by_value() {
        fn check<T: StatsNative + std::fmt::Debug>(values: &[T], start: (T, T), bits: impl Fn(T) -> u64) {
            let (mut a_min, mut a_max) = start;
            for &value in values {
                T::update_value(value, &mut a_min, &mut a_max);
            }
            let (mut b_min, mut b_max) = start;
            T::update_range(values, &mut b_min, &mut b_max);
            assert_eq!(
                (bits(a_min), bits(a_max)),
                (bits(b_min), bits(b_max)),
                "{values:?} from {start:?}"
            );
        }
        let negative_nan = f64::from_bits(f64::NAN.to_bits() | (1 << 63));
        let other_nan = f64::from_bits(0x7FF0_0000_0000_0001);
        let samples = [
            0.0,
            -0.0,
            1.5,
            -1.5,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            negative_nan,
            other_nan,
            1e-300,
            -2.0,
        ];
        let starts = [
            (f64::NAN, f64::NEG_INFINITY),
            (0.0, 0.0),
            (-0.0, -0.0),
            (1.5, 1.5),
            (other_nan, -0.0),
        ];
        // Every sequence of up to four samples, from every start.
        let mut sequence = Vec::new();
        for length in 0..=4u32 {
            for code in 0..samples.len().pow(length) {
                sequence.clear();
                let mut rest = code;
                for _ in 0..length {
                    sequence.push(samples[rest % samples.len()]);
                    rest /= samples.len();
                }
                for &start in &starts {
                    check(&sequence, start, f64::to_bits);
                    let narrow: Vec<f32> = sequence.iter().map(|&value| value as f32).collect();
                    check(&narrow, (start.0 as f32, start.1 as f32), |value: f32| {
                        u64::from(value.to_bits())
                    });
                }
            }
        }
    }

    #[test]
    fn empty_stats_widen_on_update() {
        let mut stats = NumericStats::empty(&LogicalType::INTEGER);
        assert_eq!(stats.min, Some(NumericValue::I32(i32::MAX)));
        assert!(!stats.has_min_max());
        stats.update([5i32, -3, 7]);
        assert_eq!(stats.min, Some(NumericValue::I32(-3)));
        assert_eq!(stats.max, Some(NumericValue::I32(7)));
        assert!(stats.has_min_max());
    }

    #[test]
    fn zonemaps_prune_like_duckdb() {
        let stats = NumericStats {
            min: Some(NumericValue::I32(10)),
            max: Some(NumericValue::I32(20)),
        };
        let check = |op, c| stats.check_zonemap(op, &[NumericValue::I32(c)]);
        assert_eq!(
            check(CompareOp::Equal, 5),
            FilterPropagateResult::FilterAlwaysFalse
        );
        assert_eq!(
            check(CompareOp::Equal, 15),
            FilterPropagateResult::NoPruningPossible
        );
        assert_eq!(
            check(CompareOp::GreaterThan, 20),
            FilterPropagateResult::FilterAlwaysFalse
        );
        assert_eq!(
            check(CompareOp::GreaterThan, 9),
            FilterPropagateResult::FilterAlwaysTrue
        );
        assert_eq!(
            check(CompareOp::LessThanOrEqual, 20),
            FilterPropagateResult::FilterAlwaysTrue
        );
        assert_eq!(
            check(CompareOp::NotEqual, 25),
            FilterPropagateResult::FilterAlwaysTrue
        );
    }

    #[test]
    fn nan_is_the_largest_float() {
        let mut stats = NumericStats::empty(&LogicalType::DOUBLE);
        stats.update([1.0f64, f64::NAN, -2.0]);
        assert_eq!(stats.min, Some(NumericValue::F64(-2.0)));
        assert!(matches!(stats.max, Some(NumericValue::F64(v)) if v.is_nan()));
    }
}
