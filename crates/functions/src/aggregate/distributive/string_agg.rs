//! `string_agg`/`listagg`/`group_concat` (DuckDB's `string_agg.cpp`).

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::{
    Aggregate, AggregateInput, StateLayout, StateTypeInput, States, Typed,
};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData};
use roastedduck_serde::Serializer;
use roastedduck_types::{LogicalType, LogicalTypeId, StringT, Value, Vector};

use crate::signature::any_params;

/// The separator, or `None` when it is NULL (the result is then NULL); `explicit` when the
/// call passed it (2.0.1 records it in an exported state's signature).
#[derive(Debug, Clone)]
struct Separator(Option<String>, bool);

impl PartialEq for Separator {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl FunctionData for Separator {
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self == other)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct StringAgg;

impl StringAgg {
    /// Appends `value`; returns the bytes the state allocated (for the state memory).
    fn append(state: &mut Option<Vec<u8>>, value: &[u8], separator: &[u8]) -> usize {
        match state {
            None => {
                let buffer = value.to_vec();
                let grown = buffer.capacity();
                *state = Some(buffer);
                grown
            }
            Some(buffer) => {
                let before = buffer.capacity();
                buffer.extend_from_slice(separator);
                buffer.extend_from_slice(value);
                buffer.capacity() - before
            }
        }
    }
}

impl Aggregate for StringAgg {
    type State = Option<Vec<u8>>;

    fn initialize(&self) -> Self::State {
        None
    }

    fn update(
        &self,
        inputs: &[Vector],
        input: AggregateInput<'_>,
        states: &mut States<'_, Self::State>,
        count: usize,
    ) -> Result<()> {
        let Some(separator) = &input.bind_data::<Separator>()?.0 else {
            return Ok(());
        };
        // A NULL separator suppresses all input rows. After a DISTINCT
        // rewrite the constant may be supplied through a column reference.
        if count != 0 && inputs.get(1).is_some_and(|separator| separator.is_null(0)) {
            return Ok(());
        }
        let vector = &inputs[0];
        let values = vector.unified::<StringT>();
        let mut grown = 0;
        for row in 0..count {
            if let Some(value) = values.get(row) {
                grown += Self::append(states.get(row), vector.string_value(&value), separator.as_bytes());
            }
        }
        input.charge(grown)
    }

    fn combine(
        &self,
        source: &Self::State,
        target: &mut Self::State,
        input: AggregateInput<'_>,
    ) -> Result<()> {
        if let (Some(value), Some(separator)) = (source, &input.bind_data::<Separator>()?.0) {
            let grown = Self::append(target, value, separator.as_bytes());
            input.charge(grown)?;
        }
        Ok(())
    }

    // 2.0.1 `StringAggFunction::Combine` with `ALLOW_DESTRUCTIVE`: an empty target takes the
    // source's buffer (and the memory charged for it) instead of a copy.
    fn combine_owned(&self, source: &mut Self::State, target: &mut Self::State, input: AggregateInput<'_>) -> Result<()> {
        if target.is_none() {
            *target = source.take();
            return Ok(());
        }
        self.combine(source, target, input)
    }

    fn finalize(
        &self,
        state: &mut Self::State,
        _: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        if let Some(value) = state {
            let string = result.add_string(value);
            result.values_mut::<StringT>()[row] = string;
        } else {
            result.set_null(row);
        }
        Ok(())
    }

    // 2.0.1 `StringAggStateType`: `OptionalStateType<StateString<StateReturnType>>`, with
    // the separator as a constant parameter when the call passed one.
    fn state_type(&self, input: &StateTypeInput<'_>) -> Option<StateLayout> {
        let mut layout = StateLayout::new(input.return_type.clone());
        if let Some(Separator(separator, true)) = input
            .bind_data
            .and_then(|data| data.as_any().downcast_ref::<Separator>())
        {
            let separator = separator.as_deref().unwrap_or(",");
            layout.constant_parameters.insert(1, Value::varchar(separator));
        }
        Some(layout)
    }

    fn export_state(&self, state: &Self::State, _: AggregateInput<'_>, ty: &LogicalType) -> Result<Value> {
        Ok(match state {
            Some(value) => Value::bytes(ty.clone(), value),
            None => Value::null(ty.clone()),
        })
    }

    fn import_state(&self, state: &mut Self::State, _: AggregateInput<'_>, value: &Value, _: &LogicalType) -> Result<()> {
        *state = Some(
            value
                .as_bytes()
                .ok_or_else(|| Error::internal("string_agg state is not a string"))?
                .to_vec(),
        );
        Ok(())
    }
}

/// DuckDB 2.0.1's `StringAggBind`: the separator must be a constant; it stays an argument
/// of the call (the update only reads the leading input argument).
fn bind_string_agg(
    _: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    if input.argument_types.len() == 1 {
        return Ok(Some(Arc::new(Separator(Some(",".to_owned()), false))));
    }
    if input
        .argument_types
        .iter()
        .any(|ty| ty.id() == LogicalTypeId::Unknown)
    {
        return Err(crate::parameter_not_resolved());
    }
    // `BindFunctionInput::GetConstant`.
    let Some(separator) = &input.constants[1] else {
        return Err(Error::binder(
            "The \"arg\" argument in function \"string_agg\" must be a constant expression",
        ));
    };
    let separator = if separator.is_null() {
        None
    } else {
        Some(separator.to_varchar()?)
    };
    Ok(Some(Arc::new(Separator(separator, true))))
}

/// DuckDB's `StringAggSerialize`: the separator (`,` for a NULL one).
fn serialize_string_agg(
    serializer: &mut dyn Serializer,
    bind_data: Option<&dyn FunctionData>,
    _: &AggregateFunction,
) -> Result<()> {
    let separator = bind_data
        .and_then(|data| data.as_any().downcast_ref::<Separator>())
        .and_then(|separator| separator.0.as_deref())
        .unwrap_or(",");
    serializer.write_property(100, "separator", separator)
}

/// The `string_agg` set: `string_agg(ANY)` and `string_agg(ANY, VARCHAR)`.
pub fn string_agg_functions() -> AggregateFunctionSet {
    let mut set = AggregateFunctionSet::new("string_agg");
    let function = AggregateFunction::new(
        "string_agg",
        vec![any_params(LogicalType::VARCHAR)],
        LogicalType::VARCHAR,
        Typed(StringAgg),
    )
    .with_bind(bind_string_agg)
    .without_state_destructor();
    let mut function = function;
    function.serialize = Some(Arc::new(serialize_string_agg));
    function.deserialize = Some(|d, function, _| {
        let separator = d.read_property(100, "separator")?;
        Ok(Some(Arc::new(Separator(
            Some(separator),
            function.arguments.len() == 2,
        ))))
    });
    let mut with_separator = function.clone();
    with_separator.arguments.push(LogicalType::VARCHAR);
    set.add(function);
    set.add(with_separator.with_named_parameters(&["arg"]));
    set
}
