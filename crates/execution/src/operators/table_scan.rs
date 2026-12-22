use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_common::{Error, Result};
use roastedduck_function::{FunctionData, ScanMetrics, TableFunction, TablePartitionInfo, TableScanState};
use roastedduck_storage::table_filter::{DynamicTableFilterSet, TableFilter};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::operator::{
    ErasedSource, OperatorPartitionData, OperatorPartitionInfo, OrderPreservationType, PhysicalOperator,
    PhysicalRef, SinkState,
};
use crate::{ExecutionContext, Source, SourceResult};

/// Scans a table function (DuckDB's `PhysicalTableScan`): the function produces all of
/// its columns, of which `column_ids` are output.
pub struct PhysicalTableScan {
    types: Vec<LogicalType>,
    function: TableFunction,
    bind_data: Option<Arc<dyn FunctionData>>,
    column_ids: Vec<u64>,
    /// The scanned columns with the fields read of nested ones (DuckDB's
    /// `column_indexes`).
    column_indexes: Vec<roastedduck_types::ColumnIndex>,
    /// The positions in `column_ids` that are output; empty for all of them (columns
    /// read only for pushed-down filters are not output).
    projection: Vec<usize>,
    /// The filters the function applies (shown by `EXPLAIN`).
    filters: Option<roastedduck_storage::TableFilterSet>,
    /// Join filters populated before this source opens (keyed by scan position).
    dynamic_filters: Option<Arc<DynamicTableFilterSet>>,
    /// What `EXPLAIN` shows about the scan.
    explain: super::ScanExplainInfo,
}

impl std::fmt::Debug for PhysicalTableScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhysicalTableScan")
            .field("function", &self.function.name)
            .field("column_ids", &self.column_ids)
            .finish_non_exhaustive()
    }
}

impl PhysicalTableScan {
    pub fn new(
        types: Vec<LogicalType>,
        function: TableFunction,
        bind_data: Option<Arc<dyn FunctionData>>,
        column_ids: Vec<u64>,
    ) -> Self {
        Self {
            types,
            function,
            bind_data,
            column_indexes: column_ids
                .iter()
                .map(|&id| roastedduck_types::ColumnIndex::new(id))
                .collect(),
            column_ids,
            projection: Vec::new(),
            filters: None,
            dynamic_filters: None,
            explain: super::ScanExplainInfo::default(),
        }
    }

    /// How the function partitions its data on the output columns `partition_columns`
    /// (the table scan part of DuckDB's `CanUsePartitionedAggregate`). With projection
    /// pushdown, the columns become positions in the column ids, which is how the scan
    /// reports their values; `None` when one is not scanned.
    pub fn partition_info(&self, partition_columns: &mut [u64]) -> Option<TablePartitionInfo> {
        let get_partition_info = self.function.get_partition_info.as_ref()?;
        // Non-pushdown scans output every base column in order.
        let base_columns = if self.function.projection_pushdown {
            if !self.projection.is_empty() {
                for column in partition_columns.iter_mut() {
                    *column = *self.projection.get(*column as usize)? as u64;
                }
            }
            partition_columns
                .iter()
                .map(|&column| self.column_ids.get(column as usize).copied())
                .collect::<Option<Vec<_>>>()?
        } else {
            partition_columns.to_vec()
        };
        Some(get_partition_info(self.bind_data.as_deref(), &base_columns))
    }

    /// The scanned columns with the fields read of nested ones.
    #[must_use]
    pub fn with_column_indexes(mut self, column_indexes: Vec<roastedduck_types::ColumnIndex>) -> Self {
        self.column_indexes = column_indexes;
        self
    }

    /// Outputs only the columns at `projection` (positions in the column ids).
    #[must_use]
    pub fn with_projection(mut self, projection: Vec<usize>) -> Self {
        self.projection = projection;
        self
    }

    /// Records the filters pushed into the function.
    #[must_use]
    pub fn with_filters(mut self, filters: Option<roastedduck_storage::TableFilterSet>) -> Self {
        self.filters = filters;
        self
    }

    /// Shares run-time join filters with this function scan.
    #[must_use]
    pub fn with_dynamic_filters(mut self, filters: Option<Arc<DynamicTableFilterSet>>) -> Self {
        self.dynamic_filters = filters;
        self
    }

    /// Sets what `EXPLAIN` shows about the scan.
    #[must_use]
    pub fn with_explain_info(mut self, explain: super::ScanExplainInfo) -> Self {
        self.explain = explain;
        self
    }
}

impl PhysicalOperator for PhysicalTableScan {
    fn dynamic_filters(&self) -> Option<&DynamicTableFilterSet> {
        self.dynamic_filters.as_deref()
    }
    fn name(&self) -> &'static str {
        "TABLE_SCAN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &[]
    }
    fn preallocate_output(&self) -> bool {
        false
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn parallel_source(&self) -> bool {
        self.function.parallel_scan.is_some()
    }
    fn source_order(&self) -> OrderPreservationType {
        let unordered = self
            .function
            .is_unordered
            .is_some_and(|is_unordered| is_unordered(self.bind_data.as_deref()));
        if unordered {
            OrderPreservationType::NoOrder
        } else {
            OrderPreservationType::InsertionOrder
        }
    }
    fn supports_partitioning(&self, partition_info: &OperatorPartitionInfo) -> bool {
        self.function.parallel_scan.as_ref().is_some_and(|parallel| {
            !partition_info.requires_partition_columns() || parallel.partition_data.is_some()
        })
    }
    fn table_filters(&self) -> Option<&roastedduck_storage::TableFilterSet> {
        self.filters.as_ref().filter(|filters| !filters.is_empty())
    }

    fn explain_name(&self) -> String {
        self.function.name.to_ascii_uppercase()
    }
    fn profiler_name(&self) -> String {
        "TABLE_SCAN".to_owned()
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        if let Some(explain) = &self.function.static_explain {
            for (key, value) in explain(self.bind_data.as_deref()) {
                result.insert(key, value);
            }
        } else {
            result.insert("Function".to_owned(), self.function.name.to_ascii_uppercase());
        }
        if self.function.projection_pushdown {
            // Virtual columns are not listed (`column_id >= names.size()`).
            let name = |index: usize| {
                (!self.explain.virtual_columns.contains(&index))
                    .then(|| self.explain.projection_name(index))
                    .flatten()
            };
            let names: Vec<&[u8]> = if !self.function.filter_prune {
                (0..self.explain.column_names.len()).filter_map(name).collect()
            } else {
                self.projection.iter().filter_map(|&index| name(index)).collect()
            };
            result.insert(
                "Projections".to_owned(),
                roastedduck_common::ByteString::join(&names, b"\n"),
            );
        }
        if self.function.filter_pushdown {
            if let Some(filters) = &self.filters {
                result.insert("Filters".to_owned(), self.explain.filter_info(filters));
            }
        }
        for (key, value) in &self.explain.file_filters {
            result.insert(key.clone(), value.clone());
        }
        crate::operator::set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

/// The scan's cursor (one thread produces at a time), or the shared state of a parallel
/// scan.
#[derive(Default)]
pub struct TableScanGlobal {
    /// Per-execution bind data containing the final static and dynamic filters.
    bind_data: Option<Arc<dyn FunctionData>>,
    state: Mutex<(TableScanState, bool)>,
    parallel: Option<roastedduck_function::ParallelScanGlobal>,
}

impl std::fmt::Debug for TableScanGlobal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TableScanGlobal")
            .field("parallel", &self.parallel.is_some())
            .finish_non_exhaustive()
    }
}

impl PhysicalTableScan {
    /// The bind data without the files whose path determines a column value `filters`
    /// reject, `None` if all of them stay (DuckDB's `MultiFileList::DynamicFilterPushdown`):
    /// a join on a partition column only opens the partitions its other side has.
    fn prune_files(
        &self,
        bind_data: &dyn FunctionData,
        filters: &roastedduck_storage::TableFilterSet,
    ) -> Result<Option<Arc<dyn FunctionData>>> {
        let Some(pushdown) = &self.function.file_filter_pushdown else {
            return Ok(None);
        };
        let Some(files) = (pushdown.files)(bind_data) else {
            return Ok(None);
        };
        // A column only read for the static filters has no output type; the optimizer
        // pruned the files by those already.
        let columns: Vec<_> = filters
            .filters
            .iter()
            .filter_map(|(&position, filter)| {
                let output = if self.projection.is_empty() {
                    position
                } else {
                    self.projection.iter().position(|&column| column == position)?
                };
                let column = usize::try_from(*self.column_ids.get(position)?).ok()?;
                Some((column, self.types.get(output)?, filter))
            })
            .collect();
        let mut keep = Vec::with_capacity(files.len());
        'files: for (index, path) in files.iter().enumerate() {
            for (column, ty, filter) in &columns {
                if let Some(value) = (pushdown.known_value)(bind_data, path, *column, ty)?
                    && !filter.passes_constant(&value)?
                {
                    continue 'files;
                }
            }
            keep.push(index);
        }
        if keep.len() == files.len() {
            return Ok(None);
        }
        (pushdown.with_files)(bind_data, &keep).map(Some)
    }

    /// Waits until the function has rows for the thread: by descheduling its task, for which
    /// this returns whether it must, or here if the caller cannot be descheduled.
    fn wait_for_rows(ctx: &ExecutionContext, wait: impl FnOnce(Box<dyn FnOnce() + Send>) -> bool) -> bool {
        /// How often a thread that waits here looks whether its query was cancelled.
        const WAIT_TIME: std::time::Duration = std::time::Duration::from_millis(50);
        if ctx.interrupt_state.can_block() {
            let task = ctx.interrupt_state.clone();
            return wait(Box::new(move || task.callback()));
        }
        let (wake, woken) = std::sync::mpsc::channel();
        if wait(Box::new(move || {
            // Without a receiver the wait is over already.
            let _ = wake.send(());
        })) {
            let _ = woken.recv_timeout(WAIT_TIME);
        }
        false
    }

    /// The output columns of a chunk the function produced: the scanned columns (with
    /// NULLs for virtual columns the function lacks), restricted to `projection`.
    fn project(&self, output: DataChunk) -> Result<(Vec<Vector>, usize)> {
        let count = output.len();
        let mut columns = output.into_columns();
        let mut projected = if self.function.projected_output {
            // One column per scanned column id already.
            columns
        } else {
            let mut projected = Vec::with_capacity(self.column_ids.len());
            for (position, &id) in self.column_ids.iter().enumerate() {
                // A virtual column (such as `rowid`) of a function without one is NULL
                // (DuckDB's `PlanGet` projects a constant for it).
                if let Some(column) = usize::try_from(id).ok().and_then(|index| columns.get_mut(index)) {
                    projected.push(column.clone());
                } else {
                    let ty = self.types.get(position).cloned().unwrap_or(LogicalType::BIGINT);
                    projected.push(Vector::constant_null(ty));
                }
            }
            projected
        };
        if !self.projection.is_empty() {
            let mut all: Vec<Option<Vector>> = projected.into_iter().map(Some).collect();
            projected = self
                .projection
                .iter()
                .map(|&index| {
                    all.get_mut(index)
                        .and_then(Option::take)
                        .ok_or_else(|| Error::internal("table scan projection out of range"))
                })
                .collect::<Result<Vec<_>>>()?;
        }
        Ok((projected, count))
    }
}

impl Source for PhysicalTableScan {
    type Global = TableScanGlobal;
    type Local = Option<roastedduck_function::ParallelScanLocal>;

    fn global_source_state(&self, ctx: &ExecutionContext, _: Option<&SinkState>) -> Result<TableScanGlobal> {
        let mut bind_data = self.bind_data.clone();
        // A filter that comes from a join is not needed for the result: a function that
        // cannot apply it does without.
        let is_supported = |position: usize, filter: &TableFilter| {
            let (Some(supports), Some(data)) = (&self.function.filter_support, &self.bind_data) else {
                return true;
            };
            let column = self.column_ids.get(position).copied().map(usize::try_from);
            column.is_some_and(|column| supports(data.as_ref(), column.unwrap_or(usize::MAX), filter))
        };
        if let (Some(pushdown), Some(data)) = (&self.function.pushdown_filters, &bind_data)
            && let Some(filters) = self.explain.applied_filters(ctx, self, is_supported)
        {
            let pruned = self.prune_files(data.as_ref(), &filters)?;
            let data = pruned.as_ref().unwrap_or(data);
            bind_data = Some(pushdown(data.as_ref(), &self.column_ids, &filters)?);
        }
        let parallel = match &self.function.parallel_scan {
            Some(parallel) => Some((parallel.init_global)(
                bind_data.as_deref(),
                &self.column_ids,
                &self.column_indexes,
                ctx.operator_logger(self).as_ref(),
            )?),
            None => None,
        };
        Ok(TableScanGlobal {
            bind_data,
            state: Mutex::default(),
            parallel,
        })
    }

    fn local_source_state(
        &self,
        _: &ExecutionContext,
        global: &TableScanGlobal,
    ) -> Result<Option<roastedduck_function::ParallelScanLocal>> {
        match (&self.function.parallel_scan, &global.parallel) {
            (Some(parallel), Some(shared)) => Ok(Some((parallel.init_local)(shared)?)),
            _ => Ok(None),
        }
    }

    fn max_threads(&self, global: &TableScanGlobal) -> usize {
        match (&self.function.parallel_scan, &global.parallel) {
            (Some(parallel), Some(shared)) => (parallel.max_threads)(shared),
            _ => 1,
        }
    }

    fn extra_source_params(
        &self,
        global: &TableScanGlobal,
        _: &Self::Local,
    ) -> Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)> {
        match (&self.function.parallel_scan, &global.parallel) {
            (Some(parallel), Some(shared)) => parallel
                .dynamic_to_string
                .as_ref()
                .map(|dynamic| dynamic(global.bind_data.as_deref(), shared))
                .unwrap_or_default(),
            _ => self
                .function
                .dynamic_to_string
                .as_ref()
                .map(|dynamic| {
                    let state = global.state.lock().unwrap_or_else(PoisonError::into_inner);
                    dynamic(global.bind_data.as_deref(), &state.0)
                })
                .unwrap_or_default(),
        }
    }

    /// Functions that do not count what they scan report nothing.
    fn scan_metrics(&self, global: &TableScanGlobal, local: &Self::Local) -> Option<ScanMetrics> {
        let metrics = self.function.parallel_scan.as_ref()?.metrics.as_ref()?;
        Some(metrics(global.parallel.as_ref()?, local.as_ref()?))
    }

    fn partition_data(
        &self,
        global: &TableScanGlobal,
        local: &Self::Local,
        partition_info: &OperatorPartitionInfo,
    ) -> Result<OperatorPartitionData> {
        let (Some(parallel), Some(shared), Some(local)) =
            (&self.function.parallel_scan, &global.parallel, local)
        else {
            return Err(Error::internal("table function scan without batch indices"));
        };
        let partition_data = match &parallel.partition_data {
            Some(partition_data) if partition_info.requires_partition_columns() => {
                partition_data(shared, local, &partition_info.partition_columns)?
            }
            _ => Vec::new(),
        };
        Ok(OperatorPartitionData {
            batch_index: (parallel.batch_index)(shared, local),
            partition_data,
        })
    }

    #[allow(clippy::cast_precision_loss, reason = "a progress fraction")]
    fn progress(&self, global: &TableScanGlobal) -> Option<f64> {
        let state = global.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (done, total) = state.0.progress?;
        Some(if total == 0 {
            0.0
        } else {
            // The table callback reports percent. PhysicalTableScan normalizes
            // to 1,000 units before Pipeline rescales to its estimate. Keep
            // that order because the C API truncates fractional row counts.
            let percentage = 100.0 * done.min(total) as f64 / total as f64;
            let normalized = (percentage / 100.0) * 1_000.0;
            normalized / 1_000.0
        })
    }

    fn get_data(
        &self,
        ctx: &ExecutionContext,
        chunk: &mut DataChunk,
        global: &TableScanGlobal,
        local: &mut Self::Local,
    ) -> Result<SourceResult> {
        if let (Some(parallel), Some(shared), Some(local)) =
            (&self.function.parallel_scan, &global.parallel, local)
        {
            let mut output = DataChunk::default();
            if !(parallel.scan)(
                global.bind_data.as_deref(),
                &self.column_ids,
                shared,
                local,
                &mut output,
            )? {
                chunk.set_columns(Vec::new(), 0);
                return Ok(SourceResult::Finished);
            }
            if output.is_empty()
                && let Some(wait) = &self.function.scan_wait
                && Self::wait_for_rows(ctx, |wake| wait(shared, local, wake))
            {
                chunk.set_columns(Vec::new(), 0);
                return Ok(SourceResult::Blocked);
            }
            let (projected, count) = self.project(output)?;
            chunk.set_columns(projected, count);
            return Ok(SourceResult::HaveMoreOutput);
        }
        let Some(scan) = &self.function.scan else {
            return Err(Error::internal(format!(
                "table function {} cannot be scanned",
                self.function.name
            )));
        };
        let mut guard = global.state.lock().unwrap_or_else(PoisonError::into_inner);
        let (state, finished) = &mut *guard;
        if *finished {
            chunk.set_columns(Vec::new(), 0);
            return Ok(SourceResult::Finished);
        }
        let mut output = DataChunk::default();
        let more = scan(global.bind_data.as_deref(), &self.column_ids, state, &mut output)?;
        *finished = !more;
        let (projected, count) = self.project(output)?;
        chunk.set_columns(projected, count);
        Ok(if more {
            SourceResult::HaveMoreOutput
        } else {
            SourceResult::Finished
        })
    }
}

#[cfg(test)]
mod empty_output_tests {
    use super::*;
    use crate::ClientEnv;
    use roastedduck_types::Value;

    #[test]
    fn scan_replaces_empty_output_without_losing_previous_batch_ownership() -> Result<()> {
        let mut function = TableFunction::new("empty_output_scan", Vec::new());
        function.scan = Some(Arc::new(|_, _, state, output| {
            if state.position == 2 {
                return Ok(false);
            }
            let value = Value::varchar(format!("owned-scan-batch-{}-long-string", state.position));
            let mut vector = Vector::flat(LogicalType::VARCHAR, 1);
            vector.set_value(0, &value)?;
            output.set_columns(vec![vector], 1);
            state.position += 1;
            Ok(true)
        }));
        let scan = PhysicalTableScan::new(vec![LogicalType::VARCHAR], function, None, vec![0]);
        let context = ExecutionContext::new(ClientEnv::standalone()?);
        let global = Source::global_source_state(&scan, &context, None)?;
        let mut local = Source::local_source_state(&scan, &context, &global)?;
        let mut output = DataChunk::with_types(&[LogicalType::VARCHAR], 0);
        let mut snapshots = Vec::new();
        for _ in 0..2 {
            assert_eq!(
                Source::get_data(&scan, &context, &mut output, &global, &mut local)?,
                SourceResult::HaveMoreOutput
            );
            snapshots.push(output.clone());
        }
        assert_eq!(
            Source::get_data(&scan, &context, &mut output, &global, &mut local)?,
            SourceResult::Finished
        );
        drop(scan);
        drop(global);
        drop(output);
        for (batch, chunk) in snapshots.iter().enumerate() {
            assert_eq!(chunk.len(), 1);
            assert_eq!(
                chunk.column(0).get_value(0),
                Value::varchar(format!("owned-scan-batch-{batch}-long-string"))
            );
        }
        Ok(())
    }
}
