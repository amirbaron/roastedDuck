//! Aggregate states stored in rows (DuckDB's `RowOperations` aggregate functions).
//!
//! A layout created with [`crate::TupleDataLayout::with_aggregates`] reserves an aligned
//! state for every [`crate::RowAggregate`] after the data columns. These helpers drive the
//! aggregate functions' [`AggregateOps`] over the states of many rows at once, using the
//! state pointer `row + layout.offsets()[column_count + aggregate]`.

use std::ptr::NonNull;

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_function::StatePtr;
use roastedduck_function::aggregate::{AggregateInput, StateMemory};
use roastedduck_types::Vector;

use crate::layout::{RowAggregate, TupleDataLayout};
use crate::row::RowPtr;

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

/// Whether every aggregate of `layout` can add a selection of rows to one state
/// ([`AggregateOps::update_selection`](roastedduck_function::aggregate::AggregateOps)).
pub fn supports_update_selection(layout: &TupleDataLayout) -> bool {
    layout
        .aggregates()
        .iter()
        .all(|aggregate| aggregate.function.ops.supports_update_selection())
}

/// Adds input rows `sel` (in order) to the state of aggregate `index` in `row`: the
/// result of [`update_states`] with those rows all pointing at `row`.
///
/// # Safety
/// `row` must be a pinned row of `layout` with initialised states, not accessed
/// concurrently; the aggregate must support selection updates.
pub unsafe fn update_state_selection(
    layout: &TupleDataLayout,
    index: usize,
    row: RowPtr,
    inputs: &[Vector],
    sel: &[u32],
    memory: Option<&StateMemory>,
) -> Result<()> {
    let aggregate = &layout.aggregates()[index];
    let offset = layout.offsets()[layout.column_count() + index];
    // SAFETY: rows of the layout are non-null and hold an aligned state for every
    // aggregate at `offset`; the rest is forwarded from the caller.
    unsafe {
        let state = StatePtr::new(NonNull::new_unchecked(row.as_ptr().wrapping_add(offset)));
        aggregate
            .function
            .ops
            .update_selection(inputs, input(aggregate, memory), state, sel)
    }
}

/// Adds the rows of a chunk to their states one group at a time when the chunk has few
/// groups: each state then takes all its rows in one call, in row order, so it ends as
/// the row-at-a-time [`update_states`] leaves it, without the store-to-load chains of
/// updating the same few states row after row.
#[derive(Debug, Default)]
pub struct GroupedUpdate {
    /// The input rows of the first group, then those of the second, and so on, each in
    /// order.
    rows: Vec<u32>,
    /// The first input row of every group and where its rows end in `rows`.
    groups: Vec<(u32, usize)>,
    /// The rows of no group yet, and those of them that are not in the next one either.
    remaining: [Vec<u32>; 2],
}

impl GroupedUpdate {
    /// The most groups a chunk may have (each group is one pass over the rows not in the
    /// groups before it).
    const MAX_GROUPS: usize = 8;
    /// The fewest rows per group, on average.
    const MIN_ROWS_PER_GROUP: usize = 16;
    /// How many rows are looked at before the chunk is split.
    const SAMPLE_ROWS: usize = 64;

    /// Whether `keys` has more than [`Self::MAX_GROUPS`] different ones.
    fn many_groups<K: Copy + PartialEq>(keys: &[K]) -> bool {
        let Some(&first) = keys.first() else {
            return false;
        };
        let mut known = [first; Self::MAX_GROUPS];
        let mut len = 1;
        for key in keys {
            if !known.contains(key) {
                if len == Self::MAX_GROUPS {
                    return true;
                }
                known[len] = *key;
                len += 1;
            }
        }
        false
    }

    /// Splits the rows of `keys` into groups of the same key if there are few of them, with
    /// many rows each; returns whether there are.
    fn split<K: Copy + PartialEq>(&mut self, keys: &[K]) -> bool {
        self.groups.clear();
        let count = keys.len();
        if count < Self::MIN_ROWS_PER_GROUP || Self::many_groups(&keys[..count.min(Self::SAMPLE_ROWS)]) {
            return false;
        }
        self.rows.resize(count, 0);
        let [remaining, others] = &mut self.remaining;
        others.resize(count, 0);
        // Branch-free: every row is written to both lists and kept in one of them.
        let mut end = 0;
        let mut left = 0;
        let target = keys[0];
        for (row, &key) in keys.iter().enumerate() {
            self.rows[end] = row as u32;
            others[left] = row as u32;
            let found = key == target;
            end += usize::from(found);
            left += usize::from(!found);
        }
        self.groups.push((0, end));
        while left > 0 {
            if self.groups.len() == Self::MAX_GROUPS {
                return false;
            }
            std::mem::swap(remaining, others);
            others.resize(count, 0);
            let rows = &remaining[..left];
            let target = keys[rows[0] as usize];
            left = 0;
            for &row in rows {
                self.rows[end] = row;
                others[left] = row;
                let found = keys[row as usize] == target;
                end += usize::from(found);
                left += usize::from(!found);
            }
            self.groups.push((remaining[0], end));
        }
        count >= self.groups.len() * Self::MIN_ROWS_PER_GROUP
    }

    /// Adds input row `i` of `inputs[a]` to the state of aggregate `a` in the row
    /// `address(keys[i])` for every aggregate, like [`update_states`], if the chunk has few
    /// groups; returns whether it did (nothing is updated otherwise). Every aggregate of
    /// `layout` must support selection updates ([`supports_update_selection`]).
    ///
    /// # Safety
    /// As [`update_states`] for the rows that `address` returns, one per key; `keys` holds a
    /// key for each input row.
    pub unsafe fn update<K: Copy + PartialEq>(
        &mut self,
        layout: &TupleDataLayout,
        keys: &[K],
        mut address: impl FnMut(K) -> RowPtr,
        inputs: &[Vec<Vector>],
        memory: Option<&StateMemory>,
    ) -> Result<bool> {
        if !self.split(keys) {
            return Ok(false);
        }
        let mut start = 0;
        for &(first, end) in &self.groups {
            let target = address(keys[first as usize]);
            let rows = &self.rows[start..end];
            for (index, columns) in inputs.iter().enumerate() {
                // SAFETY: forwarded from the caller; the rows are rows of the inputs.
                unsafe { update_state_selection(layout, index, target, columns, rows, memory)? };
            }
            start = end;
        }
        Ok(true)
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
