//! Scalar bounds used at planning time and on individual scan partitions.
use super::{greater, has_min_max, numeric_max, numeric_min, set_max, set_min};
use roastedduck_storage::statistics::{BaseStatistics, NumericValue, StatisticsType};
use roastedduck_types::{LogicalType, LogicalTypeId};

/// A non-NULL argument constrains both sides of the result. An optional
/// argument can contribute a more extreme value, but may be skipped.
pub(super) fn least_greatest(
    ty: &LogicalType,
    children: &[BaseStatistics],
    least: bool,
) -> Option<BaseStatistics> {
    if ty.id() == LogicalTypeId::Boolean
        || children.iter().any(|child| {
            child.stats_type() != StatisticsType::Numeric || !has_min_max(child) || child.logical_type() != ty
        })
    {
        return None;
    }
    let choose = |a, b| if greater(a, b) == least { b } else { a };
    let loose = |stats: &BaseStatistics| {
        if least {
            numeric_min(stats)
        } else {
            numeric_max(stats)
        }
    };
    let opposite = |stats: &BaseStatistics| {
        if least {
            numeric_max(stats)
        } else {
            numeric_min(stats)
        }
    };
    let extreme = children.iter().filter_map(loose).reduce(choose)?;
    let fixed = children
        .iter()
        .filter(|child| !child.can_have_null())
        .filter_map(opposite)
        .reduce(choose);
    let other = fixed.or_else(|| {
        children
            .iter()
            .filter_map(opposite)
            .reduce(|a, b| if greater(a, b) == least { a } else { b })
    })?;
    let (min, max) = if least { (extreme, other) } else { (other, extreme) };
    let mut result = BaseStatistics::create_empty(ty.clone());
    result.set_validity(fixed.is_none(), true);
    set_min(&mut result, Some(min));
    set_max(&mut result, Some(max));
    Some(result)
}

pub(super) fn string_unary(name: &[u8], ty: &LogicalType, child: &BaseStatistics) -> Option<BaseStatistics> {
    // BIT strings have a padding prefix. Their physical byte length
    // does not bound the number of logical bits.
    if !matches!(
        child.logical_type().id(),
        LogicalTypeId::Varchar | LogicalTypeId::Blob
    ) {
        return None;
    }
    let stats = child.string()?;
    if matches!(name, b"lower" | b"upper" | b"lcase" | b"ucase") && ty.id() == LogicalTypeId::Varchar {
        // Unicode case conversion can change the byte length and ordering.
        let mut result = BaseStatistics::create_unknown(ty.clone());
        result.set_validity(child.can_have_null(), child.can_have_no_null());
        return Some(result);
    }
    if *ty != LogicalType::BIGINT || !stats.has_max_string_length {
        return None;
    }
    let bytes = i64::from(stats.min_string_length().unwrap_or(0));
    let max = i64::from(stats.max_string_length);
    let (low, high) = match name {
        // UTF-8 uses at most four bytes per code point.
        b"length" | b"char_length" | b"character_length" | b"len" => {
            (if stats.has_unicode { (bytes + 3) / 4 } else { bytes }, max)
        }
        b"length_grapheme" => (
            if stats.has_unicode {
                i64::from(bytes > 0)
            } else {
                bytes
            },
            max,
        ),
        b"strlen" | b"octet_length" => (bytes, max),
        b"bit_length" => (bytes * 8, max * 8),
        _ => return None,
    };
    let mut result = BaseStatistics::create_empty(ty.clone());
    result.set_validity(child.can_have_null(), child.can_have_no_null());
    set_min(&mut result, Some(NumericValue::I64(low)));
    set_max(&mut result, Some(NumericValue::I64(high)));
    Some(result)
}


/// Integer powers are monotone on each side of zero. Negative powers
/// can fail at zero and fractional exponents can fail on negative bases.
pub(super) fn power(expr: &roastedduck_planner::Expression, base: &BaseStatistics) -> Option<BaseStatistics> {
    use roastedduck_planner::ExpressionKind;
    use roastedduck_storage::statistics::NumericValue;
    let ExpressionKind::Function(call) = &expr.kind else { return None };
    let exponent = call.children.get(1)?.as_constant()?.as_f64()?;
    if !exponent.is_finite()
        || exponent < 0.0
        || exponent.fract() != 0.0
        || expr.return_type != roastedduck_types::LogicalType::DOUBLE
    {
        return None;
    }
    if exponent == 0.0 {
        let mut result = BaseStatistics::from_constant(&roastedduck_types::Value::double(1.0));
        result.set_validity(base.can_have_null(), base.can_have_no_null());
        return Some(result);
    }
    let low = base.numeric_min()?.as_f64()?;
    let high = base.numeric_max()?.as_f64()?;
    if !low.is_finite() || !high.is_finite() || low > high {
        return None;
    }
    let (a, b) = (low.powf(exponent), high.powf(exponent));
    if !a.is_finite() || !b.is_finite() {
        return None;
    }
    let min = if low < 0.0 && high > 0.0 && exponent != 0.0 && exponent % 2.0 == 0.0 {
        0.0
    } else {
        a.min(b)
    };
    let mut result = BaseStatistics::create_unknown(expr.return_type.clone());
    result.set_validity(base.can_have_null(), base.can_have_no_null());
    super::set_min(&mut result, Some(NumericValue::F64(min)));
    super::set_max(&mut result, Some(NumericValue::F64(a.max(b))));
    Some(result)
}
