//! Temporal arithmetic shared by the date/time functions and aggregates (pieces of DuckDB's
//! `Interval`, `Date`, `Time` and `Timestamp` classes and the temporal `AddOperator`/
//! `SubtractOperator`/`MultiplyOperator` specialisations).

use roastedduck_common::{ContractedMulAdd, Error, Result};
use roastedduck_types::{Date, Interval, Time, TimeTz, Timestamp};

/// Microseconds in a day.
pub const MICROS_PER_DAY: i64 = Interval::MICROS_PER_DAY;

fn date_out_of_range() -> Error {
    Error::out_of_range("Date out of range")
}

/// `time + interval` wrapping around midnight; returns the new time and the number of days
/// carried (DuckDB's `Interval::Add(dtime_t, interval_t, date_t &)`). Only the micros of the
/// interval apply.
pub fn time_add_interval(time: Time, interval: Interval) -> (Time, i32) {
    let diff = interval.micros - (interval.micros / MICROS_PER_DAY) * MICROS_PER_DAY;
    let mut micros = time.0 + diff;
    let mut carry = 0;
    if micros >= MICROS_PER_DAY {
        micros -= MICROS_PER_DAY;
        carry = 1;
    } else if micros < 0 {
        micros += MICROS_PER_DAY;
        carry = -1;
    }
    (Time(micros), carry)
}

/// The UTC time of day of a TIME WITH TIME ZONE in microseconds (DuckDB's
/// `Time::NormalizeTimeTZ`).
pub fn time_tz_normalized_micros(value: TimeTz) -> i64 {
    let offset = Interval::new(0, 0, -i64::from(value.offset()) * Interval::MICROS_PER_SEC);
    time_add_interval(value.time(), offset).0.0
}

/// The smallest finite day sorts below negative infinity. Shifting
/// a finite date across that sentinel is an out-of-range operation.
#[inline]
fn shift_date(date: Date, shifted: Option<i32>) -> Result<Date> {
    if !date.is_finite() {
        return Ok(date);
    }
    let result = shifted.map(Date).ok_or_else(date_out_of_range)?;
    if result.is_finite() && (date.0 < Date::NEG_INFINITY.0) == (result.0 < Date::NEG_INFINITY.0) {
        Ok(result)
    } else {
        Err(date_out_of_range())
    }
}

/// `date + days` (DuckDB's `AddOperator<date_t, int32_t>`): infinities stay infinite.
#[inline]
pub fn date_add_days(date: Date, days: i32) -> Result<Date> {
    shift_date(date, date.0.checked_add(days))
}

/// `date - days` (DuckDB's `SubtractOperator<date_t, int32_t>`).
#[inline]
pub fn date_subtract_days(date: Date, days: i32) -> Result<Date> {
    shift_date(date, date.0.checked_sub(days))
}

/// `Date::FromDate` with its conversion error.
pub fn date_from_ymd(year: i32, month: i32, day: i32) -> Result<Date> {
    Date::from_ymd(year, month, day)
        .ok_or_else(|| Error::conversion(format!("Date out of range: {year}-{month}-{day}")))
}

/// `date + interval` on the calendar (DuckDB's `Interval::Add(date_t, interval_t)`).
pub fn date_add_interval(date: Date, interval: Interval) -> Result<Date> {
    if !date.is_finite() {
        return Ok(date);
    }
    let mut result = if interval.months == 0 {
        date
    } else {
        let (mut year, mut month, day) = date.to_ymd();
        let year_diff = interval.months / 12;
        year += year_diff;
        month += interval.months - year_diff * 12;
        if month > 12 {
            year += 1;
            month -= 12;
        } else if month <= 0 {
            year -= 1;
            month += 12;
        }
        let day = day.min(Date::month_days(year, month).unwrap_or(31));
        Date::from_ymd(year, month, day).ok_or_else(date_out_of_range)?
    };
    if interval.days != 0 {
        result = Date(
            result
                .0
                .checked_add(interval.days)
                .ok_or_else(date_out_of_range)?,
        );
    }
    if interval.micros != 0 {
        let days = (interval.micros / MICROS_PER_DAY) as i32;
        result = Date(result.0.checked_add(days).ok_or_else(date_out_of_range)?);
    }
    if !result.is_finite() {
        return Err(date_out_of_range());
    }
    Ok(result)
}

/// `Timestamp::FromDatetime` with its conversion error.
pub fn timestamp_from_datetime(date: Date, time: Time) -> Result<Timestamp> {
    Timestamp::from_datetime(date, time)
        .ok_or_else(|| Error::conversion("Date and time not in timestamp range"))
}

/// `Timestamp::Convert` with its conversion error.
pub fn timestamp_to_datetime(timestamp: Timestamp) -> Result<(Date, Time)> {
    timestamp
        .to_datetime()
        .ok_or_else(|| Error::conversion("Date out of range in timestamp conversion"))
}

/// `timestamp + interval` (DuckDB's `Interval::Add(timestamp_t, interval_t)`).
pub fn timestamp_add_interval(timestamp: Timestamp, interval: Interval) -> Result<Timestamp> {
    if !timestamp.is_finite() {
        return Ok(timestamp);
    }
    let (date, time) = timestamp_to_datetime(timestamp)?;
    let date = date_add_interval(date, interval)?;
    let (time, carry) = time_add_interval(time, interval);
    timestamp_from_datetime(Date(date.0 + carry), time)
}

/// A `TIMESTAMP_S` or `TIMESTAMP_MS` value (in units of `precision`) as a TIMESTAMP
/// (`Cast::Operation<timestamp_sec_t/timestamp_ms_t, timestamp_t>`).
pub fn timestamp_from_precision(value: i64, precision: i64) -> Result<Timestamp> {
    use roastedduck_types::timestamp::{US_PRECISION, cast_precision};
    cast_precision(value, precision, US_PRECISION)
        .map(Timestamp)
        .ok_or_else(|| Error::conversion("Could not convert Timestamp to higher precision."))
}

/// `timestamp_ns + interval` (2.0.1 `Interval::Add(timestamp_ns_t, interval_t)`): the
/// microseconds move by the interval, the nanoseconds stay.
pub fn timestamp_ns_add_interval(nanos: i64, interval: Interval) -> Result<i64> {
    let overflow = || Error::out_of_range("Cannot add interval to timestamp_ns");
    if !Timestamp(nanos).is_finite() {
        return Ok(nanos);
    }
    // `Timestamp::SplitTime`: floor division.
    let (micros, part) = (nanos.div_euclid(1000), nanos.rem_euclid(1000));
    let micros = timestamp_add_interval(Timestamp(micros), interval).map_err(|_| overflow())?;
    if !micros.is_finite() {
        return Err(overflow());
    }
    roastedduck_types::timestamp::combine_units(micros.0, part, 1000).ok_or_else(overflow)
}

/// `date + interval` as a TIMESTAMP (DuckDB's `AddOperator<date_t, interval_t, timestamp_t>`).
pub fn date_add_interval_timestamp(date: Date, interval: Interval) -> Result<Timestamp> {
    if date == Date::INFINITY {
        return Ok(Timestamp::INFINITY);
    }
    if date == Date::NEG_INFINITY {
        return Ok(Timestamp::NEG_INFINITY);
    }
    timestamp_add_interval(timestamp_from_datetime(date, Time(0))?, interval)
}

/// `date + time` (DuckDB's `AddOperator<date_t, dtime_t, timestamp_t>`).
pub fn date_add_time(date: Date, time: Time) -> Result<Timestamp> {
    if date == Date::INFINITY {
        return Ok(Timestamp::INFINITY);
    }
    if date == Date::NEG_INFINITY {
        return Ok(Timestamp::NEG_INFINITY);
    }
    Timestamp::from_datetime(date, time).ok_or_else(|| Error::out_of_range("Timestamp out of range"))
}

/// `date + timetz` (DuckDB's `AddOperator<date_t, dtime_tz_t, timestamp_t>`).
pub fn date_add_time_tz(date: Date, time: TimeTz) -> Result<Timestamp> {
    if date == Date::INFINITY {
        return Ok(Timestamp::INFINITY);
    }
    if date == Date::NEG_INFINITY {
        return Ok(Timestamp::NEG_INFINITY);
    }
    Timestamp::from_datetime_tz(date, time)
        .ok_or_else(|| Error::out_of_range("Timestamp with time zone out of range"))
}

/// `timestamp - timestamp` (DuckDB's `Interval::GetDifference`).
pub fn timestamp_difference(left: Timestamp, right: Timestamp) -> Result<Interval> {
    if !left.is_finite() || !right.is_finite() {
        return Err(Error::invalid_input("Cannot subtract infinite timestamps"));
    }
    if let Some(delta) = left.0.checked_sub(right.0) {
        return Ok(interval_from_micros(delta));
    }
    // The days between two finite timestamps always fit, even when their microseconds do not.
    let delta = i128::from(left.0) - i128::from(right.0);
    let day = i128::from(MICROS_PER_DAY);
    let out_of_bounds = |_| Error::conversion("Timestamp difference is out of bounds");
    Ok(Interval {
        months: 0,
        days: i32::try_from(delta / day).map_err(out_of_bounds)?,
        micros: i64::try_from(delta % day).map_err(out_of_bounds)?,
    })
}

/// The number of whole units of `micros_per_unit` from `start` to `end` (DuckDB's
/// `Interval::GetDifferenceInUnits`).
pub fn difference_in_units(start: i64, end: i64, micros_per_unit: i64) -> Result<i64> {
    if let Some(delta) = end.checked_sub(start) {
        return Ok(delta / micros_per_unit);
    }
    let units = (i128::from(end) - i128::from(start)) / i128::from(micros_per_unit);
    i64::try_from(units).map_err(|_| Error::out_of_range("Overflow in the difference of two timestamps"))
}

/// DuckDB's `Interval::FromMicro`.
pub fn interval_from_micros(micros: i64) -> Interval {
    Interval {
        months: 0,
        days: (micros / MICROS_PER_DAY) as i32,
        micros: micros % MICROS_PER_DAY,
    }
}

/// `-interval` (DuckDB's `NegateOperator` on intervals).
pub fn interval_negate(interval: Interval) -> Result<Interval> {
    let overflow = || Error::out_of_range("Overflow in negation of numeric value!");
    Ok(Interval {
        months: interval.months.checked_neg().ok_or_else(overflow)?,
        days: interval.days.checked_neg().ok_or_else(overflow)?,
        micros: interval.micros.checked_neg().ok_or_else(overflow)?,
    })
}

/// PostgreSQL's `TSROUND`: rounds to whole microseconds.
fn round_to_micros(value: f64) -> f64 {
    (value * Interval::MICROS_PER_SEC as f64).round_ties_even() / Interval::MICROS_PER_SEC as f64
}

/// Whether `value` is a NaN or outside the INT32 range.
fn outside_i32(value: f64) -> bool {
    value.is_nan() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX)
}

/// `interval * factor` (DuckDB's `TryMultiplyOperator<interval_t, double>`, from PostgreSQL's
/// `interval_mul`), with the reference build's fused multiply-adds.
pub fn interval_multiply_double(interval: Interval, factor: f64) -> Option<Interval> {
    let months_product = f64::from(interval.months) * factor;
    if outside_i32(months_product) {
        return None;
    }
    let months = months_product as i32;
    let days_product = f64::from(interval.days) * factor;
    if outside_i32(days_product) {
        return None;
    }
    let mut days = days_product as i32;
    let month_remainder = round_to_micros(
        f64::from(interval.months).contracted_mul_add(factor, -f64::from(months))
            * Interval::DAYS_PER_MONTH as f64,
    );
    let day_remainder = month_remainder as i32;
    let mut sec_remainder = round_to_micros(
        (f64::from(interval.days).contracted_mul_add(factor, -f64::from(days)) + month_remainder
            - f64::from(day_remainder))
            * Interval::SECS_PER_DAY as f64,
    );
    if sec_remainder.abs() >= Interval::SECS_PER_DAY as f64 {
        let whole_days = (sec_remainder / Interval::SECS_PER_DAY as f64) as i32;
        days = days.checked_add(whole_days)?;
        sec_remainder -= (i64::from(whole_days) * Interval::SECS_PER_DAY) as f64;
    }
    days = days.checked_add(day_remainder)?;
    let micros = (interval.micros as f64)
        .contracted_mul_add(factor, sec_remainder * Interval::MICROS_PER_SEC as f64)
        .round_ties_even();
    if micros.is_nan() || !(-9.223_372_036_854_776e18..9.223_372_036_854_776e18).contains(&micros) {
        return None;
    }
    Some(Interval {
        months,
        days,
        micros: micros as i64,
    })
}

/// `interval * factor` raising DuckDB's error.
pub fn interval_multiply_double_checked(interval: Interval, factor: f64) -> Result<Interval> {
    interval_multiply_double(interval, factor)
        .ok_or_else(|| Error::out_of_range("Overflow in multiplication of INTERVAL."))
}

/// `interval * factor` for a BIGINT factor.
pub fn interval_multiply_bigint(interval: Interval, factor: i64) -> Result<Interval> {
    crate::operator::interval_multiply(interval, factor)
}
