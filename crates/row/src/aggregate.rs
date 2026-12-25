//! Aggregate states stored in rows (DuckDB's `RowOperations` aggregate functions).
//!
//! A layout created with [`crate::TupleDataLayout::with_aggregates`] reserves an aligned
//! state for every [`crate::RowAggregate`] after the data columns. These helpers drive the
//! aggregate functions' [`AggregateOps`] over the states of many rows at once, using the
//! state pointer `row + layout.offsets()[column_count + aggregate]`.

use std::borrow::Cow;
use std::cell::LazyCell;
use std::ptr::NonNull;
use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_function::StatePtr;
use roastedduck_function::aggregate::{AggregateInput, RunUpdate, StateMemory, StateRun, StateRuns};
use roastedduck_types::{SelectionVector, Vector};

use crate::layout::{RowAggregate, TupleDataLayout};
use crate::row::RowPtr;
use crate::row_runs::{RowRuns, RunKey};

/// Reusable scratch space for aggregate row operations (DuckDB's `RowOperationsState`).
#[derive(Debug, Default)]
pub struct RowOperationsState {
    states: Vec<StatePtr>,
    targets: Vec<StatePtr>,
    /// The memory the states grow in (DuckDB's `RowOperationsState::allocator`); `None`
    /// leaves their growth uncharged.
    pub memory: Option<Arc<StateMemory>>,
}

impl RowOperationsState {
    /// Scratch space whose states grow in `memory`.
    pub fn with_memory(memory: Option<Arc<StateMemory>>) -> Self {
        Self {
            memory,
            ..Self::default()
        }
    }
}

/// The input of `aggregate`'s calls on rows of a hash table whose states grow in `memory`;
/// only aggregates that charge a hash table's memory get it
/// ([`AggregateOps::charges_hash_table_memory`](roastedduck_function::aggregate::AggregateOps)).
fn input<'a>(aggregate: &'a RowAggregate, memory: Option<&'a StateMemory>) -> AggregateInput<'a> {
    AggregateInput {
        bind_data: aggregate.bind_data.as_deref(),
        memory: memory.filter(|_| aggregate.function.ops.charges_hash_table_memory()),
    }
}

/// The state pointers of aggregate `index` of `rows`.
///
/// # Safety
/// `rows` must be rows of `layout` (non-null).
unsafe fn state_pointers(
    layout: &TupleDataLayout,
    index: usize,
    rows: impl Iterator<Item = RowPtr>,
    out: &mut Vec<StatePtr>,
) {
    let offset = layout.offsets()[layout.column_count() + index];
    out.clear();
    // One pass without per-row capacity or null checks (DuckDB's `AddInPlace` on the
    // address vector); `rows` are non-null per the caller contract.
    out.extend(rows.map(|row| {
        // SAFETY: rows of the layout are non-null and hold an aligned state for every
        // aggregate at `offset`.
        unsafe { StatePtr::new(NonNull::new_unchecked(row.as_ptr().wrapping_add(offset))) }
    }));
}

/// Initialises the aggregate states of rows `sel[..count]` (or the first `count`)
/// (`RowOperations::InitializeStates`).
///
/// # Safety
/// The rows must be pinned rows of `layout` whose states are not initialised yet.
pub unsafe fn initialize_states(
    layout: &TupleDataLayout,
    rows: &[RowPtr],
    sel: Option<&[u32]>,
    count: usize,
) -> Result<()> {
    let mut states = Vec::with_capacity(count);
    for (index, aggregate) in layout.aggregates().iter().enumerate() {
        let selected = (0..count).map(|i| rows[sel.map_or(i, |sel| sel[i] as usize)]);
        // SAFETY: forwarded from the caller.
        unsafe {
            state_pointers(layout, index, selected, &mut states);
            aggregate.function.ops.initialize_all(&states);
        }
    }
    Ok(())
}

/// Adds input row `i` (of `count`) to the state of aggregate `index` in `rows[i]`
/// (`RowOperations::UpdateStates`). `inputs` are the aggregate's argument vectors.
///
/// # Safety
/// The rows must be pinned rows of `layout` with initialised states, not accessed
/// concurrently.
pub unsafe fn update_states(
    state: &mut RowOperationsState,
    layout: &TupleDataLayout,
    index: usize,
    rows: &[RowPtr],
    inputs: &[Vector],
    count: usize,
) -> Result<()> {
    let aggregate = &layout.aggregates()[index];
    // SAFETY: forwarded from the caller.
    unsafe {
        state_pointers(layout, index, rows[..count].iter().copied(), &mut state.states);
        aggregate.function.ops.update(
            inputs,
            input(aggregate, state.memory.as_deref()),
            &state.states,
            count,
        )
    }
}

/// The updates of a grouped aggregate's states with the rows of its input.
///
/// If most rows of a chunk are in long runs of the same group, or in few groups, each state takes
/// its rows together ([`RowRuns`]). The rows of a group stay in order, so its state ends as it does
/// when the rows are added one by one.
#[derive(Debug, Default)]
pub struct GroupedUpdate<K> {
    /// Allocated for the first chunk that may be split.
    runs: Option<Box<RowRuns<K>>>,
    /// How many chunks to add row by row before the next attempt to split one, which doubles
    /// with every attempt that fails (`skipped_opportunities`, `retry_backoff`).
    skip: usize,
    backoff: usize,
}

impl<K: RunKey> GroupedUpdate<K> {
    /// Splits the rows of `keys` into runs, unless the last chunks were not worth it
    /// (`ClusteredAggrState::TryBuild`). `many` aggregates gain from runs with any number of groups,
    /// and `few` more with few groups or sorted keys.
    fn split(&mut self, keys: &[K], many: usize, few: usize) -> Option<&RowRuns<K>> {
        // It takes some time to gather the rows of interleaved groups. A single aggregate does not
        // make up for it.
        let worth_it = |runs: &RowRuns<K>| runs.sorted() || many > 1 || (many + few > 1 && runs.few_groups());
        if many + few == 0 {
            return None;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        let runs = self.runs.get_or_insert_default();
        if runs.split(keys) && worth_it(runs) {
            self.backoff = 1;
            return Some(runs);
        }
        self.skip = self.backoff.max(1);
        self.backoff = self.skip.saturating_mul(2);
        None
    }

    /// Adds input row `i` of `inputs[a]` to the state of aggregate `a` in the row of `keys[i]`, for
    /// every aggregate, or only the rows `selections[a]` if there are any (`AddChunk`,
    /// `RowOperations::UpdateStatesClustered`). Rows with the same key have the same state row:
    /// `row` returns it, and `rows` that of every input row, if they are needed.
    ///
    /// # Safety
    /// As [`update_states`] for the rows that `row` and `rows` return.
    pub unsafe fn update<'a>(
        &mut self,
        state: &mut RowOperationsState,
        layout: &TupleDataLayout,
        keys: &[K],
        mut row: impl FnMut(K) -> RowPtr,
        rows: impl FnOnce() -> Cow<'a, [RowPtr]>,
        inputs: &[Vec<Vector>],
        selections: &[Option<Vec<u32>>],
    ) -> Result<()> {
        let count = keys.len();
        let run_update = |index: usize| match selections.get(index) {
            Some(Some(_)) => RunUpdate::Unsupported,
            _ => layout.aggregates()[index].function.ops.run_update(),
        };
        let with = |update| {
            (0..inputs.len())
                .filter(|&index| run_update(index) == update)
                .count()
        };
        let split = self.split(keys, with(RunUpdate::ManyGroups), with(RunUpdate::FewGroups));
        let in_runs = |split: &RowRuns<K>, index: usize| match run_update(index) {
            RunUpdate::Unsupported => false,
            RunUpdate::FewGroups => split.sorted() || split.few_groups(),
            RunUpdate::ManyGroups => true,
        };
        let rows = LazyCell::new(rows);
        let mut runs: Vec<StateRun> = Vec::new();
        match split {
            Some(split) => runs.extend(split.runs().map(|run| StateRun {
                // SAFETY: rows of the layout are not null; the offset of the state is added below.
                state: unsafe { StatePtr::new(NonNull::new_unchecked(row(run.key).as_ptr())) },
                start: run.start,
                end: run.end,
            })),
            None => {
                LazyCell::force(&rows);
            }
        }
        let mut offset = 0;
        for (index, columns) in inputs.iter().enumerate() {
            match (split, selections.get(index).and_then(Option::as_ref)) {
                (Some(split), None) if in_runs(split, index) => {
                    let aggregate = &layout.aggregates()[index];
                    let next = layout.offsets()[layout.column_count() + index];
                    for run in &mut runs {
                        // SAFETY: the row holds the state of the aggregate at `next`.
                        run.state = unsafe {
                            StatePtr::new(NonNull::new_unchecked(run.state.as_ptr().add(next - offset)))
                        };
                    }
                    offset = next;
                    let input = input(aggregate, state.memory.as_deref());
                    let runs = StateRuns::new(&runs, split.rows(), count);
                    // SAFETY: forwarded from the caller; the runs hold rows of the inputs.
                    unsafe { aggregate.function.ops.update_runs(columns, input, runs)? };
                }
                (_, None) => {
                    // SAFETY: forwarded from the caller.
                    unsafe { update_states(state, layout, index, &rows, columns, count)? };
                }
                (_, Some(selection)) if !selection.is_empty() => {
                    let selected: Vec<RowPtr> = selection.iter().map(|&row| rows[row as usize]).collect();
                    let sel = SelectionVector::new(selection.clone());
                    let sliced: Vec<Vector> = columns.iter().map(|column| column.slice(&sel)).collect();
                    // SAFETY: as above.
                    unsafe { update_states(state, layout, index, &selected, &sliced, selected.len())? };
                }
                _ => {}
            }
        }
        Ok(())
    }
}

/// Merges the states of `sources[i]` into `targets[i]` for every aggregate
/// (`RowOperations::CombineStates`).
///
/// # Safety
/// Both row sets must be pinned rows of `layout` with initialised states; sources and
/// targets must be distinct rows.
pub unsafe fn combine_states(
    state: &mut RowOperationsState,
    layout: &TupleDataLayout,
    sources: &[RowPtr],
    targets: &[RowPtr],
    count: usize,
) -> Result<()> {
    for (index, aggregate) in layout.aggregates().iter().enumerate() {
        // SAFETY: forwarded from the caller.
        unsafe {
            state_pointers(layout, index, sources[..count].iter().copied(), &mut state.states);
            state_pointers(
                layout,
                index,
                targets[..count].iter().copied(),
                &mut state.targets,
            );
            aggregate.function.ops.combine(
                &state.states,
                &state.targets,
                input(aggregate, state.memory.as_deref()),
            )?;
        }
    }
    Ok(())
}

/// Writes the results of every aggregate of `rows[..count]` into `results` (one vector
/// per aggregate, rows `offset..offset + count`) (`RowOperations::FinalizeStates`).
///
/// # Safety
/// The rows must be pinned rows of `layout` with initialised states.
pub unsafe fn finalize_states(
    state: &mut RowOperationsState,
    layout: &TupleDataLayout,
    rows: &[RowPtr],
    count: usize,
    results: &mut [Vector],
    offset: usize,
) -> Result<()> {
    for (index, (aggregate, result)) in layout.aggregates().iter().zip(results).enumerate() {
        // SAFETY: forwarded from the caller.
        unsafe {
            state_pointers(layout, index, rows[..count].iter().copied(), &mut state.states);
            aggregate.function.ops.finalize(
                &state.states,
                input(aggregate, state.memory.as_deref()),
                result,
                offset,
            )?;
        }
    }
    Ok(())
}

/// Releases resources of the aggregate states of `rows[..count]` that need it
/// (`RowOperations::DestroyStates`).
///
/// # Safety
/// The rows must be pinned rows of `layout` with initialised states that are not used
/// afterwards.
pub unsafe fn destroy_states(
    state: &mut RowOperationsState,
    layout: &TupleDataLayout,
    rows: &[RowPtr],
    count: usize,
) -> Result<()> {
    for &index in layout.aggregate_destructor_indices() {
        let aggregate = &layout.aggregates()[index];
        // SAFETY: forwarded from the caller.
        unsafe {
            state_pointers(layout, index, rows[..count].iter().copied(), &mut state.states);
            aggregate.function.ops.destroy(&state.states);
        }
    }
    Ok(())
}
