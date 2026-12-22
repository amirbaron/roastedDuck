//! Parts of dates, and what is between two of them.
use roastedduck_ast::ParsedExpression;
use roastedduck_types::LogicalTypeId as L;

use super::types::{cast_sql, double, is_timestamp};
use super::{Writer, Written, unsupported};

/// A part of a date, whose names are singular or plural here (`PostgresNormalizeDatePart`).
pub(super) fn date_part(name: &str) -> Option<&'static str> {
    Some(match &*name.to_ascii_lowercase() {
        "year" | "years" => "year",
        "month" | "months" => "month",
        "day" | "days" | "dayofmonth" => "day",
        "hour" | "hours" => "hour",
        "minute" | "minutes" => "minute",
        "second" | "seconds" => "second",
        "millisecond" | "milliseconds" => "millisecond",
        "microsecond" | "microseconds" => "microsecond",
        "quarter" | "quarters" => "quarter",
        "week" | "weeks" | "weekofyear" => "week",
        "dow" | "dayofweek" => "dow",
        "isodow" => "isodow",
        "doy" | "dayofyear" => "doy",
        "isoyear" => "isoyear",
        "decade" | "decades" => "decade",
        "century" | "centuries" => "century",
        "millennium" | "millennia" | "millenniums" => "millennium",
        "epoch" => "epoch",
        "julian" => "julian",
        _ => return None,
    })
}

/// The part that the function `name` is for.
pub(super) fn part_function(name: &str) -> Option<&'static str> {
    // The other names of parts are no functions.
    let is_function = matches!(
        name,
        "year"
            | "month"
            | "day"
            | "dayofmonth"
            | "hour"
            | "minute"
            | "second"
            | "millisecond"
            | "microsecond"
            | "quarter"
            | "dayofweek"
            | "isodow"
            | "dayofyear"
            | "week"
            | "weekofyear"
            | "isoyear"
            | "decade"
            | "century"
            | "millennium"
            | "epoch"
    );
    if is_function { date_part(name) } else { None }
}

fn extract(field: &str, sql: &str) -> String {
    format!("EXTRACT({field} FROM {sql})")
}

/// A year. The one before 1 is 0 here, and -1 there.
fn extract_year(field: &str, sql: &str) -> String {
    let year = extract(field, sql);
    format!("(CASE WHEN {year} < 0 THEN {year} + 1 ELSE {year} END)")
}

fn whole_year(field: &str, sql: &str) -> String {
    cast_sql(&extract_year(field, sql), "BIGINT")
}

/// Infinite dates have no parts here.
fn if_finite(sql: &[&str], value: &str) -> String {
    let conditions: Vec<_> = sql.iter().map(|sql| format!("isfinite({sql})")).collect();
    format!("(CASE WHEN {} THEN {value} END)", conditions.join(" AND "))
}

impl<'q> Writer<'q> {
    pub(super) fn part_of_date(&mut self, part: &str, argument: &'q ParsedExpression) -> Written {
        let ty = self.known_type(argument)?;
        let sql = self.expression(argument)?;
        let is_time = matches!(
            part,
            "hour" | "minute" | "second" | "millisecond" | "microsecond" | "epoch"
        );
        let is_supported = match ty.id() {
            L::Time => is_time,
            L::Interval => is_time || matches!(part, "year" | "month" | "day"),
            _ => is_timestamp(&ty),
        };
        if !is_supported {
            return unsupported("unsupported date part");
        }
        let field = part.to_ascii_uppercase();
        if part == "julian" {
            return Ok(double(&extract(&field, &sql)));
        }
        if part == "epoch" {
            let value = double(&extract(&field, &sql));
            return Ok(if is_timestamp(&ty) {
                if_finite(&[&sql], &value)
            } else {
                value
            });
        }
        let value = match part {
            // A DATE does not have these there.
            "hour" | "minute" | "second" | "millisecond" | "microsecond" if ty.id() == L::Date => "0".into(),
            // The server has the fraction of the second in these.
            "second" => format!("trunc({})", extract(&field, &sql)),
            "millisecond" => format!("trunc({})", extract("MILLISECONDS", &sql)),
            "microsecond" => extract("MICROSECONDS", &sql),
            "year" | "isoyear" if ty.id() != L::Interval => extract_year(&field, &sql),
            // The server rounds down.
            "decade" => format!("trunc({} / 10)", extract_year("YEAR", &sql)),
            _ => extract(&field, &sql),
        };
        let value = cast_sql(&value, "BIGINT");
        Ok(if is_timestamp(&ty) {
            if_finite(&[&sql], &value)
        } else {
            value
        })
    }

    /// How many boundaries of a unit are between two dates.
    pub(super) fn date_diff(
        &mut self,
        part: &str,
        start: &'q ParsedExpression,
        end: &'q ParsedExpression,
    ) -> Written {
        // The calendar of the time zone counts for a TIMESTAMP WITH TIME ZONE.
        self.require("date_diff", &[start, end], |ty| {
            matches!(ty.id(), L::Date | L::Timestamp)
        })?;
        let start = &self.expression(start)?;
        let end = &self.expression(end)?;
        let year = |sql: &str| whole_year("YEAR", sql);
        let months = |sql: &str| {
            let month = cast_sql(&extract("MONTH", sql), "BIGINT");
            format!("({} * 12 + {month} - 1)", year(sql))
        };
        let days = format!("(CAST({end} AS DATE) - CAST({start} AS DATE))");
        let divided = |divisor: &str| format!("({} / {divisor} - {} / {divisor})", year(end), year(start));
        let seconds = |units: &str| {
            format!(
                "CAST(floor({} * {units}) - floor({} * {units}) AS BIGINT)",
                extract("EPOCH", end),
                extract("EPOCH", start)
            )
        };
        let value = match part {
            "year" => format!("({} - {})", year(end), year(start)),
            "isoyear" => format!(
                "({} - {})",
                whole_year("ISOYEAR", end),
                whole_year("ISOYEAR", start)
            ),
            "decade" => divided("10"),
            "century" => divided("100"),
            "millennium" => divided("1000"),
            "month" => format!("({} - {})", months(end), months(start)),
            "quarter" => format!("({} / 3 - {} / 3)", months(end), months(start)),
            "day" => cast_sql(&days, "BIGINT"),
            // These are seven days each, wherever they begin.
            "week" => cast_sql(&format!("{days} / 7"), "BIGINT"),
            "hour" => seconds("1 / 3600.0"),
            "minute" => seconds("1 / 60.0"),
            "second" => seconds("1"),
            "millisecond" => seconds("1000"),
            "microsecond" => seconds("1000000"),
            _ => return unsupported("unsupported date_diff part"),
        };
        Ok(if_finite(&[start, end], &value))
    }

    pub(super) fn date_trunc(&mut self, part: &str, argument: &'q ParsedExpression) -> Written {
        let part = match part {
            "millisecond" => "milliseconds",
            "microsecond" => "microseconds",
            "second" | "minute" | "hour" | "day" | "week" | "month" | "quarter" | "year" | "decade"
            | "century" | "millennium" => part,
            _ => return unsupported("unsupported date_trunc"),
        };
        let ty = self.known_type(argument)?;
        if !is_timestamp(&ty) {
            return unsupported("unsupported date_trunc");
        }
        let mut sql = self.expression(argument)?;
        if ty.id() == L::Date {
            // The server would take it for a TIMESTAMP WITH TIME ZONE.
            sql = cast_sql(&sql, "TIMESTAMP");
        }
        let years = match part {
            "decade" => 10,
            "century" => 100,
            "millennium" => 1000,
            _ => return Ok(format!("date_trunc('{part}', {sql})")),
        };
        // These begin with a year that can be divided here, and with the one after it there.
        let rest = format!("{} % {years}", cast_sql(&extract_year("YEAR", &sql), "INTEGER"));
        Ok(format!(
            "(CASE WHEN isfinite({sql}) THEN date_trunc('year', {sql}) - make_interval(years => {rest}) ELSE {sql} END)"
        ))
    }

    pub(super) fn last_day(&mut self, argument: &'q ParsedExpression) -> Written {
        self.require("last_day", &[argument], |ty| {
            matches!(ty.id(), L::Date | L::Timestamp)
        })?;
        let sql = self.expression(argument)?;
        let last = format!(
            "CAST(date_trunc('month', CAST({sql} AS TIMESTAMP)) + INTERVAL '1 month' - INTERVAL '1 day' AS DATE)"
        );
        Ok(if_finite(&[&sql], &last))
    }

    pub(super) fn make_date(&mut self, arguments: &[&'q ParsedExpression]) -> Written {
        let &[year, month, day] = arguments else {
            return unsupported("unsupported make_date");
        };
        let year = self.integer_argument("make_date", year)?;
        let month = self.integer_argument("make_date", month)?;
        let day = self.integer_argument("make_date", day)?;
        // The year before 1 is 0 here, and -1 there.
        Ok(format!(
            "make_date((CASE WHEN {year} <= 0 THEN {year} - 1 ELSE {year} END), {month}, {day})"
        ))
    }

    pub(super) fn epoch_ms(&mut self, argument: &'q ParsedExpression) -> Written {
        self.require("epoch_ms", &[argument], is_timestamp)?;
        let sql = self.expression(argument)?;
        // Half a millisecond is rounded away from 1970.
        let value = format!("CAST(round({} * 1000) AS BIGINT)", extract("EPOCH", &sql));
        Ok(if_finite(&[&sql], &value))
    }
}
