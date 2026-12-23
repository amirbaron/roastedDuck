//! How many values of a column a filter lets through (DuckDB's
//! `EstimateDirectFilterDomain`).

use std::collections::HashSet;

use roastedduck_ast::ExpressionType;
use roastedduck_planner::operator::ExpressionTableFilter;
use roastedduck_planner::{ColumnBinding, Expression, ExpressionKind};
use roastedduck_storage::TableFilter;
use roastedduck_types::Value;
use roastedduck_types::compare::CompareOp;

fn non_null_count<'a>(values: impl Iterator<Item = &'a Value>) -> u64 {
    values
        .filter(|value| !value.is_null())
        .collect::<HashSet<_>>()
        .len() as u64
}

/// The number of values of column `target` that can satisfy `expression`; without `target`,
/// of the scanned column a table filter refers to. An AND needs a bound for one child only,
/// an OR one for every child; the alternatives may repeat values, so its sum can be too large.
pub fn expression_bound(expression: &Expression, target: Option<ColumnBinding>) -> Option<u64> {
    let is_target = |operand: &Expression| match &operand.kind {
        ExpressionKind::ColumnRef(column) => target.is_none_or(|target| column.binding == target),
        ExpressionKind::Reference(_) => target.is_none(),
        _ => false,
    };
    match (&expression.kind, expression.expression_type) {
        (ExpressionKind::Comparison(comparison), ExpressionType::CompareEqual) => {
            let constant = if is_target(&comparison.left) {
                comparison.right.as_constant()
            } else if is_target(&comparison.right) {
                comparison.left.as_constant()
            } else {
                None
            };
            constant.filter(|value| !value.is_null()).map(|_| 1)
        }
        (ExpressionKind::Operator(operator), ExpressionType::CompareIn) => {
            let (column, values) = operator.children.split_first()?;
            if !is_target(column) {
                return None;
            }
            let values = values
                .iter()
                .map(Expression::as_constant)
                .collect::<Option<Vec<_>>>()?;
            Some(non_null_count(values.into_iter()))
        }
        (ExpressionKind::Conjunction(conjunction), ExpressionType::ConjunctionAnd) => conjunction
            .children
            .iter()
            .filter_map(|child| expression_bound(child, target))
            .min(),
        (ExpressionKind::Conjunction(conjunction), ExpressionType::ConjunctionOr) => {
            conjunction.children.iter().try_fold(0u64, |sum, child| {
                Some(sum.saturating_add(expression_bound(child, target)?))
            })
        }
        _ => None,
    }
}

/// [`expression_bound`] of a filter pushed into a scan.
pub fn table_filter_bound(filter: &TableFilter) -> Option<u64> {
    match filter {
        TableFilter::ConstantComparison {
            op: CompareOp::Equal,
            constant,
        } if !constant.is_null() => Some(1),
        TableFilter::In(values) => Some(non_null_count(values.iter())),
        TableFilter::And(children) => children.iter().filter_map(table_filter_bound).min(),
        TableFilter::Or(children) => children.iter().try_fold(0u64, |sum, child| {
            Some(sum.saturating_add(table_filter_bound(child)?))
        }),
        TableFilter::Expression(filter) => {
            let filter = filter.as_any().downcast_ref::<ExpressionTableFilter>()?;
            expression_bound(&filter.expression, None)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_types::LogicalType;

    fn column(table: u64) -> Expression {
        Expression::column_ref("x", LogicalType::INTEGER, ColumnBinding::new(table, 0), 0)
    }

    fn equal(table: u64, value: i32) -> Expression {
        Expression::comparison(
            ExpressionType::CompareEqual,
            column(table),
            Expression::constant(Value::integer(value)),
        )
    }

    #[test]
    fn filter_bounds_need_all_alternatives_but_only_one_conjunct() {
        let key = Some(ColumnBinding::new(1, 0));
        let alternatives = vec![equal(1, 3), equal(2, 4)];
        assert_eq!(
            expression_bound(
                &Expression::conjunction(ExpressionType::ConjunctionOr, alternatives.clone()),
                key
            ),
            None
        );
        assert_eq!(
            expression_bound(
                &Expression::conjunction(ExpressionType::ConjunctionAnd, alternatives),
                key
            ),
            Some(1)
        );
        let choices = Expression::operator(
            ExpressionType::CompareIn,
            LogicalType::BOOLEAN,
            vec![
                column(1),
                Expression::constant(Value::integer(7)),
                Expression::constant(Value::integer(7)),
                Expression::constant(Value::null(LogicalType::INTEGER)),
            ],
        );
        assert_eq!(expression_bound(&choices, key), Some(1));
    }
}
