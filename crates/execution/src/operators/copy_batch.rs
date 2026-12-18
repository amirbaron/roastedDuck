//! How `COPY ... TO` cuts its input into batches (row groups): DuckDB 2.0.1's
//! `CopyFunctionBatchAnalyzer` (`src/function/copy_function.cpp`) and `CopyBatchSlicer`
//! (`src/execution/operator/persistent/copy_batch_slicer.cpp`).

use roastedduck_common::{Result, STANDARD_VECTOR_SIZE};
use roastedduck_row::{TupleDataLayout, ValidityType};
use roastedduck_types::{DataChunk, LogicalType, PhysicalType, SelectionVector};

/// Why a batch was written (`CopyFunctionFlushBatchReason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FlushBatchReason {
    /// The batch reached the row limit (or there is none).
    BatchSize,
    /// The batch reached the byte limit.
    BatchSizeBytes,
    /// The last rows.
    ForcedFlush,
}

impl FlushBatchReason {
    /// `EnumUtil::ToString`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::BatchSize => "BATCH_SIZE",
            Self::BatchSizeBytes => "BATCH_SIZE_BYTES",
            Self::ForcedFlush => "FORCED_FLUSH",
        }
    }
}

/// Whether a batch of `current_batch_size` rows and `current_batch_size_bytes` bytes is
/// complete (`CopyFunctionBatchAnalyzer`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct BatchAnalyzer {
    pub current_batch_size: u64,
    pub current_batch_size_bytes: u64,
    batch_size: Option<u64>,
    batch_size_bytes: Option<u64>,
}

impl BatchAnalyzer {
    pub(crate) fn new(rows: u64, bytes: u64, batch_size: Option<u64>, batch_size_bytes: Option<u64>) -> Self {
        Self {
            current_batch_size: rows,
            current_batch_size_bytes: bytes,
            batch_size,
            batch_size_bytes,
        }
    }

    fn any_batch_qualifies(&self) -> bool {
        self.batch_size.is_none() && self.batch_size_bytes.is_none()
    }

    fn exceeds_batch_size(&self) -> bool {
        self.batch_size.is_some_and(|size| self.current_batch_size >= size)
    }

    fn exceeds_batch_size_bytes(&self) -> bool {
        self.batch_size_bytes
            .is_some_and(|size| self.current_batch_size_bytes >= size)
    }

    /// `MeetsFlushCriteria`.
    pub(crate) fn meets_flush_criteria(&self) -> bool {
        self.any_batch_qualifies() || self.exceeds_batch_size() || self.exceeds_batch_size_bytes()
    }

    /// `BatchSizeVectorDiff`.
    fn batch_size_vector_diff(&self) -> i64 {
        let Some(batch_size) = self.batch_size else {
            return -1_000_000;
        };
        let diff = self.current_batch_size as i64 - batch_size as i64;
        (diff + STANDARD_VECTOR_SIZE as i64 - 1) / STANDARD_VECTOR_SIZE as i64
    }

    /// `BatchSizeBytesVectorDiff`.
    fn batch_size_bytes_vector_diff(&self) -> i64 {
        let Some(batch_size_bytes) = self.batch_size_bytes else {
            return -1_000_000;
        };
        let diff = self.current_batch_size_bytes as i64 - batch_size_bytes as i64;
        let bytes_per_tuple = (self.current_batch_size_bytes / self.current_batch_size.max(1)) as i64 + 1;
        (diff / bytes_per_tuple + STANDARD_VECTOR_SIZE as i64 - 1) / STANDARD_VECTOR_SIZE as i64
    }

    /// `IsAcceptable`: the batch can be written as it is.
    pub(crate) fn is_acceptable(&self) -> bool {
        if self.any_batch_qualifies() {
            return true;
        }
        if self.batch_size_vector_diff() == 0 {
            return self.batch_size_bytes_vector_diff() <= 0;
        }
        if self.batch_size_bytes_vector_diff() == 0 {
            return self.batch_size_vector_diff() <= 0;
        }
        false
    }

    /// `ToReason`.
    pub(crate) fn reason(&self) -> FlushBatchReason {
        if self.any_batch_qualifies() || self.exceeds_batch_size() {
            FlushBatchReason::BatchSize
        } else if self.exceeds_batch_size_bytes() {
            FlushBatchReason::BatchSizeBytes
        } else {
            FlushBatchReason::ForcedFlush
        }
    }
}

/// `BATCH_SIZE_BYTES_SLACK_DIVISOR`: chunks that cross the byte limit by less than an eighth
/// are not sliced.
const BATCH_SIZE_BYTES_SLACK_DIVISOR: u64 = 8;

/// Column collections store fixed-width struct children without tuple headers
/// (`FixedRowBytes`).
fn fixed_row_bytes(ty: &LogicalType) -> usize {
    let physical = ty.physical_type();
    if physical != PhysicalType::Struct {
        return physical.size();
    }
    ty.struct_children()
        .unwrap_or_default()
        .iter()
        .map(|(_, child)| fixed_row_bytes(child))
        .sum()
}

/// Slices chunks so that a batch does not cross `BATCH_SIZE_BYTES` by more than a row
/// (`CopyBatchSlicer`).
#[derive(Debug)]
pub(crate) struct CopyBatchSlicer {
    batch_size_bytes: Option<u64>,
    layout: Option<TupleDataLayout>,
    fixed_row_bytes: usize,
    /// The bytes of each row of the chunk being sliced (`ComputeRowSizes`).
    row_sizes: Vec<usize>,
}

impl CopyBatchSlicer {
    pub(crate) fn new(types: &[LogicalType], batch_size_bytes: Option<u64>) -> Result<Self> {
        if batch_size_bytes.is_none() {
            return Ok(Self {
                batch_size_bytes,
                layout: None,
                fixed_row_bytes: 0,
                row_sizes: Vec::new(),
            });
        }
        let layout = TupleDataLayout::new(types.to_vec(), ValidityType::CanHaveNull)?;
        Ok(Self {
            batch_size_bytes,
            layout: Some(layout),
            fixed_row_bytes: types.iter().map(fixed_row_bytes).sum(),
            row_sizes: Vec::new(),
        })
    }

    /// The bytes every row takes when the layout has no variable-size column
    /// (`FixedRowSize`).
    pub(crate) fn fixed_row_size(&self) -> Option<usize> {
        self.layout
            .as_ref()
            .filter(|layout| layout.all_constant())
            .map(|_| self.fixed_row_bytes)
    }

    /// `ComputeRowSizes`: the fixed bytes plus the heap bytes of each row.
    pub(crate) fn compute_row_sizes(&mut self, chunk: &DataChunk) -> Result<&[usize]> {
        let Some(layout) = &self.layout else {
            self.row_sizes.clear();
            return Ok(&self.row_sizes);
        };
        if layout.all_constant() {
            self.row_sizes.clear();
            self.row_sizes.resize(chunk.len(), self.fixed_row_bytes);
        } else {
            self.row_sizes = roastedduck_row::chunk_heap_sizes(layout, chunk)?;
            for size in &mut self.row_sizes {
                *size += self.fixed_row_bytes;
            }
        }
        Ok(&self.row_sizes)
    }

    /// `RowsThatFit`: how many rows from `offset` on fit into `budget` bytes (at least one).
    fn rows_that_fit(&self, count: usize, offset: usize, budget: u64) -> usize {
        let remaining = count - offset;
        if self.layout.as_ref().is_some_and(TupleDataLayout::all_constant) {
            if self.fixed_row_bytes == 0 {
                return remaining;
            }
            let fixed = self.fixed_row_bytes as u64;
            let fits = budget / fixed + u64::from(!budget.is_multiple_of(fixed));
            return remaining.min(fits as usize).max(1);
        }
        let mut total = 0u64;
        for i in 0..remaining {
            total += self.row_sizes[offset + i] as u64;
            if total >= budget {
                return i + 1;
            }
        }
        remaining
    }

    /// `Slice`: the rows of `chunk` from `offset` on to append to a batch that holds
    /// `batch_rows` rows of `batch_bytes` bytes; advances `offset` past them.
    pub(crate) fn slice(
        &mut self,
        chunk: &DataChunk,
        offset: &mut usize,
        batch_rows: usize,
        batch_bytes: u64,
    ) -> Result<Option<DataChunk>> {
        let Some(limit) = self.batch_size_bytes else {
            *offset = chunk.len();
            return Ok(None);
        };
        let all_constant = self.layout.as_ref().is_some_and(TupleDataLayout::all_constant);
        if !all_constant && *offset == 0 {
            self.compute_row_sizes(chunk)?;
        }
        // An empty batch reports the capacity of the chunk it allocated.
        let current = if batch_rows == 0 { 0 } else { batch_bytes };
        let slack_limit = limit + limit / BATCH_SIZE_BYTES_SLACK_DIVISOR;
        let mut append_count = self.rows_that_fit(chunk.len(), *offset, slack_limit.saturating_sub(current));
        if append_count < chunk.len() - *offset {
            append_count = self.rows_that_fit(chunk.len(), *offset, limit.saturating_sub(current));
        }
        if *offset == 0 && append_count == chunk.len() {
            *offset = chunk.len();
            return Ok(None);
        }
        let sel = SelectionVector::new((*offset as u32..(*offset + append_count) as u32).collect::<Vec<u32>>());
        let columns = chunk.columns().iter().map(|column| column.slice(&sel)).collect();
        *offset += append_count;
        Ok(Some(DataChunk::new(columns, append_count)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyzer_follows_duckdb() {
        let analyzer = BatchAnalyzer::new(2048, 0, Some(2048), None);
        assert!(analyzer.meets_flush_criteria());
        assert_eq!(analyzer.reason(), FlushBatchReason::BatchSize);
        let analyzer = BatchAnalyzer::new(100, 20_000, Some(2048), Some(16_384));
        assert!(analyzer.meets_flush_criteria());
        assert_eq!(analyzer.reason(), FlushBatchReason::BatchSizeBytes);
        let analyzer = BatchAnalyzer::new(100, 100, Some(2048), None);
        assert!(!analyzer.meets_flush_criteria());
        assert_eq!(analyzer.reason(), FlushBatchReason::ForcedFlush);
        assert!(BatchAnalyzer::new(5, 5, None, None).meets_flush_criteria());
        assert!(BatchAnalyzer::new(122_000, 0, Some(122_880), None).is_acceptable());
        assert!(!BatchAnalyzer::new(10_000, 0, Some(122_880), None).is_acceptable());
    }
}
