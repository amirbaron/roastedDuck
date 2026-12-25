//! The Gregorian calendar and the calendars that count its years differently (`gregorian.hpp`,
//! `gregorian.cpp`): the Buddhist and the Republic of China calendar.

use super::calendar::{Calendar, Limit, Limits, SHARED, field as F};
use super::grego::{self, EPOCH_YEAR, JULIAN_1_CE};

/// The eras of the Gregorian calendar.
const BC: i32 = 0;
const AD: i32 = 1;

/// The first Gregorian year of the Buddhist era.
const BUDDHIST_ERA_START: i32 = -543;
/// The only Buddhist era.
const BE: i32 = 0;

/// The Gregorian year before the first year of the Minguo era.
const MINGUO_ERA_START: i32 = 1911;
const BEFORE_MINGUO: i32 = 0;
const MINGUO: i32 = 1;

/// The limits of the Gregorian calendar fields. The year limits follow from the range of Julian
/// days that can be represented as milliseconds.
pub(super) const LIMITS: Limits = [
    [0, 0, 1, 1],                           // ERA
    [1, 1, 140_742, 144_683],               // YEAR
    [0, 0, 11, 11],                         // MONTH
    [1, 1, 52, 53],                         // WEEK_OF_YEAR
    SHARED,                                 // WEEK_OF_MONTH
    [1, 1, 28, 31],                         // DATE
    [1, 1, 365, 366],                       // DAY_OF_YEAR
    SHARED,                                 // DAY_OF_WEEK
    [-1, -1, 4, 5],                         // DAY_OF_WEEK_IN_MONTH
    SHARED,                                 // AM_PM
    SHARED,                                 // HOUR
    SHARED,                                 // HOUR_OF_DAY
    SHARED,                                 // MINUTE
    SHARED,                                 // SECOND
    SHARED,                                 // MILLISECOND
    SHARED,                                 // ZONE_OFFSET
    SHARED,                                 // DST_OFFSET
    [-140_742, -140_742, 140_742, 144_683], // YEAR_WOY
    SHARED,                                 // DOW_LOCAL
    [-140_742, -140_742, 140_742, 144_683], // EXTENDED_YEAR
    SHARED,                                 // JULIAN_DAY
    SHARED,                                 // MILLISECONDS_IN_DAY
    SHARED,                                 // IS_LEAP_MONTH
    [0, 0, 11, 11],                         // ORDINAL_MONTH
];

/// Where a calendar changes over from the Julian to the Gregorian rules.
#[derive(Clone, Copy, Debug)]
pub(super) struct Cutover {
    /// The first Julian day of the Gregorian calendar, and the year that holds it.
    julian_day: i32,
    year: i32,
    /// Whether the year that is currently being computed uses the Gregorian rules.
    is_gregorian: bool,
    /// Whether that decision is deliberately inverted to reach across the cutover.
    invert_gregorian: bool,
}

impl Cutover {
    /// A `proleptic` calendar applies the Gregorian rules to every date. Others take effect when
    /// the Gregorian calendar did, on 1582-10-15.
    pub const fn new(proleptic: bool) -> Self {
        Self {
            julian_day: if proleptic { i32::MIN } else { 2_299_161 },
            year: if proleptic { i32::MIN } else { 1582 },
            is_gregorian: true,
            invert_gregorian: false,
        }
    }

    const fn is_leap_year(self, eyear: i32) -> bool {
        if eyear >= self.year {
            grego::is_leap_year(eyear)
        } else {
            eyear & 3 == 0
        }
    }
}

/// Moves a month outside of the year into it, adjusting the year with it.
pub(super) fn normalize_month(eyear: i32, month: i32) -> Option<(i32, i32)> {
    let year = i64::from(eyear) + i64::from(month.div_euclid(12));
    Some((i32::try_from(year).ok()?, month.rem_euclid(12)))
}

pub(super) fn compute_month_start(calendar: &mut Calendar, eyear: i32, month: i32) -> i64 {
    let Some((eyear, month)) = normalize_month(eyear, month) else {
        calendar.fail();
        return 0;
    };
    let cutover = &mut calendar.cutover;
    cutover.is_gregorian = (eyear >= cutover.year) != cutover.invert_gregorian;

    let mut is_leap = eyear % 4 == 0;
    let y = i64::from(eyear) - 1;
    // the Julian calendar day of the day before the first of January
    let mut julian_day = 365 * y + y.div_euclid(4) + i64::from(JULIAN_1_CE - 3);
    if cutover.is_gregorian {
        is_leap = grego::is_leap_year(eyear);
        julian_day += i64::from(grego::gregorian_shift(eyear));
    }
    julian_day + i64::from(grego::days_before_month(month, is_leap))
}

pub(super) fn month_length(cutover: Cutover, eyear: i32, month: i32) -> i32 {
    let eyear = eyear.wrapping_add(month.div_euclid(12));
    grego::month_length(month.rem_euclid(12), cutover.is_leap_year(eyear))
}

pub(super) const fn year_length(cutover: Cutover, eyear: i32) -> i32 {
    if cutover.is_leap_year(eyear) { 366 } else { 365 }
}

/// The Julian day that the fields resolve to (`HandleComputeJulianDay`).
pub(super) fn compute_julian_day(calendar: &mut Calendar, best_field: usize) -> i32 {
    calendar.cutover.invert_gregorian = false;
    let mut julian_day = calendar.resolve_julian_day(best_field);
    let Cutover {
        julian_day: cutover_day,
        year: cutover_year,
        ..
    } = calendar.cutover;

    // weeks of the cutover year are counted relative to the Julian first of January
    if best_field == F::WEEK_OF_YEAR
        && calendar.internal_get(F::EXTENDED_YEAR) == cutover_year
        && julian_day >= cutover_day
    {
        calendar.cutover.invert_gregorian = true;
        return calendar.resolve_julian_day(best_field);
    }

    // the fields can describe a date on the other side of the cutover than the one that was
    // assumed while resolving them, in which case they are resolved again
    if calendar.cutover.is_gregorian != (julian_day >= cutover_day) {
        calendar.cutover.invert_gregorian = true;
        julian_day = calendar.resolve_julian_day(best_field);
    }

    let eyear = calendar.internal_get(F::EXTENDED_YEAR);
    if calendar.cutover.is_gregorian && eyear == cutover_year {
        // the days that the cutover skipped are not part of the year
        match best_field {
            F::DAY_OF_YEAR => julian_day -= grego::gregorian_shift(eyear),
            F::WEEK_OF_MONTH => julian_day += 14,
            _ => {}
        }
    }
    julian_day
}

pub(super) fn compute_fields(calendar: &mut Calendar, julian_day: i32) {
    let cutover = calendar.cutover;
    let (eyear, month, dom, mut doy) = if julian_day >= cutover.julian_day {
        let grego::DayFields {
            year,
            month,
            dom,
            doy,
            ..
        } = calendar.gregorian;
        (year, month, dom, doy)
    } else {
        // the Julian calendar epoch day is zero on Saturday December 30, 0 (Gregorian)
        let epoch_day = julian_day.wrapping_sub(JULIAN_1_CE - 2);
        let eyear = (4 * i64::from(epoch_day) + 1464).div_euclid(1461) as i32;
        let january1 = (eyear - 1)
            .wrapping_mul(365)
            .wrapping_add((eyear - 1).div_euclid(4));
        let doy = epoch_day.wrapping_sub(january1);

        // Julian leap years are every four years throughout
        let is_leap = eyear & 3 == 0;
        let march1 = if is_leap { 60 } else { 59 };
        let correction = match doy >= march1 {
            true if is_leap => 1,
            true => 2,
            false => 0,
        };
        let month = (12 * (doy + correction) + 6) / 367;
        let dom = doy - grego::days_before_month(month, is_leap) + 1;
        (eyear, month, dom, doy + 1)
    };

    // after the cutover in its own year, the days that the cutover skipped are not counted
    if eyear == cutover.year && julian_day >= cutover.julian_day {
        doy += grego::gregorian_shift(eyear);
    }

    calendar.internal_set(F::MONTH, month);
    calendar.internal_set(F::ORDINAL_MONTH, month);
    calendar.internal_set(F::DATE, dom);
    calendar.internal_set(F::DAY_OF_YEAR, doy);
    calendar.internal_set(F::EXTENDED_YEAR, eyear);
    let (era, year) = if eyear < 1 { (BC, 1 - eyear) } else { (AD, eyear) };
    calendar.internal_set(F::ERA, era);
    calendar.internal_set(F::YEAR, year);
}

pub(super) fn extended_year(calendar: &mut Calendar) -> i32 {
    // the year is derived from the most recently set of three fields
    let year_field = calendar.newer_field(calendar.newer_field(F::EXTENDED_YEAR, F::YEAR), F::YEAR_WOY);
    match year_field {
        // the year defaults to the start of the epoch, and the era to AD
        F::YEAR if calendar.internal_get_or(F::ERA, AD) == BC => {
            1i32.wrapping_sub(calendar.internal_get_or(F::YEAR, 1))
        }
        F::YEAR_WOY => {
            let year_woy = calendar.internal_get(F::YEAR_WOY);
            let woy = calendar.internal_get(F::WEEK_OF_YEAR);
            calendar.extended_year_from_week_fields(year_woy, woy)
        }
        _ => calendar.internal_get_or(year_field, EPOCH_YEAR),
    }
}

pub(super) fn compute_buddhist_fields(calendar: &mut Calendar, julian_day: i32) {
    compute_fields(calendar, julian_day);
    calendar.internal_set(F::ERA, BE);
    calendar.internal_set(
        F::YEAR,
        calendar.internal_get(F::EXTENDED_YEAR) - BUDDHIST_ERA_START,
    );
}

pub(super) fn buddhist_extended_year(calendar: &Calendar) -> i32 {
    // the extended year is a Gregorian year, defaulting to the start of the epoch
    if calendar.newer_field(F::EXTENDED_YEAR, F::YEAR) == F::EXTENDED_YEAR {
        return calendar.internal_get_or(F::EXTENDED_YEAR, EPOCH_YEAR);
    }
    calendar
        .internal_get_or(F::YEAR, EPOCH_YEAR - BUDDHIST_ERA_START)
        .wrapping_add(BUDDHIST_ERA_START)
}

pub(super) const fn buddhist_limit(field: usize, limit: Limit) -> i32 {
    match field {
        F::ERA => BE,
        _ => LIMITS[field][limit as usize],
    }
}

pub(super) fn compute_roc_fields(calendar: &mut Calendar, julian_day: i32) {
    compute_fields(calendar, julian_day);
    let year = calendar.internal_get(F::EXTENDED_YEAR) - MINGUO_ERA_START;
    let (era, year) = if year > 0 {
        (MINGUO, year)
    } else {
        (BEFORE_MINGUO, 1 - year)
    };
    calendar.internal_set(F::ERA, era);
    calendar.internal_set(F::YEAR, year);
}

pub(super) fn roc_extended_year(calendar: &Calendar) -> i32 {
    // the extended year is a Gregorian year, defaulting to the start of the epoch
    if calendar.newer_field(F::EXTENDED_YEAR, F::YEAR) == F::EXTENDED_YEAR
        && calendar.newer_field(F::EXTENDED_YEAR, F::ERA) == F::EXTENDED_YEAR
    {
        return calendar.internal_get_or(F::EXTENDED_YEAR, EPOCH_YEAR);
    }
    let year = calendar.internal_get_or(F::YEAR, 1);
    match calendar.internal_get_or(F::ERA, MINGUO) {
        BEFORE_MINGUO => (1 + MINGUO_ERA_START).wrapping_sub(year),
        _ => year.wrapping_add(MINGUO_ERA_START),
    }
}

pub(super) const fn roc_limit(field: usize, limit: Limit) -> i32 {
    match (field, limit) {
        (F::ERA, Limit::Minimum | Limit::GreatestMinimum) => BEFORE_MINGUO,
        (F::ERA, Limit::LeastMaximum | Limit::Maximum) => MINGUO,
        _ => LIMITS[field][limit as usize],
    }
}
