//! Aggregates with their own evaluation over the frames of a window (DuckDB's
//! `aggregate_window_batch_t` and `aggregate_wininit_t`).

use std::any::Any;
use std::ops::Range;

use roastedduck_common::Result;
use roastedduck_types::{ValidityMask, Vector};

use super::AggregateInput;

/// One subframe `[start, end)` of the rows of a window partition (DuckDB's `FrameBounds`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WindowFrame {
    pub start: usize,
    pub end: usize,
}

impl WindowFrame {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn rows(self) -> Range<usize> {
        self.start..self.end
    }
}

/// Calls `visit` with the rows of `frames` that are not in `others`, as ranges. Both are the
/// subframes of a row: in order, and without common rows.
pub fn rows_not_in(frames: &[WindowFrame], others: &[WindowFrame], mut visit: impl FnMut(Range<usize>)) {
    for frame in frames {
        let mut start = frame.start;
        for other in others.iter().filter(|other| other.start < other.end) {
            if other.start >= frame.end {
                break;
            }
            if other.start > start {
                visit(start..other.start);
            }
            start = start.max(other.end);
        }
        if start < frame.end {
            visit(start..frame.end);
        }
    }
}

/// The frames of consecutive rows (DuckDB's `SubFrames` for each of them): in every row the
/// same number of subframes, which are in order and have no common rows.
#[derive(Clone, Debug)]
pub struct WindowFrames {
    frames: Vec<WindowFrame>,
    per_row: usize,
}

impl WindowFrames {
    /// No rows, with room for `rows` of them, which have `per_row` subframes each.
    pub fn with_capacity(rows: usize, per_row: usize) -> Self {
        Self {
            frames: Vec::with_capacity(rows * per_row),
            per_row: per_row.max(1),
        }
    }

    /// Adds the subframes of the next row.
    pub fn push(&mut self, frames: &[WindowFrame]) {
        debug_assert_eq!(frames.len(), self.per_row);
        self.frames.extend_from_slice(frames);
    }

    /// The subframes of each row.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[WindowFrame]> {
        self.frames.chunks_exact(self.per_row)
    }
}

/// A window partition as seen by a [`WindowAggregate`] (DuckDB's `WindowPartitionInput`).
#[derive(Clone, Copy, Debug)]
pub struct WindowPartitionInput<'a> {
    /// The argument columns, one flat vector per argument holding every row.
    pub inputs: &'a [Vector],
    /// Rows in the partition data.
    pub count: usize,
    /// Rows that pass the aggregate's `FILTER` clause.
    pub filter_mask: &'a ValidityMask,
}

/// What a [`WindowAggregate`] keeps between calls.
#[derive(Debug)]
pub struct WindowStates<'a> {
    /// From [`WindowAggregate::partition_state`]; shared by the threads.
    pub partition: &'a (dyn Any + Send + Sync),
    /// From [`WindowAggregate::thread_state`].
    pub thread: &'a mut (dyn Any + Send),
}

/// A custom windowed evaluation of an aggregate.
pub trait WindowAggregate: Send + Sync {
    /// A new state for a partition.
    fn partition_state(&self) -> Box<dyn Any + Send + Sync> {
        Box::new(())
    }

    /// A new state for a thread that evaluates rows of a partition.
    fn thread_state(&self) -> Box<dyn Any + Send> {
        Box::new(())
    }

    /// Computes the aggregate over the frames of every row of `frames` into the same row of
    /// `result`.
    fn evaluate(
        &self,
        input: AggregateInput<'_>,
        partition: &WindowPartitionInput<'_>,
        states: WindowStates<'_>,
        frames: &WindowFrames,
        result: &mut Vector,
    ) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn difference(frames: &[(usize, usize)], others: &[(usize, usize)]) -> Vec<Range<usize>> {
        let [frames, others] = [frames, others].map(|frames| {
            let frames = frames.iter().map(|&(start, end)| WindowFrame::new(start, end));
            frames.collect::<Vec<_>>()
        });
        let mut ranges = Vec::new();
        rows_not_in(&frames, &others, |rows| ranges.push(rows));
        ranges
    }

    #[test]
    fn rows_that_a_frame_has_and_another_has_not() {
        assert_eq!(difference(&[(2, 9)], &[]), [2..9]);
        assert_eq!(difference(&[(2, 9)], &[(3, 10)]), [2..3]);
        assert_eq!(difference(&[(3, 10)], &[(2, 9)]), [9..10]);
        assert_eq!(difference(&[(2, 9)], &[(9, 12)]), [2..9]);
        assert_eq!(difference(&[(2, 9)], &[(0, 20)]), []);
        assert_eq!(difference(&[(0, 4), (5, 9)], &[(1, 5), (6, 10)]), [0..1, 5..6]);
        assert_eq!(
            difference(&[(0, 9)], &[(1, 2), (4, 4), (6, 7)]),
            [0..1, 2..6, 7..9]
        );
        assert_eq!(difference(&[(4, 4)], &[(1, 2)]), []);
    }
}
