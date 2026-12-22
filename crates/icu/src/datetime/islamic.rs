//! The Islamic (Hijri) calendars (`islamic.hpp`, `islamic.cpp`): the tabular calendars, the one
//! in which a month starts when the new moon is first visible, and the Umm al-Qura calendar of
//! Saudi Arabia.

use std::cell::RefCell;

use super::astronomy;
use super::calendar::{Calendar, Limits, SHARED, System};
use super::grego::MILLIS_PER_DAY;
use super::persian::set_fields;

pub(super) const LIMITS: Limits = [
    [0, 0, 0, 0],                 // ERA
    [1, 1, 5_000_000, 5_000_000], // YEAR
    [0, 0, 11, 11],               // MONTH
    [1, 1, 50, 51],               // WEEK_OF_YEAR
    SHARED,                       // WEEK_OF_MONTH
    [1, 1, 29, 31],               // DATE: 31 to work around a calendar implementation bug
    [1, 1, 354, 355],             // DAY_OF_YEAR
    SHARED,                       // DAY_OF_WEEK
    [-1, -1, 5, 5],               // DAY_OF_WEEK_IN_MONTH
    SHARED,                       // AM_PM
    SHARED,                       // HOUR
    SHARED,                       // HOUR_OF_DAY
    SHARED,                       // MINUTE
    SHARED,                       // SECOND
    SHARED,                       // MILLISECOND
    SHARED,                       // ZONE_OFFSET
    SHARED,                       // DST_OFFSET
    [1, 1, 5_000_000, 5_000_000], // YEAR_WOY
    SHARED,                       // DOW_LOCAL
    [1, 1, 5_000_000, 5_000_000], // EXTENDED_YEAR
    SHARED,                       // JULIAN_DAY
    SHARED,                       // MILLISECONDS_IN_DAY
    SHARED,                       // IS_LEAP_MONTH
    [0, 0, 11, 11],               // ORDINAL_MONTH
];

/// The last month of the year, which is the one that gains a day in a leap year.
const DHU_AL_HIJJAH: i32 = 11;

/// The Julian day that the epoch falls on. Only one calendar is reckoned from the Thursday
/// rather than the Friday (`GetEpoch`).
const fn epoch(system: System) -> i32 {
    match system {
        System::IslamicTbla => 1_948_439,
        _ => 1_948_440,
    }
}

// The tabular calendar: twelve alternating months of 30 and 29 days, with the last month gaining
// a day in eleven years of every thirty year cycle.

const fn is_civil_leap_year(year: i32) -> bool {
    year.wrapping_mul(11).wrapping_add(14) % 30 < 11
}

fn civil_year_start(year: i32) -> i64 {
    354 * (i64::from(year) - 1) + (3 + 11 * i64::from(year)).div_euclid(30)
}

fn civil_month_start(year: i32, month: i32) -> i64 {
    // the months alternate between 30 and 29 days, which averages to 29.5
    civil_year_start(year) + (29.5 * f64::from(month)).ceil() as i64
}

const fn civil_month_length(eyear: i32, month: i32) -> i32 {
    29 + (month + 1) % 2 + (month == DHU_AL_HIJJAH && is_civil_leap_year(eyear)) as i32
}

const fn civil_year_length(eyear: i32) -> i32 {
    354 + is_civil_leap_year(eyear) as i32
}

pub(super) fn compute_civil_fields(calendar: &mut Calendar, julian_day: i32) {
    let days = i64::from(julian_day) - i64::from(epoch(calendar.system));
    let year = (30 * days + 10_646).div_euclid(10_631) as i32;
    let month = ((days as f64 - 29.0 - civil_year_start(year) as f64) / 29.5).ceil() as i32;
    let month = month.min(DHU_AL_HIJJAH);
    let dom = days - civil_month_start(year, month) + 1;
    let doy = days - civil_month_start(year, 0) + 1;
    set_fields_checked(calendar, year, month, dom, doy);
}

fn set_fields_checked(calendar: &mut Calendar, year: i32, month: i32, dom: i64, doy: i64) {
    match (i32::try_from(dom), i32::try_from(doy)) {
        (Ok(dom), Ok(doy)) => set_fields(calendar, year, month, dom, doy),
        _ => calendar.fail(),
    }
}

// The calendar in which a month starts on the day the new moon is first visible, which is what
// the religious calendar follows.

/// The instant of the Hijra, which the months are counted from.
const HIJRA_MILLIS: f64 = -42_521_587_200_000.0;

/// The angle between the moon and the sun in degrees, in the range -180..180, which is negative
/// before the new moon and positive after it.
fn moon_age(millis: f64) -> f64 {
    let age = astronomy::moon_age(millis) * 180.0 / std::f64::consts::PI;
    if age > 180.0 { age - 360.0 } else { age }
}

/// The day a month starts on, counted from the Hijra: the day after the new moon was first
/// visible at sunset.
///
/// Finding it takes a good number of moon positions, and the same months are asked for over and
/// over while scanning a column of dates, so the results are kept in a direct mapped cache.
fn true_month_start(month: i32) -> i64 {
    const CACHE_SIZE: usize = 512;
    thread_local! {
        /// The month of an entry and the day it starts on, which is never 0.
        static CACHE: RefCell<[(i32, i64); CACHE_SIZE]> = const { RefCell::new([(0, 0); CACHE_SIZE]) };
    }
    let index = month as u32 as usize % CACHE_SIZE;
    let (cached, start) = CACHE.with_borrow(|cache| cache[index]);
    if start != 0 && cached == month {
        return start;
    }
    let start = compute_true_month_start(month);
    CACHE.with_borrow_mut(|cache| cache[index] = (month, start));
    start
}

fn compute_true_month_start(month: i32) -> i64 {
    const DAY: f64 = MILLIS_PER_DAY as f64;
    // guess when the month started from the average length of a lunar month, then walk to the day
    // the moon was actually new
    let mut origin = HIJRA_MILLIS + (f64::from(month) * astronomy::SYNODIC_MONTH).floor() * DAY;
    if moon_age(origin) >= 0.0 {
        // the month had already started
        loop {
            origin -= DAY;
            if moon_age(origin) < 0.0 {
                break;
            }
        }
    } else {
        // the previous month had not ended yet
        loop {
            origin += DAY;
            if moon_age(origin) >= 0.0 {
                break;
            }
        }
    }
    (origin as i64 - HIJRA_MILLIS as i64).div_euclid(MILLIS_PER_DAY) + 1
}

/// The number of months from the Hijra to a month.
fn months_since_hijra(year: i32, month: i32) -> Option<i32> {
    year.checked_sub(1)?.checked_mul(12)?.checked_add(month)
}

pub(super) fn compute_observed_fields(calendar: &mut Calendar, julian_day: i32) {
    let days = (i64::from(julian_day) - i64::from(epoch(calendar.system))) as i32;
    // guess how many whole months have passed, then correct the guess
    let mut month = (f64::from(days) / astronomy::SYNODIC_MONTH).floor() as i32;
    let start = (f64::from(month) * astronomy::SYNODIC_MONTH).floor() as i32;
    if days.wrapping_sub(start) >= 25 && moon_age(calendar.internal_time() as f64) > 0.0 {
        // the day is near the end of the month, so assume the next one and search backwards
        month += 1;
    }
    while true_month_start(month) > i64::from(days) {
        month -= 1;
    }

    let year = if month >= 0 {
        month / 12 + 1
    } else {
        (month + 1) / 12
    };
    let month = month.rem_euclid(12);
    let mut day_since = |month: i32| {
        let start = months_since_hijra(year, month).map(true_month_start);
        i64::from(days) - calendar.or_fail(start) + 1
    };
    let (dom, doy) = (day_since(month), day_since(0));
    set_fields_checked(calendar, year, month, dom, doy);
}

// The Umm al-Qura calendar of Saudi Arabia, which follows a table of observed month lengths, and
// the tabular calendar outside of the range of it.

/// The first year that the table covers.
const TABLE_START: i32 = 1300;

/// The observed length of every month of the years 1300 to 1600, one bit per month with the
/// first month of the year in the most significant of the twelve bits.
const UMALQURA_MONTH_LENGTHS: [u16; 301] = [
    0x0AAA, 0x0D54, 0x0EC9, 0x06D4, 0x06EA, 0x036C, 0x0AAD, 0x0555, 0x06A9, 0x0792, 0x0BA9, 0x05D4, 0x0ADA,
    0x055C, 0x0D2D, 0x0695, 0x074A, 0x0B54, 0x0B6A, 0x05AD, 0x04AE, 0x0A4F, 0x0517, 0x068B, 0x06A5, 0x0AD5,
    0x02D6, 0x095B, 0x049D, 0x0A4D, 0x0D26, 0x0D95, 0x05AC, 0x09B6, 0x02BA, 0x0A5B, 0x052B, 0x0A95, 0x06CA,
    0x0AE9, 0x02F4, 0x0976, 0x02B6, 0x0956, 0x0ACA, 0x0BA4, 0x0BD2, 0x05D9, 0x02DC, 0x096D, 0x054D, 0x0AA5,
    0x0B52, 0x0BA5, 0x05B4, 0x09B6, 0x0557, 0x0297, 0x054B, 0x06A3, 0x0752, 0x0B65, 0x056A, 0x0AAB, 0x052B,
    0x0C95, 0x0D4A, 0x0DA5, 0x05CA, 0x0AD6, 0x0957, 0x04AB, 0x094B, 0x0AA5, 0x0B52, 0x0B6A, 0x0575, 0x0276,
    0x08B7, 0x045B, 0x0555, 0x05A9, 0x05B4, 0x09DA, 0x04DD, 0x026E, 0x0936, 0x0AAA, 0x0D54, 0x0DB2, 0x05D5,
    0x02DA, 0x095B, 0x04AB, 0x0A55, 0x0B49, 0x0B64, 0x0B71, 0x05B4, 0x0AB5, 0x0A55, 0x0D25, 0x0E92, 0x0EC9,
    0x06D4, 0x0AE9, 0x096B, 0x04AB, 0x0A93, 0x0D49, 0x0DA4, 0x0DB2, 0x0AB9, 0x04BA, 0x0A5B, 0x052B, 0x0A95,
    0x0B2A, 0x0B55, 0x055C, 0x04BD, 0x023D, 0x091D, 0x0A95, 0x0B4A, 0x0B5A, 0x056D, 0x02B6, 0x093B, 0x049B,
    0x0655, 0x06A9, 0x0754, 0x0B6A, 0x056C, 0x0AAD, 0x0555, 0x0B29, 0x0B92, 0x0BA9, 0x05D4, 0x0ADA, 0x055A,
    0x0AAB, 0x0595, 0x0749, 0x0764, 0x0BAA, 0x05B5, 0x02B6, 0x0A56, 0x0E4D, 0x0B25, 0x0B52, 0x0B6A, 0x05AD,
    0x02AE, 0x092F, 0x0497, 0x064B, 0x06A5, 0x06AC, 0x0AD6, 0x055D, 0x049D, 0x0A4D, 0x0D16, 0x0D95, 0x05AA,
    0x05B5, 0x02DA, 0x095B, 0x04AD, 0x0595, 0x06CA, 0x06E4, 0x0AEA, 0x04F5, 0x02B6, 0x0956, 0x0AAA, 0x0B54,
    0x0BD2, 0x05D9, 0x02EA, 0x096D, 0x04AD, 0x0A95, 0x0B4A, 0x0BA5, 0x05B2, 0x09B5, 0x04D6, 0x0A97, 0x0547,
    0x0693, 0x0749, 0x0B55, 0x056A, 0x0A6B, 0x052B, 0x0A8B, 0x0D46, 0x0DA3, 0x05CA, 0x0AD6, 0x04DB, 0x026B,
    0x094B, 0x0AA5, 0x0B52, 0x0B69, 0x0575, 0x0176, 0x08B7, 0x025B, 0x052B, 0x0565, 0x05B4, 0x09DA, 0x04ED,
    0x016D, 0x08B6, 0x0AA6, 0x0D52, 0x0DA9, 0x05D4, 0x0ADA, 0x095B, 0x04AB, 0x0653, 0x0729, 0x0762, 0x0BA9,
    0x05B2, 0x0AB5, 0x0555, 0x0B25, 0x0D92, 0x0EC9, 0x06D2, 0x0AE9, 0x056B, 0x04AB, 0x0A55, 0x0D29, 0x0D54,
    0x0DAA, 0x09B5, 0x04BA, 0x0A3B, 0x049B, 0x0A4D, 0x0AAA, 0x0AD5, 0x02DA, 0x095D, 0x045E, 0x0A2E, 0x0C9A,
    0x0D55, 0x06B2, 0x06B9, 0x04BA, 0x0A5D, 0x052D, 0x0A95, 0x0B52, 0x0BA8, 0x0BB4, 0x05B9, 0x02DA, 0x095A,
    0x0B4A, 0x0DA4, 0x0ED1, 0x06E8, 0x0B6A, 0x056D, 0x0535, 0x0695, 0x0D4A, 0x0DA8, 0x0DD4, 0x06DA, 0x055B,
    0x029D, 0x062B, 0x0B15, 0x0B4A, 0x0B95, 0x05AA, 0x0AAE, 0x092E, 0x0C8F, 0x0527, 0x0695, 0x06AA, 0x0AD6,
    0x055D, 0x029D,
];

/// How far the start of every year is from the rounded fit of [`umalqura_year_start`].
const UMALQURA_YEAR_START_FIX: [i8; 301] = [
    0, 0, -1, 0, -1, 0, 0, 0, 0, 0, -1, 0, 0, 0, 0, 0, 0, 0, -1, 0, 1, 0, 1, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0,
    0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, -1, -1, 0, 0, 0, 1, 0, 0, -1, 0, 0, 0, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, -1,
    0, 0, 0, 1, 1, 0, 0, -1, 0, 1, 0, 1, 1, 0, 0, -1, 0, 1, 0, 0, 0, -1, 0, 1, 0, 1, 0, 0, 0, -1, 0, 0, 0, 0,
    -1, -1, 0, -1, 0, 1, 0, 0, 0, -1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, -1, -1, 0, 0, 0, 1, 0, 0, -1, -1,
    0, -1, 0, 0, -1, -1, 0, -1, 0, -1, 0, 0, -1, -1, 0, 0, 0, 0, 0, 0, -1, 0, 1, 0, 1, 1, 0, 0, -1, 0, 1, 0,
    0, 0, 0, 0, 1, 0, 1, 0, 0, 0, -1, 0, 1, 0, 0, -1, -1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0,
    1, 0, 0, -1, 0, 0, 0, 1, 1, 0, 0, -1, 0, 1, 0, 1, 1, 0, 0, 0, 0, 1, 0, 0, 0, -1, 0, 0, 0, 1, 0, 0, 0, -1,
    0, 0, 0, 0, 0, -1, 0, -1, 0, 1, 0, 0, 0, -1, 0, 1, 0, 1, 0, 0, 0, 0, 0, 1, 0, 0, -1, 0, 0, 0, 0, 1, 0, 0,
    0, -1, 0, 0, 0, 0, -1, -1, 0, -1, 0, 1, 0, 0, -1, -1, 0, 0, 1, 1, 0, 0, -1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1,
];

/// The index of a year in the table.
fn table_index(year: i32) -> Option<usize> {
    let index = usize::try_from(year.checked_sub(TABLE_START)?).ok()?;
    (index < UMALQURA_MONTH_LENGTHS.len()).then_some(index)
}

fn umalqura_year_start(year: i32) -> i64 {
    let Some(index) = table_index(year) else {
        return civil_year_start(year);
    };
    // a rounded least squares fit of the dates that follow from the observed month lengths, with
    // a correction for the years it does not land on
    let estimate = (354.36720 * index as f64 + 460_322.05).round() as i64;
    estimate + i64::from(UMALQURA_YEAR_START_FIX[index])
}

fn umalqura_month_length(eyear: i32, month: i32) -> i32 {
    match table_index(eyear) {
        Some(index) => 29 + i32::from(UMALQURA_MONTH_LENGTHS[index] >> (11 - month) & 1),
        None => civil_month_length(eyear, month),
    }
}

fn umalqura_month_start(year: i32, month: i32) -> i64 {
    let days: i32 = (0..month).map(|month| umalqura_month_length(year, month)).sum();
    umalqura_year_start(year) + i64::from(days)
}

fn umalqura_year_length(eyear: i32) -> i32 {
    match table_index(eyear) {
        Some(index) => 12 * 29 + UMALQURA_MONTH_LENGTHS[index].count_ones() as i32,
        None => civil_year_length(eyear),
    }
}

pub(super) fn compute_umalqura_fields(calendar: &mut Calendar, julian_day: i32) {
    let days = (i64::from(julian_day) - i64::from(epoch(calendar.system))) as i32;
    if i64::from(days) < umalqura_year_start(TABLE_START) {
        compute_civil_fields(calendar, julian_day);
        return;
    }

    // estimate a year that is close to but not greater than the real one, by inverting the fit
    // that the year start uses, and then walk forward
    let mut year = ((f64::from(days) - (460_322.05 + 0.5)) / 354.36720) as i32 + TABLE_START;
    let mut dom = days - umalqura_year_start(year) as i32 + 1;
    while dom > umalqura_year_length(year) {
        year += 1;
        dom = days - umalqura_year_start(year) as i32 + 1;
    }
    let doy = dom;
    let mut month = 0;
    while month < DHU_AL_HIJJAH && dom > umalqura_month_length(year, month) {
        dom -= umalqura_month_length(year, month);
        month += 1;
    }
    set_fields(calendar, year, month, dom, doy);
}

// What the calendars share.

pub(super) fn compute_month_start(calendar: &mut Calendar, eyear: i32, month: i32) -> i64 {
    // the field resolution can ask for months outside of a year
    let Some((eyear, month)) = super::gregorian::normalize_month(eyear, month) else {
        calendar.fail();
        return 0;
    };
    let start = match calendar.system {
        System::Islamic | System::IslamicRgsa => {
            let start = months_since_hijra(eyear, month).map(true_month_start);
            calendar.or_fail(start)
        }
        System::IslamicUmalqura => umalqura_month_start(eyear, month),
        _ => civil_month_start(eyear, month),
    };
    start + i64::from(epoch(calendar.system)) - 1
}

pub(super) fn month_length(system: System, eyear: i32, month: i32) -> i32 {
    match system {
        System::Islamic | System::IslamicRgsa => {
            let month = eyear.wrapping_sub(1).wrapping_mul(12).wrapping_add(month);
            (true_month_start(month.wrapping_add(1)) - true_month_start(month)) as i32
        }
        System::IslamicUmalqura => umalqura_month_length(eyear, month),
        _ => civil_month_length(eyear, month),
    }
}

pub(super) fn year_length(system: System, eyear: i32) -> i32 {
    match system {
        System::Islamic | System::IslamicRgsa => {
            let month = eyear.wrapping_sub(1).wrapping_mul(12);
            (true_month_start(month.wrapping_add(12)) - true_month_start(month)) as i32
        }
        System::IslamicUmalqura => umalqura_year_length(eyear),
        _ => civil_year_length(eyear),
    }
}
