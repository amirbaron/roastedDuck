//! `list`/`array_agg` (DuckDB's `list.cpp`): collects every input value, NULLs included.

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::{
    Aggregate, AggregateInput, StateExport, StateImport, StateLayout, StateTypeInput, States, Typed,
};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData};
use roastedduck_types::{ListEntry, LogicalType, Unified, Vector};

use crate::aggregate::collect::RowCollection;
use crate::signature::template;

struct List;

impl Aggregate for List {
    type State = RowCollection;

    fn initialize(&self) -> RowCollection {
        RowCollection::default()
    }

    fn update(
        &self,
        inputs: &[Vector],
        aggregate_input: AggregateInput<'_>,
        states: &mut States<'_, RowCollection>,
        count: usize,
    ) -> Result<()> {
        let input = Arc::new(inputs[0].clone());
        // The states keep the chunk's values (DuckDB copies them into the states' segments
        // in the owner's arena).
        let mut grown = inputs[0].allocation_size(count);
        if let Some(state) = states.as_single() {
            grown += state.push_all(&input, count);
            return aggregate_input.charge(grown);
        }
        for row in 0..count {
            grown += states.get(row).push(&input, row);
        }
        aggregate_input.charge(grown)
    }

    fn combine(
        &self,
        source: &RowCollection,
        target: &mut RowCollection,
        input: AggregateInput<'_>,
    ) -> Result<()> {
        let grown = target.extend(source);
        input.charge(grown)
    }

    fn finalize(
        &self,
        state: &mut RowCollection,
        _: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        if state.is_empty() {
            result.set_null(row);
            return Ok(());
        }
        append_list(
            result,
            row,
            |child, offset| state.write_to(child, offset),
            state.len(),
        )
    }

    // 2.0.1 `ListAggState::STATE_TYPE = StateListType<StateReturnType>`: the list of the
    // collected values (the return type); an empty state exports as NULL.
    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        Some(StateLayout::new(input.return_type.clone()))
    }

    fn export_states(
        &self,
        states: &StateExport<'_, Self::State>,
        _: AggregateInput<'_>,
        result: &mut Vector,
    ) -> Result<()> {
        export_collections(states, result)
    }

    fn import_states(
        &self,
        states: &mut StateImport<'_, Self::State>,
        input: AggregateInput<'_>,
        values: &Vector,
    ) -> Result<()> {
        import_collections(states, input, values)
    }
}

/// Exports collected rows as lists, NULL where there are none (`AggregateFieldKind::LIST`).
pub(crate) fn export_collections(states: &StateExport<'_, RowCollection>, result: &mut Vector) -> Result<()> {
    for (row, state) in states.iter() {
        if state.is_empty() {
            result.set_null(row);
        } else {
            append_list(
                result,
                row,
                |child, offset| state.write_to(child, offset),
                state.len(),
            )?;
        }
    }
    Ok(())
}

/// Imports lists as collected rows of their shared element vector.
pub(crate) fn import_collections(
    states: &mut StateImport<'_, RowCollection>,
    input: AggregateInput<'_>,
    values: &Vector,
) -> Result<()> {
    let (entries, elements, size) = list_parts(values)?;
    let elements = Arc::new(elements.clone());
    let mut grown = elements.allocation_size(size);
    for (row, state) in states.iter_mut() {
        for element in entries.values[entries.slot(row)].range() {
            grown += state.push(&elements, element);
        }
    }
    input.charge(grown)
}

/// The entries of a LIST vector, its element vector and the number of elements.
pub(crate) fn list_parts(list: &Vector) -> Result<(Unified<'_, ListEntry>, &Vector, usize)> {
    let (elements, size) = list
        .list_child()
        .ok_or_else(|| Error::internal("aggregate state is not a list"))?;
    Ok((list.unified::<ListEntry>(), elements, size))
}

/// Makes row `row` of the LIST vector `result` a new list of `len` elements, written by
/// `write(child, offset)` at the end of the list's child vector.
pub(crate) fn append_list(
    result: &mut Vector,
    row: usize,
    write: impl FnOnce(&mut Vector, usize) -> Result<()>,
    len: usize,
) -> Result<()> {
    let offset = result.list_child().map_or(0, |(_, size)| size);
    let child = result
        .list_child_mut()
        .ok_or_else(|| Error::internal("list aggregate result is not a list"))?;
    if child.capacity() < offset + len {
        child.resize((offset + len).max(child.capacity() * 2));
    }
    write(child, offset)?;
    result.set_list_size(offset + len);
    result.values_mut::<ListEntry>()[row] = ListEntry::new(offset, len);
    Ok(())
}

/// DuckDB's `ListBindFunction`.
#[allow(clippy::unnecessary_wraps, reason = "the signature of a bind callback")]
fn bind_list(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let ty = input.argument_types[0].clone();
    function.arguments = vec![ty.clone()];
    function.return_type = LogicalType::list(ty);
    Ok(None)
}

/// `list(T) -> T[]` (alias `array_agg`).
pub fn list_functions() -> AggregateFunctionSet {
    let template = template("T");
    AggregateFunctionSet::single(
        "list",
        AggregateFunction::new(
            "list",
            vec![template.clone()],
            LogicalType::list(template),
            Typed(List),
        )
        .with_named_parameters(&["arg"])
        .with_bind(bind_list)
        .without_state_destructor(),
    )
}
