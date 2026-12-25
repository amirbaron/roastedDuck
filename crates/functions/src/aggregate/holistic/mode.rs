//! `mode` and `entropy` (DuckDB's `mode.cpp`): frequency counts per distinct value.
//!
//! `mode` returns the most frequent value, ties broken by first occurrence. Over the frames of
//! a window, it keeps the counts of a row's frame for the next row. `entropy` sums
//! `p * log2(1 / p)` over the distinct values; DuckDB iterates a hash map, so the summation
//! order (and thus the last bits of the result) may differ.

use std::any::Any;
use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_function::aggregate::{
    Aggregate, AggregateInput, AggregateOps, States, Typed, WindowAggregate, WindowFrame, WindowFrames,
    WindowPartitionInput, WindowStates, rows_not_in,
};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData, NullHandling};
use roastedduck_types::{Interval, LogicalType, PhysicalType, Vector};

use super::frame::{FrameValues, thread_state};
use crate::aggregate::stored::{Bytes, Fixed, OrdKey, SortKey, StoredKind};

/// Occurrences of a value and the position of its first occurrence (`ModeAttr`).
#[derive(Clone, Copy, Debug)]
struct ModeAttr {
    count: u64,
    first_row: u64,
}

/// Value frequencies plus the number of values seen (`ModeState`).
struct ModeState<K: StoredKind> {
    frequencies: Option<BTreeMap<OrdKey<K>, ModeAttr>>,
    count: u64,
}

impl<K: StoredKind> ModeState<K> {
    fn add(&mut self, value: K::Ref<'_>, times: u64) {
        let count = self.count;
        let attr = self
            .frequencies
            .get_or_insert_with(BTreeMap::new)
            .entry(OrdKey(K::to_owned(value)))
            .or_insert(ModeAttr {
                count: 0,
                first_row: u64::MAX,
            });
        attr.count += times;
        attr.first_row = attr.first_row.min(count);
        self.count += times;
    }

    fn merge(&mut self, source: &Self) {
        let Some(frequencies) = &source.frequencies else {
            return;
        };
        let target = self.frequencies.get_or_insert_with(BTreeMap::new);
        for (key, attr) in frequencies {
            let entry = target.entry(key.clone()).or_insert(ModeAttr {
                count: 0,
                first_row: u64::MAX,
            });
            entry.count += attr.count;
            entry.first_row = entry.first_row.min(attr.first_row);
        }
        self.count += source.count;
    }

    /// The most frequent value, ties broken by first occurrence (`ModeState::Scan`).
    fn mode(&self) -> Option<&K::Owned> {
        let frequencies = self.frequencies.as_ref()?;
        let mut best: Option<(&OrdKey<K>, &ModeAttr)> = None;
        for (key, attr) in frequencies {
            let better = best.is_none_or(|(_, best)| {
                attr.count > best.count || (attr.count == best.count && attr.first_row < best.first_row)
            });
            if better {
                best = Some((key, attr));
            }
        }
        best.map(|(key, _)| &key.0)
    }

    /// DuckDB's `FinalizeEntropy`.
    fn entropy(&self) -> f64 {
        let Some(frequencies) = &self.frequencies else {
            return 0.0;
        };
        let count = self.count as f64;
        frequencies.values().fold(0.0, |entropy, attr| {
            let occurrences = attr.count as f64;
            (occurrences / count).mul_add((count / occurrences).log2(), entropy)
        })
    }
}

/// Counts values; `ENTROPY` finalizes to the entropy instead of the mode.
struct Frequencies<K, const ENTROPY: bool>(PhantomData<fn() -> K>);

impl<K: StoredKind, const ENTROPY: bool> Aggregate for Frequencies<K, ENTROPY> {
    type State = ModeState<K>;

    fn initialize(&self) -> Self::State {
        ModeState {
            frequencies: None,
            count: 0,
        }
    }

    fn update(
        &self,
        inputs: &[Vector],
        _: AggregateInput<'_>,
        states: &mut States<'_, Self::State>,
        count: usize,
    ) -> Result<()> {
        let input = &inputs[0];
        let values = K::prepare(input, count)?;
        if input.is_constant()
            && let Some(state) = states.as_single()
        {
            if let Some(value) = K::get(&values, 0) {
                state.add(value, count as u64);
            }
            return Ok(());
        }
        for row in 0..count {
            if let Some(value) = K::get(&values, row) {
                states.get(row).add(value, 1);
            }
        }
        Ok(())
    }

    fn combine(&self, source: &Self::State, target: &mut Self::State, _: AggregateInput<'_>) -> Result<()> {
        target.merge(source);
        Ok(())
    }

    fn finalize(
        &self,
        state: &mut Self::State,
        _: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        if ENTROPY {
            result.values_mut::<f64>()[row] = state.entropy();
            return Ok(());
        }
        if let Some(value) = state.mode() {
            K::write(value, result, row)
        } else {
            result.set_null(row);
            Ok(())
        }
    }

    fn window(&self) -> Option<&dyn WindowAggregate> {
        (!ENTROPY && K::READS_IN_PLACE).then_some(self)
    }
}

/// A value of a frame.
#[derive(Clone, Copy, Debug)]
struct FrameCount {
    hash: u64,
    /// A row that has the value.
    row: usize,
    count: usize,
}

/// How often each value occurs in a frame (the part of `ModeState` that `ModeFunction::Window`
/// uses): a hash table whose values are those of rows of the partition.
#[derive(Debug, Default)]
struct FrameCounts {
    /// Positions in `values`, or [`FrameCounts::EMPTY`].
    buckets: Vec<u32>,
    /// The values of the frame, and some that have left it.
    values: Vec<FrameCount>,
    /// The values of the frame.
    distinct: usize,
    /// No value occurs more often than this.
    highest: usize,
    /// The position of the only value that occurs that often, if known, and a row with it.
    mode: Option<(usize, usize)>,
    /// The frame.
    frames: Vec<WindowFrame>,
}

impl FrameCounts {
    const EMPTY: u32 = u32::MAX;

    fn clear(&mut self) {
        if self.values.len() < self.buckets.len() / 16 {
            // The next frames probably have as few values.
            self.buckets.truncate(self.buckets.len() / 4);
        }
        self.buckets.fill(Self::EMPTY);
        self.values.clear();
        self.distinct = 0;
        self.highest = 0;
        self.mode = None;
    }

    fn grow(&mut self) {
        let size = (self.buckets.len() * 2).max(64);
        self.buckets.clear();
        self.buckets.resize(size, Self::EMPTY);
        for (position, value) in self.values.iter().enumerate() {
            let mut bucket = value.hash as usize & (size - 1);
            while self.buckets[bucket] != Self::EMPTY {
                bucket = (bucket + 1) & (size - 1);
            }
            self.buckets[bucket] = position as u32;
        }
    }

    /// The position in `values` of `value`, which row `row` has.
    fn find<K: StoredKind>(&mut self, partition: &FrameValues<'_, K>, value: K::Ref<'_>, row: usize) -> usize {
        if self.values.len() * 2 >= self.buckets.len() {
            self.grow();
        }
        let hash = K::hash(value);
        let mask = self.buckets.len() - 1;
        let mut bucket = hash as usize & mask;
        while let Some(found) = self.values.get(self.buckets[bucket] as usize) {
            if found.hash == hash && partition.get(found.row).is_some_and(|other| K::cmp(value, other).is_eq()) {
                return self.buckets[bucket] as usize;
            }
            bucket = (bucket + 1) & mask;
        }
        let position = self.values.len();
        self.buckets[bucket] = position as u32;
        self.values.push(FrameCount { hash, row, count: 0 });
        position
    }

    /// `ModeAdd`.
    fn add<K: StoredKind>(&mut self, partition: &FrameValues<'_, K>, row: usize) {
        let Some(value) = partition.get(row) else {
            return;
        };
        let position = self.find(partition, value, row);
        let count = &mut self.values[position].count;
        *count += 1;
        self.distinct += usize::from(*count == 1);
        if *count > self.highest {
            self.highest = *count;
            self.mode = Some((position, row));
        } else if *count == self.highest {
            self.mode = None;
        }
    }

    /// `ModeRm`.
    fn remove<K: StoredKind>(&mut self, partition: &FrameValues<'_, K>, row: usize) {
        let Some(value) = partition.get(row) else {
            return;
        };
        let position = self.find(partition, value, row);
        let count = &mut self.values[position].count;
        *count = count.saturating_sub(1);
        self.distinct -= usize::from(*count == 0);
        if self.mode.is_some_and(|(mode, _)| mode == position) {
            self.mode = None;
        }
    }

    /// Goes on to the next frame.
    fn move_to<K: StoredKind>(&mut self, partition: &FrameValues<'_, K>, frames: &[WindowFrame]) {
        let overlaps = match (&self.frames[..], frames) {
            ([first, .., last], [next_first, .., next_last]) => {
                last.end > next_first.start && next_last.end > first.start
            }
            ([frame], [next]) => frame.end > next.start && next.end > frame.start,
            _ => false,
        };
        if overlaps && self.distinct > self.values.len() / 4 {
            let previous = std::mem::take(&mut self.frames);
            rows_not_in(&previous, frames, |rows| {
                rows.for_each(|row| self.remove(partition, row));
            });
            rows_not_in(frames, &previous, |rows| rows.for_each(|row| self.add(partition, row)));
            self.frames = previous;
        } else {
            self.clear();
            for frame in frames {
                frame.rows().for_each(|row| self.add(partition, row));
            }
        }
        self.frames.clear();
        self.frames.extend_from_slice(frames);
    }

    /// The row of the frame whose value is the most frequent one, the first of several
    /// (`ScanFrames`).
    fn mode<K: StoredKind>(&mut self, partition: &FrameValues<'_, K>) -> Option<usize> {
        if let Some((_, row)) = self.mode {
            return Some(row);
        }
        self.highest = self.values.iter().map(|value| value.count).max()?;
        if self.highest == 0 {
            return None;
        }
        let mut most_frequent = self.values.iter().enumerate();
        let mut most_frequent = most_frequent
            .by_ref()
            .filter(|(_, value)| value.count == self.highest)
            .map(|(position, value)| (position, value.row));
        let only = most_frequent.next().filter(|_| most_frequent.next().is_none());
        self.mode = if only.is_some() {
            only
        } else {
            let frames = std::mem::take(&mut self.frames);
            let first = frames.iter().flat_map(|frame| frame.rows()).find_map(|row| {
                let position = self.find(partition, partition.get(row)?, row);
                (self.values[position].count == self.highest).then_some((position, row))
            });
            self.frames = frames;
            first
        };
        self.mode.map(|(_, row)| row)
    }
}

impl<K: StoredKind, const ENTROPY: bool> WindowAggregate for Frequencies<K, ENTROPY> {
    fn thread_state(&self) -> Box<dyn Any + Send> {
        Box::new(FrameCounts::default())
    }

    fn evaluate(
        &self,
        _: AggregateInput<'_>,
        partition: &WindowPartitionInput<'_>,
        states: WindowStates<'_>,
        frames: &WindowFrames,
        result: &mut Vector,
    ) -> Result<()> {
        let counts = thread_state::<FrameCounts>(states.thread)?;
        let partition = FrameValues::<K>::new(partition)?;
        for (row, frames) in frames.rows().enumerate() {
            counts.move_to(&partition, frames);
            match counts.mode(&partition).and_then(|row| partition.get(row)) {
                Some(value) => K::write_ref(value, result, row)?,
                None => result.set_null(row),
            }
        }
        Ok(())
    }
}

fn ops<K: StoredKind, const ENTROPY: bool>() -> Arc<dyn AggregateOps> {
    Arc::new(Typed(Frequencies::<K, ENTROPY>(PhantomData)))
}

/// DuckDB's `GetModeAggregate` type dispatch.
fn mode_ops(ty: &LogicalType) -> Arc<dyn AggregateOps> {
    use PhysicalType as P;
    match ty.physical_type() {
        P::Int8 => ops::<Fixed<i8>, false>(),
        P::UInt8 => ops::<Fixed<u8>, false>(),
        P::Int16 => ops::<Fixed<i16>, false>(),
        P::UInt16 => ops::<Fixed<u16>, false>(),
        P::Int32 => ops::<Fixed<i32>, false>(),
        P::UInt32 => ops::<Fixed<u32>, false>(),
        P::Int64 => ops::<Fixed<i64>, false>(),
        P::UInt64 => ops::<Fixed<u64>, false>(),
        P::Int128 => ops::<Fixed<i128>, false>(),
        P::UInt128 => ops::<Fixed<u128>, false>(),
        P::Float => ops::<Fixed<f32>, false>(),
        P::Double => ops::<Fixed<f64>, false>(),
        P::Interval => ops::<Fixed<Interval>, false>(),
        P::Varchar => ops::<Bytes, false>(),
        _ => ops::<SortKey<false>, false>(),
    }
}

/// DuckDB's `GetEntropyFunction` type dispatch.
fn entropy_ops(ty: &LogicalType) -> Arc<dyn AggregateOps> {
    use PhysicalType as P;
    match ty.physical_type() {
        P::UInt16 => ops::<Fixed<u16>, true>(),
        P::UInt32 => ops::<Fixed<u32>, true>(),
        P::UInt64 => ops::<Fixed<u64>, true>(),
        P::Int16 => ops::<Fixed<i16>, true>(),
        P::Int32 => ops::<Fixed<i32>, true>(),
        P::Int64 => ops::<Fixed<i64>, true>(),
        P::Float => ops::<Fixed<f32>, true>(),
        P::Double => ops::<Fixed<f64>, true>(),
        P::Varchar => ops::<Bytes, true>(),
        _ => ops::<SortKey<false>, true>(),
    }
}

#[allow(clippy::unnecessary_wraps, reason = "the signature of a bind callback")]
fn bind_mode(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let ty = input.argument_types[0].clone();
    function.frequency = Some(roastedduck_function::aggregate::FrequencyAggregate::Mode);
    function.ops = mode_ops(&ty);
    function.clear_catalog_entry();
    function.arguments = vec![ty.clone()];
    function.return_type = ty;
    Ok(None)
}

#[allow(clippy::unnecessary_wraps, reason = "the signature of a bind callback")]
fn bind_entropy(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let ty = input.argument_types[0].clone();
    function.frequency = Some(roastedduck_function::aggregate::FrequencyAggregate::Entropy);
    function.ops = entropy_ops(&ty);
    function.clear_catalog_entry();
    function.arguments = vec![ty];
    function.return_type = LogicalType::DOUBLE;
    function.null_handling = NullHandling::Special;
    Ok(None)
}

/// `mode(ANY) -> ANY`.
pub fn mode_functions() -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        "mode",
        AggregateFunction::unbound(vec![LogicalType::ANY], LogicalType::ANY, bind_mode),
    )
    .renamed("mode")
}

/// `entropy(ANY) -> DOUBLE`.
pub fn entropy_functions() -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        "entropy",
        // 2.0.1 `GetEntropyFunction`: `NOT_ORDER_DEPENDENT`, so an ORDER BY is dropped.
        AggregateFunction::unbound(vec![LogicalType::ANY], LogicalType::DOUBLE, bind_entropy).order_independent(),
    )
    .renamed("entropy")
}
