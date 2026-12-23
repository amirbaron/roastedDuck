//! Calendars (`calendar.hpp`, `calendar.cpp`): a calendar system combined with a time zone,
//! which converts between an instant and the fields (year, month, day, ...) that describe it,
//! and performs arithmetic on those fields.
//!
//! The fields are computed lazily. Setting a field records the order in which it was set, and
//! the time is recomputed from the most recently set combination of fields that describes a
//! date. The calendar systems fill in how their fields relate to a Julian day; the hooks
//! (`compute_month_start`, `compute_system_fields`, ...) dispatch to their modules.

use super::grego::{
    self, JULIAN_1970_CE, MAX_JULIAN, MILLIS_PER_DAY, MILLIS_PER_HOUR, MILLIS_PER_MINUTE, MILLIS_PER_SECOND,
    MILLIS_PER_WEEK, MIN_JULIAN,
};
use super::gregorian::Cutover;
use super::timezone::{LocalOption, Offsets, TimeZone};
use super::{chinese, coptic, gregorian, hebrew, islamic, japanese, persian};

/// The fields of a calendar (`CalendarField`). The order matters: several computations resolve
/// a range of fields.
pub mod field {
    pub const ERA: usize = 0;
    pub const YEAR: usize = 1;
    pub const MONTH: usize = 2;
    pub const WEEK_OF_YEAR: usize = 3;
    pub const WEEK_OF_MONTH: usize = 4;
    pub const DATE: usize = 5;
    pub const DAY_OF_YEAR: usize = 6;
    pub const DAY_OF_WEEK: usize = 7;
    pub const DAY_OF_WEEK_IN_MONTH: usize = 8;
    pub const AM_PM: usize = 9;
    pub const HOUR: usize = 10;
    pub const HOUR_OF_DAY: usize = 11;
    pub const MINUTE: usize = 12;
    pub const SECOND: usize = 13;
    pub const MILLISECOND: usize = 14;
    pub const ZONE_OFFSET: usize = 15;
    pub const DST_OFFSET: usize = 16;
    pub const YEAR_WOY: usize = 17;
    pub const DOW_LOCAL: usize = 18;
    pub const EXTENDED_YEAR: usize = 19;
    pub const JULIAN_DAY: usize = 20;
    pub const MILLISECONDS_IN_DAY: usize = 21;
    pub const IS_LEAP_MONTH: usize = 22;
    pub const ORDINAL_MONTH: usize = 23;
    pub const COUNT: usize = 24;
}

use field as F;

/// Days of the week, the values of [`field::DAY_OF_WEEK`].
pub const SUNDAY: i32 = 1;
pub const MONDAY: i32 = 2;
const SATURDAY: i32 = 7;

/// Which of the four limits of a field is being asked for (`LimitType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Limit {
    Minimum = 0,
    GreatestMinimum = 1,
    LeastMaximum = 2,
    Maximum = 3,
}

/// The limits of the fields: the minimum, greatest minimum, least maximum and maximum.
pub(super) type Limits = [[i32; 4]; F::COUNT];

/// The limits of a field that a calendar system leaves to [`SHARED_LIMITS`].
pub(super) const SHARED: [i32; 4] = [-1; 4];

/// A calendar system.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum System {
    Buddhist,
    Chinese,
    Coptic,
    Dangi,
    Ethiopic,
    EthiopicAmeteAlem,
    Gregorian,
    Hebrew,
    Indian,
    Islamic,
    IslamicCivil,
    IslamicRgsa,
    IslamicTbla,
    IslamicUmalqura,
    Iso8601,
    Japanese,
    Persian,
    /// The Republic of China calendar.
    Roc,
}

impl System {
    /// The calendar systems, sorted by name (`GetAvailableTypes`).
    pub const ALL: [Self; 18] = [
        Self::Buddhist,
        Self::Chinese,
        Self::Coptic,
        Self::Dangi,
        Self::Ethiopic,
        Self::EthiopicAmeteAlem,
        Self::Gregorian,
        Self::Hebrew,
        Self::Indian,
        Self::Islamic,
        Self::IslamicCivil,
        Self::IslamicRgsa,
        Self::IslamicTbla,
        Self::IslamicUmalqura,
        Self::Iso8601,
        Self::Japanese,
        Self::Persian,
        Self::Roc,
    ];

    /// The name of the calendar system (`GetType`).
    pub const fn name(self) -> &'static str {
        match self {
            Self::Buddhist => "buddhist",
            Self::Chinese => "chinese",
            Self::Coptic => "coptic",
            Self::Dangi => "dangi",
            Self::Ethiopic => "ethiopic",
            Self::EthiopicAmeteAlem => "ethiopic-amete-alem",
            Self::Gregorian => "gregorian",
            Self::Hebrew => "hebrew",
            Self::Indian => "indian",
            Self::Islamic => "islamic",
            Self::IslamicCivil => "islamic-civil",
            Self::IslamicRgsa => "islamic-rgsa",
            Self::IslamicTbla => "islamic-tbla",
            Self::IslamicUmalqura => "islamic-umalqura",
            Self::Iso8601 => "iso8601",
            Self::Japanese => "japanese",
            Self::Persian => "persian",
            Self::Roc => "roc",
        }
    }

    /// The calendar system with a name. An empty name is the default, the Gregorian calendar.
    pub fn from_name(name: &str) -> Option<Self> {
        if name.is_empty() {
            return Some(Self::Gregorian);
        }
        Self::ALL
            .into_iter()
            .find(|system| system.name().eq_ignore_ascii_case(name))
    }

    /// Whether the system is the Gregorian calendar with other years or weeks.
    const fn is_gregorian(self) -> bool {
        matches!(
            self,
            Self::Gregorian | Self::Iso8601 | Self::Buddhist | Self::Roc | Self::Japanese
        )
    }
}

/// A row of a [`ResolutionTable`]: the fields that all have to be set for the row to apply, and
/// the field it resolves to.
pub(super) struct Row {
    resolves_to: usize,
    /// Whether the row resolves to another field than its first one.
    remapped: bool,
    fields: &'static [usize],
}

/// A row that resolves to its first field.
pub(super) const fn row(fields: &'static [usize]) -> Row {
    Row {
        resolves_to: fields[0],
        remapped: false,
        fields,
    }
}

/// A row that resolves to another field than its first one (`RESOLVE_REMAP`).
pub(super) const fn remap(resolves_to: usize, fields: &'static [usize]) -> Row {
    Row {
        resolves_to,
        remapped: true,
        fields,
    }
}

/// Groups of rows, which are tried in order. The row of a group whose fields have all been set,
/// and that was set most recently, wins.
pub(super) type ResolutionTable = &'static [&'static [Row]];

const DATE_PRECEDENCE: ResolutionTable = &[
    &[
        row(&[F::DATE]),
        row(&[F::WEEK_OF_YEAR, F::DAY_OF_WEEK]),
        row(&[F::WEEK_OF_MONTH, F::DAY_OF_WEEK]),
        row(&[F::DAY_OF_WEEK_IN_MONTH, F::DAY_OF_WEEK]),
        row(&[F::WEEK_OF_YEAR, F::DOW_LOCAL]),
        row(&[F::WEEK_OF_MONTH, F::DOW_LOCAL]),
        row(&[F::DAY_OF_WEEK_IN_MONTH, F::DOW_LOCAL]),
        row(&[F::DAY_OF_YEAR]),
        // if YEAR is set over YEAR_WOY, resolve to DATE
        remap(F::DATE, &[F::YEAR]),
        // if YEAR_WOY is set, resolve based on WEEK_OF_YEAR
        remap(F::WEEK_OF_YEAR, &[F::YEAR_WOY]),
    ],
    &[
        row(&[F::WEEK_OF_YEAR]),
        row(&[F::WEEK_OF_MONTH]),
        row(&[F::DAY_OF_WEEK_IN_MONTH]),
        remap(F::DAY_OF_WEEK_IN_MONTH, &[F::DAY_OF_WEEK]),
        remap(F::DAY_OF_WEEK_IN_MONTH, &[F::DOW_LOCAL]),
    ],
];

const YEAR_PRECEDENCE: ResolutionTable = &[&[
    row(&[F::YEAR]),
    row(&[F::EXTENDED_YEAR]),
    // YEAR_WOY is useless without WEEK_OF_YEAR
    row(&[F::YEAR_WOY, F::WEEK_OF_YEAR]),
]];

const DOW_PRECEDENCE: ResolutionTable = &[&[row(&[F::DAY_OF_WEEK]), row(&[F::DOW_LOCAL])]];

const MONTH_PRECEDENCE: ResolutionTable = &[&[row(&[F::MONTH]), row(&[F::ORDINAL_MONTH])]];

const HOUR: i32 = MILLIS_PER_HOUR as i32;

/// The limits of the fields that every calendar system shares.
const SHARED_LIMITS: Limits = [
    SHARED,                                           // ERA
    SHARED,                                           // YEAR
    SHARED,                                           // MONTH
    SHARED,                                           // WEEK_OF_YEAR
    SHARED,                                           // WEEK_OF_MONTH
    SHARED,                                           // DATE
    SHARED,                                           // DAY_OF_YEAR
    [1, 1, 7, 7],                                     // DAY_OF_WEEK
    SHARED,                                           // DAY_OF_WEEK_IN_MONTH
    [0, 0, 1, 1],                                     // AM_PM
    [0, 0, 11, 11],                                   // HOUR
    [0, 0, 23, 23],                                   // HOUR_OF_DAY
    [0, 0, 59, 59],                                   // MINUTE
    [0, 0, 59, 59],                                   // SECOND
    [0, 0, 999, 999],                                 // MILLISECOND
    [-24 * HOUR, -16 * HOUR, 12 * HOUR, 30 * HOUR],   // ZONE_OFFSET
    [-HOUR, -HOUR, 2 * HOUR, 2 * HOUR],               // DST_OFFSET
    SHARED,                                           // YEAR_WOY
    [1, 1, 7, 7],                                     // DOW_LOCAL
    SHARED,                                           // EXTENDED_YEAR
    [MIN_JULIAN, MIN_JULIAN, MAX_JULIAN, MAX_JULIAN], // JULIAN_DAY
    [0, 0, 24 * HOUR - 1, 24 * HOUR - 1],             // MILLISECONDS_IN_DAY
    [0, 0, 1, 1],                                     // IS_LEAP_MONTH
    [0, 0, 11, 11],                                   // ORDINAL_MONTH
];

/// The largest and smallest instants that can be represented.
const MAX_MILLIS: i64 = grego::julian_day_to_millis(MAX_JULIAN);
const MIN_MILLIS: i64 = grego::julian_day_to_millis(MIN_JULIAN);

/// The stamp of a field that was never set.
const STAMP_UNSET: i32 = 0;
/// The stamp of a field that was set by a computation rather than by the caller.
const STAMP_INTERNALLY_SET: i32 = 1;
/// The first stamp that is handed out to a field that the caller sets.
const STAMP_MINIMUM_USER: i32 = 2;

/// A calendar system combined with a time zone. Times are whole milliseconds since
/// 1970-01-01 UTC.
#[derive(Clone, Debug)]
#[allow(clippy::struct_excessive_bools)] // the states of DuckDB's `FieldCalendar`
pub struct Calendar {
    pub(super) system: System,
    zone: TimeZone,
    /// The instant the calendar is set to, valid if `time_set`.
    time: i64,
    fields: [i32; F::COUNT],
    /// For every field, when it was set relative to the other fields.
    stamp: [i32; F::COUNT],
    next_stamp: i32,
    time_set: bool,
    fields_set: bool,
    /// Whether the fields still have to be computed from the time.
    fields_virtually_set: bool,
    /// Whether the last operation ran into a value that cannot be represented.
    failed: bool,
    first_day_of_week: i32,
    minimal_days_in_first_week: i32,
    /// The proleptic Gregorian fields of the current Julian day, which every calendar system is
    /// computed from.
    pub(super) gregorian: grego::DayFields,
    /// Where the systems based on the Gregorian calendar change over from the Julian calendar.
    pub(super) cutover: Cutover,
}

/// The current time, in milliseconds since 1970-01-01 UTC.
pub(super) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

impl Calendar {
    /// A calendar set to the current time.
    pub fn new(system: System, zone: TimeZone) -> Self {
        // Postgres always assumes that times are given in the proleptic Gregorian calendar. The
        // calendars that are derived from it keep the historical cutover.
        let proleptic = matches!(system, System::Gregorian | System::Iso8601);
        let mut calendar = Self {
            system,
            zone,
            time: 0,
            fields: [0; F::COUNT],
            stamp: [STAMP_UNSET; F::COUNT],
            next_stamp: STAMP_MINIMUM_USER,
            time_set: false,
            fields_set: false,
            fields_virtually_set: false,
            failed: false,
            first_day_of_week: SUNDAY,
            minimal_days_in_first_week: 1,
            gregorian: grego::DayFields {
                year: 0,
                month: 0,
                dom: 0,
                dow: 0,
                doy: 0,
            },
            cutover: Cutover::new(proleptic),
        };
        if system == System::Iso8601 {
            calendar.first_day_of_week = MONDAY;
            calendar.minimal_days_in_first_week = 4;
        }
        calendar.set_time(now());
        calendar
    }

    pub const fn time_zone(&self) -> &TimeZone {
        &self.zone
    }

    pub fn set_time_zone(&mut self, zone: TimeZone) {
        self.zone = zone;
        // the fields describe a local time, so they have to be recomputed
        self.fields_set = false;
    }

    /// Whether the two calendars would produce the same results (`Equals`).
    pub fn is_equivalent_to(&self, other: &Self) -> bool {
        self.system == other.system
            && self.zone == other.zone
            && self.first_day_of_week == other.first_day_of_week
            && self.minimal_days_in_first_week == other.minimal_days_in_first_week
    }

    pub fn set_first_day_of_week(&mut self, dow: i32) {
        if self.first_day_of_week != dow && (SUNDAY..=SATURDAY).contains(&dow) {
            self.first_day_of_week = dow;
            self.fields_set = false;
        }
    }

    pub fn set_minimal_days_in_first_week(&mut self, days: i32) {
        let days = days.clamp(1, 7);
        if self.minimal_days_in_first_week != days {
            self.minimal_days_in_first_week = days;
            self.fields_set = false;
        }
    }

    // Getting and setting

    /// Whether the last operation ran into a value that the calendar cannot represent.
    pub const fn has_failed(&self) -> bool {
        self.failed
    }

    /// Records that the current operation cannot be represented (`Fail`).
    pub(super) fn fail(&mut self) {
        self.failed = true;
    }

    /// The value, or a failure and 0 if the computation of it overflowed.
    pub(super) fn or_fail<T: Default>(&mut self, value: Option<T>) -> T {
        value.unwrap_or_else(|| {
            self.fail();
            T::default()
        })
    }

    /// Sets the calendar to an instant, discarding all field values.
    pub fn set_time(&mut self, millis: i64) {
        self.failed = false;
        self.set_time_checked(millis);
    }

    // The `_checked` operations make up the public ones. They do nothing once something has gone
    // wrong, so that a failure is reported instead of a value computed from a broken
    // intermediate state.

    fn set_time_checked(&mut self, millis: i64) {
        if self.failed {
            return;
        }
        self.time = millis.clamp(MIN_MILLIS, MAX_MILLIS);
        self.fields_set = false;
        self.time_set = true;
        self.fields_virtually_set = true;
        self.fields = [0; F::COUNT];
        self.stamp = [STAMP_UNSET; F::COUNT];
    }

    /// The instant that the calendar is set to, computing it from the fields if needed. A
    /// failure of the operations before it is reported by this one.
    pub fn time(&mut self) -> i64 {
        if self.failed {
            return 0;
        }
        if !self.time_set {
            self.update_time();
        }
        if self.failed { 0 } else { self.time }
    }

    /// The instant the calendar is set to, without recomputing it (`GetTimeInternal`).
    pub(super) const fn internal_time(&self) -> i64 {
        self.time
    }

    /// The value of a field, computing the fields from the time if needed.
    pub fn get(&mut self, field: usize) -> i32 {
        self.failed = false;
        self.get_checked(field)
    }

    pub(super) fn get_checked(&mut self, field: usize) -> i32 {
        if self.failed {
            return 0;
        }
        self.complete();
        if self.failed { 0 } else { self.fields[field] }
    }

    /// Sets a field. The time is recomputed the next time it is needed.
    pub fn set(&mut self, field: usize, value: i32) {
        if self.fields_virtually_set {
            // a failure to materialize the fields is not reported, matching ICU
            let was_failed = std::mem::take(&mut self.failed);
            self.compute_fields();
            self.failed = was_failed;
        }
        self.fields[field] = value;
        if self.next_stamp == i32::MAX {
            self.recalculate_stamps();
        }
        self.stamp[field] = self.next_stamp;
        self.next_stamp += 1;
        self.fields_set = false;
        self.time_set = false;
        self.fields_virtually_set = false;
    }

    /// Compacts the stamps once they run out, preserving the order in which fields were set.
    fn recalculate_stamps(&mut self) {
        let mut set: Vec<usize> = (0..F::COUNT)
            .filter(|&field| self.stamp[field] > STAMP_INTERNALLY_SET)
            .collect();
        set.sort_by_key(|&field| self.stamp[field]);
        self.next_stamp = STAMP_MINIMUM_USER;
        for field in set {
            self.stamp[field] = self.next_stamp;
            self.next_stamp += 1;
        }
    }

    fn update_time(&mut self) {
        self.compute_time();
        if self.failed {
            return;
        }
        // the fields are recomputed to normalize them
        self.fields_set = false;
        self.time_set = true;
        self.fields_virtually_set = false;
    }

    /// Makes sure that both the time and the fields are up to date.
    pub(super) fn complete(&mut self) {
        if !self.time_set {
            self.update_time();
            if self.failed {
                return;
            }
        }
        if !self.fields_set {
            self.compute_fields();
            if self.failed {
                return;
            }
            self.fields_set = true;
        }
    }

    /// The value of a field without triggering a recomputation.
    pub(super) const fn internal_get(&self, field: usize) -> i32 {
        self.fields[field]
    }

    pub(super) const fn internal_get_or(&self, field: usize, default: i32) -> i32 {
        if self.is_set(field) {
            self.fields[field]
        } else {
            default
        }
    }

    /// Sets a field as part of a computation, which does not affect the resolution order.
    pub(super) const fn internal_set(&mut self, field: usize, value: i32) {
        self.fields[field] = value;
        self.stamp[field] = STAMP_INTERNALLY_SET;
    }

    const fn is_set(&self, field: usize) -> bool {
        self.stamp[field] != STAMP_UNSET
    }

    /// The month of the current fields, given as a month or as an ordinal month.
    pub(super) fn internal_month(&self) -> i32 {
        self.fields[self.month_field()]
    }

    fn internal_month_or(&self, default: i32) -> i32 {
        self.internal_get_or(self.month_field(), default)
    }

    fn month_field(&self) -> usize {
        match self.resolve_fields(MONTH_PRECEDENCE) {
            Some(F::MONTH) => F::MONTH,
            _ => F::ORDINAL_MONTH,
        }
    }

    /// The more recently set of two fields (`NewerField`).
    pub(super) const fn newer_field(&self, field: usize, alternate: usize) -> usize {
        if self.stamp[alternate] > self.stamp[field] {
            alternate
        } else {
            field
        }
    }

    /// The highest stamp of a range of fields.
    fn newest_stamp(&self, fields: std::ops::RangeInclusive<usize>) -> i32 {
        self.stamp[fields].iter().copied().max().unwrap_or(STAMP_UNSET)
    }

    // Limits

    /// The largest value a field can ever have.
    pub fn maximum(&self, field: usize) -> i32 {
        self.limit(field, Limit::Maximum)
    }

    pub(super) fn limit(&self, field: usize, limit: Limit) -> i32 {
        match field {
            F::DAY_OF_WEEK
            | F::AM_PM
            | F::HOUR
            | F::HOUR_OF_DAY
            | F::MINUTE
            | F::SECOND
            | F::MILLISECOND
            | F::ZONE_OFFSET
            | F::DST_OFFSET
            | F::DOW_LOCAL
            | F::JULIAN_DAY
            | F::MILLISECONDS_IN_DAY
            | F::IS_LEAP_MONTH => SHARED_LIMITS[field][limit as usize],
            F::WEEK_OF_MONTH => {
                let days_outside = 7 - self.minimal_days_in_first_week;
                let days_in_month = self.system_limit(F::DATE, limit);
                match limit {
                    Limit::Minimum => i32::from(self.minimal_days_in_first_week == 1),
                    Limit::GreatestMinimum => 1,
                    Limit::LeastMaximum => (days_in_month + days_outside) / 7,
                    Limit::Maximum => (days_in_month + 6 + days_outside) / 7,
                }
            }
            _ => self.system_limit(field, limit),
        }
    }

    // Computing the time from the fields

    /// The field of a resolution table that was most recently set.
    fn resolve_fields(&self, table: ResolutionTable) -> Option<usize> {
        table.iter().find_map(|group| {
            let mut best_field = None;
            let mut best_stamp = STAMP_UNSET;
            for row in *group {
                let mut row_stamp = STAMP_UNSET;
                let complete = row.fields.iter().all(|&field| {
                    row_stamp = row_stamp.max(self.stamp[field]);
                    self.is_set(field)
                });
                if !complete || row_stamp <= best_stamp {
                    continue;
                }
                // a remapped DATE only wins if the week of the month was not set more recently
                if row.remapped
                    && row.resolves_to == F::DATE
                    && self.stamp[F::WEEK_OF_MONTH] >= self.stamp[F::DATE]
                {
                    continue;
                }
                best_field = Some(row.resolves_to);
                best_stamp = row_stamp;
            }
            best_field
        })
    }

    fn compute_millis_in_day(&self) -> i64 {
        // the time of day is either the hour of the day, or the hour and the half of the day
        let hour_of_day_stamp = self.stamp[F::HOUR_OF_DAY];
        let hour_stamp = self.stamp[F::HOUR].max(self.stamp[F::AM_PM]);
        let field = |field: usize| i64::from(self.fields[field]);
        // values are not normalized, so that they carry into the next period
        let hours = if hour_stamp.max(hour_of_day_stamp) == STAMP_UNSET {
            0
        } else if hour_of_day_stamp >= hour_stamp {
            field(F::HOUR_OF_DAY)
        } else if self.fields[F::AM_PM] % 2 == 0 {
            field(F::HOUR)
        } else {
            field(F::HOUR) + 12
        };
        ((hours * 60 + field(F::MINUTE)) * 60 + field(F::SECOND)) * 1000 + field(F::MILLISECOND)
    }

    fn compute_julian_day(&mut self) -> i32 {
        // the Julian day is only used if it was set more recently than any of the date fields
        let julian_day_stamp = self.stamp[F::JULIAN_DAY];
        if julian_day_stamp >= STAMP_MINIMUM_USER {
            let newest = self
                .newest_stamp(F::ERA..=F::DAY_OF_WEEK_IN_MONTH)
                .max(self.newest_stamp(F::YEAR_WOY..=F::EXTENDED_YEAR))
                .max(self.stamp[F::ORDINAL_MONTH]);
            if newest <= julian_day_stamp {
                return self.fields[F::JULIAN_DAY];
            }
        }
        let best_field = self.resolve_fields(self.date_precedence()).unwrap_or(F::DATE);
        if self.system.is_gregorian() {
            gregorian::compute_julian_day(self, best_field)
        } else {
            self.resolve_julian_day(best_field)
        }
    }

    fn compute_time(&mut self) {
        let julian_day = self.compute_julian_day();
        let millis = grego::julian_day_to_millis(julian_day);

        // the milliseconds in the day are only used if they were set more recently than any of
        // the time fields
        let millis_in_day_stamp = self.stamp[F::MILLISECONDS_IN_DAY];
        let millis_in_day = if millis_in_day_stamp >= STAMP_MINIMUM_USER
            && self.newest_stamp(F::AM_PM..=F::MILLISECOND) <= millis_in_day_stamp
        {
            i64::from(self.fields[F::MILLISECONDS_IN_DAY])
        } else {
            self.compute_millis_in_day()
        };

        let local = millis + millis_in_day;
        let zone_set = self.stamp[F::ZONE_OFFSET].max(self.stamp[F::DST_OFFSET]) >= STAMP_MINIMUM_USER;
        self.time = if zone_set {
            local - i64::from(self.fields[F::ZONE_OFFSET]) - i64::from(self.fields[F::DST_OFFSET])
        } else {
            // a local time that occurs twice is the latter of the two, and one that does not
            // exist is interpreted with the offsets from before the transition
            let offsets = self
                .zone
                .offsets_from_local(local, LocalOption::Former, LocalOption::Latter);
            local - i64::from(offsets.total())
        };
    }

    /// The Julian day that the current fields resolve to, ignoring the time of day
    /// (`FieldCalendar::HandleComputeJulianDay`).
    pub(super) fn resolve_julian_day(&mut self, best_field: usize) -> i32 {
        let use_month = matches!(best_field, F::DATE | F::WEEK_OF_MONTH | F::DAY_OF_WEEK_IN_MONTH);

        let year = if best_field == F::WEEK_OF_YEAR && self.newer_field(F::YEAR_WOY, F::YEAR) == F::YEAR_WOY {
            self.fields[F::YEAR_WOY]
        } else {
            self.compute_extended_year()
        };
        self.internal_set(F::EXTENDED_YEAR, year);
        if self.failed || year > i32::MAX / 400 {
            self.fail();
            return 0;
        }

        let month = if self.is_set(F::MONTH) || self.is_set(F::ORDINAL_MONTH) {
            self.internal_month()
        } else {
            self.default_month_in_year(year)
        };
        // the day before the first day of the year or the month
        let period_month = if use_month { month } else { 0 };
        let period = self.compute_month_start(year, period_month, use_month) as i32;
        if self.failed {
            return 0;
        }

        let resolved = match best_field {
            F::DATE => {
                let dom = if self.is_set(F::DATE) {
                    self.fields[F::DATE]
                } else {
                    self.default_day_in_month(year, month)
                };
                dom.checked_add(period)
            }
            F::DAY_OF_YEAR => self.fields[F::DAY_OF_YEAR].checked_add(period),
            F::DAY_OF_WEEK_IN_MONTH => self.resolve_day_of_week_in_month(year, period),
            _ => self.resolve_week(best_field, year, period),
        };
        self.or_fail(resolved)
    }

    /// The localized day of the week, from 0, of the first day of a period that starts after a
    /// Julian day.
    fn first_day_of_period(&self, julian_day: i32) -> i32 {
        let dow = grego::julian_day_to_day_of_week(julian_day.wrapping_add(1));
        (dow - self.first_day_of_week).rem_euclid(7)
    }

    fn resolve_day_of_week_in_month(&mut self, year: i32, period: i32) -> Option<i32> {
        // the first day with the target day of the week, which can fall just before the period
        let mut date = 1 - self.first_day_of_period(period) + self.local_day_of_week();
        if date < 1 {
            date += 7;
        }
        let ordinal = self.internal_get_or(F::DAY_OF_WEEK_IN_MONTH, 1);
        let weeks = if ordinal >= 0 {
            ordinal - 1
        } else {
            // count backwards from the last day with that day of the week in the month
            let month = self.internal_month_or(0);
            let month_length = self.month_length(year, month);
            ((month_length - date) / 7).checked_add(ordinal + 1)?
        };
        period.checked_add(date.checked_add(weeks.checked_mul(7)?)?)
    }

    fn resolve_week(&mut self, best_field: usize, year: i32, period: i32) -> Option<i32> {
        let minimal_days = self.minimal_days_in_first_week;
        let dow_local = self.local_day_of_week();
        let mut period = period;
        let mut first = self.first_day_of_period(period);
        let week = self.fields[best_field];

        // the week of the year has to stay within the year it was given for
        if best_field == F::WEEK_OF_YEAR
            && (!self.is_set(F::YEAR_WOY)
                || (self.resolve_fields(YEAR_PRECEDENCE) != Some(F::YEAR_WOY)
                    && self.stamp[F::YEAR_WOY] != STAMP_INTERNALLY_SET))
        {
            let next_period = self.compute_month_start(year + 1, 0, false) as i32;
            let next_first = self.first_day_of_period(next_period);
            if week == 1 {
                // the first week may belong to the next year
                if next_first > 0 && 7 - next_first >= minimal_days {
                    period = next_period;
                    first = next_first;
                }
            } else if week >= self.limit(best_field, Limit::LeastMaximum) {
                // the last week may belong to the previous year
                let mut date = 1 - first + dow_local;
                if 7 - first < minimal_days {
                    date += 7;
                }
                let date = (week - 1)
                    .checked_mul(7)?
                    .checked_add(date)?
                    .checked_add(period)?;
                if date > next_period {
                    period = self.compute_month_start(year.checked_sub(1)?, 0, false) as i32;
                    if self.failed {
                        return None;
                    }
                    first = self.first_day_of_period(period);
                }
            }
        }

        let mut date = 1 - first + dow_local;
        if 7 - first < minimal_days {
            date += 7;
        }
        let weeks = week.checked_sub(1)?.checked_mul(7)?;
        period.checked_add(date.checked_add(weeks)?)
    }

    /// The day of the week of the current fields, from 0, relative to the first day of the week
    /// (`GetLocalDOW`).
    fn local_day_of_week(&self) -> i32 {
        let dow = match self.resolve_fields(DOW_PRECEDENCE) {
            Some(F::DAY_OF_WEEK) => self.fields[F::DAY_OF_WEEK].wrapping_sub(self.first_day_of_week),
            Some(F::DOW_LOCAL) => self.fields[F::DOW_LOCAL].wrapping_sub(1),
            _ => 0,
        };
        dow.rem_euclid(7)
    }

    /// The extended year that a year and week of the week-based year describe
    /// (`HandleGetExtendedYearFromWeekFields`).
    pub(super) fn extended_year_from_week_fields(&mut self, year_woy: i32, woy: i32) -> i32 {
        let best_field = self.resolve_fields(self.date_precedence());
        let dow_local = self.local_day_of_week();
        let year_start = self.compute_month_start(year_woy, 0, false) as i32;
        let next_year_start = self.compute_month_start(year_woy.wrapping_add(1), 0, false) as i32;
        let first = self.first_day_of_period(year_start);
        // whether the first week of the year is too short to belong to it
        let starts_in_previous_year = 7 - first < self.minimal_days_in_first_week;
        let last_week = self.limit(F::WEEK_OF_YEAR, Limit::LeastMaximum);

        match best_field {
            Some(F::WEEK_OF_YEAR) if woy == 1 => {
                // the first week is split between the two years if it is not too short
                let in_previous_year = !starts_in_previous_year && dow_local < first;
                year_woy.wrapping_sub(i32::from(in_previous_year))
            }
            Some(F::WEEK_OF_YEAR) if woy >= last_week => {
                // the last week may already be the first week of the next year
                let mut julian_day = (woy.wrapping_sub(1).wrapping_mul(7))
                    .wrapping_add(year_start)
                    .wrapping_add(7 - first + dow_local);
                if !starts_in_previous_year {
                    julian_day = julian_day.wrapping_sub(7);
                }
                let in_next_year = julian_day.wrapping_add(1) >= next_year_start;
                year_woy.wrapping_add(i32::from(in_next_year))
            }
            Some(F::DATE) => {
                let month = self.internal_month();
                if month == 0 && woy >= last_week {
                    year_woy.wrapping_add(1)
                } else if month != 0 && woy == 1 {
                    year_woy.wrapping_sub(1)
                } else {
                    year_woy
                }
            }
            _ => year_woy,
        }
    }

    // Computing the fields from the time

    fn compute_fields(&mut self) {
        let Offsets { raw, dst } = self.zone.offsets(self.time);
        let local = self.time + i64::from(raw + dst);

        // the fields that the calendar system derives from the Julian day start out unset
        self.stamp = [STAMP_INTERNALLY_SET; F::COUNT];
        for field in [
            F::ERA,
            F::YEAR,
            F::MONTH,
            F::DATE,
            F::DAY_OF_YEAR,
            F::EXTENDED_YEAR,
            F::ORDINAL_MONTH,
        ] {
            self.stamp[field] = STAMP_UNSET;
        }

        let epoch_day = local.div_euclid(MILLIS_PER_DAY);
        let (Ok(epoch_day), Ok(julian_day)) = (
            i32::try_from(epoch_day),
            i32::try_from(epoch_day + i64::from(JULIAN_1970_CE)),
        ) else {
            self.fail();
            return;
        };
        self.internal_set(F::JULIAN_DAY, julian_day);

        // every calendar system is computed from the proleptic Gregorian fields of the day
        self.gregorian = grego::day_to_fields(epoch_day);
        self.internal_set(F::DAY_OF_WEEK, self.gregorian.dow);
        self.compute_system_fields(julian_day);
        self.compute_week_fields();

        let millis_in_day = local.rem_euclid(MILLIS_PER_DAY) as i32;
        let hour_of_day = millis_in_day / HOUR;
        self.fields[F::MILLISECONDS_IN_DAY] = millis_in_day;
        self.fields[F::MILLISECOND] = millis_in_day % 1000;
        self.fields[F::SECOND] = millis_in_day / 1000 % 60;
        self.fields[F::MINUTE] = millis_in_day / 60_000 % 60;
        self.fields[F::HOUR_OF_DAY] = hour_of_day;
        self.fields[F::AM_PM] = hour_of_day / 12;
        self.fields[F::HOUR] = hour_of_day % 12;
        self.fields[F::ZONE_OFFSET] = raw;
        self.fields[F::DST_OFFSET] = dst;
    }

    /// The week number of a day within a period, given the day of the week of a day of it.
    fn week_number(&self, desired_day: i32, day_of_period: i32, day_of_week: i32) -> i32 {
        // the localized day of the week, from 0, of the first day of the period
        let period_start = (day_of_week - self.first_day_of_week - day_of_period + 1).rem_euclid(7);
        // fill out the first week, then only count it if it is long enough
        let week = (desired_day + period_start - 1) / 7;
        week + i32::from(7 - period_start >= self.minimal_days_in_first_week)
    }

    fn compute_week_fields(&mut self) {
        let day_of_week = self.fields[F::DAY_OF_WEEK];
        let minimal_days = self.minimal_days_in_first_week;
        let rel_dow = (day_of_week + 7 - self.first_day_of_week) % 7;
        self.internal_set(F::DOW_LOCAL, rel_dow + 1);

        let eyear = self.fields[F::EXTENDED_YEAR];
        let day_of_year = self.fields[F::DAY_OF_YEAR];

        // days at the start of a year can fall into the last week of the previous year, and days
        // at the end of a year into the first week of the next one
        let mut year_of_woy = eyear;
        let rel_dow_jan1 = (day_of_week - day_of_year + 7001 - self.first_day_of_week) % 7;
        let mut woy = (day_of_year - 1 + rel_dow_jan1) / 7;
        if 7 - rel_dow_jan1 >= minimal_days {
            woy += 1;
        }
        if woy == 0 {
            // the day is in the last week of the previous year
            let day_of_previous_year = day_of_year + self.year_length(eyear - 1);
            woy = self.week_number(day_of_previous_year, day_of_previous_year, day_of_week);
            year_of_woy -= 1;
        } else {
            let last_doy = self.year_length(eyear);
            // only the last few days of the year can be in the first week of the next one
            if day_of_year >= last_doy - 5 {
                let last_rel_dow = (rel_dow + last_doy - day_of_year).rem_euclid(7);
                if 6 - last_rel_dow >= minimal_days && day_of_year + 7 - rel_dow > last_doy {
                    woy = 1;
                    year_of_woy += 1;
                }
            }
        }
        self.fields[F::WEEK_OF_YEAR] = woy;
        self.fields[F::YEAR_WOY] = year_of_woy;

        let dom = self.fields[F::DATE];
        self.fields[F::WEEK_OF_MONTH] = self.week_number(dom, dom, day_of_week);
        self.fields[F::DAY_OF_WEEK_IN_MONTH] = (dom - 1) / 7 + 1;
    }

    // Arithmetic

    /// Adds an amount to a field, keeping the wall clock time invariant for date fields. Several
    /// adds make up one operation: a failure in any of them is kept until the next call to
    /// [`Self::set_time`].
    pub fn add(&mut self, field: usize, amount: i32) {
        match self.system {
            // these step over leap months
            System::Hebrew if matches!(field, F::MONTH | F::ORDINAL_MONTH) => {
                hebrew::add_months(self, amount);
            }
            System::Chinese | System::Dangi if matches!(field, F::MONTH | F::ORDINAL_MONTH) => {
                chinese::add_months(self, amount);
            }
            _ => self.add_to_field(field, amount),
        }
    }

    /// Adds to a field that is not a fixed amount of time by setting it.
    fn add_to_year_or_month(&mut self, field: usize, amount: i32) {
        let value = self.get_checked(field);
        if self.failed {
            return;
        }
        let Some(value) = value.checked_add(amount) else {
            self.fail();
            return;
        };
        self.set(field, value);
        // adding a month to the 31st of a month keeps it within the resulting month
        self.pin_field(F::DATE);
    }

    /// What adding does unless the calendar system has its own way (`FieldCalendar::AddChecked`).
    fn add_to_field(&mut self, field: usize, amount: i32) {
        if self.failed || amount == 0 {
            return;
        }

        // The amount is converted to milliseconds and added to the time. For fields of a day or
        // more the wall clock time has to stay the same across a change in the zone offset. For
        // smaller fields that would undo the addition itself.
        let (length, keep_wall_time) = match field {
            F::ERA => {
                let era = self.get_checked(F::ERA);
                let year = self.get_checked(F::YEAR);
                if self.failed {
                    return;
                }
                let Some(era) = era.checked_add(amount) else {
                    self.fail();
                    return;
                };
                self.set(F::ERA, era);
                self.pin_field(F::ERA);
                // keep the same year within the new era
                self.set(F::YEAR, year);
                self.pin_field(F::DATE);
                return;
            }
            // extended years continue across era boundaries
            F::YEAR => return self.add_to_year_or_month(F::EXTENDED_YEAR, amount),
            F::YEAR_WOY | F::EXTENDED_YEAR | F::MONTH | F::ORDINAL_MONTH => {
                return self.add_to_year_or_month(field, amount);
            }
            F::WEEK_OF_YEAR | F::WEEK_OF_MONTH | F::DAY_OF_WEEK_IN_MONTH => (MILLIS_PER_WEEK, true),
            F::AM_PM => (12 * MILLIS_PER_HOUR, true),
            F::DATE | F::DAY_OF_YEAR | F::DAY_OF_WEEK | F::DOW_LOCAL | F::JULIAN_DAY => {
                (MILLIS_PER_DAY, true)
            }
            F::HOUR_OF_DAY | F::HOUR => (MILLIS_PER_HOUR, false),
            F::MINUTE => (MILLIS_PER_MINUTE, false),
            F::SECOND => (MILLIS_PER_SECOND, false),
            F::MILLISECOND | F::MILLISECONDS_IN_DAY => (1, false),
            _ => return self.fail(),
        };
        let delta = i64::from(amount) * length;

        if !keep_wall_time {
            let time = self.time();
            self.set_time_checked(time + delta);
            return;
        }

        let previous_offset = self.zone_offset();
        let previous_wall_time = self.get_checked(F::MILLISECONDS_IN_DAY);
        let time = self.time();
        self.set_time_checked(time + delta);
        let mut wall_time = self.get_checked(F::MILLISECONDS_IN_DAY);
        if wall_time == previous_wall_time {
            return;
        }
        // a zone transition between the two instants shifted the wall clock time
        let time = self.time;
        let offset = self.zone_offset();
        if offset == previous_offset {
            return;
        }
        // a shift of a whole day or more must not move the date, which happens for the zones
        // that crossed the date line
        let adjustment = (previous_offset - offset) % MILLIS_PER_DAY as i32;
        if adjustment != 0 {
            self.set_time_checked(time + i64::from(adjustment));
            wall_time = self.get_checked(F::MILLISECONDS_IN_DAY);
        }
        // the wall clock time does not exist on the resulting date, so it is interpreted with
        // the offsets from after the transition
        if wall_time != previous_wall_time && adjustment < 0 {
            self.set_time_checked(time);
        }
    }

    fn zone_offset(&mut self) -> i32 {
        self.get_checked(F::DST_OFFSET) + self.get_checked(F::ZONE_OFFSET)
    }

    /// The instant that adding `amount` to a field of an instant reaches.
    fn time_after_adding(&mut self, start: i64, field: usize, amount: i32) -> i64 {
        self.set_time_checked(start);
        self.add(field, amount);
        self.time()
    }

    /// Tries to work out the difference from the average length of the field, which avoids the
    /// search when the guess turns out to bracket the answer (`TryGuessDifference`).
    fn guess_difference(&mut self, start: i64, target: i64, field: usize) -> Option<i32> {
        /// A small difference is found by the search in about as many steps as the guess would
        /// take to check.
        const WORTH_GUESSING: f64 = 8.0;
        const MAX_STEPS: i32 = 4;

        let estimate = (target as f64 - start as f64) / approximate_field_length(field)?;
        if !(WORTH_GUESSING..=f64::from(i32::MAX) / 2.0).contains(&estimate.abs()) {
            return None;
        }

        // The answer is the largest count that lands on or before the target. The guess is
        // walked to it rather than trusted, so a guess that is wrong only costs a step.
        let step = if target < start { -1 } else { 1 };
        let mut reaches = |count: i32| {
            let reached = self.time_after_adding(start, field, count);
            if self.failed {
                None
            } else if step > 0 {
                Some(reached <= target)
            } else {
                Some(reached >= target)
            }
        };
        let mut count = estimate as i32;
        if reaches(count)? {
            // the guess lands on or before the target, so walk forward while the next one does
            for _ in 0..MAX_STEPS {
                if !reaches(count + step)? {
                    return Some(count);
                }
                count += step;
            }
        } else {
            // the guess passed the target, so walk back to the last count that does not
            for _ in 0..MAX_STEPS {
                count -= step;
                if reaches(count)? {
                    return Some(count);
                }
            }
        }
        None
    }

    /// The number of times a field has to be incremented to reach an instant, leaving the
    /// calendar at the instant that this many increments reach.
    pub fn field_difference(&mut self, target: i64, field: usize) -> i32 {
        self.failed = false;
        let start = self.time();
        let result = if field == F::ERA {
            self.era_difference(start, target)
        } else if start == target {
            Some(0)
        } else if let Some(guess) = self.guess_difference(start, target, field) {
            // most differences are close to what the average length of the field predicts, which
            // saves the search from having to bracket the answer from scratch
            self.time_after_adding(start, field, guess);
            Some(guess)
        } else {
            self.failed = false;
            self.search_difference(start, target, field)
        };
        self.or_fail(result)
    }

    /// Eras can start partway through a year, so only complete eras between two dates count.
    fn era_difference(&mut self, start: i64, target: i64) -> Option<i32> {
        let start_era = self.get_checked(F::ERA);
        self.set_time_checked(target);
        let target_era = self.get_checked(F::ERA);
        if self.failed {
            return None;
        }
        // start by applying the difference between the two era numbers
        let mut difference = target_era.checked_sub(start_era)?;
        let reached = self.time_after_adding(start, F::ERA, difference);
        if self.failed {
            return None;
        }
        // check whether it reaches the target without overshooting it
        if start < target && reached > target {
            difference -= 1;
        } else if start > target && reached < target {
            difference += 1;
        } else {
            return Some(difference);
        }
        self.time_after_adding(start, F::ERA, difference);
        (!self.failed).then_some(difference)
    }

    /// Searches for the difference by doubling it until it overshoots, then bisecting. The
    /// amount is always added to the start, so that adding a year to February 29 four times in a
    /// row does not get stuck on February 28.
    fn search_difference(&mut self, start: i64, target: i64, field: usize) -> Option<i32> {
        let forward = start < target;
        let overshoots = |reached: i64| {
            if forward {
                reached > target
            } else {
                reached < target
            }
        };
        // the largest amount that is known not to overshoot, and one that is known to
        let mut within = 0;
        let mut beyond = if forward { 1 } else { -1 };
        while !self.failed {
            let reached = self.time_after_adding(start, field, beyond);
            if reached == target {
                return Some(beyond);
            }
            if overshoots(reached) {
                break;
            }
            if beyond == i32::MAX || beyond == i32::MIN {
                return None;
            }
            within = beyond;
            beyond = beyond.saturating_mul(2);
        }
        while (beyond - within).abs() > 1 && !self.failed {
            let middle = within + (beyond - within) / 2;
            let reached = self.time_after_adding(start, field, middle);
            if reached == target {
                return Some(middle);
            }
            if overshoots(reached) {
                beyond = middle;
            } else {
                within = middle;
            }
        }
        self.time_after_adding(start, field, within);
        Some(within)
    }

    // Actual limits

    /// Sets up a copy for the computation of an actual limit of a field.
    pub(super) fn prepare_actual_limit(&mut self, field: usize, is_minimum: bool) {
        let greatest_minimum = |calendar: &Self, field| calendar.limit(field, Limit::GreatestMinimum);
        self.set(F::MILLISECONDS_IN_DAY, 0);
        match field {
            F::YEAR | F::EXTENDED_YEAR => {
                self.set(F::DAY_OF_YEAR, greatest_minimum(self, F::DAY_OF_YEAR));
            }
            F::YEAR_WOY => {
                self.set(F::WEEK_OF_YEAR, greatest_minimum(self, F::WEEK_OF_YEAR));
                self.set(F::DATE, greatest_minimum(self, F::DATE));
            }
            F::MONTH => self.set(F::DATE, greatest_minimum(self, F::DATE)),
            F::DAY_OF_WEEK_IN_MONTH => {
                // the maximum occurs for the day of the week of the first of the month
                self.set(F::DATE, 1);
                let day_of_week = self.get(F::DAY_OF_WEEK);
                self.set(F::DAY_OF_WEEK, day_of_week);
            }
            F::WEEK_OF_MONTH | F::WEEK_OF_YEAR => {
                // the last week of a month or year contains the first day of the week, and the
                // first week contains the last day of the week
                let dow = if is_minimum {
                    (self.first_day_of_week + 5) % 7 + 1
                } else {
                    self.first_day_of_week
                };
                self.set(F::DAY_OF_WEEK, dow);
            }
            _ => {}
        }
        // setting the field itself last gives it the newest stamp
        self.set(field, greatest_minimum(self, field));
    }

    /// Walks a field from one limit towards the other until it stops normalizing to itself.
    fn walk_to_limit(&mut self, field: usize, start: i32, end: i32) -> i32 {
        if start == end {
            return start;
        }
        let step = if end > start { 1 } else { -1 };
        let mut work = self.clone();
        work.prepare_actual_limit(field, step < 0);
        work.set(field, start);
        if work.get(field) != start {
            return start;
        }
        let mut result = start;
        while result != end {
            work.add(field, step);
            if work.get(field) != result + step {
                break;
            }
            result += step;
        }
        self.failed = work.failed;
        result
    }

    /// The largest value a field can have given the other fields of the current date.
    pub fn actual_maximum(&mut self, field: usize) -> i32 {
        self.failed = false;
        match self.system {
            System::Japanese if field == F::YEAR => japanese::actual_maximum_year(self),
            System::Chinese | System::Dangi if field == F::DATE => chinese::actual_maximum_date(self),
            _ => self.actual_maximum_checked(field),
        }
    }

    fn actual_maximum_checked(&mut self, field: usize) -> i32 {
        if self.failed {
            return 0;
        }
        match field {
            F::DATE | F::DAY_OF_YEAR => {
                let mut work = self.clone();
                work.prepare_actual_limit(field, false);
                let year = work.get(F::EXTENDED_YEAR);
                let result = if field == F::DATE {
                    let month = work.get(F::MONTH);
                    self.month_length(year, month)
                } else {
                    self.year_length(year)
                };
                self.failed = work.failed;
                result
            }
            F::DAY_OF_WEEK
            | F::AM_PM
            | F::HOUR
            | F::HOUR_OF_DAY
            | F::MINUTE
            | F::SECOND
            | F::MILLISECOND
            | F::ZONE_OFFSET
            | F::DST_OFFSET
            | F::DOW_LOCAL
            | F::JULIAN_DAY
            | F::MILLISECONDS_IN_DAY => self.maximum(field),
            _ => {
                let least = self.limit(field, Limit::LeastMaximum);
                self.walk_to_limit(field, least, self.maximum(field))
            }
        }
    }

    fn actual_minimum_checked(&mut self, field: usize) -> i32 {
        if self.failed {
            return 0;
        }
        let greatest = self.limit(field, Limit::GreatestMinimum);
        self.walk_to_limit(field, greatest, self.limit(field, Limit::Minimum))
    }

    /// Clamps a field to the range that it can actually have.
    pub(super) fn pin_field(&mut self, field: usize) {
        let max = self.actual_maximum_checked(field);
        let min = self.actual_minimum_checked(field);
        if self.failed {
            return;
        }
        if self.fields[field] > max {
            self.set(field, max);
        } else if self.fields[field] < min {
            self.set(field, min);
        }
    }

    // What the calendar systems fill in

    /// The Julian day of the day before the first day of a month, or of the year if `use_month`
    /// is false (`HandleComputeMonthStart`).
    pub(super) fn compute_month_start(&mut self, eyear: i32, month: i32, use_month: bool) -> i64 {
        match self.system {
            System::Gregorian | System::Iso8601 | System::Buddhist | System::Roc | System::Japanese => {
                gregorian::compute_month_start(self, eyear, month)
            }
            System::Coptic | System::Ethiopic | System::EthiopicAmeteAlem => {
                coptic::compute_month_start(self.system, eyear, month)
            }
            System::Persian => persian::persian_month_start(self, eyear, month),
            System::Indian => persian::indian_month_start(self, eyear, month),
            System::Islamic
            | System::IslamicRgsa
            | System::IslamicCivil
            | System::IslamicTbla
            | System::IslamicUmalqura => islamic::compute_month_start(self, eyear, month),
            System::Hebrew => hebrew::compute_month_start(self, eyear, month),
            System::Chinese | System::Dangi => {
                let is_leap_month = use_month && self.internal_get(F::IS_LEAP_MONTH) != 0;
                chinese::compute_month_start(self, eyear, month, is_leap_month)
            }
        }
    }

    /// The number of days in a month (`HandleGetMonthLength`).
    pub(super) fn month_length(&mut self, eyear: i32, month: i32) -> i32 {
        match self.system {
            System::Gregorian | System::Iso8601 | System::Buddhist | System::Roc | System::Japanese => {
                gregorian::month_length(self.cutover, eyear, month)
            }
            System::Persian => persian::persian_month_length(eyear, month),
            System::Indian => persian::indian_month_length(eyear, month),
            System::Islamic
            | System::IslamicRgsa
            | System::IslamicCivil
            | System::IslamicTbla
            | System::IslamicUmalqura => islamic::month_length(self.system, eyear, month),
            System::Hebrew => hebrew::month_length(self, eyear, month),
            System::Chinese | System::Dangi => {
                let is_leap_month = self.internal_get(F::IS_LEAP_MONTH) == 1;
                chinese::month_length(self, eyear, month, is_leap_month)
            }
            System::Coptic | System::Ethiopic | System::EthiopicAmeteAlem => {
                let Some(next_month) = month.checked_add(1) else {
                    self.fail();
                    return 0;
                };
                let end = self.compute_month_start(eyear, next_month, true);
                (end - self.compute_month_start(eyear, month, true)) as i32
            }
        }
    }

    /// The number of days in a year (`HandleGetYearLength`).
    fn year_length(&mut self, eyear: i32) -> i32 {
        match self.system {
            System::Gregorian | System::Iso8601 | System::Buddhist | System::Roc | System::Japanese => {
                gregorian::year_length(self.cutover, eyear)
            }
            System::Persian => persian::persian_year_length(eyear),
            System::Indian => persian::indian_year_length(eyear),
            System::Islamic
            | System::IslamicRgsa
            | System::IslamicCivil
            | System::IslamicTbla
            | System::IslamicUmalqura => islamic::year_length(self.system, eyear),
            System::Hebrew => hebrew::year_length(self, eyear),
            System::Chinese
            | System::Dangi
            | System::Coptic
            | System::Ethiopic
            | System::EthiopicAmeteAlem => {
                let end = self.compute_month_start(eyear.wrapping_add(1), 0, false);
                (end - self.compute_month_start(eyear, 0, false)) as i32
            }
        }
    }

    /// Computes the era, year, month, day of the month, day of the year and extended year of a
    /// Julian day (`HandleComputeFields`).
    fn compute_system_fields(&mut self, julian_day: i32) {
        match self.system {
            System::Gregorian | System::Iso8601 => gregorian::compute_fields(self, julian_day),
            System::Buddhist => gregorian::compute_buddhist_fields(self, julian_day),
            System::Roc => gregorian::compute_roc_fields(self, julian_day),
            System::Japanese => japanese::compute_fields(self, julian_day),
            System::Coptic | System::Ethiopic | System::EthiopicAmeteAlem => {
                coptic::compute_fields(self, julian_day);
            }
            System::Persian => persian::compute_persian_fields(self, julian_day),
            System::Indian => persian::compute_indian_fields(self),
            System::IslamicCivil | System::IslamicTbla => islamic::compute_civil_fields(self, julian_day),
            System::Islamic | System::IslamicRgsa => islamic::compute_observed_fields(self, julian_day),
            System::IslamicUmalqura => islamic::compute_umalqura_fields(self, julian_day),
            System::Hebrew => hebrew::compute_fields(self, julian_day),
            System::Chinese | System::Dangi => chinese::compute_fields(self, julian_day),
        }
    }

    /// The extended year that the currently set fields describe (`HandleGetExtendedYear`).
    fn compute_extended_year(&mut self) -> i32 {
        match self.system {
            System::Gregorian | System::Iso8601 => gregorian::extended_year(self),
            System::Buddhist => gregorian::buddhist_extended_year(self),
            System::Roc => gregorian::roc_extended_year(self),
            System::Japanese => japanese::extended_year(self),
            System::Coptic | System::Ethiopic => coptic::extended_year(self),
            System::Chinese | System::Dangi => chinese::extended_year(self),
            System::EthiopicAmeteAlem
            | System::Persian
            | System::Indian
            | System::Islamic
            | System::IslamicRgsa
            | System::IslamicCivil
            | System::IslamicTbla
            | System::IslamicUmalqura
            | System::Hebrew => {
                // the years are extended years
                self.internal_get_or(self.newer_field(F::EXTENDED_YEAR, F::YEAR), 1)
            }
        }
    }

    /// The limit of a field in the calendar system (`HandleGetLimit`).
    fn system_limit(&self, field: usize, limit: Limit) -> i32 {
        let limits = match self.system {
            System::Gregorian | System::Iso8601 => &gregorian::LIMITS,
            System::Buddhist => return gregorian::buddhist_limit(field, limit),
            System::Roc => return gregorian::roc_limit(field, limit),
            System::Japanese => return japanese::limit(field, limit),
            // there is only one era
            System::EthiopicAmeteAlem if field == F::ERA => return 0,
            System::Coptic | System::Ethiopic | System::EthiopicAmeteAlem => &coptic::LIMITS,
            System::Persian => &persian::PERSIAN_LIMITS,
            System::Indian => &persian::INDIAN_LIMITS,
            System::Islamic
            | System::IslamicRgsa
            | System::IslamicCivil
            | System::IslamicTbla
            | System::IslamicUmalqura => &islamic::LIMITS,
            System::Hebrew => &hebrew::LIMITS,
            System::Chinese | System::Dangi => &chinese::LIMITS,
        };
        limits[field][limit as usize]
    }

    /// The month that a year starts with (`GetDefaultMonthInYear`).
    fn default_month_in_year(&self, eyear: i32) -> i32 {
        match self.system {
            System::Japanese => japanese::default_month_in_year(self, eyear),
            _ => 0,
        }
    }

    /// The day that a month starts with (`GetDefaultDayInMonth`).
    fn default_day_in_month(&self, eyear: i32, month: i32) -> i32 {
        match self.system {
            System::Japanese => japanese::default_day_in_month(self, eyear, month),
            _ => 1,
        }
    }

    /// The order in which the fields that describe a date are tried (`GetDatePrecedence`).
    const fn date_precedence(&self) -> ResolutionTable {
        match self.system {
            System::Chinese | System::Dangi => chinese::DATE_PRECEDENCE,
            _ => DATE_PRECEDENCE,
        }
    }
}

/// Roughly how long a field is, in milliseconds, which is only used to guess how many of them
/// fit between two instants (`ApproximateFieldLength`).
fn approximate_field_length(field: usize) -> Option<f64> {
    const DAY: f64 = MILLIS_PER_DAY as f64;
    Some(match field {
        F::ERA => return None,
        F::YEAR | F::YEAR_WOY | F::EXTENDED_YEAR => 365.2425 * DAY,
        F::MONTH | F::ORDINAL_MONTH => 30.436_875 * DAY,
        F::WEEK_OF_YEAR | F::WEEK_OF_MONTH | F::DAY_OF_WEEK_IN_MONTH => MILLIS_PER_WEEK as f64,
        F::DATE | F::DAY_OF_YEAR | F::DAY_OF_WEEK | F::DOW_LOCAL | F::JULIAN_DAY => DAY,
        F::AM_PM => 12.0 * MILLIS_PER_HOUR as f64,
        F::HOUR | F::HOUR_OF_DAY => MILLIS_PER_HOUR as f64,
        F::MINUTE => MILLIS_PER_MINUTE as f64,
        F::SECOND => MILLIS_PER_SECOND as f64,
        _ => 1.0,
    })
}
