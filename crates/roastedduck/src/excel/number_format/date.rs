//! Dates of serial numbers (`Calendar::setDateTime`), which count from 1899-12-30.

/// The days from 0001-01-01, which is day 1, to 1899-12-30.
const EPOCH: i64 = 693_594;
/// Later dates become 9999-12-31, though this day is in the year 9957.
const MAX_DAYS: i64 = 3_636_532;

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
/// The names of `day_number % 7`.
const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

const fn days_in_month(year: i64, month: usize) -> i64 {
    match month {
        2 if is_leap_year(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

const fn day_number(year: i64, month: usize, day: i64) -> i64 {
    let past = year - 1;
    let mut days = past * 365 + past / 4 - past / 100 + past / 400 + day;
    let mut earlier = 1;
    while earlier < month {
        days += days_in_month(year, earlier);
        earlier += 1;
    }
    days
}

/// 0 is Monday. The day numbers of the year 0 are negative, and wrap around in DuckDB.
const fn weekday(day_number: i64) -> i64 {
    ((day_number - 1) as u64 % 7) as i64
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Date {
    pub(super) year: i64,
    pub(super) month: usize,
    pub(super) day: i64,
}

impl Date {
    #[allow(clippy::float_cmp, reason = "tells whole numbers apart")]
    pub(super) fn from_serial(serial: f64) -> Self {
        let whole = serial.trunc();
        let hundredths = if whole == serial {
            0
        } else {
            ((serial - whole) * 86_400_000.0) as i64 / 10
        };
        let date = Self::from_day_number(EPOCH.wrapping_add(whole as i64));
        let days = day_number(date.year, date.month, date.day);
        if hundredths < 0 && days > 1 {
            Self::from_day_number(days - 1)
        } else {
            date
        }
    }

    fn from_day_number(days: i64) -> Self {
        if days > MAX_DAYS {
            return Self {
                year: 9999,
                month: 12,
                day: 31,
            };
        }
        if days <= 0 {
            return Self {
                year: 0,
                month: 1,
                day: 1,
            };
        }
        let mut year = (days * 400 / 146_097).max(1);
        while day_number(year + 1, 1, 1) <= days {
            year += 1;
        }
        let mut day = days - day_number(year, 1, 1) + 1;
        let mut month = 1;
        while day > days_in_month(year, month) {
            day -= days_in_month(year, month);
            month += 1;
        }
        Self { year, month, day }
    }

    pub(super) const fn month_name(self) -> &'static str {
        MONTHS[self.month - 1]
    }

    pub(super) const fn quarter(self) -> usize {
        (self.month - 1) / 3 + 1
    }

    pub(super) const fn weekday_name(self) -> &'static str {
        let weekday = weekday(day_number(self.year, self.month, self.day));
        WEEKDAYS[(weekday as usize + 1) % 7]
    }

    /// Weeks start on Monday, and the first one has at least four days of the year.
    pub(super) const fn week(self) -> i64 {
        let days = day_number(self.year, self.month, self.day);
        let new_year = day_number(self.year, 1, 1);
        let first = weekday(new_year);
        let mut week = match first {
            0..=3 => 1,
            4 => 53,
            5 if is_leap_year(self.year - 1) => 53,
            _ => 52,
        };
        let elapsed = days - new_year + first;
        if week == 1 || elapsed > 6 {
            week = if week == 1 { 1 + elapsed / 7 } else { elapsed / 7 };
            // The last days of December can belong to the next year's first week.
            if week == 53 {
                let sunday = days + 6 - weekday(days);
                if sunday >= day_number(self.year + 1, 1, 4) {
                    week = 1;
                }
            }
        }
        week
    }
}
