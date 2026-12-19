//! `debug_verify_vector` (DuckDB's `DebugVectorVerification`) and the operator that
//! re-encodes a plan's output for it (`PhysicalVerifyVector`,
//! `physical_verify_vector.cpp`): the same rows in other vector formats, so that the
//! operators above it must handle dictionary, constant and sequence vectors and lists
//! whose elements are not in order.

use roastedduck_common::Result;
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, SelectionVector, Value, Vector};

use crate::operator::{ErasedOperator, PhysicalOperator, PhysicalRef, set_estimated_cardinality};
use crate::{ExecutionContext, Operator, OperatorResult};

/// The modes of DuckDB's `debug_verify_vector` setting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebugVectorVerification {
    #[default]
    None,
    /// Every expression's flat result becomes a dictionary vector
    /// (`ExpressionExecutor::Verify`).
    DictionaryExpression,
    /// The plan's output columns become dictionary vectors.
    DictionaryOperator,
    /// The plan's output is emitted one row at a time, as constant vectors.
    ConstantOperator,
    /// The plan's output is emitted as runs of constant and sequence vectors.
    SequenceOperator,
    /// The lists of the plan's output keep their elements in reverse order.
    NestedShuffle,
    /// Round-trip supported expression results through VARIANT.
    VariantVector,
    /// Partially shred each VARIANT expression using its first row.
    ShreddedVector,
}

impl DebugVectorVerification {
    /// The mode named by a value of `debug_verify_vector` (case-insensitive), if
    /// roastedDuck performs it.
    pub fn from_name(name: &str) -> Option<Self> {
        [
            ("none", Self::None),
            ("dictionary_expression", Self::DictionaryExpression),
            ("dictionary_operator", Self::DictionaryOperator),
            ("constant_operator", Self::ConstantOperator),
            ("sequence_operator", Self::SequenceOperator),
            ("nested_shuffle", Self::NestedShuffle),
            ("variant_vector", Self::VariantVector),
            ("shredded_vector", Self::ShreddedVector),
        ]
        .into_iter()
        .find_map(|(candidate, mode)| candidate.eq_ignore_ascii_case(name).then_some(mode))
    }

    /// Whether the mode puts a [`PhysicalVerifyVector`] on top of the plan
    /// (`PhysicalPlanGenerator::PlanInternal`).
    pub fn verifies_operators(self) -> bool {
        matches!(
            self,
            Self::DictionaryOperator | Self::ConstantOperator | Self::SequenceOperator | Self::NestedShuffle
        )
    }
}

/// Emits its child's rows in other vector formats (DuckDB's `PhysicalVerifyVector`).
#[derive(Debug)]
pub struct PhysicalVerifyVector {
    verification: DebugVectorVerification,
    children: [PhysicalRef; 1],
}

impl PhysicalVerifyVector {
    pub fn new(child: PhysicalRef, verification: DebugVectorVerification) -> Self {
        Self {
            verification,
            children: [child],
        }
    }
}

impl PhysicalOperator for PhysicalVerifyVector {
    fn name(&self) -> &'static str {
        "VERIFY_VECTOR"
    }
    fn types(&self) -> &[LogicalType] {
        self.children[0].types()
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn preallocate_output(&self) -> bool {
        false
    }
    fn as_operator(&self) -> Option<&dyn ErasedOperator> {
        Some(self)
    }
    fn parallel_operator(&self) -> bool {
        true
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

/// The input row the next output starts at (`VerifyVectorState::const_idx`).
#[derive(Debug, Default)]
pub struct VerifyVectorState {
    row: usize,
}

impl Operator for PhysicalVerifyVector {
    type Global = ();
    type Local = VerifyVectorState;

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<()> {
        Ok(())
    }

    fn local_operator_state(&self, _: &ExecutionContext, (): &()) -> Result<VerifyVectorState> {
        Ok(VerifyVectorState::default())
    }

    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        (): &(),
        state: &mut VerifyVectorState,
    ) -> Result<OperatorResult> {
        let count = input.len();
        if count == 0 {
            output.set_columns(input.columns().to_vec(), 0);
            return Ok(OperatorResult::NeedMoreInput);
        }
        let emitted = match self.verification {
            DebugVectorVerification::DictionaryOperator => {
                emit_transformed(input, output, Vector::debug_transform_to_dictionary);
                return Ok(OperatorResult::NeedMoreInput);
            }
            DebugVectorVerification::NestedShuffle => {
                emit_transformed(input, output, Vector::debug_shuffle_nested);
                return Ok(OperatorResult::NeedMoreInput);
            }
            DebugVectorVerification::ConstantOperator => emit_constant(input, output, state.row)?,
            DebugVectorVerification::SequenceOperator => emit_sequence(input, output, state.row)?,
            DebugVectorVerification::None
            | DebugVectorVerification::DictionaryExpression
            | DebugVectorVerification::VariantVector
            | DebugVectorVerification::ShreddedVector => {
                output.set_columns(input.columns().to_vec(), count);
                return Ok(OperatorResult::NeedMoreInput);
            }
        };
        state.row += emitted;
        if state.row >= count {
            state.row = 0;
            return Ok(OperatorResult::NeedMoreInput);
        }
        Ok(OperatorResult::HaveMoreOutput)
    }
}

/// `VerifyEmitDictionaryVectors` / `VerifyEmitNestedShuffleVector`: a flat copy of every
/// column, transformed.
fn emit_transformed(input: &DataChunk, output: &mut DataChunk, transform: fn(&mut Vector, usize)) {
    let count = input.len();
    let columns = input
        .columns()
        .iter()
        .map(|column| {
            let mut column = column.flattened(count);
            transform(&mut column, count);
            column
        })
        .collect();
    output.set_columns(columns, count);
}

/// A constant vector of type `ty` holding `value`.
fn constant(ty: &LogicalType, value: &Value) -> Result<Vector> {
    let mut vector = Vector::flat(ty.clone(), 1);
    vector.set_value(0, value)?;
    vector.make_constant();
    Ok(vector)
}

/// `VerifyEmitConstantVectors`: row `row` of the input as a chunk of constant vectors.
fn emit_constant(input: &DataChunk, output: &mut DataChunk, row: usize) -> Result<usize> {
    let columns = input
        .columns()
        .iter()
        .map(|column| constant(column.logical_type(), &column.get_value(row)))
        .collect::<Result<_>>()?;
    output.set_columns(columns, 1);
    Ok(1)
}

/// `CanShareConstantValue`: whether two values can be the one value of a constant vector.
fn can_share_constant_value(left: &Value, right: &Value) -> bool {
    if left.logical_type() != right.logical_type() {
        return false;
    }
    if left.is_null() || right.is_null() {
        return left.is_null() == right.is_null();
    }
    match (left.children(), right.children()) {
        (Some(left), Some(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| can_share_constant_value(left, right))
        }
        _ => roastedduck_function::cast::values_not_distinct(left, right),
    }
}

/// The values a column contributes from `row` on: a run of one value, or a sequence.
struct ConstantOrSequence {
    values: Vec<Value>,
    is_constant: bool,
}

/// Whether `increment` fits the integer type `id` (`Hugeint::TryCast`).
fn increment_fits(id: LogicalTypeId, increment: i128) -> bool {
    match id {
        LogicalTypeId::TinyInt => i8::try_from(increment).is_ok(),
        LogicalTypeId::SmallInt => i16::try_from(increment).is_ok(),
        LogicalTypeId::Integer => i32::try_from(increment).is_ok(),
        _ => i64::try_from(increment).is_ok(),
    }
}

/// The longest run of rows from `row` on that column `column` can hold as one constant or
/// sequence vector.
fn constant_or_sequence(column: &Vector, count: usize, row: usize) -> ConstantOrSequence {
    let id = column.logical_type().id();
    let can_be_sequence = matches!(
        id,
        LogicalTypeId::TinyInt | LogicalTypeId::SmallInt | LogicalTypeId::Integer | LogicalTypeId::BigInt
    );
    let can_be_constant = id != LogicalTypeId::Interval;
    let mut info = ConstantOrSequence {
        values: Vec::new(),
        is_constant: true,
    };
    for k in row..count {
        let value = column.get_value(k);
        if info.values.is_empty() {
            info.values.push(value);
        } else if info.is_constant {
            if can_be_constant && can_share_constant_value(&value, &info.values[0]) {
                info.values.push(value);
                continue;
            }
            // Not the same value: a sequence starts with two different values.
            if !can_be_sequence || info.values.len() > 1 || value.is_null() || info.values[0].is_null() {
                break;
            }
            let (Some(next), Some(first)) = (value.as_i128(), info.values[0].as_i128()) else {
                break;
            };
            if !increment_fits(id, next - first) {
                break;
            }
            info.values.push(value);
            info.is_constant = false;
        } else {
            let (Some(next), Some(start), Some(second), Some(last)) = (
                value.as_i128(),
                info.values[0].as_i128(),
                info.values[1].as_i128(),
                info.values.last().and_then(Value::as_i128),
            ) else {
                break;
            };
            // The increment fit the column's type when the sequence started.
            if next != last + (second - start) {
                break;
            }
            info.values.push(value);
        }
    }
    info
}

/// `VerifyEmitSequenceVector`: from row `row` on, the longest run of rows that a column can
/// hold as a constant or sequence vector; the other columns are dictionary vectors.
fn emit_sequence(input: &DataChunk, output: &mut DataChunk, row: usize) -> Result<usize> {
    let count = input.len();
    let input_columns: Vec<Vector> = input.columns().iter().map(|column| column.flattened(count)).collect();
    let infos: Vec<ConstantOrSequence> = input_columns
        .iter()
        .map(|column| constant_or_sequence(column, count, row))
        .collect();
    let length = infos.iter().map(|info| info.values.len()).max().unwrap_or(1).max(1);
    let columns = input_columns
        .iter()
        .zip(&infos)
        .map(|(column, info)| {
            if info.values.len() != length {
                let sel: Vec<u32> = (row..row + length).map(|row| row as u32).collect();
                Ok(column.slice(&SelectionVector::new(sel)))
            } else if info.is_constant {
                constant(column.logical_type(), &info.values[0])
            } else {
                let start = info.values[0].as_i128().unwrap_or_default() as i64;
                let second = info.values[1].as_i128().unwrap_or_default() as i64;
                Ok(Vector::sequence(
                    column.logical_type().clone(),
                    start,
                    second.wrapping_sub(start),
                ))
            }
        })
        .collect::<Result<_>>()?;
    output.set_columns(columns, length);
    Ok(length)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn integers(values: &[Option<i32>]) -> Vector {
        let mut vector = Vector::flat(LogicalType::INTEGER, values.len());
        for (row, value) in values.iter().enumerate() {
            vector
                .set_value(row, &value.map_or_else(|| Value::null(LogicalType::INTEGER), Value::integer))
                .unwrap();
        }
        vector
    }

    fn rows(chunk: &DataChunk, column: usize) -> Vec<Value> {
        (0..chunk.len()).map(|row| chunk.column(column).get_value(row)).collect()
    }

    #[test]
    fn sequence_mode_splits_a_chunk_into_constant_and_sequence_runs() {
        // DuckDB's example: a: [1, 1, 20, 15, 13], b: [1, 10, 100, 101, 102]. Two rows of
        // `b` make a sequence too (step 9), as in `VerifyEmitSequenceVector`.
        let a = integers(&[Some(1), Some(1), Some(20), Some(15), Some(13)]);
        let b = integers(&[Some(1), Some(10), Some(100), Some(101), Some(102)]);
        let input = DataChunk::new(vec![a.clone(), b.clone()], 5);
        let mut output = DataChunk::default();
        assert_eq!(emit_sequence(&input, &mut output, 0).unwrap(), 2);
        assert!(output.column(0).is_constant());
        assert_eq!(output.column(1).kind(), roastedduck_types::VectorKind::Sequence);
        assert_eq!(rows(&output, 0), vec![Value::integer(1), Value::integer(1)]);
        assert_eq!(rows(&output, 1), vec![Value::integer(1), Value::integer(10)]);
        assert_eq!(emit_sequence(&input, &mut output, 2).unwrap(), 3);
        assert_eq!(output.column(0).kind(), roastedduck_types::VectorKind::Dictionary);
        assert_eq!(output.column(1).kind(), roastedduck_types::VectorKind::Sequence);
        assert_eq!(
            rows(&output, 1),
            vec![Value::integer(100), Value::integer(101), Value::integer(102)]
        );
    }

    #[test]
    fn dictionary_transform_keeps_the_rows() {
        let mut vector = integers(&[Some(1), None, Some(3)]);
        vector.debug_transform_to_dictionary(3);
        assert_eq!(vector.kind(), roastedduck_types::VectorKind::Dictionary);
        let values: Vec<Value> = (0..3).map(|row| vector.get_value(row)).collect();
        assert_eq!(
            values,
            vec![Value::integer(1), Value::null(LogicalType::INTEGER), Value::integer(3)]
        );
    }
}
