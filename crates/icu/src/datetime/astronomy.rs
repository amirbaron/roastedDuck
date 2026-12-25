//! The positions of the sun and the moon at an instant (`astronomy.hpp`, `astronomy.cpp`),
//! which the lunisolar calendars use to decide where their months and years start.
//!
//! The formulas are the ones from Duffett-Smith's Practical Astronomy, which ICU uses. They are
//! only accurate to a few minutes, but the calendars round to whole days, and every
//! implementation has to agree on the approximation for the dates to line up.

#![allow(
    clippy::unreadable_literal,
    reason = "the numbers as their source prints them"
)]

use std::f64::consts::PI;

use super::grego::{MILLIS_PER_DAY, MILLIS_PER_MINUTE};

/// The average length of a lunar month, in days.
pub(super) const SYNODIC_MONTH: f64 = 29.530588853;
/// The average length of a solar year, in days.
const TROPICAL_YEAR: f64 = 365.242191;
/// The longitude of the sun at the winter solstice.
pub(super) const WINTER_SOLSTICE: f64 = (PI * 3.0) / 2.0;

const PI2: f64 = PI * 2.0;
const DEGREES: f64 = PI / 180.0;
const DAY: f64 = MILLIS_PER_DAY as f64;

/// The instant of the Julian day epoch, in milliseconds.
const JULIAN_EPOCH_MS: f64 = -210_866_760_000_000.0;
/// The Julian day of the epoch that the formulas are relative to (1990-01-01 00:00 UTC).
const JD_EPOCH: f64 = 2_447_891.5;

/// The ecliptic longitude of the sun at the epoch, and of its perigee.
const SUN_ETA_G: f64 = 279.403303 * DEGREES;
const SUN_OMEGA_G: f64 = 282.768422 * DEGREES;
/// The eccentricity of the orbit of the earth.
const SUN_E: f64 = 0.016713;

/// The mean longitude of the moon at the epoch, of its perigee and of its node.
const MOON_L0: f64 = 318.351648 * DEGREES;
const MOON_P0: f64 = 36.340410 * DEGREES;
const MOON_N0: f64 = 318.510107 * DEGREES;
/// The inclination of the orbit of the moon.
const MOON_I: f64 = 5.145366 * DEGREES;

/// Reduces an angle to a single turn, in `0..2π`.
fn norm_2pi(angle: f64) -> f64 {
    angle - PI2 * (angle / PI2).floor()
}

/// Reduces an angle to a single turn, in `-π..π`.
fn norm_pi(angle: f64) -> f64 {
    norm_2pi(angle + PI) - PI
}

/// Solves Kepler's equation for the true anomaly of an orbit.
#[allow(clippy::suboptimal_flops)] // DuckDB's operations, for the same results
fn true_anomaly(mean_anomaly: f64, eccentricity: f64) -> f64 {
    let mut e = mean_anomaly;
    let mut delta = f64::INFINITY;
    while delta.abs() > 1e-5 {
        delta = e - eccentricity * e.sin() - mean_anomaly;
        e -= delta / (1.0 - eccentricity * e.cos());
    }
    2.0 * ((e / 2.0).tan() * ((1.0 + eccentricity) / (1.0 - eccentricity)).sqrt()).atan()
}

/// The sun at an instant.
#[derive(Clone, Copy, Debug)]
struct Sun {
    longitude: f64,
    mean_anomaly: f64,
}

/// The days from the epoch of the formulas to an instant.
fn days_since_epoch(millis: f64) -> f64 {
    (millis - JULIAN_EPOCH_MS) / DAY - JD_EPOCH
}

impl Sun {
    /// `ComputeSunLongitude`.
    fn at(millis: f64) -> Self {
        let epoch_angle = norm_2pi(PI2 / TROPICAL_YEAR * days_since_epoch(millis));
        let mean_anomaly = norm_2pi(epoch_angle + SUN_ETA_G - SUN_OMEGA_G);
        Self {
            longitude: norm_2pi(true_anomaly(mean_anomaly, SUN_E) + SUN_OMEGA_G),
            mean_anomaly,
        }
    }
}

/// The ecliptic longitude of the sun, in radians (`GetSunLongitude`).
pub(super) fn sun_longitude(millis: f64) -> f64 {
    Sun::at(millis).longitude
}

/// The angle between the moon and the sun, in radians, which is zero at a new moon
/// (`GetMoonAge`).
#[allow(clippy::suboptimal_flops)] // DuckDB's operations, for the same results
pub(super) fn moon_age(millis: f64) -> f64 {
    let sun = Sun::at(millis);
    let day = days_since_epoch(millis);

    let mean_longitude = norm_2pi(13.1763966 * DEGREES * day + MOON_L0);
    let mut mean_anomaly = norm_2pi(mean_longitude - 0.1114041 * DEGREES * day - MOON_P0);

    // the corrections for the pull of the sun on the orbit of the moon
    let evection = 1.2739 * DEGREES * (2.0 * (mean_longitude - sun.longitude) - mean_anomaly).sin();
    let annual = 0.1858 * DEGREES * sun.mean_anomaly.sin();
    let a3 = 0.3700 * DEGREES * sun.mean_anomaly.sin();
    mean_anomaly += evection - annual - a3;

    let center = 6.2886 * DEGREES * mean_anomaly.sin();
    let a4 = 0.2140 * DEGREES * (2.0 * mean_anomaly).sin();
    let mut longitude = mean_longitude + evection + center - annual + a4;
    longitude += 0.6583 * DEGREES * (2.0 * (longitude - sun.longitude)).sin();

    let mut node_longitude = norm_2pi(MOON_N0 - 0.0529539 * DEGREES * day);
    node_longitude -= 0.16 * DEGREES * sun.mean_anomaly.sin();

    // project the position onto the ecliptic
    let y = (longitude - node_longitude).sin();
    let x = (longitude - node_longitude).cos();
    let moon_longitude = (y * MOON_I.cos()).atan2(x) + node_longitude;
    norm_2pi(moon_longitude - sun.longitude)
}

/// The instant after (`next`) or before `millis` at which `angle_of`, which turns once in
/// `period_days`, reaches `desired`, to the minute (`TimeOfAngle`).
#[allow(clippy::suboptimal_flops)] // DuckDB's operations, for the same results
fn time_of_angle(angle_of: fn(f64) -> f64, millis: f64, desired: f64, period_days: f64, next: bool) -> f64 {
    const EPSILON: f64 = MILLIS_PER_MINUTE as f64;

    let mut start = millis;
    'estimate: loop {
        // start from a linear estimate of how far away the angle is, then refine it
        let mut last_angle = angle_of(start);
        let delta_angle = norm_2pi(desired - last_angle);
        let mut delta = (delta_angle + if next { 0.0 } else { -PI2 }) * (period_days * DAY) / PI2;
        let mut last_delta = delta;
        let mut time = start + delta.ceil();
        let mut converging = true;
        while converging {
            let angle = angle_of(time);
            let factor = (delta / norm_pi(angle - last_angle)).abs();
            delta = norm_pi(desired - angle) * factor;
            if delta.abs() > last_delta.abs() {
                // the estimate is diverging, so restart an eighth of a period along
                let step = (period_days * DAY / 8.0).ceil();
                start += if next { step } else { -step };
                continue 'estimate;
            }
            last_delta = delta;
            last_angle = angle;
            time += delta.ceil();
            converging = delta.abs() > EPSILON;
        }
        return time;
    }
}

/// The instant after (`next`) or before `millis` at which the sun reaches a longitude
/// (`GetSunTime`).
pub(super) fn sun_time(millis: f64, longitude: f64, next: bool) -> f64 {
    time_of_angle(sun_longitude, millis, longitude, TROPICAL_YEAR, next)
}

/// The instant of the new moon after (`next`) or before `millis` (`GetMoonTime` of the age zero).
pub(super) fn new_moon_time(millis: f64, next: bool) -> f64 {
    time_of_angle(moon_age, millis, 0.0, SYNODIC_MONTH, next)
}
