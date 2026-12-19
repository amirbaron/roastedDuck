//! Three-valued row comparisons for nested loop and hash MARK joins.

use roastedduck_ast::ExpressionType;
use roastedduck_buffer::{BufferManager, MemoryTag};
use roastedduck_common::{Error, Result};
use roastedduck_row::{ColumnDataAppendState, ColumnDataCollection};
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, ValidityMask, Vector};

use crate::expression_executor::{compare_vectors, conjoin};

/// SQL tuple equality is a three-valued conjunction. A differing field
/// overrides an unknown comparison in another field. Named structs and
/// unions remain scalar values (DuckDB's `MarkJoinRowComparison`).
pub(crate) fn row_equality(left: &Vector, right: &Vector, count: usize) -> Result<Vector> {
    if !left.logical_type().is_unnamed_struct() {
        return compare_vectors(ExpressionType::CompareEqual, left, right, count);
    }
    let (Some(lhs), Some(rhs)) = (left.struct_children(), right.struct_children()) else {
        return Err(Error::internal("missing tuple fields in mark join"));
    };
    if lhs.len() != rhs.len() {
        return Err(Error::internal("mismatched tuple fields in mark join"));
    }
    // A dictionary on the parent applies to the slots of every field.
    let selection = |parent: &Vector| {
        let sel = parent.sel();
        SelectionVector::new((0..count).map(|i| sel.slot(i) as u32).collect::<Vec<_>>())
    };
    let (l_sel, r_sel) = (selection(left), selection(right));
    let mut result = Vector::flat(roastedduck_types::LogicalType::BOOLEAN, count);
    result.values_mut::<bool>()[..count].fill(true);
    for (l, r) in lhs.iter().zip(rhs) {
        let field = row_equality(&l.slice(&l_sel), &r.slice(&r_sel), count)?;
        result = conjoin(ExpressionType::ConjunctionAnd, &result, &field, count)?;
    }
    // A NULL parent masks all of its fields, even if a child contains data.
    for row in 0..count {
        if left.is_null(row) || right.is_null(row) {
            result.set_null(row);
        }
    }
    Ok(result)
}

fn key_may_be_unknown(column: &Vector, row: usize) -> bool {
    column.is_null(row)
        || (column.logical_type().id() == roastedduck_types::LogicalTypeId::Union
            && roastedduck_types::compare::union_comparison_unknown(column, row, column, row))
}

/// Keys of an uncorrelated, equality-only row MARK join. Retain build
/// rows even if a NULL excludes them from the hash table. Conversely a
/// NULL probe can compare unknown against a fully non-NULL build key in
/// another hash partition, so retaining just the excluded rows is insufficient.
#[derive(Debug)]
pub(crate) struct MarkJoinRows {
    rows: ColumnDataCollection,
    has_null: bool,
}

impl MarkJoinRows {
    pub(crate) fn new(manager: BufferManager, types: &[LogicalType]) -> Result<Self> {
        Ok(Self {
            rows: ColumnDataCollection::new(manager, types.to_vec(), MemoryTag::ColumnData)?,
            has_null: false,
        })
    }

    pub(crate) fn append(&mut self, keys: &DataChunk) -> Result<()> {
        if !self.has_null {
            self.has_null = keys.columns().iter().any(|column| {
                (!column.validity().is_all_valid()
                    || column.logical_type().id() == roastedduck_types::LogicalTypeId::Union)
                    && (0..keys.len()).any(|row| key_may_be_unknown(column, row))
            });
        }
        let mut state = ColumnDataAppendState::default();
        self.rows.append(&mut state, keys)?;
        self.rows.finalize_append(&mut state);
        Ok(())
    }

    pub(crate) fn combine(&mut self, other: Self) -> Result<()> {
        self.has_null |= other.has_null;
        self.rows.combine(other.rows)
    }

    /// A failed equality hash lookup is UNKNOWN only if a build row
    /// has an unknown field comparison and no decisive mismatch.
    pub(crate) fn construct_result(
        &self,
        keys: &DataChunk,
        left: &DataChunk,
        matches: Option<&[bool]>,
        result: &mut DataChunk,
    ) -> Result<()> {
        let count = keys.len();
        let mut mark = Vector::flat(LogicalType::BOOLEAN, count);
        let values = &mut mark.values_mut::<bool>()[..count];
        match matches {
            Some(found) => values.copy_from_slice(&found[..count]),
            None => values.fill(false),
        }
        if self.rows.count() != 0 {
            let mut pending: Vec<_> = (0..count)
                .filter(|&row| {
                    !values[row]
                        && (self.has_null || keys.columns().iter().any(|key| key_may_be_unknown(key, row)))
                })
                .collect();
            let mut validity = ValidityMask::all_valid();
            let mut scan = self.rows.initialize_scan();
            while !pending.is_empty() {
                let Some(right) = self.rows.scan(&mut scan)? else {
                    break;
                };
                let mut remaining = 0;
                for index in 0..pending.len() {
                    let row = pending[index];
                    if has_unknown(keys, row, &right)? {
                        validity.set_invalid(row, count);
                    } else {
                        pending[remaining] = row;
                        remaining += 1;
                    }
                }
                pending.truncate(remaining);
            }
            mark.set_validity(validity);
        }
        let mut columns = left.columns().to_vec();
        columns.push(mark);
        result.set_columns(columns, count);
        Ok(())
    }
}

fn has_unknown(left: &DataChunk, row: usize, right: &DataChunk) -> Result<bool> {
    let count = right.len();
    let repeat = SelectionVector::new(vec![row as u32; count]);
    let mut equality = None;
    for (lhs, rhs) in left.columns().iter().zip(right.columns()) {
        let field = row_equality(&lhs.slice(&repeat), rhs, count)?;
        equality = Some(match equality {
            Some(prev) => conjoin(ExpressionType::ConjunctionAnd, &prev, &field, count)?,
            None => field,
        });
    }
    Ok(equality.is_some_and(|v| (0..count).any(|i| v.is_null(i))))
}
