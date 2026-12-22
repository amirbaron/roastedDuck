//! `unnest(list)` in the FROM clause (DuckDB's `function/table/unnest.cpp`): one row per
//! element of the list.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::{
    FunctionData, InOutResult, TableFunction, TableFunctionBindInput, TableFunctionBindOutput,
    TableFunctionSet, TableScanState,
};
use roastedduck_types::{DataChunk, ListEntry, LogicalType, LogicalTypeId, SelectionVector, Value, Vector};

/// The list of one call and its element type (`UnnestBindData`, plus the constant input
/// row of the in-out function).
#[derive(Debug)]
struct UnnestData {
    list: Value,
    child_type: LogicalType,
}

impl FunctionData for UnnestData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `UnnestBind`.
fn unnest_bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    // The in-out form (non-constant argument) has no constant input row.
    let [input_type] = input.input_table_types else {
        return Err(Error::binder("UNNEST requires a single list as input"));
    };
    let list = match input.inputs {
        [list] => list.clone(),
        [] => Value::null(input_type.clone()),
        _ => return Err(Error::binder("UNNEST requires a single list as input")),
    };
    if !matches!(input_type.id(), LogicalTypeId::List | LogicalTypeId::Array) {
        return Err(Error::binder("UNNEST requires a single list as input"));
    }
    let child_type = input_type
        .child_type()
        .cloned()
        .ok_or_else(|| Error::internal("LIST type without a child type"))?;
    Ok(TableFunctionBindOutput {
        return_types: vec![child_type.clone()],
        names: vec!["unnest".to_owned().into()],
        bind_data: Some(Arc::new(UnnestData { list, child_type })),
    })
}

/// `UnnestFunction`: the elements of the list, a vector's worth per call.
fn unnest_scan(
    bind_data: Option<&dyn FunctionData>,
    _: &[u64],
    state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<UnnestData>())
        .ok_or_else(|| Error::internal("unnest scan without bind data"))?;
    let elements = data.list.children().unwrap_or_default();
    let start = usize::try_from(state.position)
        .unwrap_or(usize::MAX)
        .min(elements.len());
    let end = (start + STANDARD_VECTOR_SIZE).min(elements.len());
    let mut output = Vector::flat(data.child_type.clone(), STANDARD_VECTOR_SIZE);
    for (row, element) in elements[start..end].iter().enumerate() {
        output.set_value(row, element)?;
    }
    chunk.set_columns(vec![output], end - start);
    state.position = end as u64;
    Ok(end < elements.len())
}

/// Where the in-out `unnest` is in its input (DuckDB's `UnnestOperatorState`).
#[derive(Debug, Default)]
struct UnnestInOutState {
    row: usize,
    position: usize,
}

/// `UnnestFunction` as an in-out function: the elements of each input row's list.
fn unnest_in_out(
    bind_data: Option<&dyn FunctionData>,
    scan_state: &mut TableScanState,
    input: &DataChunk,
    output: &mut DataChunk,
) -> Result<InOutResult> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<UnnestData>())
        .ok_or_else(|| Error::internal("unnest without bind data"))?;
    let state = scan_state
        .local
        .get_or_insert_with(|| Box::new(UnnestInOutState::default()))
        .downcast_mut::<UnnestInOutState>()
        .ok_or_else(|| Error::internal("unnest in-out state of another function"))?;
    if state.row >= input.len() {
        state.row = 0;
        state.position = 0;
        output.set_columns(vec![Vector::flat(data.child_type.clone(), 1)], 0);
        return Ok(InOutResult::NeedMoreInput);
    }
    let list = input.column(0);
    let mut elements = Vec::with_capacity(STANDARD_VECTOR_SIZE);
    while elements.len() < STANDARD_VECTOR_SIZE && state.row < input.len() {
        let (offset, length) = list_range(list, state.row);
        let end = length.min(state.position + STANDARD_VECTOR_SIZE - elements.len());
        elements.extend((state.position..end).map(|position| (offset + position) as u32));
        state.position = end;
        if state.position >= length {
            state.row += 1;
            state.position = 0;
        }
    }
    let count = elements.len();
    let column = match list
        .list_child()
        .map(|(child, _)| child)
        .or_else(|| list.array_child())
    {
        Some(child) if count > 0 => child.slice(&SelectionVector::new(elements)),
        _ => Vector::flat(data.child_type.clone(), 1),
    };
    output.set_columns(vec![column], count);
    Ok(InOutResult::HaveMoreOutput)
}

/// Where the elements of row `row` are in the child of a LIST or ARRAY vector: the first
/// one and how many (none for NULL).
fn list_range(list: &Vector, row: usize) -> (usize, usize) {
    if list.is_null(row) {
        return (0, 0);
    }
    match list.logical_type().id() {
        LogicalTypeId::List => {
            let entry = list.unified::<ListEntry>().get(row);
            entry.map_or((0, 0), |entry| (entry.offset as usize, entry.length as usize))
        }
        LogicalTypeId::Array => {
            let size = list
                .logical_type()
                .array_child()
                .map_or(0, |(_, size)| size as usize);
            (list.sel().slot(row) * size, size)
        }
        _ => (0, 0),
    }
}

/// `unnest`.
pub fn unnest_functions() -> TableFunctionSet {
    let mut function = TableFunction::new("unnest", vec![LogicalType::ANY])
        .with_bind(unnest_bind)
        .with_scan(unnest_scan)
        .with_in_out(unnest_in_out);
    function.in_out = true;
    function.set_returning = true;
    let mut set = TableFunctionSet::new("unnest");
    set.add(function);
    set
}
