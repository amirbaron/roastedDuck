//! Apply the same range rules to one stored column and its row-group
//! statistics. No query execution or access to a live transaction is needed.
use super::arithmetic::{DivisionSettings, propagate_arithmetic, propagate_modulo};
use super::expression::{is_compare_distinct, try_propagate_cast};
use super::{StatisticsPropagator, has_min_max};
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult as Prune};
use roastedduck_types::{LogicalTypeId, Value};

/// Interval bounds are already ordered by normalized months, days and
/// microseconds. The collation binder wraps each list element in exactly
/// this normalization, without changing interval comparisons.
fn normalizes_intervals(expr: &Expression) -> bool {
    let ExpressionKind::Function(function) = &expr.kind else { return false };
    let [child] = function.children.as_slice() else { return false };
    function.function.name == "normalized_interval"
        && child.return_type.id() == LogicalTypeId::Interval
        && matches!(&child.kind, ExpressionKind::Reference(r) if r.index == 0)
}


/// Evaluate only the two extremal combinations of the inputs. A failed
/// probe or an unknown direction leaves the row group for normal execution.
fn monotone_range(
    expr: &Expression,
    input: &[BaseStatistics],
    settings: DivisionSettings,
) -> Option<BaseStatistics> {
    use roastedduck_function::{FunctionState, Monotonicity};
    use roastedduck_types::{DataChunk, Vector};

    let ExpressionKind::Function(call) = &expr.kind else {
        return None;
    };
    let directions = call.function.argument_monotonicity;
    if directions.len() != call.children.len() || expr.is_volatile() {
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
        if !has_min_max(&stats) || super::function::contains_infinity(&stats) {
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
    if low.is_null() || high.is_null() || low.compare_not_distinct(&high)?.is_gt() {
        return None;
    }
    let mut bounds = BaseStatistics::from_constant(&low);
    bounds.merge(&BaseStatistics::from_constant(&high));
    bounds.set_validity(nullable, true);
    Some(bounds)
}

fn derive(expr: &Expression, input: &[BaseStatistics], settings: DivisionSettings) -> Option<BaseStatistics> {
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
        ExpressionKind::Function(call) if !call.function.argument_monotonicity.is_empty() => {
            monotone_range(expr, input, settings)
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
            if call.function.name == "list_transform"
                && call.children.len() == 1
                && call.lambda.as_deref().is_some_and(normalizes_intervals)
                && call.children[0].return_type == expr.return_type =>
        {
            derive(&call.children[0], input, settings)
        }
        ExpressionKind::Function(call) if call.children.len() == 1 => {
            let child = derive(&call.children[0], input, settings)?;
            if call.function.name == "abs" {
                // A nonnegative range may simplify a copy of this call, but
                // the filter itself must still apply abs in other row groups.
                return super::arithmetic::propagate_abs(&mut expr.clone(), &[child]);
            }
            super::scalar_bounds::string_unary(&call.function.name, &expr.return_type, &child)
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
    let prefix = matches!(name, b"prefix" | b"starts_with" | b"^@");
    if !prefix && !matches!(name, b"suffix" | b"ends_with" | b"contains") {
        return None;
    }
    let pattern = pattern.as_constant()?;
    let child = derive(arg, input, settings)?;
    let stats = child.string()?;
    if !child.can_have_no_null() || pattern.is_null() {
        return Some(Prune::FilterFalseOrNull);
    }
    let needle = pattern.as_bytes()?;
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
    use roastedduck_ast::ExpressionType as E;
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
    let equal = constant(left) && constant(right) && left.min() == right.min();
    let cannot_match = match op {
        E::CompareEqual => below(left, right) || below(right, left),
        E::CompareNotequal => equal,
        E::CompareLessthan => equal || below(right, left),
        E::CompareLessthanorequalto => below(right, left),
        E::CompareGreaterthan => equal || below(left, right),
        E::CompareGreaterthanorequalto => below(left, right),
        _ => false,
    };
    cannot_match.then_some(Prune::FilterAlwaysFalse)
}

/// A row group can be skipped when no row makes an ordinary comparison
/// true. A possibly NULL result cannot establish that every row passes.
pub fn check_scan_filter(expr: &Expression, input: &[BaseStatistics], settings: DivisionSettings) -> Prune {
    if !expr.is_consistent() {
        return Prune::NoPruningPossible;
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
        && let [constant, source] = call.children.as_slice()
        && let Some(value) = constant.as_constant().and_then(Value::as_bool)
        && let Some(stats) = derive(source, input, settings)
    {
        return if stats.can_have_no_null() {
            match (value, stats.can_have_null()) {
                (true, true) => Prune::FilterTrueOrNull,
                (false, true) => Prune::FilterFalseOrNull,
                (true, false) => Prune::FilterAlwaysTrue,
                (false, false) => Prune::FilterAlwaysFalse,
            }
        } else {
            Prune::FilterFalseOrNull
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
            let Some(value) = candidate.as_constant() else { return Prune::NoPruningPossible };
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
        use roastedduck_ast::ExpressionType as E;
        if expr.expression_type == E::OperatorNot {
            return string_predicate(child, input, settings, true).unwrap_or(Prune::NoPruningPossible);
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
    let ExpressionKind::Comparison(cmp) = &expr.kind else {
        return Prune::NoPruningPossible;
    };
    if is_compare_distinct(expr.expression_type) {
        return Prune::NoPruningPossible;
    }
    let Some(left) = derive(&cmp.left, input, settings) else {
        return Prune::NoPruningPossible;
    };
    let Some(right) = derive(&cmp.right, input, settings) else {
        return Prune::NoPruningPossible;
    };
    compare_bounds(&left, &right, expr.expression_type)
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
