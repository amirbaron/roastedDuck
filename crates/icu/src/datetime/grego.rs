//! Proleptic Gregorian calendar arithmetic shared by the time zones and the calendars
//! (`grego.hpp`). Years are extended years: 0 is 1 BCE, -1 is 2 BCE, and so on.
//!
//! `FloorDiv` is [`i32::div_euclid`] and [`i32::rem_euclid`] here: the divisors are positive.

pub(super) const MILLIS_PER_SECOND: i64 = 1000;
pub(super) const MILLIS_PER_MINUTE: i64 = 60 * MILLIS_PER_SECOND;
pub(super) const MILLIS_PER_HOUR: i64 = 60 * MILLIS_PER_MINUTE;
pub(super) const MILLIS_PER_DAY: i64 = 24 * MILLIS_PER_HOUR;
pub(super) const MILLIS_PER_WEEK: i64 = 7 * MILLIS_PER_DAY;

/// January 1, 1 CE as a Julian day.
pub(super) const JULIAN_1_CE: i32 = 1_721_426;
/// January 1, 1970 CE as a Julian day.
pub(super) const JULIAN_1970_CE: i32 = 2_440_588;

/// The year that the epoch starts in, which fields default to.
pub(super) const EPOCH_YEAR: i32 = 1970;

/// The supported Julian days: others cannot be represented as milliseconds.
pub(super) const MIN_JULIAN: i32 = -0x7F00_0000;
pub(super) const MAX_JULIAN: i32 = 0x7F00_0000;

const DAYS_BEFORE: [[i32; 12]; 2] = [
    [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334],
    [0, 31, 60, 91, 121, 152, 182, 213, 244, 274, 305, 335],
];

const MONTH_LENGTH: [[i32; 12]; 2] = [
    [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31],
    [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31],
];

/// The date fields of a day.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DayFields {
    pub year: i32,
    /// The month, from 0.
    pub month: i32,
    /// The day of the month, from 1.
    pub dom: i32,
    /// The day of the week, from 1 for Sunday.
    pub dow: i32,
    /// The day of the year, from 1.
    pub doy: i32,
}

pub(super) const fn is_leap_year(year: i32) -> bool {
    year & 3 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// The number of days in a month, counted from 0.
pub(super) const fn month_length(month: i32, is_leap: bool) -> i32 {
    MONTH_LENGTH[is_leap as usize][month as usize]
}

/// The number of days in the month before a month, counted from 0.
pub(super) const fn previous_month_length(year: i32, month: i32) -> i32 {
    if month > 0 {
        month_length(month - 1, is_leap_year(year))
    } else {
        31
    }
}

/// The number of days before a month, counted from 0, in its year.
pub(super) const fn days_before_month(month: i32, is_leap: bool) -> i32 {
    DAYS_BEFORE[is_leap as usize][month as usize]
}

/// The days from 1970-01-01 to a year, a month from 0 and a day of the month from 1.
pub(super) fn fields_to_day(year: i32, month: i32, dom: i32) -> i64 {
    let y = i64::from(year) - 1;
    // the Julian calendar day, corrected to the Gregorian calendar and the day within the year
    let julian = 365 * y + y.div_euclid(4) + i64::from(JULIAN_1_CE - 3) + y.div_euclid(400)
        - y.div_euclid(100)
        + 2
        + i64::from(days_before_month(month, is_leap_year(year)))
        + i64::from(dom);
    julian - i64::from(JULIAN_1970_CE)
}

/// The year and the day of the year, from 1, of a day since 1970-01-01.
pub(super) fn day_to_year(day: i32) -> (i32, i32) {
    // convert from the 1970 CE epoch to the 1 CE epoch
    let day = day.wrapping_add(JULIAN_1970_CE - JULIAN_1_CE);
    // the day as a number in the radixes of the 400, 100 and 4 year cycles
    let (n400, rest) = (day.div_euclid(146_097), day.rem_euclid(146_097));
    let (n100, rest) = (rest / 36_524, rest % 36_524);
    let (n4, rest) = (rest / 1461, rest % 1461);
    let (n1, rest) = (rest / 365, rest % 365);
    let year = 400 * n400 + 100 * n100 + 4 * n4 + n1;
    if n100 == 4 || n1 == 4 {
        // December 31 at the end of a 4 or 400 year cycle
        (year, 366)
    } else {
        (year + 1, rest + 1)
    }
}

/// The date fields of a day since 1970-01-01.
pub(super) fn day_to_fields(day: i32) -> DayFields {
    let (year, doy) = day_to_year(day);
    // Gregorian day zero is a Monday
    let dow = (i64::from(day) + i64::from(JULIAN_1970_CE - JULIAN_1_CE) + 1).rem_euclid(7) as i32 + 1;

    let is_leap = is_leap_year(year);
    let march1 = if is_leap { 60 } else { 59 };
    let correction = match doy > march1 {
        true if is_leap => 1,
        true => 2,
        false => 0,
    };
    let month = (12 * (doy - 1 + correction) + 6) / 367;
    DayFields {
        year,
        month,
        dom: doy - days_before_month(month, is_leap),
        dow,
        doy,
    }
}

/// The date fields and the milliseconds within the day of a time in milliseconds since
/// 1970-01-01, unless the time is outside of the supported range.
pub(super) fn time_to_fields(time: i64) -> Option<(DayFields, i32)> {
    let day = i32::try_from(time.div_euclid(MILLIS_PER_DAY)).ok()?;
    Some((day_to_fields(day), time.rem_euclid(MILLIS_PER_DAY) as i32))
}

/// The day of the week, from 1 for Sunday, of a Julian day.
pub(super) const fn julian_day_to_day_of_week(julian: i32) -> i32 {
    (julian as i64 + 1).rem_euclid(7) as i32 + 1
}

/// The milliseconds from 1970-01-01 to a Julian day.
pub(super) const fn julian_day_to_millis(julian: i32) -> i64 {
    (julian as i64 - JULIAN_1970_CE as i64) * MILLIS_PER_DAY
}

/// The number of days to add to a Julian calendar day to obtain the Gregorian calendar day.
pub(super) fn gregorian_shift(eyear: i32) -> i32 {
    let y = i64::from(eyear) - 1;
    (y.div_euclid(400) - y.div_euclid(100) + 2) as i32
}
