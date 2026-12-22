//! The Japanese calendar (`japanese.hpp`, `japanese.cpp`): the Gregorian calendar with the years
//! counted from the start of the era of the reigning emperor. Because the eras start part way
//! through a year, the first and the last year of an era are shorter than a whole year.

use std::sync::OnceLock;

use super::calendar::{Calendar, Limit, field as F, now};
use super::grego::{self, EPOCH_YEAR};
use super::gregorian;
use super::timezone::TimeZone;

/// The Gregorian date (year, month and day) that every era starts on, taken from the Unicode
/// calendar data, in ascending order.
const ERAS: [(i32, i32, i32); 237] = [
    (645, 6, 19),
    (650, 2, 15),
    (672, 1, 1),
    (686, 7, 20),
    (701, 3, 21),
    (704, 5, 10),
    (708, 1, 11),
    (715, 9, 2),
    (717, 11, 17),
    (724, 2, 4),
    (729, 8, 5),
    (749, 4, 14),
    (749, 7, 2),
    (757, 8, 18),
    (765, 1, 7),
    (767, 8, 16),
    (770, 10, 1),
    (781, 1, 1),
    (782, 8, 19),
    (806, 5, 18),
    (810, 9, 19),
    (824, 1, 5),
    (834, 1, 3),
    (848, 6, 13),
    (851, 4, 28),
    (854, 11, 30),
    (857, 2, 21),
    (859, 4, 15),
    (877, 4, 16),
    (885, 2, 21),
    (889, 4, 27),
    (898, 4, 26),
    (901, 7, 15),
    (923, 4, 11),
    (931, 4, 26),
    (938, 5, 22),
    (947, 4, 22),
    (957, 10, 27),
    (961, 2, 16),
    (964, 7, 10),
    (968, 8, 13),
    (970, 3, 25),
    (973, 12, 20),
    (976, 7, 13),
    (978, 11, 29),
    (983, 4, 15),
    (985, 4, 27),
    (987, 4, 5),
    (989, 8, 8),
    (990, 11, 7),
    (995, 2, 22),
    (999, 1, 13),
    (1004, 7, 20),
    (1012, 12, 25),
    (1017, 4, 23),
    (1021, 2, 2),
    (1024, 7, 13),
    (1028, 7, 25),
    (1037, 4, 21),
    (1040, 11, 10),
    (1044, 11, 24),
    (1046, 4, 14),
    (1053, 1, 11),
    (1058, 8, 29),
    (1065, 8, 2),
    (1069, 4, 13),
    (1074, 8, 23),
    (1077, 11, 17),
    (1081, 2, 10),
    (1084, 2, 7),
    (1087, 4, 7),
    (1094, 12, 15),
    (1096, 12, 17),
    (1097, 11, 21),
    (1099, 8, 28),
    (1104, 2, 10),
    (1106, 4, 9),
    (1108, 8, 3),
    (1110, 7, 13),
    (1113, 7, 13),
    (1118, 4, 3),
    (1120, 4, 10),
    (1124, 4, 3),
    (1126, 1, 22),
    (1131, 1, 29),
    (1132, 8, 11),
    (1135, 4, 27),
    (1141, 7, 10),
    (1142, 4, 28),
    (1144, 2, 23),
    (1145, 7, 22),
    (1151, 1, 26),
    (1154, 10, 28),
    (1156, 4, 27),
    (1159, 4, 20),
    (1160, 1, 10),
    (1161, 9, 4),
    (1163, 3, 29),
    (1165, 6, 5),
    (1166, 8, 27),
    (1169, 4, 8),
    (1171, 4, 21),
    (1175, 7, 28),
    (1177, 8, 4),
    (1181, 7, 14),
    (1182, 5, 27),
    (1184, 4, 16),
    (1185, 8, 14),
    (1190, 4, 11),
    (1199, 4, 27),
    (1201, 2, 13),
    (1204, 2, 20),
    (1206, 4, 27),
    (1207, 10, 25),
    (1211, 3, 9),
    (1213, 12, 6),
    (1219, 4, 12),
    (1222, 4, 13),
    (1224, 11, 20),
    (1225, 4, 20),
    (1227, 12, 10),
    (1229, 3, 5),
    (1232, 4, 2),
    (1233, 4, 15),
    (1234, 11, 5),
    (1235, 9, 19),
    (1238, 11, 23),
    (1239, 2, 7),
    (1240, 7, 16),
    (1243, 2, 26),
    (1247, 2, 28),
    (1249, 3, 18),
    (1256, 10, 5),
    (1257, 3, 14),
    (1259, 3, 26),
    (1260, 4, 13),
    (1261, 2, 20),
    (1264, 2, 28),
    (1275, 4, 25),
    (1278, 2, 29),
    (1288, 4, 28),
    (1293, 8, 5),
    (1299, 4, 25),
    (1302, 11, 21),
    (1303, 8, 5),
    (1306, 12, 14),
    (1308, 10, 9),
    (1311, 4, 28),
    (1312, 3, 20),
    (1317, 2, 3),
    (1319, 4, 28),
    (1321, 2, 23),
    (1324, 12, 9),
    (1326, 4, 26),
    (1329, 8, 29),
    (1331, 8, 9),
    (1334, 1, 29),
    (1336, 2, 29),
    (1340, 4, 28),
    (1346, 12, 8),
    (1370, 7, 24),
    (1372, 4, 1),
    (1375, 5, 27),
    (1379, 3, 22),
    (1381, 2, 10),
    (1384, 4, 28),
    (1387, 8, 22),
    (1387, 8, 23),
    (1389, 2, 9),
    (1390, 3, 26),
    (1394, 7, 5),
    (1428, 4, 27),
    (1429, 9, 5),
    (1441, 2, 17),
    (1444, 2, 5),
    (1449, 7, 28),
    (1452, 7, 25),
    (1455, 7, 25),
    (1457, 9, 28),
    (1460, 12, 21),
    (1466, 2, 28),
    (1467, 3, 3),
    (1469, 4, 28),
    (1487, 7, 29),
    (1489, 8, 21),
    (1492, 7, 19),
    (1501, 2, 29),
    (1504, 2, 30),
    (1521, 8, 23),
    (1528, 8, 20),
    (1532, 7, 29),
    (1555, 10, 23),
    (1558, 2, 28),
    (1570, 4, 23),
    (1573, 7, 28),
    (1592, 12, 8),
    (1596, 10, 27),
    (1615, 7, 13),
    (1624, 2, 30),
    (1644, 12, 16),
    (1648, 2, 15),
    (1652, 9, 18),
    (1655, 4, 13),
    (1658, 7, 23),
    (1661, 4, 25),
    (1673, 9, 21),
    (1681, 9, 29),
    (1684, 2, 21),
    (1688, 9, 30),
    (1704, 3, 13),
    (1711, 4, 25),
    (1716, 6, 22),
    (1736, 4, 28),
    (1741, 2, 27),
    (1744, 2, 21),
    (1748, 7, 12),
    (1751, 10, 27),
    (1764, 6, 2),
    (1772, 11, 16),
    (1781, 4, 2),
    (1789, 1, 25),
    (1801, 2, 5),
    (1804, 2, 11),
    (1818, 4, 22),
    (1830, 12, 10),
    (1844, 12, 2),
    (1848, 2, 28),
    (1854, 11, 27),
    (1860, 3, 18),
    (1861, 2, 19),
    (1864, 2, 20),
    (1865, 4, 7),
    (1868, 10, 23),
    (1912, 7, 30),
    (1926, 12, 25),
    (1989, 1, 8),
    (2019, 5, 1),
];

/// The Gregorian date that an era starts on, if there is such an era.
fn era_start(era: i32) -> Option<(i32, i32, i32)> {
    ERAS.get(usize::try_from(era).ok()?).copied()
}

/// The era that a Gregorian date falls in (`GetEra`).
fn era_of(date: (i32, i32, i32)) -> i32 {
    let started = ERAS.partition_point(|start| *start <= date);
    started.saturating_sub(1) as i32
}

/// The era that is in effect now, in the time zone of the host, which is what an unset era
/// defaults to (`GetCurrentEra`).
fn current_era() -> i32 {
    static CURRENT_ERA: OnceLock<i32> = OnceLock::new();
    *CURRENT_ERA.get_or_init(|| {
        let now = now();
        let offset = TimeZone::try_create_default().map_or(0, |zone| zone.offsets(now).total());
        grego::time_to_fields(now + i64::from(offset))
            .map_or(0, |(date, _)| era_of((date.year, date.month + 1, date.dom)))
    })
}

/// The era of the current fields (`InternalGetEra`).
fn internal_era(calendar: &Calendar) -> i32 {
    calendar.internal_get_or(F::ERA, current_era())
}

pub(super) fn compute_fields(calendar: &mut Calendar, julian_day: i32) {
    gregorian::compute_fields(calendar, julian_day);
    let eyear = calendar.internal_get(F::EXTENDED_YEAR);
    let era = era_of((
        eyear,
        calendar.internal_get(F::MONTH) + 1,
        calendar.internal_get(F::DATE),
    ));
    // the first year of an era is year one, not year zero
    calendar.internal_set(F::ERA, era);
    calendar.internal_set(F::YEAR, eyear - (ERAS[era as usize].0 - 1));
}

pub(super) fn extended_year(calendar: &mut Calendar) -> i32 {
    // the extended year is a Gregorian year, defaulting to the start of the epoch
    if calendar.newer_field(F::EXTENDED_YEAR, F::YEAR) == F::EXTENDED_YEAR
        && calendar.newer_field(F::EXTENDED_YEAR, F::ERA) == F::EXTENDED_YEAR
    {
        return calendar.internal_get_or(F::EXTENDED_YEAR, EPOCH_YEAR);
    }
    let year = era_start(internal_era(calendar))
        .and_then(|(start, ..)| calendar.internal_get_or(F::YEAR, 1).checked_add(start - 1));
    calendar.or_fail(year)
}

pub(super) fn limit(field: usize, limit: Limit) -> i32 {
    match (field, limit) {
        (F::ERA, Limit::Minimum | Limit::GreatestMinimum) => 0,
        (F::ERA, Limit::LeastMaximum | Limit::Maximum) => ERAS.len() as i32 - 1,
        (F::YEAR, Limit::Maximum) => {
            gregorian::LIMITS[F::YEAR][Limit::Maximum as usize] - ERAS[current_era() as usize].0
        }
        (F::YEAR, _) => 1,
        _ => gregorian::LIMITS[field][limit as usize],
    }
}

/// In the first year of an era the year starts at the era rather than in January.
pub(super) fn default_month_in_year(calendar: &Calendar, eyear: i32) -> i32 {
    match era_start(internal_era(calendar)) {
        Some((year, month, _)) if eyear == year => month - 1,
        _ => 0,
    }
}

pub(super) fn default_day_in_month(calendar: &Calendar, eyear: i32, month: i32) -> i32 {
    match era_start(internal_era(calendar)) {
        Some((year, first_month, day)) if (eyear, month) == (year, first_month - 1) => day,
        _ => 1,
    }
}

/// The last year of the era of the current date (`GetActualMaximum`).
pub(super) fn actual_maximum_year(calendar: &mut Calendar) -> i32 {
    let era = calendar.get(F::ERA);
    if calendar.has_failed() {
        return 0;
    }
    let Some((next_year, next_month, next_day)) = era_start(era + 1) else {
        // the last era has no end
        return limit(F::YEAR, Limit::Maximum);
    };
    // an era that starts on the first of January ends the previous one the year before
    let ends_with_year = (next_month, next_day) == (1, 1);
    next_year - ERAS[era as usize].0 + 1 - i32::from(ends_with_year)
}
