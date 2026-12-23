//! Rows of values, gathered into chunks that the engine's buffers keep.

use roastedduck::Connection;
use roastedduck_common::{Error, Result};
use roastedduck_function::cast::{CastFunctionSet, CastParameters, ValueCast};
use roastedduck_row::{ColumnDataAppendState, ColumnDataCollection as BufferedChunks, ColumnDataScanState};
use roastedduck_types::{
    ColumnDataCollection, DataChunk, LogicalType, STANDARD_VECTOR_SIZE, SharedChunks, StoredChunks, Value,
    Vector,
};
use std::sync::{Arc, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The value for a column of a type, through the engine's cast as an INSERT applies it.
pub fn cast_to_column(value: Value, kind: &LogicalType, casts: &CastFunctionSet) -> Result<Value> {
    if value.is_null() || value.logical_type() == kind {
        return Ok(value);
    }
    value.cast_with(casts, kind, &mut CastParameters::new())
}

/// The full chunks, which a statement reads while more may be added later.
#[derive(Debug)]
struct Buffer(RwLock<BufferedChunks>);

impl Buffer {
    fn read(&self) -> RwLockReadGuard<'_, BufferedChunks> {
        self.0.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> RwLockWriteGuard<'_, BufferedChunks> {
        self.0.write().unwrap_or_else(PoisonError::into_inner)
    }
}

impl StoredChunks for Buffer {
    fn chunk_count(&self) -> usize {
        self.read().chunk_count()
    }

    fn row_count(&self) -> usize {
        self.read().count()
    }

    fn chunk_sizes(&self) -> Vec<usize> {
        self.read().chunk_row_counts().collect()
    }

    fn read_chunk(&self, index: usize) -> Result<DataChunk> {
        let buffered = self.read();
        let columns: Vec<_> = (0..buffered.column_count()).collect();
        let mut chunk = DataChunk::default();
        buffered.fetch_chunk(&mut ColumnDataScanState::default(), index, &columns, &mut chunk)?;
        Ok(chunk)
    }
}

/// Why a row was not added.
pub enum Rejected<E> {
    /// The row itself: those before it are intact.
    Row(E),
    /// The buffer, which now holds an unknown part of its rows.
    Buffer(Error),
}

fn empty_columns(types: &[LogicalType]) -> Vec<Vector> {
    types
        .iter()
        .map(|kind| Vector::flat(kind.clone(), STANDARD_VECTOR_SIZE))
        .collect()
}

#[derive(Debug)]
pub struct Rows {
    types: Vec<LogicalType>,
    buffer: Arc<Buffer>,
    /// The columns of the chunk being filled, each of the vector size.
    columns: Vec<Vector>,
    filled: usize,
}

impl Rows {
    pub fn new(connection: &Connection, types: Vec<LogicalType>) -> Result<Self> {
        Ok(Self {
            buffer: Arc::new(Buffer(RwLock::new(
                connection.column_data_collection(types.clone())?,
            ))),
            columns: empty_columns(&types),
            types,
            filled: 0,
        })
    }

    pub fn types(&self) -> &[LogicalType] {
        &self.types
    }

    pub fn len(&self) -> usize {
        self.buffer.row_count() + self.filled
    }

    /// Adds a row, whose columns `write` fills.
    pub fn push<E>(
        &mut self,
        write: impl FnOnce(&mut [Vector], usize) -> Result<(), E>,
    ) -> Result<(), Rejected<E>> {
        write(&mut self.columns, self.filled).map_err(Rejected::Row)?;
        self.filled += 1;
        if self.filled == STANDARD_VECTOR_SIZE {
            self.store().map_err(Rejected::Buffer)?;
        }
        Ok(())
    }

    /// Moves the rows gathered so far into the buffer.
    fn store(&mut self) -> Result<()> {
        let columns = std::mem::replace(&mut self.columns, empty_columns(&self.types));
        let chunk = DataChunk::new(columns, std::mem::take(&mut self.filled));
        // Without its state, an append leaves no block pinned.
        self.buffer
            .write()
            .append(&mut ColumnDataAppendState::default(), &chunk)
    }

    /// The rows for a statement to read, which this still holds afterwards.
    pub fn collection(&mut self) -> Result<ColumnDataCollection> {
        if self.filled > 0 {
            self.store()?;
        }
        Ok(ColumnDataCollection::from_shared(
            self.types.clone(),
            SharedChunks::Stored(self.buffer.clone()),
        ))
    }

    pub fn clear(&mut self) {
        self.buffer.write().reset();
        self.columns = empty_columns(&self.types);
        self.filled = 0;
    }
}
