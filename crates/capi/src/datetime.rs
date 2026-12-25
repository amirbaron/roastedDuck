//! Date and time conversions (DuckDB's `capi/datetime-c.cpp`).
//!
//! DuckDB 2.0 returns zero when a date or timestamp cannot be composed.

use roastedduck_types::{Date, Time, TimeTz, Timestamp};

use crate::types::*;

/// `duckdb_date_struct duckdb_from_date(duckdb_date date)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_from_date(date: DuckdbDate) -> DuckdbDateStruct {
    let (year, month, day) = Date(date.days).to_ymd();
    DuckdbDateStruct {
        year,
        month: month as i8,
        day: day as i8,
    }
}

/// `duckdb_date duckdb_to_date(duckdb_date_struct date)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_to_date(date: DuckdbDateStruct) -> DuckdbDate {
    DuckdbDate {
        days: try_date(date).map_or(0, |date| date.0),
    }
}

fn try_date(date: DuckdbDateStruct) -> Option<Date> {
    Date::from_ymd(date.year, i32::from(date.month), i32::from(date.day))
}

/// `bool duckdb_is_finite_date(duckdb_date date)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_is_finite_date(date: DuckdbDate) -> bool {
    Date(date.days).is_finite()
}

/// `duckdb_time_struct duckdb_from_time(duckdb_time time)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_from_time(time: DuckdbTime) -> DuckdbTimeStruct {
    let (hour, min, sec, micros) = Time(time.micros).to_hms_micros();
    DuckdbTimeStruct {
        hour: hour as i8,
        min: min as i8,
        sec: sec as i8,
        micros,
    }
}

/// `duckdb_time_tz_struct duckdb_from_time_tz(duckdb_time_tz micros)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_from_time_tz(input: DuckdbTimeTz) -> DuckdbTimeTzStruct {
    let time_tz = TimeTz(input.bits);
    DuckdbTimeTzStruct {
        time: duckdb_from_time(DuckdbTime {
            micros: time_tz.time().0,
        }),
        offset: time_tz.offset(),
    }
}

/// `duckdb_time_tz duckdb_create_time_tz(int64_t micros, int32_t offset)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_create_time_tz(micros: i64, offset: i32) -> DuckdbTimeTz {
    DuckdbTimeTz {
        bits: TimeTz::new(Time(micros), offset).0,
    }
}

/// `duckdb_time duckdb_to_time(duckdb_time_struct time)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_to_time(time: DuckdbTimeStruct) -> DuckdbTime {
    let time = Time::from_hms_micros(
        i32::from(time.hour),
        i32::from(time.min),
        i32::from(time.sec),
        time.micros,
    );
    DuckdbTime { micros: time.0 }
}

/// `duckdb_timestamp_struct duckdb_from_timestamp(duckdb_timestamp ts)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_from_timestamp(ts: DuckdbTimestamp) -> DuckdbTimestampStruct {
    let timestamp = Timestamp(ts.micros);
    let (date, time) = timestamp
        .to_datetime()
        .unwrap_or_else(|| (timestamp.to_date(), Time::MIDNIGHT));
    DuckdbTimestampStruct {
        date: duckdb_from_date(DuckdbDate { days: date.0 }),
        time: duckdb_from_time(DuckdbTime { micros: time.0 }),
    }
}

/// `duckdb_timestamp duckdb_to_timestamp(duckdb_timestamp_struct ts)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_to_timestamp(ts: DuckdbTimestampStruct) -> DuckdbTimestamp {
    // duckdb_to_date would turn an invalid date into a valid epoch day.
    let micros = try_date(ts.date)
        .and_then(|date| Timestamp::from_datetime(date, Time(duckdb_to_time(ts.time).micros)))
        .map_or(0, |timestamp| timestamp.0);
    DuckdbTimestamp { micros }
}

/// `bool duckdb_is_finite_timestamp(duckdb_timestamp ts)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_is_finite_timestamp(ts: DuckdbTimestamp) -> bool {
    Timestamp::is_finite_raw(ts.micros)
}

/// `bool duckdb_is_finite_timestamp_s(duckdb_timestamp_s ts)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_is_finite_timestamp_s(ts: DuckdbTimestampS) -> bool {
    Timestamp::is_finite_raw(ts.seconds)
}

/// `bool duckdb_is_finite_timestamp_ms(duckdb_timestamp_ms ts)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_is_finite_timestamp_ms(ts: DuckdbTimestampMs) -> bool {
    Timestamp::is_finite_raw(ts.millis)
}

/// `bool duckdb_is_finite_timestamp_ns(duckdb_timestamp_ns ts)` (capi/datetime-c.cpp)
#[unsafe(no_mangle)]
pub extern "C" fn duckdb_is_finite_timestamp_ns(ts: DuckdbTimestampNs) -> bool {
    Timestamp::is_finite_raw(ts.nanos)
}
