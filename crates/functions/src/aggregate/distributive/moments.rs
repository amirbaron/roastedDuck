//! `skewness`, `kurtosis` and `kurtosis_pop` (DuckDB 2.0.1's `skew.cpp` and `kurtosis.cpp`):
//! online central moments (Terriberry / Pébay), the higher-moment extension of Welford's
//! method: M2..M4 are exactly zero for constant input instead of the rounding noise of the
//! 1.5 power sums. The order of floating point operations follows the C++ source, with the
//! multiply-adds that its compilers contract.

use roastedduck_common::{ContractedMulAdd, Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    ExportableState, StateExport, StateImport, StateTypeInput, Unary, UnaryAggregate,
};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet};
use roastedduck_types::{LogicalType, Vector};

use crate::aggregate::algebraic::stddev::combined_count;

/// Count, mean and the central moments M2, M3 (and M4 for kurtosis) (DuckDB's
/// `SkewState` / `KurtosisState`); `FOURTH` selects the kurtosis state.
#[derive(Clone, Copy, Debug, Default)]
struct Moments<const FOURTH: bool> {
    n: u64,
    mean: f64,
    m2: f64,
    m3: f64,
    m4: f64,
}

impl<const FOURTH: bool> Moments<FOURTH> {
    /// `Operation`: adds one value.
    #[inline]
    fn add(&mut self, input: f64) {
        let n1 = self.n as f64;
        self.n += 1;
        let n = self.n as f64;
        let delta = input - self.mean;
        let delta_n = delta / n;
        let term1 = delta * delta_n * n1;
        self.mean += delta_n;
        if FOURTH {
            let delta_n2 = delta_n * delta_n;
            let weight = n.contracted_mul_add(n, -(3.0 * n)) + 3.0;
            let sum = (term1 * delta_n2).contracted_mul_add(weight, 6.0 * delta_n2 * self.m2);
            self.m4 += (-(4.0 * delta_n)).contracted_mul_add(self.m3, sum);
        }
        self.m3 += (term1 * delta_n).contracted_mul_add(n - 2.0, -(3.0 * delta_n * self.m2));
        self.m2 += term1;
    }

    /// `Combine`; the kurtosis state refuses counts that overflow.
    fn merge(&mut self, source: &Self) -> Result<()> {
        if source.n == 0 {
            return Ok(());
        }
        if self.n == 0 {
            *self = *source;
            return Ok(());
        }
        let count = if FOURTH {
            combined_count(self.n, source.n)?
        } else {
            self.n.wrapping_add(source.n)
        };
        let na = self.n as f64;
        let nb = source.n as f64;
        let n = count as f64;
        let delta = source.mean - self.mean;
        let delta_n = delta / n;
        if FOURTH {
            let delta_n2 = delta_n * delta_n;
            let weight = nb.contracted_mul_add(nb, na.contracted_mul_add(na, -(na * nb)));
            let second = (na * na).contracted_mul_add(source.m2, nb * nb * self.m2);
            let third = na.contracted_mul_add(source.m3, -(nb * self.m3));
            let mut m4 = (delta * delta_n * delta_n2 * na * nb).contracted_mul_add(weight, source.m4);
            m4 = (6.0 * delta_n2).contracted_mul_add(second, m4);
            self.m4 += (4.0 * delta_n).contracted_mul_add(third, m4);
        }
        let cube = if FOURTH {
            delta * (delta_n * delta_n)
        } else {
            delta * delta_n * delta_n
        };
        let second = na.contracted_mul_add(source.m2, -(nb * self.m2));
        let m3 = (cube * na * nb).contracted_mul_add(na - nb, source.m3);
        self.m3 += (3.0 * delta_n).contracted_mul_add(second, m3);
        self.m2 += (delta * delta_n * na).contracted_mul_add(nb, source.m2);
        self.mean = delta_n.contracted_mul_add(nb, self.mean);
        self.n = count;
        Ok(())
    }

    /// `ConstantOperation`: a block of `count` identical values has mean `input` and zero
    /// central moments.
    fn add_repeated(&mut self, input: f64, count: usize) -> Result<()> {
        let constant = Self {
            n: count as u64,
            mean: input,
            ..Self::default()
        };
        self.merge(&constant)
    }
}

/// 2.0.1 `SkewState::STATE_TYPE = StructStateType<idx_t, double, double, double>` (`n`,
/// `mean`, `m2`, `m3`) and `KurtosisState` (with `m4`).
impl<const FOURTH: bool> ExportableState for Moments<FOURTH> {
    fn state_type(_: &StateTypeInput<'_>) -> LogicalType {
        let mut children = vec![
            ("n".into(), LogicalType::UBIGINT),
            ("mean".into(), LogicalType::DOUBLE),
            ("m2".into(), LogicalType::DOUBLE),
            ("m3".into(), LogicalType::DOUBLE),
        ];
        if FOURTH {
            children.push(("m4".into(), LogicalType::DOUBLE));
        }
        LogicalType::struct_type(children)
    }

    fn export(states: &StateExport<'_, Self>, result: &mut Vector) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |state| state.n);
        states.write(&mut fields[1], |state| state.mean);
        states.write(&mut fields[2], |state| state.m2);
        states.write(&mut fields[3], |state| state.m3);
        if FOURTH {
            states.write(&mut fields[4], |state| state.m4);
        }
        Ok(())
    }

    fn import(states: &mut StateImport<'_, Self>, values: &Vector) -> Result<()> {
        let fields = states.fields(values)?;
        states.read(&fields[0], |state, value| state.n = value);
        states.read(&fields[1], |state, value| state.mean = value);
        states.read(&fields[2], |state, value| state.m2 = value);
        states.read(&fields[3], |state, value| state.m3 = value);
        if FOURTH {
            states.read(&fields[4], |state, value| state.m4 = value);
        }
        Ok(())
    }
}

/// `skewness(DOUBLE)` (DuckDB's `SkewnessOperation`).
struct Skewness;

impl UnaryAggregate for Skewness {
    type Input = f64;
    type State = Moments<false>;
    type Output = f64;

    #[inline]
    fn update(state: &mut Moments<false>, value: f64) -> Result<()> {
        state.add(value);
        Ok(())
    }

    fn update_repeated(state: &mut Moments<false>, value: f64, count: usize) -> Result<()> {
        state.add_repeated(value, count)
    }

    fn combine(source: &Moments<false>, target: &mut Moments<false>) -> Result<()> {
        target.merge(source)
    }

    fn finalize(state: &Moments<false>) -> Result<Option<f64>> {
        if state.n <= 2 {
            return Ok(None);
        }
        // Skewness is undefined for zero variance (M2 is exactly 0 for constant input).
        if state.m2 <= 0.0 {
            return Ok(None);
        }
        let n = state.n as f64;
        // g1 = sqrt(n) * M3 / M2^1.5, with the bias correction sqrt(n (n - 1)) / (n - 2).
        let g1 = n.sqrt() * (state.m3 / state.m2) / state.m2.sqrt();
        let result = (n * (n - 1.0)).sqrt() / (n - 2.0) * g1;
        if !result.is_finite() {
            return Err(Error::out_of_range("SKEW is out of range!"));
        }
        Ok(Some(result))
    }

    roastedduck_function::exportable_state!();
}

/// `kurtosis` (bias corrected) and `kurtosis_pop` (DuckDB's `KurtosisOperation`).
struct Kurtosis<const BIAS_CORRECTION: bool>;

impl<const BIAS_CORRECTION: bool> UnaryAggregate for Kurtosis<BIAS_CORRECTION> {
    type Input = f64;
    type State = Moments<true>;
    type Output = f64;

    #[inline]
    fn update(state: &mut Moments<true>, value: f64) -> Result<()> {
        state.add(value);
        Ok(())
    }

    fn update_repeated(state: &mut Moments<true>, value: f64, count: usize) -> Result<()> {
        state.add_repeated(value, count)
    }

    fn combine(source: &Moments<true>, target: &mut Moments<true>) -> Result<()> {
        target.merge(source)
    }

    fn finalize(state: &Moments<true>) -> Result<Option<f64>> {
        if state.n <= 1 || (BIAS_CORRECTION && state.n <= 3) {
            return Ok(None);
        }
        // Kurtosis is undefined for zero variance (M2 is exactly 0 for constant input).
        if state.m2 <= 0.0 {
            return Ok(None);
        }
        let n = state.n as f64;
        // m4 / m2^2 with the population moments m4 = M4 / n and m2 = M2 / n.
        let m4_over_m2_sqr = n * (state.m4 / state.m2) / state.m2;
        let result = if BIAS_CORRECTION {
            // Clang contracts `(n + 1) * m4_over_m2_sqr - 3 * (n - 1)` into an FMA.
            (n - 1.0) * (n + 1.0).contracted_mul_add(m4_over_m2_sqr, -(3.0 * (n - 1.0)))
                / ((n - 2.0) * (n - 3.0))
        } else {
            m4_over_m2_sqr - 3.0
        };
        if !result.is_finite() {
            return Err(Error::out_of_range("Kurtosis is out of range!"));
        }
        Ok(Some(result))
    }

    roastedduck_function::exportable_state!();
}

fn double_aggregate<A: UnaryAggregate<Input = f64, Output = f64>>(name: &str) -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        name,
        AggregateFunction::new(
            name,
            vec![LogicalType::DOUBLE],
            LogicalType::DOUBLE,
            Unary::<A>::default(),
        ),
    )
}

/// `skewness(DOUBLE) -> DOUBLE`.
pub fn skewness_functions() -> AggregateFunctionSet {
    double_aggregate::<Skewness>("skewness")
}

/// `kurtosis(DOUBLE) -> DOUBLE`.
pub fn kurtosis_functions() -> AggregateFunctionSet {
    double_aggregate::<Kurtosis<true>>("kurtosis").fallible()
}

/// `kurtosis_pop(DOUBLE) -> DOUBLE`.
pub fn kurtosis_pop_functions() -> AggregateFunctionSet {
    double_aggregate::<Kurtosis<false>>("kurtosis_pop").fallible()
}
