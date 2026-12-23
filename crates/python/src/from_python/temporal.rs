//! `datetime` objects as values of the engine. The fields are read as attributes, because a
//! subclass may compute them.

use crate::error::{Result, invalid_input};
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyString;
use roastedduck_common::{Error, byte_format};
use roastedduck_types::{Date, Interval, LogicalType, LogicalTypeId as Id, Time, TimeTz, Timestamp, Value};

fn field(object: &Bound<'_, PyAny>, name: &Bound<'_, PyString>) -> Result<i32> {
    let value = object.getattr(name)?.extract::<i64>()?;
    i32::try_from(value)
        .map_err(|_| invalid_input("Attribute of a date or time object does not fit a 32-bit integer"))
}

pub fn date(object: &Bound<'_, PyAny>) -> Result<Date> {
    let py = object.py();
    let year = field(object, intern!(py, "year"))?;
    let month = field(object, intern!(py, "month"))?;
    let day = field(object, intern!(py, "day"))?;
    Date::from_ymd(year, month, day)
        .ok_or_else(|| Error::conversion(format!("Date out of range: {year}-{month}-{day}")).into())
}

/// The time of day of a `time` or `datetime`, without its zone.
pub fn time_of_day(object: &Bound<'_, PyAny>) -> Result<Time> {
    let py = object.py();
    let hour = field(object, intern!(py, "hour"))?;
    let minute = field(object, intern!(py, "minute"))?;
    let second = field(object, intern!(py, "second"))?;
    let micros = field(object, intern!(py, "microsecond"))?;
    if !Time::is_valid_hms(hour, minute, second, micros) {
        return Err(invalid_input(format!(
            "Time out of range: {hour}:{minute}:{second}.{micros}"
        )));
    }
    Ok(Time::from_hms_micros(hour, minute, second, micros))
}

pub fn time(object: &Bound<'_, PyAny>) -> Result<Value> {
    let py = object.py();
    let time = time_of_day(object)?;
    let zone = object.getattr(intern!(py, "tzinfo"))?;
    if zone.is_none() {
        return Ok(Value::time(time));
    }
    // Without a date the offset of the zone cannot be ambiguous.
    let offset = Delta::read(&zone.call_method1(intern!(py, "utcoffset"), (py.None(),))?)?;
    let invalid = |part: &str| {
        invalid_input(format!(
            "Failed to convert 'tzinfo' object, utcoffset returned an invalid timedelta ({part})"
        ))
    };
    if offset.days != 0 {
        return Err(invalid("days"));
    }
    if offset.micros != 0 {
        return Err(invalid("microseconds"));
    }
    Ok(Value::time_tz(TimeTz::new(time, offset.seconds as i32)))
}

/// The date and time of a `datetime`, without its zone.
pub fn local_timestamp(object: &Bound<'_, PyAny>) -> Result<Timestamp> {
    combine(date(object)?, time_of_day(object)?)
}

fn combine(date: Date, time: Time) -> Result<Timestamp> {
    Timestamp::from_datetime(date, time)
        .ok_or_else(|| Error::conversion("Date and time not in timestamp range").into())
}

pub fn datetime(object: &Bound<'_, PyAny>, target: &LogicalType) -> Result<Value> {
    let py = object.py();
    let timestamp = local_timestamp(object)?;
    let zone = object.getattr(intern!(py, "tzinfo"))?;
    if !zone.is_none() {
        let offset = Delta::read(&zone.call_method1(intern!(py, "utcoffset"), (object,))?)?;
        let instant = timestamp
            .0
            .checked_sub(offset.total_micros())
            .map(Timestamp)
            .filter(|timestamp| timestamp.is_finite())
            .ok_or_else(|| Error::conversion("Date and time not in timestamp range"))?;
        return Ok(Value::timestamp_tz(instant));
    }
    match target.id() {
        Id::Unknown | Id::Timestamp => Ok(Value::timestamp(timestamp)),
        Id::TimestampSec | Id::TimestampMs | Id::TimestampNs => Err(Error::not_implemented(byte_format!(
            "Conversion from 'datetime' to type {} is not implemented yet",
            target.to_bytes()
        ))
        .into()),
        _ => Err(Error::conversion(byte_format!(
            "Could not convert 'datetime' to type {}",
            target.to_bytes()
        ))
        .into()),
    }
}

/// The fields of a `timedelta`.
struct Delta {
    days: i64,
    seconds: i64,
    micros: i64,
}

impl Delta {
    fn read(object: &Bound<'_, PyAny>) -> Result<Self> {
        let py = object.py();
        Ok(Self {
            days: object.getattr(intern!(py, "days"))?.extract()?,
            seconds: object.getattr(intern!(py, "seconds"))?.extract()?,
            micros: object.getattr(intern!(py, "microseconds"))?.extract()?,
        })
    }

    fn total_micros(&self) -> i64 {
        self.days * Interval::MICROS_PER_DAY + self.seconds * Interval::MICROS_PER_SEC + self.micros
    }
}

pub fn interval(object: &Bound<'_, PyAny>) -> Result<Value> {
    let delta = Delta::read(object)?;
    Ok(Value::interval(Interval {
        months: 0,
        days: delta.days as i32,
        micros: delta.seconds * Interval::MICROS_PER_SEC + delta.micros,
    }))
}
