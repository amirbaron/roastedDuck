//! The Coptic and the Ethiopic calendars (`coptic.hpp`, `coptic.cpp`): twelve months of thirty
//! days followed by a thirteenth month of five days, or six in every fourth year. The systems
//! differ only in the day their first year starts on and in how they name their years.

use super::calendar::{Calendar, Limits, SHARED, System, field as F};

/// The Coptic years count from the Era of the Martyrs. The Ethiopic years count from the
/// Incarnation (Amete Mihret), and the years before it from the creation of the world (Amete
/// Alem).
const ERA_BEFORE: i32 = 0;
const ERA: i32 = 1;
/// Amete Alem 5501 is Amete Mihret 1.
const AMETE_MIHRET_DELTA: i32 = 5500;

/// The thirteenth month is only five days long, or six in a leap year.
pub(super) const LIMITS: Limits = [
    [0, 0, 1, 1],                                   // ERA
    [1, 1, 5_000_000, 5_000_000],                   // YEAR
    [0, 0, 12, 12],                                 // MONTH
    [1, 1, 52, 53],                                 // WEEK_OF_YEAR
    SHARED,                                         // WEEK_OF_MONTH
    [1, 1, 5, 30],                                  // DATE
    [1, 1, 365, 366],                               // DAY_OF_YEAR
    SHARED,                                         // DAY_OF_WEEK
    [-1, -1, 1, 5],                                 // DAY_OF_WEEK_IN_MONTH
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
    [0, 0, 12, 12],                                 // ORDINAL_MONTH
];

/// The Julian day that the first day of the first year falls on (`GetEpochOffset`).
const fn epoch(system: System) -> i32 {
    match system {
        System::Coptic => 1_824_665,
        System::EthiopicAmeteAlem => -285_019,
        _ => 1_723_856,
    }
}

pub(super) fn compute_month_start(system: System, eyear: i32, month: i32) -> i64 {
    let year = i64::from(eyear) + i64::from(month.div_euclid(13));
    let month = i64::from(month.rem_euclid(13));
    // the whole years, their leap days and the whole months before the day before the month
    i64::from(epoch(system)) + 365 * year + year.div_euclid(4) + 30 * month - 1
}

pub(super) fn compute_fields(calendar: &mut Calendar, julian_day: i32) {
    let Some(days) = julian_day.checked_sub(epoch(calendar.system)) else {
        calendar.fail();
        return;
    };

    // the calendar repeats every four years, which are 1461 days
    let cycles = days.div_euclid(1461);
    let day = days.rem_euclid(1461);
    let eyear = 4 * cycles + (day / 365 - day / 1460);
    // the last day of a leap year is the sixth day of the thirteenth month
    let doy = if day == 1460 { 365 } else { day % 365 };
    let month = doy / 30;

    let (era, year) = match calendar.system {
        System::EthiopicAmeteAlem => (ERA_BEFORE, eyear),
        _ if eyear > 0 => (ERA, eyear),
        System::Coptic => (ERA_BEFORE, 1 - eyear),
        _ => (ERA_BEFORE, eyear + AMETE_MIHRET_DELTA),
    };
    calendar.internal_set(F::EXTENDED_YEAR, eyear);
    calendar.internal_set(F::ERA, era);
    calendar.internal_set(F::YEAR, year);
    calendar.internal_set(F::MONTH, month);
    calendar.internal_set(F::ORDINAL_MONTH, month);
    calendar.internal_set(F::DATE, doy % 30 + 1);
    calendar.internal_set(F::DAY_OF_YEAR, doy + 1);
}

/// The extended year of the Coptic and of the Ethiopic calendar with two eras.
pub(super) fn extended_year(calendar: &Calendar) -> i32 {
    if calendar.newer_field(F::EXTENDED_YEAR, F::YEAR) == F::EXTENDED_YEAR {
        return calendar.internal_get_or(F::EXTENDED_YEAR, 1);
    }
    // the year defaults to the start of the era, and the era to the one after the epoch
    let year = calendar.internal_get_or(F::YEAR, 1);
    let era = calendar.internal_get_or(F::ERA, ERA);
    match calendar.system {
        System::Coptic if era == ERA_BEFORE => 1i32.wrapping_sub(year),
        System::Ethiopic if era != ERA => year.wrapping_sub(AMETE_MIHRET_DELTA),
        _ => year,
    }
}
