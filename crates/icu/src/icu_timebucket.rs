//! DuckDB's `icu-timebucket.cpp`: `time_bucket` over TIMESTAMPTZ, bucketing days and
//! months on the calendar of a time zone (UTC unless one is given).

use roastedduck_common::{Error, Result};
use roastedduck_function::{FunctionState, ScalarFunction, ScalarFunctionSet, Stability};
use roastedduck_functions::scalar::date::date_part::Part;
use roastedduck_functions::scalar::executor::{Str, addressable, binary, str_at, ternary};
use roastedduck_types::{DataChunk, Interval, LogicalType, Timestamp, Vector};

use crate::datetime::{Calendar, field};
use crate::icu_dateadd::{add, sub_interval};
use crate::icu_datefunc::{
    self, BindData, CalendarCache, MICROS_PER_MSEC, TzCalendar, extract_field, get_time_unsafe, set_time,
};
use crate::icu_datesub::subtract_factory;
use crate::icu_datetrunc::truncation_factory;
use crate::icu_timezone::from_naive;

/// Use 2000-01-03 00:00:00 (Monday) as origin when `bucket_width` is days, hours, ... for
/// `TimescaleDB` compatibility. There are 10959 days between 1970-01-01 and 2000-01-03.
const DEFAULT_ORIGIN_MICROS_1: i64 = 10959 * Interval::MICROS_PER_DAY;
/// Use 2000-01-01 as origin when `bucket_width` is months, years, ... for `TimescaleDB`
/// compatibility. There are 10957 days between 1970-01-01 and 2000-01-01.
const DEFAULT_ORIGIN_MICROS_2: i64 = 10957 * Interval::MICROS_PER_DAY;

/// `BucketWidthType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BucketWidthType {
    ConvertibleToMicros,
    ConvertibleToDays,
    ConvertibleToMonths,
    Unclassified,
}

/// `ClassifyBucketWidth`.
fn classify_bucket_width(bucket_width: Interval) -> BucketWidthType {
    if bucket_width.months == 0 && bucket_width.days == 0 && bucket_width.micros > 0 {
        BucketWidthType::ConvertibleToMicros
    } else if bucket_width.months == 0 && bucket_width.days >= 0 && bucket_width.micros == 0 {
        BucketWidthType::ConvertibleToDays
    } else if bucket_width.months > 0 && bucket_width.days == 0 && bucket_width.micros == 0 {
        BucketWidthType::ConvertibleToMonths
    } else {
        BucketWidthType::Unclassified
    }
}

/// `ClassifyBucketWidthErrorThrow`.
fn classify_bucket_width_error_throw(bucket_width: Interval) -> Result<BucketWidthType> {
    let period_error = || Error::not_implemented("Period must be greater than 0");
    if bucket_width.months == 0 && bucket_width.days == 0 {
        if bucket_width.micros <= 0 {
            return Err(period_error());
        }
        Ok(BucketWidthType::ConvertibleToMicros)
    } else if bucket_width.months == 0 && bucket_width.micros == 0 {
        if bucket_width.days <= 0 {
            return Err(period_error());
        }
        Ok(BucketWidthType::ConvertibleToDays)
    } else if bucket_width.days == 0 && bucket_width.micros == 0 {
        if bucket_width.months <= 0 {
            return Err(period_error());
        }
        Ok(BucketWidthType::ConvertibleToMonths)
    } else if bucket_width.months == 0 {
        Err(Error::not_implemented("Day intervals cannot have time component"))
    } else {
        Err(Error::not_implemented(
            "Month intervals cannot have day or time component",
        ))
    }
}

/// `SubtractOperatorOverflowCheck` on `int64_t`.
fn subtract_checked(left: i64, right: i64) -> Result<i64> {
    left.checked_sub(right)
        .ok_or_else(|| Error::out_of_range(format!("Overflow in subtraction of INT64 ({left} - {right})!")))
}

/// `WidthConvertibleToMicrosCommon`.
fn width_convertible_to_micros_common(
    bucket_width_micros: i64,
    ts: Timestamp,
    origin: Timestamp,
    calendar: &mut TzCalendar,
) -> Result<Timestamp> {
    if bucket_width_micros == 0 {
        return Err(Error::out_of_range("Can't bucket using zero microseconds"));
    }
    let ts_micros = subtract_checked(ts.0, origin.0)?;
    let mut result_micros = (ts_micros / bucket_width_micros) * bucket_width_micros;
    if ts_micros < 0 && ts_micros % bucket_width_micros != 0 {
        result_micros = subtract_checked(result_micros, bucket_width_micros)?;
    }
    add(calendar, origin, Interval::new(0, 0, result_micros))
}

/// `FormerOccurrence`: adding resolves a local time that occurs twice (e.g. when the clocks are
/// turned back) to its latter occurrence. If that is after `ts`, `ts` lies between the two
/// occurrences, and its bucket starts at the former one.
fn former_occurrence(calendar: &mut Calendar, bucket: Timestamp, ts: Timestamp) -> Result<Timestamp> {
    let mut offset_at = |instant| -> Result<i64> {
        set_time(calendar, instant);
        let zone_offset = extract_field(calendar, field::ZONE_OFFSET)?;
        Ok(i64::from(zone_offset) + i64::from(extract_field(calendar, field::DST_OFFSET)?))
    };
    let ts_offset = offset_at(ts)?;
    let bucket_offset = offset_at(bucket)?;
    if ts_offset <= bucket_offset {
        return Ok(bucket);
    }
    let former = Timestamp(bucket.0 - (ts_offset - bucket_offset) * MICROS_PER_MSEC);
    if ts < former || offset_at(former)? != ts_offset {
        return Ok(bucket);
    }
    Ok(former)
}

/// `WidthConvertibleToDaysCommon`.
fn width_convertible_to_days_common(
    bucket_width_days: i32,
    ts: Timestamp,
    origin: Timestamp,
    calendar: &mut TzCalendar,
) -> Result<Timestamp> {
    if bucket_width_days == 0 {
        return Err(Error::out_of_range("Can't bucket using zero days"));
    }
    let sub_days = subtract_factory(Part::Day)?;
    let ts_days = sub_days(&mut calendar.calendar, origin, ts)?;
    let result_days = (ts_days / i64::from(bucket_width_days)) * i64::from(bucket_width_days);
    let result_days =
        i32::try_from(result_days).map_err(|_| Error::out_of_range("Timestamp out of range"))?;
    let mut bucket = add(calendar, origin, Interval::new(0, result_days, 0))?;
    if ts < bucket {
        bucket = former_occurrence(&mut calendar.calendar, bucket, ts)?;
    }
    while ts < bucket {
        bucket = add(
            calendar,
            bucket,
            Interval::new(0, bucket_width_days.wrapping_neg(), 0),
        )?;
    }
    Ok(bucket)
}

/// `WidthConvertibleToMonthsCommon`.
fn width_convertible_to_months_common(
    bucket_width_months: i32,
    ts: Timestamp,
    origin: Timestamp,
    calendar_p: &mut TzCalendar,
) -> Result<Timestamp> {
    if bucket_width_months == 0 {
        return Err(Error::out_of_range("Can't bucket using zero months"));
    }
    let trunc_months = truncation_factory(Part::Month)?;
    let sub_months = subtract_factory(Part::Month)?;

    let calendar = &mut calendar_p.calendar;
    let mut tmp_micros = set_time(calendar, ts);
    trunc_months(calendar, &mut tmp_micros)?;
    let truncated_ts = get_time_unsafe(calendar, tmp_micros)?;

    let mut tmp_micros = set_time(calendar, origin);
    trunc_months(calendar, &mut tmp_micros)?;
    let truncated_origin = get_time_unsafe(calendar, tmp_micros)?;

    let ts_months = sub_months(calendar, truncated_origin, truncated_ts)?;
    let ts_months = i32::try_from(ts_months).map_err(|_| {
        Error::conversion(format!(
            "Type INT64 with value {ts_months} can't be cast because the value is out of range for the destination \
             type INT32"
        ))
    })?;
    let mut result_months = (ts_months / bucket_width_months) * bucket_width_months;
    if ts_months < 0 && ts_months % bucket_width_months != 0 {
        result_months = result_months.checked_sub(bucket_width_months).ok_or_else(|| {
            Error::out_of_range(format!(
                "Overflow in subtraction of INT32 ({result_months} - {bucket_width_months})!"
            ))
        })?;
    }
    let mut bucket = add(calendar_p, truncated_origin, Interval::new(result_months, 0, 0))?;
    if ts < bucket {
        bucket = former_occurrence(&mut calendar_p.calendar, bucket, ts)?;
    }
    while ts < bucket {
        bucket = add(
            calendar_p,
            bucket,
            Interval::new(bucket_width_months.wrapping_neg(), 0, 0),
        )?;
    }
    Ok(bucket)
}

/// The bucket of `ts` for a classified width (the `Width*Operator`s); infinite values
/// stay as they are.
fn bucket(
    kind: BucketWidthType,
    bucket_width: Interval,
    ts: Timestamp,
    origin: Timestamp,
    calendar: &mut TzCalendar,
) -> Result<Timestamp> {
    if !ts.is_finite() {
        return Ok(ts);
    }
    match kind {
        BucketWidthType::ConvertibleToMicros => {
            width_convertible_to_micros_common(bucket_width.micros, ts, origin, calendar)
        }
        BucketWidthType::ConvertibleToDays => {
            width_convertible_to_days_common(bucket_width.days, ts, origin, calendar)
        }
        BucketWidthType::ConvertibleToMonths => {
            width_convertible_to_months_common(bucket_width.months, ts, origin, calendar)
        }
        BucketWidthType::Unclassified => Err(Error::not_implemented(
            "Bucket type not implemented for ICU TIME_BUCKET",
        )),
    }
}

/// The default origin of a width class.
fn default_origin(kind: BucketWidthType) -> Timestamp {
    if kind == BucketWidthType::ConvertibleToMonths {
        Timestamp(DEFAULT_ORIGIN_MICROS_2)
    } else {
        Timestamp(DEFAULT_ORIGIN_MICROS_1)
    }
}

/// `BinaryOperator`: classifies the width (with errors) per row.
fn binary_operator(bucket_width: Interval, ts: Timestamp, calendar: &mut TzCalendar) -> Result<Timestamp> {
    let kind = classify_bucket_width_error_throw(bucket_width)?;
    bucket(kind, bucket_width, ts, default_origin(kind), calendar)
}

/// The `Offset*TernaryOperator`s: buckets `ts - offset`, then adds the offset back.
fn offset_bucket(
    kind: BucketWidthType,
    bucket_width: Interval,
    ts: Timestamp,
    offset: Interval,
    calendar: &mut TzCalendar,
) -> Result<Timestamp> {
    if !ts.is_finite() {
        return Ok(ts);
    }
    let shifted = sub_interval(calendar, ts, offset)?;
    let bucketed = bucket(kind, bucket_width, shifted, default_origin(kind), calendar)?;
    add(calendar, bucketed, offset)
}

/// `OffsetTernaryOperator`.
fn offset_operator(
    bucket_width: Interval,
    ts: Timestamp,
    offset: Interval,
    calendar: &mut TzCalendar,
) -> Result<Timestamp> {
    let kind = classify_bucket_width_error_throw(bucket_width)?;
    offset_bucket(kind, bucket_width, ts, offset, calendar)
}

/// `OriginTernaryOperator`: NULL for an infinite origin.
fn origin_operator(
    bucket_width: Interval,
    ts: Timestamp,
    origin: Timestamp,
    calendar: &mut TzCalendar,
) -> Result<Option<Timestamp>> {
    if !origin.is_finite() {
        return Ok(None);
    }
    let kind = classify_bucket_width_error_throw(bucket_width)?;
    bucket(kind, bucket_width, ts, origin, calendar).map(Some)
}

/// `TimeZoneTernaryOperator`: the origin is the default one in time zone `tz`.
fn time_zone_operator(
    bucket_width: Interval,
    ts: Timestamp,
    tz: &[u8],
    calendar: &mut TzCalendar,
    cache: &mut CalendarCache,
) -> Result<Timestamp> {
    cache.set_time_zone(&mut calendar.calendar, tz)?;
    let kind = classify_bucket_width_error_throw(bucket_width)?;
    let origin = from_naive(&mut calendar.calendar, default_origin(kind))?;
    bucket(kind, bucket_width, ts, origin, calendar)
}

/// The calendar of a call in the session's time zone, and the time zones it named so far.
fn calendar_of(state: &mut FunctionState) -> Result<(TzCalendar, &mut CalendarCache)> {
    let info: &BindData = icu_datefunc::bind_data(state.bind_data.as_ref())?;
    let calendar = TzCalendar::new(&info.calendar, &info.cal_setting);
    Ok((
        calendar,
        CalendarCache::of_call(&mut state.local, &info.calendar)?,
    ))
}

/// The calendar of a call in UTC.
fn utc_calendar_of(state: &mut FunctionState) -> Result<TzCalendar> {
    let (mut calendar, cache) = calendar_of(state)?;
    cache.set_time_zone(&mut calendar.calendar, b"UTC")?;
    Ok(calendar)
}

/// The constant interval of a constant vector, `None` if NULL.
fn constant_interval(vector: &Vector) -> Option<Interval> {
    vector.unified::<Interval>().get(0)
}

/// `ICUTimeBucketFunction`.
fn time_bucket_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let mut calendar = utc_calendar_of(state)?;
    let bucket_width_arg = args.column(0);
    if bucket_width_arg.is_constant() {
        let Some(bucket_width) = constant_interval(bucket_width_arg) else {
            *result = Vector::constant_null(LogicalType::TIMESTAMP_TZ);
            return Ok(());
        };
        let kind = classify_bucket_width(bucket_width);
        binary::<Interval, Timestamp, Timestamp>(args, result, |bucket_width, ts, out| {
            *out = if kind == BucketWidthType::Unclassified {
                binary_operator(bucket_width, ts, &mut calendar)?
            } else {
                bucket(kind, bucket_width, ts, default_origin(kind), &mut calendar)?
            };
            Ok(true)
        })
    } else {
        binary::<Interval, Timestamp, Timestamp>(args, result, |bucket_width, ts, out| {
            *out = binary_operator(bucket_width, ts, &mut calendar)?;
            Ok(true)
        })
    }
}

/// `ICUTimeBucketOffsetFunction`.
fn time_bucket_offset_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let mut calendar = utc_calendar_of(state)?;
    let bucket_width_arg = args.column(0);
    if bucket_width_arg.is_constant() {
        let Some(bucket_width) = constant_interval(bucket_width_arg) else {
            *result = Vector::constant_null(LogicalType::TIMESTAMP_TZ);
            return Ok(());
        };
        let kind = classify_bucket_width(bucket_width);
        ternary::<Interval, Timestamp, Interval, Timestamp>(args, result, |bucket_width, ts, offset, out| {
            *out = if kind == BucketWidthType::Unclassified {
                offset_operator(bucket_width, ts, offset, &mut calendar)?
            } else {
                offset_bucket(kind, bucket_width, ts, offset, &mut calendar)?
            };
            Ok(true)
        })
    } else {
        ternary::<Interval, Timestamp, Interval, Timestamp>(args, result, |bucket_width, ts, offset, out| {
            *out = offset_operator(bucket_width, ts, offset, &mut calendar)?;
            Ok(true)
        })
    }
}

/// `ICUTimeBucketOffsetFunction<timestamp_tz_ns_t>`: with a constant bucket width the
/// timestamps are truncated to microseconds. With a varying one DuckDB 2.0.1 reads the
/// nanosecond counts as if they were microseconds, and its tests record those results.
fn time_bucket_offset_rows_ns(
    args: &DataChunk,
    state: &mut FunctionState,
    result: &mut Vector,
) -> Result<()> {
    if args.column(0).is_constant() {
        let args = icu_datefunc::trunc_ns_args(args, &[1])?;
        return time_bucket_offset_rows(&args, state, result);
    }
    let columns = vec![
        args.column(0).clone(),
        args.column(1).clone().reinterpret(LogicalType::TIMESTAMP_TZ)?,
        args.column(2).clone(),
    ];
    time_bucket_offset_rows(&DataChunk::new(columns, args.len()), state, result)
}

/// `ICUTimeBucketOriginFunction`.
fn time_bucket_origin_rows(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let mut calendar = utc_calendar_of(state)?;
    let bucket_width_arg = args.column(0);
    let origin_arg = args.column(2);
    if bucket_width_arg.is_constant() && origin_arg.is_constant() {
        let origin = origin_arg.unified::<Timestamp>().get(0);
        let (Some(bucket_width), Some(origin)) = (constant_interval(bucket_width_arg), origin) else {
            *result = Vector::constant_null(LogicalType::TIMESTAMP_TZ);
            return Ok(());
        };
        if !origin.is_finite() {
            *result = Vector::constant_null(LogicalType::TIMESTAMP_TZ);
            return Ok(());
        }
        let kind = classify_bucket_width(bucket_width);
        ternary::<Interval, Timestamp, Timestamp, Timestamp>(args, result, |bucket_width, ts, origin, out| {
            if kind == BucketWidthType::Unclassified {
                match origin_operator(bucket_width, ts, origin, &mut calendar)? {
                    Some(value) => {
                        *out = value;
                        Ok(true)
                    }
                    None => Ok(false),
                }
            } else {
                *out = bucket(kind, bucket_width, ts, origin, &mut calendar)?;
                Ok(true)
            }
        })
    } else {
        ternary::<Interval, Timestamp, Timestamp, Timestamp>(args, result, |bucket_width, ts, origin, out| {
            match origin_operator(bucket_width, ts, origin, &mut calendar)? {
                Some(value) => {
                    *out = value;
                    Ok(true)
                }
                None => Ok(false),
            }
        })
    }
}

/// `ICUTimeBucketTimeZoneFunction`.
fn time_bucket_time_zone_rows(
    args: &DataChunk,
    state: &mut FunctionState,
    result: &mut Vector,
) -> Result<()> {
    let (mut calendar, cache) = calendar_of(state)?;
    let count = args.len();
    let bucket_width_arg = args.column(0);
    let tz_arg = addressable(args.column(2), count);
    if bucket_width_arg.is_constant() && tz_arg.is_constant() {
        let tz = str_at(&tz_arg, 0);
        let (Some(bucket_width), Some(tz)) = (constant_interval(bucket_width_arg), tz) else {
            *result = Vector::constant_null(LogicalType::TIMESTAMP_TZ);
            return Ok(());
        };
        cache.set_time_zone(&mut calendar.calendar, tz)?;
        let kind = classify_bucket_width(bucket_width);
        if kind == BucketWidthType::Unclassified {
            return ternary::<Interval, Timestamp, Str, Timestamp>(
                args,
                result,
                |bucket_width, ts, tz, out| {
                    *out = time_zone_operator(bucket_width, ts, tz, &mut calendar, cache)?;
                    Ok(true)
                },
            );
        }
        let origin = from_naive(&mut calendar.calendar, default_origin(kind))?;
        let columns = DataChunk::new(vec![args.column(0).clone(), args.column(1).clone()], count);
        binary::<Interval, Timestamp, Timestamp>(&columns, result, |bucket_width, ts, out| {
            *out = bucket(kind, bucket_width, ts, origin, &mut calendar)?;
            Ok(true)
        })
    } else {
        ternary::<Interval, Timestamp, Str, Timestamp>(args, result, |bucket_width, ts, tz, out| {
            *out = time_zone_operator(bucket_width, ts, tz, &mut calendar, cache)?;
            Ok(true)
        })
    }
}

/// `ICUTimeBucket::AddTimeBucketFunction`.
pub(crate) fn time_bucket_functions() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("time_bucket");
    let tstz = || LogicalType::TIMESTAMP_TZ;
    set.add(
        ScalarFunction::new(
            "time_bucket",
            vec![LogicalType::INTERVAL, tstz()],
            tstz(),
            time_bucket_rows,
        )
        .with_bind(icu_datefunc::bind),
    );
    set.add(
        ScalarFunction::new(
            "time_bucket",
            vec![LogicalType::INTERVAL, tstz(), LogicalType::INTERVAL],
            tstz(),
            time_bucket_offset_rows,
        )
        .with_bind(icu_datefunc::bind),
    );
    set.add(
        ScalarFunction::new(
            "time_bucket",
            vec![LogicalType::INTERVAL, tstz(), tstz()],
            tstz(),
            time_bucket_origin_rows,
        )
        .with_bind(icu_datefunc::bind),
    );
    set.add(
        ScalarFunction::new(
            "time_bucket",
            vec![LogicalType::INTERVAL, tstz(), LogicalType::VARCHAR],
            tstz(),
            time_bucket_time_zone_rows,
        )
        .with_bind(icu_datefunc::bind),
    );
    let tstz_ns = || LogicalType::TIMESTAMP_TZ_NS;
    for (arguments, kernel) in [
        (
            vec![LogicalType::INTERVAL, tstz_ns()],
            time_bucket_rows_ns as ScalarKernel,
        ),
        (
            vec![LogicalType::INTERVAL, tstz_ns(), LogicalType::INTERVAL],
            time_bucket_offset_rows_ns,
        ),
        (
            vec![LogicalType::INTERVAL, tstz_ns(), tstz()],
            time_bucket_origin_rows_ns,
        ),
        (
            vec![LogicalType::INTERVAL, tstz_ns(), LogicalType::VARCHAR],
            time_bucket_time_zone_rows_ns,
        ),
    ] {
        set.add(ScalarFunction::new("time_bucket", arguments, tstz(), kernel).with_bind(icu_datefunc::bind));
    }
    set.fallible().with_stability(Stability::ConsistentWithinQuery)
}

/// A scalar kernel.
type ScalarKernel = fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()>;

icu_datefunc::ns_kernel!(time_bucket_rows_ns, time_bucket_rows, [1]);
icu_datefunc::ns_kernel!(time_bucket_origin_rows_ns, time_bucket_origin_rows, [1]);
icu_datefunc::ns_kernel!(time_bucket_time_zone_rows_ns, time_bucket_time_zone_rows, [1]);
