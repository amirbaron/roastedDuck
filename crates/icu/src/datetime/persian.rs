//! The Persian and the Indian calendars (`persian.hpp`, `persian.cpp`).

use super::calendar::{Calendar, Limits, SHARED, field as F};
use super::grego::{self, JULIAN_1970_CE};
use super::gregorian::normalize_month;

// Persian (Solar Hijri): six months of 31 days, five of 30, and a last month of 29 days that
// gains a day in a leap year.

/// The first day of the first Persian year, as a Julian day.
const PERSIAN_EPOCH: i32 = 1_948_320;

/// The days before every month, counted from 0.
const PERSIAN_DAYS_BEFORE: [i32; 12] = [0, 31, 62, 93, 124, 155, 186, 216, 246, 276, 306, 336];

pub(super) const PERSIAN_LIMITS: Limits = [
    [0, 0, 0, 0],                                   // ERA
    [-5_000_000, -5_000_000, 5_000_000, 5_000_000], // YEAR
    [0, 0, 11, 11],                                 // MONTH
    [1, 1, 52, 53],                                 // WEEK_OF_YEAR
    SHARED,                                         // WEEK_OF_MONTH
    [1, 1, 29, 31],                                 // DATE
    [1, 1, 365, 366],                               // DAY_OF_YEAR
    SHARED,                                         // DAY_OF_WEEK
    [1, 1, 5, 5],                                   // DAY_OF_WEEK_IN_MONTH
    SHARED,                                         // AM_PM
    SHARED,                                         // HOUR
    SHARED,                                         // HOUR_OF_DAY
    SHARED,                                         // MINUTE
    SHARED,                                         // SECOND
    SHARED,                                         // MILLISECOND
    SHARED,                                         // ZONE_OFFSET
    SHARED,                                         // DST_OFFSET
    [-5_000_000, -5_000_000, 5_000_000, 5_000_000], // YEAR_WOY
    SHARED,                                         // DOW_LOCAL
    [-5_000_000, -5_000_000, 5_000_000, 5_000_000], // EXTENDED_YEAR
    SHARED,                                         // JULIAN_DAY
    SHARED,                                         // MILLISECONDS_IN_DAY
    SHARED,                                         // IS_LEAP_MONTH
    [0, 0, 11, 11],                                 // ORDINAL_MONTH
];

/// The years in which the 33 year cycle predicts a leap year that the astronomical calendar
/// does not have, in ascending order.
const PERSIAN_NON_LEAP_YEARS: &[i64] = &[
    1502, 1601, 1634, 1667, 1700, 1733, 1766, 1799, 1832, 1865, 1898, 1931, 1964, 1997, 2030, 2059, 2063,
    2096, 2129, 2158, 2162, 2191, 2195, 2224, 2228, 2257, 2261, 2290, 2294, 2323, 2327, 2356, 2360, 2389,
    2393, 2422, 2426, 2455, 2459, 2488, 2492, 2521, 2525, 2554, 2558, 2587, 2591, 2620, 2624, 2653, 2657,
    2686, 2690, 2719, 2723, 2748, 2752, 2756, 2781, 2785, 2789, 2818, 2822, 2847, 2851, 2855, 2880, 2884,
    2888, 2913, 2917, 2921, 2946, 2950, 2954, 2979, 2983, 2987,
];

/// Whether a year is not a leap year although the cycle predicts that.
fn is_corrected_year(year: i64) -> bool {
    PERSIAN_NON_LEAP_YEARS.binary_search(&year).is_ok()
}

fn is_persian_leap_year(year: i32) -> bool {
    let year = i64::from(year);
    if is_corrected_year(year) {
        return false;
    }
    is_corrected_year(year - 1) || (year * 25 + 11) % 33 < 8
}

/// The day a year starts on, relative to the epoch (`FirstDayOfYear`).
fn persian_year_start(year: i64) -> i64 {
    365 * (year - 1) + (8 * year + 21).div_euclid(33) - i64::from(is_corrected_year(year - 1))
}

pub(super) fn persian_month_start(calendar: &mut Calendar, eyear: i32, month: i32) -> i64 {
    let Some((eyear, month)) = normalize_month(eyear, month) else {
        calendar.fail();
        return 0;
    };
    i64::from(PERSIAN_EPOCH - 1 + PERSIAN_DAYS_BEFORE[month as usize]) + persian_year_start(i64::from(eyear))
}

pub(super) fn persian_month_length(eyear: i32, month: i32) -> i32 {
    let eyear = eyear.wrapping_add(month.div_euclid(12));
    match month.rem_euclid(12) {
        0..=5 => 31,
        11 if !is_persian_leap_year(eyear) => 29,
        _ => 30,
    }
}

pub(super) fn persian_year_length(eyear: i32) -> i32 {
    if is_persian_leap_year(eyear) { 366 } else { 365 }
}

pub(super) fn compute_persian_fields(calendar: &mut Calendar, julian_day: i32) {
    let days = i64::from(julian_day) - i64::from(PERSIAN_EPOCH);
    let mut year = (33 * days + 3).div_euclid(12053) + 1;
    let mut doy = (days - persian_year_start(year)) as i32;
    // a corrected year is one day shorter, so its last day already belongs to the next year
    if doy == 365 && is_corrected_year(year) {
        year += 1;
        doy = 0;
    }

    // the first six months are 31 days long and the rest are 30
    let month = if doy < 216 { doy / 31 } else { (doy - 6) / 30 };
    let dom = doy + 1 - PERSIAN_DAYS_BEFORE[month as usize];

    set_fields(calendar, year as i32, month, dom, doy + 1);
}

/// Sets the fields of a calendar with a single era.
pub(super) fn set_fields(calendar: &mut Calendar, year: i32, month: i32, dom: i32, doy: i32) {
    calendar.internal_set(F::ERA, 0);
    calendar.internal_set(F::YEAR, year);
    calendar.internal_set(F::EXTENDED_YEAR, year);
    calendar.internal_set(F::MONTH, month);
    calendar.internal_set(F::ORDINAL_MONTH, month);
    calendar.internal_set(F::DATE, dom);
    calendar.internal_set(F::DAY_OF_YEAR, doy);
}

// Indian national (Saka): a first month that follows the Gregorian leap years and is 30 or 31
// days long, then five months of 31 days and six of 30.

/// The Gregorian year that the Saka era starts in, and the day of that year it starts on.
const INDIAN_ERA_START: i32 = 78;
const INDIAN_YEAR_START: i32 = 80;

pub(super) const INDIAN_LIMITS: Limits = [
    [0, 0, 0, 0],                                   // ERA
    [-5_000_000, -5_000_000, 5_000_000, 5_000_000], // YEAR
    [0, 0, 11, 11],                                 // MONTH
    [1, 1, 52, 53],                                 // WEEK_OF_YEAR
    SHARED,                                         // WEEK_OF_MONTH
    [1, 1, 30, 31],                                 // DATE
    [1, 1, 365, 366],                               // DAY_OF_YEAR
    SHARED,                                         // DAY_OF_WEEK
    [-1, -1, 5, 5],                                 // DAY_OF_WEEK_IN_MONTH
    SHARED,                                         // AM_PM
    SHARED,                                         // HOUR
    SHARED,                                         // HOUR_OF_DAY
    SHARED,                                         // MINUTE
    SHARED,                                         // SECOND
    SHARED,                                         // MILLISECOND
    SHARED,                                         // ZONE_OFFSET
    SHARED,                                         // DST_OFFSET
    [-5_000_000, -5_000_000, 5_000_000, 5_000_000], // YEAR_WOY
    SHARED,                                         // DOW_LOCAL
    [-5_000_000, -5_000_000, 5_000_000, 5_000_000], // EXTENDED_YEAR
    SHARED,                                         // JULIAN_DAY
    SHARED,                                         // MILLISECONDS_IN_DAY
    SHARED,                                         // IS_LEAP_MONTH
    [0, 0, 11, 11],                                 // ORDINAL_MONTH
];

/// Whether a Saka year is a leap year.
const fn is_indian_leap_year(year: i32) -> bool {
    grego::is_leap_year(year.wrapping_add(INDIAN_ERA_START))
}

/// The days of a Saka year before a month.
const fn indian_days_before(year: i32, month: i32) -> i32 {
    let first_month = 30 + is_indian_leap_year(year) as i32;
    match month {
        0 => 0,
        1..=6 => first_month + (month - 1) * 31,
        _ => first_month + 5 * 31 + (month - 6) * 30,
    }
}

pub(super) fn indian_month_start(calendar: &mut Calendar, eyear: i32, month: i32) -> i64 {
    let Some((eyear, month)) = normalize_month(eyear, month) else {
        calendar.fail();
        return 0;
    };
    // the year starts on the day after the vernal equinox
    let equinox = if is_indian_leap_year(eyear) { 21 } else { 22 };
    let year_start = grego::fields_to_day(eyear.wrapping_add(INDIAN_ERA_START), 2, equinox);
    // DuckDB counts from noon and truncates, which rounds up before the Julian epoch
    let start = year_start + i64::from(JULIAN_1970_CE + indian_days_before(eyear, month));
    if start > 0 { start - 1 } else { start }
}

pub(super) fn indian_month_length(eyear: i32, month: i32) -> i32 {
    let eyear = eyear.wrapping_add(month.div_euclid(12));
    match month.rem_euclid(12) {
        0 => 30 + i32::from(is_indian_leap_year(eyear)),
        1..=5 => 31,
        _ => 30,
    }
}

pub(super) const fn indian_year_length(eyear: i32) -> i32 {
    if is_indian_leap_year(eyear) { 366 } else { 365 }
}

pub(super) fn compute_indian_fields(calendar: &mut Calendar) {
    let gregorian_year = calendar.gregorian.year;
    // the day within the Gregorian year, from 0
    let doy = calendar.gregorian.doy - 1;

    let (year, doy) = if doy < INDIAN_YEAR_START {
        // the day is still in the Saka year that started in the previous Gregorian year
        let year = gregorian_year - INDIAN_ERA_START - 1;
        (year, doy + indian_year_length(year) - INDIAN_YEAR_START)
    } else {
        (gregorian_year - INDIAN_ERA_START, doy - INDIAN_YEAR_START)
    };
    let first_month = indian_days_before(year, 1);
    let sixth_month = indian_days_before(year, 6);
    let month = if doy < first_month {
        0
    } else if doy < sixth_month {
        (doy - first_month) / 31 + 1
    } else {
        (doy - sixth_month) / 30 + 6
    };
    let dom = doy - indian_days_before(year, month) + 1;
    set_fields(calendar, year, month, dom, doy + 1);
}
