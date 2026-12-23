//! The statistics callbacks of functions (DuckDB's `FunctionStatisticsInput` callbacks,
//! e.g. `PropagateNumericStats`, `PropagateAbsStats`, `CountPropagateStats`), selected
//! by the bound function's name and signature.

use super::arithmetic::{DivisionSettings, is_nan, propagate_abs, propagate_arithmetic, propagate_modulo};

use roastedduck_common::Result;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_storage::statistics::{
    BaseStatistics, NumericValue, find_child_stats, is_fully_shredded, temporal_infinities,
    try_propagate_cast,
};
use roastedduck_types::variant::VariantPathComponent;
use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType, Value};

use super::{
    StatisticsPropagator, greater, has_min_max, numeric_max, numeric_min, numeric_value, set_max, set_min,
};
use crate::expression_util::try_evaluate_scalar;
use crate::optimizer::bind_aggregate_function;
use roastedduck_function::cast::ValueCast;
use roastedduck_function::{Monotonicity, NullHandling, Stability};

/// The statistics of a scalar function call, possibly simplifying it.
#[allow(clippy::unnecessary_wraps)] // callbacks may bind replacement functions
pub(super) fn propagate_scalar_function(
    propagator: &mut StatisticsPropagator<'_>,
    expression: &mut Expression,
    child_stats: &[BaseStatistics],
) -> Result<Option<BaseStatistics>> {
    if let Some(stats) = propagate_constant_inputs(propagator, expression, child_stats) {
        return Ok(Some(stats));
    }
    let ExpressionKind::Function(function) = &expression.kind else {
        return Ok(None);
    };
    let string_stats = super::string_functions::propagate(expression, child_stats).or_else(|| {
        let [child] = child_stats else {
            return None;
        };
        super::scalar_bounds::string_unary(&function.function.name, &expression.return_type, child)
    });
    if let (Some(stats), Some(child)) = (string_stats, child_stats.first()) {
        // Preserve the existing ASCII fast path for length and case conversion.
        if child.string().is_some_and(|s| !s.has_unicode)
            && let ExpressionKind::Function(call) = &mut expression.kind
            && let Some(kernel) = call.function.ascii_kernel.take()
        {
            call.function.kernel = kernel;
        }
        // `RepeatStringStats`: every result fits into a string.
        if let ExpressionKind::Function(call) = &mut expression.kind
            && call.function.name == "repeat"
        {
            call.function.errors = roastedduck_function::FunctionErrors::CannotError;
        }
        return Ok(Some(stats));
    }
    if let Some(result) =
        super::nested::propagate(&function.function.name, &expression.return_type, child_stats)
    {
        return Ok(Some(result));
    }
    match &*function.function.name {
        b"st_geomfromwkb" if expression.return_type.id() == LogicalTypeId::Geometry => Ok(child_stats
            .first()
            .and_then(|child| super::geometry::from_wkb(child, &expression.return_type))),
        b"vertex_extract" if expression.return_type == LogicalType::DOUBLE => {
            Ok(super::geometry::vertex_extract(expression, child_stats))
        }
        b"least" | b"greatest" => Ok(super::scalar_bounds::least_greatest(
            &expression.return_type,
            child_stats,
            &*function.function.name == b"least",
        )),
        // ArrayGenericFoldStats: NULL arrays propagate NULL, but NULL
        // elements of an otherwise valid array raise an error.
        b"array_distance"
        | b"array_cosine_distance"
        | b"array_cosine_similarity"
        | b"array_inner_product"
        | b"array_dot_product"
        | b"array_negative_inner_product"
        | b"array_negative_dot_product"
            if child_stats.len() == 2 =>
        {
            let mut stats = BaseStatistics::create_unknown(expression.return_type.clone());
            stats.set_validity(
                child_stats.iter().any(BaseStatistics::can_have_null),
                child_stats.iter().all(BaseStatistics::can_have_no_null),
            );
            if child_stats
                .iter()
                .all(|stats| stats.child().is_some_and(|child| !child.can_have_null()))
                && let ExpressionKind::Function(call) = &mut expression.kind
            {
                call.function.errors = roastedduck_function::FunctionErrors::CannotError;
            }
            Ok(Some(stats))
        }
        b"+" | b"-"
            if expression.return_type.id() == LogicalTypeId::Date
                && child_stats.len() == 2
                && matches!(
                    (
                        function.children[0].return_type.id(),
                        function.children[1].return_type.id()
                    ),
                    (LogicalTypeId::Integer, LogicalTypeId::Date)
                        | (LogicalTypeId::Date, LogicalTypeId::Integer)
                ) =>
        {
            let reverse = (&*function.function.name == b"-").then_some(1);
            Ok(monotone_bounds(
                propagator,
                expression,
                child_stats,
                reverse,
                false,
            ))
        }
        b"date_diff" | b"datediff" | b"date_sub" | b"datesub"
            if child_stats.len() == 3
                && function.children[0].as_constant().is_some()
                && (!matches!(
                    function.children[1].return_type.id(),
                    LogicalTypeId::TimestampTz | LogicalTypeId::TimestampTzNs
                ) || !function.function.argument_monotonicity.is_empty()) =>
        {
            Ok(monotone_bounds(
                propagator,
                expression,
                child_stats,
                Some(1),
                true,
            ))
        }
        b"last_day"
            if child_stats.len() == 1
                && temporal_infinities(function.children[0].return_type.id()).is_some() =>
        {
            Ok(monotone_bounds(propagator, expression, child_stats, None, true))
        }
        b"+" | b"-" | b"*" | b"/" | b"//" if child_stats.len() == 2 => {
            Ok(propagate_arithmetic(expression, child_stats))
        }
        b"%" | b"mod" if child_stats.len() == 2 => {
            let settings = DivisionSettings::from_client(propagator.optimizer.context());
            Ok(propagate_modulo(&expression.return_type, child_stats, settings))
        }
        b"isnan" if child_stats.len() == 1 => {
            let child = &child_stats[0];
            // NaN sorts last. A finite or infinite numeric maximum rules
            // it out, but a nullable input still has to produce NULL.
            if !has_min_max(child) || numeric_max(child).is_none_or(is_nan) {
                return Ok(None);
            }
            let mut stats = BaseStatistics::from_constant(&Value::boolean(false));
            stats.set_validity(child.can_have_null(), child.can_have_no_null());
            if !child.can_have_null() {
                *expression = Expression::constant(Value::boolean(false));
            }
            Ok(Some(stats))
        }
        b"-" if child_stats.len() == 1 && expression.return_type.is_numeric() => Ok(monotone_bounds(
            propagator,
            expression,
            child_stats,
            Some(0),
            false,
        )),
        b"ceil" | b"ceiling" | b"floor" | b"round" | b"round_even" | b"trunc" | b"sqrt" | b"cbrt"
        | b"sinh" | b"tanh" | b"asinh" | b"atan" | b"ln" | b"log" | b"log10" | b"log2" | b"degrees"
        | b"radians"
            if child_stats.len() == 1 && expression.return_type.is_numeric() =>
        {
            Ok(monotone_bounds(propagator, expression, child_stats, None, false))
        }
        b"abs" | b"@" if child_stats.len() == 1 => Ok(propagate_abs(expression, child_stats)),
        name if child_stats.len() == 1 && date_part_kind(name).is_some() => Ok(date_part_kind(name)
            .and_then(|kind| propagate_date_part(propagator, expression, kind, 0, child_stats))),
        // DuckDB binds `date_part('epoch' | 'julian', x)` as `epoch(x)` / `julian(x)`,
        // which have statistics.
        b"date_part" if child_stats.len() == 2 => {
            let specifier = function
                .children
                .first()
                .and_then(Expression::as_constant)
                .and_then(|value| value.as_str().map(str::to_lowercase));
            Ok(match specifier.as_deref() {
                Some("epoch" | "julian" | "jd") => propagate_date_part(
                    propagator,
                    expression,
                    DatePartKind::Monotonic { double: true },
                    1,
                    child_stats,
                ),
                _ => None,
            })
        }
        b"list_extract" | b"list_element" | b"array_extract"
            if child_stats.len() == 2
                && matches!(
                    child_stats[0].logical_type().id(),
                    LogicalTypeId::List | LogicalTypeId::Array
                ) =>
        {
            Ok(super::nested::extract(
                &child_stats[0],
                &child_stats[1],
                &expression.return_type,
            ))
        }
        b"power" | b"pow" | b"**" if child_stats.len() == 2 => {
            Ok(super::scalar_bounds::power(expression, &child_stats[0]))
        }
        b"struct_extract" | b"struct_extract_at" | b"array_extract" if child_stats.len() == 2 => {
            Ok(propagate_struct_extract(expression, &child_stats[0]))
        }
        b"variant_comparator"
            if child_stats.len() == 1 && expression.return_type.id() == LogicalTypeId::Blob =>
        {
            Ok(Some(propagate_variant_comparator(
                propagator,
                expression,
                &child_stats[0],
            )))
        }
        b"variant_extract" if child_stats.len() == 2 => {
            Ok(propagate_variant_extract(expression, &child_stats[0]))
        }
        b"date_trunc" if child_stats.len() == 2 => {
            Ok(propagate_date_trunc(propagator, expression, child_stats))
        }
        _ if function.function.ascii_kernel.is_some()
            && child_stats
                .first()
                .and_then(BaseStatistics::string)
                .is_some_and(|string| !string.has_unicode) =>
        {
            // The argument has no unicode: the ASCII kernel applies (`ILikePropagateStats`).
            if let ExpressionKind::Function(function) = &mut expression.kind
                && let Some(kernel) = function.function.ascii_kernel.take()
            {
                function.function.kernel = kernel;
            }
            Ok(None)
        }
        // `StructPackStats`: the fields have the statistics of the arguments; the struct
        // itself is never NULL.
        b"struct_concat" | b"struct_insert" | b"struct_update" if expression.return_type.is_struct() => {
            // These functions construct a new parent even when their inputs
            // have NULL fields or the original struct is itself NULL.
            let mut stats = BaseStatistics::create_unknown(expression.return_type.clone());
            stats.set_validity(false, true);
            Ok(Some(stats))
        }
        b"struct_pack" | b"row" => {
            let mut stats = BaseStatistics::create_unknown(expression.return_type.clone());
            stats.set_validity(false, true);
            if let Some(children) = stats.struct_children_mut() {
                for (child, argument) in children.iter_mut().zip(child_stats) {
                    child.clone_from(argument);
                }
            }
            Ok(Some(stats))
        }
        // `ListValueStats`: the elements have the merged statistics of the arguments; the
        // list itself is never NULL.
        b"list_value" | b"list_pack" => {
            let mut stats = BaseStatistics::create_empty(expression.return_type.clone());
            if let Some(child) = stats.child_mut() {
                for argument in child_stats {
                    child.merge(argument);
                }
            }
            stats.set_has_no_null_fast();
            Ok(Some(stats))
        }
        b"stats" => {
            // DuckDB 2.0.1's `StatsPropagateStats`: record the argument's statistics as
            // `ToStruct().CastAs(VARIANT)`.
            if let (Some(data), Some(stats)) = (
                function.bind_info.as_ref().and_then(|data| {
                    data.as_any()
                        .downcast_ref::<roastedduck_function::StatsBindData>()
                }),
                child_stats.first(),
            ) {
                *data
                    .stats
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    roastedduck_types::variant::encode_value(&stats.to_struct())?;
            }
            Ok(None)
        }
        // `PropagateMonotoneBounds` of the functions without a statistics callback.
        _ if child_stats.len() == 1
            && function.function.unary_monotonicity.is_some()
            && function.function.stability != Stability::Volatile
            && child_stats[0].numeric_min().is_some() =>
        {
            let decreasing = function.function.unary_monotonicity == Some(Monotonicity::NonIncreasing);
            Ok(monotone_bounds(
                propagator,
                expression,
                child_stats,
                decreasing.then_some(0),
                false,
            ))
        }
        _ => Ok(None),
    }
}

/// `PropagateConstantInputs`: a function or cast whose arguments each hold a single value, as their
/// statistics tell, returns a single value too.
pub(super) fn propagate_constant_inputs(
    propagator: &StatisticsPropagator<'_>,
    expression: &Expression,
    child_stats: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let children = match &expression.kind {
        // The arguments of a lambda are placeholders, not values.
        ExpressionKind::Function(function)
            if function.lambda.is_none() && function.function.stability != Stability::Volatile =>
        {
            function.children.as_slice()
        }
        ExpressionKind::Cast(cast) => std::slice::from_ref(&cast.child),
        _ => return None,
    };
    if children.is_empty() {
        return None;
    }
    let context = propagator.optimizer.context();
    let mut values = Vec::with_capacity(child_stats.len());
    for (child, stats) in children.iter().zip(child_stats) {
        values.push(if child.is_foldable() {
            try_evaluate_scalar(context, child)?
        } else {
            constant_bounds(stats)?
        });
    }
    let mut values = values.into_iter().map(Expression::constant);
    let mut call = expression.clone();
    match &mut call.kind {
        ExpressionKind::Function(function) => function.children = values.collect(),
        ExpressionKind::Cast(cast) => cast.child = values.next()?,
        _ => return None,
    }
    Some(BaseStatistics::from_constant(&try_evaluate_scalar(
        context, &call,
    )?))
}

/// `TryInferConstantBounds`: the only value `stats` allow. Bounds that compare equal need not
/// be the same value (`0.0` and `-0.0`, INTERVALs).
fn constant_bounds(stats: &BaseStatistics) -> Option<Value> {
    if !stats.can_have_no_null() {
        return stats
            .can_have_null()
            .then(|| Value::null(stats.logical_type().clone()));
    }
    if stats.can_have_null() {
        return None;
    }
    if let (Some(min), Some(max)) = (numeric_min(stats), numeric_max(stats)) {
        let inexact = match min {
            NumericValue::F32(value) => value == 0.0,
            NumericValue::F64(value) => value == 0.0,
            _ => stats.logical_type().physical_type() == PhysicalType::Interval,
        };
        return if inexact || greater(min, max) || greater(max, min) {
            None
        } else {
            stats.numeric_min()
        };
    }
    let bytes = stats.string()?.constant()?;
    match stats.logical_type().id() {
        LogicalTypeId::Blob => Some(Value::blob(bytes)),
        LogicalTypeId::Varchar => Some(
            Value::try_varchar(bytes)
                .ok()?
                .reinterpret(stats.logical_type().clone()),
        ),
        _ => None,
    }
}

/// How a date part function propagates statistics.
#[derive(Clone, Copy)]
enum DatePartKind {
    /// Monotonic in its input (`PropagateDatePartStatistics`): the part of the minimum
    /// and of the maximum; DOUBLE parts are typed DOUBLE.
    Monotonic { double: bool },
    /// Within fixed bounds (`PropagateSimpleDatePartStatistics`); `time` if TIME inputs
    /// propagate too.
    Bounded { min: i64, max: i64, time: bool },
}

/// The statistics behavior of the date part function `name` (DuckDB's
/// `PropagateStatistics` of each `DatePart` operator).
fn date_part_kind(name: impl AsRef<[u8]>) -> Option<DatePartKind> {
    use DatePartKind::{Bounded, Monotonic};
    let name = name.as_ref();
    let bounded = |min, max| Bounded {
        min,
        max,
        time: false,
    };
    let time = |min, max| Bounded { min, max, time: true };
    Some(match name {
        b"year" | b"decade" | b"century" | b"millennium" | b"isoyear" | b"yearweek" | b"epoch_ns"
        | b"epoch_us" | b"epoch_ms" => Monotonic { double: false },
        b"epoch" | b"julian" => Monotonic { double: true },
        b"month" => bounded(1, 12),
        b"day" | b"dayofmonth" => bounded(1, 31),
        b"quarter" => bounded(1, 4),
        b"dayofweek" | b"weekday" => bounded(0, 6),
        b"isodow" => bounded(1, 7),
        b"dayofyear" => bounded(1, 366),
        b"week" | b"weekofyear" => bounded(1, 53),
        b"era" => bounded(0, 1),
        b"timezone" | b"timezone_hour" | b"timezone_minute" => bounded(0, 0),
        b"nanosecond" => time(0, 59_999_999_999),
        b"microsecond" => time(0, 59_999_999),
        b"millisecond" => time(0, 59_999),
        b"second" | b"minute" => time(0, 59),
        b"hour" => time(0, 24),
        _ => return None,
    })
}

/// A temporal function can produce NULL at an infinity in the interior
/// of a range. Numeric endpoint evaluation would miss that possibility.
pub(super) fn contains_infinity(stats: &BaseStatistics) -> bool {
    let Some(infinities) = temporal_infinities(stats.logical_type().id()) else {
        return false;
    };
    let (Some(min), Some(max)) = (numeric_min(stats), numeric_max(stats)) else {
        return true;
    };
    infinities
        .into_iter()
        .any(|v| !greater(min, v) && !greater(v, max))
}

/// Evaluate the corners of a bound call whose argument directions are
/// known. For date differences the starting value is non-increasing.
fn monotone_bounds(
    propagator: &StatisticsPropagator<'_>,
    expression: &Expression,
    stats: &[BaseStatistics],
    decreasing: Option<usize>,
    finite_only: bool,
) -> Option<BaseStatistics> {
    // A function that handles NULL itself may return it for other values too.
    let mut nullable = matches!(&expression.kind, ExpressionKind::Function(call)
        if call.function.null_handling == NullHandling::Special);
    let mut small = expression.clone();
    let mut large = expression.clone();
    let (ExpressionKind::Function(lo), ExpressionKind::Function(hi)) = (&mut small.kind, &mut large.kind)
    else {
        return None;
    };
    for (i, child) in stats.iter().enumerate() {
        if lo.children[i].as_constant().is_some() {
            continue;
        }
        if (finite_only && contains_infinity(child)) || !has_min_max(child) {
            return None;
        }
        nullable |= child.can_have_null();
        let mut low = child.numeric_min()?;
        let mut high = child.numeric_max()?;
        if low.logical_type() != &lo.children[i].return_type {
            return None;
        }
        if decreasing == Some(i) {
            std::mem::swap(&mut low, &mut high);
        }
        lo.children[i] = Expression::constant(low);
        hi.children[i] = Expression::constant(high);
    }
    let low = numeric_value(&try_evaluate_scalar(propagator.optimizer.context(), &small)?)?;
    let high = numeric_value(&try_evaluate_scalar(propagator.optimizer.context(), &large)?)?;
    if is_nan(low) || is_nan(high) || greater(low, high) {
        return None;
    }
    let mut result = BaseStatistics::create_empty(expression.return_type.clone());
    result.set_validity(nullable, true);
    set_min(&mut result, Some(low));
    set_max(&mut result, Some(high));
    Some(result)
}

/// Periodic date parts are monotone only inside the same parent period.
/// Use absolute buckets (including the date), with floor division for
/// timestamps before 1970. ISO weeks belong to the year of their Thursday.
pub(super) fn same_period(part: &[u8], low: &Value, high: &Value) -> bool {
    use roastedduck_types::{Date, Interval};
    let date = |value: &Value| match value.logical_type().id() {
        LogicalTypeId::Date => value.as_date(),
        LogicalTypeId::Timestamp => Some(value.as_timestamp()?.to_date()),
        _ => None,
    };
    let iso = |day: Date| {
        let shifted = i64::from(day.0) + 3;
        let thursday = shifted - shifted.rem_euclid(7);
        Some(Date(i32::try_from(thursday).ok()?).year())
    };
    let bucket = |v: &Value| {
        if !matches!(
            v.logical_type().id(),
            LogicalTypeId::Timestamp | LogicalTypeId::Time
        ) {
            return None;
        }
        let unit = match part {
            b"hour" => Interval::MICROS_PER_DAY,
            b"minute" => Interval::MICROS_PER_HOUR,
            b"second" | b"millisecond" | b"microsecond" | b"nanosecond" => Interval::MICROS_PER_MINUTE,
            _ => return None,
        };
        Some(v.as_i64()?.div_euclid(unit))
    };
    if let (Some(a), Some(b)) = (date(low), date(high)) {
        match part {
            b"month" | b"quarter" | b"dayofyear" => return a.year() == b.year(),
            b"day" | b"dayofmonth" => {
                let (y, m, _) = a.to_ymd();
                let (y2, m2, _) = b.to_ymd();
                return (y, m) == (y2, m2);
            }
            b"week" | b"weekofyear" => return iso(a).is_some_and(|year| Some(year) == iso(b)),
            _ => {}
        }
    }
    bucket(low).is_some_and(|value| Some(value) == bucket(high))
}

/// DuckDB's date part statistics callbacks, for DATE and TIMESTAMP (and, for time
/// parts, TIME) inputs with finite bounds; the input is argument `input_index`.
fn propagate_date_part(
    propagator: &StatisticsPropagator<'_>,
    expression: &Expression,
    kind: DatePartKind,
    input_index: usize,
    child_stats: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return None;
    };
    let child = child_stats.get(input_index)?;
    let input = function.children.get(input_index)?;
    // `EpochOperator::PropagateStatistics<dtime_t>`: the seconds of a day.
    if matches!(kind, DatePartKind::Monotonic { double: true })
        && input.return_type.id() == LogicalTypeId::Time
    {
        let mut result = BaseStatistics::create_empty(LogicalType::DOUBLE);
        set_min(&mut result, Some(NumericValue::F64(0.0)));
        set_max(&mut result, Some(NumericValue::F64(86_400.0)));
        result.set_validity(child.can_have_null(), child.can_have_no_null());
        return Some(result);
    }
    let temporal = matches!(
        input.return_type.id(),
        LogicalTypeId::Date | LogicalTypeId::Timestamp
    );
    if !temporal
        && temporal_infinities(input.return_type.id()).is_some()
        && matches!(
            &*function.function.name,
            b"epoch_ns" | b"epoch_us" | b"epoch_ms" | b"epoch"
        )
    {
        return monotone_bounds(propagator, expression, child_stats, None, true);
    }
    let time = matches!(
        input.return_type.id(),
        LogicalTypeId::Time | LogicalTypeId::TimeNs | LogicalTypeId::TimeTz
    );
    if !(temporal || (time && matches!(kind, DatePartKind::Bounded { time: true, .. }))) {
        return None;
    }
    if !has_min_max(child) {
        return None;
    }
    let (min, max) = (numeric_min(child)?, numeric_max(child)?);
    if greater(min, max) || contains_infinity(child) {
        return None;
    }
    let kind = if matches!(kind, DatePartKind::Bounded { .. })
        && same_period(
            &function.function.name,
            &child.numeric_min()?,
            &child.numeric_max()?,
        ) {
        DatePartKind::Monotonic { double: false }
    } else {
        kind
    };
    let mut result = match kind {
        DatePartKind::Bounded { min, max, .. } => {
            let mut stats = BaseStatistics::create_empty(LogicalType::BIGINT);
            set_min(&mut stats, Some(NumericValue::I64(min)));
            set_max(&mut stats, Some(NumericValue::I64(max)));
            stats
        }
        DatePartKind::Monotonic { double } => {
            let part = |bound: NumericValue| {
                let mut call = expression.clone();
                if let ExpressionKind::Function(call) = &mut call.kind
                    && let Some(argument) = call.children.get_mut(input_index)
                {
                    *argument = Expression::constant(bound.to_value(&input.return_type));
                }
                try_evaluate_scalar(propagator.optimizer.context(), &call).and_then(|value| {
                    let target = if double {
                        LogicalType::DOUBLE
                    } else {
                        LogicalType::BIGINT
                    };
                    value.default_cast_as(&target).ok()
                })
            };
            let (min_part, max_part) = (part(min)?, part(max)?);
            let stats_type = if double {
                LogicalType::DOUBLE
            } else {
                LogicalType::BIGINT
            };
            let mut stats = BaseStatistics::create_empty(stats_type);
            let (mut low, mut high) = (numeric_value(&min_part)?, numeric_value(&max_part)?);
            if &*function.function.name == b"yearweek" && min_part.as_i64()? < 0 {
                // Week numbers are subtracted in ISO years <= 0. The
                // year is monotone even where the combined number falls.
                low = NumericValue::I64(min_part.as_i64()? / 100 * 100 - 53);
                high = NumericValue::I64(max_part.as_i64()? / 100 * 100 + 53);
            }
            set_min(&mut stats, Some(low));
            set_max(&mut stats, Some(high));
            stats
        }
    };
    // `CopyValidity`.
    result.set_validity(child.can_have_null(), child.can_have_no_null());
    Some(result)
}

/// DuckDB's `PropagateStructExtractStats`: the statistics of the field a key extract
/// (`struct_extract(s, 'name')`, also bound for `s['name']`) reads.
pub(super) fn propagate_struct_extract(
    expression: &Expression,
    input: &BaseStatistics,
) -> Option<BaseStatistics> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return None;
    };
    // The binder has resolved both names and one-based positions.
    // The original key argument may still be wrapped in a cast.
    let index = function
        .bind_info
        .as_ref()?
        .as_any()
        .downcast_ref::<roastedduck_function::StructExtractBindData>()?
        .0;
    let mut result = input.struct_children()?.get(index)?.clone();
    if input.can_have_null() {
        result.set_has_null();
    }
    Some(result)
}

/// Convert a VARCHAR prefix to a valid bound before passing it to the
/// comparator. For the upper bound, complete a split code point with the
/// largest continuation bytes and advance to the next Unicode scalar.
fn variant_string_bound(bytes: &[u8], truncated: bool, upper: bool) -> Option<Value> {
    if !truncated {
        return Value::try_varchar(bytes).ok();
    }
    let mut text = match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(error) if error.error_len().is_none() => {
            let start = error.valid_up_to();
            let prefix = std::str::from_utf8(&bytes[..start]).ok()?;
            if !upper {
                return Some(Value::varchar(format!("{prefix}\0")));
            }
            let mut suffix = bytes[start..].to_vec();
            let width = match suffix[0] {
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => return None,
            };
            suffix.resize(width, 0xbf);
            let mut text = prefix.to_owned();
            // If the completed character is out of range, advance the
            // preceding scalar instead.
            if let Ok(last) = std::str::from_utf8(&suffix) {
                text.push_str(last);
            }
            text
        }
        Err(_) => return None,
    };
    if !upper {
        return Some(Value::varchar(text));
    }
    while let Some(last) = text.pop() {
        let next = if last == '\u{d7ff}' {
            0xe000
        } else {
            u32::from(last) + 1
        };
        if let Some(next) = char::from_u32(next) {
            text.push(next);
            return Some(Value::varchar(text));
        }
    }
    None
}

/// `VariantComparatorStats` only derives bounds for a single fully shredded
/// primitive. Encode them with the bound comparator itself so the optimizer
/// uses the runtime type rank and ordering, and keep SQL validity unknown.
fn propagate_variant_comparator(
    propagator: &StatisticsPropagator<'_>,
    expression: &Expression,
    input: &BaseStatistics,
) -> BaseStatistics {
    use roastedduck_storage::statistics::{StringStatsType, typed_stats};
    let mut result = BaseStatistics::create_unknown(expression.return_type.clone());
    let Some(level) = input
        .variant()
        .and_then(|stats| stats.shredded_stats())
        .filter(|stats| is_fully_shredded(stats))
    else {
        return result;
    };
    let typed = typed_stats(level);
    let ty = typed.logical_type();
    if ty.is_nested() {
        return result;
    }
    let encode = |upper: bool| -> Option<Value> {
        let bound = if ty.id() == LogicalTypeId::Varchar {
            let stats = typed.string()?;
            let (bytes, kind) = if upper {
                (stats.max()?, stats.max_type())
            } else {
                (stats.min()?, stats.min_type())
            };
            variant_string_bound(bytes, kind == StringStatsType::TruncatedStats, upper)?
        } else {
            let number = if upper {
                numeric_max(typed)?
            } else {
                numeric_min(typed)?
            };
            number.to_value(ty)
        };
        let variant = roastedduck_types::variant::encode_value(&bound).ok()??;
        let mut call = expression.clone();
        let ExpressionKind::Function(function) = &mut call.kind else {
            return None;
        };
        function.children[0] = Expression::constant(variant);
        try_evaluate_scalar(propagator.optimizer.context(), &call)
    };
    if let Some(output) = result.string_mut() {
        if let Some(key) = encode(false)
            && let Some(bytes) = key.as_bytes()
        {
            output.set_min(bytes, StringStatsType::TruncatedStats);
        }
        if let Some(key) = encode(true)
            && let Some(bytes) = key.as_bytes()
        {
            output.set_max(bytes, StringStatsType::TruncatedStats);
        }
    }
    result
}

/// DuckDB's `VariantExtractPropagateStats`: the statistics of the field (by name) or
/// element (by 1-based index) of a fully shredded VARIANT, when that is fully shredded too.
pub(super) fn propagate_variant_extract(
    expression: &Expression,
    variant_stats: &BaseStatistics,
) -> Option<BaseStatistics> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return None;
    };
    let path = function.children.get(1)?.as_constant()?;
    let component = match path.logical_type().id() {
        LogicalTypeId::Varchar => VariantPathComponent::Key(path.as_bytes()?.into()),
        _ => VariantPathComponent::Index(path.as_u32()?.checked_sub(1)?),
    };
    let variant = variant_stats.variant()?;
    if !variant.is_shredded() {
        return None;
    }
    let shredded = variant.shredded_stats()?;
    if !is_fully_shredded(shredded) {
        return None;
    }
    let field = find_child_stats(shredded, &component)?;
    if !is_fully_shredded(field) {
        return None;
    }
    let mut result = variant_stats.wrap_extracted_field_as_variant(field);
    if matches!(component, VariantPathComponent::Index(_)) {
        // Element statistics do not account for NULLs from out-of-bounds array indexes.
        result.set_has_null();
    }
    Some(result)
}

/// DuckDB's `DateTruncStatistics`: `date_trunc(part, x)` over a DATE or TIMESTAMP with a
/// constant part (the callback `DateTruncBind` installs) is monotonic, so truncating the
/// input's bounds bounds the result; infinite bounds pass through the function's cast.
fn propagate_date_trunc(
    propagator: &StatisticsPropagator<'_>,
    expression: &Expression,
    child_stats: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return None;
    };
    let [part_stats, child] = child_stats else {
        return None;
    };
    let [part, input] = function.children.as_slice() else {
        return None;
    };
    if part.as_constant().is_none_or(Value::is_null)
        || !matches!(
            input.return_type.id(),
            LogicalTypeId::Date | LogicalTypeId::Timestamp
        )
        || !has_min_max(child)
    {
        return None;
    }
    let (min, max) = (numeric_min(child)?, numeric_max(child)?);
    if greater(min, max) {
        return None;
    }
    let truncate = |bound: NumericValue| {
        let mut call = expression.clone();
        if let ExpressionKind::Function(call) = &mut call.kind
            && let Some(argument) = call.children.get_mut(1)
        {
            *argument = Expression::constant(bound.to_value(&input.return_type));
        }
        try_evaluate_scalar(propagator.optimizer.context(), &call)
    };
    let mut low = numeric_value(&truncate(min)?)?;
    let mut high = numeric_value(&truncate(max)?)?;
    if greater(low, high) {
        std::mem::swap(&mut low, &mut high);
    }
    // Unlike date parts, date_trunc preserves infinities. Keep the
    // ordinary bounds and include a negative infinity between them.
    if let Some([negative, _]) = temporal_infinities(input.return_type.id())
        && greater(negative, min)
        && greater(max, negative)
    {
        let bound = numeric_value(&truncate(negative)?)?;
        if greater(low, bound) {
            low = bound;
        }
        if greater(bound, high) {
            high = bound;
        }
    }
    let mut result = BaseStatistics::create_empty(expression.return_type.clone());
    set_min(&mut result, Some(low));
    set_max(&mut result, Some(high));
    // `CombineValidity`.
    result.set_validity(
        part_stats.can_have_null() || child.can_have_null(),
        part_stats.can_have_no_null() || child.can_have_no_null(),
    );
    Some(result)
}

/// Bind data marking an aggregate bound without DuckDB's statistics callback (e.g. the
/// `CountFunctionBase` COUNT the sum rewriter adds).
#[derive(Debug)]
pub struct WithoutStatistics;

impl roastedduck_function::FunctionData for WithoutStatistics {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    /// DuckDB has no bind data here (the missing statistics callback is not part of
    /// `AggregateFunction::operator==`), so such aggregates are equal to each other and
    /// `CommonAggregateOptimizer` computes them once.
    fn equals(&self, other: &dyn roastedduck_function::FunctionData) -> bool {
        other.as_any().is::<Self>()
    }
}

/// The statistics of an aggregate, possibly simplifying it.
pub(super) fn propagate_aggregate_function(
    propagator: &mut StatisticsPropagator<'_>,
    expression: &mut Expression,
    child_stats: &[BaseStatistics],
) -> Result<Option<BaseStatistics>> {
    // Window aggregates use the same statistics callbacks. Keep the
    // rewritten function, bind data and arguments together in both cases.
    let (function, bind_info, children, distinct) = match &mut expression.kind {
        ExpressionKind::Aggregate(call) => {
            let distinct = call.is_distinct();
            (
                &mut call.function,
                &mut call.bind_info,
                &mut call.children,
                distinct,
            )
        }
        ExpressionKind::Window(window) => {
            let Some(function) = &mut window.aggregate else {
                return Ok(None);
            };
            (
                function,
                &mut window.bind_info,
                &mut window.children,
                window.distinct,
            )
        }
        _ => return Ok(None),
    };
    // 2.0.1 `SetStateExport`: an exported state has no statistics callback (the count and
    // sum rewrites below are those callbacks).
    if function.return_type.is_aggregate_state() {
        return Ok(None);
    }
    // The aggregate's own statistics callback may update its bind data.
    if let Some(statistics) = function.statistics.clone() {
        let bounds: Vec<Option<(Value, Value)>> = child_stats
            .iter()
            .map(|stats| Some((stats.numeric_min()?, stats.numeric_max()?)))
            .collect();
        if let Some(updated) = statistics(bind_info.as_ref(), &bounds) {
            *bind_info = Some(updated);
        }
    }
    // DuckDB's `CountPropagateStats`: COUNT of a column without NULLs is COUNT(*).
    let without_statistics = bind_info
        .as_ref()
        .is_some_and(|data| data.as_any().is::<WithoutStatistics>());
    if &*function.name == "count"
        && !without_statistics
        && children.len() == 1
        && !distinct
        && child_stats.first().is_some_and(|stats| !stats.can_have_null())
    {
        let count_star = bind_aggregate_function(propagator.optimizer.context(), "count_star", Vec::new())?;
        if let ExpressionKind::Aggregate(count_star) = count_star.kind {
            *function = count_star.function;
            *bind_info = count_star.bind_info;
            children.clear();
            propagator.removed_expressions = true;
        }
    }
    // DuckDB's `SumPropagateStats`: a sum of 32/64-bit integers that cannot leave the
    // BIGINT range is summed in 64 bits.
    let Some(input) = child_stats.first() else {
        return Ok(None);
    };
    if &*function.name == "sum"
        && let Some(rows) = propagator.node_stats.and_then(|stats| stats.max_cardinality)
    {
        let bounds = sum_bounds(input, &function.return_type, rows);
        if let Some(argument) = sum_no_overflow_argument(input, rows) {
            // The sum keeps its result type, including a DECIMAL's logical scale.
            let return_type = function.return_type.clone();
            *function = sum_no_overflow(propagator, &argument)?;
            function.return_type = return_type;
        }
        return Ok(bounds);
    }
    if matches!(
        function.name.as_bytes(),
        b"min"
            | b"max"
            | b"first"
            | b"last"
            | b"any_value"
            | b"arg_min"
            | b"arg_max"
            | b"arg_min_null"
            | b"arg_max_null"
            | b"mode"
            | b"median"
            | b"quantile_cont"
            | b"quantile_disc"
    ) {
        // A group may be empty after filtering or contain only NULLs.
        // Its result remains in the input range, but additive measures
        // like total string length no longer describe the output.
        let mut stats = if input.logical_type() == &function.return_type {
            input.clone()
        } else if input.logical_type().is_integral() && function.return_type == LogicalType::DOUBLE {
            let Some(bounds) = try_propagate_cast(input, input.logical_type(), &function.return_type) else {
                return Ok(None);
            };
            bounds
        } else {
            return Ok(None);
        };
        stats.set_has_null();
        stats.reset_additive_statistics();
        return Ok(Some(stats));
    }
    Ok(None)
}

/// A non-NULL sum includes between one and the maximum number of
/// inputs. Only negative lower bounds and positive upper bounds grow
/// with group size. Decline if even a potential sum overflows.
fn sum_bounds(input: &BaseStatistics, result: &LogicalType, rows: u64) -> Option<BaseStatistics> {
    if result.id() != LogicalTypeId::HugeInt || rows == 0 {
        return None;
    }
    let integer = |value: NumericValue| match value {
        NumericValue::Bool(bit) => Some(i128::from(bit)),
        _ => super::arithmetic::integer(value),
    };
    let low = integer(numeric_min(input)?)?;
    let high = integer(numeric_max(input)?)?;
    if low > high {
        return None;
    }
    let rows = i128::from(rows);
    let mut bounds = BaseStatistics::create_unknown(result.clone());
    set_min(
        &mut bounds,
        Some(NumericValue::I128(low.min(low.checked_mul(rows)?))),
    );
    set_max(
        &mut bounds,
        Some(NumericValue::I128(high.max(high.checked_mul(rows)?))),
    );
    Some(bounds)
}

/// The argument type of the `sum_no_overflow` overload replacing a sum over values with
/// statistics `stats` and at most `max_cardinality` rows, if the sum fits in a BIGINT.
fn sum_no_overflow_argument(stats: &BaseStatistics, max_cardinality: u64) -> Option<LogicalType> {
    let numeric = stats.numeric().filter(|numeric| numeric.has_min_max())?;
    let (min, max, argument) = match (numeric.min?, numeric.max?) {
        (NumericValue::I32(min), NumericValue::I32(max)) => {
            (i128::from(min), i128::from(max), LogicalType::INTEGER)
        }
        (NumericValue::I64(min), NumericValue::I64(max)) => {
            (i128::from(min), i128::from(max), LogicalType::BIGINT)
        }
        _ => return None,
    };
    let rows = i128::from(max_cardinality);
    let max_sum_negative = min.checked_mul(rows)?;
    let max_sum_positive = max.checked_mul(rows)?;
    (max_sum_positive < i128::from(i64::MAX) && max_sum_negative > i128::from(i64::MIN)).then_some(argument)
}

/// The `sum_no_overflow` overload for `argument` (DuckDB's `GetSumAggregateNoOverflow`;
/// it refuses to bind from SQL).
fn sum_no_overflow(
    propagator: &StatisticsPropagator<'_>,
    argument: &LogicalType,
) -> Result<roastedduck_function::AggregateFunction> {
    let entry = propagator
        .optimizer
        .context()
        .get_entry(
            "system",
            &roastedduck_ast::SchemaKey::main(),
            roastedduck_catalog::CatalogType::AggregateFunction,
            "sum_no_overflow",
            true,
        )?
        .ok_or_else(|| roastedduck_common::Error::internal("aggregate function sum_no_overflow not found"))?;
    let roastedduck_catalog::EntryKind::AggregateFunction(functions) = &entry.entry.kind else {
        return Err(roastedduck_common::Error::internal(
            "sum_no_overflow is not an aggregate function",
        ));
    };
    let mut function = functions
        .functions
        .iter()
        .find(|function| function.arguments.as_slice() == std::slice::from_ref(argument))
        .cloned()
        .ok_or_else(|| {
            roastedduck_common::Error::internal("Unsupported internal type for sum_no_overflow")
        })?;
    // The function object itself, not its catalog entry's.
    function.clear_catalog_entry();
    Ok(function)
}

#[cfg(test)]
mod variant_bound_tests {
    use super::variant_string_bound;

    #[test]
    fn truncated_utf8_bounds_contain_all_extensions() {
        for text in ["a,", "az", "éclair", "ñ漢🦆", "a\u{d7ff}", "a\u{10ffff}"] {
            for cut in 1..=text.len() {
                let bytes = &text.as_bytes()[..cut];
                let lower = variant_string_bound(bytes, true, false).unwrap();
                assert!(lower.as_bytes().unwrap() <= text.as_bytes());
                if let Some(upper) = variant_string_bound(bytes, true, true) {
                    assert!(upper.as_bytes().unwrap() > text.as_bytes());
                }
            }
        }
        assert!(variant_string_bound("\u{10ffff}".as_bytes(), true, true).is_none());
    }
}
