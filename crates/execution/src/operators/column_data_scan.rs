use crate::operator::set_estimated_cardinality;
use roastedduck_common::tree_renderer::RenderParams;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use roastedduck_common::Result;
use roastedduck_types::{DataChunk, LogicalType};

use crate::operator::{
    ErasedSource, OperatorPartitionData, OperatorPartitionInfo, PhysicalOperator, PhysicalRef, SinkState,
};
use crate::{ExecutionContext, Source, SourceResult};

/// Scans materialised chunks (DuckDB's `PhysicalColumnDataScan`), e.g. for `VALUES`.
#[derive(Debug)]
pub struct PhysicalColumnDataScan {
    types: Vec<LogicalType>,
    chunks: Arc<[DataChunk]>,
    column_ids: Option<Vec<u64>>,
    /// Whether this stands for an empty result (DuckDB's `PhysicalEmptyResult`).
    empty_result: bool,
}

impl PhysicalColumnDataScan {
    pub fn new(types: Vec<LogicalType>, chunks: Arc<[DataChunk]>) -> Self {
        Self {
            types,
            chunks,
            column_ids: None,
            empty_result: false,
        }
    }

    /// Keep the collection shared. Project only the chunk claimed by the
    /// current worker, preserving its cardinality even for COUNT(*).
    pub(crate) fn projected(types:Vec<LogicalType>,chunks:Arc<[DataChunk]>,column_ids:Vec<u64>) -> Self {
        Self {types,chunks,column_ids:Some(column_ids),empty_result:false}
    }

    /// A scan without rows planned for a `LOGICAL_EMPTY_RESULT`.
    pub fn empty_result(types: Vec<LogicalType>) -> Self {
        Self {
            types,
            chunks: Arc::from([]),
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

impl Source for PhysicalColumnDataScan {
    /// Index of the next chunk to hand out; threads claim chunks atomically.
    type Global = AtomicUsize;
    /// The chunk this thread read last: its batch index.
    type Local = usize;

    fn global_source_state(&self, _: &ExecutionContext, _: Option<&SinkState>) -> Result<AtomicUsize> {
        Ok(AtomicUsize::new(0))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &AtomicUsize) -> Result<usize> {
        Ok(0)
    }

    fn get_data(
        &self,
        _: &ExecutionContext,
        chunk: &mut DataChunk,
        next: &AtomicUsize,
        batch_index: &mut usize,
    ) -> Result<SourceResult> {
        let index = next.fetch_add(1, Ordering::Relaxed);
        *batch_index = index;
        if let Some(source) = self.chunks.get(index) {
            let columns = if let Some(ids) = &self.column_ids {
                ids.iter().map(|&id| source.column(id as usize).clone()).collect()
            } else {
                source.columns().to_vec()
            };
            chunk.set_columns(columns, source.len());
        }
        Ok(if index + 1 < self.chunks.len() {
            SourceResult::HaveMoreOutput
        } else {
            SourceResult::Finished
        })
    }

    fn partition_data(
        &self,
        _: &AtomicUsize,
        batch_index: &usize,
        _: &OperatorPartitionInfo,
    ) -> Result<OperatorPartitionData> {
        Ok(OperatorPartitionData {
            batch_index: *batch_index as u64,
            partition_data: Vec::new(),
        })
    }

    fn max_threads(&self, _: &AtomicUsize) -> usize {
        self.chunks.len().max(1)
    }
}
