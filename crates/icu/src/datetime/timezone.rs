//! Time zones (`timezone.hpp`, `timezone.cpp`): the UTC offsets that apply at an instant or at
//! a local time. Offsets are in milliseconds, times in milliseconds since 1970-01-01 UTC.

use std::sync::{Arc, OnceLock};

use super::grego::{self, DayFields, MILLIS_PER_DAY, MILLIS_PER_HOUR, MILLIS_PER_SECOND};
use super::tz_data::{Rule, RuleBoundary, TypeOffset, ZoneData, tz_data};

/// How a local time that does not exist, or that occurs twice, is resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LocalOption {
    /// By the offset that was in effect before the transition.
    Former,
    /// By the offset that is in effect after the transition.
    Latter,
}

/// The offsets that apply at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offsets {
    /// The standard offset.
    pub raw: i32,
    /// What daylight savings time adds to it.
    pub dst: i32,
}

impl Offsets {
    pub const fn total(self) -> i32 {
        self.raw + self.dst
    }
}

/// A time zone: a mapping between instants and the UTC offsets that apply to them.
#[derive(Clone, Debug)]
pub struct TimeZone {
    id: Arc<str>,
    kind: ZoneKind,
}

#[derive(Clone, Copy, Debug)]
enum ZoneKind {
    /// A zone of the time zone database.
    Olson(OlsonZone),
    /// A `GMT[+-]hh:mm` zone.
    Simple(SimpleZone),
}

impl PartialEq for TimeZone {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl TimeZone {
    /// The time zone with an identifier. Identifiers of the form `GMT[+-]hh[:mm[:ss]]` describe
    /// a zone with a fixed offset.
    pub fn try_create(id: &str) -> Option<Self> {
        let kind = match tz_data().find_zone(id) {
            Some(data) => ZoneKind::Olson(OlsonZone::new(data)),
            None => ZoneKind::Simple(SimpleZone::fixed(parse_custom_offset(id)?)),
        };
        Some(Self {
            id: Arc::from(id),
            kind,
        })
    }

    /// Coordinated universal time.
    #[allow(clippy::expect_used, reason = "the database is part of the program")]
    pub fn utc() -> Self {
        Self::try_create("UTC").expect("UTC is a zone of the database")
    }

    /// The identifiers of the known time zones, sorted (`GetAvailableIds`).
    pub fn available_ids() -> &'static [&'static str] {
        static IDS: OnceLock<Vec<&'static str>> = OnceLock::new();
        IDS.get_or_init(|| {
            // Etc/Unknown is the placeholder for an unidentified zone: it can be looked up, but
            // it is not listed
            tz_data()
                .zone_names()
                .filter(|name| *name != "Etc/Unknown")
                .collect()
        })
    }

    /// The identifiers that share the data of a zone, including its own (`GetEquivalentIds`).
    pub fn equivalent_ids(id: &str) -> impl Iterator<Item = &'static str> + use<> {
        let data = tz_data();
        data.find_zone(id)
            .map_or(&[][..], |zone| &zone.links)
            .iter()
            .map(|&link| data.zone_name(usize::from(link)))
    }

    /// The time zone of the host, if it can be determined (`TryCreateDefault`).
    pub fn try_create_default() -> Option<Self> {
        // an explicitly configured zone takes priority over the host configuration; a colon
        // forces it to be interpreted as a name
        let configured = std::env::var("TZ").ok();
        let configured = configured
            .as_deref()
            .and_then(|id| Self::try_create(id.strip_prefix(':').unwrap_or(id)));
        configured.or_else(|| {
            // the host zone is the zone info file that /etc/localtime points at
            let path = std::fs::read_link("/etc/localtime").ok()?;
            let (_, id) = path.to_str()?.split_once("zoneinfo/")?;
            Self::try_create(id)
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The offsets that apply at an instant.
    pub fn offsets(&self, millis: i64) -> Offsets {
        match &self.kind {
            ZoneKind::Olson(zone) => zone.offsets(millis),
            ZoneKind::Simple(zone) => zone.offsets(millis),
        }
    }

    /// The offsets that apply at a local (wall clock) time.
    pub(super) fn offsets_from_local(
        &self,
        millis: i64,
        non_existing: LocalOption,
        duplicated: LocalOption,
    ) -> Offsets {
        match &self.kind {
            ZoneKind::Olson(zone) => zone.offsets_from_local(millis, non_existing, duplicated),
            ZoneKind::Simple(zone) => zone.offsets_from_local(millis, non_existing, duplicated),
        }
    }
}

/// How the time of a rule is expressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TimeMode {
    Wall,
    Standard,
    Utc,
}

/// How the day of a rule is selected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::enum_variant_names, reason = "the names of ICU")]
enum DayMode {
    DayOfMonth,
    DayOfWeekInMonth,
    DayOfWeekGeDom,
    DayOfWeekLeDom,
}

/// One end of the daylight savings period.
#[derive(Clone, Copy, Debug)]
struct Boundary {
    month: i32,
    day: i32,
    day_of_week: i32,
    time: i32,
    time_mode: TimeMode,
    day_mode: DayMode,
}

impl Boundary {
    /// `DecodeRule`.
    fn decode(rule: RuleBoundary) -> Self {
        let day_mode = match (rule.day_of_week, rule.day) {
            (0, _) => DayMode::DayOfMonth,
            (1.., _) => DayMode::DayOfWeekInMonth,
            (_, 1..) => DayMode::DayOfWeekGeDom,
            _ => DayMode::DayOfWeekLeDom,
        };
        Self {
            month: rule.month,
            day: match day_mode {
                DayMode::DayOfWeekLeDom => -rule.day,
                _ => rule.day,
            },
            day_of_week: rule.day_of_week.abs(),
            time: rule.time * MILLIS_PER_SECOND as i32,
            time_mode: match rule.time_mode {
                0 => TimeMode::Wall,
                1 => TimeMode::Standard,
                _ => TimeMode::Utc,
            },
            day_mode,
        }
    }

    /// Compares a date within a year, shifted by `millis_delta`, to the boundary
    /// (`CompareToRule`).
    fn compare(&self, date: DayFields, millis: i32, millis_delta: i32) -> std::cmp::Ordering {
        const DAY: i32 = MILLIS_PER_DAY as i32;
        let month_length = grego::month_length(date.month, grego::is_leap_year(date.year));
        let DayFields {
            mut month,
            mut dom,
            mut dow,
            ..
        } = date;

        // shift the date so that its time can be compared to the rule directly
        let mut millis = millis + millis_delta;
        while millis >= DAY {
            millis -= DAY;
            dom += 1;
            dow = 1 + dow % 7;
            if dom > month_length {
                dom = 1;
                // the month may overflow past December: it is only compared to a real month
                month += 1;
            }
        }
        while millis < 0 {
            millis += DAY;
            dom -= 1;
            dow = 1 + (dow + 5) % 7;
            if dom < 1 {
                dom = grego::previous_month_length(date.year, date.month);
                month -= 1;
            }
        }

        // a February 29 rule applies to the last day of February in other years
        let day = self.day.min(month_length);
        let rule_dom = match self.day_mode {
            DayMode::DayOfMonth => day,
            // the day of the week of the first of the month follows from the given day
            DayMode::DayOfWeekInMonth if day > 0 => {
                1 + (day - 1) * 7 + (7 + self.day_of_week - (dow - dom + 1)) % 7
            }
            DayMode::DayOfWeekInMonth => {
                month_length + (day + 1) * 7 - (7 + (dow + month_length - dom) - self.day_of_week) % 7
            }
            DayMode::DayOfWeekGeDom => day + (49 + self.day_of_week - day - dow + dom) % 7,
            // this can be less than 1 for rules that are not well-formed
            DayMode::DayOfWeekLeDom => day - (49 - self.day_of_week + day + dow - dom) % 7,
        };
        (month, dom, millis).cmp(&(self.month, rule_dom, self.time))
    }
}

/// A zone with a fixed standard offset and at most one recurring daylight savings rule
/// (`SimpleTimeZone`): the `GMT[+-]hh:mm` zones, and the zones of the database after their last
/// transition.
#[derive(Clone, Copy, Debug)]
struct SimpleZone {
    raw_offset: i32,
    daylight: Option<Daylight>,
}

/// The recurring daylight savings rule of a [`SimpleZone`].
#[derive(Clone, Copy, Debug)]
struct Daylight {
    start: Boundary,
    end: Boundary,
    savings: i32,
}

impl SimpleZone {
    const fn fixed(raw_offset: i32) -> Self {
        Self {
            raw_offset,
            daylight: None,
        }
    }

    fn with_rule(raw_offset: i32, rule: &Rule) -> Self {
        let savings = match rule.dst_savings {
            0 => MILLIS_PER_HOUR as i32,
            savings => savings * MILLIS_PER_SECOND as i32,
        };
        Self {
            raw_offset,
            daylight: Some(Daylight {
                start: Boundary::decode(rule.start),
                end: Boundary::decode(rule.end),
                savings,
            }),
        }
    }

    /// The daylight savings offset at a local standard time (`GetOffsetForFields`).
    fn dst_offset(&self, date: DayFields, millis: i32) -> i32 {
        let Some(daylight) = &self.daylight else {
            return 0;
        };
        if date.year < 0 {
            return 0;
        }
        let Daylight { start, end, savings } = daylight;
        let start_delta = match start.time_mode {
            TimeMode::Utc => -self.raw_offset,
            TimeMode::Wall | TimeMode::Standard => 0,
        };
        let started = start.compare(date, millis, start_delta).is_ge();
        let before_end = || {
            let end_delta = match end.time_mode {
                TimeMode::Wall => *savings,
                TimeMode::Standard => 0,
                TimeMode::Utc => -self.raw_offset,
            };
            end.compare(date, millis, end_delta).is_lt()
        };
        // in the southern hemisphere the period wraps around the end of the year
        let southern = start.month > end.month;
        let in_period = if southern {
            started || before_end()
        } else {
            started && before_end()
        };
        if in_period { *savings } else { 0 }
    }

    fn offsets_at_standard_time(&self, millis: i64) -> Offsets {
        let dst = grego::time_to_fields(millis).map_or(0, |(date, millis)| self.dst_offset(date, millis));
        Offsets {
            raw: self.raw_offset,
            dst,
        }
    }

    fn offsets(&self, millis: i64) -> Offsets {
        self.offsets_at_standard_time(millis + i64::from(self.raw_offset))
    }

    fn offsets_from_local(&self, millis: i64, non_existing: LocalOption, duplicated: LocalOption) -> Offsets {
        let offsets = self.offsets_at_standard_time(millis);
        let Some(daylight) = &self.daylight else {
            return offsets;
        };
        // the local time was interpreted as standard time: shift it if the caller asked for the
        // offsets before the transition
        let option = if offsets.dst > 0 { non_existing } else { duplicated };
        match option {
            LocalOption::Former => self.offsets_at_standard_time(millis - i64::from(daylight.savings)),
            LocalOption::Latter => offsets,
        }
    }
}

/// A zone of the time zone database (`OlsonTimeZone`): a list of transitions between offsets,
/// and the recurring rule that applies after them.
#[derive(Clone, Copy, Debug)]
struct OlsonZone {
    data: &'static ZoneData,
    /// The rule that applies after the transitions, and the first instant it applies to.
    final_zone: Option<(SimpleZone, i64)>,
}

impl OlsonZone {
    fn new(data: &'static ZoneData) -> Self {
        let final_zone = data.final_rule.as_ref().map(|rule| {
            (
                SimpleZone::with_rule(data.final_raw * MILLIS_PER_SECOND as i32, rule),
                grego::fields_to_day(data.final_year, 0, 1) * MILLIS_PER_DAY,
            )
        });
        Self { data, final_zone }
    }

    /// The rule that applies at a time, if the transitions have run out.
    fn final_zone(&self, millis: i64) -> Option<&SimpleZone> {
        let (zone, start) = self.final_zone.as_ref()?;
        (millis >= *start).then_some(zone)
    }

    /// The offsets after `transitions` of the transitions.
    fn offsets_after(&self, transitions: usize) -> TypeOffset {
        let index = match transitions {
            0 => 0,
            _ => usize::from(self.data.type_map[transitions - 1]),
        };
        self.data.type_offsets[index]
    }

    fn offsets_in_millis(&self, transitions: usize) -> Offsets {
        let offsets = self.offsets_after(transitions);
        Offsets {
            raw: offsets.raw_offset * MILLIS_PER_SECOND as i32,
            dst: offsets.dst_offset * MILLIS_PER_SECOND as i32,
        }
    }

    fn offsets(&self, millis: i64) -> Offsets {
        if let Some(zone) = self.final_zone(millis) {
            return zone.offsets(millis);
        }
        let seconds = millis.div_euclid(MILLIS_PER_SECOND);
        let transitions = &self.data.transitions;
        self.offsets_in_millis(transitions.partition_point(|&transition| transition <= seconds))
    }

    fn offsets_from_local(&self, millis: i64, non_existing: LocalOption, duplicated: LocalOption) -> Offsets {
        /// More than the largest offset of a zone: an earlier local time cannot have reached a
        /// transition.
        const MAX_OFFSET_SECONDS: i64 = 86_400;

        if let Some(zone) = self.final_zone(millis) {
            return zone.offsets_from_local(millis, non_existing, duplicated);
        }
        let seconds = millis.div_euclid(MILLIS_PER_SECOND);
        let transitions = &self.data.transitions;
        // the local time of a transition is within the margin of its instant, so only the
        // transitions around the local time have to be converted
        let mut passed =
            transitions.partition_point(|&transition| transition <= seconds + MAX_OFFSET_SECONDS);
        while passed > 0 {
            let total = |offsets: TypeOffset| i64::from(offsets.raw_offset + offsets.dst_offset);
            let before = total(self.offsets_after(passed - 1));
            let after = total(self.offsets_after(passed));
            // a transition to a larger offset skips local times, one to a smaller offset
            // repeats them
            let offset = match if after >= before { non_existing } else { duplicated } {
                LocalOption::Former => before.max(after),
                LocalOption::Latter => before.min(after),
            };
            if seconds >= transitions[passed - 1] + offset {
                break;
            }
            passed -= 1;
        }
        self.offsets_in_millis(passed)
    }
}

/// The offset, in milliseconds, of a `GMT[+-]hh[:mm[:ss]]` identifier (`TryParseCustomOffset`).
fn parse_custom_offset(id: &str) -> Option<i32> {
    const MAX_HOUR: i32 = 23;
    const MAX_MINUTE: i32 = 59;
    const MAX_SECOND: i32 = 59;

    let (prefix, offset) = id.as_bytes().split_at_checked(3)?;
    if !prefix.eq_ignore_ascii_case(b"GMT") {
        return None;
    }
    let (sign, offset) = match offset {
        [b'+', digits @ ..] => (1, digits),
        [b'-', digits @ ..] => (-1, digits),
        _ => return None,
    };

    let number = |digits: &[u8]| -> Option<i32> {
        let value = |value, digit: &u8| {
            digit
                .is_ascii_digit()
                .then(|| value * 10 + i32::from(digit - b'0'))
        };
        digits.iter().try_fold(0, value)
    };
    let mut parts = offset.split(|&byte| byte == b':');
    let first = parts.next()?;
    let (hour, minute, second) = match (parts.next(), parts.next(), parts.next()) {
        // the digits encode H, HH, Hmm, HHmm, Hmmss or HHmmss
        (None, ..) => {
            let value = match first.len() {
                1..=6 => number(first)?,
                _ => return None,
            };
            match first.len() {
                1 | 2 => (value, 0, 0),
                3 | 4 => (value / 100, value % 100, 0),
                _ => (value / 10_000, value / 100 % 100, value % 100),
            }
        }
        (Some(minute), second, None) => {
            let second = second.unwrap_or(b"00");
            if !matches!(first.len(), 1 | 2) || minute.len() != 2 || second.len() != 2 {
                return None;
            }
            (number(first)?, number(minute)?, number(second)?)
        }
        _ => return None,
    };
    if hour > MAX_HOUR || minute > MAX_MINUTE || second > MAX_SECOND {
        return None;
    }
    Some(sign * ((hour * 60 + minute) * 60 + second) * MILLIS_PER_SECOND as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i32 = MILLIS_PER_HOUR as i32;

    fn zone(id: &str) -> TimeZone {
        TimeZone::try_create(id).expect("a known zone")
    }

    #[test]
    fn custom_offsets() {
        assert_eq!(zone("GMT+5").offsets(0).total(), 5 * HOUR);
        assert_eq!(zone("gmt-0530").offsets(0).total(), -(5 * HOUR + HOUR / 2));
        assert_eq!(
            zone("GMT+05:30:15").offsets(0).total(),
            5 * HOUR + HOUR / 2 + 15_000
        );
        for id in [
            "GMT+24",
            "GMT+",
            "GMT+5:3",
            "GMT+1:00:00:00",
            "GMT+1234567",
            "Fnord/Bar",
            "",
        ] {
            assert!(TimeZone::try_create(id).is_none(), "{id}");
        }
    }

    #[test]
    fn transitions() {
        let offsets = |raw, dst| Offsets { raw, dst };
        let la = zone("America/Los_Angeles");
        let from_local = |millis| la.offsets_from_local(millis, LocalOption::Former, LocalOption::Latter);
        // 2021-07-01 00:00:00 UTC
        assert_eq!(la.offsets(1_625_097_600_000), offsets(-8 * HOUR, HOUR));
        // 2021-03-14 02:30 does not exist: the offsets before the transition apply
        assert_eq!(from_local(1_615_689_000_000), offsets(-8 * HOUR, 0));
        // 2021-11-07 01:30 occurs twice: the offsets after the transition apply
        assert_eq!(from_local(1_636_248_600_000), offsets(-8 * HOUR, 0));
        // the same local times in 2050, which the recurring rule covers
        assert_eq!(from_local(2_530_751_400_000), offsets(-8 * HOUR, 0));
        assert_eq!(from_local(2_551_311_000_000), offsets(-8 * HOUR, 0));
        assert_eq!(la.offsets(2_540_000_000_000), offsets(-8 * HOUR, HOUR));
        // before the first transition the local mean time applies
        assert_eq!(
            zone("Asia/Tokyo").offsets(-9_000_000_000_000_000),
            offsets(33_539_000, 0)
        );
    }

    #[test]
    fn identifiers() {
        let ids = TimeZone::available_ids();
        assert!(ids.is_sorted());
        assert!(!ids.contains(&"Etc/Unknown"));
        assert!(TimeZone::try_create("Etc/Unknown").is_some());
        let aliases: Vec<_> = TimeZone::equivalent_ids("Asia/Calcutta").collect();
        assert_eq!(aliases, ["Asia/Calcutta", "Asia/Kolkata", "IST"]);
    }
}
