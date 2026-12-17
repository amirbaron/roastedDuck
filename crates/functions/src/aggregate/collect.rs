//! Rows collected by an aggregate state without copying them (the role of DuckDB's
//! `LinkedList` of `ListSegment`s in `list_segment.cpp`).
//!
//! Input vectors are reference counted, so a state keeps the chunks it took rows from and
//! the selected row numbers; the values are copied once, when the result is built.

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_types::kernels::scatter;
use roastedduck_types::{SelectionVector, Vector};

type Segment = (Arc<Vector>, Vec<u32>);

/// The rows a state collected, in insertion order.
///
/// The methods that add rows return the bytes they allocated, for the state memory
/// ([`roastedduck_function::aggregate::AggregateInput::charge`]); the collected vectors
/// themselves are charged by the caller, once per input chunk.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowCollection {
    segments: Vec<Segment>,
    len: usize,
}

impl RowCollection {
    /// Bytes `segments` grew by since it had `before` capacity.
    fn segments_grown(&self, before: usize) -> usize {
        (self.segments.capacity() - before) * size_of::<Segment>()
    }

    /// Appends row `row` of `vector` (logical row numbering of that vector).
    pub(crate) fn push(&mut self, vector: &Arc<Vector>, row: usize) -> usize {
        let segments = self.segments.capacity();
        let rows_grown = match self.segments.last_mut() {
            Some((last, rows)) if Arc::ptr_eq(last, vector) => {
                let before = rows.capacity();
                rows.push(row as u32);
                rows.capacity() - before
            }
            _ => {
                self.segments.push((Arc::clone(vector), vec![row as u32]));
                1
            }
        };
        self.len += 1;
        rows_grown * size_of::<u32>() + self.segments_grown(segments)
    }

    /// Appends rows `0..count` of `vector`.
    pub(crate) fn push_all(&mut self, vector: &Arc<Vector>, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        let segments = self.segments.capacity();
        let rows: Vec<u32> = (0..count as u32).collect();
        let rows_bytes = rows.capacity() * size_of::<u32>();
        self.segments.push((Arc::clone(vector), rows));
        self.len += count;
        rows_bytes + self.segments_grown(segments)
    }

    /// Appends every row of `other`.
    pub(crate) fn extend(&mut self, other: &Self) -> usize {
        let segments = self.segments.capacity();
        let mut rows_bytes = 0;
        self.segments.extend(other.segments.iter().map(|(vector, rows)| {
            let rows = rows.clone();
            rows_bytes += rows.capacity() * size_of::<u32>();
            (Arc::clone(vector), rows)
        }));
        self.len += other.len;
        rows_bytes + self.segments_grown(segments)
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies the rows into `target` (flat, of the collected type) starting at row `offset`;
    /// `target` grows as needed.
    pub(crate) fn write_to(&self, target: &mut Vector, offset: usize) -> Result<()> {
        if target.capacity() < offset + self.len {
            target.resize((offset + self.len).max(target.capacity() * 2));
        }
        let mut position = offset;
        for (vector, rows) in &self.segments {
            let sliced = vector.slice(&SelectionVector::new(rows.clone()));
            let positions: Vec<u32> = (position..position + rows.len()).map(|p| p as u32).collect();
            scatter(&sliced, target, &positions)?;
            position += rows.len();
        }
        Ok(())
    }
}
