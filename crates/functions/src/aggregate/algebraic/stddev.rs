//! Variance, standard deviation, covariance and correlation (DuckDB's `stddev.hpp`,
//! `covar.hpp`, `corr.hpp` and their `.cpp` registrations): Welford-style running moments
//! with the parallel merge formulas of DuckDB, operation for operation (including the fused
//! multiply-adds the reference build's compiler forms from `a * b + c` expressions).

use roastedduck_common::{ContractedMulAdd, Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    Binary, BinaryAggregate, ExportableState, StateExport, StateImport, StateTypeInput, Unary, UnaryAggregate,
};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet};
use roastedduck_types::{LogicalType, Vector};

/// Count, mean and sum of squared deviations (DuckDB's `StddevState`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct StddevState {
    pub(crate) count: u64,
    pub(crate) mean: f64,
    pub(crate) dsquared: f64,
}

impl StddevState {
    /// DuckDB's `STDDevBaseOperation::Execute`.
    #[inline]
    pub(crate) fn add(&mut self, input: f64) {
        self.count += 1;
        let mean_differential = (input - self.mean) / self.count as f64;
        let new_mean = self.mean + mean_differential;
        let dsquared_increment = (input - new_mean) * (input - self.mean);
        self.dsquared += dsquared_increment;
        self.mean = new_mean;
    }

    /// DuckDB 2.0.1's `STDDevBaseOperation::Combine`, which refuses counts that overflow.
    pub(crate) fn merge(&mut self, source: &Self) -> Result<()> {
        if self.count == 0 {
            *self = *source;
        } else if source.count > 0 {
            let count = combined_count(self.count, source.count)?;
            let target_count = self.count as f64;
            let source_count = source.count as f64;
            let total_count = count as f64;
            let delta = source.mean - self.mean;
            let mean = (source_count / total_count).contracted_mul_add(delta, self.mean);
            self.dsquared =
                source.dsquared + self.dsquared + delta * delta * source_count * target_count / total_count;
            self.mean = mean;
            self.count = count;
        }
        Ok(())
    }

    /// The population variance, or 0 for a single value (`VarPopOperation`).
    pub(crate) fn var_pop(&self) -> f64 {
        if self.count > 1 {
            self.dsquared / self.count as f64
        } else {
            0.0
        }
    }
}

/// `TryAddOperator` on two state counts: `Overflow in aggregate state combine` (DuckDB
/// 2.0.1's combines of counted states).
pub(crate) fn combined_count(target: u64, source: u64) -> Result<u64> {
    target
        .checked_add(source)
        .ok_or_else(|| Error::out_of_range("Overflow in aggregate state combine"))
}

/// 2.0.1 `StddevState::STATE_TYPE = StructStateType<uint64_t, double, double>` with the
/// fields `count`, `mean` and `dsquared`.
impl ExportableState for StddevState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("count".into(), LogicalType::UBIGINT),
            ("mean".into(), LogicalType::DOUBLE),
            ("dsquared".into(), LogicalType::DOUBLE),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.count);
        states.write(&mut fields[1], |state| state.mean);
        states.write(&mut fields[2], |state| state.dsquared);
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.count = value);
        states.read(&fields[1], |state, value| state.mean = value);
        states.read(&fields[2], |state, value| state.dsquared = value);
        Ok(())
    }
}

/// The type of a nested state field (`FieldToLogicalType` of a struct state).
pub(crate) fn nested_type<S: ExportableState>() -> LogicalType {
    S::state_type(&StateTypeInput {
        return_type: &LogicalType::DOUBLE,
        arguments: &[],
        bind_data: None,
    })
}

/// Which statistic a [`Moment`] aggregate finalizes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Statistic {
    VarSamp,
    VarPop,
    StddevSamp,
    StddevPop,
    StandardError,
}

impl Statistic {
    const fn from_tag(tag: u8) -> Self {
        match tag {
            0 => Self::VarSamp,
            1 => Self::VarPop,
            2 => Self::StddevSamp,
            3 => Self::StddevPop,
            _ => Self::StandardError,
        }
    }
}

/// A unary aggregate over [`StddevState`]; `TAG` selects the [`Statistic`].
struct Moment<const TAG: u8>;

impl<const TAG: u8> UnaryAggregate for Moment<TAG> {
    type Input = f64;
    type State = StddevState;
    type Output = f64;

    #[inline]
    fn update(state: &mut StddevState, value: f64) -> Result<()> {
        state.add(value);
        Ok(())
    }

    fn combine(source: &StddevState, target: &mut StddevState) -> Result<()> {
        target.merge(source)
    }

    // 2.0.1 returns the infinite or NaN moments (the `... is out of range!` checks are gone).
    fn finalize(state: &StddevState) -> Result<Option<f64>> {
        let count = state.count as f64;
        Ok(Some(match Statistic::from_tag(TAG) {
            Statistic::VarSamp => {
                if state.count <= 1 {
                    return Ok(None);
                }
                state.dsquared / (count - 1.0)
            }
            Statistic::VarPop => {
                if state.count == 0 {
                    return Ok(None);
                }
                state.var_pop()
            }
            Statistic::StddevSamp => {
                if state.count <= 1 {
                    return Ok(None);
                }
                (state.dsquared / (count - 1.0)).sqrt()
            }
            Statistic::StddevPop => {
                if state.count == 0 {
                    return Ok(None);
                }
                if state.count > 1 {
                    (state.dsquared / count).sqrt()
                } else {
                    0.0
                }
            }
            Statistic::StandardError => {
                if state.count == 0 {
                    return Ok(None);
                }
                (state.dsquared / count).sqrt() / count.sqrt()
            }
        }))
    }

    roastedduck_function::exportable_state!();
}

fn moment<const TAG: u8>(name: &str) -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        name,
        AggregateFunction::new(
            name,
            vec![LogicalType::DOUBLE],
            LogicalType::DOUBLE,
            Unary::<Moment<TAG>>::default(),
        ),
    )
}

/// `var_samp` (alias `variance`).
pub fn var_samp_functions() -> AggregateFunctionSet {
    moment::<0>("var_samp")
}

/// `var_pop`.
pub fn var_pop_functions() -> AggregateFunctionSet {
    moment::<1>("var_pop")
}

/// `stddev_samp` (alias `stddev`).
pub fn stddev_samp_functions() -> AggregateFunctionSet {
    moment::<2>("stddev_samp")
}

/// `stddev_pop`.
pub fn stddev_pop_functions() -> AggregateFunctionSet {
    moment::<3>("stddev_pop")
}

/// `sem` (standard error of the mean).
pub fn sem_functions() -> AggregateFunctionSet {
    moment::<4>("sem")
}

/// Running means and co-moment of `(y, x)` (DuckDB's `CovarState`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CovarState {
    pub(crate) count: u64,
    pub(crate) meanx: f64,
    pub(crate) meany: f64,
    pub(crate) co_moment: f64,
}

impl CovarState {
    /// DuckDB's `CovarOperation::Operation(state, y, x)`.
    #[inline]
    pub(crate) fn add(&mut self, y: f64, x: f64) {
        self.count += 1;
        let n = self.count as f64;
        let dx = x - self.meanx;
        let meanx = self.meanx + dx / n;
        let dy = y - self.meany;
        let meany = self.meany + dy / n;
        let co_moment = dx.contracted_mul_add(y - meany, self.co_moment);
        self.meanx = meanx;
        self.meany = meany;
        self.co_moment = co_moment;
    }

    /// DuckDB 2.0.1's `CovarOperation::Combine`, which refuses counts that overflow.
    pub(crate) fn merge(&mut self, source: &Self) -> Result<()> {
        if self.count == 0 {
            *self = *source;
        } else if source.count > 0 {
            let count = combined_count(self.count, source.count)?;
            let target_count = self.count as f64;
            let source_count = source.count as f64;
            let total_count = count as f64;
            let meanx =
                source_count.contracted_mul_add(source.meanx, target_count * self.meanx) / total_count;
            let meany =
                source_count.contracted_mul_add(source.meany, target_count * self.meany) / total_count;
            let deltax = self.meanx - source.meanx;
            let deltay = self.meany - source.meany;
            self.co_moment = source.co_moment
                + self.co_moment
                + deltax * deltay * source_count * target_count / total_count;
            self.meanx = meanx;
            self.meany = meany;
            self.count = count;
        }
        Ok(())
    }

    /// `covar_pop`, or `None` without input.
    pub(crate) fn covar_pop(&self) -> Option<f64> {
        (self.count > 0).then(|| self.co_moment / self.count as f64)
    }
}

/// `covar_pop`/`covar_samp`.
struct Covar<const SAMPLE: bool>;

impl<const SAMPLE: bool> BinaryAggregate for Covar<SAMPLE> {
    type A = f64;
    type B = f64;
    type State = CovarState;
    type Output = f64;

    #[inline]
    fn update(state: &mut CovarState, y: f64, x: f64) -> Result<()> {
        state.add(y, x);
        Ok(())
    }

    fn combine(source: &CovarState, target: &mut CovarState) -> Result<()> {
        target.merge(source)
    }

    fn finalize(state: &CovarState) -> Result<Option<f64>> {
        if SAMPLE {
            Ok((state.count >= 2).then(|| state.co_moment / (state.count - 1) as f64))
        } else {
            Ok(state.covar_pop())
        }
    }

    roastedduck_function::exportable_state!();
}

/// 2.0.1 `CovarState::STATE_TYPE = StructStateType<uint64_t, double, double, double>` with
/// the fields `count`, `meanx`, `meany` and `co_moment`.
impl ExportableState for CovarState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("count".into(), LogicalType::UBIGINT),
            ("meanx".into(), LogicalType::DOUBLE),
            ("meany".into(), LogicalType::DOUBLE),
            ("co_moment".into(), LogicalType::DOUBLE),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.count);
        states.write(&mut fields[1], |state| state.meanx);
        states.write(&mut fields[2], |state| state.meany);
        states.write(&mut fields[3], |state| state.co_moment);
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.count = value);
        states.read(&fields[1], |state, value| state.meanx = value);
        states.read(&fields[2], |state, value| state.meany = value);
        states.read(&fields[3], |state, value| state.co_moment = value);
        Ok(())
    }
}

/// 2.0.1 `CorrState::STATE_TYPE = StructStateType<CovarState, StddevState, StddevState>`
/// with the fields `cov_pop`, `dev_pop_x` and `dev_pop_y`.
impl ExportableState for CorrState {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        LogicalType::struct_type(vec![
            ("cov_pop".into(), nested_type::<CovarState>()),
            ("dev_pop_x".into(), nested_type::<StddevState>()),
            ("dev_pop_y".into(), nested_type::<StddevState>()),
        ])
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        CovarState::export(&states.field(|state| &state.cov_pop), &mut fields[0])?;
        StddevState::export(&states.field(|state| &state.dev_pop_x), &mut fields[1])?;
        StddevState::export(&states.field(|state| &state.dev_pop_y), &mut fields[2])?;
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        CovarState::import(
            &mut states.field(&fields[0], |state| &mut state.cov_pop),
            &fields[0],
        )?;
        StddevState::import(
            &mut states.field(&fields[1], |state| &mut state.dev_pop_x),
            &fields[1],
        )?;
        StddevState::import(
            &mut states.field(&fields[2], |state| &mut state.dev_pop_y),
            &fields[2],
        )?;
        Ok(())
    }
}

/// The state of `corr` (DuckDB's `CorrState`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CorrState {
    cov_pop: CovarState,
    dev_pop_x: StddevState,
    dev_pop_y: StddevState,
}

impl CorrState {
    #[inline]
    pub(crate) fn add(&mut self, y: f64, x: f64) {
        self.cov_pop.add(y, x);
        self.dev_pop_x.add(x);
        self.dev_pop_y.add(y);
    }

    pub(crate) fn merge(&mut self, source: &Self) -> Result<()> {
        self.cov_pop.merge(&source.cov_pop)?;
        self.dev_pop_x.merge(&source.dev_pop_x)?;
        self.dev_pop_y.merge(&source.dev_pop_y)
    }

    /// DuckDB 2.0.1's `CorrOperation::Finalize` (without the 1.5 range checks of the
    /// standard deviations).
    #[allow(
        clippy::unnecessary_wraps,
        reason = "the signature of the finalize operations"
    )]
    pub(crate) fn corr(&self) -> Result<Option<f64>> {
        if self.cov_pop.count == 0 || self.dev_pop_x.count == 0 || self.dev_pop_y.count == 0 {
            return Ok(None);
        }
        let cov = self.cov_pop.co_moment / self.cov_pop.count as f64;
        let std = |state: &StddevState| {
            if state.count > 1 {
                (state.dsquared / state.count as f64).sqrt()
            } else {
                0.0
            }
        };
        let std_x = std(&self.dev_pop_x);
        let std_y = std(&self.dev_pop_y);
        Ok(Some(if std_x * std_y == 0.0 {
            f64::NAN
        } else {
            cov / (std_x * std_y)
        }))
    }
}

struct Corr;

impl BinaryAggregate for Corr {
    type A = f64;
    type B = f64;
    type State = CorrState;
    type Output = f64;

    #[inline]
    fn update(state: &mut CorrState, y: f64, x: f64) -> Result<()> {
        state.add(y, x);
        Ok(())
    }

    fn combine(source: &CorrState, target: &mut CorrState) -> Result<()> {
        target.merge(source)
    }

    fn finalize(state: &CorrState) -> Result<Option<f64>> {
        state.corr()
    }

    roastedduck_function::exportable_state!();
}

pub(crate) fn binary_double<A: BinaryAggregate<A = f64, B = f64>>(
    name: &str,
    output: LogicalType,
) -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        name,
        AggregateFunction::new(
            name,
            vec![LogicalType::DOUBLE, LogicalType::DOUBLE],
            output,
            Binary::<A>::default(),
        ),
    )
}

/// `covar_pop(DOUBLE, DOUBLE)`.
pub fn covar_pop_functions() -> AggregateFunctionSet {
    binary_double::<Covar<false>>("covar_pop", LogicalType::DOUBLE)
}

/// `covar_samp(DOUBLE, DOUBLE)`.
pub fn covar_samp_functions() -> AggregateFunctionSet {
    binary_double::<Covar<true>>("covar_samp", LogicalType::DOUBLE)
}

/// `corr(DOUBLE, DOUBLE)`.
pub fn corr_functions() -> AggregateFunctionSet {
    binary_double::<Corr>("corr", LogicalType::DOUBLE)
}
