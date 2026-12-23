//! `approx_count_distinct` and DuckDB's `HyperLogLogP` sketches (`approx_count.cpp`,
//! `common/types/hyperloglog.hpp`), bit-exact: `2^P` registers indexed by the low `P` bits
//! of DuckDB's hash, estimated with Ertl's improved estimator. 2.0.1's aggregate uses
//! precision 10; distinct statistics keep precision 6.

use roastedduck_common::{ContractedMulAdd, Error, Result};
use roastedduck_function::aggregate::state_export::struct_fields_mut;
use roastedduck_function::aggregate::{
    Aggregate, AggregateInput, StateExport, StateImport, StateLayout, StateTypeInput, States, Typed,
};
use roastedduck_function::{AggregateFunction, AggregateFunctionSet, NullHandling};
use roastedduck_row::hash::hash_vector;
use roastedduck_types::{LogicalType, Vector};

use crate::aggregate::nested::list::{append_list, list_parts};

/// DuckDB 2.0.1's `HyperLogLogP<P>`: `M = 2^P` one-byte registers (`M` is passed along
/// because array lengths cannot be computed from a const parameter yet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HyperLogLogP<const P: u32, const M: usize> {
    registers: [u8; M],
}

/// DuckDB's `HyperLogLog` (`HyperLogLogP<6>`, the format `HLL_V2` of distinct statistics).
pub type HyperLogLog = HyperLogLogP<6, 64>;

/// The sketch of 2.0.1's `approx_count_distinct` (`ApproxCountDistinctHLL`).
pub type ApproxCountDistinctHll = HyperLogLogP<10, 1024>;

impl<const P: u32, const M: usize> Default for HyperLogLogP<P, M> {
    fn default() -> Self {
        Self { registers: [0; M] }
    }
}

impl<const P: u32, const M: usize> HyperLogLogP<P, M> {
    const Q: u32 = 64 - P;
    const ALPHA: f64 = 0.721_347_520_444_481_7;
    /// The precision (`PRECISION`).
    pub const PRECISION: u32 = P;

    /// Register `index` (`GetRegister`).
    pub fn register(&self, index: usize) -> u8 {
        self.registers[index]
    }

    /// Sets register `index` (`SetRegister`).
    pub fn set_register(&mut self, index: usize, value: u8) {
        self.registers[index] = value;
    }

    /// Adds an element by its hash (`InsertElement`).
    #[inline]
    pub fn insert_hash(&mut self, hash: u64) {
        let index = (hash & ((1 << P) - 1)) as usize;
        let rest = (hash >> P) | (1u64 << Self::Q);
        let zeros = (rest.trailing_zeros() + 1) as u8;
        self.registers[index] = self.registers[index].max(zeros);
    }

    /// Merges another sketch into this one (`Merge`).
    pub fn merge(&mut self, other: &Self) {
        for (register, &other) in self.registers.iter_mut().zip(&other.registers) {
            *register = (*register).max(other);
        }
    }

    /// The raw registers (the `HLL_V2` serialization payload).
    pub fn registers(&self) -> &[u8] {
        &self.registers
    }

    /// The estimated number of distinct elements (`Count`).
    pub fn count(&self) -> u64 {
        let mut counts = [0u32; 66];
        for &register in &self.registers {
            counts[usize::from(register)] += 1;
        }
        Self::estimate_cardinality(&counts) as u64
    }

    fn estimate_cardinality(counts: &[u32]) -> i64 {
        let m = M as f64;
        let q = Self::Q as usize;
        let mut z = m * tau((m - f64::from(counts[q])) / m);
        for k in (1..=q).rev() {
            z += f64::from(counts[k]);
            z *= 0.5;
        }
        z = m.contracted_mul_add(sigma(f64::from(counts[0]) / m), z);
        (Self::ALPHA * m * m / z).round() as i64
    }
}

/// DuckDB's `HLLSigma`.
#[allow(clippy::float_cmp, reason = "iterates to an exact fixed point like DuckDB")]
fn sigma(mut x: f64) -> f64 {
    if x == 1.0 {
        return f64::INFINITY;
    }
    let mut y = 1.0;
    let mut z = x;
    loop {
        x *= x;
        let previous = z;
        z = x.contracted_mul_add(y, z);
        y += y;
        if previous == z {
            return z;
        }
    }
}

/// DuckDB's `HLLTau`.
#[allow(clippy::float_cmp, reason = "iterates to an exact fixed point like DuckDB")]
fn tau(mut x: f64) -> f64 {
    if x == 0.0 || x == 1.0 {
        return 0.0;
    }
    let mut y = 1.0;
    let mut z = 1.0 - x;
    loop {
        x = x.sqrt();
        let previous = z;
        y *= 0.5;
        z = (-(1.0 - x).powf(2.0)).contracted_mul_add(y, z);
        if previous == z {
            return z / 3.0;
        }
    }
}

/// `approx_count_distinct(ANY) -> BIGINT`.
struct ApproxCountDistinct;

impl Aggregate for ApproxCountDistinct {
    type State = ApproxCountDistinctHll;

    fn initialize(&self) -> ApproxCountDistinctHll {
        ApproxCountDistinctHll::default()
    }

    fn update(
        &self,
        inputs: &[Vector],
        _: AggregateInput<'_>,
        states: &mut States<'_, ApproxCountDistinctHll>,
        count: usize,
    ) -> Result<()> {
        let input = &inputs[0];
        let mut hashes = Vector::flat(LogicalType::UBIGINT, 0);
        hash_vector(input, count, &mut hashes)?;
        let hashes = hashes.unified::<u64>();
        if let Some(state) = states.as_single()
            && input.is_constant()
        {
            if !input.is_null(0) {
                state.insert_hash(hashes.values[0]);
            }
            return Ok(());
        }
        for row in 0..count {
            if !input.is_null(row) {
                states.get(row).insert_hash(hashes.values[hashes.slot(row)]);
            }
        }
        Ok(())
    }

    fn combine(
        &self,
        source: &ApproxCountDistinctHll,
        target: &mut ApproxCountDistinctHll,
        _: AggregateInput<'_>,
    ) -> Result<()> {
        target.merge(source);
        Ok(())
    }

    fn finalize(
        &self,
        state: &mut ApproxCountDistinctHll,
        _: AggregateInput<'_>,
        result: &mut Vector,
        row: usize,
    ) -> Result<()> {
        result.values_mut::<i64>()[row] = state.count() as i64;
        Ok(())
    }

    // 2.0.1 `ApproxCountDistinctGetStateType`: the sketch itself,
    // `STRUCT(precision UTINYINT, registers UTINYINT[])`; an empty sketch is exported as is.
    fn state_type(&self, _: &StateTypeInput<'_>) -> Option<StateLayout> {
        Some(StateLayout::new(LogicalType::struct_type(vec![
            ("precision".into(), LogicalType::UTINYINT),
            ("registers".into(), LogicalType::list(LogicalType::UTINYINT)),
        ])))
    }

    fn export_states(
        &self,
        states: &StateExport<'_, Self::State>,
        _: AggregateInput<'_>,
        result: &mut Vector,
    ) -> Result<()> {
        let fields = struct_fields_mut(result)?;
        states.write(&mut fields[0], |_| ApproxCountDistinctHll::PRECISION as u8);
        for (row, state) in states.iter() {
            let registers = state.registers();
            append_list(
                &mut fields[1],
                row,
                |child, offset| {
                    child.values_mut::<u8>()[offset..offset + registers.len()].copy_from_slice(registers);
                    Ok(())
                },
                registers.len(),
            )?;
        }
        Ok(())
    }

    // `ApproxCountDistinctImportState`.
    fn import_states(
        &self,
        states: &mut StateImport<'_, Self::State>,
        _: AggregateInput<'_>,
        values: &Vector,
    ) -> Result<()> {
        let invalid = |message: String| {
            Error::invalid_input(format!("Invalid approx_count_distinct state - {message}"))
        };
        let fields = states.fields(values)?;
        let precisions = fields[0].unified::<u8>();
        let (entries, elements, _) = list_parts(&fields[1])?;
        let elements = elements.unified::<u8>();
        let limit = 64 - ApproxCountDistinctHll::PRECISION + 1;
        for (row, state) in states.iter_mut() {
            let (Some(precision), Some(entry)) = (precisions.get(row), entries.get(row)) else {
                return Err(invalid("the state fields cannot be NULL".to_owned()));
            };
            if u32::from(precision) != ApproxCountDistinctHll::PRECISION {
                return Err(invalid(format!(
                    "expected precision {}, got {precision}",
                    ApproxCountDistinctHll::PRECISION
                )));
            }
            let registers = entry.range();
            if registers.len() != state.registers().len() {
                return Err(invalid(format!(
                    "expected {} registers, got {}",
                    state.registers().len(),
                    registers.len()
                )));
            }
            for (index, element) in registers.enumerate() {
                let Some(register) = elements.get(element) else {
                    return Err(invalid("the registers cannot be NULL".to_owned()));
                };
                // A register holds the position of the first set bit of a hash, at most Q + 1.
                if u32::from(register) > limit {
                    return Err(invalid(format!("register value {register} exceeds {limit}")));
                }
                state.set_register(index, register);
            }
        }
        Ok(())
    }
}

/// `approx_count_distinct(ANY) -> BIGINT`.
pub fn approx_count_distinct_functions() -> AggregateFunctionSet {
    AggregateFunctionSet::single(
        "approx_count_distinct",
        AggregateFunction::new(
            "approx_count_distinct",
            vec![LogicalType::ANY],
            LogicalType::BIGINT,
            Typed(ApproxCountDistinct),
        )
        .with_null_handling(NullHandling::Special),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_sketch_counts_zero() {
        assert_eq!(HyperLogLog::default().count(), 0);
        let mut sketch = HyperLogLog::default();
        sketch.insert_hash(roastedduck_row::hash::murmur_hash64(42));
        assert_eq!(sketch.count(), 1);
    }
}
