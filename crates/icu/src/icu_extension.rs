//! DuckDB's `icu_extension.cpp`: the `TimeZone` and `Calendar` settings and
//! `icu_calendar_names()`.

use std::sync::Arc;

use roastedduck_common::string_util::{candidates_message, top_n_jaro_winkler};
use roastedduck_common::{Error, Result};
use roastedduck_function::{ExtensionOption, TableFunction, TableFunctionBindOutput, TableFunctionSet};
use roastedduck_types::{LogicalType, Value, Vector};

use crate::datetime::{System, TimeZone};
use crate::icu_helpers;

/// `SetICUTimeZone`: the value must name a time zone, and is replaced by its normalised
/// spelling.
fn set_icu_time_zone(parameter: &mut Value) -> Result<()> {
    if parameter.is_null() {
        return Err(Error::invalid_input("TimeZone setting cannot be NULL"));
    }
    let mut tz_str = parameter.to_varchar()?;
    icu_helpers::get_time_zone(&mut tz_str)?;
    *parameter = Value::varchar(tz_str);
    Ok(())
}

/// `SetICUCalendar`: the value must name a calendar (case-insensitively, then replaced by
/// the calendar's own spelling).
fn set_icu_calendar(parameter: &mut Value) -> Result<()> {
    if parameter.is_null() {
        return Err(Error::invalid_input("Calendar setting cannot be NULL"));
    }
    let name = parameter.to_varchar()?;
    // Try to be friendlier: look for a case insensitive match, and if we don't find one,
    // make a suggestion.
    let names = System::ALL.map(System::name);
    if let Some(calendar) = names.iter().find(|calendar| calendar.eq_ignore_ascii_case(&name)) {
        *parameter = Value::varchar(*calendar);
        return Ok(());
    }
    let candidates = names.map(str::to_owned);
    let candidate_str = candidates_message(&top_n_jaro_winkler(&candidates, &name), "Candidate calendars");
    Err(Error::not_implemented(format!(
        "Unknown Calendar '{name}'!\n{candidate_str}"
    )))
}

/// The `TimeZone` and `Calendar` options (`config.AddExtensionOption` in `LoadInternal`).
/// The default time zone is the host's, if it is known (else UTC).
pub(crate) fn extension_options() -> Vec<ExtensionOption> {
    let tz_string =
        TimeZone::try_create_default().map_or_else(|| "UTC".to_owned(), |zone| zone.id().to_owned());
    vec![
        ExtensionOption {
            name: "TimeZone".to_owned(),
            description: "The current time zone".to_owned(),
            input_type: LogicalType::VARCHAR,
            default_value: Value::varchar(tz_string),
            set_function: Some(Arc::new(set_icu_time_zone)),
            global_by_default: false,
        },
        ExtensionOption {
            name: "Calendar".to_owned(),
            description: "The current calendar".to_owned(),
            input_type: LogicalType::VARCHAR,
            default_value: Value::varchar("gregorian"),
            set_function: Some(Arc::new(set_icu_calendar)),
            global_by_default: false,
        },
    ]
}

/// `icu_calendar_names()` (`ICUCalendarFunction`).
pub(crate) fn icu_calendar_names() -> TableFunctionSet {
    let function = TableFunction::new("icu_calendar_names", vec![])
        .with_bind(|_| {
            Ok(TableFunctionBindOutput {
                return_types: vec![LogicalType::VARCHAR],
                names: vec!["name".to_owned().into()],
                bind_data: None,
            })
        })
        .with_scan(|_, _, state, output| {
            let systems: &[System] = if state.position == 0 { &System::ALL } else { &[] };
            state.position = 1;
            let mut vector = Vector::flat(LogicalType::VARCHAR, systems.len());
            for (row, system) in systems.iter().enumerate() {
                vector.set_value(row, &Value::varchar(system.name()))?;
            }
            output.set_columns(vec![vector], systems.len());
            Ok(!systems.is_empty())
        });
    let mut set = TableFunctionSet::new("icu_calendar_names");
    set.add(function);
    set
}
