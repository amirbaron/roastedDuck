//! DuckDB 2.0.1's `decimal_average(DECIMAL)`
//! (`src/function/aggregate/distributive/decimal_avg.cpp`): the average of DECIMAL values
//! at their own scale, rounded half to even, as a DECIMAL of the input's type.

use std::marker::PhantomData;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{StateExport, StateImport, StateTypeInput, Unary, UnaryAggregate};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData};
use roastedduck_types::{LogicalType, LogicalTypeId, NativeType, PhysicalType, Vector};

/// `DecimalAvgState`: the running sum at the input's scale and the count (0: empty).
#[derive(Clone, Copy, Debug, Default)]
struct DecimalAvgState {
    sum: i128,
    count: u64,
}

/// The storage of a DECIMAL (`int16_t` ... `hugeint_t`).
trait DecimalStorage: NativeType + Copy + Send + Sync {
    fn widen(self) -> i128;
    /// `AssignResult`: the low bits of the quotient.
    fn narrow(value: i128) -> Self;
}

macro_rules! decimal_storage {
    ($($t:ty),*) => {$(
        impl DecimalStorage for $t {
            fn widen(self) -> i128 {
                i128::from(self)
            }
            #[allow(clippy::cast_possible_truncation, reason = "static_cast<RESULT>(signed_q.lower)")]
            fn narrow(value: i128) -> Self {
                value as $t
            }
        }
    )*};
}
decimal_storage!(i16, i32, i64, i128);

struct DecimalAvg<T>(PhantomData<fn() -> T>);

impl<T: DecimalStorage> UnaryAggregate for DecimalAvg<T> {
    type Input = T;
    type State = DecimalAvgState;
    type Output = T;

    fn update(state: &mut DecimalAvgState, value: T) -> Result<()> {
        state.sum = state.sum.checked_add(value.widen()).ok_or_else(|| {
            Error::out_of_range("decimal_average: intermediate sum overflowed HUGEINT range")
        })?;
        state.count += 1;
        Ok(())
    }

    fn combine(source: &DecimalAvgState, target: &mut DecimalAvgState) -> Result<()> {
        target.sum = target.sum.checked_add(source.sum).ok_or_else(|| {
            Error::out_of_range("decimal_average: intermediate sum overflowed HUGEINT range during combine")
        })?;
        target.count += source.count;
        Ok(())
    }

    // `Finalize`: banker's rounding of `sum / count`.
    fn finalize(state: &DecimalAvgState) -> Result<Option<T>> {
        if state.count == 0 {
            return Ok(None);
        }
        let negative = state.sum < 0;
        let abs_sum = state.sum.unsigned_abs();
        let count = u128::from(state.count);
        let mut quotient = abs_sum / count;
        #[allow(clippy::cast_possible_truncation, reason = "the remainder is below the count")]
        let remainder = (abs_sum % count) as u64;
        let distance = state.count - remainder;
        if distance < remainder || (distance == remainder && quotient & 1 == 1) {
            quotient += 1;
        }
        #[allow(clippy::cast_possible_wrap, reason = "hugeint_t(q), two's complement")]
        let quotient = quotient as i128;
        Ok(Some(T::narrow(if negative { quotient.wrapping_neg() } else { quotient })))
    }

    // `DecimalAvgState::STATE_TYPE = StructStateType<hugeint_t, uint64_t>`.
    fn state_type(_: &StateTypeInput<'_>) -> Option<LogicalType> {
        Some(LogicalType::struct_type(vec![
            ("sum".into(), LogicalType::HUGEINT),
            ("count".into(), LogicalType::UBIGINT),
        ]))
    }

    fn export_states(states: &StateExport<'_, DecimalAvgState>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.sum);
        states.write(&mut fields[1], |state| state.count);
        Ok(())
    }

    fn import_states(states: &mut StateImport<'_, DecimalAvgState>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.sum = value);
        states.read(&fields[1], |state, value| state.count = value);
        Ok(())
    }
}

/// `BindDecimalAverage`: the implementation over the DECIMAL's storage, returning the
/// input's DECIMAL type.
fn bind_decimal_average(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let input_type = input.argument_types[0].clone();
    if input_type.id() == LogicalTypeId::Unknown {
        return Err(crate::parameter_not_resolved());
    }
    if input_type.id() != LogicalTypeId::Decimal {
        return Err(Error::invalid_input(format!(
            "decimal_average requires a DECIMAL argument, got {input_type} — cast the input explicitly, e.g. \
             col::DECIMAL(18,2)"
        )));
    }
    function.ops = match input_type.physical_type() {
        PhysicalType::Int16 => Arc::new(Unary::<DecimalAvg<i16>>::default()),
        PhysicalType::Int32 => Arc::new(Unary::<DecimalAvg<i32>>::default()),
        PhysicalType::Int64 => Arc::new(Unary::<DecimalAvg<i64>>::default()),
        PhysicalType::Int128 => Arc::new(Unary::<DecimalAvg<i128>>::default()),
        _ => return Err(Error::internal("decimal_average: unexpected physical type")),
    };
    function.return_type = input_type.clone();
    function.arguments[0] = input_type;
    Ok(None)
}

/// `DecimalAverageFun`: `decimal_average(arg DECIMAL) -> DECIMAL`.
pub fn decimal_average_functions() -> AggregateFunctionSet {
    let decimal = LogicalType::simple(LogicalTypeId::Decimal);
    AggregateFunctionSet::single(
        "decimal_average",
        AggregateFunction::new(
            "decimal_average",
            vec![decimal.clone()],
            decimal,
            Unary::<DecimalAvg<i64>>::default(),
        )
        .with_bind(bind_decimal_average),
    )
}
