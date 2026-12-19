//! Apply the same range rules to one stored column and its row-group
//! statistics. No query execution or access to a live transaction is needed.
use super::arithmetic::{DivisionSettings, propagate_arithmetic, propagate_modulo};
use super::expression::{is_compare_distinct, try_propagate_cast};
use super::{StatisticsPropagator, has_min_max};
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult as Prune};
use roastedduck_types::Value;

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
        ExpressionKind::Function(call) if call.children.len() == 1 => {
            let child = derive(&call.children[0], input, settings)?;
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
    if !matches!(name, b"suffix" | b"ends_with" | b"contains") {
        return None;
    }
    let pattern = pattern.as_constant()?;
    let child = derive(arg, input, settings)?;
    let stats = child.string()?;
    if !child.can_have_no_null() || pattern.is_null() {
        return Some(Prune::FilterAlwaysFalse);
    }
    let needle = pattern.as_bytes()?;
    let matches = if stats.has_max_string_length && (stats.max_string_length as usize) < needle.len() {
        false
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

fn compare_bounds(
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
