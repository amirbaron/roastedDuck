//! `range` and `generate_series` (DuckDB's `function/table/range.cpp`): integer
//! sequences, and timestamp sequences with an interval step.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::{
    FunctionData, InOutResult, TableFunction, TableFunctionBindInput, TableFunctionBindOutput,
    TableFunctionSet, TableScanState,
};
use roastedduck_types::{DataChunk, Date, Interval, LogicalType, Timestamp, Value, Vector};

use crate::temporal::{date_add_interval, time_add_interval, timestamp_to_datetime};

/// The constant arguments of one call (the input row of DuckDB's in-out function).
#[derive(Debug)]
struct RangeBindData {
    inputs: Vec<Value>,
    generate_series: bool,
}

impl FunctionData for RangeBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The integer range of one call: `start`, `end` (exclusive) and `increment`, or an
/// empty range when an argument is NULL.
#[derive(Debug)]
struct RangeParameters {
    start: i128,
    end: i128,
    increment: i128,
    empty: bool,
}

impl FunctionData for RangeParameters {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// DuckDB's `GetParameters` and `GenerateRangeParameters` for constant arguments.
fn range_parameters(inputs: &[Value], generate_series: bool) -> Result<RangeParameters> {
    if inputs.iter().any(Value::is_null) {
        return Ok(RangeParameters {
            start: i128::from(generate_series),
            end: 0,
            increment: 1,
            empty: true,
        });
    }
    let values: Vec<i128> = inputs
        .iter()
        .map(|value| {
            value
                .as_i128()
                .ok_or_else(|| Error::internal("range argument is not an integer"))
        })
        .collect::<Result<_>>()?;
    let (start, mut end) = match values.as_slice() {
        [end] => (0, *end),
        [start, end, ..] => (*start, *end),
        [] => return Err(Error::internal("range without arguments")),
    };
    let increment = values.get(2).copied().unwrap_or(1);
    if increment == 0 {
        return Err(Error::binder("interval cannot be 0!"));
    }
    let empty = (start > end && increment > 0) || (start < end && increment < 0);
    if generate_series {
        // generate_series includes its upper bound.
        end = if increment < 0 { end - 1 } else { end + 1 };
    }
    Ok(RangeParameters {
        start,
        end,
        increment,
        empty,
    })
}

/// DuckDB's `RangeFunction`: up to `STANDARD_VECTOR_SIZE` values per call.
fn range_scan(
    bind_data: Option<&dyn FunctionData>,
    _: &[u64],
    state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let bind_data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<RangeBindData>())
        .ok_or_else(|| Error::internal("range scan without bind data"))?;
    let data = range_parameters(&bind_data.inputs, bind_data.generate_series)?;
    // Use the normalized exclusive end, which can be one past either
    // BIGINT bound for generate_series. Size the chunk before narrowing.
    let total = if data.empty {
        0
    } else {
        data.end
            .abs_diff(data.start)
            .div_ceil(data.increment.unsigned_abs())
    };
    let remaining = total.saturating_sub(u128::from(state.position));
    let count = remaining.min(STANDARD_VECTOR_SIZE as u128) as usize;
    let first = if count == 0 {
        0
    } else {
        i64::try_from(data.start + data.increment * i128::from(state.position))
            .map_err(|_| Error::internal("range position outside BIGINT"))?
    };
    let step = i64::try_from(data.increment).map_err(|_| Error::internal("range increment"))?;
    state.position = state.position.saturating_add(count as u64);
    state.progress = Some((state.position, u64::try_from(total).unwrap_or(u64::MAX)));
    chunk.set_columns(
        vec![Vector::sequence_with_count(
            LogicalType::BIGINT,
            first,
            step,
            count,
        )],
        count,
    );
    Ok(remaining > count as u128)
}

/// The bind data of a range call.
fn range_bind_data(bind_data: Option<&dyn FunctionData>) -> Option<&RangeBindData> {
    bind_data.and_then(|data| data.as_any().downcast_ref::<RangeBindData>())
}

/// DuckDB's `RangeCardinality`: `ceil((end - start) / increment)`, 0 when negative or
/// an argument is NULL.
fn range_cardinality(bind_data: Option<&dyn FunctionData>) -> Option<u64> {
    let bind_data = range_bind_data(bind_data)?;
    if bind_data.inputs.iter().any(Value::is_null) {
        return Some(0);
    }
    let values: Vec<i128> = bind_data
        .inputs
        .iter()
        .map(Value::as_i128)
        .collect::<Option<_>>()?;
    let (start, mut end) = match values.as_slice() {
        [end] => (0, *end),
        [start, end, ..] => (*start, *end),
        [] => return None,
    };
    let increment = values.get(2).copied().unwrap_or(1);
    if increment == 0 {
        return Some(0);
    }
    if bind_data.generate_series {
        end += 1;
    }
    // `Hugeint::Cast<idx_t>` yields 0 for values outside idx_t.
    let mut cardinality = u64::try_from((end - start) / increment).unwrap_or(0);
    if (end - start) % increment != 0 {
        cardinality += 1;
    }
    Some(cardinality)
}

/// DuckDB's `RangeDateTimeCardinality`: the span divided by the step in microseconds
/// (a month counting 30 days), truncated.
fn timestamp_range_cardinality(bind_data: Option<&dyn FunctionData>) -> Option<u64> {
    let bind_data = range_bind_data(bind_data)?;
    if bind_data.inputs.len() != 3 || bind_data.inputs.iter().any(Value::is_null) {
        return Some(0);
    }
    let (Some(start), Some(end), Some(step)) = (
        bind_data.inputs[0].as_timestamp(),
        bind_data.inputs[1].as_timestamp(),
        bind_data.inputs[2].as_interval(),
    ) else {
        return Some(0);
    };
    let Some(increment) = step.total_micros().filter(|&micros| micros != 0) else {
        return Some(0);
    };
    let Some(delta) = end.0.checked_sub(start.0) else {
        return Some(0);
    };
    // `idx_t(delta / increment)`: a negative quotient wraps.
    #[allow(clippy::cast_sign_loss, reason = "DuckDB converts the quotient to idx_t")]
    Some((delta / increment) as u64)
}

/// One integer overload of `range` / `generate_series`.
fn integer_overload(name: &'static str, arguments: usize, generate_series: bool) -> TableFunction {
    let mut function = TableFunction::new(name, vec![LogicalType::BIGINT; arguments])
        .with_bind(move |input: &TableFunctionBindInput<'_>| {
            let bind_data: Arc<dyn FunctionData> = Arc::new(RangeBindData {
                inputs: input.inputs.to_vec(),
                generate_series,
            });
            Ok(TableFunctionBindOutput {
                return_types: vec![LogicalType::BIGINT],
                names: vec![name.to_owned().into()],
                bind_data: Some(bind_data),
            })
        })
        .with_scan(range_scan)
        .with_in_out(range_in_out(generate_series))
        .with_cardinality(range_cardinality);
    function.positional_only_names = match arguments {
        1 => &["stop"],
        2 => &["start", "stop"],
        _ => &["start", "stop", "step"],
    };
    function.in_out = true;
    function
}

/// The timestamp range of one call (DuckDB's `RangeDateTimeLocalState`), or `None` for
/// an empty range.
#[derive(Debug)]
struct TimestampRange {
    start: Timestamp,
    end: Timestamp,
    increment: Interval,
    /// Whether the range ascends (DuckDB's `greater_than_check`).
    ascending: bool,
    inclusive: bool,
}

impl TimestampRange {
    /// The table function uses `Interval::TryAdd`. An unrepresentable next
    /// timestamp ends this series, including when the bound is `INT64_MIN`
    /// (below the negative infinity sentinel).
    fn next(&self, current: Timestamp) -> Result<Option<Timestamp>> {
        let (date, time) = timestamp_to_datetime(current)?;
        let next_date = match date_add_interval(date, self.increment) {
            Ok(next) => next,
            Err(error) if matches!(error.kind(), ErrorKind::OutOfRange | ErrorKind::Conversion) => return Ok(None),
            Err(error) => return Err(error),
        };
        let (time, carry) = time_add_interval(time, self.increment);
        Ok(next_date
            .0
            .checked_add(carry)
            .and_then(|days| Timestamp::from_datetime(Date(days), time)))
    }

    /// DuckDB's `RangeDateTimeLocalState::Finished`.
    fn finished(&self, current: Timestamp) -> bool {
        match (self.ascending, self.inclusive) {
            (true, true) => current > self.end,
            (true, false) => current >= self.end,
            (false, true) => current < self.end,
            (false, false) => current <= self.end,
        }
    }
}

/// DuckDB's `GenerateRangeDateTimeParameters`.
fn timestamp_range(inputs: &[Value], inclusive: bool) -> Result<Option<TimestampRange>> {
    if inputs.iter().any(Value::is_null) {
        return Ok(None);
    }
    let bound = |value: &Value| {
        value
            .as_timestamp()
            .ok_or_else(|| Error::internal("range bound is not a timestamp"))
    };
    let (start, end) = (bound(&inputs[0])?, bound(&inputs[1])?);
    let increment = inputs[2]
        .as_interval()
        .ok_or_else(|| Error::internal("range step is not an interval"))?;
    if !start.is_finite() || !end.is_finite() {
        return Err(Error::binder("RANGE with infinite bounds is not supported"));
    }
    if increment.months == 0 && increment.days == 0 && increment.micros == 0 {
        return Err(Error::binder("interval cannot be 0!"));
    }
    let ascending = increment.months > 0 || increment.days > 0 || increment.micros > 0;
    if ascending && (increment.months < 0 || increment.days < 0 || increment.micros < 0) {
        return Err(Error::binder(
            "RANGE with composite interval that has mixed signs is not supported",
        ));
    }
    let empty = if ascending { start > end } else { start < end };
    Ok((!empty).then_some(TimestampRange {
        start,
        end,
        increment,
        ascending,
        inclusive,
    }))
}

/// DuckDB's `RangeDateTimeFunction`: up to `STANDARD_VECTOR_SIZE` timestamps per call;
/// the scan state keeps the next timestamp.
fn timestamp_range_scan(
    bind_data: Option<&dyn FunctionData>,
    _: &[u64],
    state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let bind_data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<RangeBindData>())
        .ok_or_else(|| Error::internal("range scan without bind data"))?;
    let mut output = Vector::flat(LogicalType::TIMESTAMP, STANDARD_VECTOR_SIZE);
    let Some(range) = timestamp_range(&bind_data.inputs, bind_data.generate_series)? else {
        chunk.set_columns(vec![output], 0);
        return Ok(false);
    };
    let mut current = match state
        .local
        .as_ref()
        .and_then(|local| local.downcast_ref::<Timestamp>())
    {
        Some(&next) => next,
        None => range.start,
    };
    let mut count = 0;
    let mut past_range = false;
    {
        let values = output.values_mut::<Timestamp>();
        while count < STANDARD_VECTOR_SIZE && !range.finished(current) {
            values[count] = current;
            count += 1;
            let Some(next) = range.next(current)? else {
                past_range = true;
                break;
            };
            current = next;
        }
    }
    state.local = Some(Box::new(current));
    // Months are not a fixed number of microseconds. Measure the actual
    // interval covered rather than dividing by the estimated cardinality.
    state.progress = Some((
        current.0.abs_diff(range.start.0),
        range.end.0.abs_diff(range.start.0),
    ));
    state.position += count as u64;
    chunk.set_columns(vec![output], count);
    Ok(!past_range && count == STANDARD_VECTOR_SIZE)
}

/// One timestamp overload (`range(TIMESTAMP, TIMESTAMP, INTERVAL)`).
fn timestamp_overload(name: &'static str, generate_series: bool) -> TableFunction {
    let timestamp = LogicalType::TIMESTAMP;
    let mut function = TableFunction::new(name, vec![timestamp.clone(), timestamp, LogicalType::INTERVAL])
        .with_bind(move |input: &TableFunctionBindInput<'_>| {
            let bind_data: Arc<dyn FunctionData> = Arc::new(RangeBindData {
                inputs: input.inputs.to_vec(),
                generate_series,
            });
            Ok(TableFunctionBindOutput {
                return_types: vec![LogicalType::TIMESTAMP],
                names: vec![name.to_owned().into()],
                bind_data: Some(bind_data),
            })
        })
        .with_scan(timestamp_range_scan)
        .with_in_out(timestamp_range_in_out(generate_series))
        .with_cardinality(timestamp_range_cardinality);
    function.positional_only_names = &["start", "stop", "step"];
    function.in_out = true;
    function
}

/// The progress of the in-out form of the integer `range` (DuckDB's
/// `RangeFunctionLocalState`).
#[derive(Debug, Default)]
struct RangeInOutState {
    initialized_row: bool,
    current_input_row: usize,
    current_idx: i128,
    start: i128,
    end: i128,
    increment: i128,
    empty_range: bool,
}

impl RangeInOutState {
    /// DuckDB's `GenerateRangeParameters` for input row `row`.
    fn generate_parameters(&mut self, input: &DataChunk, row: usize, generate_series: bool) -> Result<()> {
        let values: Vec<Value> = input
            .columns()
            .iter()
            .map(|column| column.get_value(row))
            .collect();
        if values.iter().any(Value::is_null) {
            // Like DuckDB, `empty_range` keeps its value here.
            self.start = i128::from(generate_series);
            self.end = 0;
            self.increment = 1;
            return Ok(());
        }
        let numbers: Vec<i128> = values
            .iter()
            .map(|value| {
                value
                    .as_i128()
                    .ok_or_else(|| Error::internal("range argument is not an integer"))
            })
            .collect::<Result<_>>()?;
        (self.start, self.end) = match numbers.as_slice() {
            [end] => (0, *end),
            [start, end, ..] => (*start, *end),
            [] => return Err(Error::internal("Unsupported parameter count for range function")),
        };
        self.increment = numbers.get(2).copied().unwrap_or(1);
        if self.increment == 0 {
            return Err(Error::binder("interval cannot be 0!"));
        }
        self.empty_range =
            (self.start > self.end && self.increment > 0) || (self.start < self.end && self.increment < 0);
        if generate_series {
            self.end = if self.increment < 0 {
                self.end - 1
            } else {
                self.end + 1
            };
        }
        Ok(())
    }
}

/// DuckDB's in-out `RangeFunction`: each input row's sequence, in sequence vectors of at
/// most `STANDARD_VECTOR_SIZE` values.
fn range_in_out(
    generate_series: bool,
) -> impl Fn(Option<&dyn FunctionData>, &mut TableScanState, &DataChunk, &mut DataChunk) -> Result<InOutResult>
+ Send
+ Sync {
    move |_, scan_state, input, output| {
        let state = scan_state
            .local
            .get_or_insert_with(|| Box::new(RangeInOutState::default()))
            .downcast_mut::<RangeInOutState>()
            .ok_or_else(|| Error::internal("range in-out state of another function"))?;
        loop {
            if !state.initialized_row {
                if state.current_input_row >= input.len() {
                    state.current_input_row = 0;
                    state.initialized_row = false;
                    output.set_columns(vec![Vector::flat(LogicalType::BIGINT, 1)], 0);
                    return Ok(InOutResult::NeedMoreInput);
                }
                state.generate_parameters(input, state.current_input_row, generate_series)?;
                state.initialized_row = true;
                state.current_idx = 0;
            }
            if state.empty_range {
                output.set_columns(vec![Vector::flat(LogicalType::BIGINT, 1)], 0);
                state.current_input_row += 1;
                state.initialized_row = false;
                return Ok(InOutResult::HaveMoreOutput);
            }
            let current = state.start + state.increment * state.current_idx;
            let Ok(first) = i64::try_from(current) else {
                state.current_input_row += 1;
                state.initialized_row = false;
                continue;
            };
            let offset = if state.increment < 0 { 1 } else { -1 };
            let remaining = ((state.end - current + (state.increment + offset)) / state.increment)
                .clamp(0, STANDARD_VECTOR_SIZE as i128);
            if remaining == 0 {
                state.current_input_row += 1;
                state.initialized_row = false;
                continue;
            }
            let increment = i64::try_from(state.increment).map_err(|_| Error::internal("range increment"))?;
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "at most STANDARD_VECTOR_SIZE"
            )]
            let count = remaining as usize;
            output.set_columns(
                vec![Vector::sequence_with_count(
                    LogicalType::BIGINT,
                    first,
                    increment,
                    count,
                )],
                count,
            );
            state.current_idx += remaining;
            return Ok(InOutResult::HaveMoreOutput);
        }
    }
}

/// The progress of the in-out form of the timestamp `range` (DuckDB's
/// `RangeDateTimeLocalState`).
#[derive(Debug, Default)]
struct TimestampInOutState {
    initialized_row: bool,
    current_input_row: usize,
    current: Timestamp,
    range: Option<TimestampRange>,
    empty_range: bool,
}

/// DuckDB's in-out `RangeDateTimeFunction`.
fn timestamp_range_in_out(
    generate_series: bool,
) -> impl Fn(Option<&dyn FunctionData>, &mut TableScanState, &DataChunk, &mut DataChunk) -> Result<InOutResult>
+ Send
+ Sync {
    move |_, scan_state, input, output| {
        let state = scan_state
            .local
            .get_or_insert_with(|| Box::new(TimestampInOutState::default()))
            .downcast_mut::<TimestampInOutState>()
            .ok_or_else(|| Error::internal("range in-out state of another function"))?;
        loop {
            if !state.initialized_row {
                if state.current_input_row >= input.len() {
                    state.current_input_row = 0;
                    state.initialized_row = false;
                    output.set_columns(vec![Vector::flat(LogicalType::TIMESTAMP, 1)], 0);
                    return Ok(InOutResult::NeedMoreInput);
                }
                let row = state.current_input_row;
                let values: Vec<Value> = input
                    .columns()
                    .iter()
                    .map(|column| column.get_value(row))
                    .collect();
                // `GenerateRangeDateTimeParameters`: a NULL argument gives an empty range.
                state.empty_range = false;
                state.range = if values.iter().any(Value::is_null) {
                    None
                } else {
                    let range = timestamp_range(&values, generate_series)?;
                    state.empty_range = range.is_none();
                    range
                };
                state.initialized_row = true;
                state.current = state.range.as_ref().map_or(Timestamp(0), |range| range.start);
            }
            let Some(range) = state.range.as_ref().filter(|_| !state.empty_range) else {
                output.set_columns(vec![Vector::flat(LogicalType::TIMESTAMP, 1)], 0);
                state.current_input_row += 1;
                state.initialized_row = false;
                if state.empty_range {
                    return Ok(InOutResult::HaveMoreOutput);
                }
                continue;
            };
            let mut column = Vector::flat(LogicalType::TIMESTAMP, STANDARD_VECTOR_SIZE);
            let mut size = 0;
            {
                let values = column.values_mut::<Timestamp>();
                while size < STANDARD_VECTOR_SIZE && !range.finished(state.current) {
                    values[size] = state.current;
                    size += 1;
                    let Some(next) = range.next(state.current)? else {
                        // The current chunk still belongs to this input. On
                        // re-entry start the next row, never replay this one.
                        state.current_input_row += 1;
                        state.initialized_row = false;
                        break;
                    };
                    state.current = next;
                }
            }
            if size == 0 {
                state.current_input_row += 1;
                state.initialized_row = false;
                continue;
            }
            output.set_columns(vec![column], size);
            return Ok(InOutResult::HaveMoreOutput);
        }
    }
}

/// `range` or `generate_series` with all overloads, in DuckDB's order.
fn range_set(name: &'static str, generate_series: bool) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(name);
    for arguments in 1..=3 {
        set.add(integer_overload(name, arguments, generate_series));
    }
    set.add(timestamp_overload(name, generate_series));
    for function in &mut set.functions {
        function.is_repeatable = Some(|_| true);
    }
    set
}

/// `range` and `generate_series`.
pub fn range_functions() -> Vec<TableFunctionSet> {
    vec![range_set("range", false), range_set("generate_series", true)]
}
