//! Aggregates with `ORDER BY` arguments (DuckDB's `sorted_aggregate_function.cpp`): the
//! wrapper buffers each group's rows, sorts them when finalizing and feeds them to the
//! wrapped aggregate in order.
//!
//! Like DuckDB, the rows of a batch of states are sorted together with the state's index as
//! the leading key, using the engine's sort, so rows with equal keys come out in the same
//! order as in DuckDB.

use std::sync::Arc;

use roastedduck_buffer::{BufferManager, BufferManagerConfig};
use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    Aggregate, AggregateInput, AggregateState, StateExport, StateImport, StateLayout, StateMemory,
    StateTypeInput, States, Typed,
};
use roastedduck_function::{AggregateFunction, FunctionData};
pub use roastedduck_row::sort::{NullOrder, OrderModifiers, OrderType};
use roastedduck_row::sort::{Sort, SortColumn, SortConfig};
use roastedduck_types::kernels::scatter;
use roastedduck_types::{DataChunk, LogicalType, STANDARD_VECTOR_SIZE, SelectionVector, Value, Vector};

use crate::aggregate::nested::list::{append_list, list_parts};

/// Rows per sort batch before the batch is sorted (DuckDB's `ordered_aggregate_threshold`).
const DEFAULT_THRESHOLD: usize = 262_144;

/// One `ORDER BY` of a sorted aggregate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortedOrder {
    /// The type of the ordering expression.
    pub ty: LogicalType,
    pub modifiers: OrderModifiers,
    /// The argument the ordering expression equals, if any (it is then not buffered twice).
    pub argument: Option<usize>,
}

/// The bind data of a sorted aggregate (DuckDB's `SortedAggregateBindData`).
#[derive(Debug)]
struct SortedAggregateData {
    function: AggregateFunction,
    bind_info: Option<Arc<dyn FunctionData>>,
    /// Input columns that are buffered: the arguments, then the unmatched orderings.
    buffered: Vec<usize>,
    /// The types of the buffered columns (the fields of an exported state's buffer).
    buffer_types: Vec<LogicalType>,
    orders: Vec<SortedOrder>,
    arguments: usize,
    sort: Sort,
    threshold: usize,
}

impl FunctionData for SortedAggregateData {
    fn equals(&self, other: &dyn FunctionData) -> bool {
        let Some(other) = other.as_any().downcast_ref::<Self>() else {
            return false;
        };
        let bind_equal = match (&self.bind_info, &other.bind_info) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right) || left.equals(right.as_ref()),
            (None, None) => true,
            _ => false,
        };
        bind_equal
            && self.function.ops.callback_identity() == other.function.ops.callback_identity()
            && self.orders == other.orders
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl SortedAggregateData {
    /// The input of the wrapped aggregate's calls, charging its growth to `memory`.
    fn inner_input<'a>(&'a self, memory: Option<&'a StateMemory>) -> AggregateInput<'a> {
        AggregateInput {
            bind_data: self.bind_info.as_deref(),
            memory,
        }
    }
}

type Segment = (Arc<Vec<Vector>>, Vec<u32>);

/// The rows buffered by one state: shared input columns and the selected rows.
#[derive(Debug, Default)]
struct SortedState {
    segments: Vec<Segment>,
    count: usize,
}

impl SortedState {
    /// Buffers row `row` of `columns`; returns the bytes the state allocated (for the state
    /// memory; 2.0.1 buffers the rows in a `LinkedList` in the owner's arena).
    fn push(&mut self, columns: &Arc<Vec<Vector>>, row: usize) -> usize {
        let segments = self.segments.capacity();
        let rows_grown = match self.segments.last_mut() {
            Some((last, rows)) if Arc::ptr_eq(last, columns) => {
                let before = rows.capacity();
                rows.push(row as u32);
                rows.capacity() - before
            }
            _ => {
                self.segments.push((Arc::clone(columns), vec![row as u32]));
                1
            }
        };
        self.count += 1;
        rows_grown * size_of::<u32>() + (self.segments.capacity() - segments) * size_of::<Segment>()
    }

    /// Buffers a segment of rows; returns the bytes the state allocated.
    fn push_segment(&mut self, columns: Arc<Vec<Vector>>, rows: Vec<u32>) -> usize {
        let segments = self.segments.capacity();
        let rows_bytes = rows.capacity() * size_of::<u32>();
        self.count += rows.len();
        self.segments.push((columns, rows));
        rows_bytes + (self.segments.capacity() - segments) * size_of::<Segment>()
    }
}

impl SortedState {
    /// Writes the buffered rows into the fields of the STRUCT vector `target` from row
    /// `offset`.
    fn write_to(&self, target: &mut Vector, offset: usize) -> Result<()> {
        let fields = struct_fields_mut(target)?;
        let mut position = offset as u32;
        for (columns, rows) in &self.segments {
            let end = position + rows.len() as u32;
            let positions: Vec<u32> = (position..end).collect();
            let selection = SelectionVector::new(rows.clone());
            for (column, field) in columns.iter().zip(fields.iter_mut()) {
                scatter(&column.slice(&selection), field, &positions)?;
            }
            position = end;
        }
        Ok(())
    }
}

/// The bytes `count` rows of the buffered `columns` occupy.
fn columns_size(columns: &[Vector], count: usize) -> usize {
    columns.iter().map(|column| column.allocation_size(count)).sum()
}

struct SortedAggregate;

impl Aggregate for SortedAggregate {
    type State = SortedState;

    fn initialize(&self) -> SortedState {
        SortedState::default()
    }

    fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &mut States<'_, SortedState>,
        count: usize,
    ) -> Result<()> {
        let data = input.bind_data::<SortedAggregateData>()?;
        let columns = Arc::new(
            data.buffered
                .iter()
                .map(|&column| inputs[column].clone())
                .collect::<Vec<_>>(),
        );
        // The states keep the chunk's buffered columns.
        let mut grown = columns_size(&columns, count);
        if let Some(state) = states.as_single() {
            if count > 0 {
                grown += state.push_segment(columns, (0..count as u32).collect());
            }
            return input.charge(grown);
        }
        for row in 0..count {
            grown += states.get(row).push(&columns, row);
        }
        input.charge(grown)
    }

    fn combine(&self, source: &SortedState, target: &mut SortedState, input: AggregateInput<'_>) -> Result<()> {
        let mut grown = 0;
        for (columns, rows) in &source.segments {
            grown += target.push_segment(Arc::clone(columns), rows.clone());
        }
        input.charge(grown)
    }

    // 2.0.1 `SortedAggregateGetStateType`: the buffer of values, `LIST(STRUCT(v0, v1, ...))`
    // of the buffered columns; an empty buffer exports as an empty list.
    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        let data = input
            .bind_data
            .and_then(|data| data.as_any().downcast_ref::<SortedAggregateData>())?;
        Some(StateLayout::new(LogicalType::list(buffer_struct_type(
            &data.buffer_types,
        ))))
    }

    fn export_states(
        &self,
        states: &StateExport<'_, Self::State>,
        _: AggregateInput<'_>,
        result: &mut Vector,
    ) -> Result<()> {
        for (row, state) in states.iter() {
            append_list(
                result,
                row,
                |child, offset| state.write_to(child, offset),
                state.count,
            )?;
        }
        Ok(())
    }

    // 2.0.1 `SortedAggregateImportState` appends the buffer through the list update: the
    // states select their rows of the shared buffer.
    fn import_states(
        &self,
        states: &mut StateImport<'_, Self::State>,
        input: AggregateInput<'_>,
        values: &Vector,
    ) -> Result<()> {
        let (entries, buffer, size) = list_parts(values)?;
        let mut buffer = buffer.flattened(size);
        // The columns of a NULL row are NULL.
        for row in 0..size {
            if buffer.is_null(row) {
                buffer.set_null(row);
            }
        }
        let columns = buffer
            .struct_children()
            .ok_or_else(|| Error::internal("ordered aggregate state is not a LIST of STRUCTs"))?;
        let columns = Arc::new(columns.to_vec());
        let mut grown = columns_size(&columns, size);
        for (row, state) in states.iter_mut() {
            let entry = entries.values[entries.slot(row)];
            if entry.length != 0 {
                let rows = entry.range().map(|row| row as u32).collect();
                grown += state.push_segment(Arc::clone(&columns), rows);
            }
        }
        input.charge(grown)
    }

    fn finalize(
        &self,
        state: &mut SortedState,
        input: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        self.finalize_all(&mut States::single(state), 1, input, result, row)
    }

    fn finalize_all(
        &self,
        states: &mut States<'_, SortedState>,
        count: usize,
        input: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        let data = input.bind_data::<SortedAggregateData>()?;
        let mut first = 0;
        while first < count {
            // Collect states until the batch holds `threshold` rows (DuckDB's batching).
            let mut last = first;
            let mut rows = 0;
            while last < count && (last == first || rows < data.threshold) {
                rows += states.get(last).count;
                last += 1;
            }
            finalize_batch(data, states, first, last, result, offset)?;
            first = last;
        }
        Ok(())
    }
}

/// Sorts the rows of states `first..last` together and finalizes each state.
fn finalize_batch(
    data: &SortedAggregateData,
    states: &mut States<'_, SortedState>,
    first: usize,
    last: usize,
    result: &mut Vector,
    offset: usize,
) -> Result<()> {
    let global = data.sort.global_sink_state(SortConfig::default());
    let mut local = data.sort.local_sink_state();
    let mut counts = Vec::with_capacity(last - first);
    for index in first..last {
        let state = states.get(index);
        counts.push(state.count);
        let prefix = Vector::constant(&Value::usmallint((index - first) as u16))?;
        for (columns, rows) in &state.segments {
            // The sort sinks at most one vector at a time (`SinkState`).
            for piece in rows.chunks(STANDARD_VECTOR_SIZE) {
                let selection = SelectionVector::new(piece.to_vec());
                let mut sliced = Vec::with_capacity(columns.len() + 1);
                sliced.push(prefix.clone());
                sliced.extend(columns.iter().map(|column| column.slice(&selection)));
                data.sort
                    .sink(&DataChunk::new(sliced, piece.len()), &global, &mut local)?;
            }
        }
    }
    data.sort.combine(&global, local)?;
    let chunks = match data.sort.finalize(global)? {
        Some(source) => source.collect()?,
        None => Vec::new(),
    };
    let mut chunks = chunks.into_iter();
    let mut current: Option<(DataChunk, usize)> = None;
    // The wrapped aggregate's state of one group lives only while the group is finalized
    // (its rows were charged when they were buffered): it is not charged again.
    for (index, &rows) in counts.iter().enumerate() {
        let mut state = AggregateState::new(&data.function);
        let mut remaining = rows;
        while remaining > 0 {
            let (chunk, consumed) = match current.take() {
                Some(entry) => entry,
                None => (
                    chunks
                        .next()
                        .ok_or_else(|| Error::internal("sorted aggregate lost rows"))?,
                    0,
                ),
            };
            let take = remaining.min(chunk.len() - consumed);
            let selection =
                SelectionVector::new((consumed as u32..(consumed + take) as u32).collect::<Vec<_>>());
            let arguments: Vec<Vector> = chunk
                .columns()
                .iter()
                .take(data.arguments)
                .map(|column| column.slice(&selection))
                .collect();
            state.update(&arguments, data.inner_input(None), take)?;
            remaining -= take;
            if consumed + take < chunk.len() {
                current = Some((chunk, consumed + take));
            }
        }
        state.finalize(data.inner_input(None), result, offset + first + index)?;
    }
    Ok(())
}

/// The result of [`bind_sorted_aggregate`].
#[derive(Debug)]
pub struct SortedBinding {
    /// The wrapper aggregate.
    pub function: AggregateFunction,
    /// Its bind data.
    pub bind_data: Arc<dyn FunctionData>,
    /// Whether the ordering expressions must be appended to the aggregate's arguments.
    pub append_orders: bool,
}

/// Wraps `function` so its input is sorted by `orders` first (DuckDB's
/// `FunctionBinder::BindSortedAggregate`).
///
/// `argument_types` are the types of the aggregate's argument expressions. The wrapper's
/// inputs are the aggregate's arguments followed — when any ordering does not
/// match an argument ([`SortedBinding::append_orders`]) — by every ordering expression, in
/// order.
pub fn bind_sorted_aggregate(
    function: AggregateFunction,
    bind_info: Option<Arc<dyn FunctionData>>,
    argument_types: &[LogicalType],
    orders: &[SortedOrder],
) -> Result<SortedBinding> {
    let arguments = argument_types.len();
    let sorted_on_args = orders.iter().all(|order| order.argument.is_some());
    let mut buffered: Vec<usize> = (0..arguments).collect();
    let mut buffered_types = argument_types.to_vec();
    // The sort chunk is the state index followed by the buffered columns.
    let mut sort_columns = vec![SortColumn {
        column: 0,
        modifiers: OrderModifiers::new(OrderType::Ascending, NullOrder::NullsFirst),
        stats: None,
    }];
    for (index, order) in orders.iter().enumerate() {
        let column = if let Some(argument) = order.argument {
            argument + 1
        } else {
            buffered.push(arguments + index);
            buffered_types.push(order.ty.clone());
            buffered.len()
        };
        sort_columns.push(SortColumn {
            column,
            modifiers: order.modifiers,
            stats: None,
        });
    }
    let mut sort_types = vec![LogicalType::USMALLINT];
    sort_types.extend(buffered_types.iter().cloned());
    let buffer_manager = BufferManager::new(BufferManagerConfig::default())?;
    let sort = Sort::new(
        buffer_manager,
        sort_columns,
        &sort_types,
        Some((1..=arguments).collect()),
    )?;
    let mut input_types = argument_types.to_vec();
    if !sorted_on_args {
        input_types.extend(orders.iter().map(|order| order.ty.clone()));
    }
    let mut wrapper = AggregateFunction::new(
        Arc::clone(&function.name),
        input_types,
        function.return_type.clone(),
        Typed(SortedAggregate),
    );
    wrapper.null_handling = function.null_handling;
    let data = SortedAggregateData {
        function,
        bind_info,
        buffered,
        buffer_types: buffered_types,
        orders: orders.to_vec(),
        arguments,
        sort,
        threshold: DEFAULT_THRESHOLD,
    };
    Ok(SortedBinding {
        function: wrapper,
        bind_data: Arc::new(data),
        append_orders: !sorted_on_args,
    })
}

/// The struct of a buffered row of an ordered aggregate state: the buffered columns named
/// `v0`, `v1`, ... (2.0.1's `BufferStructType`).
pub fn buffer_struct_type(types: &[LogicalType]) -> LogicalType {
    LogicalType::struct_type(
        types
            .iter()
            .enumerate()
            .map(|(index, ty)| (format!("v{index}").into(), ty.clone()))
            .collect(),
    )
}

/// 2.0.1's `FunctionBinder::BindSortedAggregateState`: the sorted wrapper of `function`
/// over an exported buffer whose rows are `buffer_types` (the leading `argument_count`
/// columns are the aggregate's arguments) sorted by `orders` (`(column, modifiers)`). The
/// wrapper's inputs are the buffered columns.
pub fn bind_sorted_aggregate_state(
    function: AggregateFunction,
    bind_info: Option<Arc<dyn FunctionData>>,
    buffer_types: &[LogicalType],
    orders: &[(usize, OrderModifiers)],
    argument_count: usize,
) -> Result<SortedBinding> {
    let inner_arguments = &function.arguments;
    if argument_count != inner_arguments.len() || argument_count > buffer_types.len() {
        return Err(Error::binder(format!(
            "Aggregate state for {} has {} state columns, expected at least {}",
            function.name,
            buffer_types.len(),
            inner_arguments.len()
        )));
    }
    for (index, argument) in inner_arguments.iter().enumerate() {
        if argument.is_complete() && buffer_types[index] != *argument {
            return Err(Error::binder(format!(
                "Aggregate state for {} has state column {index} of type {}, expected {argument}",
                function.name, buffer_types[index]
            )));
        }
    }
    let mut sort_columns = vec![SortColumn {
        column: 0,
        modifiers: OrderModifiers::new(OrderType::Ascending, NullOrder::NullsFirst),
        stats: None,
    }];
    for &(column, modifiers) in orders {
        sort_columns.push(SortColumn {
            column: column + 1,
            modifiers,
            stats: None,
        });
    }
    let mut sort_types = vec![LogicalType::USMALLINT];
    sort_types.extend(buffer_types.iter().cloned());
    let buffer_manager = BufferManager::new(BufferManagerConfig::default())?;
    let sort = Sort::new(
        buffer_manager,
        sort_columns,
        &sort_types,
        Some((1..=argument_count).collect()),
    )?;
    let mut wrapper = AggregateFunction::new(
        Arc::clone(&function.name),
        buffer_types.to_vec(),
        function.return_type.clone(),
        Typed(SortedAggregate),
    );
    wrapper.null_handling = function.null_handling;
    let sorted_orders = orders
        .iter()
        .map(|&(column, modifiers)| SortedOrder {
            ty: buffer_types[column].clone(),
            modifiers,
            argument: (column < argument_count).then_some(column),
        })
        .collect();
    let data = SortedAggregateData {
        function,
        bind_info,
        buffered: (0..buffer_types.len()).collect(),
        buffer_types: buffer_types.to_vec(),
        orders: sorted_orders,
        arguments: argument_count,
        sort,
        threshold: DEFAULT_THRESHOLD,
    };
    Ok(SortedBinding {
        function: wrapper,
        bind_data: Arc::new(data),
        append_orders: false,
    })
}

/// The ORDER BY entries of an ordered aggregate state type (2.0.1's `ParseOrderBys` with
/// `OrderModifiers::Parse`): `(column, modifiers)` per key.
pub fn parse_state_orders(value: &Value, column_count: usize) -> Result<Vec<(usize, OrderModifiers)>> {
    let mut orders = Vec::new();
    if value.is_null() {
        return Ok(orders);
    }
    if value.logical_type().id() != roastedduck_types::LogicalTypeId::List {
        return Err(Error::binder(
            "to_aggregate_state: the ORDER BY argument must be a list of {column, order} structs, e.g. \
             [{'column': 1, 'order': 'DESC NULLS LAST'}]",
        ));
    }
    for entry in value.children().unwrap_or_default() {
        if entry.is_null() || entry.logical_type().id() != roastedduck_types::LogicalTypeId::Struct {
            return Err(Error::binder(
                "to_aggregate_state: each ORDER BY entry must be a {column, order} struct",
            ));
        }
        let names = entry.logical_type().struct_children().unwrap_or_default();
        let fields = entry.children().unwrap_or_default();
        let field = |name: &str| {
            names
                .iter()
                .position(|(field, _)| field.as_bytes() == name.as_bytes())
                .and_then(|index| fields.get(index))
                .filter(|value| !value.is_null())
        };
        let (Some(column), Some(order)) = (field("column"), field("order")) else {
            return Err(Error::binder(
                "to_aggregate_state: each ORDER BY entry must have a non-NULL 'column' and 'order'",
            ));
        };
        if order.logical_type().id() != roastedduck_types::LogicalTypeId::Varchar {
            return Err(Error::binder(
                "to_aggregate_state: the 'order' of an ORDER BY entry must be a string, e.g. 'DESC NULLS LAST'",
            ));
        }
        let column = roastedduck_function::cast::ValueCast::default_cast_as(column, &LogicalType::UINTEGER)?
            .as_u32()
            .unwrap_or_default() as usize;
        if column >= column_count {
            return Err(Error::binder(format!(
                "to_aggregate_state: ORDER BY column {column} is out of range (the state has {column_count} columns)"
            )));
        }
        orders.push((column, OrderModifiers::parse(order.as_str().unwrap_or_default())?));
    }
    Ok(orders)
}

/// The text of an ORDER BY key in an ordered aggregate state type
/// (`OrderModifierToString`), e.g. `DESCENDING NULLS FIRST`.
pub fn order_modifier_text(modifiers: OrderModifiers) -> String {
    let order = if modifiers.order == OrderType::Descending {
        "DESCENDING"
    } else {
        "ASCENDING"
    };
    let nulls = if modifiers.nulls == NullOrder::NullsLast {
        "NULLS LAST"
    } else {
        "NULLS FIRST"
    };
    format!("{order} {nulls}")
}
