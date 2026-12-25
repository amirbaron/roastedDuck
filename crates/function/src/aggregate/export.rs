//! `EXPORT_STATE` (DuckDB 2.0.1's `ExportAggregateFunction` in
//! `function/scalar/system/aggregate_export.cpp`): an aggregate whose result is its state,
//! as a value of the state's logical type (`get_state_type`) under the alias
//! `AGGREGATE_STATE`, with the function name and signature in the type's extension info
//! so that `finalize`, `combine`, `combine_aggr` and `to_aggregate_state` can bind the
//! aggregate again.

use std::alloc::Layout;
use std::any::TypeId;
use std::collections::BTreeMap;
use std::sync::Arc;

use roastedduck_common::{Error, OrderedMap, Result};
use roastedduck_types::{ExtensionTypeInfo, LogicalType, Value, Vector};

use super::{
    AggregateCallbackIdentity, AggregateFunction, AggregateInput, AggregateOps, RunUpdate, StateLayout,
    StatePtr, StateRuns, StateTypeInput,
};
use crate::{FunctionData, NullHandling};

/// The alias of 2.0.1's aggregate state types (`LogicalType::IsAggregateState`).
pub const AGGREGATE_STATE_ALIAS: &str = "AGGREGATE_STATE";

/// The operations of an exported aggregate: those of the aggregate, except that
/// finalizing writes the states as values of the state type (`ExportAggregateFinalize`).
struct ExportOps {
    inner: Arc<dyn AggregateOps>,
}

impl AggregateOps for ExportOps {
    fn is_state_export(&self) -> bool {
        true
    }

    fn callback_identity(&self) -> AggregateCallbackIdentity {
        let mut identity = self.inner.callback_identity();
        identity.finalize = TypeId::of::<Self>();
        identity.window = None;
        identity
    }

    fn has_simple_update(&self) -> bool {
        self.inner.has_simple_update()
    }

    fn charges_hash_table_memory(&self) -> bool {
        self.inner.charges_hash_table_memory()
    }

    fn verify_state_layout(&self) -> Result<()> {
        self.inner.verify_state_layout()
    }

    fn state_layout(&self) -> Layout {
        self.inner.state_layout()
    }

    fn needs_destructor(&self) -> bool {
        self.inner.needs_destructor()
    }

    unsafe fn initialize(&self, state: StatePtr) {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.initialize(state) }
    }

    unsafe fn initialize_all(&self, states: &[StatePtr]) {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.initialize_all(states) }
    }

    unsafe fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &[StatePtr],
        count: usize,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.update(inputs, input, states, count) }
    }

    unsafe fn simple_update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        state: StatePtr,
        count: usize,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.simple_update(inputs, input, state, count) }
    }

    fn run_update(&self) -> RunUpdate {
        self.inner.run_update()
    }

    unsafe fn update_runs(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        runs: StateRuns<'_>,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.update_runs(inputs, input, runs) }
    }

    unsafe fn combine(
        &self,
        source: &[StatePtr],
        target: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.combine(source, target, input) }
    }

    unsafe fn combine_destructive(
        &self,
        source: &[StatePtr],
        target: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.combine_destructive(source, target, input) }
    }

    unsafe fn finalize(
        &self,
        states: &[StatePtr],
        input: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        // `ExportAggregateFinalize`: `AggregateStateSerialization::SerializeStates`.
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.export_states(states, input, result, offset) }
    }

    unsafe fn destroy(&self, states: &[StatePtr]) {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.destroy(states) }
    }

    unsafe fn combine_repeated(
        &self,
        source: StatePtr,
        target: StatePtr,
        input: AggregateInput<'_>,
        count: u64,
    ) -> Option<Result<()>> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.combine_repeated(source, target, input, count) }
    }

    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        self.inner.state_type(input)
    }

    unsafe fn export_states(
        &self,
        states: &[StatePtr],
        input: AggregateInput<'_>,
        result: &mut Vector,
        offset: usize,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.export_states(states, input, result, offset) }
    }

    unsafe fn import_states(
        &self,
        values: &Vector,
        states: &[StatePtr],
        input: AggregateInput<'_>,
    ) -> Result<()> {
        // SAFETY: forwarded under the caller's contract.
        unsafe { self.inner.import_states(values, states, input) }
    }
}

/// The libc++ iteration order of the `unordered_map<string, Value>` of an
/// `ExtensionTypeInfo` whose keys were inserted in `keys` order (C++ serializes the
/// properties in this order).
fn property_order(keys: &[&str]) -> Vec<usize> {
    let mut table = roastedduck_common::libcxx::UnorderedOrder::<usize>::default();
    for (index, key) in keys.iter().enumerate() {
        let hash = roastedduck_common::libcxx::string_hash(key.as_bytes());
        table.insert(hash, index, |a, b| keys[*a] == keys[*b]);
    }
    table.order().into_iter().map(|slot| table.keys()[slot]).collect()
}

/// `EncodeStateParameters`: the function name and signature (with any constant
/// parameters) of a state type's extension info.
fn encode_state_parameters(
    function_name: &str,
    arguments: &[LogicalType],
    constant_parameters: &BTreeMap<usize, Value>,
) -> Result<(Value, Value)> {
    let parameters = if constant_parameters.is_empty() {
        // All parameters are plain types: a list of types.
        Value::list(
            LogicalType::simple(roastedduck_types::LogicalTypeId::Type),
            arguments.iter().cloned().map(Value::type_value).collect(),
        )
    } else {
        // Some parameters were bound to a constant: a list of (type, value) pairs.
        let entry_type = LogicalType::struct_type(vec![
            (
                "type".into(),
                LogicalType::simple(roastedduck_types::LogicalTypeId::Type),
            ),
            ("value".into(), LogicalType::variant()),
        ]);
        let mut entries = Vec::with_capacity(arguments.len());
        for (index, argument) in arguments.iter().enumerate() {
            let value = match constant_parameters.get(&index) {
                Some(constant) => roastedduck_types::variant::encode_value(constant)?
                    .unwrap_or_else(|| Value::null(LogicalType::variant())),
                None => Value::null(LogicalType::variant()),
            };
            entries.push(Value::from_children(
                entry_type.clone(),
                vec![Value::type_value(argument.clone()), value],
            ));
        }
        Value::list(entry_type, entries)
    };
    Ok((Value::varchar(function_name), parameters))
}

/// The STRUCT type of one ORDER BY entry of an ordered aggregate state
/// (`OrderByEntryType`).
pub fn order_by_entry_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("column".into(), LogicalType::UINTEGER),
        ("order".into(), LogicalType::VARCHAR),
    ])
}

/// Builds the extension info of a state type from its properties, in libc++ order.
fn extension_info(properties: &[(&'static str, Value)]) -> ExtensionTypeInfo {
    let keys: Vec<&str> = properties.iter().map(|(key, _)| *key).collect();
    let mut map = OrderedMap::default();
    for index in property_order(&keys) {
        let (key, value) = &properties[index];
        map.insert((*key).to_owned(), value.clone());
    }
    ExtensionTypeInfo {
        modifiers: Vec::new(),
        properties: map,
    }
}

/// `CreateAggregateStateType`: the `AGGREGATE_STATE` type of a bound aggregate, the
/// state layout aliased with the function name and signature in its extension info.
pub fn aggregate_state_type(
    function_name: &str,
    arguments: &[LogicalType],
    layout: &StateLayout,
) -> Result<LogicalType> {
    let (name, parameters) = encode_state_parameters(function_name, arguments, &layout.constant_parameters)?;
    let info = extension_info(&[("function_name", name), ("parameters", parameters)]);
    Ok(layout
        .ty
        .clone()
        .with_alias(AGGREGATE_STATE_ALIAS)
        .with_extension_info(info))
}

/// `CreateSortedAggregateStateType`: the `AGGREGATE_STATE` type of an ordered aggregate,
/// the buffer of values (`LIST(buffer_struct)`) with the inner signature and the ORDER BY
/// keys (`(column, "ASC NULLS LAST")` pairs) in its extension info.
pub fn sorted_aggregate_state_type(
    function_name: &str,
    arguments: &[LogicalType],
    inner_layout: &StateLayout,
    buffer_struct: &LogicalType,
    orders: &[(u32, String)],
) -> Result<LogicalType> {
    let (name, parameters) =
        encode_state_parameters(function_name, arguments, &inner_layout.constant_parameters)?;
    let entry_type = order_by_entry_type();
    let order_values = orders
        .iter()
        .map(|(column, order)| {
            Value::from_children(
                entry_type.clone(),
                vec![Value::uinteger(*column), Value::varchar(order)],
            )
        })
        .collect();
    let info = extension_info(&[
        ("function_name", name),
        ("parameters", parameters),
        ("order_bys", Value::list(entry_type, order_values)),
    ]);
    Ok(LogicalType::list(buffer_struct.clone())
        .with_alias(AGGREGATE_STATE_ALIAS)
        .with_extension_info(info))
}

/// `ExportAggregateFunction::Bind` for an aggregate without ORDER BY: the aggregate
/// `function` (bound, with `bind_data`), returning its state instead of its result.
pub fn export_aggregate(
    function: &AggregateFunction,
    bind_data: Option<&Arc<dyn FunctionData>>,
) -> Result<AggregateFunction> {
    let layout = exportable_layout(function, bind_data)?;
    let state_type = aggregate_state_type(&function.name, &function.signature_arguments(), &layout)?;
    Ok(set_state_export(function, state_type))
}

/// The checks of `ExportAggregateFunction::Bind` and the aggregate's state layout.
pub fn exportable_layout(
    function: &AggregateFunction,
    bind_data: Option<&Arc<dyn FunctionData>>,
) -> Result<StateLayout> {
    if !function.ops.can_aggregate() {
        return Err(Error::binder(format!(
            "Cannot use EXPORT_STATE for non-combinable function {}",
            function.name
        )));
    }
    let input = StateTypeInput {
        return_type: &function.return_type,
        arguments: &function.signature_arguments(),
        bind_data: bind_data.map(|data| &**data),
    };
    function.ops.state_type(&input).ok_or_else(|| {
        Error::not_implemented(format!(
            "Aggregate function \"{}\" does not have a state type callback defined - cannot export state",
            function.name
        ))
    })
}

/// `ExportAggregateFunction::SetStateExport`: the function finalizes into its state,
/// returns `state_type`, has no statistics and special NULL handling (an empty input still
/// exports a state).
pub fn set_state_export(function: &AggregateFunction, state_type: LogicalType) -> AggregateFunction {
    let mut export = function.clone();
    export.ops = Arc::new(ExportOps {
        inner: Arc::clone(&function.ops),
    });
    export.return_type = state_type;
    export.statistics = None;
    export.null_handling = NullHandling::Special;
    export
}

#[cfg(test)]
mod tests {
    use super::property_order;

    /// The order C++ 2.0.1 writes the properties of a state type in (read from a
    /// checkpointed database file written by the C++ CLI).
    #[test]
    fn state_type_properties_follow_libcxx_order() {
        assert_eq!(property_order(&["function_name", "parameters"]), vec![1, 0]);
        assert_eq!(
            property_order(&["function_name", "parameters", "order_bys"]),
            vec![1, 2, 0]
        );
    }
}
