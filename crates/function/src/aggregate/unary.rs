//! Single-argument aggregates over fixed-width values (DuckDB's
//! `AggregateFunction::UnaryAggregate` with `UnaryScatterUpdate`/`UnaryUpdate`).

use std::alloc::Layout;
use std::fmt;
use std::marker::PhantomData;

use roastedduck_common::Result;
use roastedduck_types::{Gather, LogicalType, NativeType, Sel, Vector, VectorKind};

use super::state_export::no_state_export;
use super::{
    AggregateInput, AggregateOps, StateExport, StateImport, StateLayout, StatePtr, StateRuns, StateTypeInput,
    set_nulls, state_mut,
};

/// A single-argument aggregate written in safe Rust. NULL inputs are skipped.
pub trait UnaryAggregate: Send + Sync + 'static {
    type Input: NativeType;
    type State: Default + Send + 'static;
    type Output: NativeType;

    fn update(state: &mut Self::State, value: Self::Input) -> Result<()>;

    /// Adds every value of `values` in order, as many [`UnaryAggregate::update`] calls
    /// would; override with a loop that keeps the running value in registers (DuckDB's
    /// update loops vectorise) where the result cannot depend on the grouping, as for
    /// integer sums.
    fn update_values(state: &mut Self::State, values: &[Self::Input]) -> Result<()> {
        for &value in values {
            Self::update(state, value)?;
        }
        Ok(())
    }

    /// Adds values that are not next to each other, in order. The default moves them together for
    /// [`UnaryAggregate::update_values`]; override it where adding them one by one in a register
    /// is faster than that copy.
    fn update_iter(state: &mut Self::State, mut values: impl Iterator<Item = Self::Input>) -> Result<()> {
        const BLOCK: usize = 256;
        let Some(first) = values.next() else {
            return Ok(());
        };
        let mut block = [first; BLOCK];
        let mut len = 1;
        for value in values {
            if len == BLOCK {
                Self::update_values(state, &block)?;
                len = 0;
            }
            block[len] = value;
            len += 1;
        }
        Self::update_values(state, &block[..len])
    }

    /// Adds `value` `count` times; override when that can be done in O(1).
    fn update_repeated(state: &mut Self::State, value: Self::Input, count: usize) -> Result<()> {
        for _ in 0..count {
            Self::update(state, value)?;
        }
        Ok(())
    }

    fn combine(source: &Self::State, target: &mut Self::State) -> Result<()>;

    /// The result, or `None` for NULL.
    fn finalize(state: &Self::State) -> Result<Option<Self::Output>>;

    /// Like [`UnaryAggregate::finalize`], with access to the bind data.
    fn finalize_with(state: &Self::State, _input: AggregateInput<'_>) -> Result<Option<Self::Output>> {
        Self::finalize(state)
    }

    /// DuckDB 2.0.1's specialized `RepeatedCombine`: merges `source` into `target` `count`
    /// times; `None` when the aggregate has none.
    fn combine_repeated(_source: &Self::State, _target: &mut Self::State, _count: u64) -> Option<Result<()>> {
        None
    }

    /// DuckDB 2.0.1's state type (`get_state_type`); `None` when the state cannot be
    /// exported. See [`crate::aggregate::state_export`].
    fn state_type(_input: &StateTypeInput<'_>) -> Option<LogicalType> {
        None
    }

    /// Writes the states as values of the state type into `result`.
    fn export_states(_states: &StateExport<'_, Self::State>, _result: &mut Vector) -> Result<()> {
        Err(no_state_export())
    }

    /// Loads values of the state type into initialised states.
    fn import_states(_states: &mut StateImport<'_, Self::State>, _values: &Vector) -> Result<()> {
        Err(no_state_export())
    }
}

/// Implements the state export methods of an [`crate::aggregate::Aggregate`] whose state
/// is a primitive value (DuckDB's `HasPrimitiveLogicalType` states, exported as their
/// `PrimitiveToLogicalType`).
#[macro_export]
macro_rules! typed_primitive_state {
    ($state:ty) => {
        fn state_type(
            &self,
            _: &$crate::aggregate::StateTypeInput<'_>,
        ) -> Option<$crate::aggregate::StateLayout> {
            Some($crate::aggregate::StateLayout::new(
                <$state as $crate::aggregate::StateScalar>::LOGICAL_TYPE,
            ))
        }

        fn export_states(
            &self,
            states: &$crate::aggregate::StateExport<'_, $state>,
            _: $crate::aggregate::AggregateInput<'_>,
            result: &mut roastedduck_types::Vector,
        ) -> roastedduck_common::Result<()> {
            states.write(result, |state| *state);
            Ok(())
        }

        fn import_states(
            &self,
            states: &mut $crate::aggregate::StateImport<'_, $state>,
            _: $crate::aggregate::AggregateInput<'_>,
            values: &roastedduck_types::Vector,
        ) -> roastedduck_common::Result<()> {
            states.read(values, |state, value| *state = value);
            Ok(())
        }
    };
}

/// Implements the state export methods of [`UnaryAggregate`] or [`BinaryAggregate`]
/// through the state's [`crate::aggregate::ExportableState`].
#[macro_export]
macro_rules! exportable_state {
    () => {
        fn state_type(
            input: &$crate::aggregate::StateTypeInput<'_>,
        ) -> Option<roastedduck_types::LogicalType> {
            Some(<Self::State as $crate::aggregate::ExportableState>::state_type(input))
        }

        fn export_states(
            states: &$crate::aggregate::StateExport<'_, Self::State>,
            result: &mut roastedduck_types::Vector,
        ) -> roastedduck_common::Result<()> {
            $crate::aggregate::ExportableState::export(states, result)
        }

        fn import_states(
            states: &mut $crate::aggregate::StateImport<'_, Self::State>,
            values: &roastedduck_types::Vector,
        ) -> roastedduck_common::Result<()> {
            $crate::aggregate::ExportableState::import(states, values)
        }
    };
}

/// Adapts a [`UnaryAggregate`] to [`AggregateOps`].
pub struct Unary<A>(PhantomData<fn() -> A>);

impl<A> Default for Unary<A> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

impl<A> fmt::Debug for Unary<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(std::any::type_name::<A>())
    }
}

/// Adds `value(row)` for the rows of every run.
fn update_runs<A: UnaryAggregate>(runs: StateRuns<'_>, value: impl Fn(usize) -> A::Input) -> Result<()> {
    for (state, rows) in runs.iter() {
        // SAFETY: per the contract of `AggregateOps::update_runs` the state is initialised and
        // exclusive.
        let state = unsafe { state_mut::<A::State>(state) };
        A::update_iter(state, rows.iter().map(|&row| value(row as usize)))?;
    }
    Ok(())
}

impl<A: UnaryAggregate> AggregateOps for Unary<A> {
    fn state_layout(&self) -> Layout {
        Layout::new::<A::State>()
    }

    fn needs_destructor(&self) -> bool {
        std::mem::needs_drop::<A::State>()
    }

    unsafe fn initialize(&self, state: StatePtr) {
        // SAFETY: the caller provides memory with `A::State`'s layout.
        unsafe { state.as_ptr().cast::<A::State>().write(A::State::default()) };
    }

    unsafe fn update(
        &self,
        inputs: &[Vector],
        _: AggregateInput<'_>,
        states: &[StatePtr],
        count: usize,
    ) -> Result<()> {
        let flat = super::flat_inputs(inputs, || count);
        let inputs: &[Vector] = &flat;
        let values = inputs[0].unified::<A::Input>();
        let states = &states[..count];
        if values.validity.is_all_valid() {
            // `UnaryScatterLoop` without NULLs: no per-row validity or selection lookups.
            match values.sel {
                Sel::Identity => {
                    for (&state, &value) in states.iter().zip(&values.values[..count]) {
                        // SAFETY: per the trait contract each state is initialised and exclusive.
                        A::update(unsafe { state_mut(state) }, value)?;
                    }
                }
                Sel::Constant => {
                    let value = values.values[0];
                    for &state in states {
                        // SAFETY: as above.
                        A::update(unsafe { state_mut(state) }, value)?;
                    }
                }
                Sel::Indices(indices) => {
                    for (&state, &slot) in states.iter().zip(indices) {
                        // SAFETY: as above.
                        A::update(unsafe { state_mut(state) }, values.values[slot as usize])?;
                    }
                }
            }
            return Ok(());
        }
        if let (Sel::Identity, Some(words)) = (values.sel, values.validity.words()) {
            // Flat with NULLs: 64 rows per validity word (`UnaryScatterLoop` with
            // `ValidityMask::GetValidityEntry`); all-valid and all-NULL words skip the
            // per-row checks.
            for (block, (states, rows)) in states
                .chunks(64)
                .zip(values.values[..count].chunks(64))
                .enumerate()
            {
                let word = words.get(block).copied().unwrap_or(u64::MAX);
                if word == 0 {
                    continue;
                }
                for (bit, (&state, &value)) in states.iter().zip(rows).enumerate() {
                    if word == u64::MAX || word >> bit & 1 == 1 {
                        // SAFETY: per the trait contract each state is initialised and exclusive.
                        A::update(unsafe { state_mut(state) }, value)?;
                    }
                }
            }
            return Ok(());
        }
        for (row, &state) in states.iter().enumerate() {
            if let Some(value) = values.get(row) {
                // SAFETY: per the trait contract each state is initialised and exclusive.
                A::update(unsafe { state_mut(state) }, value)?;
            }
        }
        Ok(())
    }

    fn supports_update_runs(&self) -> bool {
        true
    }

    unsafe fn update_runs(
        &self,
        inputs: &[Vector],
        _: AggregateInput<'_>,
        runs: StateRuns<'_>,
    ) -> Result<()> {
        let flat = super::flat_inputs(inputs, || runs.count());
        let values = flat[0].unified::<A::Input>();
        if !values.validity.is_all_valid() {
            for (state, rows) in runs.iter() {
                // SAFETY: per the trait contract the state is initialised and exclusive.
                let state = unsafe { state_mut::<A::State>(state) };
                A::update_iter(state, rows.iter().filter_map(|&row| values.get(row as usize)))?;
            }
            return Ok(());
        }
        match values.sel {
            // SAFETY: the runs hold rows of the flat input (the caller's contract).
            Sel::Identity => update_runs::<A>(runs, |row| unsafe { *values.values.get_unchecked(row) }),
            // Not `update_repeated`, which may round differently.
            Sel::Constant => update_runs::<A>(runs, |_| values.values[0]),
            Sel::Indices(slots) => update_runs::<A>(runs, |row| {
                // SAFETY: the runs hold rows of the input, whose selection maps them to slots of
                // its data.
                unsafe { *values.values.get_unchecked(*slots.get_unchecked(row) as usize) }
            }),
        }
    }

    unsafe fn simple_update(
        &self,
        inputs: &[Vector],
        _: AggregateInput<'_>,
        state: StatePtr,
        count: usize,
    ) -> Result<()> {
        let flat = super::flat_inputs(inputs, || count);
        let inputs: &[Vector] = &flat;
        // SAFETY: per the trait contract the state is initialised and exclusive.
        let state = unsafe { state_mut::<A::State>(state) };
        let input = &inputs[0];
        if input.kind() == VectorKind::Constant {
            return match input.unified::<A::Input>().get(0) {
                Some(value) => A::update_repeated(state, value, count),
                None => Ok(()),
            };
        }
        let values = input.unified::<A::Input>();
        if values.validity.is_all_valid() {
            return match values.sel {
                Sel::Indices(indices) => {
                    A::update_iter(state, Gather::new(values.values, &indices[..count]).iter())
                }
                Sel::Constant => A::update_repeated(state, values.values[0], count),
                Sel::Identity => A::update_values(state, &values.values[..count]),
            };
        }
        if let (Sel::Identity, Some(words)) = (values.sel, values.validity.words()) {
            // Flat with NULLs: 64 rows per validity word, whose values that are not NULL are moved
            // together, because a branch per row costs more than the copy.
            for (block, rows) in values.values[..count].chunks(64).enumerate() {
                let word = words.get(block).copied().unwrap_or(u64::MAX);
                if word == u64::MAX {
                    A::update_values(state, rows)?;
                } else if word != 0 {
                    A::update_values(state, valid_values(rows, word, &mut [rows[0]; 64]))?;
                }
            }
            return Ok(());
        }
        for row in 0..count {
            if let Some(value) = values.get(row) {
                A::update(state, value)?;
            }
        }
        Ok(())
    }

    unsafe fn combine(&self, source: &[StatePtr], target: &[StatePtr], _: AggregateInput<'_>) -> Result<()> {
        for (&source, &target) in source.iter().zip(target) {
            // SAFETY: per the trait contract; source and target are distinct states.
            A::combine(unsafe { state_mut(source) }, unsafe { state_mut(target) })?;
        }
        Ok(())
    }

    unsafe fn finalize(
        &self,
        states: &[StatePtr],
        input: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        let mut nulls = Vec::new();
        {
            let data = result.values_mut::<A::Output>();
            for (i, &state) in states.iter().enumerate() {
                // SAFETY: per the trait contract.
                match A::finalize_with(unsafe { state_mut(state) }, input)? {
                    Some(value) => data[offset + i] = value,
                    None => nulls.push(offset + i),
                }
            }
        }
        set_nulls(result, &nulls);
        Ok(())
    }

    unsafe fn destroy(&self, states: &[StatePtr]) {
        for &state in states {
            // SAFETY: per the trait contract the state is initialised and not used again.
            unsafe { std::ptr::drop_in_place(state.as_ptr().cast::<A::State>()) };
        }
    }

    unsafe fn combine_repeated(
        &self,
        source: StatePtr,
        target: StatePtr,
        _: AggregateInput<'_>,
        count: u64,
    ) -> Option<Result<()>> {
        // SAFETY: per the trait contract; source and target are distinct states.
        let (source, target) = unsafe { (state_mut::<A::State>(source), state_mut::<A::State>(target)) };
        A::combine_repeated(source, target, count)
    }

    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        A::state_type(input).map(StateLayout::new)
    }

    unsafe fn export_states(
        &self,
        states: &[StatePtr],
        _: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        // SAFETY: per the trait contract the states are initialised and exclusive.
        A::export_states(&unsafe { StateExport::new(states, offset) }, result)
    }

    unsafe fn import_states(
        &self,
        values: &Vector,
        states: &[StatePtr],
        _: AggregateInput<'_>,
    ) -> Result<()> {
        // SAFETY: per the trait contract the states are initialised, distinct and exclusive.
        A::import_states(&mut unsafe { StateImport::new(states, values) }, values)
    }
}

/// The rows whose bit in `word` is set, moved together at the start of `target`.
fn valid_values<'a, T: Copy>(rows: &[T], word: u64, target: &'a mut [T; 64]) -> &'a [T] {
    let mut count = 0;
    for (bit, &value) in rows.iter().enumerate() {
        target[count % 64] = value;
        count += (word >> bit & 1) as usize;
    }
    &target[..count]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aggregate::test_support::StateBuffer;
    use roastedduck_types::{LogicalType, Value};

    /// `sum(INTEGER)`-like aggregate for testing the adapter.
    struct SumInt;

    impl UnaryAggregate for SumInt {
        type Input = i32;
        type State = Option<i64>;
        type Output = i64;

        fn update(state: &mut Option<i64>, value: i32) -> Result<()> {
            *state = Some(state.unwrap_or(0) + i64::from(value));
            Ok(())
        }

        fn update_repeated(state: &mut Option<i64>, value: i32, count: usize) -> Result<()> {
            *state = Some(state.unwrap_or(0) + i64::from(value) * count as i64);
            Ok(())
        }

        fn combine(source: &Option<i64>, target: &mut Option<i64>) -> Result<()> {
            if let Some(value) = source {
                *target = Some(target.unwrap_or(0) + value);
            }
            Ok(())
        }

        fn finalize(state: &Option<i64>) -> Result<Option<i64>> {
            Ok(*state)
        }
    }

    #[test]
    fn unary_adapter_updates_combines_and_finalizes() {
        let ops = Unary::<SumInt>::default();
        let mut buffer = StateBuffer::new(&ops, 2);
        let states = [buffer.state(0), buffer.state(1)];

        let mut input = Vector::flat(LogicalType::INTEGER, 3);
        for (row, value) in [Some(1), None, Some(5)].into_iter().enumerate() {
            input
                .set_value(
                    row,
                    &value.map_or(Value::null(LogicalType::INTEGER), Value::integer),
                )
                .unwrap();
        }
        let constant = Vector::constant(&Value::integer(10)).unwrap();
        let mut result = Vector::flat(LogicalType::BIGINT, 2);
        // SAFETY: both states are initialised before use and destroyed once at the end.
        unsafe {
            for &state in &states {
                ops.initialize(state);
            }
            ops.simple_update(
                std::slice::from_ref(&input),
                AggregateInput::default(),
                states[0],
                3,
            )
            .unwrap();
            ops.simple_update(
                std::slice::from_ref(&constant),
                AggregateInput::default(),
                states[1],
                4,
            )
            .unwrap();
            ops.combine(&states[..1], &states[1..], AggregateInput::default())
                .unwrap();
            ops.finalize(&states, AggregateInput::default(), &mut result, 0)
                .unwrap();
            ops.destroy(&states);
        }
        assert_eq!(result.get_value(0), Value::bigint(6));
        assert_eq!(result.get_value(1), Value::bigint(46));
    }
}
