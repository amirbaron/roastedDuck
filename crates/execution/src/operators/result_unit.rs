//! What a streaming result hands to its client at a time (DuckDB's `ResultUnit` and
//! `ResultFormat`): the query's own chunks, or units in the client's format, which the threads of
//! the query make in parallel.

use std::any::Any;
use std::fmt::Debug;

use roastedduck_common::Result;
use roastedduck_types::{DataChunk, LogicalType};

/// The form a client wants the rows of a streaming result in.
pub trait ResultFormat: Debug + Send + Sync {
    /// Makes the units of one thread of the query, whose rows have the columns `types`.
    fn writer(&self, types: &[LogicalType]) -> Box<dyn UnitWriter>;
}

/// Turns the chunks of one thread into units, in order.
pub trait UnitWriter: Debug + Send {
    fn append(&mut self, chunk: &DataChunk) -> Result<()>;

    /// The next unit that is complete.
    fn next_complete(&mut self) -> Option<FormattedUnit>;

    /// The next unit, complete or not; `None` once the writer has no rows left.
    fn flush(&mut self) -> Result<Option<FormattedUnit>>;
}

/// A unit in a client's format.
#[derive(Debug)]
pub struct FormattedUnit {
    pub payload: Box<dyn Any + Send>,
    /// What the unit counts against the size of the buffer.
    pub bytes: usize,
}

#[derive(Debug)]
pub enum ResultUnit {
    Chunk(DataChunk),
    Formatted(FormattedUnit),
}

impl ResultUnit {
    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Chunk(chunk) => chunk.allocation_size(),
            Self::Formatted(unit) => unit.bytes,
        }
    }
}
