//! Compact fully shredded primitive VARIANTs while preserving their
//! exact stored type. Mixed columns and values without an injective
//! physical representation keep their original comparison keys.

use super::{
    BaseStatistics, CompressExpression, Error, Expression, ExpressionKind, LogicalType, LogicalTypeId,
    Result, StatisticsPropagator, add_cast_to_type, column_binding,
};
use roastedduck_storage::statistics::{is_fully_shredded, structured_type, typed_stats};

fn primitive(stats: &BaseStatistics) -> Option<(LogicalType, &BaseStatistics)> {
    use LogicalTypeId as T;
    let shredded = stats.variant()?.shredded_stats()?;
    if !is_fully_shredded(shredded) {
        return None;
    }
    let ty = structured_type(shredded.logical_type());
    // Equal floats (+/-0) and intervals (1 month/30 days) need not
    // have identical VARIANT encodings.
    if !ty.is_integral()
        && !matches!(
            ty.id(),
            T::Boolean
                | T::Decimal
                | T::Varchar
                | T::Blob
                | T::Date
                | T::Time
                | T::TimeNs
                | T::TimestampSec
                | T::TimestampMs
                | T::Timestamp
                | T::TimestampNs
                | T::TimestampTz
                | T::TimestampTzNs
                | T::Uuid
        )
    {
        return None;
    }
    let typed = typed_stats(shredded);
    (typed.logical_type() == &ty).then_some((ty, typed))
}

impl StatisticsPropagator<'_> {
    pub(super) fn variant_wrapper<'a>(
        &self,
        expression: &'a Expression,
    ) -> Option<(&'a Expression, &BaseStatistics)> {
        let ExpressionKind::Function(wrapper) = &expression.kind else {
            return None;
        };
        if !matches!(
            wrapper.function.name.as_bytes(),
            b"variant_comparator" | b"variant_normalize"
        ) {
            return None;
        }
        let [child] = wrapper.children.as_slice() else {
            return None;
        };
        if child.return_type.id() != LogicalTypeId::Variant {
            return None;
        }
        let stats = self.statistics_map.get(&column_binding(child)?)?;
        Some((child, stats))
    }

    fn variant_join_key<'a>(
        &self,
        expression: &'a Expression,
    ) -> Option<(&'a Expression, LogicalType, &BaseStatistics)> {
        let (child, stats) = self.variant_wrapper(expression)?;
        let (ty, typed) = primitive(stats)?;
        ty.is_integral().then_some((child, ty, typed))
    }

    pub(super) fn lower_variant_join(
        &self,
        condition: &mut roastedduck_planner::operator::JoinCondition,
    ) -> Result<()> {
        let (Some(left), Some(right)) = (
            self.variant_join_key(&condition.left),
            self.variant_join_key(&condition.right),
        ) else {
            return Ok(());
        };
        let Some(target) =
            LogicalType::try_max_logical_type(&left.1, &right.1).filter(LogicalType::is_integral)
        else {
            return Ok(());
        };
        for (_, ty, stats) in [&left, &right] {
            if ty != &target
                && roastedduck_storage::statistics::try_propagate_cast(stats, ty, &target).is_none()
            {
                return Ok(());
            }
        }
        let cast = |input: &Expression, ty: &LogicalType| {
            let context = self.optimizer.context();
            let value = add_cast_to_type(context, input.clone(), ty, false)?;
            add_cast_to_type(context, value, &target, false)
        };
        let lhs = cast(left.0, &left.1)?;
        let rhs = cast(right.0, &right.1)?;
        condition.left = lhs;
        condition.right = rhs;
        Ok(())
    }

    pub(super) fn variant_compress(
        &self,
        input: Expression,
        stats: &BaseStatistics,
    ) -> Result<Option<CompressExpression>> {
        let Some((ty, typed)) = primitive(stats) else {
            return Ok(None);
        };
        let mut typed = typed.clone();
        if stats.can_have_null() {
            typed.set_has_null();
        }
        let value = add_cast_to_type(self.optimizer.context(), input, &ty, false)?;
        // An offset distinguishes packed integers from a plain cast
        // without requiring an extra type tag on the materialized column.
        let packed = if ty.is_integral() {
            self.integral_compress(value.clone(), &typed, false)?
        } else if ty.id() == LogicalTypeId::Varchar {
            self.string_compress(value.clone(), &typed)?
        } else {
            None
        };
        Ok(Some(packed.unwrap_or(CompressExpression {
            expression: value,
            stats: Some(typed),
        })))
    }

    pub(super) fn variant_decompress(
        &self,
        input: Expression,
        result_type: &LogicalType,
        stats: &BaseStatistics,
    ) -> Result<Expression> {
        let (ty, typed) = primitive(stats)
            .ok_or_else(|| Error::internal("Missing shredded type for VARIANT decompression"))?;
        let value = if input.return_type == ty {
            input
        } else {
            self.decompress_expression(input, &ty, typed)?
        };
        let variant = add_cast_to_type(self.optimizer.context(), value, &LogicalType::variant(), false)?;
        if result_type.id() == LogicalTypeId::Blob {
            self.optimizer
                .bind_scalar_function("variant_comparator", vec![variant])
        } else {
            Ok(variant)
        }
    }
}
