use crate::operator::set_estimated_cardinality;
use roastedduck_common::tree_renderer::RenderParams;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use roastedduck_common::Result;
use roastedduck_types::{DataChunk, LogicalType, SharedChunks};

use crate::operator::{
    ErasedSource, OperatorPartitionData, OperatorPartitionInfo, PhysicalOperator, PhysicalRef, SinkState,
};
use crate::operators::scan_batches::batch_offsets;
use crate::{ExecutionContext, Source, SourceResult};

/// Scans materialised chunks (DuckDB's `PhysicalColumnDataScan`), e.g. for `VALUES`.
#[derive(Debug)]
pub struct PhysicalColumnDataScan {
    types: Vec<LogicalType>,
    chunks: SharedChunks,
    column_ids: Option<Vec<u64>>,
    /// Whether this stands for an empty result (DuckDB's `PhysicalEmptyResult`).
    empty_result: bool,
}

impl PhysicalColumnDataScan {
    pub fn new(types: Vec<LogicalType>, chunks: Arc<[DataChunk]>) -> Self {
        Self {
            types,
            chunks: chunks.into(),
            column_ids: None,
            empty_result: false,
        }
    }

    /// Keep the collection shared. Project only the chunk claimed by the
    /// current worker, preserving its cardinality even for COUNT(*).
    pub(crate) fn projected(types: Vec<LogicalType>, chunks: SharedChunks, column_ids: Vec<u64>) -> Self {
        Self {
            types,
            chunks,
            column_ids: Some(column_ids),
            empty_result: false,
        }
    }

    /// A scan without rows planned for a `LOGICAL_EMPTY_RESULT`.
    pub fn empty_result(types: Vec<LogicalType>) -> Self {
        Self {
            types,
            chunks: Vec::new().into(),
            column_ids: None,
            empty_result: true,
        }
    }
}

impl PhysicalOperator for PhysicalColumnDataScan {
    fn name(&self) -> &'static str {
        "COLUMN_DATA_SCAN"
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
        true
    }
    fn supports_partitioning(&self, partition: &OperatorPartitionInfo) -> bool {
        !self.empty_result && !partition.requires_partition_columns()
    }

    fn explain_name(&self) -> String {
        if self.empty_result {
            "EMPTY_RESULT"
        } else {
            self.name()
        }
        .to_owned()
    }

    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        if self.empty_result {
            return result;
        }
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

/// What the threads have claimed.
#[derive(Debug)]
pub struct ColumnDataScanGlobal {
    next: AtomicUsize,
    /// Where each batch starts, for a sink that needs batches. Otherwise a chunk is one.
    offsets: Option<Vec<usize>>,
    batches: usize,
}

/// The chunks one thread claimed and has not read yet.
#[derive(Debug, Default)]
pub struct ColumnDataScanLocal {
    batch_index: usize,
    claimed: Range<usize>,
}

impl Source for PhysicalColumnDataScan {
    type Global = ColumnDataScanGlobal;
    type Local = ColumnDataScanLocal;

    fn global_source_state(
        &self,
        ctx: &ExecutionContext,
        _: Option<&SinkState>,
    ) -> Result<ColumnDataScanGlobal> {
        let offsets = ctx.source_batch_size.map(|preferred| {
            let sizes = self.chunks.chunk_sizes();
            let rows = sizes.iter().sum();
            batch_offsets(sizes.into_iter(), rows, preferred, ctx.env.threads())
        });
        Ok(ColumnDataScanGlobal {
            next: AtomicUsize::new(0),
            batches: offsets
                .as_ref()
                .map_or_else(|| self.chunks.chunk_count(), |offsets| offsets.len() - 1),
            offsets,
        })
    }

    fn local_source_state(
        &self,
        _: &ExecutionContext,
        _: &ColumnDataScanGlobal,
    ) -> Result<ColumnDataScanLocal> {
        Ok(ColumnDataScanLocal::default())
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        global: &ColumnDataScanGlobal,
        local: &mut ColumnDataScanLocal,
    ) -> Result<SourceResult> {
        if local.claimed.is_empty() {
            let batch = global.next.fetch_add(1, Ordering::Relaxed);
            if batch >= global.batches {
                return Ok(SourceResult::Finished);
            }
            local.batch_index = batch;
            local.claimed = match &global.offsets {
                Some(offsets) => offsets[batch]..offsets[batch + 1],
                None => batch..batch + 1,
            };
        }
        if let Some(index) = local.claimed.next() {
            let source = self.chunks.chunk(index)?;
            let columns = if let Some(ids) = &self.column_ids {
                ids.iter().map(|&id| source.column(id as usize).clone()).collect()
            } else {
                source.columns().to_vec()
            };
            chunk.set_columns(columns, source.len());
        }
        let more = !local.claimed.is_empty() || global.next.load(Ordering::Relaxed) < global.batches;
        Ok(if more {
            SourceResult::HaveMoreOutput
        } else {
            SourceResult::Finished
        })
    }

    fn partition_data(
        &self,
        _: &ColumnDataScanGlobal,
        local: &ColumnDataScanLocal,
        _: &OperatorPartitionInfo,
    ) -> Result<OperatorPartitionData> {
        Ok(OperatorPartitionData {
            batch_index: local.batch_index as u64,
            partition_data: Vec::new(),
        })
    }

    fn max_threads(&self, global: &ColumnDataScanGlobal) -> usize {
        global.batches.max(1)
    }
}
