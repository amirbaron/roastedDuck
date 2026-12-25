//! Adaptive evaluation order keyed by the multi-file scan's filter columns.
//! Reader positions can change when a file lacks a column or stores it elsewhere.

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
use roastedduck_storage::TableFilter;
use roastedduck_storage::table::AdaptiveFilter;
use roastedduck_storage::table::adaptive_filter::ReorderDecision;
use roastedduck_types::{LogicalType, Value};

const LOG: &str = "AdaptiveFilter";

#[derive(Debug)]
pub(crate) struct Order {
    pub(crate) filter: AdaptiveFilter,
    pub(crate) identities: Vec<usize>,
    initialized: bool,
    logger: Option<Arc<dyn ClientLogger>>,
}

impl Order {
    pub(crate) fn new(filters: &[(usize, TableFilter)]) -> Self {
        let logger = roastedduck_function::file_system::opener()
            .and_then(|client| client.logger())
            .filter(|logger| logger.should_log(LogScope::Connection, LOG, LogLevel::Debug));
        Self {
            filter: AdaptiveFilter::new(filters.iter().map(|(_, filter)| filter)),
            identities: filters.iter().map(|(position, _)| *position).collect(),
            initialized: false,
            logger,
        }
    }

    /// Retain the partially measured trial as well as the permutation. The
    /// returned mapping also transfers per-filter prefetch observations.
    pub(super) fn inherit(&mut self, previous: &mut Self) -> Option<Vec<usize>> {
        if !previous.initialized || previous.identities.len() != self.identities.len() {
            return None;
        }
        let positions = remap(&previous.identities, &self.identities)?;
        std::mem::swap(&mut self.filter, &mut previous.filter);
        for index in &mut self.filter.permutation {
            *index = positions[*index];
        }
        self.initialized = true;
        Some(positions)
    }

    pub(crate) fn start(&mut self, path: &[u8]) -> Result<()> {
        let source = if self.initialized { "SEEDED" } else { "INITIAL" };
        self.initialized = true;
        if self.logger.is_none() || self.identities.is_empty() {
            return Ok(());
        }
        let columns: Vec<_> = self
            .filter
            .permutation
            .iter()
            .map(|&i| self.identities[i])
            .collect();
        self.log(
            path,
            "INIT",
            vec![("source", source.to_owned()), ("columns", format!("{columns:?}"))],
        )
    }

    pub(super) fn record(&self, path: &[u8], decision: ReorderDecision) -> Result<()> {
        if self.logger.is_none() {
            return Ok(());
        }
        let action = if decision.kept { "kept" } else { "reverted" };
        self.log(
            path,
            "REORDER",
            vec![
                ("action", action.to_owned()),
                ("swap_idx", decision.swap_index.to_string()),
                ("prev_mean_us", format!("{:.3}", decision.previous_mean * 1e6)),
                ("trial_mean_us", format!("{:.3}", decision.trial_mean * 1e6)),
            ],
        )
    }

    fn log(&self, path: &[u8], event: &str, info: Vec<(&str, String)>) -> Result<()> {
        let Some(logger) = &self.logger else { return Ok(()) };
        let fields = info
            .into_iter()
            .map(|(key, value)| (Value::varchar(key), Value::varchar(&value)))
            .collect();
        let message = Value::struct_value(vec![
            ("event".into(), Value::varchar(event)),
            ("file_path".into(), Value::bytes(LogicalType::VARCHAR, path)),
            (
                "permutation".into(),
                Value::varchar(format!("{:?}", self.filter.permutation)),
            ),
            (
                "info".into(),
                Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, fields),
            ),
        ])
        .to_varchar_bytes()?;
        logger.write_log_bytes(LogScope::Connection, LOG, LogLevel::Debug, message.as_bytes())
    }
}

/// Translate each old slot to one unique new slot. A missing or duplicate
/// identity invalidates the whole trial, even if the filter counts match.
fn remap(old: &[usize], new: &[usize]) -> Option<Vec<usize>> {
    if old.len() != new.len() {
        return None;
    }
    let mut positions = std::collections::HashMap::with_capacity(new.len());
    for (index, &column) in new.iter().enumerate() {
        positions.insert(column, index);
    }
    old.iter().map(|column| positions.remove(column)).collect()
}

#[cfg(test)]
mod tests {
    use super::remap;

    #[test]
    fn reorder_only_matching_identities() {
        assert_eq!(remap(&[2, 7, 3], &[3, 2, 7]), Some(vec![1, 2, 0]));
        assert_eq!(remap(&[2, 7, 3], &[3, 2, 8]), None);
        assert_eq!(remap(&[2, 7, 3], &[3, 2]), None);
        assert_eq!(remap(&[2, 7, 7], &[7, 2, 7]), None);
    }
}
