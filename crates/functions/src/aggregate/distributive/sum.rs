//! `sum`, `sum_no_overflow`, `kahan_sum`/`fsum` and `count_if` (DuckDB's `sum.cpp` and
//! `sum_helpers.hpp`).

use std::marker::PhantomData;
use std::sync::Arc;

use roastedduck_common::{ContractedMulAdd, Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    ExportableState, RunUpdate, StateExport, StateImport, StateScalar, StateTypeInput, Unary, UnaryAggregate,
};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData};
use roastedduck_types::{LogicalType, LogicalTypeId, NativeType, PhysicalType, Vector};

/// `Overflow in HUGEINT addition: a + b` (DuckDB's `Hugeint::Add`).
pub(crate) fn hugeint_add(left: i128, right: i128) -> Result<i128> {
    left.checked_add(right)
        .ok_or_else(|| Error::out_of_range(format!("Overflow in HUGEINT addition: {left} + {right}")))
}

/// `Overflow in HUGEINT multiplication: a * b` (DuckDB's `Hugeint::Multiply`).
pub(crate) fn hugeint_multiply(left: i128, right: i128) -> Result<i128> {
    left.checked_mul(right)
        .ok_or_else(|| Error::out_of_range(format!("Overflow in HUGEINT multiplication: {left} * {right}")))
}

/// The wrapping sum of `values` in 64 bits.
#[inline]
pub(crate) fn wrapping_sum_i64<I: NativeType + Into<i64>>(values: &[I]) -> i64 {
    values
        .iter()
        .fold(0i64, |sum, &value| sum.wrapping_add(value.into()))
}

/// The wrapping sum of `values` in 128 bits. Values of at most 32 bits, and the two halves of
/// 64-bit ones, are summed in 64 bits per run of 2^30 (which cannot overflow), so that the
/// loop vectorises.
#[inline]
pub(crate) fn wrapping_sum_i128<I: NativeType + Into<i128>>(values: &[I]) -> i128 {
    if size_of::<I>() <= 4 {
        values.chunks(1 << 30).fold(0i128, |total, run| {
            #[allow(clippy::cast_possible_truncation, reason = "values of at most 32 bits")]
            let sum = run.iter().fold(0i64, |sum, &value| sum + value.into() as i64);
            total.wrapping_add(i128::from(sum))
        })
    } else if size_of::<I>() == 8 {
        values.chunks(1 << 30).fold(0i128, |total, run| {
            #[allow(clippy::cast_possible_truncation, reason = "the halves of a 64-bit value")]
            let (high, low) = run.iter().fold((0i64, 0i64), |(high, low), &value| {
                let value: i128 = value.into();
                (high + (value >> 32) as i64, low + (value & 0xFFFF_FFFF) as i64)
            });
            total.wrapping_add((i128::from(high) << 32) + i128::from(low))
        })
    } else {
        values
            .iter()
            .fold(0i128, |sum, &value| sum.wrapping_add(value.into()))
    }
}

/// A running sum and whether any value was added (DuckDB's `SumState`). At most 8-byte
/// aligned like DuckDB's (whose `hugeint_t` is two 64-bit words): an `i128` sum takes 24
/// bytes of a hash table row instead of 32.
#[derive(Clone, Copy, Debug, Default)]
#[repr(C, packed(8))]
pub(crate) struct SumState<T> {
    pub(crate) is_set: bool,
    pub(crate) value: T,
}

/// `Overflow in repeated aggregate state combine`.
pub(crate) fn repeated_overflow() -> Error {
    Error::out_of_range("Overflow in repeated aggregate state combine")
}

/// A summed state value that can be added `count` times (2.0.1's `RepeatedStateValue`).
pub(crate) trait RepeatedValue: Copy {
    /// `Multiply(input, count)`.
    fn multiply(self, count: u64) -> Result<Self>;
    /// `Add(target, input)`.
    fn add(self, other: Self) -> Result<Self>;
}

impl RepeatedValue for f64 {
    fn multiply(self, count: u64) -> Result<Self> {
        Ok(self * count as f64)
    }
    fn add(self, other: Self) -> Result<Self> {
        Ok(self + other)
    }
}

impl RepeatedValue for i64 {
    fn multiply(self, count: u64) -> Result<Self> {
        let count = i64::try_from(count).map_err(|_| repeated_overflow())?;
        self.checked_mul(count).ok_or_else(repeated_overflow)
    }
    fn add(self, other: Self) -> Result<Self> {
        self.checked_add(other).ok_or_else(repeated_overflow)
    }
}

impl RepeatedValue for i128 {
    fn multiply(self, count: u64) -> Result<Self> {
        hugeint_multiply(self, i128::from(count))
    }
    fn add(self, other: Self) -> Result<Self> {
        self.checked_add(other).ok_or_else(repeated_overflow)
    }
}

impl RepeatedValue for roastedduck_types::Interval {
    fn multiply(self, count: u64) -> Result<Self> {
        let count = i64::try_from(count).map_err(|_| repeated_overflow())?;
        crate::operator::interval_multiply(self, count)
    }
    fn add(self, other: Self) -> Result<Self> {
        crate::operator::interval_add(self, other)
    }
}

/// 2.0.1's `RepeatedSumState::Combine`.
pub(crate) fn repeated_sum<T: RepeatedValue>(
    source: &SumState<T>,
    target: &mut SumState<T>,
    count: u64,
) -> Result<()> {
    if !source.is_set {
        return Ok(());
    }
    target.is_set = true;
    let (value, total) = (source.value, target.value);
    target.value = total.add(value.multiply(count)?)?;
    Ok(())
}

/// 2.0.1 `SumState::STATE_TYPE = OptionalStateType<T>`: the physical sum (HUGEINT, BIGINT
/// or DOUBLE), NULL before the first value.
impl<T: StateScalar + Default> ExportableState for SumState<T> {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        T::LOGICAL_TYPE
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        states.write_optional(result, |state| state.is_set.then_some(state.value));
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        states.read(values, |state, value| {
            state.is_set = true;
            state.value = value;
        });
        Ok(())
    }
}

/// Sums small integers (BOOLEAN, SMALLINT and narrow DECIMALs) into 64 bits
/// (DuckDB's `IntegerSumOperation`).
struct IntegerSum<I>(PhantomData<fn() -> I>);

impl<I: NativeType + Into<i64>> UnaryAggregate for IntegerSum<I> {
    type Input = I;
    type State = SumState<i64>;
    type Output = i128;

    #[inline]
    fn update(state: &mut SumState<i64>, value: I) -> Result<()> {
        state.is_set = true;
        state.value = state.value.wrapping_add(value.into());
        Ok(())
    }

    fn update_values(state: &mut SumState<i64>, values: &[I]) -> Result<()> {
        state.is_set |= !values.is_empty();
        state.value = state.value.wrapping_add(wrapping_sum_i64(values));
        Ok(())
    }

    const RUN_UPDATE: RunUpdate = RunUpdate::ManyGroups;

    fn update_iter(state: &mut SumState<i64>, values: impl Iterator<Item = I>) -> Result<()> {
        *state = values.fold(*state, |state, value| SumState {
            is_set: true,
            value: state.value.wrapping_add(value.into()),
        });
        Ok(())
    }

    fn update_repeated(state: &mut SumState<i64>, value: I, count: usize) -> Result<()> {
        state.is_set = true;
        state.value = state.value.wrapping_add(value.into().wrapping_mul(count as i64));
        Ok(())
    }

    fn combine(source: &SumState<i64>, target: &mut SumState<i64>) -> Result<()> {
        target.is_set |= source.is_set;
        target.value = target.value.wrapping_add(source.value);
        Ok(())
    }

    fn finalize(state: &SumState<i64>) -> Result<Option<i128>> {
        Ok(state.is_set.then_some(i128::from(state.value)))
    }

    roastedduck_function::exportable_state!();

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_sum(source, target, count))
    }
}

/// Sums INTEGER/BIGINT values into a 128-bit integer without overflow checks
/// (DuckDB's `SumToHugeintOperation` with `AddToHugeint`).
struct SumToHugeint<I>(PhantomData<fn() -> I>);

impl<I: NativeType + Into<i128>> UnaryAggregate for SumToHugeint<I> {
    type Input = I;
    type State = SumState<i128>;
    type Output = i128;

    #[inline]
    fn update(state: &mut SumState<i128>, value: I) -> Result<()> {
        state.is_set = true;
        state.value = state.value.wrapping_add(value.into());
        Ok(())
    }

    fn update_values(state: &mut SumState<i128>, values: &[I]) -> Result<()> {
        state.is_set |= !values.is_empty();
        state.value = state.value.wrapping_add(wrapping_sum_i128(values));
        Ok(())
    }

    const RUN_UPDATE: RunUpdate = RunUpdate::ManyGroups;

    fn update_iter(state: &mut SumState<i128>, values: impl Iterator<Item = I>) -> Result<()> {
        *state = values.fold(*state, |state, value| SumState {
            is_set: true,
            value: state.value.wrapping_add(value.into()),
        });
        Ok(())
    }

    fn update_repeated(state: &mut SumState<i128>, value: I, count: usize) -> Result<()> {
        state.is_set = true;
        state.value = state.value.wrapping_add(value.into().wrapping_mul(count as i128));
        Ok(())
    }

    fn combine(source: &SumState<i128>, target: &mut SumState<i128>) -> Result<()> {
        target.is_set |= source.is_set;
        target.value = target.value.wrapping_add(source.value);
        Ok(())
    }

    fn finalize(state: &SumState<i128>) -> Result<Option<i128>> {
        Ok(state.is_set.then_some(state.value))
    }

    roastedduck_function::exportable_state!();

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_sum(source, target, count))
    }
}

/// Sums HUGEINT values with overflow checks (DuckDB's `HugeintSumOperation`).
struct HugeintSum;

impl UnaryAggregate for HugeintSum {
    type Input = i128;
    type State = SumState<i128>;
    type Output = i128;

    #[inline]
    fn update(state: &mut SumState<i128>, value: i128) -> Result<()> {
        state.is_set = true;
        state.value = hugeint_add(state.value, value)?;
        Ok(())
    }

    fn update_repeated(state: &mut SumState<i128>, value: i128, count: usize) -> Result<()> {
        state.is_set = true;
        let product = hugeint_multiply(value, count as i128)?;
        state.value = hugeint_add(state.value, product)?;
        Ok(())
    }

    fn combine(source: &SumState<i128>, target: &mut SumState<i128>) -> Result<()> {
        target.value = hugeint_add(target.value, source.value)?;
        target.is_set |= source.is_set;
        Ok(())
    }

    fn finalize(state: &SumState<i128>) -> Result<Option<i128>> {
        Ok(state.is_set.then_some(state.value))
    }

    roastedduck_function::exportable_state!();

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_sum(source, target, count))
    }
}

/// Sums DOUBLE values in input order (DuckDB's `NumericSumOperation`).
struct DoubleSum;

impl UnaryAggregate for DoubleSum {
    type Input = f64;
    type State = SumState<f64>;
    type Output = f64;

    #[inline]
    fn update(state: &mut SumState<f64>, value: f64) -> Result<()> {
        state.is_set = true;
        state.value += value;
        Ok(())
    }

    fn update_values(state: &mut SumState<f64>, values: &[f64]) -> Result<()> {
        Self::update_iter(state, values.iter().copied())
    }

    fn update_iter(state: &mut SumState<f64>, values: impl Iterator<Item = f64>) -> Result<()> {
        *state = values.fold(*state, |state, value| SumState {
            is_set: true,
            value: state.value + value,
        });
        Ok(())
    }

    fn update_repeated(state: &mut SumState<f64>, value: f64, count: usize) -> Result<()> {
        state.is_set = true;
        state.value = value.contracted_mul_add(count as i64 as f64, state.value);
        Ok(())
    }

    fn combine(source: &SumState<f64>, target: &mut SumState<f64>) -> Result<()> {
        target.is_set |= source.is_set;
        target.value += source.value;
        Ok(())
    }

    fn finalize(state: &SumState<f64>) -> Result<Option<f64>> {
        Ok(state.is_set.then_some(state.value))
    }

    roastedduck_function::exportable_state!();

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_sum(source, target, count))
    }
}

/// One step of compensated summation (DuckDB 2.0.1's `KahanAddInternal`, Neumaier
/// summation): the exact rounding error of each addition (`TwoSum`) is accumulated in
/// `error`; the compensated sum is `summed - error` ([`kahan_finalize`]).
#[inline]
pub(crate) fn kahan_add(input: f64, summed: &mut f64, error: &mut f64) {
    let new_value = *summed + input;
    let input_part = new_value - *summed;
    let rounding = (*summed - (new_value - input_part)) + (input - input_part);
    *error -= rounding;
    *summed = new_value;
}

/// `KahanFinalize`: the compensated sum; once the sum overflows the error term is
/// meaningless (inf - inf).
#[inline]
pub(crate) fn kahan_finalize(summed: f64, error: f64) -> f64 {
    if summed.is_finite() {
        summed - error
    } else {
        summed
    }
}

/// A compensated sum (DuckDB's `KahanSumState`).
#[derive(Clone, Copy, Debug, Default)]
struct KahanState {
    is_set: bool,
    value: f64,
    error: f64,
}

/// 2.0.1 `KahanSumState::STATE_TYPE = OptionalStateType<StructStateType<double, double>>`
/// with the fields `value` and `err`.
impl ExportableState for KahanState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        kahan_state_type()
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.value);
        states.write(&mut fields[1], |state| state.error);
        states.null_unless(result, |state| state.is_set);
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.value = value);
        states.read(&fields[1], |state, value| state.error = value);
        for (_, state) in states.iter_mut() {
            state.is_set = true;
        }
        Ok(())
    }
}

/// `STRUCT(value DOUBLE, err DOUBLE)`.
pub(crate) fn kahan_state_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("value".into(), LogicalType::DOUBLE),
        ("err".into(), LogicalType::DOUBLE),
    ])
}

/// `kahan_sum`/`fsum` (DuckDB's `KahanSumOperation`).
struct KahanSum;

impl UnaryAggregate for KahanSum {
    type Input = f64;
    type State = KahanState;
    type Output = f64;

    #[inline]
    fn update(state: &mut KahanState, value: f64) -> Result<()> {
        state.is_set = true;
        kahan_add(value, &mut state.value, &mut state.error);
        Ok(())
    }

    fn update_repeated(state: &mut KahanState, value: f64, count: usize) -> Result<()> {
        state.is_set = true;
        kahan_add(value * count as f64, &mut state.value, &mut state.error);
        Ok(())
    }

    // 2.0.1 `KahanSumState::Combine`.
    fn combine(source: &KahanState, target: &mut KahanState) -> Result<()> {
        target.is_set |= source.is_set;
        kahan_add(source.value, &mut target.value, &mut target.error);
        target.error += source.error;
        Ok(())
    }

    fn finalize(state: &KahanState) -> Result<Option<f64>> {
        Ok(state.is_set.then(|| kahan_finalize(state.value, state.error)))
    }

    roastedduck_function::exportable_state!();
}

/// The `sum` aggregate of a physical input type (DuckDB's `GetSumAggregate`), with
/// `HUGEINT` result.
fn sum_aggregate(physical: PhysicalType, input: LogicalType) -> Result<AggregateFunction> {
    let ret = LogicalType::HUGEINT;
    let args = vec![input];
    let function = match physical {
        PhysicalType::Bool => AggregateFunction::new("sum", args, ret, Unary::<IntegerSum<bool>>::default()),
        PhysicalType::Int16 => AggregateFunction::new("sum", args, ret, Unary::<IntegerSum<i16>>::default()),
        PhysicalType::Int32 => {
            AggregateFunction::new("sum", args, ret, Unary::<SumToHugeint<i32>>::default())
        }
        PhysicalType::Int64 => {
            AggregateFunction::new("sum", args, ret, Unary::<SumToHugeint<i64>>::default())
        }
        PhysicalType::Int128 => AggregateFunction::new("sum", args, ret, Unary::<HugeintSum>::default()),
        _ => return Err(Error::internal("Unimplemented sum aggregate")),
    };
    Ok(function.order_independent())
}

/// DuckDB 2.0.1's `DecimalSumOperation`: the sum `S` of a DECIMAL, whose result must fit
/// in a DECIMAL(38) (checked when finalizing, also for imported states).
struct DecimalSum<S>(PhantomData<fn() -> S>);

impl<S: UnaryAggregate<Output = i128>> UnaryAggregate for DecimalSum<S> {
    type Input = S::Input;
    type State = S::State;
    type Output = i128;

    #[inline]
    fn update(state: &mut S::State, value: S::Input) -> Result<()> {
        S::update(state, value)
    }

    fn update_values(state: &mut S::State, values: &[S::Input]) -> Result<()> {
        S::update_values(state, values)
    }

    const RUN_UPDATE: RunUpdate = S::RUN_UPDATE;

    fn update_iter(state: &mut S::State, values: impl Iterator<Item = S::Input>) -> Result<()> {
        S::update_iter(state, values)
    }

    fn update_repeated(state: &mut S::State, value: S::Input, count: usize) -> Result<()> {
        S::update_repeated(state, value, count)
    }

    fn combine(source: &S::State, target: &mut S::State) -> Result<()> {
        S::combine(source, target)
    }

    fn finalize(state: &S::State) -> Result<Option<i128>> {
        let result = S::finalize(state)?;
        if let Some(value) = result {
            let max_value = 10i128.pow(u32::from(LogicalType::MAX_DECIMAL_WIDTH));
            if value >= max_value || value <= -max_value {
                return Err(Error::out_of_range(format!(
                    "Overflow in SUM of DECIMAL: the result does not fit in DECIMAL({})",
                    LogicalType::MAX_DECIMAL_WIDTH
                )));
            }
        }
        Ok(result)
    }

    fn combine_repeated(source: &S::State, target: &mut S::State, count: u64) -> Option<Result<()>> {
        S::combine_repeated(source, target, count)
    }

    fn state_type(input: &StateTypeInput<'_>) -> Option<LogicalType> {
        S::state_type(input)
    }

    fn export_states(states: &StateExport<'_, S::State>, result: &mut Vector) -> Result<()> {
        S::export_states(states, result)
    }

    fn import_states(states: &mut StateImport<'_, S::State>, values: &Vector) -> Result<()> {
        S::import_states(states, values)
    }
}

/// DuckDB 2.0.1's `GetDecimalSumAggregate`: the sums of DECIMALs stored in 32 bits or more
/// are checked against DECIMAL(38); smaller ones always fit.
fn decimal_sum_aggregate(physical: PhysicalType, input: LogicalType) -> Result<AggregateFunction> {
    let ret = LogicalType::HUGEINT;
    let args = vec![input.clone()];
    let function = match physical {
        PhysicalType::Int32 => AggregateFunction::new(
            "sum",
            args,
            ret,
            Unary::<DecimalSum<SumToHugeint<i32>>>::default(),
        ),
        PhysicalType::Int64 => AggregateFunction::new(
            "sum",
            args,
            ret,
            Unary::<DecimalSum<SumToHugeint<i64>>>::default(),
        ),
        PhysicalType::Int128 => {
            AggregateFunction::new("sum", args, ret, Unary::<DecimalSum<HugeintSum>>::default())
        }
        _ => return sum_aggregate(physical, input),
    };
    Ok(function.order_independent())
}

/// DuckDB's `BindDecimalSum`: sums the unscaled values into `DECIMAL(38, scale)`.
fn bind_decimal_sum(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let decimal_type = crate::aggregate::decimal_argument("sum", &input.argument_types[0])?;
    let scale = decimal_type.decimal_properties().map_or(0, |(_, scale)| scale);
    let mut bound = decimal_sum_aggregate(decimal_type.physical_type(), decimal_type)?;
    bound.return_type = LogicalType::decimal(LogicalType::MAX_DECIMAL_WIDTH, scale);
    function.replace_with(bound);
    Ok(None)
}

/// A plain bind callback.
type BindFn = fn(&mut AggregateFunction, &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>>;

fn decimal_overload(bind: BindFn) -> AggregateFunction {
    AggregateFunction::unbound(
        vec![LogicalType::simple(LogicalTypeId::Decimal)],
        LogicalType::simple(LogicalTypeId::Decimal),
        bind,
    )
}

/// The `sum` set (DuckDB's `SumFun::GetFunctions`). `sum(BIGNUM)` is not supported yet.
pub fn sum_functions() -> Result<AggregateFunctionSet> {
    let mut set = AggregateFunctionSet::new("sum");
    set.add(decimal_overload(bind_decimal_sum));
    set.add(sum_aggregate(PhysicalType::Bool, LogicalType::BOOLEAN)?);
    set.add(sum_aggregate(PhysicalType::Int16, LogicalType::SMALLINT)?);
    set.add(sum_aggregate(PhysicalType::Int32, LogicalType::INTEGER)?);
    set.add(sum_aggregate(PhysicalType::Int64, LogicalType::BIGINT)?);
    set.add(sum_aggregate(PhysicalType::Int128, LogicalType::HUGEINT)?);
    set.add(AggregateFunction::new(
        "sum",
        vec![LogicalType::DOUBLE],
        LogicalType::DOUBLE,
        Unary::<DoubleSum>::default(),
    ));
    set.add(AggregateFunction::new(
        "sum",
        vec![LogicalType::BIGNUM],
        LogicalType::BIGNUM,
        roastedduck_function::aggregate::Typed(BignumSum),
    ));
    Ok(set.renamed("sum"))
}

/// `count_if(BOOLEAN) -> HUGEINT` (DuckDB's `CountIfFun`).
pub fn count_if_functions() -> Result<AggregateFunctionSet> {
    Ok(AggregateFunctionSet::single(
        "count_if",
        sum_aggregate(PhysicalType::Bool, LogicalType::BOOLEAN)?,
    )
    .renamed("count_if"))
}

/// DuckDB 2.0.1's `SumNoOverflowBind`: binding `sum_no_overflow` by name (an exported
/// plan or aggregate state names it) binds the regular `sum`, with the no-overflow
/// implementation swapped in as statistics propagation does; a DECIMAL argument binds
/// `sum`'s DECIMAL overload.
fn sum_no_overflow_bind(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    if function
        .arguments
        .first()
        .is_some_and(|ty| ty.id() == LogicalTypeId::Decimal)
    {
        return bind_decimal_sum(function, input);
    }
    // The INTEGER and BIGINT overloads are the no-overflow implementations of `sum`, with
    // its HUGEINT result.
    Ok(None)
}

/// DuckDB's `SumNoOverflowSerialize`: nothing, the function is bound again from its
/// arguments.
#[allow(clippy::unnecessary_wraps, reason = "a serialize callback")]
fn serialize_sum_no_overflow(
    _: &mut dyn roastedduck_serde::Serializer,
    _: Option<&dyn FunctionData>,
    _: &AggregateFunction,
) -> Result<()> {
    Ok(())
}

/// `sum_no_overflow`, which the optimizer substitutes for `sum` when statistics prove the
/// sum fits; called by name, it binds as `sum`.
pub fn sum_no_overflow_functions() -> AggregateFunctionSet {
    let mut set = AggregateFunctionSet::new("sum_no_overflow");
    for (ty, function) in [
        (
            LogicalType::INTEGER,
            AggregateFunction::new(
                "",
                vec![],
                LogicalType::HUGEINT,
                Unary::<IntegerSum<i32>>::default(),
            ),
        ),
        (
            LogicalType::BIGINT,
            AggregateFunction::new(
                "",
                vec![],
                LogicalType::HUGEINT,
                Unary::<IntegerSum<i64>>::default(),
            ),
        ),
    ] {
        let mut function = function.with_bind(sum_no_overflow_bind).order_independent();
        function.arguments = vec![ty];
        function.serialize = Some(Arc::new(serialize_sum_no_overflow));
        function.deserialize = Some(|_, _, _| Ok(None));
        set.add(function);
    }
    let mut decimal = decimal_overload(sum_no_overflow_bind);
    decimal.serialize = Some(Arc::new(serialize_sum_no_overflow));
    set.add(decimal);
    set.renamed("sum_no_overflow")
}

/// `kahan_sum(DOUBLE) -> DOUBLE` (aliases `fsum`, `sumkahan`).
pub fn kahan_sum_functions() -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        "kahan_sum",
        AggregateFunction::new(
            "kahan_sum",
            vec![LogicalType::DOUBLE],
            LogicalType::DOUBLE,
            Unary::<KahanSum>::default(),
        ),
    )
}

/// `sum(BIGNUM)` (DuckDB's `BignumOperation`): exact addition of variable-size integers.
#[derive(Debug, Clone, Copy)]
struct BignumSum;

impl roastedduck_function::aggregate::Aggregate for BignumSum {
    type State = Option<roastedduck_function::bignum::Intermediate>;

    fn initialize(&self) -> Self::State {
        None
    }

    fn update(
        &self,
        inputs: &[roastedduck_types::Vector],
        _: roastedduck_function::aggregate::AggregateInput<'_>,
        states: &mut roastedduck_function::aggregate::States<'_, Self::State>,
        count: usize,
    ) -> Result<()> {
        use roastedduck_function::bignum::Intermediate;
        let vector = &inputs[0];
        let values = vector.unified::<roastedduck_types::StringT>();
        for row in 0..count {
            if let Some(value) = values.get(row) {
                let input = Intermediate::from_bignum(vector.string_value(&value));
                states
                    .get(row)
                    .get_or_insert_with(Intermediate::zero)
                    .add_in_place(&input)?;
            }
        }
        Ok(())
    }

    fn combine(
        &self,
        source: &Self::State,
        target: &mut Self::State,
        _: roastedduck_function::aggregate::AggregateInput<'_>,
    ) -> Result<()> {
        if let Some(source) = source {
            target
                .get_or_insert_with(roastedduck_function::bignum::Intermediate::zero)
                .add_in_place(source)?;
        }
        Ok(())
    }

    fn finalize(
        &self,
        state: &mut Self::State,
        _: roastedduck_function::aggregate::AggregateInput<'_>,
        result: &mut roastedduck_types::Vector,
        row: usize,
    ) -> Result<()> {
        if let Some(value) = state {
            let string = result.add_string(&value.to_bignum());
            result.values_mut::<roastedduck_types::StringT>()[row] = string;
        } else {
            result.set_null(row);
        }
        Ok(())
    }
}
