//! Bounds shared between scalar statistics and per-row-group pruning.

use roastedduck_ast::ExpressionType;
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

/// LIST membership can only be disproved by element statistics. Even a
/// constant child does not establish membership for empty or NULL lists.
pub(super) fn never_matches(list: &BaseStatistics, needle: &BaseStatistics, find_nulls: bool) -> bool {
    if list.logical_type().id() != LogicalTypeId::List {
        return false;
    }
    let Some(child) = list.child() else { return false };
    if !list.can_have_no_null() {
        return list.can_have_null();
    }
    if (!child.can_have_null() && !child.can_have_no_null())
        || (!needle.can_have_null() && !needle.can_have_no_null())
    {
        return false;
    }
    if find_nulls && child.can_have_null() && needle.can_have_null() {
        return false;
    }
    if !child.can_have_no_null() || !needle.can_have_no_null() {
        return true;
    }
    if child.logical_type() != needle.logical_type() {
        return false;
    }
    super::scan::compare_bounds(child, needle, ExpressionType::CompareEqual)
        == FilterPropagateResult::FilterAlwaysFalse
}

pub(super) fn propagate(
    name: &[u8],
    result: &LogicalType,
    children: &[BaseStatistics],
) -> Option<BaseStatistics> {
    match (name, children) {
        (b"map_extract_value", [map, key]) if map.logical_type().id() == LogicalTypeId::Map => {
            let mut values = map.child()?.struct_children()?.get(1)?.clone();
            // A missing key produces NULL even for a map of non-null values.
            values.set_has_null();
            if (map.can_have_null() && !map.can_have_no_null())
                || (key.can_have_null() && !key.can_have_no_null())
            {
                values.set_validity(true, false);
            }
            Some(values)
        }
        (b"map_values", [map]) if map.logical_type().id() == LogicalTypeId::Map => {
            let mut list = BaseStatistics::create_empty(result.clone());
            list.set_validity(map.can_have_null(), map.can_have_no_null());
            list.child_mut()?
                .clone_from(map.child()?.struct_children()?.get(1)?);
            Some(list)
        }
        (b"list_position" | b"array_position" | b"list_indexof" | b"array_indexof", [list, needle])
            if never_matches(list, needle, true) =>
        {
            Some(BaseStatistics::from_constant(&Value::null(result.clone())))
        }
        // `ListFlattenStats`: only a NULL outer list gives NULL, whatever its inner lists are.
        (b"flatten", [list]) if list.child().is_some_and(|inner| inner.logical_type() == result) => {
            let mut inner = list.child()?.clone();
            inner.set_validity(list.can_have_null(), list.can_have_no_null());
            Some(inner)
        }
        _ => None,
    }
}

/// An element of a list or array, possibly NULL for an invalid index.
pub(super) fn extract(
    list: &BaseStatistics,
    index: &BaseStatistics,
    result: &LogicalType,
) -> Option<BaseStatistics> {
    if (list.can_have_null() && !list.can_have_no_null())
        || (index.can_have_null() && !index.can_have_no_null())
    {
        return Some(BaseStatistics::from_constant(&Value::null(result.clone())));
    }
    let mut child = list.child()?.clone();
    if child.logical_type() != result || (!child.can_have_null() && !child.can_have_no_null()) {
        return None;
    }
    child.set_has_null();
    Some(child)
}
