//! The values of window frames in order, for quantiles over frames (DuckDB's
//! `WindowQuantileState`: a skip list per thread or a `QuantileSortTree`).

use std::any::Any;
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::OnceLock;

use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::{WindowFrame, WindowPartitionInput, rows_not_in};
use roastedduck_types::ValidityMask;

use crate::aggregate::stored::StoredKind;

/// The state of a thread that `WindowAggregate::thread_state` made.
pub(super) fn thread_state<T: 'static>(state: &mut (dyn Any + Send)) -> Result<&mut T> {
    state
        .downcast_mut()
        .ok_or_else(|| Error::internal("window aggregate with the state of another one"))
}

/// The argument of an aggregate in the rows of a window partition.
pub(super) struct FrameValues<'a, K: StoredKind> {
    values: K::Input<'a>,
    filter: &'a ValidityMask,
    count: usize,
}

impl<'a, K: StoredKind> FrameValues<'a, K> {
    pub(super) fn new(partition: &WindowPartitionInput<'a>) -> Result<Self> {
        let argument = partition
            .inputs
            .first()
            .ok_or_else(|| Error::internal("window aggregate without its argument"))?;
        if u32::try_from(partition.count).is_err() {
            return Err(Error::out_of_range("Too many rows in a window partition"));
        }
        Ok(Self {
            values: K::prepare(argument, partition.count)?,
            filter: partition.filter_mask,
            count: partition.count,
        })
    }

    /// The value of row `row`, unless it is NULL or FILTER drops the row.
    #[inline]
    pub(super) fn get(&self, row: usize) -> Option<K::Ref<'_>> {
        if self.filter.is_valid(row) {
            K::get(&self.values, row)
        } else {
            None
        }
    }

    /// The order of the values of two rows, and of the rows if they have the same.
    fn compare(&self, row: u32, other: u32) -> Ordering {
        match (self.get(row as usize), self.get(other as usize)) {
            (Some(value), Some(other_value)) => K::cmp(value, other_value).then(row.cmp(&other)),
            _ => row.cmp(&other),
        }
    }
}

/// The frames of at most this many rows whose values a thread keeps in order itself.
const MAX_SORTED_ROWS: usize = 4096;

/// Whether so many rows are in only one of the frames `last` and `frames` that following the
/// change is no less work than starting over.
pub(super) fn is_new_frame(last: &[WindowFrame], frames: &[WindowFrame]) -> bool {
    let mut changed = 0;
    rows_not_in(last, frames, |rows| changed += rows.len());
    rows_not_in(frames, last, |rows| changed += rows.len());
    changed > width(frames) / 8
}

/// The number of rows in `frames`.
pub(super) fn width(frames: &[WindowFrame]) -> usize {
    frames.iter().map(|frame| frame.rows().len()).sum()
}

/// The values of a thread's frame in order.
#[derive(Debug, Default)]
pub(super) struct SortedFrame {
    rows: Vec<u32>,
    frames: Vec<WindowFrame>,
    /// The rows of all frames that had too little in common with the one before.
    sorted: usize,
}

impl SortedFrame {
    /// Goes on to the next frame.
    fn move_to<K: StoredKind>(&mut self, partition: &FrameValues<'_, K>, frames: &[WindowFrame]) {
        let sorted = &mut self.rows;
        if is_new_frame(&self.frames, frames) {
            sorted.clear();
            let rows = frames.iter().flat_map(|frame| frame.rows());
            sorted.extend(
                rows.filter(|&row| partition.get(row).is_some())
                    .map(|row| row as u32),
            );
            sorted.sort_unstable_by(|&a, &b| partition.compare(a, b));
            self.sorted += width(frames);
        } else {
            rows_not_in(&self.frames, frames, |rows| {
                for row in rows {
                    if let Ok(position) =
                        sorted.binary_search_by(|&other| partition.compare(other, row as u32))
                    {
                        sorted.remove(position);
                    }
                }
            });
            rows_not_in(frames, &self.frames, |rows| {
                for row in rows.filter(|&row| partition.get(row).is_some()) {
                    let position =
                        sorted.partition_point(|&other| partition.compare(other, row as u32).is_lt());
                    sorted.insert(position, row as u32);
                }
            });
        }
        self.frames.clear();
        self.frames.extend_from_slice(frames);
    }
}

/// 64 rows of a [`Level`].
#[derive(Clone, Copy, Debug, Default)]
struct Bits {
    bits: u64,
    /// The ones in the rows before.
    ones: u32,
}

/// One bit of the rank of every row.
#[derive(Debug)]
struct Level {
    bits: Vec<Bits>,
    zeros: usize,
}

impl Level {
    /// Notes bit `bit` of `ranks`, and puts those that have it behind those that have not.
    fn new(ranks: &mut Vec<u32>, bit: u32, scratch: &mut Vec<u32>) -> Self {
        let mut bits = Vec::with_capacity(ranks.len() / 64 + 1);
        let mut ones = 0;
        scratch.clear();
        let mut zeros = 0;
        for start in (0..=ranks.len()).step_by(64) {
            let mut word = 0;
            for offset in 0..(ranks.len() - start).min(64) {
                let rank = ranks[start + offset];
                if rank >> bit & 1 == 1 {
                    word |= 1 << offset;
                    scratch.push(rank);
                } else {
                    ranks[zeros] = rank;
                    zeros += 1;
                }
            }
            bits.push(Bits { bits: word, ones });
            ones += word.count_ones();
        }
        ranks.truncate(zeros);
        ranks.extend_from_slice(scratch);
        Self { bits, zeros }
    }

    /// The ones in the first `count` rows.
    #[inline]
    fn ones_before(&self, count: usize) -> usize {
        let bits = self.bits[count / 64];
        bits.ones as usize + (bits.bits & ((1 << (count % 64)) - 1)).count_ones() as usize
    }
}

/// The order of all values of a partition, in a form that has the k-th smallest value of any
/// frame at hand (a wavelet matrix of the ranks of the rows).
#[derive(Debug)]
pub(super) struct RankTree {
    /// The rows with a value, by its rank.
    rows: Vec<u32>,
    /// How many rows have a value before each row, unless all have one.
    values_before: Option<Vec<u32>>,
    /// The bits of the ranks from the highest one on. The rows are in the order of their
    /// higher bits.
    levels: Vec<Level>,
}

impl RankTree {
    fn new<K: StoredKind>(partition: &FrameValues<'_, K>) -> Self {
        let mut values: Vec<(K::Ref<'_>, u32)> = (0..partition.count)
            .filter_map(|row| Some((partition.get(row)?, row as u32)))
            .collect();
        let values_before = (values.len() < partition.count).then(|| {
            let mut before = 0;
            let mut values_before = Vec::with_capacity(partition.count + 1);
            values_before.push(0);
            values_before.extend((0..partition.count).map(|row| {
                before += u32::from(partition.get(row).is_some());
                before
            }));
            values_before
        });
        values.sort_unstable_by(|(value, row), (other, other_row)| {
            K::cmp(*value, *other).then(row.cmp(other_row))
        });
        let rows: Vec<u32> = values.into_iter().map(|(_, row)| row).collect();
        let mut ranks = vec![0; rows.len()];
        for (rank, &row) in rows.iter().enumerate() {
            let position = values_before
                .as_ref()
                .map_or(row, |values_before| values_before[row as usize]);
            ranks[position as usize] = rank as u32;
        }
        let bits = usize::BITS - rows.len().saturating_sub(1).leading_zeros();
        let mut scratch = Vec::new();
        let levels = (0..bits)
            .rev()
            .map(|bit| Level::new(&mut ranks, bit, &mut scratch))
            .collect();
        Self {
            rows,
            values_before,
            levels,
        }
    }

    /// The positions of the values of `frame` among all values.
    fn values_in(&self, frame: WindowFrame) -> Range<usize> {
        let WindowFrame { start, end } = frame;
        self.values_before.as_ref().map_or(start..end, |values_before| {
            values_before[start] as usize..values_before[end] as usize
        })
    }

    /// The row whose value is the `position`-th smallest of those at the positions `ranges`.
    fn nth(&self, ranges: &[Range<usize>], mut position: usize) -> Option<u32> {
        let mut parts: [Range<usize>; 3] = Default::default();
        let parts = parts.get_mut(..ranges.len())?;
        parts.clone_from_slice(ranges);
        let mut rank = 0;
        for level in &self.levels {
            let mut ones: [Range<usize>; 3] = Default::default();
            let mut zeros = 0;
            for (ones, part) in ones.iter_mut().zip(&*parts) {
                *ones = level.ones_before(part.start)..level.ones_before(part.end);
                zeros += part.len() - ones.len();
            }
            let is_one = position >= zeros;
            rank = rank << 1 | usize::from(is_one);
            if is_one {
                position -= zeros;
            }
            for (part, ones) in parts.iter_mut().zip(ones) {
                *part = if is_one {
                    level.zeros + ones.start..level.zeros + ones.end
                } else {
                    part.start - ones.start..part.end - ones.end
                };
            }
        }
        self.rows.get(rank).copied()
    }
}

/// The values of a frame, any of which can be found by its place in their order.
pub(super) struct FrameOrder<'a, 'p, K: StoredKind> {
    partition: &'a FrameValues<'p, K>,
    count: usize,
    source: OrderSource<'a>,
}

enum OrderSource<'a> {
    Sorted(&'a [u32]),
    Tree(&'a RankTree, Vec<Range<usize>>),
}

impl<'a, 'p, K: StoredKind> FrameOrder<'a, 'p, K> {
    /// The values of the subframes `frames` of a row. `tree` is shared by the threads, `sorted`
    /// has the last frame of this one.
    ///
    /// Frames that are small and mostly the same as the one before are kept in order. If they
    /// are not, the thread that finds out makes the tree.
    pub(super) fn new(
        partition: &'a FrameValues<'p, K>,
        frames: &[WindowFrame],
        tree: &'a OnceLock<RankTree>,
        sorted: &'a mut SortedFrame,
    ) -> Self {
        let needs_tree = width(frames) > MAX_SORTED_ROWS || sorted.sorted > partition.count;
        let tree = tree
            .get()
            .or_else(|| needs_tree.then(|| tree.get_or_init(|| RankTree::new(partition))));
        if let Some(tree) = tree {
            let ranges: Vec<Range<usize>> = frames.iter().map(|&frame| tree.values_in(frame)).collect();
            return Self {
                partition,
                count: ranges.iter().map(Range::len).sum(),
                source: OrderSource::Tree(tree, ranges),
            };
        }
        sorted.move_to(partition, frames);
        Self {
            partition,
            count: sorted.rows.len(),
            source: OrderSource::Sorted(&sorted.rows),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.count
    }

    /// The `position`-th smallest value.
    pub(super) fn nth(&self, position: usize) -> Result<K::Ref<'_>> {
        let row = match &self.source {
            OrderSource::Sorted(rows) => rows.get(position).copied(),
            OrderSource::Tree(tree, ranges) => tree.nth(ranges, position),
        };
        row.and_then(|row| self.partition.get(row as usize))
            .ok_or_else(|| Error::internal("quantile outside of its frame"))
    }
}

#[cfg(test)]
mod tests {
    use roastedduck_types::{LogicalType, Vector};

    use super::*;
    use crate::aggregate::stored::Fixed;

    /// Pseudo-random numbers below `end`.
    fn numbers(end: usize) -> impl FnMut() -> usize {
        let mut state = 7u64;
        move || {
            state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            (state >> 33) as usize % end
        }
    }

    /// Both orders of random frames of `count` rows, some of them NULL, are those of a sort.
    fn check_orders(count: usize, null_every: usize) {
        let mut number = numbers(1000);
        let mut values = Vector::flat(LogicalType::BIGINT, count);
        for row in 0..count {
            match number() {
                number if number % null_every == 0 => values.set_null(row),
                number => values.values_mut::<i64>()[row] = number as i64 % 50,
            }
        }
        let inputs = [values];
        let filter_mask = ValidityMask::all_valid();
        let partition = FrameValues::<Fixed<i64>>::new(&WindowPartitionInput {
            inputs: &inputs,
            count,
            filter_mask: &filter_mask,
        })
        .unwrap();
        let tree = OnceLock::new();
        tree.get_or_init(|| RankTree::new(&partition));
        let mut sorted = SortedFrame::default();
        let mut number = numbers(count + 1);
        for step in 0..200 {
            let mut ends = if step % 2 == 0 {
                let start = step * count / 200;
                let end = (start + count / 3).min(count);
                [
                    start,
                    start.midpoint(end),
                    (start.midpoint(end) + 1).min(end),
                    end,
                ]
            } else {
                [number(), number(), number(), number()]
            };
            ends.sort_unstable();
            let frames = [
                WindowFrame::new(ends[0], ends[1]),
                WindowFrame::new(ends[2], ends[3]),
            ];
            let rows = frames.iter().flat_map(|frame| frame.rows());
            let mut expected: Vec<i64> = rows.filter_map(|row| partition.get(row)).collect();
            expected.sort_unstable();
            let mut unused = SortedFrame::default();
            let no_tree = OnceLock::new();
            sorted.sorted = 0;
            for order in [
                FrameOrder::new(&partition, &frames, &tree, &mut unused),
                FrameOrder::new(&partition, &frames, &no_tree, &mut sorted),
            ] {
                let actual: Vec<i64> = (0..order.len()).map(|nth| order.nth(nth).unwrap()).collect();
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn frames_have_their_values_in_order() {
        for count in [1, 2, 3, 64, 65, 300] {
            check_orders(count, 7);
            check_orders(count, 1000);
        }
        check_orders(130, 1);
    }
}
