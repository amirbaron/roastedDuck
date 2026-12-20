//! Apply the same range rules to one stored column and its row-group
//! statistics. No query execution or access to a live transaction is needed.
use super::arithmetic::{DivisionSettings, propagate_arithmetic, propagate_modulo};
use super::expression::{is_compare_distinct, try_propagate_cast};
use super::{StatisticsPropagator, has_min_max};
use roastedduck_ast::ExpressionType as E;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult as Prune};
use roastedduck_types::{LogicalTypeId, Value};

/// Evaluate only the two extremal combinations of the inputs. A failed
/// probe or an unknown direction leaves the row group for normal execution.
fn monotone_range(
    expr: &Expression,
    input: &[BaseStatistics],
    settings: DivisionSettings,
) -> Option<BaseStatistics> {
    use Monotonicity::{NonDecreasing as Up, NonIncreasing as Down};
    use roastedduck_function::{FunctionState, Monotonicity};
    use roastedduck_types::{DataChunk, Vector};

    let ExpressionKind::Function(call) = &expr.kind else {
        return None;
    };
    let unary = [call.function.unary_monotonicity];
    let directions: &[Option<Monotonicity>] = match (&*call.function.name, call.children.as_slice()) {
        (_, [_]) if unary[0].is_some() => &unary,
        (
            b"floor" | b"ceil" | b"ceiling" | b"round" | b"round_even" | b"trunc" | b"sign" | b"atan"
            | b"sinh" | b"asinh" | b"tanh" | b"cbrt" | b"degrees" | b"radians",
            [child],
        ) if child.return_type.is_numeric() => &[Some(Up)],
        (b"round" | b"round_even" | b"trunc", [_, precision]) if precision.as_constant().is_some() => {
            &[Some(Up), None]
        }
        (b"year" | b"last_day" | b"epoch_ns", [child])
            if matches!(
                child.return_type.id(),
                LogicalTypeId::Date
                    | LogicalTypeId::Timestamp
                    | LogicalTypeId::TimestampNs
                    | LogicalTypeId::TimestampMs
                    | LogicalTypeId::TimestampSec
            ) =>
        {
            &[Some(Up)]
        }
        (b"date_diff" | b"datediff", [part, start, end])
            if part.as_constant().is_some()
                && start.return_type == end.return_type
                && matches!(
                    start.return_type.id(),
                    LogicalTypeId::Date | LogicalTypeId::Timestamp
                ) =>
        {
            &[None, Some(Down), Some(Up)]
        }
        (
            b"day" | b"dayofmonth" | b"month" | b"quarter" | b"dayofyear" | b"week" | b"weekofyear" | b"hour"
            | b"minute" | b"second" | b"millisecond" | b"microsecond" | b"nanosecond",
            [child],
        ) => {
            let bounds = derive(child, input, settings)?;
            if super::function::contains_infinity(&bounds)
                || !super::function::same_period(
                    &call.function.name,
                    &bounds.numeric_min()?,
                    &bounds.numeric_max()?,
                )
            {
                return None;
            }
            &[Some(Up)]
        }
        _ => call.function.argument_monotonicity,
    };
    if directions.is_empty() || directions.len() != call.children.len() || expr.is_volatile() {
        return None;
    }
    let mut arguments = Vec::with_capacity(directions.len());
    let mut nullable = false;
    for (child, direction) in call.children.iter().zip(directions) {
        if let Some(value) = child.as_constant() {
            if value.is_null() {
                return None;
            }
            arguments.push(Vector::constant(value).ok()?);
            continue;
        }
        let stats = derive(child, input, settings)?;
        if !has_min_max(&stats)
            || super::function::contains_infinity(&stats)
            || super::numeric_max(&stats).is_some_and(super::arithmetic::is_nan)
        {
            return None;
        }
        nullable |= stats.can_have_null();
        let (mut low, mut high) = (stats.numeric_min()?, stats.numeric_max()?);
        if low.logical_type() != &child.return_type {
            return None;
        }
        if (*direction)? == Monotonicity::NonIncreasing {
            std::mem::swap(&mut low, &mut high);
        }
        let mut values = Vector::flat(child.return_type.clone(), 2);
        values.set_value(0, &low).ok()?;
        values.set_value(1, &high).ok()?;
        arguments.push(values);
    }
    let mut state = FunctionState {
        bind_data: call.bind_info.clone(),
        ..FunctionState::default()
    };
    let mut result = Vector::flat(expr.return_type.clone(), 2);
    (call.function.kernel)(&DataChunk::new(arguments, 2), &mut state, &mut result).ok()?;
    let (low, high) = (result.get_value(0), result.get_value(1));
    if low.is_null()
        || high.is_null()
        || low.compare_not_distinct(&high)?.is_gt()
        || high.as_f64().is_some_and(f64::is_nan)
    {
        return None;
    }
    let mut bounds = BaseStatistics::from_constant(&low);
    bounds.merge(&BaseStatistics::from_constant(&high));
    bounds.set_validity(nullable, true);
    Some(bounds)
}

/// Possible Boolean values, keeping NULL separate from false for NOT,
/// IS TRUE and null-safe equality.
fn boolean_stats(t: bool, f: bool, null: bool) -> BaseStatistics {
    let mut result = match (t, f) {
        (true, true) => BaseStatistics::create_unknown(roastedduck_types::LogicalType::BOOLEAN),
        _ => BaseStatistics::from_constant(&Value::boolean(t)),
    };
    result.set_validity(null, t || f);
    result
}

fn comparison_stats(left: &BaseStatistics, right: &BaseStatistics, op: E) -> Option<BaseStatistics> {
    if left.logical_type() != right.logical_type() {
        return None;
    }
    let non_null = left.can_have_no_null() && right.can_have_no_null();
    let can_be_null = left.can_have_null() || right.can_have_null();
    let impossible = |op| compare_bounds(left, right, op) == Prune::FilterAlwaysFalse;
    if is_compare_distinct(op) {
        let same =
            (left.can_have_null() && right.can_have_null()) || (non_null && !impossible(E::CompareEqual));
        let different = (left.can_have_null() && right.can_have_no_null())
            || (right.can_have_null() && left.can_have_no_null())
            || (non_null && !impossible(E::CompareNotequal));
        return Some(if op == E::CompareDistinctFrom {
            boolean_stats(different, same, false)
        } else {
            boolean_stats(same, different, false)
        });
    }
    let inverse = match op {
        E::CompareEqual => E::CompareNotequal,
        E::CompareNotequal => E::CompareEqual,
        E::CompareLessthan => E::CompareGreaterthanorequalto,
        E::CompareLessthanorequalto => E::CompareGreaterthan,
        E::CompareGreaterthan => E::CompareLessthanorequalto,
        E::CompareGreaterthanorequalto => E::CompareLessthan,
        _ => return None,
    };
    Some(boolean_stats(
        non_null && !impossible(op),
        non_null && !impossible(inverse),
        can_be_null,
    ))
}

fn boolean_filter(stats: &BaseStatistics) -> Prune {
    if !stats.can_have_no_null() || stats.numeric_max().and_then(|v| v.as_bool()) == Some(false) {
        Prune::FilterAlwaysFalse
    } else if !stats.can_have_null() && stats.numeric_min().and_then(|v| v.as_bool()) == Some(true) {
        Prune::FilterAlwaysTrue
    } else {
        Prune::NoPruningPossible
    }
}

/// Equal statistics need not imply identical function inputs. In
/// particular intervals can have different components, a zero can have
/// either sign and string bounds can be truncated.
fn singleton(stats: &BaseStatistics) -> Option<Value> {
    use roastedduck_storage::statistics::StringStatsType::ExactStats;
    if stats.can_have_null() {
        return (!stats.can_have_no_null()).then(|| Value::null(stats.logical_type().clone()));
    }
    if !stats.can_have_no_null() {
        return None;
    }
    if let Some(string) = stats.string() {
        let low = string.min()?;
        if string.min_type() != ExactStats || string.max_type() != ExactStats || low != string.max()? {
            return None;
        }
        return match stats.logical_type().id() {
            LogicalTypeId::Varchar => Value::try_varchar(low).ok(),
            LogicalTypeId::Blob => Some(Value::blob(low)),
            _ => None,
        };
    }
    let low = stats.numeric_min()?;
    if stats.logical_type().id() == LogicalTypeId::Interval
        || low.as_f64().is_some_and(|v| v == 0.0 || !v.is_finite())
        || low.compare_not_distinct(&stats.numeric_max()?)?.is_ne()
    {
        return None;
    }
    Some(low)
}

/// Execute a deterministic built-in on known inputs. Do not probe
/// arbitrary extension kernels, side effects or protected expressions.
fn constant_function(expr: &Expression, input: &[BaseStatistics]) -> Option<BaseStatistics> {
    use roastedduck_function::{FunctionState, NullHandling};
    use roastedduck_types::{DataChunk, Vector};
    let ExpressionKind::Function(call) = &expr.kind else {
        return None;
    };
    if !matches!(
        &*call.function.name,
        b"hash"
            | b"reverse"
            | b"atan2"
            | b"regexp_matches"
            | b"regexp_full_match"
            | b"length_grapheme"
            | b"upper"
            | b"lower"
            | b"lcase"
            | b"ucase"
            | b"in_search_path"
            | b"age"
            | b"%"
            | b"mod"
            | b"contains"
            | b"prefix"
            | b"suffix"
    ) || expr.is_volatile()
        || call.children.is_empty()
        || call.lambda.is_some()
    {
        return None;
    }
    let mut arguments = Vec::with_capacity(call.children.len());
    for child in &call.children {
        let value = match &child.kind {
            ExpressionKind::Reference(reference) => singleton(input.get(reference.index as usize)?)?,
            ExpressionKind::Constant(constant) => constant.value.clone(),
            _ => return None,
        };
        if value.logical_type() != &child.return_type {
            return None;
        }
        if value.is_null() && call.function.null_handling == NullHandling::Default {
            return Some(BaseStatistics::from_constant(&Value::null(
                expr.return_type.clone(),
            )));
        }
        arguments.push(Vector::constant(&value).ok()?);
    }
    let mut state = FunctionState {
        bind_data: call.bind_info.clone(),
        ..FunctionState::default()
    };
    let mut result = Vector::flat(expr.return_type.clone(), 1);
    (call.function.kernel)(&DataChunk::new(arguments, 1), &mut state, &mut result).ok()?;
    Some(BaseStatistics::from_constant(&result.get_value(0)))
}

/// Only an exact string singleton or a completely covered discrete
/// integer range can rule out a NOT IN. Duplicates cover one value.
fn excludes_range(stats: &BaseStatistics, candidates: &[Expression]) -> Option<bool> {
    let values = candidates
        .iter()
        .map(Expression::as_constant)
        .collect::<Option<Vec<_>>>()?;
    if values.iter().any(|v| v.is_null()) {
        return Some(true);
    }
    if values.iter().any(|v| v.logical_type() != stats.logical_type()) {
        return None;
    }
    if let Some(value) = singleton(stats) {
        return Some(values.iter().any(|v| {
            value
                .compare_not_distinct(v)
                .is_some_and(std::cmp::Ordering::is_eq)
        }));
    }
    if !stats.logical_type().is_integral() {
        if let Some(string) = stats.string() {
            use roastedduck_storage::statistics::StringStatsType::ExactStats;
            if string.min_type() == ExactStats
                && string.max_type() == ExactStats
                && string.min()? == string.max()?
            {
                return Some(values.iter().any(|v| v.as_bytes() == string.min()));
            }
        }
        return None;
    }
    let low = stats.numeric_min()?.as_i128()?;
    let high = stats.numeric_max()?.as_i128()?;
    let span = usize::try_from(high.checked_sub(low)?).ok()?.checked_add(1)?;
    if span > values.len() {
        return Some(false);
    }
    let covered = values
        .into_iter()
        .filter_map(Value::as_i128)
        .filter(|n| (low..=high).contains(n))
        .collect::<std::collections::BTreeSet<_>>();
    Some(covered.len() == span)
}

/// Transform a pair of text bounds. Substrings preserve ordering if
/// every value loses the same prefix. Case conversion only preserves a
/// shared prefix, since the mapping itself need not be monotone.
fn text_range(expr: &Expression, child: &BaseStatistics) -> Option<BaseStatistics> {
    use roastedduck_function::FunctionState;
    use roastedduck_storage::statistics::StringStatsType::{ExactStats, TruncatedStats};
    use roastedduck_types::{DataChunk, LogicalType, Vector};

    let ExpressionKind::Function(call) = &expr.kind else {
        return None;
    };
    let name = &*call.function.name;
    let case = matches!(name, b"upper" | b"lower" | b"ucase" | b"lcase");
    let slice = matches!(name, b"array_slice" | b"list_slice");
    if expr.return_type.id() != LogicalTypeId::Varchar
        || child.logical_type().id() != LogicalTypeId::Varchar
        || (!case && !slice && !matches!(name, b"left" | b"substr" | b"substring"))
    {
        return None;
    }
    let strings = child.string()?;
    let (low, high) = (strings.min()?, strings.max()?);
    let complete = |bytes: &[u8]| std::str::from_utf8(bytes).map_or_else(|err| err.valid_up_to(), str::len);
    let shared = low.iter().zip(high).take_while(|(a, b)| a == b).count();
    let shared = &low[..complete(&low[..shared])];
    let mut rest = Vec::new();
    let mut skip = 0;
    for (index, arg) in call.children.iter().enumerate().skip(1) {
        let value = arg.as_constant()?;
        if index > 2 || value.is_null() {
            return None;
        }
        if !slice || value.logical_type().id() != LogicalTypeId::List {
            let n = usize::try_from(value.as_i128()?).ok()?;
            if index == 1 && name != b"left" {
                skip = n.saturating_sub(1);
            }
        }
        rest.push(Vector::constant(value).ok()?);
    }
    if std::str::from_utf8(shared).ok()?.chars().count() < skip || (case && shared.is_empty()) {
        return None;
    }
    let transform = |bytes: &[u8]| {
        let source = Value::try_varchar(&bytes[..complete(bytes)]).ok()?;
        let mut args = vec![Vector::constant(&source).ok()?];
        args.extend(rest.iter().cloned());
        let mut state = FunctionState {
            bind_data: call.bind_info.clone(),
            ..FunctionState::default()
        };
        let mut output = Vector::flat(LogicalType::VARCHAR, 1);
        (call.function.kernel)(&DataChunk::new(args, 1), &mut state, &mut output).ok()?;
        let value = output.get_value(0);
        Some(value.as_bytes()?.to_vec())
    };
    let mut result = BaseStatistics::create_unknown(expr.return_type.clone());
    result.set_validity(child.can_have_null(), child.can_have_no_null());
    let output = result.string_mut()?;
    if case {
        let bound = transform(shared)?;
        let kind = if low == high && strings.min_type() == ExactStats && strings.max_type() == ExactStats {
            ExactStats
        } else {
            TruncatedStats
        };
        output.set_min(&bound, kind);
        output.set_max(&bound, kind);
    } else {
        let lo = transform(low)?;
        let hi = transform(high)?;
        if lo > hi {
            return None;
        }
        output.set_min(&lo, strings.min_type());
        output.set_max(&hi, strings.max_type());
    }
    Some(result)
}

fn derive(expr: &Expression, input: &[BaseStatistics], settings: DivisionSettings) -> Option<BaseStatistics> {
    if let Some(result) = constant_function(expr, input) {
        return Some(result);
    }
    match &expr.kind {
        ExpressionKind::Reference(r) => {
            let stats = input.get(r.index as usize)?;
            // A LIST segment stores offsets. Its validity lives in a
            // separate column, so neither flag is set on the offsets.
            // Missing validity evidence cannot prove all rows are NULL.
            if !stats.can_have_null() && !stats.can_have_no_null() {
                return None;
            }
            (&expr.return_type == stats.logical_type()).then(|| stats.clone())
        }
        ExpressionKind::Constant(c) => Some(BaseStatistics::from_constant(&c.value)),
        ExpressionKind::Cast(cast) => {
            let child = derive(&cast.child, input, settings)?;
            if !child.can_have_no_null() {
                return Some(BaseStatistics::from_constant(&Value::null(
                    expr.return_type.clone(),
                )));
            }
            let mut stats = try_propagate_cast(&child, &cast.child.return_type, &expr.return_type)?;
            if cast.try_cast {
                stats.set_has_null();
            }
            Some(stats)
        }
        ExpressionKind::Function(call)
            if matches!(&*call.function.name, b"list_transform" | b"list_apply")
                && call.children.len() == 1
                && call.lambda.is_some() =>
        {
            let source = derive(&call.children[0], input, settings)?;
            let lambda = call.lambda.as_deref()?;
            if lambda.is_volatile() || !lambda.is_consistent() {
                return None;
            }
            let element = derive(lambda, std::slice::from_ref(source.child()?), settings)?;
            let mut result = BaseStatistics::create_unknown(expr.return_type.clone());
            if result.child()?.logical_type() != element.logical_type() {
                return None;
            }
            result.child_mut()?.clone_from(&element);
            result.set_validity(source.can_have_null(), source.can_have_no_null());
            Some(result)
        }
        ExpressionKind::Case(case) => {
            let mut result = derive(&case.else_expr, input, settings)?;
            for check in &case.case_checks {
                let branch = derive(&check.then_expr, input, settings)?;
                if result.logical_type() != branch.logical_type() {
                    return None;
                }
                result.merge(&branch);
            }
            Some(result)
        }
        ExpressionKind::Operator(op) if expr.expression_type == E::OperatorCoalesce => {
            let (first, rest) = op.children.split_first()?;
            let mut result = derive(first, input, settings)?;
            for child in rest {
                if !result.can_have_null() {
                    break;
                }
                let branch = derive(child, input, settings)?;
                if result.logical_type() != branch.logical_type() {
                    return None;
                }
                result.merge(&branch);
                result.set_validity(branch.can_have_null(), result.can_have_no_null());
            }
            Some(result)
        }
        ExpressionKind::Operator(op) if expr.expression_type == E::OperatorNot => {
            let child = derive(op.children.first()?, input, settings)?;
            let valid = child.can_have_no_null();
            Some(boolean_stats(
                valid && child.numeric_min().and_then(|v| v.as_bool()) != Some(true),
                valid && child.numeric_max().and_then(|v| v.as_bool()) != Some(false),
                child.can_have_null(),
            ))
        }
        ExpressionKind::Comparison(cmp) => comparison_stats(
            &derive(&cmp.left, input, settings)?,
            &derive(&cmp.right, input, settings)?,
            expr.expression_type,
        ),
        ExpressionKind::Function(call)
            if matches!(
                &*call.function.name,
                b"normalized_interval" | b"__internal_barrier"
            ) && call.children.len() == 1
                && call.children[0].return_type == expr.return_type =>
        {
            derive(&call.children[0], input, settings)
        }
        ExpressionKind::Function(call) if call.function.name == "isnan" => {
            let child = derive(call.children.first()?, input, settings)?;
            Some(boolean_stats(
                super::arithmetic::is_nan(super::numeric_max(&child)?),
                !super::arithmetic::is_nan(super::numeric_min(&child)?),
                child.can_have_null(),
            ))
        }
        ExpressionKind::Function(call)
            if matches!(
                &*call.function.name,
                b"list_extract" | b"array_extract" | b"list_element"
            ) && call.children.len() == 2
                && matches!(
                    call.children[0].return_type.id(),
                    LogicalTypeId::List | LogicalTypeId::Array
                ) =>
        {
            let child = derive(&call.children[0], input, settings)?;
            let index = derive(&call.children[1], input, settings)?;
            super::nested::extract(&child, &index, &expr.return_type)
        }
        ExpressionKind::Function(call) if matches!(&*call.function.name, b"power" | b"pow" | b"**") => {
            let child = derive(call.children.first()?, input, settings)?;
            super::scalar_bounds::power(expr, &child)
        }
        ExpressionKind::Function(call)
            if matches!(
                &*call.function.name,
                b"struct_extract" | b"struct_extract_at" | b"array_extract"
            ) =>
        {
            let child = derive(call.children.first()?, input, settings)?;
            super::function::propagate_struct_extract(expr, &child)
        }
        ExpressionKind::Function(call) if call.function.name == "variant_extract" => {
            let child = derive(call.children.first()?, input, settings)?;
            super::function::propagate_variant_extract(expr, &child)
        }
        ExpressionKind::Function(call)
            if matches!(
                &*call.function.name,
                b"map_extract_value"
                    | b"map_values"
                    | b"list_position"
                    | b"array_position"
                    | b"list_indexof"
                    | b"array_indexof"
            ) =>
        {
            let children = call
                .children
                .iter()
                .map(|child| derive(child, input, settings))
                .collect::<Option<Vec<_>>>()?;
            super::nested::propagate(&call.function.name, &expr.return_type, &children)
        }
        ExpressionKind::Function(call)
            if matches!(
                &*call.function.name,
                b"left"
                    | b"substr"
                    | b"substring"
                    | b"array_slice"
                    | b"list_slice"
                    | b"upper"
                    | b"lower"
                    | b"ucase"
                    | b"lcase"
            ) && expr.return_type.id() == LogicalTypeId::Varchar =>
        {
            let child = derive(call.children.first()?, input, settings)?;
            text_range(expr, &child)
        }
        ExpressionKind::Function(call) if call.children.len() == 1 => {
            let child = derive(&call.children[0], input, settings)?;
            if call.function.name == "abs" {
                // A nonnegative range may simplify a copy of this call, but
                // the filter itself must still apply abs in other row groups.
                return super::arithmetic::propagate_abs(&mut expr.clone(), &[child]);
            }
            super::scalar_bounds::string_unary(&call.function.name, &expr.return_type, &child)
                .or_else(|| monotone_range(expr, input, settings))
        }
        ExpressionKind::Function(call) if matches!(&*call.function.name, b"least" | b"greatest") => {
            let children = call
                .children
                .iter()
                .map(|child| derive(child, input, settings))
                .collect::<Option<Vec<_>>>()?;
            super::scalar_bounds::least_greatest(
                &expr.return_type,
                &children,
                &*call.function.name == b"least",
            )
        }
        ExpressionKind::Function(call) => {
            if let Some(stats) = monotone_range(expr, input, settings) {
                return Some(stats);
            }
            let [left, right] = call.children.as_slice() else {
                return None;
            };
            let op = &*call.function.name;
            if !matches!(op, b"+" | b"-" | b"*" | b"/" | b"//" | b"%" | b"mod") {
                return None;
            }
            let children = [derive(left, input, settings)?, derive(right, input, settings)?];
            if matches!(op, b"%" | b"mod") {
                return propagate_modulo(&expr.return_type, &children, settings);
            }
            // Never remove an overflow check from the actual filter based
            // on the range of just one group.
            let result = propagate_arithmetic(&mut expr.clone(), &children)?;
            has_min_max(&result).then_some(result)
        }
        _ => None,
    }
}

/// For a constant pattern a known maximum byte length can rule out
/// matches. Equal truncated prefixes do not prove a constant string.
fn string_predicate(
    expr: &Expression,
    input: &[BaseStatistics],
    settings: DivisionSettings,
    negated: bool,
) -> Option<Prune> {
    use roastedduck_storage::statistics::StringStatsType;
    let ExpressionKind::Function(call) = &expr.kind else {
        return None;
    };
    let [arg, pattern] = call.children.as_slice() else {
        return None;
    };
    let name = &*call.function.name;
    let glob = matches!(name, b"~~~" | b"glob");
    let prefix = matches!(name, b"prefix" | b"starts_with" | b"^@");
    if !glob && !prefix && !matches!(name, b"suffix" | b"ends_with" | b"contains") {
        return None;
    }
    let pattern = pattern.as_constant()?;
    let child = derive(arg, input, settings)?;
    let stats = child.string()?;
    if !child.can_have_no_null() || pattern.is_null() {
        return Some(Prune::FilterFalseOrNull);
    }
    let mut needle = pattern.as_bytes()?;
    if glob {
        let end = needle.strip_suffix(b"*");
        let literal = end.unwrap_or(needle);
        if literal.iter().any(|c| matches!(c, b'*' | b'?' | b'[' | b'\\')) {
            return None;
        }
        if end.is_none() {
            return string_comparison(
                &child,
                &BaseStatistics::from_constant(pattern),
                if negated {
                    E::CompareNotequal
                } else {
                    E::CompareEqual
                },
            );
        }
        needle = literal;
    }
    let prefix = prefix || glob;
    let matches = if stats.has_max_string_length && (stats.max_string_length as usize) < needle.len() {
        false
    } else if prefix && needle.is_empty() {
        true
    } else if prefix {
        let (low, high) = (stats.min()?, stats.max()?);
        if low.starts_with(needle) && high.starts_with(needle) {
            true
        } else if (low > needle && !low.starts_with(needle))
            || (high < needle
                && (stats.max_type() == StringStatsType::ExactStats || !needle.starts_with(high)))
        {
            false
        } else {
            return None;
        }
    } else if name == b"contains" && {
        let (low, high) = (stats.min()?, stats.max()?);
        let prefix = low.iter().zip(high).take_while(|(a, b)| a == b).count();
        needle.is_empty() || low[..prefix].windows(needle.len()).any(|bytes| bytes == needle)
    } {
        true
    } else {
        if stats.min_type() != StringStatsType::ExactStats
            || stats.max_type() != StringStatsType::ExactStats
            || stats.min() != stats.max()
        {
            return None;
        }
        let value = stats.min()?;
        if name == b"contains" {
            needle.is_empty() || value.windows(needle.len()).any(|w| w == needle)
        } else {
            value.ends_with(needle)
        }
    };
    Some(if matches == negated {
        Prune::FilterAlwaysFalse
    } else if child.can_have_null() {
        Prune::NoPruningPossible
    } else {
        Prune::FilterAlwaysTrue
    })
}

/// For truncated strings a prefix can establish disjoint ranges, but
/// equality of the prefixes does not prove equality of the full values.
fn string_comparison(
    left: &BaseStatistics,
    right: &BaseStatistics,
    op: roastedduck_ast::ExpressionType,
) -> Option<Prune> {
    use roastedduck_storage::statistics::{StringStats, StringStatsType::ExactStats};
    if left.logical_type() != right.logical_type() {
        return None;
    }
    let (left, right) = (left.string()?, right.string()?);
    let constant =
        |s: &StringStats| s.min_type() == ExactStats && s.max_type() == ExactStats && s.min() == s.max();
    let below = |a: &StringStats, b: &StringStats| {
        let (Some(high), Some(low)) = (a.max(), b.min()) else {
            return false;
        };
        high < low && (a.max_type() == ExactStats || !low.starts_with(high))
    };
    let at_most = |a: &StringStats, b: &StringStats| {
        below(a, b) || (a.max_type() == ExactStats && a.max().is_some() && a.max() == b.min())
    };
    let equal = constant(left) && constant(right) && left.min() == right.min();
    let cannot_match = match op {
        E::CompareEqual => below(left, right) || below(right, left),
        E::CompareNotequal => equal,
        E::CompareLessthan => at_most(right, left),
        E::CompareLessthanorequalto => below(right, left),
        E::CompareGreaterthan => at_most(left, right),
        E::CompareGreaterthanorequalto => below(left, right),
        _ => false,
    };
    cannot_match.then_some(Prune::FilterAlwaysFalse)
}

/// A row group can be skipped when no row makes an ordinary comparison
/// true. A possibly NULL result cannot establish that every row passes.
pub fn check_scan_filter(expr: &Expression, input: &[BaseStatistics], settings: DivisionSettings) -> Prune {
    if expr.is_volatile() {
        return Prune::NoPruningPossible;
    }
    if let ExpressionKind::Function(call) = &expr.kind
        && call.function.name == "__internal_barrier"
        && let [child] = call.children.as_slice()
    {
        // Keep the barrier itself in the plan. Only consult statistics,
        // never evaluate the wrapped predicate on protected rows.
        return check_scan_filter(child, input, settings);
    }
    if let ExpressionKind::Conjunction(conjunction) = &expr.kind {
        let and = expr.expression_type == roastedduck_ast::ExpressionType::ConjunctionAnd;
        let mut result = if and {
            Prune::FilterAlwaysTrue
        } else {
            Prune::FilterAlwaysFalse
        };
        for child in &conjunction.children {
            let next = check_scan_filter(child, input, settings);
            // A possible NULL prevents an exact partition count even
            // when a scan can exclude all rows from this partition.
            match (and, next) {
                (true, Prune::FilterAlwaysFalse | Prune::FilterFalseOrNull)
                | (false, Prune::FilterAlwaysTrue | Prune::NoPruningPossible) => return next,
                (true, Prune::FilterAlwaysTrue) | (false, Prune::FilterAlwaysFalse) => {}
                (true, _) => result = Prune::NoPruningPossible,
                (false, Prune::FilterTrueOrNull) => result = Prune::FilterTrueOrNull,
                (false, Prune::FilterFalseOrNull) if result == Prune::FilterAlwaysFalse => result = next,
                _ => {}
            }
        }
        return result;
    }
    if let ExpressionKind::Function(call) = &expr.kind
        && call.function.name == "constant_or_null"
        && let Some((constant, sources)) = call.children.split_first()
        && let Some(value) = constant.as_constant().and_then(Value::as_bool)
    {
        let mut nullable = false;
        for source in sources {
            let Some(stats) = derive(source, input, settings) else {
                return Prune::NoPruningPossible;
            };
            if !stats.can_have_no_null() {
                return Prune::FilterFalseOrNull;
            }
            nullable |= stats.can_have_null();
        }
        return match (value, nullable) {
            (true, true) => Prune::FilterTrueOrNull,
            (false, true) => Prune::FilterFalseOrNull,
            (true, false) => Prune::FilterAlwaysTrue,
            (false, false) => Prune::FilterAlwaysFalse,
        };
    }
    if let ExpressionKind::Operator(op) = &expr.kind
        && expr.expression_type == roastedduck_ast::ExpressionType::CompareIn
        && let Some((key, candidates)) = op.children.split_first()
        && !candidates.is_empty()
        && let Some(stats) = derive(key, input, settings)
    {
        // An IN branch of an OR can only be discarded if every candidate
        // misses. Keep the original expression for all surviving rows.
        for candidate in candidates {
            let Some(value) = candidate.as_constant() else {
                return Prune::NoPruningPossible;
            };
            if value.is_null() {
                continue;
            }
            if value.logical_type() != stats.logical_type()
                || compare_bounds(
                    &stats,
                    &BaseStatistics::from_constant(value),
                    roastedduck_ast::ExpressionType::CompareEqual,
                ) != Prune::FilterAlwaysFalse
            {
                return Prune::NoPruningPossible;
            }
        }
        return Prune::FilterFalseOrNull;
    }
    if let ExpressionKind::Operator(op) = &expr.kind
        && let [child] = op.children.as_slice()
    {
        if expr.expression_type == E::OperatorNot {
            if child.expression_type == E::CompareIn
                && let ExpressionKind::Operator(in_list) = &child.kind
                && let Some((key, values)) = in_list.children.split_first()
                && let Some(stats) = derive(key, input, settings)
                && excludes_range(&stats, values) == Some(true)
            {
                return Prune::FilterAlwaysFalse;
            }
            return string_predicate(child, input, settings, true)
                .or_else(|| derive(expr, input, settings).as_ref().map(boolean_filter))
                .unwrap_or(Prune::NoPruningPossible);
        }
        if matches!(expr.expression_type, E::OperatorIsNull | E::OperatorIsNotNull)
            && let Some(stats) = derive(child, input, settings)
        {
            let is_null = expr.expression_type == E::OperatorIsNull;
            if !stats.can_have_null() {
                return if is_null {
                    Prune::FilterAlwaysFalse
                } else {
                    Prune::FilterAlwaysTrue
                };
            }
            if !stats.can_have_no_null() {
                return if is_null {
                    Prune::FilterAlwaysTrue
                } else {
                    Prune::FilterAlwaysFalse
                };
            }
        }
    }
    if let ExpressionKind::Function(call) = &expr.kind
        && matches!(
            &*call.function.name,
            b"list_contains" | b"array_contains" | b"contains" | b"list_has" | b"array_has"
        )
        && let [list, needle] = call.children.as_slice()
        && let (Some(list), Some(needle)) = (derive(list, input, settings), derive(needle, input, settings))
        && super::nested::never_matches(&list, &needle, false)
    {
        return Prune::FilterAlwaysFalse;
    }
    if let Some(result) = string_predicate(expr, input, settings, false) {
        return result;
    }
    if let ExpressionKind::Between(between) = &expr.kind {
        let (Some(values), Some(lower), Some(upper)) = (
            derive(&between.input, input, settings),
            derive(&between.lower, input, settings),
            derive(&between.upper, input, settings),
        ) else {
            return Prune::NoPruningPossible;
        };
        let low = compare_bounds(&values, &lower, between.lower_comparison_type());
        let high = compare_bounds(&values, &upper, between.upper_comparison_type());
        return match (low, high) {
            (Prune::FilterAlwaysFalse, _) | (_, Prune::FilterAlwaysFalse) => Prune::FilterAlwaysFalse,
            (Prune::FilterAlwaysTrue, Prune::FilterAlwaysTrue) => Prune::FilterAlwaysTrue,
            _ => Prune::NoPruningPossible,
        };
    }
    if expr.return_type.id() == LogicalTypeId::Boolean
        && let Some(stats) = derive(expr, input, settings)
    {
        return boolean_filter(&stats);
    }
    Prune::NoPruningPossible
}

pub(super) fn compare_bounds(
    left: &BaseStatistics,
    right: &BaseStatistics,
    op: roastedduck_ast::ExpressionType,
) -> Prune {
    if !left.can_have_no_null() || !right.can_have_no_null() {
        return Prune::FilterAlwaysFalse;
    }
    if let Some(result) = string_comparison(left, right, op) {
        return result;
    }
    match StatisticsPropagator::propagate_comparison(left, right, op) {
        Prune::FilterFalseOrNull => Prune::FilterAlwaysFalse,
        Prune::FilterTrueOrNull => Prune::NoPruningPossible,
        other => other,
    }
}
