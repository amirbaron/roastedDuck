//! DuckDB's `icu-timezone.cpp`: `pg_timezone_names()`, `timezone(tz, value)` (`AT TIME
//! ZONE`), `current_localtimestamp()` / `current_localtime()`, and the casts between naive
//! timestamps and TIMESTAMP WITH TIME ZONE and to TIME WITH TIME ZONE.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::cast::executor::{RowError, addressable, cast_rows};
use roastedduck_function::cast::{BindCastFn, BoundCastInfo, CastFunctionSet};
use roastedduck_function::{
    BindInput, FunctionClient, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet, Stability,
    TableFunction, TableFunctionBindOutput, TableFunctionSet,
};
use roastedduck_functions::scalar::executor::{Str, binary, str_at, unary};
use roastedduck_functions::temporal::{time_add_interval, time_tz_normalized_micros};
use roastedduck_types::{
    DataChunk, Date, Interval, LogicalType, LogicalTypeId, Time, TimeTz, Timestamp, Value, Vector,
    implicit_cast_cost, timestamp as ts,
};

use crate::datetime::{Calendar, TimeZone, field};
use crate::icu_datefunc::{
    self, BindData, CalendarCache, CalendarPtr, MICROS_PER_MSEC, extract_field, set_time, time_tz_offset,
    try_time_tz_offset,
};

// ---------------------------------------------------------------------- pg_timezone_names

/// `ICUTimeZoneFunction`: every zone with its abbreviation and its offset now.
fn time_zone_rows(output: &mut DataChunk) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    let ids = TimeZone::available_ids();
    let mut names = Vec::with_capacity(ids.len());
    let mut abbrevs = Vec::with_capacity(ids.len());
    let mut offsets = Vec::with_capacity(ids.len());
    let mut is_dst = Vec::with_capacity(ids.len());
    for &long_id in ids.iter().take(STANDARD_VECTOR_SIZE) {
        // We don't have the zone tree for determining abbreviated names, so the SHORT name
        // is the shortest, lexicographically first equivalent TZ without a slash.
        let short_id = TimeZone::equivalent_ids(long_id)
            .filter(|id| !id.contains('/'))
            .chain([long_id])
            .min_by_key(|id| (id.len(), *id))
            .unwrap_or(long_id);
        let zone = TimeZone::try_create(long_id)
            .ok_or_else(|| Error::internal(format!("Unknown time zone '{long_id}'")))?;
        let offset = zone.offsets(now);
        names.push(Value::varchar(long_id));
        abbrevs.push(Value::varchar(short_id));
        // What PG reports is the total offset for today, which is the "raw" offset plus the
        // DST offset.
        let total = i64::from(offset.total());
        offsets.push(Value::interval(Interval::from_micros(total * MICROS_PER_MSEC)));
        is_dst.push(Value::boolean(offset.dst != 0));
    }
    let count = names.len();
    output.set_columns(
        vec![
            column_of(&LogicalType::VARCHAR, &names)?,
            column_of(&LogicalType::VARCHAR, &abbrevs)?,
            column_of(&LogicalType::INTERVAL, &offsets)?,
            column_of(&LogicalType::BOOLEAN, &is_dst)?,
        ],
        count,
    );
    Ok(())
}

/// A flat vector holding `values`.
pub(crate) fn column_of(ty: &LogicalType, values: &[Value]) -> Result<Vector> {
    let mut vector = Vector::flat(ty.clone(), values.len());
    for (row, value) in values.iter().enumerate() {
        vector.set_value(row, value)?;
    }
    Ok(vector)
}

/// `pg_timezone_names()`.
pub(crate) fn pg_timezone_names() -> TableFunctionSet {
    let function = TableFunction::new("pg_timezone_names", vec![])
        .with_bind(|_| {
            Ok(TableFunctionBindOutput {
                return_types: vec![
                    LogicalType::VARCHAR,
                    LogicalType::VARCHAR,
                    LogicalType::INTERVAL,
                    LogicalType::BOOLEAN,
                ],
                names: vec![
                    "name".to_owned().into(),
                    "abbrev".into(),
                    "utc_offset".into(),
                    "is_dst".into(),
                ],
                bind_data: None,
            })
        })
        .with_scan(|_, _, state, output| {
            if state.position > 0 {
                output.set_columns(
                    vec![
                        Vector::flat(LogicalType::VARCHAR, 0),
                        Vector::flat(LogicalType::VARCHAR, 0),
                        Vector::flat(LogicalType::INTERVAL, 0),
                        Vector::flat(LogicalType::BOOLEAN, 0),
                    ],
                    0,
                );
                return Ok(false);
            }
            state.position = 1;
            time_zone_rows(output)?;
            Ok(true)
        });
    let mut set = TableFunctionSet::new("pg_timezone_names");
    set.add(function);
    set
}

// ---------------------------------------------------------------------- naive <-> instant

/// `ICUFromNaiveTimestamp::SetTimeParts`: pushes the parts of the local `naive` timestamp into
/// the calendar, returning the microseconds below its millisecond (`GetMicrosPart`).
fn set_time_parts(calendar: &mut Calendar, naive: Timestamp) -> Result<u64> {
    let (local_date, local_time) = naive
        .to_datetime()
        .ok_or_else(|| Error::conversion("Date out of range in timestamp conversion"))?;
    let (year, mm, dd) = local_date.to_ymd();
    let (hr, mn, secs, frac) = local_time.to_hms_micros();
    let millis = frac / MICROS_PER_MSEC as i32;

    calendar.set(field::YEAR, year);
    calendar.set(field::MONTH, mm - 1);
    calendar.set(field::DATE, dd);
    calendar.set(field::HOUR_OF_DAY, hr);
    calendar.set(field::MINUTE, mn);
    calendar.set(field::SECOND, secs);
    calendar.set(field::MILLISECOND, millis);
    Ok((frac % MICROS_PER_MSEC as i32) as u64)
}

/// `ICUFromNaiveTimestamp::TryOperation` (`timestamp_t`): the instant of the local `naive`
/// timestamp in the calendar's time zone, or the error text of a failure.
pub(crate) fn try_from_naive(
    calendar: &mut Calendar,
    naive: Timestamp,
) -> Result<std::result::Result<Timestamp, String>> {
    if !naive.is_finite() {
        return Ok(Ok(naive));
    }
    let micros = set_time_parts(calendar, naive)?;
    Ok(icu_datefunc::try_get_time(calendar, micros)
        .ok_or_else(|| "ICU date overflows timestamp range".to_owned()))
}

/// `ICUFromNaiveTimestamp::TryOperation` (`timestamp_ns_t`): the nanosecond instant of a local
/// nanosecond timestamp.
fn try_from_naive_ns(calendar: &mut Calendar, naive: i64) -> Result<std::result::Result<i64, String>> {
    if !Timestamp::is_finite_raw(naive) {
        return Ok(Ok(naive));
    }
    let nanos = (naive % Interval::NANOS_PER_MICRO) as i32;
    let micros = Timestamp(naive / Interval::NANOS_PER_MICRO);
    Ok(match try_from_naive(calendar, micros)? {
        Ok(instant) => instant
            .to_timestamp_ns(nanos)
            .ok_or_else(|| "ICU date overflows timestamp_ns range".to_owned()),
        Err(error) => Err(error),
    })
}

/// `ICUFromNaiveTimestamp::Operation`: the instant of the local `naive` timestamp in the
/// calendar's time zone.
pub(crate) fn from_naive(calendar: &mut Calendar, naive: Timestamp) -> Result<Timestamp> {
    try_from_naive(calendar, naive)?.map_err(Error::conversion)
}

/// `ICUFromNaiveTimestamp::Operation` (`timestamp_ns_t`).
pub(crate) fn from_naive_ns(calendar: &mut Calendar, naive: i64) -> Result<i64> {
    try_from_naive_ns(calendar, naive)?.map_err(Error::conversion)
}

/// `ICUToNaiveTimestamp::TryOperation` (`timestamp_tz_t`): the local timestamp of `instant` in
/// the calendar's time zone, or the error text of a failure.
fn try_to_naive(
    calendar: &mut Calendar,
    instant: Timestamp,
) -> Result<std::result::Result<Timestamp, String>> {
    if !instant.is_finite() {
        return Ok(Ok(instant));
    }
    // Extract the time zone parts
    let mut micros = set_time(calendar, instant) as i32;
    let era = extract_field(calendar, field::ERA)?;
    let year = extract_field(calendar, field::YEAR)?;
    let mm = extract_field(calendar, field::MONTH)? + 1;
    let dd = extract_field(calendar, field::DATE)?;

    let yyyy = if era != 0 { year } else { -year + 1 };
    let Some(local_date) = Date::from_ymd(yyyy, mm, dd) else {
        return Ok(Err("Unable to convert TIMESTAMPTZ to local date".to_owned()));
    };

    let hr = extract_field(calendar, field::HOUR_OF_DAY)?;
    let mn = extract_field(calendar, field::MINUTE)?;
    let secs = extract_field(calendar, field::SECOND)?;
    let millis = extract_field(calendar, field::MILLISECOND)?;

    micros += millis * MICROS_PER_MSEC as i32;
    let local_time = Time::from_hms_micros(hr, mn, secs, micros);

    Ok(Timestamp::from_datetime(local_date, local_time)
        .ok_or_else(|| "Unable to convert TIMESTAMPTZ to local TIMESTAMP".to_owned()))
}

/// `ICUToNaiveTimestamp::TryOperation` (`timestamp_tz_ns_t`).
fn try_to_naive_ns(calendar: &mut Calendar, instant: i64) -> Result<std::result::Result<i64, String>> {
    if !Timestamp::is_finite_raw(instant) {
        return Ok(Ok(instant));
    }
    let nanos = (instant % Interval::NANOS_PER_MICRO) as i32;
    let micros = Timestamp(instant / Interval::NANOS_PER_MICRO);
    Ok(match try_to_naive(calendar, micros)? {
        Ok(naive) => naive
            .to_timestamp_ns(nanos)
            .ok_or_else(|| "ICU date overflows timestamp_ns range".to_owned()),
        Err(error) => Err(error),
    })
}

/// `ICUToNaiveTimestamp::Operation`: the local timestamp of `instant` in the calendar's
/// time zone.
pub(crate) fn to_naive(calendar: &mut Calendar, instant: Timestamp) -> Result<Timestamp> {
    try_to_naive(calendar, instant)?.map_err(Error::conversion)
}

/// `ICUToNaiveTimestamp::Operation` (`timestamp_tz_ns_t`).
pub(crate) fn to_naive_ns(calendar: &mut Calendar, instant: i64) -> Result<i64> {
    try_to_naive_ns(calendar, instant)?.map_err(Error::conversion)
}

/// `ICUDateFunc::BindCastData`: the bind data of the connection's settings.
fn cast_bind_data(casts: &CastFunctionSet) -> Result<Option<Arc<BindData>>> {
    casts
        .client()
        .map(|client| BindData::from_client(client).map(Arc::new))
        .transpose()
}

/// Whether `disable_timestamptz_casts` is set for the connection.
fn timestamptz_casts_disabled(client: &FunctionClient) -> bool {
    client
        .settings()
        .and_then(|settings| settings.current_setting("disable_timestamptz_casts").ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// The DuckDB name of a type id (`LogicalTypeIdToString`).
pub(crate) fn type_id_name(id: LogicalTypeId) -> &'static str {
    match id {
        LogicalTypeId::Timestamp => "TIMESTAMP",
        LogicalTypeId::TimestampMs => "TIMESTAMP_MS",
        LogicalTypeId::TimestampNs => "TIMESTAMP_NS",
        LogicalTypeId::TimestampSec => "TIMESTAMP_S",
        LogicalTypeId::Date => "DATE",
        LogicalTypeId::TimestampTz => "TIMESTAMP WITH TIME ZONE",
        LogicalTypeId::TimestampTzNs => "TIMESTAMPTZ_NS",
        _ => "UNKNOWN",
    }
}

/// The units per second of a naive timestamp source or target (`SRC::PRECISION`).
fn naive_precision(id: LogicalTypeId) -> Option<i64> {
    Some(match id {
        LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz => ts::US_PRECISION,
        LogicalTypeId::TimestampMs => ts::MS_PRECISION,
        LogicalTypeId::TimestampNs | LogicalTypeId::TimestampTzNs => ts::NS_PRECISION,
        LogicalTypeId::TimestampSec => ts::SEC_PRECISION,
        _ => return None,
    })
}

/// `CastExceptionText<SRC, NAIVE>` of a naive source value that does not fit the target's
/// precision (`ConvertToString` of `timestamp_sec_t`/`timestamp_ms_t` is an internal error).
fn naive_cast_exception(source: LogicalTypeId, value: i64) -> RowError {
    let mut text = Vec::new();
    let rendered = match source {
        LogicalTypeId::Date => {
            Date(value as i32).write_to(&mut text);
            Ok(())
        }
        LogicalTypeId::Timestamp => Timestamp(value).write_to(&mut text),
        LogicalTypeId::TimestampNs => Timestamp::write_ns_to(value, &mut text),
        _ => return RowError::Fatal(Error::internal("Unrecognized type for ConvertToString INT64")),
    };
    if let Err(error) = rendered {
        return RowError::Fatal(error);
    }
    let physical = if source == LogicalTypeId::Date {
        "INT32"
    } else {
        "INT64"
    };
    RowError::Invalid(format!(
        "Type {physical} with value {} can't be cast to the destination type INT64",
        String::from_utf8_lossy(&text)
    ))
}

/// `ICUFromNaiveTimestamp::BindCastFromNaive` and `CastFromNaive<SRC, DST>`: the source is
/// first cast to a naive timestamp of the target's precision (`TryCast`), then shifted into
/// the calendar's zone; both failures are row errors, so `TRY_CAST` yields NULL.
fn bind_cast_from_naive(
    casts: &CastFunctionSet,
    source: &LogicalType,
    target: &LogicalType,
) -> Result<Option<BoundCastInfo>> {
    let Some(client) = casts.client() else {
        return Ok(None);
    };
    if timestamptz_casts_disabled(client) {
        return Err(Error::binder(
            "Casting from TIMESTAMP to TIMESTAMP WITH TIME ZONE without an explicit time zone has been disabled  - \
             use \"AT TIME ZONE ...\"",
        ));
    }
    let Some(info) = cast_bind_data(casts)? else {
        return Ok(None);
    };
    let source_id = source.id();
    if !matches!(
        source_id,
        LogicalTypeId::Timestamp
            | LogicalTypeId::TimestampMs
            | LogicalTypeId::TimestampNs
            | LogicalTypeId::TimestampSec
            | LogicalTypeId::Date
    ) {
        return Err(Error::internal(format!(
            "Type {} not handled in BindCastFromNaive",
            type_id_name(source_id)
        )));
    }
    let Some(target_precision) = naive_precision(target.id()) else {
        return Err(Error::internal(format!(
            "Type {} not handled in BindCastFromNaiveType",
            type_id_name(target.id())
        )));
    };
    let source_precision = naive_precision(source_id);
    Ok(Some(BoundCastInfo::new(move |input, result, count, params| {
        let mut calendar: CalendarPtr = info.calendar.clone();
        let input = addressable(input, count);
        let raw: Vec<i64> = if source_id == LogicalTypeId::Date {
            input
                .values::<Date>()
                .iter()
                .map(|date| i64::from(date.0))
                .collect()
        } else {
            input.values::<i64>().to_vec()
        };
        cast_rows::<i64>(&input, result, count, params, |slot| {
            let value = raw[slot];
            // `TryCast::Operation(input, naive)` at the target's precision.
            let naive = match source_precision {
                Some(precision) => ts::cast_precision(value, precision, target_precision),
                None => Timestamp::from_date(Date(value as i32))
                    .and_then(|us| ts::cast_precision(us.0, ts::US_PRECISION, target_precision)),
            }
            .ok_or_else(|| naive_cast_exception(source_id, value))?;
            let shifted = if target_precision == ts::NS_PRECISION {
                try_from_naive_ns(&mut calendar, naive)
            } else {
                try_from_naive(&mut calendar, Timestamp(naive)).map(|r| r.map(|t| t.0))
            };
            shifted.map_err(RowError::Fatal)?.map_err(RowError::Invalid)
        })
    })))
}

/// `ICUToNaiveTimestamp::BindCastToNaive` and `CastToNaive<SRC, DST>`: the instant is shifted
/// to a naive timestamp of its own precision, then cast to the target's precision.
fn bind_cast_to_naive(
    casts: &CastFunctionSet,
    source: &LogicalType,
    target: &LogicalType,
) -> Result<Option<BoundCastInfo>> {
    let Some(client) = casts.client() else {
        return Ok(None);
    };
    if timestamptz_casts_disabled(client) {
        return Err(Error::binder(format!(
            "Casting from TIMESTAMP WITH TIME ZONE to {} without an explicit time zone has been disabled  - use \
             \"AT TIME ZONE ...\"",
            type_id_name(target.id())
        )));
    }
    let Some(info) = cast_bind_data(casts)? else {
        return Ok(None);
    };
    let source_precision = match source.id() {
        LogicalTypeId::TimestampTz => ts::US_PRECISION,
        LogicalTypeId::TimestampTzNs => ts::NS_PRECISION,
        other => {
            return Err(Error::internal(format!(
                "Type {} not handled in BindCastToNaive",
                type_id_name(other)
            )));
        }
    };
    let Some(target_precision) = naive_precision(target.id()) else {
        return Err(Error::internal(format!(
            "Type {} not handled in BindCastToNaive",
            type_id_name(target.id())
        )));
    };
    Ok(Some(BoundCastInfo::new(move |input, result, count, params| {
        let mut calendar: CalendarPtr = info.calendar.clone();
        let input = addressable(input, count);
        let values = input.values::<i64>();
        cast_rows::<i64>(&input, result, count, params, |slot| {
            let naive = if source_precision == ts::NS_PRECISION {
                try_to_naive_ns(&mut calendar, values[slot])
            } else {
                try_to_naive(&mut calendar, Timestamp(values[slot])).map(|r| r.map(|t| t.0))
            };
            let naive = naive.map_err(RowError::Fatal)?.map_err(RowError::Invalid)?;
            ts::cast_precision(naive, source_precision, target_precision).ok_or_else(|| {
                RowError::Invalid("Could not convert Timestamp to higher precision.".to_owned())
            })
        })
    })))
}

// ---------------------------------------------------------------------- TIMETZ

/// `ICUToTimeTZ::Operation`: `timetz` moved to the calendar's offset.
pub(crate) fn to_time_tz_operation(calendar: &mut Calendar, timetz: TimeTz) -> Result<TimeTz> {
    // Normalise to +00:00, add TZ offset, then set offset to TZ
    let time = Time(time_tz_normalized_micros(timetz));
    let offset = time_tz_offset(calendar)?;
    let (time, _) = time_add_interval(
        time,
        Interval::new(0, 0, i64::from(offset) * Interval::MICROS_PER_SEC),
    );
    Ok(TimeTz::new(time, offset))
}

/// `ICUToTimeTZ::ToTimeTZ`: the local time and offset of `instant`.
pub(crate) fn to_time_tz(
    calendar: &mut Calendar,
    instant: Timestamp,
) -> std::result::Result<TimeTz, RowError> {
    if !instant.is_finite() {
        return Err(RowError::Invalid(
            "Can't get TIME of infinite TIMESTAMP".to_owned(),
        ));
    }
    // Time in current TZ
    let mut micros = set_time(calendar, instant) as i32;
    let mut part = |field| extract_field(calendar, field).map_err(RowError::Fatal);
    let hour = part(field::HOUR_OF_DAY)?;
    let minute = part(field::MINUTE)?;
    let second = part(field::SECOND)?;
    micros += part(field::MILLISECOND)? * MICROS_PER_MSEC as i32;
    if !Time::is_valid_hms(hour, minute, second, micros) {
        return Err(RowError::Null);
    }
    let time = Time::from_hms_micros(hour, minute, second, micros);

    // Offset in current TZ
    let offset = try_time_tz_offset(calendar)
        .map_err(RowError::Fatal)?
        .map_err(RowError::Invalid)?;
    Ok(TimeTz::new(time, offset))
}

/// `ICUToTimeTZ::BindCastToTimeTZ`.
fn bind_cast_to_time_tz(
    casts: &CastFunctionSet,
    _source: &LogicalType,
    _target: &LogicalType,
) -> Result<Option<BoundCastInfo>> {
    let Some(info) = cast_bind_data(casts)? else {
        return Ok(None);
    };
    Ok(Some(BoundCastInfo::new(move |source, result, count, params| {
        let mut calendar: CalendarPtr = info.calendar.clone();
        let source = addressable(source, count);
        let values = source.values::<Timestamp>();
        cast_rows::<TimeTz>(&source, result, count, params, |slot| {
            to_time_tz(&mut calendar, values[slot])
        })
    })))
}

/// `ICUToTimeTZ::BindCastFromTime`: a TIME takes the session time zone's current UTC
/// offset (with DST), as a TIMETZ string without an offset does
/// (`ICUStrptime::VarcharToTimeTZ`), so `'00:00:00'::TIME::TIMETZ` equals
/// `'00:00:00'::TIMETZ`.
fn bind_cast_from_time(
    casts: &CastFunctionSet,
    _source: &LogicalType,
    _target: &LogicalType,
) -> Result<Option<BoundCastInfo>> {
    let Some(info) = cast_bind_data(casts)? else {
        return Ok(None);
    };
    Ok(Some(BoundCastInfo::new(move |source, result, count, params| {
        let mut calendar: CalendarPtr = info.calendar.clone();
        let offset = try_time_tz_offset(&mut calendar)?;
        let source = addressable(source, count);
        let values = source.values::<Time>();
        cast_rows::<TimeTz>(&source, result, count, params, |slot| {
            let offset = offset.clone().map_err(RowError::Invalid)?;
            Ok(TimeTz::new(values[slot], offset))
        })
    })))
}

/// Registers the casts of `icu-timezone.cpp` (`ICUFromNaiveTimestamp::AddCasts`,
/// `ICUToNaiveTimestamp::AddCasts`, `ICUToTimeTZ::AddCasts`).
pub(crate) fn add_casts(casts: &mut CastFunctionSet) {
    let from_naive: BindCastFn = Arc::new(bind_cast_from_naive);
    for (source, target) in [
        (LogicalType::TIMESTAMP, LogicalType::TIMESTAMP_TZ),
        (LogicalType::TIMESTAMP_MS, LogicalType::TIMESTAMP_TZ),
        (LogicalType::TIMESTAMP_NS, LogicalType::TIMESTAMP_TZ),
        (LogicalType::TIMESTAMP_NS, LogicalType::TIMESTAMP_TZ_NS),
        (LogicalType::TIMESTAMP_S, LogicalType::TIMESTAMP_TZ),
        (LogicalType::DATE, LogicalType::TIMESTAMP_TZ),
    ] {
        let cost = implicit_cast_cost(&source, &target);
        casts.register_bind_function(source, target, Arc::clone(&from_naive), cost);
    }
    let to_naive: BindCastFn = Arc::new(bind_cast_to_naive);
    for (source, target) in [
        (LogicalType::TIMESTAMP_TZ, LogicalType::TIMESTAMP),
        (LogicalType::TIMESTAMP_TZ, LogicalType::TIMESTAMP_MS),
        (LogicalType::TIMESTAMP_TZ, LogicalType::TIMESTAMP_NS),
        (LogicalType::TIMESTAMP_TZ, LogicalType::TIMESTAMP_S),
        (LogicalType::TIMESTAMP_TZ_NS, LogicalType::TIMESTAMP),
        (LogicalType::TIMESTAMP_TZ_NS, LogicalType::TIMESTAMP_NS),
    ] {
        let cost = implicit_cast_cost(&source, &target);
        casts.register_bind_function(source, target, Arc::clone(&to_naive), cost);
    }
    let cost = implicit_cast_cost(&LogicalType::TIMESTAMP_TZ, &LogicalType::TIME_TZ);
    casts.register_bind_function(
        LogicalType::TIMESTAMP_TZ,
        LogicalType::TIME_TZ,
        Arc::new(bind_cast_to_time_tz),
        cost,
    );
    let cost = implicit_cast_cost(&LogicalType::TIME, &LogicalType::TIME_TZ);
    casts.register_bind_function(
        LogicalType::TIME,
        LogicalType::TIME_TZ,
        Arc::new(bind_cast_from_time),
        cost,
    );
}

// ---------------------------------------------------------------------- timezone()

/// The operation `timezone(tz, value)` applies on the calendar of the time zone.
type TimeZoneOp<S, D> = fn(&mut Calendar, S) -> Result<D>;

/// `ICUTimeZoneFunc::Execute`. Infinite values stay infinite without the zone being looked
/// up, unless it is constant.
fn time_zone_execute<S, D>(
    args: &DataChunk,
    state: &mut FunctionState,
    result: &mut Vector,
    op: TimeZoneOp<S, D>,
    infinite: fn(S) -> Option<D>,
) -> Result<()>
where
    S: roastedduck_types::NativeType + Copy,
    D: roastedduck_types::NativeType + Copy + Default,
{
    let info: &BindData = icu_datefunc::bind_data(state.bind_data.as_ref())?;
    let cache = CalendarCache::of_call(&mut state.local, &info.calendar)?;

    // Two cases: constant TZ, variable TZ
    let tz_vec = args.column(0);
    if tz_vec.is_constant() {
        let Some(tz_id) = str_at(tz_vec, 0) else {
            *result = Vector::constant_null(result.logical_type().clone());
            return Ok(());
        };
        let calendar = cache.calendar(tz_id)?;
        let columns = DataChunk::new(vec![args.column(1).clone()], args.len());
        unary::<S, D>(&columns, result, |value, out| {
            *out = op(calendar, value)?;
            Ok(true)
        })
    } else {
        binary::<Str, S, D>(args, result, |tz_id, value, out| {
            *out = match infinite(value) {
                Some(value) => value,
                None => op(cache.calendar(tz_id)?, value)?,
            };
            Ok(true)
        })
    }
}

/// The infinities of a microsecond timestamp.
fn infinite_timestamp(value: Timestamp) -> Option<Timestamp> {
    (!value.is_finite()).then_some(value)
}

/// The infinities of a nanosecond timestamp.
fn infinite_timestamp_ns(value: i64) -> Option<i64> {
    (!Timestamp::is_finite_raw(value)).then_some(value)
}

/// The infinities of a date, as timestamps.
fn infinite_date(value: Date) -> Option<Timestamp> {
    if value == Date::INFINITY {
        Some(Timestamp::INFINITY)
    } else if value == Date::NEG_INFINITY {
        Some(Timestamp::NEG_INFINITY)
    } else {
        None
    }
}

/// `ICUFromNaiveTimestamp::Operation(Calendar *, date_t)`: the instant of the date's midnight
/// in the calendar's zone.
fn from_naive_date(calendar: &mut Calendar, date: Date) -> Result<Timestamp> {
    if let Some(infinity) = infinite_date(date) {
        return Ok(infinity);
    }
    let naive = Timestamp::from_date(date)
        .ok_or_else(|| Error::conversion("Date and time not in timestamp range"))?;
    from_naive(calendar, naive)
}

/// `timezone(tz, value)` for naive timestamps, instants, TIMETZ and dates
/// (`ICUTimeZoneFunc::AddFunction`).
pub(crate) fn timezone_functions() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("timezone");
    let mut add = |source: LogicalType, target: LogicalType, kernel: ScalarKernel| {
        set.add(
            ScalarFunction::new("timezone", vec![LogicalType::VARCHAR, source], target, kernel)
                .with_bind(icu_datefunc::bind),
        );
    };
    add(
        LogicalType::TIMESTAMP,
        LogicalType::TIMESTAMP_TZ,
        |args, state, result| time_zone_execute(args, state, result, from_naive, infinite_timestamp),
    );
    add(
        LogicalType::TIMESTAMP_TZ,
        LogicalType::TIMESTAMP,
        |args, state, result| time_zone_execute(args, state, result, to_naive, infinite_timestamp),
    );
    add(
        LogicalType::TIME_TZ,
        LogicalType::TIME_TZ,
        |args, state, result| time_zone_execute(args, state, result, to_time_tz_operation, |_| None),
    );
    add(
        LogicalType::TIMESTAMP_NS,
        LogicalType::TIMESTAMP_TZ_NS,
        |args, state, result| time_zone_execute(args, state, result, from_naive_ns, infinite_timestamp_ns),
    );
    add(
        LogicalType::TIMESTAMP_TZ_NS,
        LogicalType::TIMESTAMP_NS,
        |args, state, result| time_zone_execute(args, state, result, to_naive_ns, infinite_timestamp_ns),
    );
    add(
        LogicalType::DATE,
        LogicalType::TIMESTAMP_TZ,
        |args, state, result| time_zone_execute(args, state, result, from_naive_date, infinite_date),
    );
    set.fallible().with_stability(Stability::ConsistentWithinQuery)
}

/// A scalar kernel.
type ScalarKernel = fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()>;

// ---------------------------------------------------------------------- local now

/// `ICULocalTimestampFunc::BindDataNow`: the calendar and the transaction's start.
#[derive(Debug)]
struct BindDataNow {
    data: BindData,
    now: Timestamp,
}

impl FunctionData for BindDataNow {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn equals(&self, other: &dyn FunctionData) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self.now == other.now && self.data.equals(&other.data))
    }
}

/// `ICULocalTimestampFunc::BindNow`.
fn bind_now(_function: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    Ok(Some(Arc::new(BindDataNow {
        data: BindData::from_client(input.client)?,
        now: Timestamp(input.client.transaction_start_micros()),
    })))
}

/// `ICULocalTimestampFunc::GetLocalTimestamp`.
fn local_timestamp(state: &FunctionState) -> Result<Timestamp> {
    let info: &BindDataNow = icu_datefunc::bind_data(state.bind_data.as_ref())?;
    let mut calendar: CalendarPtr = info.data.calendar.clone();
    to_naive(&mut calendar, info.now)
}

/// `current_localtimestamp()` and `current_localtime()`.
pub(crate) fn local_now_functions() -> Vec<ScalarFunctionSet> {
    let timestamp = ScalarFunction::new(
        "current_localtimestamp",
        vec![],
        LogicalType::TIMESTAMP,
        |_, state, result| {
            let value = local_timestamp(state)?;
            *result = Vector::constant(&Value::timestamp(value))?;
            Ok(())
        },
    )
    .with_bind(bind_now);
    let mut timestamp_set = ScalarFunctionSet::new("current_localtimestamp");
    timestamp_set.add(timestamp);

    let time = ScalarFunction::new(
        "current_localtime",
        vec![],
        LogicalType::TIME,
        |_, state, result| {
            let local = local_timestamp(state)?;
            *result = Vector::constant(&Value::time(local.to_time()))?;
            Ok(())
        },
    )
    .with_bind(bind_now);
    let mut time_set = ScalarFunctionSet::new("current_localtime");
    time_set.add(time);
    // The bind reads the start of the transaction.
    [timestamp_set, time_set]
        .into_iter()
        .map(|set| set.with_stability(Stability::ConsistentWithinQuery))
        .collect()
}
