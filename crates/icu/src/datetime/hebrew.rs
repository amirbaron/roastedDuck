//! The Hebrew calendar (`hebrew.hpp`, `hebrew.cpp`): a lunisolar calendar in which seven years of
//! every nineteen gain a leap month, and in which the length of two of the months varies so that
//! the year does not start on a day the festivals may not fall on.
//!
//! The months are always numbered 0..=12: the leap month is simply absent from a year that does
//! not have one.

use super::calendar::{Calendar, Limit, Limits, SHARED, field as F};
use super::persian::set_fields;

const HESHVAN: i32 = 1;
const KISLEV: i32 = 2;
/// The leap month.
const ADAR_1: i32 = 5;
const ELUL: i32 = 12;
/// Nineteen years hold 235 months.
const MONTHS_IN_CYCLE: i32 = 235;
const YEARS_IN_CYCLE: i32 = 19;

pub(super) const LIMITS: Limits = [
    [0, 0, 0, 0],                                   // ERA
    [-5_000_000, -5_000_000, 5_000_000, 5_000_000], // YEAR
    [0, 0, 12, 12],                                 // MONTH
    [1, 1, 51, 56],                                 // WEEK_OF_YEAR
    SHARED,                                         // WEEK_OF_MONTH
    [1, 1, 29, 30],                                 // DATE
    [1, 1, 353, 385],                               // DAY_OF_YEAR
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
    [0, 0, 11, 12],                                 // ORDINAL_MONTH
];

/// What the length of Heshvan and Kislev depends on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum YearType {
    Deficient,
    Normal,
    Complete,
}

/// The length of a month in a type of year.
const fn length_in_year(month: i32, year_type: YearType) -> i32 {
    match (month, year_type) {
        (HESHVAN, YearType::Complete) | (KISLEV, YearType::Normal | YearType::Complete) => 30,
        // Tishri, Shevat, Adar I, Nisan, Sivan and Av
        (0 | 4 | ADAR_1 | 7 | 9 | 11, _) => 30,
        _ => 29,
    }
}

/// The days before every month, counted from 0, of the types of years without and with a leap
/// month. The last entry is the length of the year.
const DAYS_BEFORE: [[[i32; 14]; 3]; 2] = {
    let types = [YearType::Deficient, YearType::Normal, YearType::Complete];
    let mut result = [[[0; 14]; 3]; 2];
    let mut leap = 0;
    while leap < 2 {
        let mut year_type = 0;
        while year_type < 3 {
            let mut month = 0;
            while month < 13 {
                let absent = leap == 0 && month as i32 == ADAR_1;
                let length = if absent {
                    0
                } else {
                    length_in_year(month as i32, types[year_type])
                };
                result[leap][year_type][month + 1] = result[leap][year_type][month] + length;
                month += 1;
            }
            year_type += 1;
        }
        leap += 1;
    }
    result
};

/// The days before every month of a year.
fn days_before(year: i32, year_type: YearType) -> &'static [i32; 14] {
    &DAYS_BEFORE[usize::from(is_leap_year(year))][year_type as usize]
}

// The dates are computed in days, hours and parts, where a part is 1/1080 of an hour.
const HOUR_PARTS: i64 = 1080;
const DAY_PARTS: i64 = 24 * HOUR_PARTS;
/// The length of a lunar month.
const MONTH_DAYS: i64 = 29;
const MONTH_FRACTION: i64 = 12 * HOUR_PARTS + 793;
const MONTH_PARTS: i64 = MONTH_DAYS * DAY_PARTS + MONTH_FRACTION;
/// The new moon on the first of Tishri of year 1, counted from noon on the day before.
const BAHARAD: i64 = 11 * HOUR_PARTS + 204;
/// The Julian day that day zero of the calendar falls on.
const EPOCH: i32 = 347_997;

fn is_leap_year(year: i32) -> bool {
    let x = (i64::from(year) * 12 + 17) % i64::from(YEARS_IN_CYCLE);
    x >= if x < 0 { -7 } else { 12 }
}

fn months_in_year(year: i32) -> i32 {
    12 + i32::from(is_leap_year(year))
}

/// The day a year starts on, counted from the epoch, if it can be represented. The festivals may
/// not fall on certain days of the week, so the start of the year is postponed to avoid them.
fn start_of_year(year: i32) -> Option<i32> {
    let months = (235 * i64::from(year) - 234).div_euclid(19);
    let fraction = months * MONTH_FRACTION + BAHARAD;
    let day = months * MONTH_DAYS + fraction / DAY_PARTS;
    let fraction = fraction % DAY_PARTS;

    let postponed_by = match day % 7 {
        // the first may not fall on a Sunday, a Wednesday or a Friday
        2 | 4 | 6 => 1,
        // a new moon after 3:11:20am on a Tuesday in a year without a leap month is postponed by
        // two days, which prevents a year of 356 days
        1 if fraction > 15 * HOUR_PARTS + 204 && !is_leap_year(year) => 2,
        // a new moon after 9:32:43am on a Monday following a year with a leap month is postponed
        // by a day, which prevents a year of 382 days
        0 if fraction > 21 * HOUR_PARTS + 589 && is_leap_year(year.wrapping_sub(1)) => 1,
        _ => 0,
    };
    i32::try_from(day + postponed_by).ok()
}

/// The number of days in a year, if both ends of it can be represented.
fn length_of_year(year: i32) -> Option<i32> {
    start_of_year(year.wrapping_add(1))?.checked_sub(start_of_year(year)?)
}

fn year_type(year: i32) -> Option<YearType> {
    let length = length_of_year(year)?;
    // a leap month does not change the type
    let length = if length > 380 { length - 30 } else { length };
    Some(match length {
        353 => YearType::Deficient,
        355 => YearType::Complete,
        _ => YearType::Normal,
    })
}

/// Moves a number of months by whole cycles, which all hold the same number of months, into the
/// years they belong to.
fn whole_cycles(year: i32, month: i32) -> Option<(i32, i32)> {
    let years = (month / MONTHS_IN_CYCLE) * YEARS_IN_CYCLE;
    Some((year.checked_add(years)?, month % MONTHS_IN_CYCLE))
}

/// The year and month that are `amount` months away, stepping over the leap month in the years
/// that do not have one.
fn month_after(year: i32, month: i32, amount: i32) -> Option<(i32, i32)> {
    let target = i64::from(month) + i64::from(amount);
    let years = i32::try_from(target / i64::from(MONTHS_IN_CYCLE)).ok()? * YEARS_IN_CYCLE;
    let mut year = year.checked_add(years)?;
    let mut target = (target % i64::from(MONTHS_IN_CYCLE)) as i32;
    if amount > 0 {
        let mut across_adar_1 = month < ADAR_1;
        loop {
            if across_adar_1 && target >= ADAR_1 && !is_leap_year(year) {
                target += 1;
            }
            if target <= ELUL {
                return Some((year, target));
            }
            target -= ELUL + 1;
            year = year.checked_add(1)?;
            across_adar_1 = true;
        }
    } else {
        let mut across_adar_1 = month > ADAR_1;
        loop {
            if across_adar_1 && target <= ADAR_1 && !is_leap_year(year) {
                target -= 1;
            }
            if target >= 0 {
                return Some((year, target));
            }
            target += ELUL + 1;
            year = year.checked_sub(1)?;
            across_adar_1 = true;
        }
    }
}

/// Adds months (`AddChecked`).
pub(super) fn add_months(calendar: &mut Calendar, amount: i32) {
    if calendar.has_failed() || amount == 0 {
        return;
    }
    let month = calendar.get_checked(F::MONTH);
    let year = calendar.get_checked(F::YEAR);
    if calendar.has_failed() {
        return;
    }
    let Some((year, month)) = month_after(year, month, amount) else {
        calendar.fail();
        return;
    };
    calendar.set(F::MONTH, month);
    calendar.set(F::YEAR, year);
    calendar.pin_field(F::DATE);
}

/// Moves a month outside of the year into it a whole year at a time, which is twelve or thirteen
/// months.
fn normalize_month(eyear: i32, month: i32) -> Option<(i32, i32)> {
    let (mut eyear, mut month) = whole_cycles(eyear, month)?;
    while month < 0 {
        eyear = eyear.checked_sub(1)?;
        month += months_in_year(eyear);
    }
    while month > ELUL {
        month -= months_in_year(eyear);
        eyear = eyear.checked_add(1)?;
    }
    Some((eyear, month))
}

pub(super) fn compute_month_start(calendar: &mut Calendar, eyear: i32, month: i32) -> i64 {
    let start = normalize_month(eyear, month).and_then(|(eyear, month)| {
        let days = match month {
            0 => 0,
            _ => days_before(eyear, year_type(eyear)?)[month as usize],
        };
        Some(i64::from(start_of_year(eyear)?) + i64::from(days) + i64::from(EPOCH))
    });
    calendar.or_fail(start)
}

pub(super) fn month_length(calendar: &mut Calendar, eyear: i32, month: i32) -> i32 {
    let length = normalize_month(eyear, month).and_then(|(eyear, month)| {
        Some(match month {
            // only these two vary with the length of the year
            HESHVAN | KISLEV => length_in_year(month, year_type(eyear)?),
            _ => length_in_year(month, YearType::Normal),
        })
    });
    calendar.or_fail(length)
}

pub(super) fn year_length(calendar: &mut Calendar, eyear: i32) -> i32 {
    calendar.or_fail(length_of_year(eyear))
}

pub(super) fn compute_fields(calendar: &mut Calendar, julian_day: i32) {
    if compute_date(calendar, julian_day).is_none() {
        calendar.fail();
    }
}

fn compute_date(calendar: &mut Calendar, julian_day: i32) -> Option<()> {
    let days = julian_day.checked_sub(EPOCH)?;

    // estimate the year from the number of lunar months that have passed
    let months = (i64::from(days) * DAY_PARTS).div_euclid(MONTH_PARTS);
    let mut year = (19 * months + 234).div_euclid(235) as i32 + 1;
    let mut doy = days.wrapping_sub(start_of_year(year)?);
    // the postponement rules make the estimate too high every so often
    while doy < 1 {
        year -= 1;
        doy = days.wrapping_sub(start_of_year(year)?);
    }

    let days_before = days_before(year, year_type(year)?);
    let next_month = days_before.iter().position(|&days| doy <= days)?;
    let month = next_month.checked_sub(1)?;
    let dom = doy - days_before[month];
    let month = month as i32;
    // the ordinal month skips the leap month in the years that do not have one
    let skipped = month > ADAR_1 && !is_leap_year(year);

    let year = year.clamp(
        LIMITS[F::EXTENDED_YEAR][Limit::Minimum as usize],
        LIMITS[F::EXTENDED_YEAR][Limit::Maximum as usize],
    );
    set_fields(calendar, year, month, dom, doy);
    calendar.internal_set(F::ORDINAL_MONTH, month - i32::from(skipped));
    Some(())
}
