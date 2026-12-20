//! Spatial statistics for `ST_GeomFromWKB` and `vertex_extract`.
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_storage::statistics::{BaseStatistics, NumericValue};
use roastedduck_types::geometry::{GeometryType, VertexType, type_from_bounds};
use roastedduck_types::{LogicalType, Value};

use super::{set_max, set_min};

pub(super) fn from_wkb(input: &BaseStatistics, ty: &LogicalType) -> Option<BaseStatistics> {
    let strings = input.string()?;
    let mut result = BaseStatistics::create_unknown(ty.clone());
    result.set_validity(input.can_have_null(), input.can_have_no_null());
    if let (Some(min), Some(max), Some(length)) = (strings.min(), strings.max(), strings.min_string_length())
        && let Some((kind, vertex)) = type_from_bounds(min, max, length)
    {
        let types = &mut result.geometry_mut()?.types;
        types.clear();
        types.add(kind, vertex);
    }
    Some(result)
}

pub(super) fn vertex_extract(
    expression: &mut Expression,
    children: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let ExpressionKind::Function(call) = &expression.kind else {
        return None;
    };
    let ordinate = call
        .children
        .get(1)?
        .as_constant()?
        .as_str()?
        .to_ascii_lowercase();
    let child = children.first()?;
    let geo = child.geometry()?;
    let extent = &geo.extent;
    let point = 1_u8 << GeometryType::Point as u8;
    let mut possible = false;
    let mut nullable = child.can_have_null() || geo.flags.has_empty_geometry();
    for vertex in [VertexType::Xy, VertexType::Xyz, VertexType::Xym, VertexType::Xyzm] {
        let kinds = geo.types.sets[vertex as usize];
        if kinds == 0 {
            continue;
        }
        let present = match ordinate.as_str() {
            "x" | "y" => true,
            "z" => vertex.has_z(),
            "m" => vertex.has_m(),
            _ => return None,
        };
        possible |= present && kinds & point != 0;
        nullable |= !present || kinds & !point != 0;
    }
    if !possible || !geo.flags.has_non_empty_geometry() {
        let null = Value::null(LogicalType::DOUBLE);
        let mut stats = BaseStatistics::create_unknown(LogicalType::DOUBLE);
        stats.set_validity(true, false);
        *expression = Expression::constant(null);
        return Some(stats);
    }
    let mut stats = BaseStatistics::create_unknown(LogicalType::DOUBLE);
    let bounds = match ordinate.as_str() {
        "x" if extent.has_xy() => Some((extent.x_min, extent.x_max)),
        "y" if extent.has_xy() => Some((extent.y_min, extent.y_max)),
        "z" if extent.has_z() => Some((extent.z_min, extent.z_max)),
        "m" if extent.has_m() => Some((extent.m_min, extent.m_max)),
        _ => None,
    };
    // An unknown range can include a NaN ordinate, which the kernel
    // returns as NULL even on a non-empty point.
    stats.set_validity(nullable || bounds.is_none(), child.can_have_no_null());
    if let Some((low, high)) = bounds {
        set_min(&mut stats, Some(NumericValue::F64(low)));
        set_max(&mut stats, Some(NumericValue::F64(high)));
    }
    Some(stats)
}
