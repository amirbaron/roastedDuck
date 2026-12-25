//! The statistics of values derived from a column: of a cast (DuckDB's
//! `CastStatistics::TryPropagate`) and of the field a pushed-down extract reads
//! (`BaseStatistics::PushdownExtract`).

use std::cmp::Ordering;

use roastedduck_function::cast::ValueCast;
use roastedduck_types::variant::VariantPathComponent;
use roastedduck_types::{Date, LogicalType, LogicalTypeId, PhysicalType, Timestamp};

use super::variant::{
    find_child_stats, is_fully_shredded, statistics_propagate_to_variant, structured_type, typed_stats,
};
use super::{BaseStatistics, NumericStats, NumericValue, StatisticsType};
use crate::table::StorageIndex;

impl BaseStatistics {
    /// The statistics of the field that `index`, an extract's path below the column, reads
    /// out of a column with these statistics; `None` if they are not known (DuckDB's
    /// `PushdownExtract`, with `StructStats::PushdownExtract` and
    /// `VariantStats::PushdownExtract`).
    pub fn pushdown_extract(&self, index: &StorageIndex) -> Option<Self> {
        match self.stats_type() {
            StatisticsType::Struct => self.extract_struct_field(index),
            StatisticsType::Variant => self.extract_variant_field(index),
            _ => None,
        }
    }

    fn extract_struct_field(&self, index: &StorageIndex) -> Option<Self> {
        let position = index.primary_index();
        let field = self.struct_children()?.get(position)?;
        let field_type = &self.logical_type().struct_children()?.get(position)?.1;
        let mut result = match index.children.first() {
            None if index.ty != *field_type => try_propagate_cast(field, field_type, &index.ty)?,
            None => field.clone(),
            Some(child) => field.pushdown_extract(child)?,
        };
        // The fields of a NULL struct are NULL, whatever their own validity says.
        if self.can_have_null() {
            result.set_has_null();
        }
        Some(result)
    }

    fn extract_variant_field(&self, index: &StorageIndex) -> Option<Self> {
        let variant = self.variant()?;
        if !variant.is_shredded() {
            return None;
        }
        let mut field = variant.shredded_stats()?;
        if !is_fully_shredded(field) {
            return None;
        }
        let mut last = index;
        loop {
            field = find_child_stats(field, &VariantPathComponent::Key(last.field_name().into()))?;
            if !is_fully_shredded(field) {
                return None;
            }
            let Some(child) = last.children.first() else {
                break;
            };
            last = child;
        }
        if !last.has_type() || last.ty.id() == LogicalTypeId::Variant {
            // Without a cast the scan produces a VARIANT.
            return Some(self.wrap_extracted_field_as_variant(field));
        }
        let typed = typed_stats(field);
        let mut result = if *typed.logical_type() == last.ty {
            typed.clone()
        } else {
            try_propagate_cast(typed, typed.logical_type(), &last.ty)?
        };
        // The fields of a NULL VARIANT are NULL.
        if self.can_have_null() {
            result.set_has_null();
        }
        Some(result)
    }
}

/// DuckDB's `StatisticsPropagateVariant`: a cast of a fully shredded VARIANT to a
/// primitive type has the statistics of the typed values, cast if they are of another type.
fn propagate_variant_cast(stats: &BaseStatistics, target: &LogicalType) -> Option<BaseStatistics> {
    if target.is_nested() || target.id() == LogicalTypeId::Variant {
        return None;
    }
    let variant = stats.variant()?;
    if !variant.is_shredded() {
        return None;
    }
    let shredded = variant.shredded_stats()?;
    if !is_fully_shredded(shredded) {
        // Partially shredded: no statistics.
        return None;
    }
    let structured = structured_type(shredded.logical_type());
    let typed = typed_stats(shredded);
    let mut result = if structured == *target {
        typed.clone()
    } else {
        try_propagate_cast(typed, &structured, target)?
    };
    // A NULL VARIANT (or a missing field of an extracted one) casts to NULL.
    if stats.can_have_null() {
        result.set_has_null();
    }
    Some(result)
}

/// DuckDB's `CastStatistics::CanPropagate`. Timestamp unit conversions
/// preserve order within each time-zone family. UTC-only conversions
/// cannot predict the bounds of a session-dependent cast.
fn can_propagate_cast(source: &LogicalType, target: &LogicalType) -> bool {
    use LogicalTypeId as T;
    if source == target {
        return true;
    }
    let numeric = |ty: &LogicalType| {
        ty.id() != T::Enum
            && matches!(
                ty.physical_type(),
                PhysicalType::Int8
                    | PhysicalType::Int16
                    | PhysicalType::Int32
                    | PhysicalType::Int64
                    | PhysicalType::Int128
                    | PhysicalType::UInt8
                    | PhysicalType::UInt16
                    | PhysicalType::UInt32
                    | PhysicalType::UInt64
                    | PhysicalType::UInt128
                    | PhysicalType::Float
                    | PhysicalType::Double
            )
    };
    if !numeric(source) || !numeric(target) {
        return false;
    }
    let plain = matches!(
        source.id(),
        T::Timestamp | T::TimestampNs | T::TimestampMs | T::TimestampSec
    );
    let zoned = matches!(source.id(), T::TimestampTz | T::TimestampTzNs);
    match target.id() {
        T::Time => !plain && !zoned,
        T::TimeTz => !zoned && source.id() != T::Time,
        T::Timestamp | T::TimestampNs | T::TimestampMs | T::TimestampSec => !zoned,
        T::TimestampTz | T::TimestampTzNs => !plain,
        _ => true,
    }
}

/// Date and timestamp negative infinity sort *after* the smallest
/// finite value. Include each infinity in the input range even when
/// neither endpoint is itself infinite.
fn cast_bounds(stats: &BaseStatistics, target: &LogicalType) -> Option<(NumericValue, NumericValue)> {
    let source = stats.logical_type();
    let low = stats.numeric()?.min?;
    let high = stats.numeric()?.max?;
    let cast = |value: NumericValue| NumericValue::from_value(&value.to_value(source).try_cast(target).ok()?);
    let (mut min, mut max) = (cast(low)?, cast(high)?);
    let Some(infinities) = temporal_infinities(source.id()) else {
        return Some((min, max));
    };
    if greater(min, max) {
        std::mem::swap(&mut min, &mut max);
    }
    for value in infinities {
        if greater(low, value) || greater(value, high) {
            continue;
        }
        let bound = cast(value)?;
        if greater(min, bound) {
            min = bound;
        }
        if greater(bound, max) {
            max = bound;
        }
    }
    Some((min, max))
}

/// The statistics of a cast of values with `stats` (DuckDB's `CastStatistics::TryPropagate`).
pub fn try_propagate_cast(
    stats: &BaseStatistics,
    source: &LogicalType,
    target: &LogicalType,
) -> Option<BaseStatistics> {
    use LogicalTypeId as T;
    if source.id() == T::Variant {
        return propagate_variant_cast(stats, target);
    }
    if target.id() == T::Variant {
        return statistics_propagate_to_variant(source, stats);
    }
    if source.id() == T::Geometry && target.id() == T::Geometry {
        return Some(stats.clone());
    }
    if source.id() == T::Array && target.id() == T::List {
        if stats.stats_type() != StatisticsType::Array || source.array_child()?.0 != target.child_type()? {
            return None;
        }
        let mut result = BaseStatistics::create_empty(target.clone());
        result.copy_base(stats);
        result.child_mut()?.clone_from(stats.child()?);
        return Some(result);
    }
    if !can_propagate_cast(source, target) || stats.stats_type() != StatisticsType::Numeric {
        return None;
    }
    let mut result = BaseStatistics::create_empty(target.clone());
    result.copy_base(stats);
    if stats.can_have_no_null() {
        if !stats.numeric().is_some_and(NumericStats::has_min_max) {
            return None;
        }
        let (min, max) = cast_bounds(stats, target)?;
        let bounds = result.numeric_mut()?;
        bounds.min = Some(min);
        bounds.max = Some(max);
    }
    Some(result)
}

/// `left > right` for two bounds of the same type.
fn greater(left: NumericValue, right: NumericValue) -> bool {
    left.compare(right) == Some(Ordering::Greater)
}

/// The two sentinel values of temporal types, in their storage type.
pub fn temporal_infinities(ty: LogicalTypeId) -> Option<[NumericValue; 2]> {
    use LogicalTypeId as T;
    Some(match ty {
        T::Date => [
            NumericValue::I32(Date::NEG_INFINITY.0),
            NumericValue::I32(Date::INFINITY.0),
        ],
        T::Timestamp
        | T::TimestampNs
        | T::TimestampMs
        | T::TimestampSec
        | T::TimestampTz
        | T::TimestampTzNs => [
            NumericValue::I64(Timestamp::NEG_INFINITY.0),
            NumericValue::I64(Timestamp::INFINITY.0),
        ],
        _ => return None,
    })
}
