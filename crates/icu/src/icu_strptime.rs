//! DuckDB's `icu-strptime.cpp`: `strptime` / `try_strptime` with time zone names (patched
//! into the core functions; `TIMESTAMPTZ_NS` for formats with `%n`), `strftime` of TIMESTAMPTZ
//! and `TIMESTAMPTZ_NS`, and the casts between VARCHAR and TIMESTAMP WITH TIME ZONE / TIME WITH
//! TIME ZONE.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::cast::executor::{RowError, addressable, cast_rows, cast_rows_to_string};
use roastedduck_function::cast::{BoundCastInfo, CastFunctionSet};
use roastedduck_function::{
    BindInput, FunctionData, FunctionState, ScalarBind, ScalarFunction, ScalarFunctionSet,
};
use roastedduck_functions::scalar::date::strftime_format::{ParseResult, Spec, StrTimeFormat};
use roastedduck_functions::scalar::executor::{Str, StrOut, binary, str_at, unary};
use roastedduck_types::{
    DataChunk, Date, Interval, LogicalType, LogicalTypeId, StringT, Time, TimeTz, Timestamp, Value, Vector,
};

use crate::icu_datefunc::{
    self, BindData, CalendarPtr, MICROS_PER_MSEC, extract_field, extract_offset_seconds, get_time,
    get_time_ns, set_time, set_time_ns, set_time_zone, set_time_zone_message, try_get_time, try_get_time_ns,
    try_set_time_zone,
};
use crate::icu_helpers::get_components;
use crate::icu_timezone::try_from_naive;
use crate::icu4c::calendar::{Calendar, field};

// ---------------------------------------------------------------------- strptime

/// `ICUStrptime::ICUStrptimeBindData`.
#[derive(Debug)]
struct IcuStrptimeBindData {
    data: BindData,
    formats: Vec<StrTimeFormat>,
}

impl FunctionData for IcuStrptimeBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn equals(&self, other: &dyn FunctionData) -> bool {
        other.as_any().downcast_ref::<Self>().is_some_and(|other| {
            self.formats.len() == other.formats.len()
                && self
                    .formats
                    .iter()
                    .zip(&other.formats)
                    .all(|(a, b)| a.format_specifier == b.format_specifier)
        })
    }
}

/// `ICUStrptime::ToMicros`: sets the parsed parts in the calendar's time zone (or at the
/// parsed UTC offset) and returns the µs below the ms.
fn to_micros(calendar: &mut Calendar, parsed: &ParseResult, format: &StrTimeFormat) -> u64 {
    // Get the parts in the current time zone
    let mut micros = parsed.micros() as u64;
    calendar.set(field::EXTENDED_YEAR, parsed.data[0]); // strptime doesn't understand eras
    calendar.set(field::MONTH, parsed.data[1] - 1);
    calendar.set(field::DATE, parsed.data[2]);
    calendar.set(field::HOUR_OF_DAY, parsed.data[3]);
    calendar.set(field::MINUTE, parsed.data[4]);
    calendar.set(field::SECOND, parsed.data[5]);
    calendar.set(field::MILLISECOND, (micros / MICROS_PER_MSEC as u64) as i32);
    micros %= MICROS_PER_MSEC as u64;

    // The offset fields override the TZ setting, so they have to be cleared for every row,
    // or a row without an offset would inherit the one installed by an earlier row.
    calendar.clear_field(field::ZONE_OFFSET);
    calendar.clear_field(field::DST_OFFSET);
    if format.has_specifier(Spec::UtcOffset) {
        calendar.set(field::ZONE_OFFSET, parsed.data[7] * 1000);
    }
    micros
}

/// `ICUStrptime::ToNanos`: like [`to_micros`], returning the ns below the ms.
fn to_nanos(calendar: &mut Calendar, parsed: &ParseResult, format: &StrTimeFormat) -> u64 {
    // Get the parts in the current time zone
    let mut nanos = parsed.data[6] as u64;
    calendar.set(field::EXTENDED_YEAR, parsed.data[0]); // strptime doesn't understand eras
    calendar.set(field::MONTH, parsed.data[1] - 1);
    calendar.set(field::DATE, parsed.data[2]);
    calendar.set(field::HOUR_OF_DAY, parsed.data[3]);
    calendar.set(field::MINUTE, parsed.data[4]);
    calendar.set(field::SECOND, parsed.data[5]);
    calendar.set(
        field::MILLISECOND,
        (nanos / Interval::NANOS_PER_MSEC as u64) as i32,
    );
    nanos %= Interval::NANOS_PER_MSEC as u64;

    // See `to_micros`: the offset fields are cleared for every row.
    calendar.clear_field(field::ZONE_OFFSET);
    calendar.clear_field(field::DST_OFFSET);
    if format.has_specifier(Spec::UtcOffset) {
        calendar.set(field::ZONE_OFFSET, parsed.data[7] * 1000);
    }
    nanos
}

/// The instant of a parsed (not special) row: TIMESTAMPTZ microseconds (`GetTime` of
/// `ToMicros`) or, with `NS`, `TIMESTAMPTZ_NS` nanoseconds (`GetTimeNS` of `ToNanos`).
fn parsed_instant<const NS: bool>(
    calendar: &mut Calendar,
    parsed: &ParseResult,
    format: &StrTimeFormat,
) -> Result<i64> {
    if NS {
        let nanos = to_nanos(calendar, parsed, format);
        get_time_ns(calendar, nanos)
    } else {
        let micros = to_micros(calendar, parsed, format);
        Ok(get_time(calendar, micros)?.0)
    }
}

/// [`parsed_instant`] without the overflow error (`TryGetTime` / `TryGetTimeNS`).
fn try_parsed_instant<const NS: bool>(
    calendar: &mut Calendar,
    parsed: &ParseResult,
    format: &StrTimeFormat,
) -> Option<i64> {
    if NS {
        let nanos = to_nanos(calendar, parsed, format);
        try_get_time_ns(calendar, nanos)
    } else {
        let micros = to_micros(calendar, parsed, format);
        try_get_time(calendar, micros).map(|value| value.0)
    }
}

/// The result type of the ICU `strptime`: TIMESTAMPTZ, or `TIMESTAMPTZ_NS` when a format has
/// `%n`.
fn strptime_type(ns: bool) -> LogicalType {
    if ns {
        LogicalType::TIMESTAMP_TZ_NS
    } else {
        LogicalType::TIMESTAMP_TZ
    }
}

/// `ICUStrptime::Parse<timestamp_tz_t>` and `Parse<timestamp_tz_ns_t>` (`NS`).
fn parse_rows<const NS: bool>(
    args: &DataChunk,
    state: &mut FunctionState,
    result: &mut Vector,
) -> Result<()> {
    let info: &IcuStrptimeBindData = icu_datefunc::bind_data(state.bind_data.as_ref())?;
    let mut calendar: CalendarPtr = info.data.calendar.clone();
    let fmt_arg = args.column(1);
    if fmt_arg.is_null(0) {
        *result = Vector::constant_null(strptime_type(NS));
        return Ok(());
    }
    let strings = DataChunk::new(vec![args.column(0).clone()], args.len());
    unary::<Str, i64>(&strings, result, |input, out| {
        let mut last = None;
        for format in &info.formats {
            let parsed = format.parse_text(input, false);
            if parsed.not_implemented {
                return Err(Error::not_implemented("Unsupported specifier for strptime"));
            }
            if parsed.ok {
                if parsed.special.is_some() {
                    // 2.0.1 stores the special timestamp's value for both types.
                    *out = parsed.to_timestamp()?.0;
                    return Ok(true);
                }
                // Set TZ first. The calendar is shared by all the rows, so a row without a
                // zone has to restore the bound one.
                if parsed.tz.is_empty() {
                    calendar.set_time_zone(info.data.calendar.time_zone().clone());
                } else {
                    set_time_zone(&mut calendar, &parsed.tz)?;
                }
                *out = parsed_instant::<NS>(&mut calendar, &parsed, format)?;
                return Ok(true);
            }
            last = Some(parsed);
        }
        let message = last
            .map(|parsed| parsed.format_error(input, &info.formats[0].format_specifier))
            .unwrap_or_default();
        Err(Error::invalid_input(message))
    })
}

/// `ICUStrptime::TryParse<timestamp_tz_t>` and `TryParse<timestamp_tz_ns_t>` (`NS`).
fn try_parse_rows<const NS: bool>(
    args: &DataChunk,
    state: &mut FunctionState,
    result: &mut Vector,
) -> Result<()> {
    let info: &IcuStrptimeBindData = icu_datefunc::bind_data(state.bind_data.as_ref())?;
    let mut calendar: CalendarPtr = info.data.calendar.clone();
    let fmt_arg = args.column(1);
    if fmt_arg.is_constant() && fmt_arg.is_null(0) {
        *result = Vector::constant_null(strptime_type(NS));
        return Ok(());
    }
    let strings = DataChunk::new(vec![args.column(0).clone()], args.len());
    unary::<Str, i64>(&strings, result, |input, out| {
        for format in &info.formats {
            let parsed = format.parse_text(input, false);
            if parsed.not_implemented {
                return Err(Error::not_implemented("Unsupported specifier for strptime"));
            }
            if !parsed.ok {
                continue;
            }
            if parsed.special.is_some() {
                *out = parsed.to_timestamp()?.0;
                return Ok(true);
            }
            let tz = if parsed.tz.is_empty() {
                info.data.tz_setting.as_str()
            } else {
                parsed.tz.as_str()
            };
            if try_set_time_zone(&mut calendar, tz)
                && let Some(value) = try_parsed_instant::<NS>(&mut calendar, &parsed, format)
            {
                *out = value;
                return Ok(true);
            }
        }
        Ok(false)
    })
}

/// Parses a `strptime` format (`StrTimeFormat::ParseFormatSpecifier` with the binder's
/// error).
fn parse_format(format_string: &str) -> Result<StrTimeFormat> {
    StrTimeFormat::parse(format_string).map_err(|error| {
        Error::invalid_input(format!(
            "Failed to parse format specifier {format_string}: {error}"
        ))
    })
}

/// `ICUStrptime::StrpTimeBindFunction`: formats with time zone names (or, in lists, UTC
/// offsets) parse with ICU into TIMESTAMPTZ; the others use `bind_strptime`.
fn strptime_bind(
    bind_strptime: ScalarBind,
) -> impl Fn(&mut ScalarFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    move |function, input| {
        if input
            .argument_types
            .get(1)
            .is_some_and(|ty| ty.id() == LogicalTypeId::Unknown)
        {
            return bind_strptime(function, input);
        }
        let Some(Some(format_value)) = input.constants.get(1) else {
            // `GetConstant(1)`'s binder error, which the non-ICU bind raises too
            return bind_strptime(function, input);
        };
        let try_parse = &*function.name == b"try_strptime";
        let mut icu_formats = None;
        let mut has_ns = false;
        if format_value.is_null() {
            // falls back
        } else if format_value.logical_type().id() == LogicalTypeId::Varchar {
            let format = parse_format(&format_value.to_varchar()?)?;
            // If we have a time zone, we should use ICU for parsing and return a TSTZ
            // instead.
            has_ns = format.has_specifier(Spec::NanosecondPadded);
            if format.has_specifier(Spec::TzName) {
                icu_formats = Some(vec![format]);
            }
        } else if *format_value.logical_type() == LogicalType::list(LogicalType::VARCHAR) {
            let children = format_value.children().unwrap_or_default();
            if children.is_empty() {
                return Err(Error::invalid_input("strptime format list must not be empty"));
            }
            let mut formats = Vec::with_capacity(children.len());
            let mut has_tz = false;
            for child in children {
                let text = if child.is_null() {
                    "NULL".to_owned()
                } else {
                    child.to_varchar()?
                };
                let format = parse_format(&text)?;
                // If any format has UTC offsets or names, then we have to produce TSTZ
                has_tz =
                    has_tz || format.has_specifier(Spec::TzName) || format.has_specifier(Spec::UtcOffset);
                has_ns = has_ns || format.has_specifier(Spec::NanosecondPadded);
                formats.push(format);
            }
            if has_tz {
                icu_formats = Some(formats);
            }
        }
        if let Some(formats) = icu_formats {
            // A format with `%n` gives TIMESTAMPTZ_NS.
            function.kernel = match (try_parse, has_ns) {
                (true, true) => Arc::new(try_parse_rows::<true>),
                (true, false) => Arc::new(try_parse_rows::<false>),
                (false, true) => Arc::new(parse_rows::<true>),
                (false, false) => Arc::new(parse_rows::<false>),
            };
            function.return_type = strptime_type(has_ns);
            return Ok(Some(Arc::new(IcuStrptimeBindData {
                data: BindData::from_client(input.client),
                formats,
            })));
        }
        // Fall back to faster, non-TZ parsing
        bind_strptime(function, input)
    }
}

/// `ICUStrptime::TailPatch`: replaces the bind of the `(VARCHAR, VARCHAR)` and
/// `(VARCHAR, VARCHAR[])` overloads of `strptime` / `try_strptime`.
pub fn tail_patch_strptime(set: &mut ScalarFunctionSet) -> Result<()> {
    for format_type in [LogicalType::VARCHAR, LogicalType::list(LogicalType::VARCHAR)] {
        let types = [LogicalType::VARCHAR, format_type];
        let function = set
            .functions
            .iter_mut()
            .find(|function| function.arguments == types)
            .ok_or_else(|| Error::internal("ICU - Function for TailPatch not found"))?;
        let bind_strptime = function
            .bind
            .clone()
            .ok_or_else(|| Error::internal("ICU - Function for TailPatch has no bind"))?;
        function.bind = Some(Arc::new(strptime_bind(bind_strptime)));
    }
    Ok(())
}

// ---------------------------------------------------------------------- VARCHAR casts

/// `ICUStrptime::VarcharToTimestampTZUS`: the instant of a timestamp text, in microseconds,
/// and its nanoseconds beyond the microsecond; a row error carries 2.0.1's message.
fn varchar_to_timestamp_tz_us(calendar: &mut Calendar, input: &[u8]) -> Result<(Timestamp, i32), RowError> {
    let parsed = match Timestamp::parse_parts(input, true) {
        Ok(parsed) => parsed,
        Err(roastedduck_types::TimestampParseError::Range) => {
            return Err(RowError::Invalid(Timestamp::range_error(input)));
        }
        Err(_) => return Err(RowError::Invalid(Timestamp::format_error(input))),
    };
    if parsed.has_offset {
        return Ok((parsed.timestamp, parsed.nanos));
    }
    // Convert parts to a TZ (default or parsed) if no offset was provided; use the calendar of
    // the time zone if one was provided (the shared calendar keeps the session zone).
    let mut zone_calendar;
    let calendar = if parsed.time_zone.is_empty() {
        calendar
    } else {
        zone_calendar = calendar.clone();
        let tz = String::from_utf8_lossy(parsed.time_zone);
        if let Some(message) = set_time_zone_message(&mut zone_calendar, &tz) {
            return Err(RowError::Invalid(message));
        }
        &mut zone_calendar
    };
    // Now get the parts in the given time zone
    let value = try_from_naive(calendar, parsed.timestamp)
        .map_err(RowError::Fatal)?
        .map_err(RowError::Invalid)?;
    Ok((value, parsed.nanos))
}

/// `ICUStrptime::VarcharToTimestampTZ`.
fn varchar_to_timestamp_tz(info: &BindData) -> BoundCastInfo {
    let info = info.clone();
    BoundCastInfo::new(move |source, result, count, params| {
        let mut calendar: CalendarPtr = info.calendar.clone();
        let source = addressable(source, count);
        let strings = source.values::<StringT>();
        cast_rows::<Timestamp>(&source, result, count, params, |slot| {
            let input = source.string_value(&strings[slot]);
            varchar_to_timestamp_tz_us(&mut calendar, input).map(|(value, _)| value)
        })
    })
}

/// `ICUStrptime::VarcharToTimestampTZNS`.
fn varchar_to_timestamp_tz_ns(info: &BindData) -> BoundCastInfo {
    let info = info.clone();
    BoundCastInfo::new(move |source, result, count, params| {
        let mut calendar: CalendarPtr = info.calendar.clone();
        let source = addressable(source, count);
        let strings = source.values::<StringT>();
        cast_rows::<i64>(&source, result, count, params, |slot| {
            let input = source.string_value(&strings[slot]);
            let (micros, nanos) = varchar_to_timestamp_tz_us(&mut calendar, input)?;
            micros
                .to_timestamp_ns(nanos)
                .ok_or_else(|| RowError::Invalid(Timestamp::range_error(input)))
        })
    })
}

/// `ICUStrptime::VarcharToTimeTZ`.
fn varchar_to_time_tz(info: &BindData) -> BoundCastInfo {
    let info = info.clone();
    BoundCastInfo::new(move |source, result, count, params| {
        let mut calendar: CalendarPtr = info.calendar.clone();
        let source = addressable(source, count);
        let strings = source.values::<StringT>();
        cast_rows::<TimeTz>(&source, result, count, params, |slot| {
            let input = source.string_value(&strings[slot]);
            let Some((value, has_offset)) = TimeTz::parse_with_offset_flag(input, false) else {
                return Err(RowError::Invalid(Time::conversion_error(input)));
            };
            if has_offset {
                return Ok(value);
            }
            // Extract the offset from the calendar and apply it to the offset +00 time we
            // parsed.
            let offset = extract_offset_seconds(&mut calendar).map_err(RowError::Fatal)?;
            Ok(TimeTz::new(value.time(), offset))
        })
    })
}

/// `ICUStrptime::BindCastFromVarchar`.
fn bind_cast_from_varchar(
    casts: &CastFunctionSet,
    _source: &LogicalType,
    target: &LogicalType,
) -> Result<Option<BoundCastInfo>> {
    let Some(client) = casts.client() else {
        return Ok(None);
    };
    let info = BindData::from_client(client);
    match target.id() {
        LogicalTypeId::TimestampTz => Ok(Some(varchar_to_timestamp_tz(&info))),
        LogicalTypeId::TimestampTzNs => Ok(Some(varchar_to_timestamp_tz_ns(&info))),
        LogicalTypeId::TimeTz => Ok(Some(varchar_to_time_tz(&info))),
        _ => Err(Error::internal(
            "Unsupported type for VARCHAR to TIME/TIMESTAMPTZ cast.",
        )),
    }
}

// ---------------------------------------------------------------------- strftime

/// `TimeToStringCast::Format` with `MicrosLength`: `HH:MM:SS[.fffffffff]` without trailing
/// zeros (nine digits when there are nanoseconds).
fn write_time(out: &mut Vec<u8>, hour: i32, minute: i32, second: i32, micros: i32, nanos: i32) {
    let two = |out: &mut Vec<u8>, value: i32| {
        out.push(b'0' + (value / 10) as u8);
        out.push(b'0' + (value % 10) as u8);
    };
    two(out, hour);
    out.push(b':');
    two(out, minute);
    out.push(b':');
    two(out, second);
    if micros != 0 || nanos != 0 {
        out.push(b'.');
        let digits = if nanos != 0 {
            format!("{micros:06}{nanos:03}")
        } else {
            format!("{micros:06}")
        };
        out.extend_from_slice(digits.trim_end_matches('0').as_bytes());
    }
}

/// `DateToStringCast::Format` of the parts: years padded to 4 digits, ` (BC)` for years
/// before 1.
fn write_date(out: &mut Vec<u8>, year: i32, month: i32, day: i32) {
    let bc = year <= 0;
    let year = if bc { 1 - i64::from(year) } else { i64::from(year) };
    out.extend_from_slice(format!("{year:04}-{month:02}-{day:02}").as_bytes());
    if bc {
        out.extend_from_slice(b" (BC)");
    }
}

/// 2.0.1 `Time::ToUTCOffset`: `±HH[:MM[:SS]]`.
fn write_utc_offset(out: &mut Vec<u8>, offset_seconds: i32) {
    out.push(if offset_seconds < 0 { b'-' } else { b'+' });
    let seconds = offset_seconds.unsigned_abs();
    let (hour, min, sec) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    out.extend_from_slice(format!("{hour:02}").as_bytes());
    if min != 0 || sec != 0 {
        out.extend_from_slice(format!(":{min:02}").as_bytes());
    }
    if sec != 0 {
        out.extend_from_slice(format!(":{sec:02}").as_bytes());
    }
}

/// `ICUStrftime::CastOperation`: DuckDB's TIMESTAMPTZ text in the calendar's time zone, with
/// the nanoseconds of a `TIMESTAMPTZ_NS` (`nanos`, 0 for microsecond values).
fn cast_operation_parts(
    calendar: &mut Calendar,
    input: Timestamp,
    nanos: i32,
    out: &mut Vec<u8>,
) -> Result<()> {
    // decompose the timestamp
    let ts_data = get_components(input, calendar)?;
    let offset = extract_offset_seconds(calendar)?;

    write_date(out, ts_data.year, ts_data.month, ts_data.day);
    out.push(b' ');
    write_time(
        out,
        ts_data.hour,
        ts_data.minute,
        ts_data.second,
        ts_data.microsecond,
        nanos,
    );
    write_utc_offset(out, offset);
    Ok(())
}

/// `ICUStrftime::CastOperation<timestamp_tz_t>`.
pub(crate) fn cast_operation(calendar: &mut Calendar, input: Timestamp, out: &mut Vec<u8>) -> Result<()> {
    // Infinity is always formatted the same way
    if !input.is_finite() {
        out.extend_from_slice(input.to_string().as_bytes());
        return Ok(());
    }
    cast_operation_parts(calendar, input, 0, out)
}

/// `ICUStrftime::CastOperation<timestamp_tz_ns_t>`: the microseconds and nanoseconds come from
/// `Timestamp::SplitTime` (a floor division).
pub(crate) fn cast_operation_ns(calendar: &mut Calendar, input: i64, out: &mut Vec<u8>) -> Result<()> {
    if !Timestamp::is_finite_raw(input) {
        out.extend_from_slice(Timestamp(input).to_string().as_bytes());
        return Ok(());
    }
    let micros = input.div_euclid(Interval::NANOS_PER_MICRO);
    let nanos = input.rem_euclid(Interval::NANOS_PER_MICRO) as i32;
    cast_operation_parts(calendar, Timestamp(micros), nanos, out)
}

/// `ICUStrftime::BindCastToVarchar`.
#[allow(clippy::unnecessary_wraps)] // a cast bind callback
fn bind_cast_to_varchar(
    casts: &CastFunctionSet,
    source: &LogicalType,
    _target: &LogicalType,
) -> Result<Option<BoundCastInfo>> {
    let Some(client) = casts.client() else {
        return Ok(None);
    };
    let info = BindData::from_client(client);
    if source.id() == LogicalTypeId::TimestampTzNs {
        return Ok(Some(BoundCastInfo::new(move |source, result, count, params| {
            let mut calendar: CalendarPtr = info.calendar.clone();
            let source = addressable(source, count);
            let values = source.values::<i64>();
            cast_rows_to_string(&source, result, count, params, |slot, out| {
                cast_operation_ns(&mut calendar, values[slot], out).map_err(RowError::Fatal)
            })
        })));
    }
    Ok(Some(BoundCastInfo::new(move |source, result, count, params| {
        let mut calendar: CalendarPtr = info.calendar.clone();
        let source = addressable(source, count);
        let values = source.values::<Timestamp>();
        cast_rows_to_string(&source, result, count, params, |slot, out| {
            cast_operation(&mut calendar, values[slot], out).map_err(RowError::Fatal)
        })
    })))
}

/// Registers the casts of `icu-strptime.cpp` (`ICUStrptime::AddCasts`,
/// `ICUStrftime::AddCasts`).
pub(crate) fn add_casts(casts: &mut CastFunctionSet) {
    casts.register_bind_function(
        LogicalType::VARCHAR,
        LogicalType::TIMESTAMP_TZ,
        Arc::new(bind_cast_from_varchar),
        -1,
    );
    casts.register_bind_function(
        LogicalType::VARCHAR,
        LogicalType::TIMESTAMP_TZ_NS,
        Arc::new(bind_cast_from_varchar),
        -1,
    );
    casts.register_bind_function(
        LogicalType::VARCHAR,
        LogicalType::TIME_TZ,
        Arc::new(bind_cast_from_varchar),
        -1,
    );
    casts.register_bind_function(
        LogicalType::TIMESTAMP_TZ,
        LogicalType::VARCHAR,
        Arc::new(bind_cast_to_varchar),
        -1,
    );
    casts.register_bind_function(
        LogicalType::TIMESTAMP_TZ_NS,
        LogicalType::VARCHAR,
        Arc::new(bind_cast_to_varchar),
        -1,
    );
}

/// `ICUStrftime::Operation`: `input` formatted in the calendar's time zone.
fn strftime_operation(
    calendar: &mut Calendar,
    input: Timestamp,
    tz_name: &str,
    format: &StrTimeFormat,
    out: &mut Vec<u8>,
) -> Result<()> {
    // Infinity is always formatted the same way
    if !input.is_finite() {
        out.extend_from_slice(input.to_string().as_bytes());
        return Ok(());
    }
    // Get the parts in the given time zone
    let micros = set_time(calendar, input);
    let mut data = [0_i32; 8];
    data[0] = extract_field(calendar, field::EXTENDED_YEAR)?; // strftime doesn't understand eras.
    data[1] = extract_field(calendar, field::MONTH)? + 1;
    data[2] = extract_field(calendar, field::DATE)?;
    data[3] = extract_field(calendar, field::HOUR_OF_DAY)?;
    data[4] = extract_field(calendar, field::MINUTE)?;
    data[5] = extract_field(calendar, field::SECOND)?;
    data[6] = extract_field(calendar, field::MILLISECOND)? * MICROS_PER_MSEC as i32 + micros as i32;
    data[7] = extract_offset_seconds(calendar)?;

    let date = Date::from_ymd(data[0], data[1], data[2]).ok_or_else(|| {
        Error::conversion(format!("Date out of range: {}-{}-{}", data[0], data[1], data[2]))
    })?;
    // `FormatString` works in nanoseconds.
    data[6] *= 1000;
    format.format_with_tz_name(date, &data, Some(tz_name), out);
    Ok(())
}

/// `ICUStrftime::Operation(timestamp_tz_ns_t)`: the nanosecond instant `input` formatted in
/// the calendar's time zone (`FormatStringNS`).
fn strftime_operation_ns(
    calendar: &mut Calendar,
    input: i64,
    tz_name: &str,
    format: &StrTimeFormat,
    out: &mut Vec<u8>,
) -> Result<()> {
    // Infinity is always formatted the same way
    if !Timestamp::is_finite_raw(input) {
        out.extend_from_slice(Timestamp(input).to_string().as_bytes());
        return Ok(());
    }
    // Get the parts in the given time zone
    let nanos = set_time_ns(calendar, input);
    let mut data = [0_i32; 8];
    data[0] = extract_field(calendar, field::EXTENDED_YEAR)?; // strftime doesn't understand eras.
    data[1] = extract_field(calendar, field::MONTH)? + 1;
    data[2] = extract_field(calendar, field::DATE)?;
    data[3] = extract_field(calendar, field::HOUR_OF_DAY)?;
    data[4] = extract_field(calendar, field::MINUTE)?;
    data[5] = extract_field(calendar, field::SECOND)?;
    data[6] = extract_field(calendar, field::MILLISECOND)? * Interval::NANOS_PER_MSEC as i32 + nanos as i32;
    data[7] = extract_offset_seconds(calendar)?;

    let date = Date::from_ymd(data[0], data[1], data[2]).ok_or_else(|| {
        Error::conversion(format!("Date out of range: {}-{}-{}", data[0], data[1], data[2]))
    })?;
    format.format_with_tz_name(date, &data, Some(tz_name), out);
    Ok(())
}

/// `ICUStrftime::ParseFormatSpecifier`.
fn parse_strftime_format(format: &[u8]) -> Result<StrTimeFormat> {
    let text = String::from_utf8_lossy(format);
    StrTimeFormat::parse(&text)
        .map_err(|error| Error::invalid_input(format!("Failed to parse format specifier {text}: {error}")))
}

/// `ICUStrftime::ICUStrftimeFunction<timestamp_tz_t>` and, with `NS`,
/// `ICUStrftimeFunction<timestamp_tz_ns_t>`.
fn strftime_rows<const NS: bool>(
    args: &DataChunk,
    state: &mut FunctionState,
    result: &mut Vector,
) -> Result<()> {
    let info: &BindData = icu_datefunc::bind_data(state.bind_data.as_ref())?;
    let mut calendar: CalendarPtr = info.calendar.clone();
    let tz_name = info.tz_setting.clone();
    let mut operation = |input: i64, format: &StrTimeFormat, out: &mut Vec<u8>| {
        if NS {
            strftime_operation_ns(&mut calendar, input, &tz_name, format, out)
        } else {
            strftime_operation(&mut calendar, Timestamp(input), &tz_name, format, out)
        }
    };
    let fmt_arg = args.column(1);
    if fmt_arg.is_constant() {
        // Common case of constant part.
        let Some(format) = str_at(fmt_arg, 0) else {
            *result = Vector::constant_null(LogicalType::VARCHAR);
            return Ok(());
        };
        let format = parse_strftime_format(format)?;
        let values = DataChunk::new(vec![args.column(0).clone()], args.len());
        unary::<i64, StrOut>(&values, result, |input, out| {
            operation(input, &format, out)?;
            Ok(true)
        })
    } else {
        binary::<i64, Str, StrOut>(args, result, |input, format, out| {
            if Timestamp::is_finite_raw(input) {
                let format = parse_strftime_format(format)?;
                operation(input, &format, out)?;
            } else {
                out.extend_from_slice(Timestamp(input).to_string().as_bytes());
            }
            Ok(true)
        })
    }
}

/// `strftime(TIMESTAMPTZ, VARCHAR)` and `strftime(TIMESTAMPTZ_NS, VARCHAR)`
/// (`ICUStrftime::AddBinaryTimestampFunction`).
pub(crate) fn strftime_functions() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("strftime");
    set.add(
        ScalarFunction::new(
            "strftime",
            vec![LogicalType::TIMESTAMP_TZ, LogicalType::VARCHAR],
            LogicalType::VARCHAR,
            strftime_rows::<false>,
        )
        .with_bind(icu_datefunc::bind),
    );
    set.add(
        ScalarFunction::new(
            "strftime",
            vec![LogicalType::TIMESTAMP_TZ_NS, LogicalType::VARCHAR],
            LogicalType::VARCHAR,
            strftime_rows::<true>,
        )
        .with_bind(icu_datefunc::bind),
    );
    set.fallible()
}

/// A placeholder to keep `Value` imported for the constant folding helpers.
#[allow(dead_code)]
fn null_timestamp_tz() -> Value {
    Value::null(LogicalType::TIMESTAMP_TZ)
}
