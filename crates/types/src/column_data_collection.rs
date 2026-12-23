//! Rows a parsed statement carries along (DuckDB's `ColumnDataCollection` as a
//! `ColumnDataRef` holds it, e.g. the rows an appender inserts).

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use roastedduck_serde::{DeserializeObject, Deserializer, Result, SerializeObject, Serializer};

use crate::{DataChunk, LogicalType, STANDARD_VECTOR_SIZE, Value, Vector};

/// Chunks kept somewhere else than on the heap, such as in buffers that count against the memory
/// limit and can spill.
pub trait StoredChunks: fmt::Debug + Send + Sync {
    fn chunk_count(&self) -> usize;

    fn row_count(&self) -> usize;

    /// The rows of each chunk.
    fn chunk_sizes(&self) -> Vec<usize>;

    /// A copy of chunk `index`.
    fn read_chunk(&self, index: usize) -> roastedduck_common::Result<DataChunk>;
}

/// The chunks of a collection, shared by the plans that scan it.
#[derive(Clone, Debug)]
pub enum SharedChunks {
    InMemory(Arc<[DataChunk]>),
    Stored(Arc<dyn StoredChunks>),
}

impl SharedChunks {
    pub fn chunk_count(&self) -> usize {
        match self {
            Self::InMemory(chunks) => chunks.len(),
            Self::Stored(chunks) => chunks.chunk_count(),
        }
    }

    pub fn row_count(&self) -> usize {
        match self {
            Self::InMemory(chunks) => chunks.iter().map(DataChunk::len).sum(),
            Self::Stored(chunks) => chunks.row_count(),
        }
    }

    /// The rows of each chunk.
    pub fn chunk_sizes(&self) -> Vec<usize> {
        match self {
            Self::InMemory(chunks) => chunks.iter().map(DataChunk::len).collect(),
            Self::Stored(chunks) => chunks.chunk_sizes(),
        }
    }

    /// Chunk `index`: borrowed from memory, or read from where it is stored.
    pub fn chunk(&self, index: usize) -> roastedduck_common::Result<Cow<'_, DataChunk>> {
        match self {
            Self::InMemory(chunks) => Ok(Cow::Borrowed(&chunks[index])),
            Self::Stored(chunks) => chunks.read_chunk(index).map(Cow::Owned),
        }
    }

    /// The chunks in order.
    pub fn iter(&self) -> impl Iterator<Item = roastedduck_common::Result<Cow<'_, DataChunk>>> {
        (0..self.chunk_count()).map(|index| self.chunk(index))
    }

    /// Whether both are the same chunks, not only equal ones.
    pub fn is_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::InMemory(left), Self::InMemory(right)) => Arc::ptr_eq(left, right),
            (Self::Stored(left), Self::Stored(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

impl From<Arc<[DataChunk]>> for SharedChunks {
    fn from(chunks: Arc<[DataChunk]>) -> Self {
        Self::InMemory(chunks)
    }
}

impl From<Vec<DataChunk>> for SharedChunks {
    fn from(chunks: Vec<DataChunk>) -> Self {
        Self::InMemory(chunks.into())
    }
}

/// Rows of fixed column types in chunks, shared by the copies of the statement holding
/// them.
#[derive(Clone, Debug)]
pub struct ColumnDataCollection {
    types: Vec<LogicalType>,
    chunks: SharedChunks,
}

impl ColumnDataCollection {
    /// A collection of `chunks`, whose columns have `types`.
    pub fn new(types: Vec<LogicalType>, chunks: Vec<DataChunk>) -> Self {
        Self {
            types,
            chunks: chunks.into(),
        }
    }

    /// A collection of `chunks` shared with their other holders.
    pub fn from_shared(types: Vec<LogicalType>, chunks: SharedChunks) -> Self {
        Self { types, chunks }
    }

    pub fn types(&self) -> &[LogicalType] {
        &self.types
    }

    pub fn chunks(&self) -> &SharedChunks {
        &self.chunks
    }

    /// The number of rows (`ColumnDataCollection::Count`).
    pub fn count(&self) -> usize {
        self.chunks.row_count()
    }

    /// The values of column `column`, row by row.
    fn column_values(&self, column: usize) -> roastedduck_common::Result<Vec<Value>> {
        let mut values = Vec::with_capacity(self.count());
        for chunk in self.chunks.iter() {
            let chunk = chunk?;
            let vector = chunk.column(column);
            values.extend((0..chunk.len()).map(|row| vector.get_value(row)));
        }
        Ok(values)
    }
}

impl PartialEq for ColumnDataCollection {
    /// Same types and the same values in the same order (`ColumnDataCollection::ResultEquals`).
    fn eq(&self, other: &Self) -> bool {
        self.types == other.types
            && self.count() == other.count()
            && (0..self.types.len()).all(|column| {
                // Rows that cannot be read are equal to none.
                match (self.column_values(column), other.column_values(column)) {
                    (Ok(left), Ok(right)) => left == right,
                    _ => false,
                }
            })
    }
}

impl fmt::Display for ColumnDataCollection {
    /// `ColumnDataCollection::ToString`: a header, then every chunk as
    /// `DataChunk::ToString` prints it (the scanned vectors are flat).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "ColumnDataCollection - [{} Chunks, {} Rows]",
            self.chunks.chunk_count(),
            self.count()
        )?;
        let mut row_count = 0;
        for (chunk_idx, chunk) in self.chunks.iter().enumerate() {
            let chunk = chunk.map_err(|_| fmt::Error)?;
            let size = chunk.len();
            writeln!(f, "Chunk {chunk_idx} - [Rows {row_count} - {}]", row_count + size)?;
            writeln!(f, "Chunk - [{} Columns]", self.types.len())?;
            for (column, ty) in self.types.iter().enumerate() {
                let vector = chunk.column(column);
                let values = (0..size)
                    .map(|row| vector.get_value(row).to_varchar().map_err(|_| fmt::Error))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                writeln!(f, "- FLAT {ty}: {size} = [ {}]", values.join(", "))?;
            }
            row_count += size;
        }
        Ok(())
    }
}

impl SerializeObject for ColumnDataCollection {
    /// `ColumnDataCollection::Serialize`: the types, then the values column by column.
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        let values: Vec<Vec<Value>> = (0..self.types.len())
            .map(|column| self.column_values(column))
            .collect::<roastedduck_common::Result<_>>()
            .map_err(|error| roastedduck_serde::Error::serialization(error.to_string()))?;
        serializer.write_property(100, "types", &self.types)?;
        serializer.write_property(101, "values", &values)
    }
}

impl DeserializeObject for ColumnDataCollection {
    /// `ColumnDataCollection::Deserialize`: the rows in chunks of `STANDARD_VECTOR_SIZE`.
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let types: Vec<LogicalType> = deserializer.read_property(100, "types")?;
        let values: Vec<Vec<Value>> = deserializer.read_property(101, "values")?;
        let rows = values.first().map_or(0, Vec::len);
        if types.len() != values.len() || values.iter().any(|column| column.len() != rows) {
            return Err(roastedduck_serde::Error::serialization(
                "Inconsistent column collection dimensions",
            ));
        }
        let mut chunks = Vec::new();
        for start in (0..rows).step_by(STANDARD_VECTOR_SIZE) {
            let count = (rows - start).min(STANDARD_VECTOR_SIZE);
            let mut columns = Vec::with_capacity(types.len());
            for (ty, column_values) in types.iter().zip(&values) {
                let mut vector = Vector::flat(ty.clone(), count);
                for (row, value) in column_values[start..start + count].iter().enumerate() {
                    vector
                        .set_value(row, value)
                        .map_err(|error| roastedduck_serde::Error::serialization(error.to_string()))?;
                }
                columns.push(vector);
            }
            chunks.push(DataChunk::new(columns, count));
        }
        Ok(Self::new(types, chunks))
    }
}

roastedduck_serde::impl_pointee_serde!(ColumnDataCollection);
