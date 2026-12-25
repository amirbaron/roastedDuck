//! Per-worker Parquet prefetch decisions and reporting of the actual registered ranges.

use std::sync::Arc;

use roastedduck_common::{ByteString, Result};
use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
use roastedduck_storage::TableFilter;
use roastedduck_types::{LogicalType, Value};

use super::{ReaderScanState, column_chunk_bytes, group_compressed_size, group_offset, group_span};
use crate::file::ReadHead;
use crate::thrift::{ColumnMetaData, RowGroup};

/// Own the range and the file until I/O finishes, independently of the
/// decoder and its scan state. Only the owning job consumes these bytes.
#[derive(Debug)]
pub(crate) struct PendingRead {
    head: Arc<ReadHead>,
    file: Arc<crate::file::ParquetFile>,
}

impl PendingRead {
    pub(crate) fn size(&self) -> u64 {
        self.head.size
    }

    pub(crate) fn execute(self) -> Result<()> {
        self.head.bytes(&self.file).map(|_| ())
    }
}

const LOG_TYPE: &str = "ParquetPrefetch";

#[derive(Debug, Default, Clone)]
struct History {
    groups: u64,
    matched: u64,
    eliminated: Vec<bool>,
    model: Option<(f64, f64)>,
}

#[derive(Debug)]
pub(super) struct Metrics {
    pinned: Option<u64>,
    history: History,
    logger: Option<Arc<dyn ClientLogger>>,
    strategy: &'static str,
    had_match: bool,
    used: Vec<bool>,
    groups: Vec<Value>,
}

impl Metrics {
    pub fn new(filters: usize, pinned: Option<u64>) -> Self {
        let logger = roastedduck_function::file_system::opener()
            .and_then(|client| client.logger())
            .filter(|logger| logger.should_log(LogScope::Connection, LOG_TYPE, LogLevel::Debug));
        Self {
            pinned,
            history: History {
                eliminated: vec![false; filters],
                ..History::default()
            },
            logger,
            strategy: "none",
            had_match: false,
            used: vec![false; filters],
            groups: Vec::new(),
        }
    }

    pub fn filter_result(&mut self, index: usize, empty: bool) {
        self.used[index] = true;
        self.history.eliminated[index] |= empty;
    }

    pub fn matched(&mut self) {
        self.had_match = true;
    }

    /// Use the measured break-even read size, smoothing subsequent samples.
    pub fn gap(&mut self, estimate: Option<(f64, f64)>) -> u64 {
        if let Some(gap) = self.pinned {
            return gap;
        }
        if let Some((latency, bandwidth)) = estimate.filter(|(l, b)| *l > 0.0 && *b > 0.0) {
            self.history.model = Some(match self.history.model {
                None => (latency, bandwidth),
                Some((l, b)) => (l.midpoint(latency), b.midpoint(bandwidth)),
            });
        }
        self.history
            .model
            .map_or(1 << 14, |(l, b)| (l * b).clamp(4096.0, 33_554_432.0) as u64)
    }

    /// Match requested chunks to the heads registered in this phase. A
    /// skipped first data page need not contain the start of a head.
    fn record(&mut self, group: &RowGroup, requested: &[usize], heads: &[Arc<ReadHead>]) {
        if self.logger.is_none() || requested.is_empty() {
            return;
        }
        let mut buckets: Vec<(usize, Vec<(u64, ByteString)>)> = Vec::new();
        for &index in requested {
            let Some(meta) = group.columns.get(index).and_then(|c| c.meta_data.as_ref()) else {
                continue;
            };
            let (start, end) = span(meta);
            let Some((head, _)) = heads
                .iter()
                .enumerate()
                .filter(|(_, h)| h.location < end && h.end() > start)
                .min_by_key(|(_, h)| h.location)
            else {
                continue;
            };
            let field = (start, ByteString::join(&meta.path_in_schema, "."));
            if let Some((_, fields)) = buckets.iter_mut().find(|(id, _)| *id == head) {
                fields.push(field);
            } else {
                buckets.push((head, vec![field]));
            }
        }
        for (index, chunk) in group.columns.iter().enumerate() {
            if requested.contains(&index) {
                continue;
            }
            let Some(meta) = &chunk.meta_data else { continue };
            let (start, end) = span(meta);
            if let Some((_, fields)) = buckets.iter_mut().find(|(i, _)| {
                let h = &heads[*i];
                h.location <= start && end <= h.end()
            }) {
                let name = ByteString::join(&meta.path_in_schema, ".");
                fields.push((start, roastedduck_common::byte_format!("*{name}*")));
            }
        }
        for (_, mut fields) in buckets {
            fields.sort_by_key(|(start, _)| *start);
            let names = fields
                .into_iter()
                .map(|(_, name)| Value::bytes(LogicalType::VARCHAR, name.as_bytes()))
                .collect();
            self.groups.push(Value::list(LogicalType::VARCHAR, names));
        }
    }
}

fn span(meta: &ColumnMetaData) -> (u64, u64) {
    let start = meta
        .dictionary_page_offset
        .into_iter()
        .chain(meta.index_page_offset)
        .fold(meta.data_page_offset, i64::min) as u64;
    (start, start.saturating_add(meta.total_compressed_size as u64))
}

impl ReaderScanState {
    /// Continue the same worker's selectivity history when opening the
    /// next file. Group and page buffers always belong to just one file.
    pub(crate) fn inherit_prefetch(&mut self, mut previous: Self) {
        let mapping = self.order.inherit(&mut previous.order);
        self.metrics.history = previous.metrics.history;
        let old = std::mem::replace(
            &mut self.metrics.history.eliminated,
            vec![false; self.filters.len()],
        );
        if let Some(mapping) = mapping {
            for (index, eliminated) in mapping.into_iter().zip(old) {
                self.metrics.history.eliminated[index] = eliminated;
            }
        }
    }

    pub(super) fn finish_prefetch(&mut self) -> Result<()> {
        let Some(group) = self.file_row_group() else {
            return Ok(());
        };
        let metrics = &mut self.metrics;
        if metrics.used.contains(&true) {
            metrics.history.groups += 1;
            metrics.history.matched += u64::from(metrics.had_match);
            if let Some(logger) = &metrics.logger {
                let names = self.root.logical_type().struct_children().unwrap_or_default();
                let filters = self
                    .filters
                    .iter()
                    .zip(&metrics.used)
                    .filter(|(_, used)| **used)
                    .map(|((pos, _), _)| {
                        names.get(self.column_ids[*pos]).map_or_else(
                            || Value::varchar("file_row_number"),
                            |(name, _)| Value::bytes(LogicalType::VARCHAR, name.as_bytes()),
                        )
                    })
                    .collect();
                let message = Value::struct_value(vec![
                    (
                        "file_path".into(),
                        Value::bytes(LogicalType::VARCHAR, &self.context.file_name),
                    ),
                    ("row_group_id".into(), Value::bigint(group as i64)),
                    ("fully_filtered".into(), Value::boolean(!metrics.had_match)),
                    ("strategy".into(), Value::varchar(metrics.strategy)),
                    (
                        "prefetch_groups".into(),
                        Value::list(
                            LogicalType::list(LogicalType::VARCHAR),
                            std::mem::take(&mut metrics.groups),
                        ),
                    ),
                    (
                        "minimal_filters".into(),
                        Value::list(LogicalType::VARCHAR, filters),
                    ),
                    (
                        "accepted_column_gap".into(),
                        Value::ubigint(if metrics.strategy == "none" {
                            0
                        } else {
                            self.read_ahead.column_gap()
                        }),
                    ),
                ])
                .to_varchar_bytes()?;
                logger.write_log_bytes(
                    LogScope::Connection,
                    LOG_TYPE,
                    LogLevel::Debug,
                    message.as_bytes(),
                )?;
            }
        }
        metrics.used.fill(false);
        metrics.had_match = false;
        metrics.strategy = "none";
        metrics.groups.clear();
        self.read_ahead.clear();
        Ok(())
    }

    fn register_columns(&mut self, positions: &[usize], group: &RowGroup) -> Result<()> {
        let mut requested = Vec::new();
        for &position in positions {
            let reader = self.root.child_mut(self.column_ids[position])?;
            reader.register_prefetch(&mut self.read_ahead, &self.context.file, true)?;
            if self.metrics.logger.is_some() {
                reader.gather_column_chunks(&mut requested);
            }
        }
        let previous = self.read_ahead.heads().len();
        self.read_ahead.finalize_registration();
        let heads = self.read_ahead.heads();
        self.metrics
            .record(group, &requested, &heads[..heads.len() - previous]);
        Ok(())
    }

    /// A first group with a cheap filter can avoid reading the payload.
    /// Subsequent groups use the observed fraction with any surviving row.
    pub(super) fn plan_prefetch(&mut self, group: &RowGroup, to_scan: u64) -> Result<Vec<PendingRead>> {
        let span = group_span(group);
        if to_scan > span {
            if self.context.file.handle().on_disk_file()? {
                self.prefetch = false;
                return Ok(Vec::new());
            }
            return Err(roastedduck_common::Error::new_bytes(
                roastedduck_common::ErrorKind::Io,
                roastedduck_common::byte_format!(
                    "The parquet file '{}' seems to have incorrectly set page offsets. This interferes with DuckDB's prefetching optimization. DuckDB may still be able to scan this file by manually disabling the prefetching mechanism using: 'SET disable_parquet_prefetching=true'.",
                    self.context.file_name
                ).into_bytes(),
            ));
        }
        let pages = self.page_index.is_some();
        let almost_all = to_scan as f64 > 0.95 * span as f64;
        let history = &self.metrics.history;
        let eager = if self.filters.is_empty() {
            true
        } else if history.groups != 0 {
            history.matched as f64 > 0.9 * history.groups as f64
        } else if almost_all {
            let mut chunks = Vec::new();
            for (position, _) in &self.filters {
                self.root
                    .child_mut(self.column_ids[*position])?
                    .gather_column_chunks(&mut chunks);
            }
            let bytes = column_chunk_bytes(group, chunks);
            bytes == 0 || bytes as f64 > 0.05 * span as f64
        } else {
            true
        };
        let eager_count = if self.force_whole_group || (almost_all && eager && !pages) {
            self.metrics.strategy = "whole_group";
            if group_compressed_size(group) > 0 {
                self.read_ahead
                    .add_read_head(&self.context.file, group_offset(group), span, false)?;
                self.read_ahead.finalize_registration();
                if self.metrics.logger.is_some() {
                    self.metrics.record(
                        group,
                        &(0..group.columns.len()).collect::<Vec<_>>(),
                        self.read_ahead.heads(),
                    );
                }
            }
            self.read_ahead.heads().len()
        } else {
            let lazy = !eager
                && self.filters.iter().any(|(_, filter)| {
                    !matches!(
                        filter,
                        TableFilter::Optional(_) | TableFilter::SelectivityOptional(_)
                    )
                });
            self.metrics.strategy = match (lazy, pages) {
                (true, true) => "prefetch_filters_pages",
                (true, false) => "prefetch_filters",
                (false, true) => "column_wise_eager_pages",
                (false, false) => "column_wise_eager",
            };
            let mut scheduled = vec![false; self.column_ids.len()];
            if lazy {
                let mut phase = Vec::new();
                for i in 0..self.filters.len() {
                    if i > 0 && self.metrics.history.eliminated[self.order.filter.permutation[i - 1]] {
                        self.register_columns(&phase, group)?;
                        phase.clear();
                    }
                    let pos = self.filters[self.order.filter.permutation[i]].0;
                    phase.push(pos);
                    scheduled[pos] = true;
                }
                self.register_columns(&phase, group)?;
            }
            // Newly registered payload heads are prepended, so the filter
            // ranges stay at the end of the list even when they overlap.
            let filter_heads = self.read_ahead.heads().len();
            let rest = (0..self.column_ids.len())
                .filter(|&i| !scheduled[i])
                .collect::<Vec<_>>();
            self.register_columns(&rest, group)?;
            if lazy {
                filter_heads
            } else {
                self.read_ahead.heads().len()
            }
        };
        for &column in &self.column_ids {
            self.root.child_mut(column)?.attach_read_heads(&self.read_ahead);
        }
        let heads = self.read_ahead.heads();
        Ok(heads[heads.len() - eager_count..]
            .iter()
            .map(|head| PendingRead {
                head: Arc::clone(head),
                file: Arc::clone(&self.context.file),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::Metrics;

    #[test]
    fn gap_uses_measured_latency_and_bandwidth_unless_pinned() {
        let mut metrics = Metrics::new(0, None);
        assert_eq!(metrics.gap(None), 16384);
        assert_eq!(metrics.gap(Some((0.002, 10_000_000.0))), 20_000);
        assert_eq!(metrics.gap(Some((0.004, 20_000_000.0))), 45_000);
        assert_eq!(metrics.gap(Some((0.0, 0.0))), 45_000);
        assert_eq!(Metrics::new(0, None).gap(Some((0.001, 1.0))), 4096);
        assert_eq!(Metrics::new(0, None).gap(Some((1.0, 100_000_000.0))), 32 << 20);
        assert_eq!(Metrics::new(0, Some(0)).gap(Some((0.004, 20_000_000.0))), 0);
    }
}
