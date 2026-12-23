//! Evaluating an expression once per entry of a storage dictionary instead of once per row
//! (DuckDB's `ExecuteFunctionState::TryExecuteDictionaryExpression`).

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_planner::Expression;
use roastedduck_planner::expression::can_throw;
use roastedduck_types::vector_ops::copy_rows;
use roastedduck_types::{
    DictionaryInfo, LogicalType, PhysicalType, STANDARD_VECTOR_SIZE, SelectionVector, Vector, VectorKind,
};

/// `MAX_DICTIONARY_SIZE_THRESHOLD`: larger dictionaries are evaluated row by row.
const MAX_DICTIONARY_SIZE: usize = 20_000;

/// The results of an expression with one argument that is not constant, for the entries of
/// the dictionary that argument last came from.
#[derive(Debug, Default)]
pub(super) struct DictionaryResults {
    /// `input_col_idx`: the argument that is not constant, if the expression may be evaluated
    /// on a dictionary. Known once an argument comes from one.
    argument: Option<Option<usize>>,
    /// The argument's dictionary (`current_input_dictionary_id`) and the results of its
    /// entries (`output_dictionary`).
    known: Option<(Arc<DictionaryInfo>, Arc<Vector>, Arc<DictionaryInfo>)>,
}

impl DictionaryResults {
    /// The argument of `expression` that is not constant, if evaluating it on values that no
    /// row has makes no difference: it gives the same result every time and cannot fail.
    fn varying_argument(expression: &Expression) -> Option<usize> {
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
        Some(argument)
    }

    /// Evaluates `expression` with `evaluate(arguments, count)` on the dictionary of its
    /// varying argument, or returns its results for that dictionary from an earlier call, as
    /// a dictionary vector for the `count` rows of `arguments`. Returns `None` if the
    /// argument is not a storage dictionary or evaluating all of it does not pay off.
    pub(super) fn evaluate(
        &mut self,
        expression: &Expression,
        arguments: &[Vector],
        count: usize,
        mut evaluate: impl FnMut(&[Vector], usize) -> Result<Vector>,
    ) -> Result<Option<Vector>> {
        if arguments
            .iter()
            .all(|argument| argument.storage_dictionary_parts().is_none())
        {
            return Ok(None);
        }
        let Some(varying) = *(self.argument).get_or_insert_with(|| Self::varying_argument(expression)) else {
            return Ok(None);
        };
        let Some((dictionary, selection, input)) =
            arguments.get(varying).and_then(Vector::storage_dictionary_parts)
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
                        .any(|(index, argument)| index != varying && !argument.is_constant())
                {
                    return Ok(None);
                }
                let mut inputs = arguments.to_vec();
                let results = if size <= STANDARD_VECTOR_SIZE {
                    inputs[varying] = (**dictionary).clone();
                    evaluate(&inputs, size)?.flattened(size)
                } else {
                    let mut results: Option<Vector> = None;
                    for start in (0..size).step_by(STANDARD_VECTOR_SIZE) {
                        let length = STANDARD_VECTOR_SIZE.min(size - start);
                        let rows = (start as u32..(start + length) as u32).collect::<Vec<_>>();
                        inputs[varying] = dictionary.slice(&SelectionVector::new(rows)).flattened(length);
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
