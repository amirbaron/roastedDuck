//! The Chinese and the Korean (Dangi) calendar (`chinese.hpp`, `chinese.cpp`): a lunisolar
//! calendar in which a month starts on the day of a new moon and the year on the second new moon
//! after the winter solstice, with a leap month inserted in the years that hold thirteen new
//! moons between two solstices. The Korean calendar follows the same rules in Korean time.
//!
//! The years are counted in sixty year cycles, which the era field holds, with the year within
//! the cycle in the year field.

use std::cell::RefCell;

use super::astronomy;
use super::calendar::{Calendar, Limit, Limits, ResolutionTable, SHARED, System, field as F, remap, row};
use super::grego::{self, JULIAN_1970_CE, MILLIS_PER_DAY, MILLIS_PER_HOUR};
use super::gregorian::normalize_month;

pub(super) const LIMITS: Limits = [
    [1, 1, 83_333, 83_333],                         // ERA
    [1, 1, 60, 60],                                 // YEAR
    [0, 0, 11, 11],                                 // MONTH
    [1, 1, 50, 55],                                 // WEEK_OF_YEAR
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
    [0, 0, 1, 1],                                   // IS_LEAP_MONTH
    [0, 0, 11, 12],                                 // ORDINAL_MONTH
];

/// The Gregorian year that the extended years are counted from, and the one the sixty year
/// cycles are counted from.
const EPOCH_YEAR: i32 = 1;
const CYCLE_EPOCH: i32 = -2636;
/// Enough days to be sure of landing in the next month but not the one after it.
const SYNODIC_GAP: i32 = 25;

/// The months of this calendar are identified by a month and a leap month flag rather than by a
/// number alone, so a set leap month flag has to select the day of the month.
pub(super) const DATE_PRECEDENCE: ResolutionTable = &[
    &[
        row(&[F::DATE]),
        row(&[F::WEEK_OF_YEAR, F::DAY_OF_WEEK]),
        row(&[F::WEEK_OF_MONTH, F::DAY_OF_WEEK]),
        row(&[F::DAY_OF_WEEK_IN_MONTH, F::DAY_OF_WEEK]),
        row(&[F::WEEK_OF_YEAR, F::DOW_LOCAL]),
        row(&[F::WEEK_OF_MONTH, F::DOW_LOCAL]),
        row(&[F::DAY_OF_WEEK_IN_MONTH, F::DOW_LOCAL]),
        row(&[F::DAY_OF_YEAR]),
        remap(F::DATE, &[F::IS_LEAP_MONTH]),
    ],
    &[
        row(&[F::WEEK_OF_YEAR]),
        row(&[F::WEEK_OF_MONTH]),
        row(&[F::DAY_OF_WEEK_IN_MONTH]),
        remap(F::DAY_OF_WEEK_IN_MONTH, &[F::DAY_OF_WEEK]),
        remap(F::DAY_OF_WEEK_IN_MONTH, &[F::DOW_LOCAL]),
    ],
];

/// The country whose zone the astronomical calculations are done in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Observatory {
    China,
    Korea,
}

/// Days computed before, by year, in a direct mapped cache.
type YearCache = RefCell<[(i32, i32); CACHE_SIZE]>;
const CACHE_SIZE: usize = 512;

/// An empty cache for each [`Observatory`].
const fn year_caches() -> [YearCache; 2] {
    [const { RefCell::new([(0, 0); CACHE_SIZE]) }; 2]
}

thread_local! {
    // The winter solstice and the start of the year are asked for over and over while scanning a
    // column of dates, and finding either takes a search over the position of the sun. There is a
    // cache per observatory, because they compute different values.
    static SOLSTICES: [YearCache; 2] = const { year_caches() };
    static NEW_YEARS: [YearCache; 2] = const { year_caches() };
}

/// The day of a year in a cache, computing it if needed.
fn cached_day(cache: &YearCache, year: i32, compute: impl FnOnce() -> Option<i32>) -> Option<i32> {
    let index = year as u32 as usize % CACHE_SIZE;
    let (cached, day) = cache.borrow()[index];
    if day != 0 && cached == year {
        return Some(day);
    }
    let day = compute()?;
    cache.borrow_mut()[index] = (year, day);
    Some(day)
}

/// The number of whole lunar months between two days.
fn months_between(day1: i32, day2: i32) -> i32 {
    (f64::from(day2 - day1) / astronomy::SYNODIC_MONTH).round() as i32
}

/// What a day resolves to.
struct MonthInfo {
    month: i32,
    ordinal_month: i32,
    /// The day of the new moon that the month starts on.
    this_moon: i32,
    is_leap_month: bool,
}

/// Days are local days of the observatory, counted from 1970-01-01.
impl Observatory {
    fn of(calendar: &Calendar) -> Self {
        match calendar.system {
            System::Dangi => Self::Korea,
            _ => Self::China,
        }
    }

    /// The offset of the zone at an instant (`GetAstronomerOffset`).
    fn offset(self, millis: f64) -> f64 {
        const HOUR: f64 = MILLIS_PER_HOUR as f64;
        const fn start_of(year: i32) -> f64 {
            // the approximations that ICU uses, which are a few days out but well away from any
            // date the calendar cares about
            ((year - 1970) * 365) as f64 * MILLIS_PER_DAY as f64
        }
        match self {
            Self::China => 8.0 * HOUR,
            // Korea used the Chinese offset, then briefly its own, and settled on +09:00 in 1912.
            // The transitions are in the standard time that was in effect before them.
            Self::Korea if millis < start_of(1897) - 8.0 * HOUR => 8.0 * HOUR,
            Self::Korea if millis < start_of(1898) - 7.0 * HOUR => 7.0 * HOUR,
            Self::Korea if millis < start_of(1912) - 8.0 * HOUR => 8.0 * HOUR,
            Self::Korea => 9.0 * HOUR,
        }
    }

    fn days_to_millis(self, days: i32) -> f64 {
        let millis = f64::from(days) * MILLIS_PER_DAY as f64;
        millis - self.offset(millis)
    }

    fn millis_to_days(self, millis: f64) -> f64 {
        ((millis + self.offset(millis)) / MILLIS_PER_DAY as f64).floor()
    }

    /// The day of the new moon after or before the start of a day (`NewMoonNear`).
    fn new_moon_near(self, day: i32, after: bool) -> i32 {
        self.millis_to_days(astronomy::new_moon_time(self.days_to_millis(day), after)) as i32
    }

    /// The day of the new moon of the month after the one that starts with a new moon.
    fn next_new_moon(self, new_moon: i32) -> i32 {
        self.new_moon_near(new_moon.wrapping_add(SYNODIC_GAP), true)
    }

    /// The day of the new moon of the month before the one that starts with a new moon.
    fn previous_new_moon(self, new_moon: i32) -> i32 {
        self.new_moon_near(new_moon.wrapping_sub(SYNODIC_GAP), false)
    }

    /// The day of the winter solstice of a Gregorian year (`WinterSolstice`).
    fn winter_solstice(self, gyear: i32) -> Option<i32> {
        SOLSTICES.with(|caches| {
            cached_day(&caches[self as usize], gyear, || {
                // search forward from the first of December, which is always before the solstice
                let day = grego::fields_to_day(gyear, 11, 1);
                let millis = day as f64 * MILLIS_PER_DAY as f64;
                let start = millis - self.offset(millis);
                let solstice = astronomy::sun_time(start, astronomy::WINTER_SOLSTICE, true);
                let day = self.millis_to_days(solstice);
                (f64::from(i32::MIN)..=f64::from(i32::MAX))
                    .contains(&day)
                    .then_some(day as i32)
            })
        })
    }

    /// Which of the twelve major solar terms a day falls in (`GetMajorSolarTerm`).
    fn major_solar_term(self, day: i32) -> i32 {
        let longitude = astronomy::sun_longitude(self.days_to_millis(day));
        ((6.0 * longitude / std::f64::consts::PI) as i32 + 2) % 12
    }

    /// Whether a month starts and ends in the same major solar term, which is what makes it a
    /// leap month (`HasNoMajorSolarTerm`).
    fn has_no_major_solar_term(self, new_moon: i32) -> bool {
        self.major_solar_term(new_moon) == self.major_solar_term(self.next_new_moon(new_moon))
    }

    /// Whether there is a leap month in a range of months (`IsLeapMonthBetween`).
    fn is_leap_month_between(self, first: i32, last: i32) -> bool {
        let mut new_moon = last;
        while new_moon >= first {
            if self.has_no_major_solar_term(new_moon) {
                return true;
            }
            new_moon = self.previous_new_moon(new_moon);
        }
        false
    }

    /// The day that the Chinese year that falls in a Gregorian year starts on (`NewYear`).
    fn new_year(self, gyear: i32) -> Option<i32> {
        NEW_YEARS.with(|caches| {
            cached_day(&caches[self as usize], gyear, || {
                let solstice_before = self.winter_solstice(gyear.wrapping_sub(1))?;
                let solstice_after = self.winter_solstice(gyear)?;
                let new_moon1 = self.new_moon_near(solstice_before.wrapping_add(1), true);
                let new_moon2 = self.next_new_moon(new_moon1);
                let new_moon11 = self.new_moon_near(solstice_after.wrapping_add(1), false);

                // if one of the two months is a leap month, the year starts a month later
                let has_leap_month = months_between(new_moon1, new_moon11) == 12
                    && (self.has_no_major_solar_term(new_moon1) || self.has_no_major_solar_term(new_moon2));
                Some(if has_leap_month {
                    self.next_new_moon(new_moon2)
                } else {
                    new_moon2
                })
            })
        })
    }

    /// The day that the Chinese year of a day in a Gregorian year starts on.
    fn new_year_before(self, gyear: i32, day: i32) -> Option<i32> {
        let new_year = self.new_year(gyear)?;
        if day < new_year {
            self.new_year(gyear.wrapping_sub(1))
        } else {
            Some(new_year)
        }
    }

    /// Resolves a day of a Gregorian year into the month it belongs to (`ComputeMonthInfo`).
    fn month_info(self, gyear: i32, day: i32) -> Option<MonthInfo> {
        // the solstices bound the year: month 11 is the one that holds the solstice
        let mut solstice_after = self.winter_solstice(gyear)?;
        let solstice_before = if day < solstice_after {
            self.winter_solstice(gyear.wrapping_sub(1))?
        } else {
            let solstice_before = solstice_after;
            solstice_after = self.winter_solstice(gyear.wrapping_add(1))?;
            solstice_before
        };
        if !(solstice_before..solstice_after).contains(&day) {
            return None;
        }

        let first_moon = self.new_moon_near(solstice_before.wrapping_add(1), true);
        let last_moon = self.new_moon_near(solstice_after.wrapping_add(1), false);
        let this_moon = self.new_moon_near(day.wrapping_add(1), false);
        // thirteen new moons between the solstices means one of the months is a leap month
        let has_leap_month = months_between(first_moon, last_moon) == 12;
        let mut month = months_between(first_moon, this_moon);
        if has_leap_month && self.is_leap_month_between(first_moon, this_moon) {
            month -= 1;
        }
        if month < 1 {
            month += 12;
        }
        let mut ordinal_month = months_between(self.new_year_before(gyear, day)?, this_moon);
        if ordinal_month < 0 {
            ordinal_month += 12;
        }
        let is_leap_month = has_leap_month
            && self.has_no_major_solar_term(this_moon)
            && !self.is_leap_month_between(first_moon, self.previous_new_moon(this_moon));
        Some(MonthInfo {
            month,
            ordinal_month,
            this_moon,
            is_leap_month,
        })
    }

    /// The day of the new moon that a month starts on.
    fn month_start(self, eyear: i32, month: i32, is_leap_month: bool) -> Option<i32> {
        let (eyear, month) = normalize_month(eyear, month)?;
        let new_year = self.new_year(eyear)?;
        let new_moon = self.new_moon_near(new_year.wrapping_add(month * 29), true);
        let (month_year, _) = grego::day_to_year(new_moon);
        let info = self.month_info(month_year, new_moon)?;
        Some(
            if (month, is_leap_month) == (info.month - 1, info.is_leap_month) {
                new_moon
            } else {
                // the estimate landed in the month before the one that was asked for
                self.next_new_moon(new_moon)
            },
        )
    }
}

pub(super) fn compute_fields(calendar: &mut Calendar, julian_day: i32) {
    if compute_date(calendar, julian_day).is_none() {
        calendar.fail();
    }
}

fn compute_date(calendar: &mut Calendar, julian_day: i32) -> Option<()> {
    let observatory = Observatory::of(calendar);
    let day = julian_day.checked_sub(JULIAN_1970_CE)?;
    let grego::DayFields {
        year: gyear,
        month: gmonth,
        ..
    } = calendar.gregorian;
    let info = observatory.month_info(gyear, day)?;

    // the last months of a Chinese year fall in the next Gregorian one
    let started = i32::from(info.month < 11 || gmonth >= 6);
    let eyear = gyear.checked_sub(EPOCH_YEAR)?.checked_add(started)?;
    let cycle_year = gyear.checked_sub(CYCLE_EPOCH)?.checked_add(started)? - 1;
    let new_year = observatory.new_year_before(gyear, day)?;

    calendar.internal_set(F::MONTH, info.month - 1);
    calendar.internal_set(F::ORDINAL_MONTH, info.ordinal_month);
    calendar.internal_set(F::IS_LEAP_MONTH, i32::from(info.is_leap_month));
    calendar.internal_set(
        F::EXTENDED_YEAR,
        eyear.clamp(
            LIMITS[F::EXTENDED_YEAR][Limit::Minimum as usize],
            LIMITS[F::EXTENDED_YEAR][Limit::Maximum as usize],
        ),
    );
    calendar.internal_set(F::ERA, cycle_year.div_euclid(60) + 1);
    calendar.internal_set(F::YEAR, cycle_year.rem_euclid(60) + 1);
    calendar.internal_set(F::DATE, day - info.this_moon + 1);
    calendar.internal_set(F::DAY_OF_YEAR, day - new_year + 1);
    Some(())
}

pub(super) fn extended_year(calendar: &mut Calendar) -> i32 {
    // the extended year is a Gregorian year, unless the era and the year within its cycle were
    // set more recently
    let cycle_field = calendar.newer_field(F::ERA, F::YEAR);
    if calendar.newer_field(F::EXTENDED_YEAR, cycle_field) == F::EXTENDED_YEAR {
        return calendar.internal_get_or(F::EXTENDED_YEAR, 1);
    }
    let cycle = calendar.internal_get_or(F::ERA, 1);
    let year = calendar.internal_get_or(F::YEAR, 1);
    let years_before = || cycle.checked_sub(1)?.checked_mul(60);
    let eyear = years_before()
        .and_then(|before| year.checked_add(before))
        .and_then(|year| year.checked_add(CYCLE_EPOCH - EPOCH_YEAR));
    calendar.or_fail(eyear)
}

pub(super) fn compute_month_start(
    calendar: &mut Calendar,
    eyear: i32,
    month: i32,
    is_leap_month: bool,
) -> i64 {
    let start = Observatory::of(calendar)
        .month_start(eyear, month, is_leap_month)
        .and_then(|new_moon| new_moon.checked_add(JULIAN_1970_CE - 1));
    i64::from(calendar.or_fail(start))
}

pub(super) fn month_length(calendar: &mut Calendar, eyear: i32, month: i32, is_leap_month: bool) -> i32 {
    let observatory = Observatory::of(calendar);
    let length = observatory
        .month_start(eyear, month, is_leap_month)
        .map(|new_moon| observatory.next_new_moon(new_moon) - new_moon);
    calendar.or_fail(length)
}

/// The last day of the current month, which may be a leap month (`GetActualMaximum`).
pub(super) fn actual_maximum_date(calendar: &mut Calendar) -> i32 {
    let mut work = calendar.clone();
    work.prepare_actual_limit(F::DATE, false);
    let year = work.get(F::EXTENDED_YEAR);
    let month = work.get(F::MONTH);
    let is_leap_month = work.get(F::IS_LEAP_MONTH) != 0;
    month_length(calendar, year, month, is_leap_month)
}

/// Adds months by following the new moons (`AddChecked`, `OffsetMonth`).
pub(super) fn add_months(calendar: &mut Calendar, amount: i32) {
    if calendar.has_failed() || amount == 0 {
        return;
    }
    let dom = calendar.get_checked(F::DATE);
    let day = calendar.get_checked(F::JULIAN_DAY).wrapping_sub(JULIAN_1970_CE);
    if calendar.has_failed() {
        return;
    }

    // move to the middle of the month before the one that is wanted, then find its new moon
    let new_moon = f64::from(day - dom + 1);
    let middle = new_moon + astronomy::SYNODIC_MONTH * (f64::from(amount) - 0.5);
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&middle) {
        calendar.fail();
        return;
    }
    let new_moon = Observatory::of(calendar).new_moon_near(middle as i32, true);
    let Some(julian_day) = new_moon
        .checked_add(JULIAN_1970_CE - 1)
        .and_then(|day| day.checked_add(dom))
    else {
        calendar.fail();
        return;
    };

    // every month is 29 or 30 days long, so pinning the day only has to handle the thirtieth
    if dom > 29 {
        calendar.set(F::JULIAN_DAY, julian_day - 1);
        calendar.complete();
        if calendar.actual_maximum(F::DATE) >= dom {
            calendar.set(F::JULIAN_DAY, julian_day);
        }
    } else {
        calendar.set(F::JULIAN_DAY, julian_day);
    }
}
