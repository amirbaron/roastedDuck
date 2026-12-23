//! How the rows of a flush are cut into partitions and batches (DuckDB's
//! `PartitionedCopyHashGroup::Plan`), and the batches as ranges of those rows.

use std::sync::Arc;

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::copy::CopyBatch;
use roastedduck_row::{ColumnDataCollection, ColumnDataScanState};
use roastedduck_types::{DataChunk, SelectionVector, Vector};

use super::key::PartitionKey;
use crate::operators::copy_batch::{BatchAnalyzer, CopyBatchSlicer};
use crate::operators::copy_to_file::CopyToFileOptions;
use crate::window::collection::mark_column;

/// Rows `row..` of chunk `chunk` of a collection (`PartitionedCopyRowPosition`).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct RowPosition {
    chunk: usize,
    row: usize,
}

/// `PartitionedCopyPlannedBatch`.
#[derive(Clone, Copy, Debug)]
pub(super) struct PlannedBatch {
    pub(super) begin: RowPosition,
    pub(super) rows: usize,
    /// The bytes of the rows, if the bytes of a batch are limited.
    bytes: u64,
}

/// A partition of a flush and its batches.
#[derive(Debug)]
pub(super) struct PlannedPartition {
    pub(super) key: PartitionKey,
    pub(super) rows: usize,
    pub(super) batches: Vec<PlannedBatch>,
}

/// Which columns of a collection are written, and which hold the partition values.
#[derive(Clone, Copy, Debug)]
pub(super) struct RowColumns<'a> {
    pub(super) written: &'a [usize],
    pub(super) partition: &'a [usize],
}

/// A batch while its rows are counted.
#[derive(Debug, Default)]
struct OpenBatch {
    begin: Option<RowPosition>,
    rows: u64,
    bytes: u64,
}

/// Cuts rows into batches by the row and byte limits.
struct Planner<'a> {
    options: &'a CopyToFileOptions,
    slicer: CopyBatchSlicer,
    batch: OpenBatch,
    partitions: Vec<PlannedPartition>,
}

impl Planner<'_> {
    fn limit_reached(&self) -> bool {
        BatchAnalyzer::new(
            self.batch.rows,
            self.batch.bytes,
            self.options.batch_size,
            self.options.batch_size_bytes,
        )
        .meets_flush_criteria()
    }

    fn close_batch(&mut self) {
        let OpenBatch { begin, rows, bytes } = std::mem::take(&mut self.batch);
        if let (Some(begin), Some(partition)) = (begin, self.partitions.last_mut()) {
            partition.rows += rows as usize;
            partition.batches.push(PlannedBatch {
                begin,
                rows: rows as usize,
                bytes,
            });
        }
    }

    fn begin_partition(&mut self, key: PartitionKey) {
        self.close_batch();
        self.partitions.push(PlannedPartition {
            key,
            rows: 0,
            batches: Vec::new(),
        });
    }

    /// Adds rows `begin..end` of chunk `chunk`, all of one partition. `sizes` measures the
    /// chunk if bytes are limited.
    fn add_rows(&mut self, chunk: usize, begin: usize, end: usize, sizes: &mut ChunkSizes<'_>) -> Result<()> {
        let mut row = begin;
        while row < end {
            self.batch.begin.get_or_insert(RowPosition { chunk, row });
            let rows = (end - row) as u64;
            let bytes = sizes.estimate(rows);
            let crosses = self
                .options
                .batch_size_bytes
                .is_some_and(|limit| rows > 1 && self.batch.bytes + bytes >= limit);
            if crosses || sizes.is_measured() {
                // Take rows by their size until a limit is reached.
                for &size in &sizes.measured(&mut self.slicer)?[row..end] {
                    self.batch.bytes += size as u64;
                    self.batch.rows += 1;
                    row += 1;
                    if self.limit_reached() {
                        break;
                    }
                }
            } else {
                self.batch.rows += rows;
                self.batch.bytes += bytes;
                row = end;
            }
            if self.limit_reached() {
                self.close_batch();
            }
        }
        Ok(())
    }
}

/// The bytes of the rows of one chunk: estimated from their sum, or each row's.
struct ChunkSizes<'a> {
    rows: usize,
    bytes: u64,
    /// The written columns, if rows differ in size.
    chunk: Option<&'a DataChunk>,
    fixed_row_size: Option<usize>,
    row_sizes: Option<Vec<usize>>,
}

impl ChunkSizes<'_> {
    fn estimate(&self, rows: u64) -> u64 {
        self.bytes * rows / self.rows as u64
    }

    fn is_measured(&self) -> bool {
        self.row_sizes.is_some()
    }

    fn measured(&mut self, slicer: &mut CopyBatchSlicer) -> Result<&[usize]> {
        if self.row_sizes.is_none() {
            self.row_sizes = Some(match (self.fixed_row_size, self.chunk) {
                (Some(size), _) => vec![size; self.rows],
                (None, Some(chunk)) => slicer.compute_row_sizes(chunk)?.to_vec(),
                (None, None) => {
                    return Err(Error::internal(
                        "partitioned COPY measures rows without their columns",
                    ));
                }
            });
        }
        Ok(self.row_sizes.as_deref().unwrap_or_default())
    }
}

/// The partitions of `rows`, one run of rows each, and their batches. Without partition
/// columns every row belongs to the partition `key`.
pub(super) fn plan_partitions(
    options: &CopyToFileOptions,
    rows: &ColumnDataCollection,
    columns: RowColumns<'_>,
    key: Option<&PartitionKey>,
) -> Result<Vec<PlannedPartition>> {
    let write_types: Vec<_> = columns
        .written
        .iter()
        .map(|&column| rows.types()[column].clone())
        .collect();
    let slicer = CopyBatchSlicer::new(&write_types, options.batch_size_bytes)?;
    let fixed_row_size = slicer.fixed_row_size();
    // Rows that differ in size are measured by their columns.
    let measures = options.batch_size_bytes.is_some() && fixed_row_size.is_none();
    let mut planner = Planner {
        options,
        slicer,
        batch: OpenBatch::default(),
        partitions: Vec::new(),
    };
    if let Some(key) = key {
        planner.begin_partition(key.clone());
    }
    let find_partitions = key.is_none();
    let mut state = ColumnDataScanState::default();
    let mut size_state = ColumnDataScanState::default();
    let mut previous: Option<DataChunk> = None;
    let mut flags: Vec<bool> = Vec::new();
    for (chunk_index, chunk_rows) in rows.chunk_row_counts().enumerate() {
        if chunk_rows == 0 {
            continue;
        }
        let mut written = DataChunk::default();
        if measures {
            rows.fetch_chunk(&mut size_state, chunk_index, columns.written, &mut written)?;
        }
        let bytes = match fixed_row_size {
            Some(size) => (size * chunk_rows) as u64,
            None if measures => planner
                .slicer
                .compute_row_sizes(&written)?
                .iter()
                .map(|&size| size as u64)
                .sum(),
            None => 0,
        };
        let mut sizes = ChunkSizes {
            rows: chunk_rows,
            bytes,
            chunk: measures.then_some(&written),
            fixed_row_size,
            row_sizes: None,
        };
        let mut begin = 0;
        if find_partitions {
            let mut values = DataChunk::default();
            rows.fetch_chunk(&mut state, chunk_index, columns.partition, &mut values)?;
            flags.clear();
            flags.resize(chunk_rows, false);
            flags[0] = previous.is_none();
            for (index, column) in values.columns().iter().enumerate() {
                let before = previous
                    .as_ref()
                    .map(|chunk| (chunk.column(index), chunk.len() - 1));
                mark_column(column, chunk_rows, before, &mut flags)?;
            }
            for row in (0..chunk_rows).filter(|&row| flags[row]) {
                if row > begin {
                    planner.add_rows(chunk_index, begin, row, &mut sizes)?;
                }
                begin = row;
                let key = values
                    .columns()
                    .iter()
                    .map(|column| column.get_value(row))
                    .collect();
                planner.begin_partition(PartitionKey::new(key)?);
            }
            previous = Some(values);
        }
        planner.add_rows(chunk_index, begin, chunk_rows, &mut sizes)?;
    }
    planner.close_batch();
    Ok(planner.partitions)
}

/// The rows of the chunks that batches take in collections of their own: all full, but for the
/// last one of each batch.
pub(super) fn packed_chunks(batches: &[usize]) -> impl Iterator<Item = usize> {
    batches.iter().flat_map(|&batch| {
        (0..batch)
            .step_by(STANDARD_VECTOR_SIZE)
            .map(move |begin| (batch - begin).min(STANDARD_VECTOR_SIZE))
    })
}

/// The batches of a partition that was buffered, cut by the row limit.
///
/// DuckDB buffers a partition as the batches of each flush, every one copied to a collection of
/// its own, and ends a batch of the buffered partition with one of their chunks. The rows here
/// are still in the chunks they were appended to, which depend on how the threads shared the
/// input. Cutting at those would let a batch grow by the whole part of another thread.
pub(super) fn plan_buffered(
    options: &CopyToFileOptions,
    rows: &ColumnDataCollection,
    batches: &[usize],
) -> Vec<PlannedBatch> {
    let mut lengths = Vec::new();
    let mut open = 0;
    for chunk in packed_chunks(batches) {
        open += chunk;
        if BatchAnalyzer::new(open as u64, 0, options.batch_size, None).meets_flush_criteria() {
            lengths.push(std::mem::take(&mut open));
        }
    }
    if open > 0 {
        lengths.push(open);
    }
    split_rows(rows, lengths.into_iter())
}

/// Consecutive batches of the given numbers of rows, from the first row on.
pub(super) fn split_rows(
    rows: &ColumnDataCollection,
    lengths: impl Iterator<Item = usize>,
) -> Vec<PlannedBatch> {
    let mut chunks = rows.chunk_row_counts();
    let mut left = chunks.next().unwrap_or(0);
    let mut position = RowPosition::default();
    lengths
        .map(|length| {
            let begin = position;
            let mut remaining = length;
            while remaining >= left && remaining > 0 {
                remaining -= left;
                position.chunk += 1;
                position.row = 0;
                left = match chunks.next() {
                    Some(count) => count,
                    None => break,
                };
            }
            position.row += remaining;
            left -= remaining.min(left);
            PlannedBatch {
                begin,
                rows: length,
                bytes: 0,
            }
        })
        .collect()
}

/// The written columns of a range of a collection's rows, as a batch the format reads
/// without a copy of the rows.
#[derive(Debug)]
pub(super) struct RowRange {
    pub(super) rows: Arc<ColumnDataCollection>,
    pub(super) columns: Arc<[usize]>,
    pub(super) begin: RowPosition,
    pub(super) count: usize,
}

impl RowRange {
    pub(super) fn new(rows: Arc<ColumnDataCollection>, columns: Arc<[usize]>, batch: PlannedBatch) -> Self {
        Self {
            rows,
            columns,
            begin: batch.begin,
            count: batch.rows,
        }
    }

    /// The bytes of the batch: as planned, or what its vectors take.
    pub(super) fn size_in_bytes(&self, planned: PlannedBatch) -> u64 {
        if planned.bytes > 0 {
            return planned.bytes;
        }
        let row_size: usize = self
            .columns
            .iter()
            .map(|&column| self.rows.types()[column].physical_type().size())
            .sum();
        (row_size * self.count) as u64
    }
}

impl CopyBatch for RowRange {
    fn count(&self) -> usize {
        self.count
    }

    fn scan(&self, column: Option<usize>, visit: &mut dyn FnMut(&DataChunk) -> Result<()>) -> Result<()> {
        let columns = match column {
            Some(index) => self
                .columns
                .get(index..=index)
                .ok_or_else(|| Error::internal("COPY batch column out of range"))?,
            None => &self.columns,
        };
        let mut state = ColumnDataScanState::default();
        let mut chunk = DataChunk::default();
        let RowPosition {
            chunk: mut index,
            mut row,
        } = self.begin;
        let mut remaining = self.count;
        while remaining > 0 {
            self.rows.fetch_chunk(&mut state, index, columns, &mut chunk)?;
            let rows = (chunk.len() - row).min(remaining);
            if rows == chunk.len() {
                visit(&chunk)?;
            } else if rows > 0 {
                visit(&slice_chunk(&chunk, row, rows))?;
            }
            remaining -= rows;
            index += 1;
            row = 0;
        }
        Ok(())
    }
}

/// Rows `begin..begin + count` of `chunk`.
pub(super) fn slice_chunk(chunk: &DataChunk, begin: usize, count: usize) -> DataChunk {
    let sel = SelectionVector::new((begin as u32..(begin + count) as u32).collect::<Vec<u32>>());
    let columns: Vec<Vector> = chunk.columns().iter().map(|column| column.slice(&sel)).collect();
    DataChunk::new(columns, count)
}
