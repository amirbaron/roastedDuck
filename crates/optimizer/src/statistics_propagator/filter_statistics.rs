//! Early filter simplification from DuckDB's `FilterStatisticsOptimizer`.
//! A predicate spanning tables may become local to one input once statistics
//! eliminate a disjunct. Only then is another pushdown pass needed.

use std::collections::BTreeSet;

use roastedduck_ast::ExpressionType;
use roastedduck_planner::{Expression, ExpressionKind, LogicalOperator, LogicalOperatorType};
use roastedduck_types::Value;

use super::StatisticsPropagator;
use super::operator::is_constant_or_null;
use crate::expression_util::enumerate_expression;

pub(super) fn bindings(expr: &Expression) -> BTreeSet<u64> {
    let mut tables = BTreeSet::new();
    enumerate_expression(expr, &mut |child| {
        if let Some(column) = child.as_column_ref()
            && column.depth == 0
        {
            tables.insert(column.binding.table_index);
        }
    });
    tables
}

pub(crate) fn needs_filter_statistics(plan: &LogicalOperator) -> bool {
    let mut nodes = vec![plan];
    let mut found = false;
    while let Some(node) = nodes.pop() {
        match node.operator_type() {
            LogicalOperatorType::LogicalDelimJoin => return false,
            LogicalOperatorType::LogicalFilter if !found => {
                found = node.expressions.iter().any(|expr| bindings(expr).len() > 1);
            }
            _ => {}
        }
        nodes.extend(&node.children);
    }
    found
}

impl StatisticsPropagator<'_> {
    /// In a filter, FALSE and NULL both reject a row. This reduction is
    /// valid under AND/OR but must not escape into scalar expressions.
    pub(super) fn simplify_filter(&self, condition: &mut Expression) {
        let is_and = condition.expression_type == ExpressionType::ConjunctionAnd;
        let ExpressionKind::Conjunction(conjunction) = &mut condition.kind else {
            return;
        };
        let mut decided = false;
        conjunction.children.retain_mut(|child| {
            if decided {
                return false;
            }
            self.simplify_filter(child);
            let is_true = self.expression_is_constant(child, &Value::boolean(true));
            let rejected = self.expression_is_constant(child, &Value::boolean(false))
                || is_constant_or_null(child, false);
            decided = if is_and { rejected } else { is_true };
            !is_true && !rejected
        });
        if decided || conjunction.children.is_empty() {
            *condition = Expression::constant(Value::boolean(is_and != decided));
        } else if conjunction.children.len() == 1 {
            *condition = conjunction.children.remove(0);
        }
    }
}
