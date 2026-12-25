//! Join operators (DuckDB's `execution/operator/join`) and the helpers they share
//! (`PhysicalJoin`, `PhysicalComparisonJoin`, `OuterJoinMarker`).

mod asof_join;
mod blockwise_nl_join;
mod bloom_filter;
mod prefix_range_filter;
mod hash_join;
mod iejoin;
mod join_filter;
mod nested_loop_join;
mod outer_join_marker;
mod perfect_hash_join;
mod piecewise_merge_join;
mod positional_join;
mod probe_spill;
mod range_join;

pub use asof_join::{AsOfGlobalSinkState, AsOfLocalSinkState, AsOfSourceState, PhysicalAsOfJoin};
pub use blockwise_nl_join::{BlockwiseNLJoinGlobalState, BlockwiseNLJoinState, PhysicalBlockwiseNLJoin};
pub use bloom_filter::{BloomFilter, BloomTableFilter};
pub(crate) use prefix_range_filter::PrefixRangeFilter;
pub use hash_join::{
    HashJoinGlobalSinkState, HashJoinGlobalSourceState, HashJoinLocalSinkState, HashJoinLocalSourceState,
    HashJoinProbeState, PhysicalHashJoin,
};
pub use iejoin::{IEJoinGlobalState, IEJoinLocalState, IEJoinSourceState, PhysicalIEJoin};
pub use nested_loop_join::{
    NestedLoopJoinGlobalState, NestedLoopJoinProbeState, PhysicalNestedLoopJoin, RightOuterScanState,
};
pub use outer_join_marker::OuterJoinMarker;
pub use piecewise_merge_join::{
    MergeJoinGlobalState, MergeJoinProbeState, MergeJoinSourceState, PhysicalPiecewiseMergeJoin,
};
pub use positional_join::{PhysicalPositionalJoin, PositionalJoinGlobalState};

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_common::Result;
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_planner::operator::JoinCondition;
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, Value, Vector};

/// Whether unmatched left rows are emitted with NULLs on the right (DuckDB's
/// `IsLeftOuterJoin`).
pub const fn is_left_outer_join(join_type: JoinType) -> bool {
    matches!(join_type, JoinType::Left | JoinType::Outer)
}

/// Whether the join emits build-side rows after probing: unmatched ones for RIGHT and FULL
/// joins, matched or unmatched ones for RIGHT SEMI and RIGHT ANTI joins (DuckDB's
/// `PropagatesBuildSide`).
pub const fn propagates_build_side(join_type: JoinType) -> bool {
    matches!(
        join_type,
        JoinType::Outer | JoinType::Right | JoinType::RightAnti | JoinType::RightSemi
    )
}

/// Whether an empty right (build) side means an empty result
/// (`PhysicalJoin::EmptyResultIfRHSIsEmpty`).
pub const fn empty_result_if_rhs_is_empty(join_type: JoinType) -> bool {
    matches!(
        join_type,
        JoinType::Inner | JoinType::Right | JoinType::Semi | JoinType::RightSemi | JoinType::RightAnti
    )
}

/// Whether a condition compares for equality (the conditions a hash table is keyed on).
pub const fn is_equality(comparison: ExpressionType) -> bool {
    matches!(
        comparison,
        ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
    )
}

/// Moves the equality conditions in front of the others, keeping their relative order
/// (`PhysicalComparisonJoin::ReorderConditions`).
pub fn reorder_conditions(conditions: &mut Vec<JoinCondition>) {
    let (equal, other): (Vec<_>, Vec<_>) = std::mem::take(conditions)
        .into_iter()
        .partition(|condition| is_equality(condition.comparison));
    conditions.extend(equal);
    conditions.extend(other);
}

/// Whether any row of `chunk` has a NULL in any column (`PhysicalJoin::HasNullValues`).
pub fn has_null_values(chunk: &DataChunk) -> bool {
    chunk.columns().iter().any(|column| {
        let validity = column.validity();
        !validity.is_all_valid() && {
            let sel = column.sel();
            (0..chunk.len()).any(|row| !validity.is_valid(sel.slot(row)))
        }
    })
}

/// The finalized sink state of a join operator, as its concrete type.
pub(crate) fn sink_state<'a, T: 'static>(state: &'a crate::operator::SinkState, name: &str) -> Result<&'a T> {
    state
        .downcast_ref::<T>()
        .ok_or_else(|| roastedduck_common::Error::internal(format!("{name} sink state has the wrong type")))
}

/// Constant NULL columns of `types` (`ConstantVector::SetNull`, which also makes the
/// children of nested values NULL, so sort keys of the NULLs are equal).
pub(crate) fn null_columns(types: &[LogicalType]) -> Vec<Vector> {
    types
        .iter()
        .map(|ty| {
            Vector::constant(&Value::null(ty.clone())).unwrap_or_else(|_| Vector::constant_null(ty.clone()))
        })
        .collect()
}

/// The rows of `left` selected by `sel`.
pub(crate) fn slice_columns(left: &DataChunk, sel: &[u32]) -> Vec<Vector> {
    let sel = SelectionVector::new(sel.to_vec());
    Vector::slice_all(left.columns(), &sel)
}

/// The result of a join whose build side is empty
/// (`PhysicalComparisonJoin::ConstructEmptyJoinResult`): the input for ANTI joins, the
/// input with a constant mark for MARK joins, and the input padded with NULLs for LEFT,
/// FULL and SINGLE joins. `right_types` are the types of the padding columns.
pub fn construct_empty_join_result(
    join_type: JoinType,
    has_null: bool,
    input: &DataChunk,
    right_types: &[LogicalType],
    result: &mut DataChunk,
) -> Result<()> {
    let mut columns = input.columns().to_vec();
    match join_type {
        JoinType::Anti => {}
        JoinType::Mark => {
            // No rows: every mark is false; only NULL keys: every mark is NULL.
            let mut mark = Vector::flat(LogicalType::BOOLEAN, input.len());
            if has_null {
                mark.set_validity(roastedduck_types::ValidityMask::all_invalid(input.len()));
            }
            columns.push(mark);
        }
        JoinType::Left | JoinType::Outer | JoinType::Single => columns.extend(null_columns(right_types)),
        _ => return Ok(()),
    }
    result.set_columns(columns, input.len());
    Ok(())
}

/// The rows of `left` whose `found_match` is `wanted` (`ConstructSemiJoinResult` /
/// `ConstructAntiJoinResult`).
pub(crate) fn construct_semi_or_anti_join_result(
    left: &DataChunk,
    result: &mut DataChunk,
    found_match: &[bool],
    wanted: bool,
) {
    let sel: Vec<u32> = (0..left.len() as u32)
        .filter(|&row| found_match[row as usize] == wanted)
        .collect();
    if sel.is_empty() {
        result.set_columns(Vec::new(), 0);
        return;
    }
    let len = sel.len();
    result.set_columns(slice_columns(left, &sel), len);
}

/// `left` with a boolean mark column: NULL where a join key is NULL, otherwise whether a
/// match was found, and NULL instead of false when the right side has NULLs.
/// A per-probe unknown mask supersedes both key validity and the global
/// NULL flag (`PhysicalJoin::ConstructMarkJoinResult`).
pub(crate) fn construct_mark_join_result(
    join_keys: &DataChunk,
    left: &DataChunk,
    result: &mut DataChunk,
    found_match: Option<&[bool]>,
    found_unknown: Option<&[bool]>,
    has_null: bool,
) {
    let count = left.len();
    let mut mark = Vector::flat(LogicalType::BOOLEAN, count.max(1));
    let mut validity = roastedduck_types::ValidityMask::all_valid();
    if found_unknown.is_none() {
        for column in join_keys.columns() {
            let keys = column.validity();
            if keys.is_all_valid() {
                continue;
            }
            let sel = column.sel();
            for row in 0..join_keys.len() {
                if !keys.is_valid(sel.slot(row)) {
                    validity.set_invalid(row, count);
                }
            }
        }
    }
    {
        let values = mark.values_mut::<bool>();
        match found_match {
            Some(found) => values[..count].copy_from_slice(&found[..count]),
            None => values[..count].fill(false),
        }
        if has_null || found_unknown.is_some() {
            for (row, &matched) in values[..count].iter().enumerate() {
                if !matched && found_unknown.map_or(has_null, |unknown| unknown[row]) {
                    validity.set_invalid(row, count);
                }
            }
        }
    }
    mark.set_validity(validity);
    let mut columns = left.columns().to_vec();
    columns.push(mark);
    result.set_columns(columns, count);
}

fn comparison_join_params_with_predicate(
    join_type: JoinType,
    conditions: &[JoinCondition],
    predicate: Option<&roastedduck_planner::Expression>,
    estimated_cardinality: u64,
) -> RenderParams {
    let mut params = comparison_join_params(join_type, conditions, estimated_cardinality);
    if let Some(residual) = predicate
        && let Some(text) = params.get_mut("Conditions")
    {
        *text = roastedduck_common::byte_format!("{}\n{}", text, residual.to_bytes());
    }
    params
}

/// The `EXPLAIN` lines of a comparison join (DuckDB's `PhysicalComparisonJoin::ParamsToString`).
fn comparison_join_params(
    join_type: JoinType,
    conditions: &[JoinCondition],
    estimated_cardinality: u64,
) -> RenderParams {
    let mut result = RenderParams::new();
    result.insert("Join Type".to_owned(), join_type.name().to_owned());
    let conditions: Vec<roastedduck_common::ByteString> = conditions
        .iter()
        .map(|condition| {
            roastedduck_common::byte_format!(
                "{} {} {}",
                condition.left.name(),
                roastedduck_ast::expression_type_to_operator(condition.comparison),
                condition.right.name()
            )
        })
        .collect();
    result.insert(
        "Conditions".to_owned(),
        roastedduck_common::ByteString::join(&conditions, b"\n"),
    );
    crate::operator::set_estimated_cardinality(&mut result, estimated_cardinality);
    result
}
