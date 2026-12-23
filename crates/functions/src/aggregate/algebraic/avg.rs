//! `avg`/`mean` and `favg` (DuckDB's `avg.cpp`).

use std::marker::PhantomData;
use std::sync::Arc;

use roastedduck_common::{ContractedMulAdd, Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    AggregateInput, ExportableState, RunUpdate, StateExport, StateImport, StateScalar, StateTypeInput, Unary,
    UnaryAggregate,
};
use roastedduck_function::cast::numeric::i128_to_f64;
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, BindInput, FunctionData};
use roastedduck_types::{Interval, LogicalType, LogicalTypeId, NativeType, PhysicalType, TimeTz, Vector};

use crate::aggregate::distributive::sum::{
    RepeatedValue, hugeint_add, hugeint_multiply, kahan_add, kahan_finalize, repeated_overflow,
    wrapping_sum_i64, wrapping_sum_i128,
};
use crate::operator::{interval_add, interval_multiply};
use crate::temporal::time_tz_normalized_micros;

/// The divisor applied to DECIMAL averages: `10^scale` (DuckDB's `AverageDecimalBindData`).
#[derive(Debug, Clone, Copy, PartialEq)]
struct DecimalScale(f64);

impl FunctionData for DecimalScale {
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

/// `count * 10^scale` for DECIMAL averages, `count` otherwise (`GetAverageDivident`).
fn divident(count: u64, input: AggregateInput<'_>) -> f64 {
    let count = count as f64;
    match input
        .bind_data
        .and_then(|data| data.as_any().downcast_ref::<DecimalScale>())
    {
        Some(scale) => count * scale.0,
        None => count,
    }
}

/// Match the reference target's long-double intermediate without enlarging the state.
fn wide_average(sum: i128, count: u64, input: AggregateInput<'_>) -> f64 {
    let scale = input
        .bind_data
        .and_then(|data| data.as_any().downcast_ref::<DecimalScale>())
        .map(|scale| scale.0);
    super::avg_precision::average(sum, count, scale)
}

/// Count and running sum (DuckDB's `AvgState`), at most 8-byte aligned like DuckDB's (see
/// `SumState`).
#[derive(Clone, Copy, Debug, Default)]
#[repr(C, packed(8))]
struct AvgState<T> {
    count: u64,
    value: T,
}

/// 2.0.1 `AvgState::STATE_TYPE = StructStateType<uint64_t, T>` with the fields `count`
/// and `value`.
impl<T: StateScalar + Default> ExportableState for AvgState<T> {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("count".into(), LogicalType::UBIGINT),
            ("value".into(), T::LOGICAL_TYPE),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.count);
        states.write(&mut fields[1], |state| state.value);
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.count = value);
        states.read(&fields[1], |state, value| state.value = value);
        Ok(())
    }
}

/// 2.0.1's `RepeatedAverageState::Combine`: the count and the sum `count` times.
fn repeated_average<T: RepeatedValue + Default>(
    source: &AvgState<T>,
    target: &mut AvgState<T>,
    count: u64,
) -> Result<()> {
    if source.count == 0 {
        return Ok(());
    }
    let repeated = source.count.checked_mul(count).ok_or_else(repeated_overflow)?;
    target.count = target.count.checked_add(repeated).ok_or_else(repeated_overflow)?;
    let (value, total) = (source.value, target.value);
    target.value = total.add(value.multiply(count)?)?;
    Ok(())
}

/// The state type of the TIMESTAMP and TIME averages (`AvgState<hugeint_t>`).
fn hugeint_avg_state_type() -> LogicalType {
    <AvgState<i128> as ExportableState>::state_type(&StateTypeInput {
        return_type: &LogicalType::HUGEINT,
        arguments: &[],
        bind_data: None,
    })
}

/// `ValidateTimeAverageStates` / `ValidateTimeNSAverageStates`: the average of TIME
/// values is within a day.
fn validate_time_average(state: &AvgState<i128>, units_per_day: i128) -> Result<()> {
    if state.count == 0 {
        return Ok(());
    }
    let max_value = i128::from(state.count).saturating_mul(units_per_day);
    let value = state.value;
    if value < 0 || value > max_value {
        return Err(Error::invalid_input(format!(
            "Invalid avg state - the average of {value} over {} values is not a valid time",
            { state.count }
        )));
    }
    Ok(())
}

/// SMALLINT (and narrow DECIMAL) averages, summed in 64 bits
/// (DuckDB's `IntegerAverageOperation`).
struct SmallIntegerAverage<I>(PhantomData<fn() -> I>);

impl<I: NativeType + Into<i64>> UnaryAggregate for SmallIntegerAverage<I> {
    type Input = I;
    type State = AvgState<i64>;
    type Output = f64;

    #[inline]
    fn update(state: &mut AvgState<i64>, value: I) -> Result<()> {
        state.count += 1;
        state.value = state.value.wrapping_add(value.into());
        Ok(())
    }

    fn update_values(state: &mut AvgState<i64>, values: &[I]) -> Result<()> {
        state.count += values.len() as u64;
        state.value = state.value.wrapping_add(wrapping_sum_i64(values));
        Ok(())
    }

    const RUN_UPDATE: RunUpdate = RunUpdate::ManyGroups;

    fn update_iter(state: &mut AvgState<i64>, values: impl Iterator<Item = I>) -> Result<()> {
        *state = values.fold(*state, |state, value| AvgState {
            count: state.count + 1,
            value: state.value.wrapping_add(value.into()),
        });
        Ok(())
    }

    fn update_repeated(state: &mut AvgState<i64>, value: I, count: usize) -> Result<()> {
        state.count += count as u64;
        state.value = state.value.wrapping_add(value.into().wrapping_mul(count as i64));
        Ok(())
    }

    fn combine(source: &AvgState<i64>, target: &mut AvgState<i64>) -> Result<()> {
        target.count += source.count;
        target.value = target.value.wrapping_add(source.value);
        Ok(())
    }

    fn finalize(_: &AvgState<i64>) -> Result<Option<f64>> {
        Err(Error::internal("average finalized without input"))
    }

    fn finalize_with(state: &AvgState<i64>, input: AggregateInput<'_>) -> Result<Option<f64>> {
        if state.count == 0 {
            return Ok(None);
        }
        Ok(Some(state.value as f64 / divident(state.count, input)))
    }

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_average(source, target, count))
    }

    roastedduck_function::exportable_state!();
}

/// INTEGER/BIGINT (and DECIMAL) averages, summed into 128 bits
/// (DuckDB's `IntegerAverageOperationHugeint`).
struct IntegerAverage<I>(PhantomData<fn() -> I>);

impl<I: NativeType + Into<i128>> UnaryAggregate for IntegerAverage<I> {
    type Input = I;
    type State = AvgState<i128>;
    type Output = f64;

    #[inline]
    fn update(state: &mut AvgState<i128>, value: I) -> Result<()> {
        state.count += 1;
        state.value = state.value.wrapping_add(value.into());
        Ok(())
    }

    fn update_values(state: &mut AvgState<i128>, values: &[I]) -> Result<()> {
        state.count += values.len() as u64;
        state.value = state.value.wrapping_add(wrapping_sum_i128(values));
        Ok(())
    }

    const RUN_UPDATE: RunUpdate = RunUpdate::ManyGroups;

    fn update_iter(state: &mut AvgState<i128>, values: impl Iterator<Item = I>) -> Result<()> {
        *state = values.fold(*state, |state, value| AvgState {
            count: state.count + 1,
            value: state.value.wrapping_add(value.into()),
        });
        Ok(())
    }

    fn update_repeated(state: &mut AvgState<i128>, value: I, count: usize) -> Result<()> {
        state.count += count as u64;
        state.value = state.value.wrapping_add(value.into().wrapping_mul(count as i128));
        Ok(())
    }

    fn combine(source: &AvgState<i128>, target: &mut AvgState<i128>) -> Result<()> {
        target.count += source.count;
        target.value = target.value.wrapping_add(source.value);
        Ok(())
    }

    fn finalize(_: &AvgState<i128>) -> Result<Option<f64>> {
        Err(Error::internal("average finalized without input"))
    }

    fn finalize_with(state: &AvgState<i128>, input: AggregateInput<'_>) -> Result<Option<f64>> {
        if state.count == 0 {
            return Ok(None);
        }
        Ok(Some(wide_average(state.value, state.count, input)))
    }

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_average(source, target, count))
    }

    roastedduck_function::exportable_state!();
}

/// HUGEINT averages with overflow checks (DuckDB's `HugeintAverageOperation`).
struct HugeintAverage;

impl UnaryAggregate for HugeintAverage {
    type Input = i128;
    type State = AvgState<i128>;
    type Output = f64;

    #[inline]
    fn update(state: &mut AvgState<i128>, value: i128) -> Result<()> {
        state.count += 1;
        state.value = hugeint_add(state.value, value)?;
        Ok(())
    }

    fn update_repeated(state: &mut AvgState<i128>, value: i128, count: usize) -> Result<()> {
        state.count += count as u64;
        state.value = hugeint_add(state.value, hugeint_multiply(value, count as i128)?)?;
        Ok(())
    }

    fn combine(source: &AvgState<i128>, target: &mut AvgState<i128>) -> Result<()> {
        target.value = hugeint_add(target.value, source.value)?;
        target.count += source.count;
        Ok(())
    }

    fn finalize(_: &AvgState<i128>) -> Result<Option<f64>> {
        Err(Error::internal("average finalized without input"))
    }

    fn finalize_with(state: &AvgState<i128>, input: AggregateInput<'_>) -> Result<Option<f64>> {
        if state.count == 0 {
            return Ok(None);
        }
        Ok(Some(wide_average(state.value, state.count, input)))
    }

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_average(source, target, count))
    }

    roastedduck_function::exportable_state!();
}

/// DOUBLE averages (DuckDB's `NumericAverageOperation`).
struct DoubleAverage;

impl UnaryAggregate for DoubleAverage {
    type Input = f64;
    type State = AvgState<f64>;
    type Output = f64;

    #[inline]
    fn update(state: &mut AvgState<f64>, value: f64) -> Result<()> {
        state.count += 1;
        state.value += value;
        Ok(())
    }

    fn update_values(state: &mut AvgState<f64>, values: &[f64]) -> Result<()> {
        Self::update_iter(state, values.iter().copied())
    }

    fn update_iter(state: &mut AvgState<f64>, values: impl Iterator<Item = f64>) -> Result<()> {
        *state = values.fold(*state, |state, value| AvgState {
            count: state.count + 1,
            value: state.value + value,
        });
        Ok(())
    }

    fn update_repeated(state: &mut AvgState<f64>, value: f64, count: usize) -> Result<()> {
        state.count += count as u64;
        state.value = value.contracted_mul_add(count as i64 as f64, state.value);
        Ok(())
    }

    fn combine(source: &AvgState<f64>, target: &mut AvgState<f64>) -> Result<()> {
        target.count += source.count;
        target.value += source.value;
        Ok(())
    }

    fn finalize(state: &AvgState<f64>) -> Result<Option<f64>> {
        Ok((state.count > 0).then(|| state.value / state.count as f64))
    }

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_average(source, target, count))
    }

    roastedduck_function::exportable_state!();
}

/// Kahan-compensated average (`favg`, DuckDB's `KahanAverageOperation`).
#[derive(Clone, Copy, Debug, Default)]
struct KahanAvgState {
    count: u64,
    value: f64,
    error: f64,
}

struct KahanAverage;

impl UnaryAggregate for KahanAverage {
    type Input = f64;
    type State = KahanAvgState;
    type Output = f64;

    #[inline]
    fn update(state: &mut KahanAvgState, value: f64) -> Result<()> {
        state.count += 1;
        kahan_add(value, &mut state.value, &mut state.error);
        Ok(())
    }

    fn update_repeated(state: &mut KahanAvgState, value: f64, count: usize) -> Result<()> {
        state.count += count as u64;
        kahan_add(value * count as f64, &mut state.value, &mut state.error);
        Ok(())
    }

    // 2.0.1 `KahanAvgState::Combine`.
    fn combine(source: &KahanAvgState, target: &mut KahanAvgState) -> Result<()> {
        target.count += source.count;
        kahan_add(source.value, &mut target.value, &mut target.error);
        target.error += source.error;
        Ok(())
    }

    // 2.0.1 `KahanAverageOperation::Finalize`.
    fn finalize(state: &KahanAvgState) -> Result<Option<f64>> {
        if state.count == 0 {
            return Ok(None);
        }
        Ok(Some(
            kahan_finalize(state.value, state.error) / state.count as f64,
        ))
    }

    roastedduck_function::exportable_state!();
}

/// 2.0.1 `KahanAvgState::STATE_TYPE = StructStateType<uint64_t, double, double>` with the
/// fields `count`, `value` and `err`.
impl ExportableState for KahanAvgState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("count".into(), LogicalType::UBIGINT),
            ("value".into(), LogicalType::DOUBLE),
            ("err".into(), LogicalType::DOUBLE),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.count);
        states.write(&mut fields[1], |state| state.value);
        states.write(&mut fields[2], |state| state.error);
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.count = value);
        states.read(&fields[1], |state, value| state.value = value);
        states.read(&fields[2], |state, value| state.error = value);
        Ok(())
    }
}

/// INTERVAL averages (DuckDB's `IntervalAverageOperation`).
struct IntervalAverage;

impl UnaryAggregate for IntervalAverage {
    type Input = Interval;
    type State = AvgState<Interval>;
    type Output = Interval;

    fn update(state: &mut AvgState<Interval>, value: Interval) -> Result<()> {
        state.count += 1;
        state.value = interval_add(state.value, value)?;
        Ok(())
    }

    fn update_repeated(state: &mut AvgState<Interval>, value: Interval, count: usize) -> Result<()> {
        state.count += count as u64;
        let total = interval_multiply(value, count as i64)?;
        state.value = interval_add(state.value, total)?;
        Ok(())
    }

    fn combine(source: &AvgState<Interval>, target: &mut AvgState<Interval>) -> Result<()> {
        target.count += source.count;
        target.value = interval_add(target.value, source.value)?;
        Ok(())
    }

    fn finalize(state: &AvgState<Interval>) -> Result<Option<Interval>> {
        if state.count == 0 {
            return Ok(None);
        }
        // 2.0.1's `IntervalAverageOperation::Finalize`: the remainders shift right; the
        // day remainder in micros can exceed 64 bits for large counts.
        let value = state.value;
        let count = state.count as i64;
        let months = i64::from(value.months);
        let days = i64::from(value.days);
        let mut target_days = days / count;
        let mut days_remainder = days % count;
        let months_remainder = (months % count) * Interval::DAYS_PER_MONTH;
        target_days += months_remainder / count;
        days_remainder += months_remainder % count;
        let shifted_days = i128::from(days_remainder) * i128::from(Interval::MICROS_PER_DAY);
        let micros_remainder = value.micros % count + (shifted_days / i128::from(count)) as i64;
        let micros = value.micros / count + micros_remainder;
        Ok(Some(Interval {
            months: (months / count) as i32,
            days: target_days as i32,
            micros,
        }))
    }

    // 2.0.1 `IntervalAvgState::STATE_TYPE = StructStateType<int64_t, interval_t>`.
    fn state_type(_: &StateTypeInput<'_>) -> Option<LogicalType> {
        Some(LogicalType::struct_type(vec![
            ("count".into(), LogicalType::BIGINT),
            ("value".into(), LogicalType::INTERVAL),
        ]))
    }

    fn export_states(states: &StateExport<'_, Self::State>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.count as i64);
        states.write(&mut fields[1], |state| state.value);
        Ok(())
    }

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_average(source, target, count))
    }

    fn import_states(states: &mut StateImport<'_, Self::State>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, count: i64| state.count = count as u64);
        states.read(&fields[1], |state, value| state.value = value);
        Ok(())
    }
}

/// TIME averages: the rounded integer mean (DuckDB's `DiscreteAverageOperation`); an exported
/// state imports only when its mean is a time of day, in units of `UNITS_PER_DAY`
/// (`ValidateTimeAverageStates`, 2.0.1's `ValidateTimeNSAverageStates` for `TIME_NS`).
struct DiscreteAverage<const UNITS_PER_DAY: i64>;

/// The microsecond `DiscreteAverageOperation` (TIME, and the TIMESTAMP and TIMETZ averages built on it).
type MicrosAverage = DiscreteAverage<{ Interval::MICROS_PER_DAY }>;

impl<const UNITS_PER_DAY: i64> UnaryAggregate for DiscreteAverage<UNITS_PER_DAY> {
    type Input = i64;
    type State = AvgState<i128>;
    type Output = i64;

    #[inline]
    fn update(state: &mut AvgState<i128>, value: i64) -> Result<()> {
        state.count += 1;
        state.value = state.value.wrapping_add(i128::from(value));
        Ok(())
    }

    fn update_repeated(state: &mut AvgState<i128>, value: i64, count: usize) -> Result<()> {
        state.count += count as u64;
        state.value = state
            .value
            .wrapping_add(i128::from(value).wrapping_mul(count as i128));
        Ok(())
    }

    fn combine(source: &AvgState<i128>, target: &mut AvgState<i128>) -> Result<()> {
        target.count += source.count;
        target.value = target.value.wrapping_add(source.value);
        Ok(())
    }

    fn finalize(state: &AvgState<i128>) -> Result<Option<i64>> {
        if state.count == 0 {
            return Ok(None);
        }
        let count = i128::from(state.count);
        let quotient = state.value / count;
        let remainder = state.value % count;
        let rounded = quotient + i128::from(remainder > count / 2);
        i64::try_from(rounded)
            .map(Some)
            .map_err(|_| Error::out_of_range(format!("Failed to cast from hugeint to int64: {rounded}")))
    }

    // 2.0.1 `TimeAverageStateLayout`: `AvgState<hugeint_t>`, valid times only.
    fn state_type(_: &StateTypeInput<'_>) -> Option<LogicalType> {
        Some(hugeint_avg_state_type())
    }

    fn export_states(states: &StateExport<'_, Self::State>, result: &mut Vector) -> Result<()> {
        AvgState::export(states, result)
    }

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_average(source, target, count))
    }

    fn import_states(states: &mut StateImport<'_, Self::State>, values: &Vector) -> Result<()> {
        AvgState::import(states, values)?;
        for (_, state) in states.iter_mut() {
            validate_time_average(state, i128::from(UNITS_PER_DAY))?;
        }
        Ok(())
    }
}

/// TIMESTAMP averages (2.0.1's `TimestampAverageOperation`): the rounded integer mean; an
/// infinity makes the average that infinity, both make it NULL. A state that saw an
/// infinity has the maximum count and the infinities (1, 2 or both) as its value.
struct TimestampAverage;

impl TimestampAverage {
    const INFINITE_COUNT: u64 = u64::MAX;
    const POSITIVE_INFINITY: i128 = 1;
    const NEGATIVE_INFINITY: i128 = 2;
    const BOTH_INFINITIES: i128 = 3;

    fn add_infinities(state: &mut AvgState<i128>, infinities: i128) {
        if state.count != Self::INFINITE_COUNT {
            state.count = Self::INFINITE_COUNT;
            state.value = 0;
        }
        state.value |= infinities;
    }

    fn infinity(value: i64) -> i128 {
        if value > 0 {
            Self::POSITIVE_INFINITY
        } else {
            Self::NEGATIVE_INFINITY
        }
    }

    fn is_finite(value: i64) -> bool {
        value != i64::MAX && value != -i64::MAX
    }
}

impl UnaryAggregate for TimestampAverage {
    type Input = i64;
    type State = AvgState<i128>;
    type Output = i64;

    #[inline]
    fn update(state: &mut AvgState<i128>, value: i64) -> Result<()> {
        if !Self::is_finite(value) {
            Self::add_infinities(state, Self::infinity(value));
        } else if state.count != Self::INFINITE_COUNT {
            MicrosAverage::update(state, value)?;
        }
        Ok(())
    }

    fn update_repeated(state: &mut AvgState<i128>, value: i64, count: usize) -> Result<()> {
        if !Self::is_finite(value) {
            Self::add_infinities(state, Self::infinity(value));
        } else if state.count != Self::INFINITE_COUNT {
            MicrosAverage::update_repeated(state, value, count)?;
        }
        Ok(())
    }

    fn combine(source: &AvgState<i128>, target: &mut AvgState<i128>) -> Result<()> {
        if source.count == Self::INFINITE_COUNT {
            Self::add_infinities(target, source.value);
        } else if source.count != 0 && target.count != Self::INFINITE_COUNT {
            if target.count == 0 {
                // An empty target holds no sum.
                target.value = 0;
            }
            match target.count.checked_add(source.count) {
                Some(count) if count != Self::INFINITE_COUNT => target.count = count,
                _ => return Err(Error::out_of_range("Overflow in aggregate state combine")),
            }
            target.value = hugeint_add(target.value, source.value)?;
        }
        Ok(())
    }

    // 2.0.1 `TimestampAverageOperation::RepeatedCombine`.
    fn combine_repeated(
        source: &AvgState<i128>,
        target: &mut AvgState<i128>,
        count: u64,
    ) -> Option<Result<()>> {
        if source.count == Self::INFINITE_COUNT {
            if count > 0 {
                Self::add_infinities(target, source.value);
            }
            return Some(Ok(()));
        }
        if target.count == Self::INFINITE_COUNT {
            return Some(Ok(()));
        }
        Some(repeated_average(source, target, count).and_then(|()| {
            if target.count == Self::INFINITE_COUNT {
                Err(repeated_overflow())
            } else {
                Ok(())
            }
        }))
    }

    fn finalize(state: &AvgState<i128>) -> Result<Option<i64>> {
        if state.count != Self::INFINITE_COUNT {
            return MicrosAverage::finalize(state);
        }
        Ok(match state.value {
            Self::POSITIVE_INFINITY => Some(i64::MAX),
            Self::NEGATIVE_INFINITY => Some(-i64::MAX),
            _ => None,
        })
    }

    // 2.0.1 `TimestampAverageStateLayout`: a state with the maximum count holds only
    // infinities.
    fn state_type(_: &StateTypeInput<'_>) -> Option<LogicalType> {
        Some(hugeint_avg_state_type())
    }

    fn export_states(states: &StateExport<'_, Self::State>, result: &mut Vector) -> Result<()> {
        AvgState::export(states, result)
    }

    fn import_states(states: &mut StateImport<'_, Self::State>, values: &Vector) -> Result<()> {
        AvgState::import(states, values)?;
        for (_, state) in states.iter_mut() {
            let sum = state.value;
            if state.count == Self::INFINITE_COUNT
                && !(Self::POSITIVE_INFINITY..=Self::BOTH_INFINITIES).contains(&sum)
            {
                return Err(Error::invalid_input(format!(
                    "Invalid avg state - with a count of {} the value must be 1 (infinity), 2 (-infinity) or 3 \
                     (both), not {sum}",
                    { state.count }
                )));
            }
        }
        Ok(())
    }
}

/// TIME WITH TIME ZONE averages over the UTC-normalized times (DuckDB's
/// `TimeTZAverageOperation`); the result has offset 0.
struct TimeTzAverage;

impl UnaryAggregate for TimeTzAverage {
    type Input = TimeTz;
    type State = AvgState<i128>;
    type Output = TimeTz;

    #[inline]
    fn update(state: &mut AvgState<i128>, value: TimeTz) -> Result<()> {
        MicrosAverage::update(state, time_tz_normalized_micros(value))
    }

    fn update_repeated(state: &mut AvgState<i128>, value: TimeTz, count: usize) -> Result<()> {
        MicrosAverage::update_repeated(state, time_tz_normalized_micros(value), count)
    }

    fn combine(source: &AvgState<i128>, target: &mut AvgState<i128>) -> Result<()> {
        MicrosAverage::combine(source, target)
    }

    fn finalize(state: &AvgState<i128>) -> Result<Option<TimeTz>> {
        Ok(MicrosAverage::finalize(state)?.map(|micros| TimeTz::new(roastedduck_types::Time(micros), 0)))
    }

    // 2.0.1 `TimeAverageStateLayout`.
    fn state_type(input: &StateTypeInput<'_>) -> Option<LogicalType> {
        MicrosAverage::state_type(input)
    }

    fn export_states(states: &StateExport<'_, Self::State>, result: &mut Vector) -> Result<()> {
        MicrosAverage::export_states(states, result)
    }

    fn combine_repeated(source: &Self::State, target: &mut Self::State, count: u64) -> Option<Result<()>> {
        Some(repeated_average(source, target, count))
    }

    fn import_states(states: &mut StateImport<'_, Self::State>, values: &Vector) -> Result<()> {
        MicrosAverage::import_states(states, values)
    }
}

fn average<A: UnaryAggregate>(input: LogicalType, output: LogicalType) -> AggregateFunction {
    AggregateFunction::new("avg", vec![input], output, Unary::<A>::default())
}

/// The average of a physical input type (DuckDB's `GetAverageAggregate`).
fn average_aggregate(physical: PhysicalType, input: LogicalType) -> Result<AggregateFunction> {
    Ok(match physical {
        PhysicalType::Int16 => average::<SmallIntegerAverage<i16>>(input, LogicalType::DOUBLE),
        PhysicalType::Int32 => average::<IntegerAverage<i32>>(input, LogicalType::DOUBLE),
        PhysicalType::Int64 => average::<IntegerAverage<i64>>(input, LogicalType::DOUBLE),
        PhysicalType::Int128 => average::<HugeintAverage>(input, LogicalType::DOUBLE),
        PhysicalType::Interval => average::<IntervalAverage>(input, LogicalType::INTERVAL),
        _ => return Err(Error::internal("Unimplemented average aggregate")),
    })
}

/// DuckDB's `BindDecimalAvg`: averages the unscaled values and divides by `10^scale`.
fn bind_decimal_avg(
    function: &mut AggregateFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let decimal_type = crate::aggregate::decimal_argument("avg", &input.argument_types[0])?;
    let scale = decimal_type.decimal_properties().map_or(0, |(_, scale)| scale);
    let mut bound = average_aggregate(decimal_type.physical_type(), decimal_type)?;
    bound.return_type = LogicalType::DOUBLE;
    function.replace_with(bound);
    Ok(Some(Arc::new(DecimalScale(i128_to_f64(
        10i128.pow(u32::from(scale)),
    )))))
}

/// The `avg` set (alias `mean`).
pub fn avg_functions() -> Result<AggregateFunctionSet> {
    let mut set = AggregateFunctionSet::new("avg");
    set.add(AggregateFunction::unbound(
        vec![LogicalType::simple(LogicalTypeId::Decimal)],
        LogicalType::simple(LogicalTypeId::Decimal),
        bind_decimal_avg,
    ));
    set.add(average_aggregate(PhysicalType::Int16, LogicalType::SMALLINT)?);
    set.add(average_aggregate(PhysicalType::Int32, LogicalType::INTEGER)?);
    set.add(average_aggregate(PhysicalType::Int64, LogicalType::BIGINT)?);
    set.add(average_aggregate(PhysicalType::Int128, LogicalType::HUGEINT)?);
    set.add(average_aggregate(PhysicalType::Interval, LogicalType::INTERVAL)?);
    set.add(average::<DoubleAverage>(LogicalType::DOUBLE, LogicalType::DOUBLE));
    set.add(average::<TimestampAverage>(
        LogicalType::TIMESTAMP,
        LogicalType::TIMESTAMP,
    ));
    set.add(average::<TimestampAverage>(
        LogicalType::TIMESTAMP_TZ,
        LogicalType::TIMESTAMP_TZ,
    ));
    set.add(average::<MicrosAverage>(LogicalType::TIME, LogicalType::TIME));
    set.add(average::<TimeTzAverage>(
        LogicalType::TIME_TZ,
        LogicalType::TIME_TZ,
    ));
    // 2.0.1's `TimestampNSAverageOperation<timestamp_ns_t>` / `<timestamp_tz_ns_t>`: the
    // nanosecond timestamps share the microsecond ones' infinities, so the operation is
    // `TimestampAverageOperation` reading the state as nanoseconds.
    set.add(average::<TimestampAverage>(
        LogicalType::TIMESTAMP_NS,
        LogicalType::TIMESTAMP_NS,
    ));
    set.add(average::<TimestampAverage>(
        LogicalType::TIMESTAMP_TZ_NS,
        LogicalType::TIMESTAMP_TZ_NS,
    ));
    set.add(average::<
        DiscreteAverage<{ Interval::MICROS_PER_DAY * Interval::NANOS_PER_MICRO }>,
    >(LogicalType::TIME_NS, LogicalType::TIME_NS));
    Ok(set.renamed("avg"))
}

/// `favg(DOUBLE) -> DOUBLE`.
pub fn favg_functions() -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        "favg",
        AggregateFunction::new(
            "favg",
            vec![LogicalType::DOUBLE],
            LogicalType::DOUBLE,
            Unary::<KahanAverage>::default(),
        ),
    )
}
