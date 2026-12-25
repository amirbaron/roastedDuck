//! Casts from and to `DATE`, `TIME`, `TIME_NS`, `TIME WITH TIME ZONE`, `TIMESTAMP` (all units and
//! WITH TIME ZONE) and INTERVAL (DuckDB's `time_casts.cpp` and the temporal operators of
//! `cast_operators.cpp`). The calendar arithmetic lives in `roastedduck_types`.

use roastedduck_common::{Error, Result};
use roastedduck_types::interval::IntervalParseError;
use roastedduck_types::timestamp::{self as ts, TimestampParseError};
use roastedduck_types::{
    Date, Interval, LogicalType, LogicalTypeId, NativeType, PhysicalType, Time, TimeNs, TimeTz, Timestamp,
};

use super::BoundCastInfo;
use super::executor::{RowError, RowResult, try_map_strings, try_map_values, try_values_to_string};
use super::string::could_not_convert;

/// `Type INT32 with value 5881580-07-10 can't be cast to the destination type INT64`
/// (DuckDB's `CastExceptionText` for non-numeric values).
fn cannot_cast(source: PhysicalType, text: &str, target: PhysicalType) -> String {
    format!(
        "Type {} with value {text} can't be cast to the destination type {}",
        source.name(),
        target.name()
    )
}

/// A kernel over fixed-width values with an infallible conversion.
fn map<I: NativeType, O: NativeType>(convert: fn(I) -> O) -> BoundCastInfo {
    BoundCastInfo::new(move |source, result, count, params| {
        try_map_values::<I, O>(source, result, count, params, |value| Ok(convert(value)))
    })
}

/// A kernel rendering values as text; rendering errors are raised (DuckDB throws them).
fn to_text<I: NativeType>(write: fn(I, &mut Vec<u8>) -> Result<()>) -> BoundCastInfo {
    BoundCastInfo::new(move |source, result, count, params| {
        try_values_to_string::<I>(source, result, count, params, |value, out| {
            write(value, out).map_err(RowError::Fatal)
        })
    })
}

/// A kernel rendering timestamps of seconds or milliseconds as text. One beyond the
/// microseconds has none: DuckDB raises an internal error for it, also under `TRY_CAST`.
fn coarse_to_text(write: fn(i64, &mut Vec<u8>) -> Result<()>) -> BoundCastInfo {
    BoundCastInfo::new(move |source, result, count, params| {
        try_values_to_string::<i64>(source, result, count, params, |value, out| {
            write(value, out).map_err(RowError::Error)
        })
    })
}

/// The temporal types as the C++ value types of 2.0.1's cast templates.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Temporal {
    Date,
    Time,
    TimeNs,
    TimeTz,
    /// A timestamp type of the given precision (`timestamp_sec_t`, `timestamp_ms_t`,
    /// `timestamp_t`, `timestamp_ns_t`), with time zone or not.
    Timestamp {
        precision: i64,
        tz: bool,
    },
}

impl Temporal {
    fn of(ty: &LogicalType) -> Option<Self> {
        use LogicalTypeId as L;
        let timestamp = |precision, tz| Self::Timestamp { precision, tz };
        Some(match ty.id() {
            L::Date => Self::Date,
            L::Time => Self::Time,
            L::TimeNs => Self::TimeNs,
            L::TimeTz => Self::TimeTz,
            L::TimestampSec => timestamp(ts::SEC_PRECISION, false),
            L::TimestampMs => timestamp(ts::MS_PRECISION, false),
            L::Timestamp => timestamp(ts::US_PRECISION, false),
            L::TimestampTz => timestamp(ts::US_PRECISION, true),
            L::TimestampNs => timestamp(ts::NS_PRECISION, false),
            L::TimestampTzNs => timestamp(ts::NS_PRECISION, true),
            _ => return None,
        })
    }

    /// `GetTypeId<T>()`.
    const fn physical(self) -> PhysicalType {
        match self {
            Self::Date => PhysicalType::Int32,
            _ => PhysicalType::Int64,
        }
    }

    /// `ConvertToString::Operation<T>` of a value, as `CastExceptionText` renders it: 2.0.1
    /// specializes it for `date_t`, `dtime_t` and the microsecond and nanosecond timestamps;
    /// `timestamp_sec_t` and `timestamp_ms_t` raise an internal error.
    fn text(self, value: i64) -> Result<String> {
        let mut out = Vec::new();
        match self {
            // A DATE source is an `i32` widened by the caller.
            Self::Date => Date(value as i32).write_to(&mut out),
            Self::Time => Time(value).write_to(&mut out)?,
            Self::Timestamp {
                precision: ts::US_PRECISION,
                tz,
            } => {
                if tz {
                    Timestamp(value).write_tz_to(&mut out)?;
                } else {
                    Timestamp(value).write_to(&mut out)?;
                }
            }
            Self::Timestamp {
                precision: ts::NS_PRECISION,
                tz,
            } => {
                if tz {
                    Timestamp::write_tz_ns_to(value, &mut out)?;
                } else {
                    Timestamp::write_ns_to(value, &mut out)?;
                }
            }
            _ => {
                return Err(Error::internal(format!(
                    "Unrecognized type for ConvertToString {}",
                    self.physical().name()
                )));
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}

/// The failure of a `TryCastLoop` row: `CastExceptionText<SRC, DST>(input)`, computed even under
/// `TRY_CAST` (so its internal errors are raised there too).
fn cast_exception(source: Temporal, value: i64, target: Temporal) -> RowError {
    match source.text(value) {
        Ok(text) => RowError::Invalid(cannot_cast(source.physical(), &text, target.physical())),
        Err(error) => RowError::Fatal(error),
    }
}

const INFINITE_TIME: &str = "Can't get TIME of infinite TIMESTAMP";

/// 2.0.1's `TimestampCastErrorMessage<SRC, DST>` (the message of a `TryCastErrorLoop` row).
fn timestamp_cast_error(finite: bool, target: Temporal) -> RowError {
    RowError::Invalid(match target {
        Temporal::Time | Temporal::TimeTz if !finite => INFINITE_TIME.into(),
        Temporal::TimeNs if !finite => "Can't get TIME_NS of infinite TIMESTAMP".into(),
        Temporal::Date => format!(
            "Could not convert Timestamp to {}.",
            Temporal::Date.physical().name()
        ),
        _ => "Could not convert Timestamp to higher precision.".into(),
    })
}

/// `TryCast::Operation` from a timestamp of `precision` (2.0.1 `cast_operators.cpp`), as an
/// `i64` result (a DATE in its low 32 bits).
fn try_cast_timestamp(value: i64, precision: i64, target: Temporal) -> Option<i64> {
    let finite = Timestamp::is_finite_raw(value);
    let micros = || ts::cast_precision(value, precision, ts::US_PRECISION);
    match target {
        Temporal::Date => Some(i64::from(Timestamp(micros()?).to_date().0)),
        Temporal::Time => finite.then(micros).flatten().map(|us| Timestamp(us).to_time().0),
        Temporal::TimeTz => finite
            .then(micros)
            .flatten()
            .map(|us| TimeTz::from_time(Timestamp(us).to_time()).0 as i64),
        Temporal::TimeNs => {
            // `Timestamp::GetTimeNs` of a nanosecond value.
            if !finite {
                return None;
            }
            let nanos = ts::cast_precision(value, precision, ts::NS_PRECISION)?;
            Timestamp::time_ns_of_ns(nanos).ok().map(|time| time.0)
        }
        Temporal::Timestamp { precision: dst, .. } => ts::cast_precision(value, precision, dst),
    }
}

/// `TryCastLoop<SRC, DST, TryCast>` from a timestamp: a failed row reports
/// `CastExceptionText`.
fn timestamp_try_cast(source: Temporal, precision: i64, target: Temporal) -> BoundCastInfo {
    if target == Temporal::Date {
        return BoundCastInfo::new(move |input, result, count, params| {
            try_map_values::<i64, Date>(input, result, count, params, |value| {
                try_cast_timestamp(value, precision, target)
                    .map(|date| Date(date as i32))
                    .ok_or_else(|| cast_exception(source, value, target))
            })
        });
    }
    BoundCastInfo::new(move |input, result, count, params| {
        try_map_values::<i64, i64>(input, result, count, params, |value| {
            try_cast_timestamp(value, precision, target).ok_or_else(|| cast_exception(source, value, target))
        })
    })
}

/// `TryCastErrorLoop<SRC, DST, TryCastTimestampErrorMessage>` from a timestamp.
fn timestamp_try_cast_error(precision: i64, target: Temporal) -> BoundCastInfo {
    if target == Temporal::Date {
        return BoundCastInfo::new(move |input, result, count, params| {
            try_map_values::<i64, Date>(input, result, count, params, |value| {
                try_cast_timestamp(value, precision, target)
                    .map(|date| Date(date as i32))
                    .ok_or_else(|| timestamp_cast_error(Timestamp::is_finite_raw(value), target))
            })
        });
    }
    BoundCastInfo::new(move |input, result, count, params| {
        try_map_values::<i64, i64>(input, result, count, params, |value| {
            try_cast_timestamp(value, precision, target)
                .ok_or_else(|| timestamp_cast_error(Timestamp::is_finite_raw(value), target))
        })
    })
}

/// `TryCastLoop<date_t, timestamp_*_t, TryCast>`: the timestamp at midnight, scaled to the
/// target's precision.
fn date_to_timestamp(precision: i64) -> BoundCastInfo {
    let target = Temporal::Timestamp { precision, tz: false };
    BoundCastInfo::new(move |source, result, count, params| {
        try_map_values::<Date, i64>(source, result, count, params, |date| {
            Timestamp::from_date(date)
                .and_then(|us| ts::cast_precision(us.0, ts::US_PRECISION, precision))
                .ok_or_else(|| cast_exception(Temporal::Date, i64::from(date.0), target))
        })
    })
}

/// DuckDB's `DateCastSwitch`.
fn date_cast(target: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    Some(match target.id() {
        L::Varchar => to_text::<Date>(|date, out| {
            date.write_to(out);
            Ok(())
        }),
        L::Timestamp | L::TimestampTz => date_to_timestamp(ts::US_PRECISION),
        L::TimestampNs | L::TimestampTzNs => date_to_timestamp(ts::NS_PRECISION),
        L::TimestampSec => date_to_timestamp(ts::SEC_PRECISION),
        L::TimestampMs => date_to_timestamp(ts::MS_PRECISION),
        _ => return None,
    })
}

/// DuckDB's `TimeCastSwitch`, `TimeNsCastSwitch` and `TimeTzCastSwitch`.
fn time_cast(source: &LogicalType, target: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    Some(match (source.id(), target.id()) {
        (L::Time, L::Varchar) => to_text::<Time>(Time::write_to),
        // `TryCastTimeBase` scaling up; a `TIME` always fits.
        (L::Time, L::TimeNs) => BoundCastInfo::new(|source, result, count, params| {
            try_map_values::<Time, TimeNs>(source, result, count, params, |time| {
                time.to_time_ns()
                    .map_err(|_| cast_exception(Temporal::Time, time.0, Temporal::TimeNs))
            })
        }),
        (L::Time, L::TimeTz) => map::<Time, TimeTz>(TimeTz::from_time),
        (L::TimeNs, L::Varchar) => to_text::<TimeNs>(TimeNs::write_to),
        (L::TimeNs, L::Time) => map::<TimeNs, Time>(TimeNs::to_time),
        (L::TimeTz, L::Varchar) => to_text::<TimeTz>(TimeTz::write_to),
        (L::TimeTz, L::Time) => map::<TimeTz, Time>(TimeTz::time),
        _ => return None,
    })
}

/// DuckDB 2.0.1's `TimestampCastSwitch`, `TimestampTzCastSwitch`, `TimestampTzNsCastSwitch`,
/// `TimestampNsCastSwitch`, `TimestampMsCastSwitch` and `TimestampSecCastSwitch`.
#[allow(
    clippy::match_same_arms,
    reason = "one arm per case of the C++ timestamp cast switches"
)]
fn timestamp_cast(source: &LogicalType, target: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    let from = Temporal::of(source)?;
    let Temporal::Timestamp { precision, .. } = from else {
        return None;
    };
    let to = Temporal::of(target);
    let try_cast = || to.map(|to| timestamp_try_cast(from, precision, to));
    let try_cast_error = || to.map(|to| timestamp_try_cast_error(precision, to));
    match (source.id(), target.id()) {
        (L::Timestamp, L::Varchar) => Some(to_text::<Timestamp>(Timestamp::write_to)),
        (L::Timestamp, L::Date) => Some(map::<Timestamp, Date>(Timestamp::to_date)),
        (L::Timestamp, L::Time | L::TimeTz | L::TimestampNs | L::TimestampTzNs) => try_cast_error(),
        (L::Timestamp, L::TimestampTz) => Some(BoundCastInfo::reinterpret()),
        (L::Timestamp, L::TimestampMs | L::TimestampSec) => try_cast(),

        (L::TimestampTz, L::Varchar) => Some(to_text::<Timestamp>(Timestamp::write_tz_to)),
        (L::TimestampTz, L::TimeTz | L::TimestampNs | L::TimestampTzNs) => try_cast_error(),
        (L::TimestampTz, L::Timestamp) => Some(BoundCastInfo::reinterpret()),
        (L::TimestampTz, L::TimestampMs | L::TimestampSec) => try_cast(),

        (L::TimestampTzNs, L::Varchar) => Some(to_text::<i64>(Timestamp::write_tz_ns_to)),
        (L::TimestampTzNs, L::TimeTz) => try_cast_error(),
        (L::TimestampTzNs, L::TimestampNs) => Some(BoundCastInfo::reinterpret()),
        (L::TimestampTzNs, L::TimestampTz | L::Timestamp | L::TimestampMs | L::TimestampSec) => try_cast(),

        (L::TimestampNs, L::Varchar) => Some(to_text::<i64>(Timestamp::write_ns_to)),
        (L::TimestampNs, L::Date | L::Timestamp | L::TimestampTz | L::TimestampMs) => try_cast(),
        (L::TimestampNs, L::Time | L::TimeNs) => try_cast_error(),

        (L::TimestampMs, L::Varchar) => Some(coarse_to_text(ts::write_ms_to)),
        (
            L::TimestampMs,
            L::Date | L::Time | L::Timestamp | L::TimestampTz | L::TimestampNs | L::TimestampTzNs,
        ) => try_cast_error(),
        (L::TimestampMs, L::TimestampSec) => try_cast(),

        (L::TimestampSec, L::Varchar) => Some(coarse_to_text(ts::write_sec_to)),
        (
            L::TimestampSec,
            L::Date
            | L::Time
            | L::TimestampMs
            | L::Timestamp
            | L::TimestampTz
            | L::TimestampNs
            | L::TimestampTzNs,
        ) => try_cast_error(),
        _ => None,
    }
}

/// Casts whose source is a temporal type (DuckDB's `DateCastSwitch`, `TimeCastSwitch`,
/// `Timestamp*CastSwitch` and `IntervalCastSwitch`).
pub(super) fn cast_switch(source: &LogicalType, target: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    match source.id() {
        L::Date => date_cast(target),
        L::Time | L::TimeNs | L::TimeTz => time_cast(source, target),
        L::Timestamp
        | L::TimestampTz
        | L::TimestampTzNs
        | L::TimestampNs
        | L::TimestampMs
        | L::TimestampSec => timestamp_cast(source, target),
        L::Interval if target.id() == L::Varchar => Some(to_text::<Interval>(|interval, out| {
            interval.write_to(out);
            Ok(())
        })),
        _ => None,
    }
}

/// A VARCHAR -> temporal kernel failing with a per-row message.
fn parse_kernel<O: NativeType>(parse: fn(&[u8], bool) -> RowResult<O>) -> BoundCastInfo {
    BoundCastInfo::new(move |source, result, count, params| {
        let strict = params.strict;
        try_map_strings::<O>(source, result, count, params, |text| parse(text, strict))
    })
}

/// `TryConvertDateCast` accepts a time suffix only if the entire timestamp
/// parses. DATE has a wider range, so validate the suffix separately when
/// the date itself would overflow a microsecond timestamp.
fn parse_date(text: &[u8], strict: bool) -> std::result::Result<Date, roastedduck_types::DateParseError> {
    use roastedduck_types::DateParseError;
    let parsed = Date::parse_prefix(text, strict)?;
    let suffix = &text[parsed.len..];
    if strict || suffix.iter().all(u8::is_ascii_whitespace) {
        return Ok(parsed.date);
    }
    let result = match Timestamp::parse(text, false) {
        Err(TimestampParseError::Range) => {
            let mut probe = b"2000-01-01".to_vec();
            probe.extend_from_slice(suffix);
            Timestamp::parse(&probe, false)
        }
        other => other,
    };
    match result {
        Ok(_) => Ok(parsed.date),
        Err(TimestampParseError::Range) => Err(DateParseError::Range),
        Err(_) => Err(DateParseError::Format),
    }
}

fn parse_timestamp(text: &[u8], use_offset: bool) -> RowResult<Timestamp> {
    Timestamp::parse(text, use_offset)
        .map(|(timestamp, _)| timestamp)
        .map_err(|error: TimestampParseError| RowError::Invalid(error.message(text)))
}

/// VARCHAR -> temporal casts.
pub(super) fn from_string(target: &LogicalType) -> Option<BoundCastInfo> {
    use LogicalTypeId as L;
    Some(match target.id() {
        L::Date => parse_kernel::<Date>(|text, strict| {
            parse_date(text, strict).map_err(|error| RowError::Invalid(error.message(text)))
        }),
        L::Time => parse_kernel::<Time>(|text, strict| {
            Time::parse(text, strict).ok_or_else(|| RowError::Invalid(Time::conversion_error(text)))
        }),
        L::TimeNs => parse_kernel::<TimeNs>(|text, strict| {
            TimeNs::parse(text, strict).ok_or_else(|| RowError::Invalid(Time::conversion_error(text)))
        }),
        L::TimeTz => parse_kernel::<TimeTz>(|text, strict| {
            TimeTz::parse(text, strict).ok_or_else(|| RowError::Invalid(Time::conversion_error(text)))
        }),
        L::Timestamp => parse_kernel::<Timestamp>(|text, _| parse_timestamp(text, false)),
        L::TimestampTz => parse_kernel::<Timestamp>(|text, _| parse_timestamp(text, true)),
        // 2.0.1 `TryCastErrorMessage` to `timestamp_tz_ns_t`: the nanosecond parse with offsets.
        L::TimestampTzNs => parse_kernel::<i64>(|text, _| {
            let (timestamp, nanos) = Timestamp::parse(text, true)
                .map_err(|error: TimestampParseError| RowError::Invalid(error.message(text)))?;
            timestamp
                .to_timestamp_ns(nanos)
                .ok_or_else(|| RowError::Invalid(TimestampParseError::Format.message(text)))
        }),
        // These report DuckDB's generic message, naming the physical type.
        L::TimestampNs => parse_kernel::<i64>(|text, _| {
            Timestamp::parse_ns(text).map_err(|_| could_not_convert(text, PhysicalType::Int64))
        }),
        L::TimestampMs => parse_kernel::<i64>(|text, _| {
            ts::parse_ms(text).ok_or_else(|| could_not_convert(text, PhysicalType::Int64))
        }),
        L::TimestampSec => parse_kernel::<i64>(|text, _| {
            ts::parse_sec(text).ok_or_else(|| could_not_convert(text, PhysicalType::Int64))
        }),
        L::Interval => parse_kernel::<Interval>(|text, _| {
            Interval::parse_detailed(text).map_err(|error| match error {
                IntervalParseError::Reported(error) => {
                    RowError::InvalidBytes(error.raw_message_bytes().to_vec())
                }
                IntervalParseError::Cast(error) => RowError::Error(error),
            })
        }),
        _ => return None,
    })
}
