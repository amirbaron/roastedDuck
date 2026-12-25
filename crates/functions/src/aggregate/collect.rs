//! Rows collected by an aggregate state without copying them (the role of DuckDB's
//! `LinkedList` of `ListSegment`s in `list_segment.cpp`).
//!
//! Input vectors are reference counted, so a state keeps the chunks it took rows from and
//! the selected row numbers; the values are copied once, when the result is built.

use std::collections::HashMap;
use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_types::kernels::scatter;
use roastedduck_types::{SelectionVector, Vector};

/// Rows of one vector, in insertion order.
#[derive(Clone, Debug)]
enum Rows {
    /// `count` consecutive rows: a group with one row in a chunk, or a chunk with one group.
    Run {
        first: u32,
        count: u32,
    },
    Any(Vec<u32>),
}

impl Rows {
    /// Appends `row` and returns the bytes that takes.
    fn push(&mut self, row: u32) -> usize {
        let before = self.size();
        match self {
            Self::Run { first, count } if *first + *count == row => *count += 1,
            Self::Run { first, count } => {
                let mut rows = Vec::with_capacity(2 * (*count as usize + 1));
                rows.extend(*first..*first + *count);
                rows.push(row);
                *self = Self::Any(rows);
            }
            Self::Any(rows) => rows.push(row),
        }
        self.size() - before
    }

    fn len(&self) -> usize {
        match self {
            Self::Run { count, .. } => *count as usize,
            Self::Any(rows) => rows.len(),
        }
    }

    fn append_to(&self, target: &mut Vec<u32>) {
        match self {
            Self::Run { first, count } => target.extend(*first..*first + *count),
            Self::Any(rows) => target.extend_from_slice(rows),
        }
    }

    /// The bytes of the row numbers. A run counts too: the result is built from its row numbers, so
    /// a state that repeats many runs has to meet the memory limit before that.
    fn size(&self) -> usize {
        let rows = match self {
            Self::Run { count, .. } => *count as usize,
            Self::Any(rows) => rows.capacity(),
        };
        rows * size_of::<u32>()
    }
}

type Segment = (Arc<Vector>, Rows);

/// The rows a state collected, in insertion order.
///
/// The methods that add rows return the bytes they allocated, for the state memory
/// ([`roastedduck_function::aggregate::AggregateInput::charge`]); the collected vectors
/// themselves are charged by the caller, once per input chunk.
#[derive(Clone, Debug, Default)]
pub(crate) struct RowCollection {
    /// Kept in the state: a small group is often in one chunk only.
    first: Option<Segment>,
    rest: Vec<Segment>,
    len: usize,
}

impl RowCollection {
    fn segments(&self) -> impl Iterator<Item = &Segment> {
        self.first.iter().chain(&self.rest)
    }

    /// Appends a segment and returns the bytes that takes.
    fn push_segment(&mut self, segment: Segment) -> usize {
        let before = self.rest.capacity();
        self.len += segment.1.len();
        let rows_bytes = segment.1.size();
        if self.first.is_none() {
            self.first = Some(segment);
        } else {
            self.rest.push(segment);
        }
        rows_bytes + (self.rest.capacity() - before) * size_of::<Segment>()
    }

    /// Appends row `row` of `vector` (logical row numbering of that vector).
    pub(crate) fn push(&mut self, vector: &Arc<Vector>, row: usize) -> usize {
        match self.rest.last_mut().or(self.first.as_mut()) {
            Some((last, rows)) if Arc::ptr_eq(last, vector) => {
                self.len += 1;
                rows.push(row as u32)
            }
            _ => self.push_segment((
                Arc::clone(vector),
                Rows::Run {
                    first: row as u32,
                    count: 1,
                },
            )),
        }
    }

    /// Appends rows `0..count` of `vector`.
    pub(crate) fn push_all(&mut self, vector: &Arc<Vector>, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        self.push_segment((
            Arc::clone(vector),
            Rows::Run {
                first: 0,
                count: count as u32,
            },
        ))
    }

    /// Appends every row of `other`.
    pub(crate) fn extend(&mut self, other: &Self) -> usize {
        other
            .segments()
            .map(|segment| self.push_segment(segment.clone()))
            .sum()
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies the rows into one vector if many small segments make them slow to read, for a
    /// state that is read again after every few rows (a running `list`).
    pub(crate) fn compact(&mut self) -> Result<()> {
        const MIN_SEGMENTS: usize = 32;
        const MIN_ROWS_PER_SEGMENT: usize = 64;
        let Some((vector, first)) = &self.first else {
            return Ok(());
        };
        let segments = self.rest.len();
        if segments < MIN_SEGMENTS || self.len - first.len() >= segments * MIN_ROWS_PER_SEGMENT {
            return Ok(());
        }
        let mut rows = Vector::flat(vector.logical_type().clone(), self.len);
        self.write_to(&mut rows, 0)?;
        let count = self.len;
        *self = Self::default();
        self.push_all(&Arc::new(rows), count);
        Ok(())
    }

    /// Copies the rows into `target` (flat, of the collected type) starting at row `offset`;
    /// `target` grows as needed.
    pub(crate) fn write_to(&self, target: &mut Vector, offset: usize) -> Result<()> {
        let mut writer = CollectionWriter::new(offset);
        writer.add(self);
        writer.write_to(target)
    }
}

/// Copies the rows of many collections one after the other. The rows all of them took from
/// one vector are copied together.
#[derive(Default)]
pub(crate) struct CollectionWriter {
    vectors: Vec<VectorRows>,
    /// The entry of each vector in `vectors`.
    entries: HashMap<*const Vector, usize>,
    /// The entry of the last segment: the next one is often in the same vector.
    last: usize,
    position: usize,
}

struct VectorRows {
    vector: Arc<Vector>,
    rows: Vec<u32>,
    /// The target row of each of `rows`.
    positions: Vec<u32>,
}

impl CollectionWriter {
    /// Writes the first collection at row `offset` of the target.
    pub(crate) fn new(offset: usize) -> Self {
        Self {
            position: offset,
            ..Self::default()
        }
    }

    /// The target row after the collections added so far.
    pub(crate) fn position(&self) -> usize {
        self.position
    }

    pub(crate) fn add(&mut self, collection: &RowCollection) {
        for (vector, rows) in collection.segments() {
            let known = self
                .vectors
                .get(self.last)
                .is_some_and(|last| Arc::ptr_eq(&last.vector, vector));
            if !known {
                self.last = *self.entries.entry(Arc::as_ptr(vector)).or_insert_with(|| {
                    self.vectors.push(VectorRows {
                        vector: Arc::clone(vector),
                        rows: Vec::new(),
                        positions: Vec::new(),
                    });
                    self.vectors.len() - 1
                });
            }
            let entry = &mut self.vectors[self.last];
            rows.append_to(&mut entry.rows);
            entry
                .positions
                .extend(self.position as u32..(self.position + rows.len()) as u32);
            self.position += rows.len();
        }
    }

    /// Copies the rows into `target`, which grows as needed.
    pub(crate) fn write_to(self, target: &mut Vector) -> Result<()> {
        if target.capacity() < self.position {
            target.resize(self.position.max(target.capacity() * 2));
        }
        for VectorRows {
            vector,
            rows,
            positions,
        } in self.vectors
        {
            scatter(&vector.slice(&SelectionVector::new(rows)), target, &positions)?;
        }
        Ok(())
    }
}
