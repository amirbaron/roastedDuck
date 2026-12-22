//! The times in answers of AWS: ISO 8601 in documents, the HTTP date in headers.

use std::time::{SystemTime, UNIX_EPOCH};

use aws_smithy_types::DateTime;
use aws_smithy_types::date_time::Format;

/// A point in time of a document, in whole seconds since the epoch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Timestamp(pub i64);

impl Timestamp {
    /// A text that is no time is the epoch, as in the SDK.
    pub(super) fn parse(text: &str) -> Self {
        Self(DateTime::from_str(text.trim(), Format::DateTimeWithOffset).map_or(0, |time| time.secs()))
    }
}

impl std::fmt::Display for Timestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match DateTime::from_secs(self.0).fmt(Format::DateTime) {
            Ok(text) => f.write_str(&text),
            Err(_) => f.write_str("1970-01-01T00:00:00Z"),
        }
    }
}

pub(super) fn parse_http_date(text: &str) -> Option<i64> {
    DateTime::from_str(text, Format::HttpDate)
        .ok()
        .map(|time| time.secs())
}

pub fn seconds_since_epoch(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or_default()
}
