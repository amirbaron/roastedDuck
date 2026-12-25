//! Aggregates with typed states and full access to their input vectors (the aggregates
//! DuckDB writes with custom `update`/`simple_update` callbacks: `count`, `first`, `list`,
//! `string_agg`, `arg_min`, `quantile`, ...).

use std::alloc::Layout;
use std::fmt;
use std::marker::PhantomData;

use roastedduck_common::Result;
use roastedduck_types::Vector;

use super::state_export::no_state_export;
use super::{
    AggregateInput, AggregateOps, RunUpdate, StateExport, StateImport, StateLayout, StatePtr, StateRuns,
    StateTypeInput, WindowAggregate, state_mut,
};

/// The states an update writes to: input row `i` belongs to the state returned by
/// [`States::get`]`(i)`. Several rows may share a state; only one state is borrowed at a
/// time.
pub struct States<'a, S> {
    inner: Inner<'a, S>,
}

impl<S> fmt::Debug for States<'_, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("States")
            .field("single", &self.is_single())
            .finish_non_exhaustive()
    }
}

enum Inner<'a, S> {
    /// One state per row (a scatter update); entries may alias.
    Scattered(&'a [StatePtr], PhantomData<&'a mut S>),
    /// Every row updates the same state (a simple update).
    Single(&'a mut S),
}

impl<'a, S> States<'a, S> {
    /// Every row updates `state`.
    pub fn single(state: &'a mut S) -> Self {
        Self {
            inner: Inner::Single(state),
        }
    }

    /// # Safety
    /// Every pointer must reference an initialised `S` that nothing else accesses while
    /// the returned value is alive.
    unsafe fn scattered(states: &'a [StatePtr]) -> Self {
        Self {
            inner: Inner::Scattered(states, PhantomData),
        }
    }

    /// The state of input row `row`.
    #[inline]
    pub fn get(&mut self, row: usize) -> &mut S {
        match &mut self.inner {
            // SAFETY: guaranteed by `scattered`'s contract; the `&mut self` borrow ensures
            // only one state is borrowed at a time even if pointers alias.
            Inner::Scattered(states, _) => unsafe { state_mut(states[row]) },
            Inner::Single(state) => state,
        }
    }

    /// Whether every row updates the same state.
    pub fn is_single(&self) -> bool {
        matches!(self.inner, Inner::Single(_))
    }

    /// The single state, if every row updates the same one.
    pub fn as_single(&mut self) -> Option<&mut S> {
        match &mut self.inner {
            Inner::Single(state) => Some(state),
            Inner::Scattered(..) => None,
        }
    }
}

/// An aggregate over typed states.
pub trait Aggregate: Send + Sync + 'static {
    type State: Send + 'static;

    /// Whether dynamic allocations are charged to the owning hash table.
    const CHARGES_HASH_TABLE_MEMORY: bool = false;

    /// An empty state.
    fn initialize(&self) -> Self::State;

    /// Adds rows `0..count` of `inputs` to their states.
    fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &mut States<'_, Self::State>,
        count: usize,
    ) -> Result<()>;

    /// Whether [`Aggregate::update_selection`] is implemented, and when to use it.
    const RUN_UPDATE: RunUpdate = RunUpdate::Unsupported;

    /// Adds rows `sel` of `inputs` (in order) to one state, leaving the state
    /// [`Aggregate::update`] would with those rows all pointing at it. Only called if
    /// [`Aggregate::RUN_UPDATE`] says so.
    fn update_selection(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        state: &mut Self::State,
        sel: &[u32],
    ) -> Result<()> {
        let _ = (inputs, input, state, sel);
        Err(roastedduck_common::Error::internal(
            "aggregate without a selection update",
        ))
    }

    /// Merges `source` into `target`.
    fn combine(
        &self,
        source: &Self::State,
        target: &mut Self::State,
        input: AggregateInput<'_>,
    ) -> Result<()>;

    /// [`Aggregate::combine`] of a source that is destroyed afterwards: it may give its
    /// memory to `target` instead of having it copied (`ALLOW_DESTRUCTIVE`).
    fn combine_owned(
        &self,
        source: &mut Self::State,
        target: &mut Self::State,
        input: AggregateInput<'_>,
    ) -> Result<()> {
        self.combine(source, target, input)
    }

    /// Writes the result of `state` into row `row` of `result`.
    fn finalize(
        &self,
        state: &mut Self::State,
        input: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()>;

    /// The function's own windowed evaluation, if it has one (DuckDB's `window` callbacks).
    fn window(&self) -> Option<&dyn WindowAggregate> {
        None
    }

    /// DuckDB 2.0.1's specialized `RepeatedCombine` (`combine_aggr` with multiplicities):
    /// merges `source` into `target` `count` times; `None` makes the caller combine by
    /// doubling (`GenericRepeatedCombine`).
    fn combine_repeated(
        &self,
        _source: &Self::State,
        _target: &mut Self::State,
        _input: AggregateInput<'_>,
        _count: u64,
    ) -> Option<Result<()>> {
        None
    }

    /// DuckDB 2.0.1's state layout (`get_state_type`); `None` when the state cannot be
    /// exported. See [`crate::aggregate::state_export`].
    fn state_type(&self, _input: &StateTypeInput<'_>) -> Option<StateLayout> {
        None
    }

    /// Writes the states as values of the state type into `result`.
    fn export_states(
        &self,
        _states: &StateExport<'_, Self::State>,
        _input: AggregateInput<'_>,
        _result: &mut Vector,
    ) -> Result<()> {
        Err(no_state_export())
    }

    /// Loads values of the state type into initialised states.
    fn import_states(
        &self,
        _states: &mut StateImport<'_, Self::State>,
        _input: AggregateInput<'_>,
        _values: &Vector,
    ) -> Result<()> {
        Err(no_state_export())
    }

    /// Writes the results of `count` distinct states into rows `offset..offset + count` of
    /// `result`; override to process a batch at once (e.g. one sort for all states).
    fn finalize_all(
        &self,
        states: &mut States<'_, Self::State>,
        count: usize,
        input: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        for index in 0..count {
            self.finalize(states.get(index), input, result, offset + index)?;
        }
        Ok(())
    }
}

/// Adapts an [`Aggregate`] to [`AggregateOps`].
pub struct Typed<A>(pub A);

impl<A> fmt::Debug for Typed<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(std::any::type_name::<A>())
    }
}

impl<A: Aggregate> AggregateOps for Typed<A> {
    fn charges_hash_table_memory(&self) -> bool {
        A::CHARGES_HASH_TABLE_MEMORY
    }

    fn state_layout(&self) -> Layout {
        Layout::new::<A::State>()
    }

    fn needs_destructor(&self) -> bool {
        std::mem::needs_drop::<A::State>()
    }

    unsafe fn initialize(&self, state: StatePtr) {
        // SAFETY: the caller provides memory with `A::State`'s layout.
        unsafe { state.as_ptr().cast::<A::State>().write(self.0.initialize()) };
    }

    unsafe fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &[StatePtr],
        count: usize,
    ) -> Result<()> {
        let flat = super::flat_inputs(inputs, || count);
        let inputs: &[Vector] = &flat;
        // SAFETY: per the trait contract the states are initialised and exclusive.
        let mut states = unsafe { States::scattered(&states[..count]) };
        self.0.update(inputs, input, &mut states, count)
    }

    unsafe fn simple_update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        state: StatePtr,
        count: usize,
    ) -> Result<()> {
        let flat = super::flat_inputs(inputs, || count);
        let inputs: &[Vector] = &flat;
        // SAFETY: per the trait contract the state is initialised and exclusive.
        let state = unsafe { state_mut::<A::State>(state) };
        self.0.update(inputs, input, &mut States::single(state), count)
    }

    fn run_update(&self) -> RunUpdate {
        A::RUN_UPDATE
    }

    unsafe fn update_runs(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        runs: StateRuns<'_>,
    ) -> Result<()> {
        let flat = super::flat_inputs(inputs, || runs.count());
        for (state, rows) in runs.iter() {
            // SAFETY: per the trait contract the state is initialised and exclusive.
            let state = unsafe { state_mut::<A::State>(state) };
            self.0.update_selection(&flat, input, state, rows)?;
        }
        Ok(())
    }

    unsafe fn combine(
        &self,
        source: &[StatePtr],
        target: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()> {
        for (&source, &target) in source.iter().zip(target) {
            // SAFETY: per the trait contract; source and target are distinct states.
            self.0
                .combine(unsafe { state_mut(source) }, unsafe { state_mut(target) }, input)?;
        }
        Ok(())
    }

    unsafe fn combine_destructive(
        &self,
        source: &[StatePtr],
        target: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()> {
        for (&source, &target) in source.iter().zip(target) {
            // SAFETY: per the trait contract; source and target are distinct states.
            self.0
                .combine_owned(unsafe { state_mut(source) }, unsafe { state_mut(target) }, input)?;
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
        // SAFETY: per the trait contract the states are initialised, distinct and exclusive.
        let mut scattered = unsafe { States::scattered(states) };
        self.0
            .finalize_all(&mut scattered, states.len(), input, result, offset)
    }

    unsafe fn destroy(&self, states: &[StatePtr]) {
        for &state in states {
            // SAFETY: per the trait contract the state is initialised and not used again.
            unsafe { std::ptr::drop_in_place(state.as_ptr().cast::<A::State>()) };
        }
    }

    fn window(&self) -> Option<&dyn WindowAggregate> {
        self.0.window()
    }

    unsafe fn combine_repeated(
        &self,
        source: StatePtr,
        target: StatePtr,
        input: AggregateInput<'_>,
        count: u64,
    ) -> Option<Result<()>> {
        // SAFETY: per the trait contract; source and target are distinct states.
        let (source, target) = unsafe { (state_mut::<A::State>(source), state_mut::<A::State>(target)) };
        self.0.combine_repeated(source, target, input, count)
    }

    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        self.0.state_type(input)
    }

    unsafe fn export_states(
        &self,
        states: &[StatePtr],
        input: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        // SAFETY: per the trait contract the states are initialised and exclusive.
        let states = unsafe { StateExport::new(states, offset) };
        self.0.export_states(&states, input, result)
    }

    unsafe fn import_states(
        &self,
        values: &Vector,
        states: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()> {
        // SAFETY: per the trait contract the states are initialised, distinct and exclusive.
        let mut states = unsafe { StateImport::new(states, values) };
        self.0.import_states(&mut states, input, values)
    }
}
