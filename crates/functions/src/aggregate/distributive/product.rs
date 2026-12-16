//! `product(DOUBLE)` (DuckDB's `product.cpp`).

use roastedduck_common::Result;
use roastedduck_function::aggregate::{StateScalar, StateTypeInput, Unary, UnaryAggregate};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet};
use roastedduck_types::{LogicalType, Value};

/// Whether any value was seen, and the running product.
#[derive(Clone, Copy, Debug)]
struct ProductState {
    empty: bool,
    value: f64,
}

impl Default for ProductState {
    fn default() -> Self {
        Self {
            empty: true,
            value: 1.0,
        }
    }
}

struct Product;

impl UnaryAggregate for Product {
    type Input = f64;
    type State = ProductState;
    type Output = f64;

    #[inline]
    fn update(state: &mut ProductState, value: f64) -> Result<()> {
        state.empty = false;
        state.value *= value;
        Ok(())
    }

    fn combine(source: &ProductState, target: &mut ProductState) -> Result<()> {
        target.value *= source.value;
        target.empty = target.empty && source.empty;
        Ok(())
    }

    fn finalize(state: &ProductState) -> Result<Option<f64>> {
        Ok((!state.empty).then_some(state.value))
    }

    // 2.0.1 `ProductState::STATE_TYPE = OptionalStateType<double>`.
    fn state_type(_: &StateTypeInput<'_>) -> Option<LogicalType> {
        Some(LogicalType::DOUBLE)
    }

    fn export_state(state: &ProductState, _: &LogicalType) -> Result<Value> {
        Ok(if state.empty {
            Value::null(LogicalType::DOUBLE)
        } else {
            Value::double(state.value)
        })
    }

    fn import_state(state: &mut ProductState, value: &Value, _: &LogicalType) -> Result<()> {
        state.empty = false;
        state.value = f64::from_value(value)?;
        Ok(())
    }
}

/// `product(DOUBLE) -> DOUBLE`.
pub fn product_functions() -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        "product",
        AggregateFunction::new(
            "product",
            vec![LogicalType::DOUBLE],
            LogicalType::DOUBLE,
            Unary::<Product>::default(),
        ),
    )
}
