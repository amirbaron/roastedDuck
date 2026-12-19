//! The statistics callbacks of functions (DuckDB's `FunctionStatisticsInput` callbacks,
//! e.g. `PropagateNumericStats`, `PropagateAbsStats`, `CountPropagateStats`), selected
//! by the bound function's name and signature.

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_function::{FunctionState, ScalarKernel};
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_storage::statistics::{BaseStatistics, NumericValue, find_child_stats, is_fully_shredded};
use roastedduck_types::kernels::binary;
use roastedduck_types::variant::VariantPathComponent;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, PhysicalType, Value, Vector};

use super::{
    StatisticsPropagator, greater, has_min_max, numeric_max, numeric_min, numeric_value, set_max, set_min,
};
use crate::expression_util::try_evaluate_scalar;
use crate::optimizer::bind_aggregate_function;
use roastedduck_function::cast::ValueCast;

/// The statistics of a scalar function call, possibly simplifying it.
#[allow(clippy::unnecessary_wraps)] // callbacks may bind replacement functions
pub(super) fn propagate_scalar_function(
    propagator: &mut StatisticsPropagator<'_>,
    expression: &mut Expression,
    child_stats: &[BaseStatistics],
) -> Result<Option<BaseStatistics>> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return Ok(None);
    };
    match &*function.function.name {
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
            if child_stats.len() == 3 && function.children[0].as_constant().is_some() =>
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
                && super::temporal_infinities(function.children[0].return_type.id()).is_some() =>
        {
            Ok(monotone_bounds(propagator, expression, child_stats, None, true))
        }
        b"+" | b"-" | b"*" | b"/" | b"//" if child_stats.len() == 2 => {
            Ok(propagate_arithmetic(expression, child_stats))
        }
        b"isnan" if child_stats.len() == 1 => {
            let child = &child_stats[0];
            // NaN sorts last. A finite or infinite numeric maximum rules
            // it out, but a nullable input still has to produce NULL.
            if !has_min_max(child)
                || !matches!(numeric_max(child),Some(NumericValue::F32(n)) if !n.is_nan())
                    && !matches!(numeric_max(child),Some(NumericValue::F64(n)) if !n.is_nan())
            {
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
        // `ListExtractStats`: an element of the list, or NULL out of range.
        b"list_extract" | b"list_element" | b"array_extract"
            if child_stats.len() == 2
                && function
                    .children
                    .first()
                    .is_some_and(|list| list.return_type.id() == LogicalTypeId::List) =>
        {
            Ok(child_stats[0].child().cloned().map(|mut element| {
                element.set_has_null();
                element
            }))
        }
        b"struct_extract" | b"array_extract" if child_stats.len() == 2 => {
            Ok(propagate_struct_extract(expression, child_stats))
        }
        b"variant_extract" if child_stats.len() == 2 => {
            Ok(propagate_variant_extract(expression, child_stats))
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
        _ => Ok(None),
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
        b"week" | b"weekofyear" => bounded(1, 54),
        b"era" => bounded(0, 1),
        b"timezone" | b"timezone_hour" | b"timezone_minute" => bounded(0, 0),
        b"nanosecond" => time(0, 60_000_000_000),
        b"microsecond" => time(0, 60_000_000),
        b"millisecond" => time(0, 60_000),
        b"second" | b"minute" => time(0, 60),
        b"hour" => time(0, 24),
        _ => return None,
    })
}

/// A temporal function can produce NULL at an infinity in the interior
/// of a range. Numeric endpoint evaluation would miss that possibility.
fn contains_infinity(stats: &BaseStatistics) -> bool {
    let Some(infinities) = super::temporal_infinities(stats.logical_type().id()) else {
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
    let mut nullable = false;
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
        && super::temporal_infinities(input.return_type.id()).is_some()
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
fn propagate_struct_extract(
    expression: &Expression,
    child_stats: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return None;
    };
    let [input, key] = function.children.as_slice() else {
        return None;
    };
    if function.function.arguments.get(1)?.id() != LogicalTypeId::Varchar {
        return None;
    }
    let key = key.as_constant()?.as_bytes()?;
    let index = input
        .return_type
        .struct_children()?
        .iter()
        .position(|(name, _)| name.eq_ignore_ascii_case(key))?;
    child_stats.first()?.struct_children()?.get(index).cloned()
}

/// DuckDB's `VariantExtractPropagateStats`: the statistics of the field (by name) or
/// element (by 1-based index) of a fully shredded VARIANT, when that is fully shredded too.
fn propagate_variant_extract(
    expression: &Expression,
    child_stats: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let ExpressionKind::Function(function) = &expression.kind else {
        return None;
    };
    let path = function.children.get(1)?.as_constant()?;
    let component = match path.logical_type().id() {
        LogicalTypeId::Varchar => VariantPathComponent::Key(path.as_bytes()?.into()),
        _ => VariantPathComponent::Index(path.as_u32()?.checked_sub(1)?),
    };
    let variant_stats = child_stats.first()?;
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
    if let Some([negative, _]) = super::temporal_infinities(input.return_type.id())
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
    if &*function.name == "sum"
        && let Some(max_cardinality) = propagator.node_stats.and_then(|stats| stats.max_cardinality)
        && let Some(stats) = child_stats.first()
        && let Some(argument) = sum_no_overflow_argument(stats, max_cardinality)
    {
        // The sum keeps its result type (DECIMAL sums store their HUGEINT as a DECIMAL).
        let return_type = function.return_type.clone();
        *function = sum_no_overflow(propagator, &argument)?;
        function.return_type = return_type;
    }
    Ok(None)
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

/// The value of an integer bound.
fn integer(value: NumericValue) -> Option<i128> {
    match value {
        NumericValue::I8(v) => Some(i128::from(v)),
        NumericValue::I16(v) => Some(i128::from(v)),
        NumericValue::I32(v) => Some(i128::from(v)),
        NumericValue::I64(v) => Some(i128::from(v)),
        NumericValue::I128(v) => Some(v),
        _ => None,
    }
}

/// The bound of a value of `physical` type, if it fits in `range`.
fn bound(physical: PhysicalType, range: (i128, i128), value: i128) -> Option<NumericValue> {
    if value < range.0 || value > range.1 {
        return None;
    }
    Some(match physical {
        PhysicalType::Int8 => NumericValue::I8(i8::try_from(value).ok()?),
        PhysicalType::Int16 => NumericValue::I16(i16::try_from(value).ok()?),
        PhysicalType::Int32 => NumericValue::I32(i32::try_from(value).ok()?),
        PhysicalType::Int64 => NumericValue::I64(i64::try_from(value).ok()?),
        PhysicalType::Int128 => NumericValue::I128(value),
        _ => return None,
    })
}

/// The range of results the arithmetic of `ty` accepts without an overflow error:
/// the physical type's range, or for decimals the values of its maximum width
/// (DuckDB's `TryDecimalAdd`/`TryDecimalMultiply` bounds).
fn result_range(ty: &LogicalType) -> Option<(PhysicalType, (i128, i128))> {
    let physical = ty.physical_type();
    let range = match (ty.id(), physical) {
        (LogicalTypeId::Decimal, PhysicalType::Int16) => (-9999, 9999),
        (LogicalTypeId::Decimal, PhysicalType::Int32) => (-999_999_999, 999_999_999),
        (LogicalTypeId::Decimal, PhysicalType::Int64) => (-999_999_999_999_999_999, 999_999_999_999_999_999),
        (LogicalTypeId::Decimal, PhysicalType::Int128) => {
            let max = 10_i128.pow(38) - 1;
            (-max, max)
        }
        (LogicalTypeId::Decimal, _) => return None,
        (_, PhysicalType::Int8) => (i128::from(i8::MIN), i128::from(i8::MAX)),
        (_, PhysicalType::Int16) => (i128::from(i16::MIN), i128::from(i16::MAX)),
        (_, PhysicalType::Int32) => (i128::from(i32::MIN), i128::from(i32::MAX)),
        (_, PhysicalType::Int64) => (i128::from(i64::MIN), i128::from(i64::MAX)),
        _ => return None,
    };
    Some((physical, range))
}

/// Sets the range of `result`, unknown without `bounds`.
fn set_bounds(
    result: &mut BaseStatistics,
    physical: PhysicalType,
    range: (i128, i128),
    bounds: Option<(i128, i128)>,
) {
    let (min, max) = bounds.map_or((None, None), |(min, max)| {
        (bound(physical, range, min), bound(physical, range, max))
    });
    set_min(result, min);
    set_max(result, max);
}

fn is_nan(v: NumericValue) -> bool {
    match v {
        NumericValue::F32(n) => n.is_nan(),
        NumericValue::F64(n) => n.is_nan(),
        _ => false,
    }
}

/// Checked corner arithmetic in the actual column type. In particular
/// UHUGEINT has values that cannot be represented in a signed i128.
fn arithmetic_bounds(
    op: &[u8],
    left: &BaseStatistics,
    right: &BaseStatistics,
) -> Option<(NumericValue, NumericValue)> {
    if !has_min_max(left) || !has_min_max(right) {
        return None;
    }
    let bounds = (
        numeric_min(left)?,
        numeric_max(left)?,
        numeric_min(right)?,
        numeric_max(right)?,
    );
    macro_rules! integer_bounds {
        ($variant:ident) => {
            if let (
                NumericValue::$variant(a),
                NumericValue::$variant(b),
                NumericValue::$variant(c),
                NumericValue::$variant(d),
            ) = bounds
            {
                let (lo, hi) = match op {
                    b"+" => (a.checked_add(c)?, b.checked_add(d)?),
                    b"-" => (a.checked_sub(d)?, b.checked_sub(c)?),
                    b"*" | b"//" => {
                        if op == b"//" && (c..=d).contains(&0) {
                            return None;
                        }
                        let values = if op == b"*" {
                            [
                                a.checked_mul(c)?,
                                a.checked_mul(d)?,
                                b.checked_mul(c)?,
                                b.checked_mul(d)?,
                            ]
                        } else {
                            [
                                a.checked_div(c)?,
                                a.checked_div(d)?,
                                b.checked_div(c)?,
                                b.checked_div(d)?,
                            ]
                        };
                        (*values.iter().min()?, *values.iter().max()?)
                    }
                    _ => return None,
                };
                return Some((NumericValue::$variant(lo), NumericValue::$variant(hi)));
            }
        };
    }
    integer_bounds!(I8);
    integer_bounds!(I16);
    integer_bounds!(I32);
    integer_bounds!(I64);
    integer_bounds!(I128);
    integer_bounds!(U8);
    integer_bounds!(U16);
    integer_bounds!(U32);
    integer_bounds!(U64);
    integer_bounds!(U128);
    macro_rules! float_bounds {
        ($variant:ident) => {
            if let (
                NumericValue::$variant(a),
                NumericValue::$variant(b),
                NumericValue::$variant(c),
                NumericValue::$variant(d),
            ) = bounds
            {
                if ![a, b, c, d].iter().all(|v| v.is_finite()) || (op == b"/" && c <= 0.0 && d >= 0.0) {
                    return None;
                }
                let eval = |x, y| match op {
                    b"+" => x + y,
                    b"-" => x - y,
                    b"*" => x * y,
                    b"/" => x / y,
                    _ => unreachable!(),
                };
                let mut low = eval(a, c);
                let mut high = low;
                for value in [low, eval(a, d), eval(b, c), eval(b, d)] {
                    if !value.is_finite() {
                        return None;
                    }
                    low = low.min(value);
                    high = high.max(value);
                }
                // Widen by one representable value on each side as in
                // DuckDB's WidenFloatingBounds.
                return Some((
                    NumericValue::$variant(low.next_down()),
                    NumericValue::$variant(high.next_up()),
                ));
            }
        };
    }
    if op != b"//" {
        float_bounds!(F32);
        float_bounds!(F64);
    }
    None
}

fn propagate_arithmetic(
    expression: &mut Expression,
    child_stats: &[BaseStatistics],
) -> Option<BaseStatistics> {
    let ty = &expression.return_type;
    let ExpressionKind::Function(call) = &mut expression.kind else {
        return None;
    };
    let decimal = ty.id() == LogicalTypeId::Decimal;
    if !ty.is_numeric()
        || !call.children.iter().all(|arg| {
            if decimal {
                arg.return_type.id() == LogicalTypeId::Decimal
                    && arg.return_type.physical_type() == ty.physical_type()
            } else {
                arg.return_type == *ty
            }
        })
    {
        return None;
    }
    let [left, right] = child_stats else { return None };
    let name = &*call.function.name;
    let physical = ty.physical_type();
    let floating = matches!(physical, PhysicalType::Float | PhysicalType::Double);
    let bounds = arithmetic_bounds(name, left, right).filter(|&(lo, hi)| {
        if !decimal {
            return true;
        }
        let Some((_, (min, max))) = result_range(ty) else {
            return false;
        };
        integer(lo).is_some_and(|n| n >= min) && integer(hi).is_some_and(|n| n <= max)
    });
    // A zero divisor may create NULLs that the inputs did not contain.
    // Keep the checked path when any corner could overflow.
    if bounds.is_none() && (floating || matches!(name, b"//" | b"/")) {
        return None;
    }
    if bounds.is_some() && !floating {
        if let Some(kernel) = unchecked_kernel(name, physical) {
            call.function.kernel = kernel;
        }
        call.function.errors = roastedduck_function::FunctionErrors::CannotError;
        if call.bind_info.as_ref().is_some_and(|data| {
            data.as_any()
                .is::<roastedduck_function::DecimalArithmeticBindData>()
        }) {
            call.bind_info = Some(Arc::new(roastedduck_function::DecimalArithmeticBindData {
                check_overflow: false,
            }));
        }
    }
    let mut result = BaseStatistics::create_empty(ty.clone());
    set_min(&mut result, bounds.map(|(min, _)| min));
    set_max(&mut result, bounds.map(|(_, max)| max));
    result.set_validity(
        left.can_have_null() || right.can_have_null(),
        left.can_have_no_null() && right.can_have_no_null(),
    );
    Some(result)
}

/// The kernel of `+`, `-` or `*` over two columns of `physical` without overflow checks
/// (DuckDB's `GetScalarIntegerFunction<OP>`).
fn unchecked_kernel(name: impl AsRef<[u8]>, physical: PhysicalType) -> Option<ScalarKernel> {
    let name = name.as_ref();
    macro_rules! kernel {
        ($t:ty, $op:ident) => {{
            let kernel: ScalarKernel =
                Arc::new(|args: &DataChunk, _: &mut FunctionState, result: &mut Vector| {
                    binary::<$t, $t, $t>(args.column(0), args.column(1), args.len(), result, |l, r| {
                        l.$op(r)
                    });
                    Ok(())
                });
            Some(kernel)
        }};
    }
    macro_rules! by_type {
        ($op:ident) => {
            match physical {
                PhysicalType::Int8 => kernel!(i8, $op),
                PhysicalType::Int16 => kernel!(i16, $op),
                PhysicalType::Int32 => kernel!(i32, $op),
                PhysicalType::Int64 => kernel!(i64, $op),
                PhysicalType::Int128 => kernel!(i128, $op),
                PhysicalType::UInt8 => kernel!(u8, $op),
                PhysicalType::UInt16 => kernel!(u16, $op),
                PhysicalType::UInt32 => kernel!(u32, $op),
                PhysicalType::UInt64 => kernel!(u64, $op),
                PhysicalType::UInt128 => kernel!(u128, $op),
                _ => None,
            }
        };
    }
    match name {
        b"+" => by_type!(wrapping_add),
        b"-" => by_type!(wrapping_sub),
        b"*" => by_type!(wrapping_mul),
        _ => None,
    }
}

/// DuckDB's `PropagateAbsStats`: `abs` of non-negative values is removed.
fn propagate_abs(expression: &mut Expression, child_stats: &[BaseStatistics]) -> Option<BaseStatistics> {
    let ty = expression.return_type.clone();
    if matches!(ty.id(), LogicalTypeId::Float | LogicalTypeId::Double) {
        let child = &child_stats[0];
        if !has_min_max(child) {
            return None;
        }
        let mut stats = BaseStatistics::create_empty(ty);
        stats.copy_base(child);
        macro_rules! float_abs {
            ($v:ident,$l:ident,$h:ident) => {{
                if $l.is_nan() || $h.is_nan() {
                    return None;
                }
                let low = if $l <= 0.0 && $h >= 0.0 {
                    0.0
                } else {
                    $l.abs().min($h.abs())
                };
                let high = $l.abs().max($h.abs());
                set_min(&mut stats, Some(NumericValue::$v(low)));
                set_max(&mut stats, Some(NumericValue::$v(high)));
            }};
        }
        match (numeric_min(child)?, numeric_max(child)?) {
            (NumericValue::F32(lo), NumericValue::F32(hi)) => float_abs!(F32, lo, hi),
            (NumericValue::F64(lo), NumericValue::F64(hi)) => float_abs!(F64, lo, hi),
            _ => return None,
        }
        return Some(stats);
    }
    if !matches!(
        ty.id(),
        LogicalTypeId::TinyInt | LogicalTypeId::SmallInt | LogicalTypeId::Integer | LogicalTypeId::BigInt
    ) {
        return None;
    }
    let (physical, range) = result_range(&ty)?;
    let stats = &child_stats[0];
    let mut new_bounds = None;
    if has_min_max(stats) {
        let (Some(current_min), Some(current_max)) = (
            numeric_min(stats).and_then(integer),
            numeric_max(stats).and_then(integer),
        ) else {
            return None;
        };
        if current_min != range.0 {
            if current_min < 0 && current_max < 0 {
                new_bounds = Some((current_max.abs(), current_min.abs()));
            } else if current_min < 0 {
                new_bounds = Some((0, current_min.abs().max(current_max)));
            } else {
                // abs of non-negative values is a no-op.
                if let ExpressionKind::Function(function) = &mut expression.kind
                    && let Some(child) = function.children.pop()
                {
                    *expression = child;
                }
                return Some(stats.clone());
            }
        }
    }
    let mut result = BaseStatistics::create_empty(ty);
    set_bounds(&mut result, physical, range, new_bounds);
    result.set_validity(stats.can_have_null(), stats.can_have_no_null());
    Some(result)
}
