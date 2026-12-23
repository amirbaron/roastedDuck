//! Evaluating an expression once per entry of a storage dictionary instead of once per row
//! (DuckDB's `ExecuteFunctionState::TryExecuteDictionaryExpression`).

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_planner::expression::can_throw;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::vector_ops::copy_rows;
use roastedduck_types::{
    DictionaryInfo, LogicalType, PhysicalType, STANDARD_VECTOR_SIZE, SelectionVector, Vector, VectorKind,
};

/// `MAX_DICTIONARY_SIZE_THRESHOLD`: larger dictionaries are evaluated row by row.
const MAX_DICTIONARY_SIZE: usize = 20_000;

/// The results of an expression with one argument that is not constant, for the entries of
/// the dictionary that argument last came from.
#[derive(Debug)]
pub(super) struct DictionaryResults {
    /// `input_col_idx`: the argument that is not constant.
    argument: usize,
    /// The argument's dictionary (`current_input_dictionary_id`) and the results of its
    /// entries (`output_dictionary`).
    known: Option<(Arc<DictionaryInfo>, Arc<Vector>, Arc<DictionaryInfo>)>,
}

impl DictionaryResults {
    /// The state for `expression`, if evaluating it on values that no row has makes no
    /// difference: it gives the same result every time and cannot fail.
    pub(super) fn for_expression(expression: &Expression) -> Option<Self> {
        if !matches!(
            expression.kind,
            ExpressionKind::Function(_) | ExpressionKind::Comparison(_) | ExpressionKind::Cast(_)
        ) {
            return None;
        }
        let is_struct = |ty: &LogicalType| ty.physical_type() == PhysicalType::Struct;
        if is_struct(&expression.return_type) {
            return None;
        }
        let children = expression.children();
        let mut varying = children
            .iter()
            .enumerate()
            .filter(|(_, child)| !child.is_foldable());
        let (argument, child) = varying.next()?;
        if varying.next().is_some()
            || is_struct(&child.return_type)
            || !expression.is_consistent()
            || expression.is_volatile()
            || can_throw(expression)
        {
            return None;
        }
        Some(Self {
            argument,
            known: None,
        })
    }

    /// Evaluates the expression with `evaluate(arguments, count)` on the dictionary of its
    /// varying argument, or returns its results for that dictionary from an earlier call, as
    /// a dictionary vector for the `count` rows of `arguments`. Returns `None` if the
    /// argument is not a storage dictionary or evaluating all of it does not pay off.
    pub(super) fn evaluate(
        &mut self,
        arguments: &[Vector],
        count: usize,
        mut evaluate: impl FnMut(&[Vector], usize) -> Result<Vector>,
    ) -> Result<Option<Vector>> {
        let Some((dictionary, selection, input)) = arguments
            .get(self.argument)
            .and_then(Vector::storage_dictionary_parts)
        else {
            return Ok(None);
        };
        let size = input.size();
        if size == 0 || size >= MAX_DICTIONARY_SIZE {
            return Ok(None);
        }
        let known = match &self.known {
            Some(known) if Arc::ptr_eq(&known.0, input) => known,
            _ => {
                // A selective filter may have left few rows of a large dictionary. The other
                // arguments must fit any number of entries.
                if size > STANDARD_VECTOR_SIZE && count * 2 <= STANDARD_VECTOR_SIZE
                    || arguments
                        .iter()
                        .enumerate()
                        .any(|(index, argument)| index != self.argument && !argument.is_constant())
                {
                    return Ok(None);
                }
                let mut inputs = arguments.to_vec();
                let results = if size <= STANDARD_VECTOR_SIZE {
                    inputs[self.argument] = (**dictionary).clone();
                    evaluate(&inputs, size)?.flattened(size)
                } else {
                    let mut results: Option<Vector> = None;
                    for start in (0..size).step_by(STANDARD_VECTOR_SIZE) {
                        let length = STANDARD_VECTOR_SIZE.min(size - start);
                        let rows = (start as u32..(start + length) as u32).collect::<Vec<_>>();
                        inputs[self.argument] =
                            dictionary.slice(&SelectionVector::new(rows)).flattened(length);
                        let part = evaluate(&inputs, length)?;
                        let results =
                            results.get_or_insert_with(|| Vector::flat(part.logical_type().clone(), size));
                        copy_rows(&part, 0, length, results, start)?;
                    }
                    let Some(results) = results else { return Ok(None) };
                    results
                };
                debug_assert_eq!(results.kind(), VectorKind::Flat);
                self.known.insert((
                    Arc::clone(input),
                    Arc::new(results),
                    Arc::new(DictionaryInfo::new(size)),
                ))
            }
        };
        let (_, results, info) = known;
        Ok(Some(Vector::storage_dictionary(
            Arc::clone(results),
            selection.clone(),
            Arc::clone(info),
        )))
    }
}
