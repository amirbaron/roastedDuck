//! `variant_group_object(key, value)` (DuckDB 2.0.1's
//! `extension/core_functions/aggregate/variant/variant_group_object.cpp`): collects the pairs of a
//! group, like `list` over `{'key': key, 'value': value}`, and finalizes them into one VARIANT
//! OBJECT. Keys may not be NULL or repeat.

use std::sync::Arc;

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::aggregate::{Aggregate, AggregateInput, StateLayout, StateTypeInput, States, Typed};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet};
use roastedduck_types::{LogicalType, Value, Vector};

use crate::aggregate::collect::RowCollection;

/// The packed pair a state collects (`GetInternalBufferType`).
fn buffer_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("key".into(), LogicalType::VARCHAR),
        ("value".into(), LogicalType::variant()),
    ])
}

fn null_key() -> Error {
    Error::invalid_input("variant_group_object key cannot be NULL")
}

/// `PackPair`: the key and value of each row as one STRUCT; NULL keys are refused.
fn pack_pair(keys: &Vector, values: &Vector, count: usize) -> Result<Vector> {
    let ty = buffer_type();
    let mut packed = Vector::flat(ty, count.max(1));
    for row in 0..count {
        let key = keys.get_value(row);
        if key.is_null() {
            return Err(null_key());
        }
        let value = values.get_value(row);
        packed.set_value(row, &Value::struct_value(vec![("key".into(), key), ("value".into(), value)]))?;
    }
    Ok(packed)
}

/// The VARIANT OBJECT of the collected pairs (`VariantObjSource::Emit`), in insertion order.
fn build_object(pairs: &Vector, count: usize) -> Result<Value> {
    let mut fields: Vec<(ByteString, Value)> = Vec::with_capacity(count);
    for row in 0..count {
        let pair = pairs.get_value(row);
        let children = pair.children().unwrap_or_default();
        let (Some(key), Some(value)) = (children.first(), children.get(1)) else {
            return Err(Error::internal("variant_group_object pair is not a STRUCT"));
        };
        if key.is_null() {
            return Err(null_key());
        }
        let key = key.to_varchar_bytes()?;
        // The VARIANT type does not support duplicate keys.
        if fields.iter().any(|(existing, _)| *existing == key) {
            return Err(Error::invalid_input(format!(
                "variant_group_object contains duplicate key \"{}\"",
                String::from_utf8_lossy(key.as_bytes())
            )));
        }
        fields.push((key, value.clone()));
    }
    let object_type = LogicalType::struct_type(
        fields
            .iter()
            .map(|(key, _)| (key.clone(), LogicalType::variant()))
            .collect(),
    );
    let object = Value::struct_value(fields).reinterpret(object_type.clone());
    let encoded = roastedduck_types::variant::encode(&[object], &object_type)?;
    encoded
        .into_iter()
        .next()
        .flatten()
        .ok_or_else(|| Error::internal("variant_group_object produced no VARIANT"))
}

struct VariantGroupObject;

impl Aggregate for VariantGroupObject {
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
        if count == 0 {
            return Ok(());
        }
        let packed = Arc::new(pack_pair(&inputs[0], &inputs[1], count)?);
        let mut grown = packed.allocation_size(count);
        if let Some(state) = states.as_single() {
            grown += state.push_all(&packed, count);
            return aggregate_input.charge(grown);
        }
        for row in 0..count {
            grown += states.get(row).push(&packed, row);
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
        let count = state.len();
        let mut pairs = Vector::flat(buffer_type(), count);
        state.write_to(&mut pairs, 0)?;
        let object = build_object(&pairs, count)?;
        result.set_value(row, &object)
    }

    // `VariantObjStateLayout`: the list of the packed pairs.
    fn state_type(&self, _: &StateTypeInput<'_>) -> Option<StateLayout> {
        Some(StateLayout::new(LogicalType::list(buffer_type())))
    }

    fn export_state(&self, state: &RowCollection, _: AggregateInput<'_>, ty: &LogicalType) -> Result<Value> {
        if state.is_empty() {
            return Ok(Value::null(ty.clone()));
        }
        let count = state.len();
        let mut pairs = Vector::flat(buffer_type(), count);
        state.write_to(&mut pairs, 0)?;
        let items = (0..count).map(|row| pairs.get_value(row)).collect();
        Ok(Value::list(buffer_type(), items))
    }

    fn import_state(&self, state: &mut RowCollection, input: AggregateInput<'_>, value: &Value, _: &LogicalType) -> Result<()> {
        let elements = value.children().unwrap_or_default();
        let mut vector = Vector::flat(buffer_type(), elements.len().max(1));
        for (row, element) in elements.iter().enumerate() {
            vector.set_value(row, element)?;
        }
        let grown = vector.allocation_size(elements.len()) + state.push_all(&Arc::new(vector), elements.len());
        input.charge(grown)
    }
}

/// `variant_group_object(key VARCHAR, value VARIANT) -> VARIANT` (`VariantGroupObjectFun`).
pub fn variant_group_object_functions() -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        "variant_group_object",
        AggregateFunction::new(
            "variant_group_object",
            vec![LogicalType::VARCHAR, LogicalType::variant()],
            LogicalType::variant(),
            Typed(VariantGroupObject),
        )
        .without_state_destructor(),
    )
}
