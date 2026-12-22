//! Port of `extension/icu/datetime`: the calendar systems and time zones the extension
//! computes with. DuckDB 2.0 implements them itself instead of vendoring ICU, following
//! ICU's rules.
//!
//! [`Calendar`] combines a calendar system with a [`TimeZone`]. The machinery the systems
//! share is in `calendar`; the module of a system holds what is particular to it.

mod astronomy;
mod calendar;
mod chinese;
mod coptic;
mod grego;
mod gregorian;
mod hebrew;
mod islamic;
mod japanese;
mod persian;
mod timezone;
mod tz_data;

pub use calendar::{Calendar, MONDAY, SUNDAY, System, field};
pub use timezone::TimeZone;
