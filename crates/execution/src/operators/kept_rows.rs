//! Rows an operator keeps for later (DuckDB's operators append them to a
//! `ColumnDataCollection`): a few chunks stay on the heap, more go to buffer-managed blocks,
//! which count against `memory_limit` and are spilled when memory runs short.

use roastedduck_buffer::{BufferManager, MemoryTag};
use roastedduck_common::Result;
use roastedduck_row::{ColumnDataAppendState, ColumnDataCollection, ColumnDataScanState};
use roastedduck_types::{DataChunk, LogicalType};

/// The most chunks kept on the heap.
pub(super) const MAX_HEAP_CHUNKS: usize = 64;

/// Kept rows, readable by any number of threads.
#[derive(Debug)]
pub enum KeptRows {
    /// Chunks on the heap: few, or of columns a collection cannot hold (none, or `BIT`).
    Chunks(Vec<DataChunk>),
    Collection(ColumnDataCollection),
}

impl Default for KeptRows {
    fn default() -> Self {
        Self::Chunks(Vec::new())
    }
}

/// One thread's reads of [`KeptRows`] (`ColumnDataLocalScanState`): the blocks of the chunk it
/// read last, pinned until it reads the next.
#[derive(Debug, Default)]
pub struct KeptRowsScan {
    state: ColumnDataScanState,
    /// The indexes of all columns.
    columns: Vec<usize>,
}

impl KeptRows {
    pub(crate) fn chunk_count(&self) -> usize {
        match self {
            Self::Chunks(chunks) => chunks.len(),
            Self::Collection(collection) => collection.chunk_count(),
        }
    }

    pub(crate) fn count(&self) -> usize {
        match self {
            Self::Chunks(chunks) => chunks.iter().map(DataChunk::len).sum(),
            Self::Collection(collection) => collection.count(),
        }
    }

    /// Reads chunk `index`, which exists, for the thread that owns `scan`.
    pub(super) fn read(&self, scan: &mut KeptRowsScan, index: usize, chunk: &mut DataChunk) -> Result<()> {
        match self {
            Self::Chunks(chunks) => {
                let source = &chunks[index];
                chunk.set_columns(source.columns().to_vec(), source.len());
                Ok(())
            }
            Self::Collection(collection) => {
                if scan.columns.is_empty() {
                    scan.columns = (0..collection.column_count()).collect();
                }
                collection.fetch_chunk(&mut scan.state, index, &scan.columns, chunk)
            }
        }
    }
}

/// Whether blocks can hold and spill rows of `types`.
pub(super) fn buffer_managed(buffer_manager: &BufferManager, types: &[LogicalType]) -> bool {
    !types.is_empty() && ColumnDataCollection::supports(types) && buffer_manager.has_temporary_directory()
}

/// Collects [`KeptRows`] in the order they are added.
#[derive(Debug)]
pub struct RowKeeper {
    buffer_manager: BufferManager,
    chunks: Vec<DataChunk>,
    collection: Option<(ColumnDataCollection, ColumnDataAppendState)>,
}

impl RowKeeper {
    pub(super) fn new(buffer_manager: &BufferManager) -> Self {
        Self {
            buffer_manager: buffer_manager.clone(),
            chunks: Vec::new(),
            collection: None,
        }
    }

    /// Adds a copy of the rows of `chunk`.
    pub(super) fn push(&mut self, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        if let Some((collection, append)) = &mut self.collection {
            return collection.append(append, chunk);
        }
        self.chunks.push(chunk.compacted());
        // Asked at every 64th chunk only, in case the rows have to stay on the heap.
        if !self.chunks.len().is_multiple_of(MAX_HEAP_CHUNKS) {
            return Ok(());
        }
        let types: Vec<_> = chunk
            .columns()
            .iter()
            .map(|column| column.logical_type().clone())
            .collect();
        if buffer_managed(&self.buffer_manager, &types) {
            let mut collection =
                ColumnDataCollection::new(self.buffer_manager.clone(), types, MemoryTag::ColumnData)?;
            let mut append = ColumnDataAppendState::default();
            collection.initialize_append(&mut append)?;
            for chunk in self.chunks.drain(..) {
                collection.append(&mut append, &chunk)?;
            }
            self.collection = Some((collection, append));
        }
        Ok(())
    }

    /// The rows added so far; the keeper is empty afterwards.
    pub(super) fn take(&mut self) -> KeptRows {
        match self.collection.take() {
            Some((collection, mut append)) => {
                collection.finalize_append(&mut append);
                KeptRows::Collection(collection)
            }
            None => KeptRows::Chunks(std::mem::take(&mut self.chunks)),
        }
    }
}
