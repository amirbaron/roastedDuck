//! `ICUDateFunc` (DuckDB's `icu-datefunc.cpp` and `icu-datefunc.hpp`): the bind data
//! holding a calendar in the session's time zone and calendar, and the calendar helpers
//! every ICU date function uses. Also `TZCalendar` (`tz_calendar.hpp`).

use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{BindInput, FunctionClient, FunctionData, ScalarFunction};
use roastedduck_types::timestamp::combine_units;
use roastedduck_types::{DataChunk, Interval, LogicalType, TimeTz, Timestamp, Vector};

use crate::datetime::{Calendar, System, TimeZone, field};
use crate::icu_helpers;

/// `Interval::MICROS_PER_MSEC`.
pub(crate) const MICROS_PER_MSEC: i64 = 1000;

/// `CalendarPtr`: calendars are copied per chunk, as DuckDB does.
pub(crate) type CalendarPtr = Box<Calendar>;

/// `ICUDateFunc::BindData`: the session's time zone and calendar settings and a calendar
/// set up for them.
#[derive(Clone, Debug)]
pub(crate) struct BindData {
    pub tz_setting: String,
    pub cal_setting: String,
    pub calendar: CalendarPtr,
}

impl BindData {
    /// `BindData(const string &tz_setting, const string &cal_setting)`.
    pub fn new(tz_setting: &str, cal_setting: &str) -> Result<Self> {
        Ok(Self {
            tz_setting: tz_setting.to_owned(),
            cal_setting: cal_setting.to_owned(),
            calendar: Self::init_calendar(tz_setting, cal_setting)?,
        })
    }

    /// `BindData(ClientContext &context)`: reads the `TimeZone` and `Calendar` settings.
    pub fn from_client(client: &FunctionClient) -> Result<Self> {
        roastedduck_function::client::note_session_dependency();
        let (tz_setting, cal_setting) = session_settings(client);
        Self::new(&tz_setting, &cal_setting)
    }

    /// `BindData::InitCalendar`: a time zone that is not known gives UTC. Postgres always
    /// assumes times are given in the proleptic Gregorian calendar, which is what the
    /// Gregorian calendar here implements.
    fn init_calendar(tz_setting: &str, cal_setting: &str) -> Result<CalendarPtr> {
        let zone = TimeZone::try_create(tz_setting).unwrap_or_else(TimeZone::utc);
        let system =
            System::from_name(cal_setting).ok_or_else(|| Error::internal("Unable to create calendar."))?;
        Ok(Box::new(Calendar::new(system, zone)))
    }

    /// `BindData::Equals`.
    pub fn equals(&self, other: &Self) -> bool {
        self.calendar.is_equivalent_to(&other.calendar)
    }
}

impl FunctionData for BindData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn equals(&self, other: &dyn FunctionData) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| Self::equals(self, other))
    }
}

/// The session's `TimeZone` and `Calendar` settings (`TryGetCurrentSetting`): the time
/// zone is empty and the calendar `gregorian` if they are not set.
pub(crate) fn session_settings(client: &FunctionClient) -> (String, String) {
    let settings = client.settings();
    let get = |name: &str| {
        settings
            .as_ref()
            .and_then(|settings| settings.current_setting(name).ok())
            .filter(|value| !value.is_null())
            .and_then(|value| value.to_varchar().ok())
    };
    let tz_setting = get("TimeZone").unwrap_or_default();
    let cal_setting = get("Calendar").unwrap_or_else(|| "gregorian".to_owned());
    (tz_setting, cal_setting)
}

/// `ICUDateFunc::Bind`: binds a default calendar object for use by the function.
pub(crate) fn bind(
    _function: &mut ScalarFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    Ok(Some(Arc::new(BindData::from_client(input.client)?)))
}

/// The bind data of a call bound by [`bind`] (or a bind data embedding it).
pub(crate) fn bind_data<T: 'static>(data: Option<&Arc<dyn FunctionData>>) -> Result<&T> {
    data.and_then(|data| data.as_any().downcast_ref::<T>())
        .ok_or_else(|| Error::internal("ICU function called without its bind data"))
}

/// A time zone name resolved by a [`CalendarCache`].
#[derive(Debug)]
struct CacheEntry {
    tz_id: Box<[u8]>,
    /// A copy of the base calendar in the time zone, or the error of an unknown name.
    calendar: std::result::Result<Calendar, String>,
}

/// `ICUDateFunc::CalendarCacheState`: the calendars of the time zones a call named so far.
/// Resolving a name looks it up and builds a zone and a calendar for it, so functions with
/// a time zone per row resolve each distinct one only once per thread.
#[derive(Debug)]
pub(crate) struct CalendarCache {
    base_calendar: Calendar,
    entries: Vec<CacheEntry>,
    index: HashMap<Box<[u8]>, usize>,
    /// The entry of the previous row, which the next row usually shares.
    last: usize,
}

impl CalendarCache {
    pub fn new(base: &Calendar) -> Self {
        Self {
            base_calendar: base.clone(),
            entries: Vec::new(),
            index: HashMap::new(),
            last: 0,
        }
    }

    /// `ICUDateFunc::InitCalendarCache`: the cache of a function call, created over the
    /// calendar of its [`BindData`] on first use.
    pub fn of_call<'a>(local: &'a mut Option<Box<dyn Any + Send>>, base: &Calendar) -> Result<&'a mut Self> {
        local
            .get_or_insert_with(|| Box::new(Self::new(base)))
            .downcast_mut()
            .ok_or_else(|| Error::internal("ICU function called with the state of another function"))
    }

    /// The calendar in the session's time zone.
    pub fn base_calendar(&mut self) -> &mut Calendar {
        &mut self.base_calendar
    }

    /// `CalendarCacheState::GetEntry`.
    fn entry(&mut self, tz_id: &[u8]) -> &mut CacheEntry {
        if self
            .entries
            .get(self.last)
            .is_none_or(|entry| *entry.tz_id != *tz_id)
        {
            self.last = match self.index.get(tz_id) {
                Some(&position) => position,
                None => self.resolve(tz_id),
            };
        }
        &mut self.entries[self.last]
    }

    fn resolve(&mut self, tz_id: &[u8]) -> usize {
        // The lookup may normalise the name; the key is the original.
        let mut tz_str = String::from_utf8_lossy(tz_id).into_owned();
        let calendar = icu_helpers::get_time_zone_or_message(&mut tz_str).map(|zone| {
            let mut calendar = self.base_calendar.clone();
            calendar.set_time_zone(zone);
            calendar
        });
        let position = self.entries.len();
        self.entries.push(CacheEntry {
            tz_id: tz_id.into(),
            calendar,
        });
        self.index.insert(tz_id.into(), position);
        position
    }

    /// `CalendarCacheState::TryGetCalendar`: the calendar in time zone `tz_id`, or DuckDB's
    /// message if the zone is not known.
    pub fn try_calendar(&mut self, tz_id: &[u8]) -> std::result::Result<&mut Calendar, &str> {
        match &mut self.entry(tz_id).calendar {
            Ok(calendar) => Ok(calendar),
            Err(message) => Err(message),
        }
    }

    /// `CalendarCacheState::GetCalendar`: the calendar in time zone `tz_id`.
    pub fn calendar(&mut self, tz_id: &[u8]) -> Result<&mut Calendar> {
        self.try_calendar(tz_id).map_err(Error::not_implemented)
    }

    /// `CalendarCacheState::SetTimeZone`: moves `calendar` to time zone `tz_id`.
    pub fn set_time_zone(&mut self, calendar: &mut Calendar, tz_id: &[u8]) -> Result<()> {
        calendar.set_time_zone(self.calendar(tz_id)?.time_zone().clone());
        Ok(())
    }
}

/// `Timestamp::TryCombineUnits(millis, micros, MICROS_PER_MSEC)`.
fn combine_micros(millis: i64, micros: u64) -> Option<Timestamp> {
    // Adding an interval can leave a negative part, which DuckDB passes on in the unsigned type.
    combine_units(millis, micros as i64, MICROS_PER_MSEC).map(Timestamp)
}

/// `ICUDateFunc::GetTimeUnsafe`: the calendar's time plus `micros`, expected in range.
pub(crate) fn get_time_unsafe(calendar: &mut Calendar, micros: u64) -> Result<Timestamp> {
    let millis = calendar.time();
    if calendar.has_failed() {
        return Err(Error::internal("Unable to get calendar time."));
    }
    // Converting whole milliseconds back to microseconds can overflow.
    combine_micros(millis, micros)
        .ok_or_else(|| Error::out_of_range("Unable to get calendar time: timestamp out of range"))
}

/// `ICUDateFunc::TryGetTime`: the calendar's time plus `micros`, or `None` if it is out
/// of range.
pub(crate) fn try_get_time(calendar: &mut Calendar, micros: u64) -> Option<Timestamp> {
    let millis = calendar.time();
    if calendar.has_failed() {
        return None;
    }
    combine_micros(millis, micros).filter(|result| result.is_finite())
}

/// `ICUDateFunc::GetTime`: the calendar's time plus `micros`, or DuckDB's overflow error.
pub(crate) fn get_time(calendar: &mut Calendar, micros: u64) -> Result<Timestamp> {
    try_get_time(calendar, micros).ok_or_else(|| Error::conversion("ICU date overflows timestamp range"))
}

/// `ICUDateFunc::TryGetTimeNS`: the calendar's time plus `nanos`, in nanoseconds, or `None`
/// if it is out of range.
pub(crate) fn try_get_time_ns(calendar: &mut Calendar, nanos: u64) -> Option<i64> {
    let micros = try_get_time(calendar, nanos / Interval::NANOS_PER_MICRO as u64)?;
    micros.to_timestamp_ns((nanos % Interval::NANOS_PER_MICRO as u64) as i32)
}

/// `ICUDateFunc::GetTimeNS`.
pub(crate) fn get_time_ns(calendar: &mut Calendar, nanos: u64) -> Result<i64> {
    try_get_time_ns(calendar, nanos).ok_or_else(|| Error::conversion("ICU date overflows timestamp_ns range"))
}

/// `ICUDateFunc::SetTimeNS`: sets the calendar to the nanosecond instant `date` and returns
/// the ns below the ms.
pub(crate) fn set_time_ns(calendar: &mut Calendar, date: i64) -> u64 {
    let mut millis = date / Interval::NANOS_PER_MSEC;
    let mut nanos = date % Interval::NANOS_PER_MSEC;
    if nanos < 0 {
        millis -= 1;
        nanos += Interval::NANOS_PER_MSEC;
    }
    calendar.set_time(millis);
    nanos as u64
}

/// `ICUDateFunc::SetTime`: sets the calendar to `date` and returns the µs below the ms.
pub(crate) fn set_time(calendar: &mut Calendar, date: Timestamp) -> u64 {
    let mut millis = date.0 / MICROS_PER_MSEC;
    let mut micros = date.0 % MICROS_PER_MSEC;
    if micros < 0 {
        millis -= 1;
        micros += MICROS_PER_MSEC;
    }
    calendar.set_time(millis);
    micros as u64
}

/// `ICUDateFunc::ExtractField`.
pub(crate) fn extract_field(calendar: &mut Calendar, field: usize) -> Result<i32> {
    let result = calendar.get(field);
    // A date the calendar cannot represent is something the query asked for, not a defect.
    if calendar.has_failed() {
        return Err(Error::conversion("Unable to extract calendar part"));
    }
    Ok(result)
}

/// `ICUDateFunc::SubtractField`.
pub(crate) fn subtract_field(calendar: &mut Calendar, field: usize, end_date: Timestamp) -> Result<i32> {
    let sub = calendar.field_difference(end_date.0 / MICROS_PER_MSEC, field);
    if calendar.has_failed() {
        return Err(Error::conversion("Unable to subtract calendar part"));
    }
    Ok(sub)
}

/// The total UTC offset of the calendar's time in seconds (`ZONE_OFFSET + DST_OFFSET`).
pub(crate) fn extract_offset_seconds(calendar: &mut Calendar) -> Result<i32> {
    let offset = extract_field(calendar, field::ZONE_OFFSET)? + extract_field(calendar, field::DST_OFFSET)?;
    Ok(offset / 1000)
}

/// `ICUDateFunc::TryGetTimeTZOffset`: the UTC offset of the calendar's time in seconds, or
/// `TimeTZOffsetError` if a TIMETZ cannot represent it.
pub(crate) fn try_time_tz_offset(calendar: &mut Calendar) -> Result<std::result::Result<i32, String>> {
    let offset = extract_offset_seconds(calendar)?;
    if (TimeTz::MIN_OFFSET..=TimeTz::MAX_OFFSET).contains(&offset) {
        return Ok(Ok(offset));
    }
    let interval = Interval::new(0, 0, i64::from(offset) * Interval::MICROS_PER_SEC);
    Ok(Err(format!(
        "Time zone offset {interval} is out of range, expected a value between -15:59:59 and +15:59:59"
    )))
}

/// `ICUDateFunc::GetTimeTZOffset`.
pub(crate) fn time_tz_offset(calendar: &mut Calendar) -> Result<i32> {
    try_time_tz_offset(calendar)?.map_err(Error::out_of_range)
}

/// `TZCalendar`: a calendar with its Gregorian-ness and whether intervals apply to it.
#[derive(Debug)]
pub(crate) struct TzCalendar {
    pub calendar: CalendarPtr,
    pub is_gregorian: bool,
    pub supports_intervals: bool,
}

impl TzCalendar {
    /// `TZCalendar(Calendar &calendar_p, const string &cal_setting)`.
    pub fn new(calendar: &Calendar, cal_setting: &str) -> Self {
        let calendar = Box::new(calendar.clone());
        Self {
            is_gregorian: cal_setting.is_empty() || cal_setting.eq_ignore_ascii_case("gregorian"),
            supports_intervals: calendar.maximum(field::MONTH) < 12, // 0-based
            calendar,
        }
    }
}

/// `TruncCast<timestamp_tz_ns_t, timestamp_tz_t>` of the `TIMESTAMPTZ_NS` arguments at `columns`:
/// the nanosecond instants floored to microseconds (`Timestamp::SplitTime`, infinities kept),
/// so the 2.0.1 `TIMESTAMPTZ_NS` overloads of the ICU functions run their `TIMESTAMPTZ` kernels.
pub(crate) fn trunc_ns_args(args: &DataChunk, columns: &[usize]) -> Result<DataChunk> {
    let count = args.len();
    let mut out: Vec<Vector> = (0..args.column_count()).map(|i| args.column(i).clone()).collect();
    for &index in columns {
        let column = &out[index];
        let mut column = if column.is_constant() {
            column.clone()
        } else {
            column.flattened(count)
        };
        let rows = if column.is_constant() { 1 } else { count };
        for value in column.values_mut::<i64>().iter_mut().take(rows) {
            if Timestamp::is_finite_raw(*value) {
                *value = value.div_euclid(Interval::NANOS_PER_MICRO);
            }
        }
        out[index] = column.reinterpret(LogicalType::TIMESTAMP_TZ)?;
    }
    Ok(DataChunk::new(out, count))
}

/// Defines a kernel over `TIMESTAMPTZ_NS` arguments at the given columns that runs `$inner` on
/// their truncated microseconds (see [`trunc_ns_args`]).
macro_rules! ns_kernel {
    ($name:ident, $inner:path, [$($column:expr),+]) => {
        fn $name(
            args: &roastedduck_types::DataChunk,
            state: &mut roastedduck_function::FunctionState,
            result: &mut roastedduck_types::Vector,
        ) -> roastedduck_common::Result<()> {
            let args = $crate::icu_datefunc::trunc_ns_args(args, &[$($column),+])?;
            $inner(&args, state, result)
        }
    };
}
pub(crate) use ns_kernel;
