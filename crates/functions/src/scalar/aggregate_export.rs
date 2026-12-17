//! `finalize`, `combine`, `to_aggregate_state` and the `combine_aggr` aggregate (DuckDB
//! 2.0.1's `function/scalar/system/aggregate_export.cpp`): read back, merge and build the
//! `AGGREGATE_STATE` values of `EXPORT_STATE` aggregates.
//!
//! An aggregate state type is the state's logical type aliased `AGGREGATE_STATE`, with
//! the aggregate's name and signature (`function_name`, `parameters`) in its extension
//! info. Every function here binds the aggregate again from that info
//! (`BindAggregateStateInternal` / `BindExportedAggregate`) and moves the states through
//! the aggregate's import and export (`AggregateStateSerialization`).

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::aggregate::{
    AggregateFunction, AggregateFunctionSet, AggregateInput, AggregateOps, OwnedStates, StateLayout, StateMemory,
    StatePtr, StateTypeInput, aggregate_state_type,
};
use roastedduck_function::{
    AggregateResolver, BindInput, FunctionData, FunctionState, NullHandling, ScalarFunction, ScalarFunctionSet,
};
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

/// The aggregate whose states are read (`ExportAggregateBindData`).
#[derive(Debug)]
struct ExportAggregateBindData {
    aggregate: AggregateFunction,
    bind_data: Option<Arc<dyn FunctionData>>,
    /// The state's logical type (the layout, without the alias).
    state_type: LogicalType,
}

impl FunctionData for ExportAggregateBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl ExportAggregateBindData {
    fn input(&self) -> AggregateInput<'_> {
        AggregateInput::with_bind_data(self.bind_data.as_deref())
    }

    /// The input of the aggregate's calls on states owned by the caller of `combine_aggr`,
    /// charging their growth to the caller's `memory`.
    fn input_with<'a>(&'a self, memory: Option<&'a StateMemory>) -> AggregateInput<'a> {
        AggregateInput {
            bind_data: self.bind_data.as_deref(),
            memory,
        }
    }
}

/// `ParseStateParameters`: the argument types of a state type's `parameters` property,
/// and the constants of the arguments that were bound to one.
fn parse_state_parameters(parameters: &Value) -> Result<(Vec<LogicalType>, BTreeMap<usize, Value>)> {
    let mut argument_types = Vec::new();
    let mut constants = BTreeMap::new();
    for value in parameters.children().unwrap_or_default() {
        let index = argument_types.len();
        if let Some(ty) = value.as_type().filter(|_| !value.is_null()) {
            argument_types.push(ty.clone());
            continue;
        }
        if !value.is_null() && value.logical_type().id() == LogicalTypeId::Struct {
            let children = value.children().unwrap_or_default();
            let ty = children.first().and_then(Value::as_type);
            let (Some(ty), Some(constant)) = (ty, children.get(1)) else {
                return Err(Error::internal(
                    "Aggregate state parameter entry should be a (type, value) pair",
                ));
            };
            argument_types.push(ty.clone());
            if !constant.is_null()
                && let Some(variant) = roastedduck_types::variant::VariantData::from_value(constant)?
            {
                // The constant as it was bound (not cast to the declared argument type),
                // `VariantValue::GetValue`.
                constants.insert(index, variant.to_sql_value(0)?);
            }
            continue;
        }
        return Err(Error::internal(
            "Aggregate state object should have a property called parameters that is a list of types",
        ));
    }
    Ok((argument_types, constants))
}

/// The aggregate bound for an aggregate state type, and its state layout.
fn bind_exported(
    resolver: &dyn AggregateResolver,
    name: &str,
    argument_types: &[LogicalType],
    constants: &BTreeMap<usize, Value>,
) -> Result<ExportAggregateBindData> {
    let bound = resolver.bind_exported_aggregate(name, argument_types, constants)?;
    let aggregate = bound.function;
    let layout = state_layout(&aggregate, bound.bind_data.as_ref())?;
    Ok(ExportAggregateBindData {
        aggregate,
        bind_data: bound.bind_data,
        state_type: layout.ty,
    })
}

/// `AggregateFunction::GetStateType` of a bound aggregate.
fn state_layout(aggregate: &AggregateFunction, bind_data: Option<&Arc<dyn FunctionData>>) -> Result<StateLayout> {
    aggregate
        .ops
        .state_type(&StateTypeInput {
            return_type: &aggregate.return_type,
            arguments: &aggregate.signature_arguments(),
            bind_data: bind_data.map(|data| &**data),
        })
        .ok_or_else(|| {
            Error::binder(format!(
                "Aggregate function \"{}\" does not have a state type callback defined - cannot convert to its state",
                aggregate.name
            ))
        })
}

/// `BindAggregateStateInternal`: binds the aggregate named by the aggregate state type of
/// argument 0 again.
fn bind_aggregate_state_internal(
    function_name: &str,
    input: &BindInput<'_>,
) -> Result<ExportAggregateBindData> {
    let state_type = input
        .argument_types
        .first()
        .cloned()
        .unwrap_or(LogicalType::SQLNULL);
    if state_type.id() == LogicalTypeId::Unknown {
        return Err(crate::parameter_not_resolved());
    }
    if !state_type.is_aggregate_state() {
        return Err(Error::binder(format!(
            "Can only {function_name} {state_type}, not AGGREGATE_STATE"
        )));
    }
    let properties = state_type
        .extension_info()
        .map(|info| &info.properties);
    let name = properties
        .and_then(|properties| properties.get("function_name"))
        .filter(|value| !value.is_null() && value.logical_type().id() == LogicalTypeId::Varchar)
        .and_then(Value::as_str)
        .ok_or_else(|| {
            Error::internal("Aggregate state object should have a property called function_name that is a string")
        })?
        .to_owned();
    let parameters = properties
        .and_then(|properties| properties.get("parameters"))
        .filter(|value| !value.is_null() && value.logical_type().id() == LogicalTypeId::List)
        .ok_or_else(|| {
            Error::internal(
                "Aggregate state object should have a property called parameters that is a list of types",
            )
        })?;
    let (argument_types, constants) = parse_state_parameters(parameters)?;
    let resolver = input
        .aggregates
        .ok_or_else(|| Error::internal("aggregate state function bound without an aggregate resolver"))?;
    let inner = bind_exported(resolver, &name, &argument_types, &constants)?;
    let Some(order_value) = properties.and_then(|properties| properties.get("order_bys")) else {
        // A plain (non-ordered) aggregate state.
        return Ok(inner);
    };
    // An ordered aggregate state: the value is the buffer (LIST of the buffered struct);
    // reconstruct the sorted wrapper around the aggregate.
    let buffer = list_struct_fields(&state_type)
        .ok_or_else(|| Error::internal("ordered aggregate state is not a LIST of STRUCTs"))?;
    let orders = crate::aggregate::sorted::parse_state_orders(order_value, buffer.len())?;
    bind_ordered(&name, inner, &buffer, &orders)
}

/// The fields of a `LIST(STRUCT(...))` type.
fn list_struct_fields(ty: &LogicalType) -> Option<Vec<(roastedduck_common::ByteString, LogicalType)>> {
    let child = ty.child_type().filter(|_| ty.id() == LogicalTypeId::List)?;
    if child.id() != LogicalTypeId::Struct {
        return None;
    }
    Some(child.struct_children()?.to_vec())
}

/// The types of struct fields.
fn field_types(fields: &[(roastedduck_common::ByteString, LogicalType)]) -> Vec<LogicalType> {
    fields.iter().map(|(_, ty)| ty.clone()).collect()
}

/// The re-bind of an ordered aggregate state (the end of `BindAggregateStateInternal`):
/// the leading buffered columns are the inner aggregate's bound arguments.
fn bind_ordered(
    name: &str,
    inner: ExportAggregateBindData,
    buffer: &[(roastedduck_common::ByteString, LogicalType)],
    orders: &[(usize, crate::aggregate::sorted::OrderModifiers)],
) -> Result<ExportAggregateBindData> {
    let buffer_types = field_types(buffer);
    let argument_count = inner.aggregate.arguments.len();
    if argument_count == 0 {
        return Err(Error::binder(format!(
            "Aggregate \"{name}\" has no arguments and cannot have an ordered aggregate state"
        )));
    }
    if argument_count > buffer_types.len() {
        return Err(Error::binder(format!(
            "to_aggregate_state: argument count {argument_count} exceeds the number of state columns ({})",
            buffer_types.len()
        )));
    }
    let binding = crate::aggregate::sorted::bind_sorted_aggregate_state(
        inner.aggregate,
        inner.bind_data,
        &buffer_types,
        orders,
        argument_count,
    )?;
    Ok(ExportAggregateBindData {
        aggregate: binding.function,
        bind_data: Some(binding.bind_data),
        state_type: LogicalType::list(LogicalType::struct_type(buffer.to_vec())),
    })
}

/// `BindAggregateState`: the bind of `finalize` and `combine`.
fn bind_aggregate_state(function: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    let name = String::from_utf8_lossy(function.name.as_bytes()).into_owned();
    let data = bind_aggregate_state_internal(&name, input)?;
    // combine: both arguments must be states of the same function and signature.
    if let [left, right] = input.argument_types
        && left != right
    {
        if left.is_aggregate_state() && right.is_aggregate_state() {
            let property = |ty: &LogicalType, key: &str| {
                ty.extension_info()
                    .and_then(|info| info.properties.get(key))
                    .cloned()
            };
            let (left_name, right_name) = (property(left, "function_name"), property(right, "function_name"));
            if left_name.is_some() && left_name == right_name {
                let render = |value: Option<Value>| {
                    value.map_or_else(|| "?".to_owned(), |value| value.to_varchar().unwrap_or_default())
                };
                return Err(Error::binder(format!(
                    "Cannot COMBINE aggregate states of \"{}\" that were created with different parameters: {} <> {}",
                    render(left_name),
                    render(property(left, "parameters")),
                    render(property(right, "parameters"))
                )));
            }
        }
        return Err(Error::binder(format!(
            "Cannot COMBINE aggregate states from different functions, {left} <> {right}"
        )));
    }
    let state_type = input.argument_types[0].clone();
    for argument in &mut function.arguments {
        *argument = state_type.clone();
    }
    function.return_type = if function.name.as_bytes() == b"finalize" {
        data.aggregate.return_type.clone()
    } else {
        state_type
    };
    // These run the finalize or combine of the aggregate, which can throw.
    function.set_fallible();
    Ok(Some(Arc::new(data)))
}

fn bind_data(state: &FunctionState) -> Result<&ExportAggregateBindData> {
    state
        .bind_data
        .as_deref()
        .and_then(|data| data.as_any().downcast_ref::<ExportAggregateBindData>())
        .ok_or_else(|| Error::internal("aggregate state function without bind data"))
}

/// Initialised states of the aggregate loaded from rows `0..count` of `values`.
fn load_states(data: &ExportAggregateBindData, values: &Vector, count: usize) -> Result<OwnedStates> {
    let states = OwnedStates::new(Arc::clone(&data.aggregate.ops), count);
    let pointers = states.pointers();
    // SAFETY: the states were initialised by `OwnedStates` and are exclusive here.
    unsafe {
        data.aggregate
            .ops
            .import_states(values, &pointers, data.input(), &data.state_type)?;
    }
    Ok(states)
}

/// `AggregateStateFinalize`.
fn aggregate_state_finalize(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let data = bind_data(state)?;
    let count = args.len();
    let input = args.column(0);
    let states = load_states(data, input, count)?;
    let pointers = states.pointers();
    *result = Vector::flat(result.logical_type().clone(), count);
    // SAFETY: the states are initialised states of the aggregate.
    unsafe {
        data.aggregate
            .ops
            .finalize(&pointers, data.input(), result, 0)?;
    }
    for row in 0..count {
        if input.is_null(row) {
            result.set_null(row);
        }
    }
    Ok(())
}

/// `AggregateStateCombine`.
fn aggregate_state_combine(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let data = bind_data(state)?;
    let count = args.len();
    let (left, right) = (args.column(0), args.column(1));
    if left.logical_type().physical_type() != right.logical_type().physical_type() {
        return Err(Error::new(
            ErrorKind::Io,
            format!(
                "Aggregate state combine type mismatch, expect {}, got {}",
                left.logical_type(),
                right.logical_type()
            ),
        ));
    }
    let sources = load_states(data, left, count)?;
    let targets = load_states(data, right, count)?;
    let (source, target) = (sources.pointers(), targets.pointers());
    *result = Vector::flat(result.logical_type().clone(), count);
    // SAFETY: both sets are initialised, distinct states of the aggregate.
    unsafe {
        data.aggregate.ops.combine(&source, &target, data.input())?;
        data.aggregate
            .ops
            .export_states(&target, data.input(), &data.state_type, result, 0)?;
    }
    // Rows where both inputs are NULL have no meaningful combined state.
    for row in 0..count {
        if left.is_null(row) && right.is_null(row) {
            result.set_null(row);
        }
    }
    Ok(())
}

/// `FinalizeFun` and `CombineFun`.
pub fn aggregate_export_functions() -> Vec<ScalarFunctionSet> {
    let make = |name: &'static str, arguments: Vec<LogicalType>, return_type: LogicalType, kernel| {
        let mut function = ScalarFunction::new(name, arguments, return_type, kernel)
            .with_bind(bind_aggregate_state)
            // `ExportStateScalarSerialize`.
            .with_serialize(|_, _, _| Err(Error::not_implemented("FIXME: export state serialize")));
        function.null_handling = NullHandling::Special;
        let mut set = ScalarFunctionSet::new(name);
        set.add(function);
        set
    };
    vec![
        make(
            "finalize",
            vec![LogicalType::ANY],
            LogicalType::INVALID,
            aggregate_state_finalize as fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()>,
        ),
        make(
            "combine",
            vec![LogicalType::ANY, LogicalType::ANY],
            LogicalType::ANY,
            aggregate_state_combine,
        ),
        to_aggregate_state_functions(),
    ]
}

/// `ParseSignatureType`: one entry of `to_aggregate_state`'s signature list, a TYPE value
/// or a string naming a type.
fn parse_signature_type(input: &BindInput<'_>, value: &Value) -> Result<LogicalType> {
    if value.is_null() {
        return Err(Error::binder(
            "to_aggregate_state: the signature cannot contain NULL values",
        ));
    }
    if let Some(ty) = value.as_type() {
        return Ok(ty.clone());
    }
    if value.logical_type().id() == LogicalTypeId::Varchar {
        let name = value.as_str().unwrap_or_default();
        // ANY describes a canonical aggregate argument, not an ordinary SQL value type.
        if name.eq_ignore_ascii_case("ANY") {
            return Ok(LogicalType::ANY);
        }
        let resolver = input
            .aggregates
            .ok_or_else(|| Error::internal("to_aggregate_state bound without an aggregate resolver"))?;
        return resolver.parse_type(name);
    }
    Err(Error::binder(
        "to_aggregate_state: the signature must be a list of types",
    ))
}

/// The value of constant argument `index` of a `to_aggregate_state` call
/// (`BindFunctionInput::GetConstant`).
fn constant_argument(input: &BindInput<'_>, index: usize, accept_null: bool) -> Result<Value> {
    const NAMES: [&str; 5] = ["data", "name", "signature", "constant_parameters", "order_by"];
    let value = input
        .constants
        .get(index)
        .cloned()
        .flatten()
        .ok_or_else(|| {
            Error::binder(
                "to_aggregate_state: the aggregate name, signature and constant parameters must be constant",
            )
        })?;
    if !accept_null && value.is_null() {
        return Err(Error::binder(format!(
            "The {} argument in function to_aggregate_state must not be NULL",
            NAMES[index]
        )));
    }
    Ok(value)
}

/// `ParseConstantParameters`: the optional fourth argument of `to_aggregate_state`.
fn parse_constant_parameters(constants: &Value, argument_count: usize) -> Result<BTreeMap<usize, Value>> {
    let mut result = BTreeMap::new();
    if constants.is_null() {
        return Ok(result);
    }
    if constants.logical_type().id() != LogicalTypeId::List {
        return Err(Error::binder(
            "to_aggregate_state: the constant parameters must be a list with one entry per argument (use NULL for \
             arguments that are not bound to a constant), e.g. [NULL, '|']",
        ));
    }
    let children = constants.children().unwrap_or_default();
    if children.len() != argument_count {
        return Err(Error::binder(format!(
            "to_aggregate_state: the constant parameters list has {} entries but the aggregate has {} arguments - \
             it must have exactly one entry per argument (use NULL for arguments that are not bound to a constant)",
            children.len(),
            argument_count
        )));
    }
    for (index, child) in children.iter().enumerate() {
        if !child.is_null() {
            result.insert(index, child.clone());
        }
    }
    Ok(result)
}

/// `BindToAggregateState`.
fn bind_to_aggregate_state(function: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    for index in 1..input.argument_types.len() {
        if input.argument_types[index].id() == LogicalTypeId::Unknown {
            return Err(crate::parameter_not_resolved());
        }
        if input.constants.get(index).is_none_or(Option::is_none) {
            return Err(Error::binder(
                "to_aggregate_state: the aggregate name, signature and constant parameters must be constant",
            ));
        }
    }
    let name_value = constant_argument(input, 1, false)?;
    let function_name = name_value.default_cast_as(&LogicalType::VARCHAR)?;
    let function_name = function_name.as_str().unwrap_or_default().to_owned();
    let signature = constant_argument(input, 2, false)?;
    if signature.logical_type().id() != LogicalTypeId::List {
        return Err(Error::binder(
            "to_aggregate_state: the signature must be a list of types",
        ));
    }
    let mut argument_types = Vec::new();
    for entry in signature.children().unwrap_or_default() {
        argument_types.push(parse_signature_type(input, entry)?);
    }
    let mut constants = if input.argument_types.len() > 3 {
        parse_constant_parameters(&constant_argument(input, 3, true)?, argument_types.len())?
    } else {
        BTreeMap::new()
    };
    for (index, constant) in &mut constants {
        // Cast each constant to the argument type declared in the signature.
        *constant = constant.default_cast_as(&argument_types[*index])?;
    }
    let resolver = input
        .aggregates
        .ok_or_else(|| Error::internal("to_aggregate_state bound without an aggregate resolver"))?;
    let bound = resolver.bind_exported_aggregate(&function_name, &argument_types, &constants)?;
    let aggregate = bound.function;
    let layout = state_layout(&aggregate, bound.bind_data.as_ref())?;
    if input.argument_types.len() > 4 {
        // An ordered aggregate state: the value is the buffer (a LIST of STRUCTs), the
        // fifth argument the ORDER BY.
        let state_type = &input.argument_types[0];
        let Some(mut buffer) = list_struct_fields(state_type) else {
            return Err(Error::binder(
                "to_aggregate_state: an ordered aggregate state value must be a LIST of STRUCTs (the buffer of \
                 values), e.g. [{'v0': ...}, ...]",
            ));
        };
        let column_count = buffer.len();
        // The leading buffered columns are the aggregate's arguments: cast them to the
        // argument types.
        if aggregate.arguments.is_empty() {
            return Err(Error::binder(format!(
                "to_aggregate_state: aggregate \"{function_name}\" has no arguments and cannot have an ordered \
                 aggregate state"
            )));
        }
        if aggregate.arguments.len() > column_count {
            return Err(Error::binder(format!(
                "to_aggregate_state: argument count {} exceeds the number of state columns ({column_count})",
                aggregate.arguments.len()
            )));
        }
        for (index, argument) in aggregate.arguments.iter().enumerate() {
            if argument.is_complete() {
                buffer[index].1 = argument.clone();
            }
        }
        let buffer_struct = LogicalType::struct_type(buffer.clone());
        if !buffer_struct.is_complete() {
            return Err(Error::binder(
                "to_aggregate_state: the ordered state buffer must have a complete type",
            ));
        }
        let order_value = constant_argument(input, 4, true)?;
        let orders = crate::aggregate::sorted::parse_state_orders(&order_value, column_count)?;
        if orders.is_empty() {
            return Err(Error::binder(
                "to_aggregate_state: an ordered aggregate state must have at least one ORDER BY key",
            ));
        }
        let texts: Vec<(u32, String)> = orders
            .iter()
            .map(|&(column, modifiers)| {
                (column as u32, crate::aggregate::sorted::order_modifier_text(modifiers))
            })
            .collect();
        function.arguments[0] = LogicalType::list(buffer_struct.clone());
        function.return_type = roastedduck_function::aggregate::sorted_aggregate_state_type(
            &aggregate.name,
            &aggregate.signature_arguments(),
            &layout,
            &buffer_struct,
            &texts,
        )?;
        let inner = ExportAggregateBindData {
            aggregate,
            bind_data: bound.bind_data,
            state_type: layout.ty,
        };
        return Ok(Some(Arc::new(bind_ordered(
            &function_name,
            inner,
            &buffer,
            &orders,
        )?)));
    }
    function.arguments[0] = layout.ty.clone();
    function.return_type = aggregate_state_type(&aggregate.name, &aggregate.signature_arguments(), &layout)?;
    Ok(Some(Arc::new(ExportAggregateBindData {
        aggregate,
        bind_data: bound.bind_data,
        state_type: layout.ty,
    })))
}

/// `ToAggregateStateFunction`: the input reinterpreted as the state type.
fn to_aggregate_state(args: &DataChunk, _: &mut FunctionState, result: &mut Vector) -> Result<()> {
    *result = args.column(0).reinterpret(result.logical_type().clone())?;
    Ok(())
}

/// `ToAggregateStateFun`: `to_aggregate_state(data, name, signature[, constant_parameters[,
/// order_by]])`.
fn to_aggregate_state_functions() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("to_aggregate_state");
    let mut arguments = vec![LogicalType::ANY, LogicalType::VARCHAR, LogicalType::list(LogicalType::ANY)];
    for optional in 0..3 {
        if optional > 0 {
            arguments.push(LogicalType::ANY);
        }
        let mut function = ScalarFunction::new(
            "to_aggregate_state",
            arguments.clone(),
            LogicalType::ANY,
            to_aggregate_state as fn(&DataChunk, &mut FunctionState, &mut Vector) -> Result<()>,
        )
        .with_bind(bind_to_aggregate_state);
        function.null_handling = NullHandling::Special;
        set.add(function);
    }
    set
}

/// `CombineAggrBind`: binds the aggregate of the state type and takes over its state.
fn combine_aggr_bind(function: &mut AggregateFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    let data = Arc::new(bind_aggregate_state_internal("combine_aggr", input)?);
    let state_type = input.argument_types[0].clone();
    function.arguments[0] = state_type.clone();
    function.ops = Arc::new(CombineAggrOps {
        data: Arc::clone(&data),
    });
    function.has_state_destructor = data.aggregate.has_state_destructor;
    function.return_type = state_type;
    Ok(Some(data))
}

/// The operations of `combine_aggr`: the states of the underlying aggregate, updated by
/// combining imported states (`CombineAggrUpdate`) and finalized by exporting them
/// (`CombineAggrFinalize`).
struct CombineAggrOps {
    data: Arc<ExportAggregateBindData>,
}

impl CombineAggrOps {
    fn inner(&self) -> &Arc<dyn AggregateOps> {
        &self.data.aggregate.ops
    }

    /// `CombineAggrUpdate`: combines the states of rows `0..count` of `inputs[0]` into
    /// `targets`, each `inputs[1]` times if given; the targets' growth is charged to
    /// `memory` (the imported sources are transient).
    unsafe fn update_from(&self, inputs: &[Vector], targets: &[StatePtr], memory: Option<&StateMemory>) -> Result<()> {
        let count = targets.len();
        let sources = load_states(&self.data, &inputs[0], count)?;
        let sources = sources.pointers();
        let input = self.data.input_with(memory);
        match inputs.get(1) {
            // SAFETY: distinct initialised states of the aggregate.
            None => unsafe { self.inner().combine(&sources, targets, input) },
            Some(multiplicities) => {
                for (row, (&source, &target)) in sources.iter().zip(targets).enumerate() {
                    let multiplicity = multiplicities.get_value(row);
                    let Some(multiplicity) = multiplicity.as_i64().filter(|_| !multiplicity.is_null()) else {
                        continue;
                    };
                    if multiplicity < 0 {
                        return Err(Error::invalid_input(
                            "combine_aggr multiplicity must be non-negative",
                        ));
                    }
                    // SAFETY: as above.
                    unsafe { self.repeated_combine(source, target, multiplicity as u64, memory)? };
                }
                Ok(())
            }
        }
    }

    /// `AggregateExecutor::RepeatedCombine` (`GenericRepeatedCombine`): combines `source`
    /// into `target` `multiplicity` times by doubling. The scratch states grow in the
    /// caller's `memory` too (2.0.1 combines them with the caller's allocator), so a
    /// multiplicity that does not fit stops with the buffer manager's out-of-memory error.
    unsafe fn repeated_combine(
        &self,
        source: StatePtr,
        target: StatePtr,
        mut multiplicity: u64,
        memory: Option<&StateMemory>,
    ) -> Result<()> {
        let input = self.data.input_with(memory);
        let ops = self.inner();
        if multiplicity == 0 {
            return Ok(());
        }
        if multiplicity == 1 {
            // SAFETY: distinct initialised states.
            return unsafe { ops.combine(&[source], &[target], input) };
        }
        // SAFETY: distinct initialised states.
        if let Some(result) = unsafe { ops.combine_repeated(source, target, input, multiplicity) } {
            return result;
        }
        let scratch = OwnedStates::new(Arc::clone(ops), 3);
        let scratch = scratch.pointers();
        let (result, mut power, mut next_power) = (scratch[0], scratch[1], scratch[2]);
        // SAFETY: the scratch states are initialised, distinct from each other and from
        // `source` and `target`.
        unsafe {
            ops.combine(&[source], &[power], input)?;
            while multiplicity > 0 {
                if multiplicity & 1 == 1 {
                    ops.combine(&[power], &[result], input)?;
                }
                multiplicity >>= 1;
                if multiplicity == 0 {
                    break;
                }
                ops.destroy(&[next_power]);
                ops.initialize(next_power);
                ops.combine(&[power], &[next_power], input)?;
                ops.combine(&[power], &[next_power], input)?;
                std::mem::swap(&mut power, &mut next_power);
            }
            ops.combine(&[result], &[target], input)
        }
    }
}

impl AggregateOps for CombineAggrOps {
    fn state_layout(&self) -> std::alloc::Layout {
        self.inner().state_layout()
    }

    fn needs_destructor(&self) -> bool {
        self.inner().needs_destructor()
    }

    unsafe fn initialize(&self, state: StatePtr) {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner().initialize(state) }
    }

    unsafe fn update(&self, inputs: &[Vector], input: AggregateInput<'_>, states: &[StatePtr], count: usize) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.update_from(inputs, &states[..count], input.memory) }
    }

    unsafe fn simple_update(&self, inputs: &[Vector], input: AggregateInput<'_>, state: StatePtr, count: usize) -> Result<()> {
        // Every row combines into the same state, one row at a time.
        for row in 0..count {
            let sliced: Vec<Vector> = inputs
                .iter()
                .map(|vector| vector.reference_row(row, 1))
                .collect::<Result<_>>()?;
            // SAFETY: forwarded under the caller's contract.
            unsafe { self.update_from(&sliced, &[state], input.memory)? };
        }
        Ok(())
    }

    fn charges_hash_table_memory(&self) -> bool {
        // A repeated combine grows one state within a call.
        true
    }

    unsafe fn combine(&self, source: &[StatePtr], target: &[StatePtr], input: AggregateInput<'_>) -> Result<()> {
        // `CombineAggrStateCombine`: the underlying combine with its own bind data.
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner().combine(source, target, self.data.input_with(input.memory)) }
    }

    unsafe fn combine_repeated(
        &self,
        source: StatePtr,
        target: StatePtr,
        input: AggregateInput<'_>,
        count: u64,
    ) -> Option<Result<()>> {
        // SAFETY: forwarded under the caller's contract.
        unsafe {
            self.inner()
                .combine_repeated(source, target, self.data.input_with(input.memory), count)
        }
    }

    unsafe fn finalize(&self, states: &[StatePtr], _: AggregateInput<'_>, result: &mut Vector, offset: usize) -> Result<()> {
        // `CombineAggrFinalize`: export the combined states.
        // SAFETY: forwarded under the caller's contract.
        unsafe {
            self.inner()
                .export_states(states, self.data.input(), &self.data.state_type, result, offset)
        }
    }

    unsafe fn destroy(&self, states: &[StatePtr]) {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner().destroy(states) }
    }

    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        let _ = input;
        Some(StateLayout::new(self.data.state_type.clone()))
    }

    unsafe fn export_states(
        &self,
        states: &[StatePtr],
        _: AggregateInput<'_>,
        ty: &LogicalType,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner().export_states(states, self.data.input(), ty, result, offset) }
    }

    unsafe fn import_states(&self, values: &Vector, states: &[StatePtr], input: AggregateInput<'_>, ty: &LogicalType) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe {
            self.inner()
                .import_states(values, states, self.data.input_with(input.memory), ty)
        }
    }
}

/// `CombineAggrFun::GetFunctions`: `combine_aggr(arg)` and `combine_aggr(arg,
/// multiplicities)`.
pub fn combine_aggr_functions() -> AggregateFunctionSet {
    let mut set = AggregateFunctionSet::new("combine_aggr");
    for arguments in [vec![LogicalType::ANY], vec![LogicalType::ANY, LogicalType::BIGINT]] {
        set.add(
            AggregateFunction::unbound(arguments, LogicalType::ANY, combine_aggr_bind)
                .with_null_handling(NullHandling::Special),
        );
    }
    set
}
