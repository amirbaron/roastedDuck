//! Linear regression aggregates `regr_*(y, x)` (DuckDB 2.0.1's `core_functions/aggregate/
//! regression`): the running states, their 2.0.1 combines (counts that overflow are
//! refused) and their exported state types.

use roastedduck_common::{ContractedMulAdd, Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    BinaryAggregate, ExportableState, StateExport, StateImport, StateTypeInput,
};
use roastedduck_function::{AggregateFunctionSet, NullHandling};
use roastedduck_types::{LogicalType, Vector};

use crate::aggregate::algebraic::stddev::{
    CorrState, CovarState, StddevState, binary_double, combined_count, nested_type,
};

/// Sum and count of one side (DuckDB's `RegrState`).
#[derive(Clone, Copy, Debug, Default)]
struct RegrAvgState {
    sum: f64,
    count: u64,
}

/// 2.0.1 `RegrState::STATE_TYPE = StructStateType<double, uint64_t>` (`sum`, `count`).
impl ExportableState for RegrAvgState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("sum".into(), LogicalType::DOUBLE),
            ("count".into(), LogicalType::UBIGINT),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.sum);
        states.write(&mut fields[1], |state| state.count);
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.sum = value);
        states.read(&fields[1], |state, value| state.count = value);
        Ok(())
    }
}

/// `regr_avgx` (`Y = false`) and `regr_avgy` (`Y = true`).
struct RegrAvg<const Y: bool>;

impl<const Y: bool> BinaryAggregate for RegrAvg<Y> {
    type A = f64;
    type B = f64;
    type State = RegrAvgState;
    type Output = f64;

    #[inline]
    fn update(state: &mut RegrAvgState, y: f64, x: f64) -> Result<()> {
        state.sum += if Y { y } else { x };
        state.count += 1;
        Ok(())
    }

    fn combine(source: &RegrAvgState, target: &mut RegrAvgState) -> Result<()> {
        target.sum += source.sum;
        target.count += source.count;
        Ok(())
    }

    fn finalize(state: &RegrAvgState) -> Result<Option<f64>> {
        Ok((state.count > 0).then(|| state.sum / state.count as f64))
    }

    roastedduck_function::exportable_state!();
}

/// `regr_count(y, x) -> UINTEGER`; its state is the UBIGINT count.
struct RegrCount;

impl BinaryAggregate for RegrCount {
    type A = f64;
    type B = f64;
    type State = u64;
    type Output = u32;

    #[inline]
    fn update(state: &mut u64, _: f64, _: f64) -> Result<()> {
        *state += 1;
        Ok(())
    }

    // 2.0.1 `RegrCountFunction::Combine`.
    fn combine(source: &u64, target: &mut u64) -> Result<()> {
        *target = combined_count(*target, *source)?;
        Ok(())
    }

    // 2.0.1 `RegrCountFunction::Finalize`.
    fn finalize(state: &u64) -> Result<Option<u32>> {
        u32::try_from(*state).map(Some).map_err(|_| {
            Error::out_of_range(format!(
                "regr_count result {state} does not fit in the result type"
            ))
        })
    }

    fn state_type(_: &StateTypeInput<'_>) -> Option<LogicalType> {
        Some(LogicalType::UBIGINT)
    }

    fn export_states(states: &StateExport<'_, u64>, result: &mut Vector) -> Result<()> {
        states.write(result, |state| *state);
        Ok(())
    }

    fn import_states(states: &mut StateImport<'_, u64>, values: &Vector) -> Result<()> {
        states.read(values, |state, value| *state = value);
        Ok(())
    }
}

/// The state of `regr_slope` (DuckDB's `RegrSlopeState`).
#[derive(Clone, Copy, Debug, Default)]
struct SlopeState {
    cov_pop: CovarState,
    var_pop: StddevState,
}

impl SlopeState {
    fn add(&mut self, y: f64, x: f64) {
        self.cov_pop.add(y, x);
        self.var_pop.add(x);
    }

    fn merge(&mut self, source: &Self) -> Result<()> {
        self.cov_pop.merge(&source.cov_pop)?;
        self.var_pop.merge(&source.var_pop)
    }

    /// 2.0.1's `RegrSlopeOperation::Finalize`.
    fn slope(&self) -> Option<f64> {
        if self.cov_pop.count == 0 || self.var_pop.count == 0 {
            return None;
        }
        let cov = self.cov_pop.co_moment / self.cov_pop.count as f64;
        let var_pop = self.var_pop.var_pop();
        Some(if var_pop == 0.0 { f64::NAN } else { cov / var_pop })
    }
}

/// 2.0.1 `RegrSlopeState::STATE_TYPE = StructStateType<CovarState, StddevState>`
/// (`cov_pop`, `var_pop`).
impl ExportableState for SlopeState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("cov_pop".into(), nested_type::<CovarState>()),
            ("var_pop".into(), nested_type::<StddevState>()),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        CovarState::export(&states.field(|state| &state.cov_pop), &mut fields[0])?;
        StddevState::export(&states.field(|state| &state.var_pop), &mut fields[1])?;
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        CovarState::import(
            &mut states.field(&fields[0], |state| &mut state.cov_pop),
            &fields[0],
        )?;
        StddevState::import(
            &mut states.field(&fields[1], |state| &mut state.var_pop),
            &fields[1],
        )?;
        Ok(())
    }
}

struct RegrSlope;

impl BinaryAggregate for RegrSlope {
    type A = f64;
    type B = f64;
    type State = SlopeState;
    type Output = f64;

    fn update(state: &mut SlopeState, y: f64, x: f64) -> Result<()> {
        state.add(y, x);
        Ok(())
    }

    fn combine(source: &SlopeState, target: &mut SlopeState) -> Result<()> {
        target.merge(source)
    }

    fn finalize(state: &SlopeState) -> Result<Option<f64>> {
        Ok(state.slope())
    }

    roastedduck_function::exportable_state!();
}

/// The state of `regr_intercept`.
#[derive(Clone, Copy, Debug, Default)]
struct InterceptState {
    count: u64,
    sum_x: f64,
    sum_y: f64,
    slope: SlopeState,
}

/// 2.0.1 `RegrInterceptState::STATE_TYPE = StructStateType<uint64_t, double, double,
/// RegrSlopeState>` (`count`, `sum_x`, `sum_y`, `slope`).
impl ExportableState for InterceptState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("count".into(), LogicalType::UBIGINT),
            ("sum_x".into(), LogicalType::DOUBLE),
            ("sum_y".into(), LogicalType::DOUBLE),
            ("slope".into(), nested_type::<SlopeState>()),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.count);
        states.write(&mut fields[1], |state| state.sum_x);
        states.write(&mut fields[2], |state| state.sum_y);
        SlopeState::export(&states.field(|state| &state.slope), &mut fields[3])?;
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.count = value);
        states.read(&fields[1], |state, value| state.sum_x = value);
        states.read(&fields[2], |state, value| state.sum_y = value);
        SlopeState::import(
            &mut states.field(&fields[3], |state| &mut state.slope),
            &fields[3],
        )?;
        Ok(())
    }
}

struct RegrIntercept;

impl BinaryAggregate for RegrIntercept {
    type A = f64;
    type B = f64;
    type State = InterceptState;
    type Output = f64;

    fn update(state: &mut InterceptState, y: f64, x: f64) -> Result<()> {
        state.count += 1;
        state.sum_x += x;
        state.sum_y += y;
        state.slope.add(y, x);
        Ok(())
    }

    fn combine(source: &InterceptState, target: &mut InterceptState) -> Result<()> {
        target.count = target.count.wrapping_add(source.count);
        target.sum_x += source.sum_x;
        target.sum_y += source.sum_y;
        target.slope.merge(&source.slope)
    }

    fn finalize(state: &InterceptState) -> Result<Option<f64>> {
        if state.count == 0 {
            return Ok(None);
        }
        let Some(slope) = state.slope.slope() else {
            return Ok(None);
        };
        if slope.is_nan() {
            return Ok(None);
        }
        let x_avg = state.sum_x / state.count as f64;
        let y_avg = state.sum_y / state.count as f64;
        Ok(Some((-slope).contracted_mul_add(x_avg, y_avg)))
    }

    roastedduck_function::exportable_state!();
}

/// The state of `regr_r2`.
#[derive(Clone, Copy, Debug, Default)]
struct R2State {
    corr: CorrState,
    var_pop_x: StddevState,
    var_pop_y: StddevState,
}

/// 2.0.1 `RegrR2State::STATE_TYPE = StructStateType<CorrState, StddevState, StddevState>`
/// (`corr`, `var_pop_x`, `var_pop_y`).
impl ExportableState for R2State {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("corr".into(), nested_type::<CorrState>()),
            ("var_pop_x".into(), nested_type::<StddevState>()),
            ("var_pop_y".into(), nested_type::<StddevState>()),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        CorrState::export(&states.field(|state| &state.corr), &mut fields[0])?;
        StddevState::export(&states.field(|state| &state.var_pop_x), &mut fields[1])?;
        StddevState::export(&states.field(|state| &state.var_pop_y), &mut fields[2])?;
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        CorrState::import(&mut states.field(&fields[0], |state| &mut state.corr), &fields[0])?;
        StddevState::import(
            &mut states.field(&fields[1], |state| &mut state.var_pop_x),
            &fields[1],
        )?;
        StddevState::import(
            &mut states.field(&fields[2], |state| &mut state.var_pop_y),
            &fields[2],
        )?;
        Ok(())
    }
}

struct RegrR2;

impl BinaryAggregate for RegrR2 {
    type A = f64;
    type B = f64;
    type State = R2State;
    type Output = f64;

    fn update(state: &mut R2State, y: f64, x: f64) -> Result<()> {
        state.corr.add(y, x);
        state.var_pop_x.add(x);
        state.var_pop_y.add(y);
        Ok(())
    }

    fn combine(source: &R2State, target: &mut R2State) -> Result<()> {
        target.corr.merge(&source.corr)?;
        target.var_pop_x.merge(&source.var_pop_x)?;
        target.var_pop_y.merge(&source.var_pop_y)
    }

    // 2.0.1's `RegrR2Operation::Finalize` (without the 1.5 range checks).
    fn finalize(state: &R2State) -> Result<Option<f64>> {
        if state.var_pop_x.var_pop() == 0.0 {
            return Ok(None);
        }
        if state.var_pop_y.var_pop() == 0.0 {
            return Ok(Some(1.0));
        }
        // DuckDB squares whatever the correlation produced, NULL included.
        Ok(state.corr.corr()?.map(|corr| corr.powf(2.0)))
    }

    roastedduck_function::exportable_state!();
}

/// The state of `regr_sxx`/`regr_syy`.
#[derive(Clone, Copy, Debug, Default)]
struct SState {
    count: u64,
    var_pop: StddevState,
}

/// 2.0.1 `RegrSState::STATE_TYPE = StructStateType<uint64_t, StddevState>` (`count`,
/// `var_pop`).
impl ExportableState for SState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("count".into(), LogicalType::UBIGINT),
            ("var_pop".into(), nested_type::<StddevState>()),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.count);
        StddevState::export(&states.field(|state| &state.var_pop), &mut fields[1])?;
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.count = value);
        StddevState::import(
            &mut states.field(&fields[1], |state| &mut state.var_pop),
            &fields[1],
        )?;
        Ok(())
    }
}

/// `regr_sxx` (`Y = false`) and `regr_syy` (`Y = true`).
struct RegrS<const Y: bool>;

impl<const Y: bool> BinaryAggregate for RegrS<Y> {
    type A = f64;
    type B = f64;
    type State = SState;
    type Output = f64;

    fn update(state: &mut SState, y: f64, x: f64) -> Result<()> {
        state.count += 1;
        state.var_pop.add(if Y { y } else { x });
        Ok(())
    }

    fn combine(source: &SState, target: &mut SState) -> Result<()> {
        target.count = combined_count(target.count, source.count)?;
        target.var_pop.merge(&source.var_pop)
    }

    fn finalize(state: &SState) -> Result<Option<f64>> {
        if state.var_pop.count == 0 {
            return Ok(None);
        }
        Ok(Some(state.count as f64 * state.var_pop.var_pop()))
    }

    roastedduck_function::exportable_state!();
}

/// The state of `regr_sxy`.
#[derive(Clone, Copy, Debug, Default)]
struct SxyState {
    count: u64,
    cov_pop: CovarState,
}

/// 2.0.1 `RegrSxyState::STATE_TYPE = StructStateType<uint64_t, CovarState>` (`count`,
/// `cov_pop`).
impl ExportableState for SxyState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("count".into(), LogicalType::UBIGINT),
            ("cov_pop".into(), nested_type::<CovarState>()),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.count);
        CovarState::export(&states.field(|state| &state.cov_pop), &mut fields[1])?;
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.count = value);
        CovarState::import(
            &mut states.field(&fields[1], |state| &mut state.cov_pop),
            &fields[1],
        )?;
        Ok(())
    }
}

struct RegrSxy;

impl BinaryAggregate for RegrSxy {
    type A = f64;
    type B = f64;
    type State = SxyState;
    type Output = f64;

    fn update(state: &mut SxyState, y: f64, x: f64) -> Result<()> {
        state.count += 1;
        state.cov_pop.add(y, x);
        Ok(())
    }

    fn combine(source: &SxyState, target: &mut SxyState) -> Result<()> {
        target.cov_pop.merge(&source.cov_pop)?;
        target.count = combined_count(target.count, source.count)?;
        Ok(())
    }

    fn finalize(state: &SxyState) -> Result<Option<f64>> {
        Ok(state
            .cov_pop
            .covar_pop()
            .map(|cov_pop| state.count as f64 * cov_pop))
    }

    roastedduck_function::exportable_state!();
}

/// Every `regr_*` aggregate.
pub fn regression_functions() -> Vec<AggregateFunctionSet> {
    let mut count = binary_double::<RegrCount>("regr_count", LogicalType::UINTEGER);
    for function in &mut count.functions {
        function.null_handling = NullHandling::Special;
    }
    vec![
        binary_double::<RegrAvg<false>>("regr_avgx", LogicalType::DOUBLE),
        binary_double::<RegrAvg<true>>("regr_avgy", LogicalType::DOUBLE),
        count,
        binary_double::<RegrIntercept>("regr_intercept", LogicalType::DOUBLE),
        binary_double::<RegrR2>("regr_r2", LogicalType::DOUBLE),
        binary_double::<RegrSlope>("regr_slope", LogicalType::DOUBLE),
        binary_double::<RegrS<false>>("regr_sxx", LogicalType::DOUBLE),
        binary_double::<RegrSxy>("regr_sxy", LogicalType::DOUBLE),
        binary_double::<RegrS<true>>("regr_syy", LogicalType::DOUBLE),
    ]
}
