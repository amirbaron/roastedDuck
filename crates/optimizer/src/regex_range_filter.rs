//! Range filters for full regular expression matches (DuckDB's `RegexRangeFilter`):
//! `regexp_full_match(s, 'foo.*')` can only be true for strings between two bounds, which
//! statistics can check.

use roastedduck_ast::ExpressionType;
use roastedduck_planner::{Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_types::Value;

/// Adds a filter with the bounds below every filter that has such a match.
pub fn add_range_filters(op: &mut LogicalOperator) {
    for child in &mut op.children {
        add_range_filters(child);
    }
    if !matches!(op.kind, LogicalKind::Filter { .. }) {
        return;
    }
    let ranges: Vec<Expression> = op.expressions.iter().filter_map(match_range).collect();
    if ranges.is_empty() {
        return;
    }
    let filter = LogicalOperator::new(LogicalKind::Filter {
        projection_map: Vec::new(),
    })
    .with_expressions(ranges)
    .with_children(std::mem::take(&mut op.children));
    op.children.push(filter);
}

/// `s >= min AND s <= max` for `regexp_full_match(s, pattern)`.
fn match_range(expression: &Expression) -> Option<Expression> {
    let ExpressionKind::Function(call) = &expression.kind else {
        return None;
    };
    if &*call.function.name != b"regexp_full_match" || call.children.len() != 2 {
        return None;
    }
    let (min, max) = call.bind_info.as_ref()?.match_range()?;
    let compare = |comparison, bound: &[u8]| {
        Expression::comparison(
            comparison,
            call.children[0].clone(),
            Expression::constant(Value::blob(bound)),
        )
    };
    Some(Expression::conjunction(
        ExpressionType::ConjunctionAnd,
        vec![
            compare(ExpressionType::CompareGreaterthanorequalto, min),
            compare(ExpressionType::CompareLessthanorequalto, max),
        ],
    ))
}
