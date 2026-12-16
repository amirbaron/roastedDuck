//! Rewriting correlated references into the decorrelated plan (DuckDB 2.0.1's
//! `planner/subquery/rewrite_correlated_expressions.cpp`).

use std::collections::HashMap;

use roastedduck_common::{Error, Result};
use roastedduck_types::LogicalType;

use crate::ColumnBinding;
use crate::ExpressionType;
use crate::expression::{BoundCaseCheck, BoundCaseExpression, Expression, ExpressionKind};
use crate::operator::{LogicalKind, LogicalOperator};

/// The columns that stand in for an aggregate of a group the decorrelated plan did not
/// produce (DuckDB's `CorrelatedAggregateReplacement`): NULL `marker` means the group was
/// missing, and `empty_result` holds the aggregate's value over no rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CorrelatedAggregateReplacement {
    pub marker: ColumnBinding,
    pub empty_result: ColumnBinding,
}

/// Rewrites correlated references through converted algebra, stopping at unconverted
/// dependent-join children (DuckDB's `RewriteCorrelatedExpressions::Rewrite`).
/// `current_binding_map` maps each correlated column's base binding to the binding that
/// carries it at `op`; `correlated_aliases` maps every binding known to stand for a
/// correlated column to its base binding, and learns the new bindings.
pub(crate) fn rewrite_correlated_expressions(
    op: &mut LogicalOperator,
    current_binding_map: &HashMap<ColumnBinding, ColumnBinding>,
    correlated_aliases: &mut HashMap<ColumnBinding, ColumnBinding>,
) -> Result<()> {
    let mut rewriter = Rewriter {
        current_binding_map,
        correlated_aliases,
    };
    rewriter.visit_operator(op)
}

struct Rewriter<'a> {
    current_binding_map: &'a HashMap<ColumnBinding, ColumnBinding>,
    correlated_aliases: &'a mut HashMap<ColumnBinding, ColumnBinding>,
}

impl Rewriter<'_> {
    /// DuckDB's `RegisterCorrelatedBinding`.
    fn register(&mut self, source: ColumnBinding, target: ColumnBinding) -> Result<()> {
        let base = *self
            .correlated_aliases
            .get(&source)
            .ok_or_else(|| Error::internal("correlated binding without a base binding"))?;
        self.correlated_aliases.entry(target).or_insert(base);
        Ok(())
    }

    fn current(&self, base: ColumnBinding) -> Result<ColumnBinding> {
        self.current_binding_map
            .get(&base)
            .copied()
            .ok_or_else(|| Error::internal("correlated column without a current binding"))
    }

    fn visit_operator(&mut self, op: &mut LogicalOperator) -> Result<()> {
        if let LogicalKind::DependentJoin(join) = &mut op.kind {
            // Update the bindings of the dependent join's correlated columns; its children
            // are not converted yet.
            let mut registrations = Vec::new();
            for column in &mut join.correlated_columns {
                if let Some(&base) = self.correlated_aliases.get(&column.binding) {
                    let current = self.current(base)?;
                    registrations.push((column.binding, current));
                    column.binding = current;
                }
            }
            for (source, target) in registrations {
                self.register(source, target)?;
            }
        } else {
            roastedduck_common::stack::grow(|| {
                for child in &mut op.children {
                    self.visit_operator(child)?;
                }
                Ok::<_, Error>(())
            })?;
        }
        op.try_for_each_expression_mut(|expression| self.visit_expression(expression))
    }

    fn visit_expression(&mut self, expression: &mut Expression) -> Result<()> {
        if let ExpressionKind::ColumnRef(column) = &mut expression.kind {
            if column.depth == 0 {
                return Ok(());
            }
            let Some(&base) = self.correlated_aliases.get(&column.binding) else {
                return Ok(());
            };
            let current = self.current(base)?;
            let original = column.binding;
            column.depth = 0;
            if original == current {
                return Ok(());
            }
            column.binding = current;
            // The current representative is produced inside the converted algebra: a
            // reference to it is local whatever the original binder depth.
            return self.register(original, current);
        }
        roastedduck_common::stack::grow(|| {
            expression.try_for_each_child_mut(|child| self.visit_expression(child))
        })
    }
}

/// Replaces the NULLs of missing aggregate groups with the aggregate's empty-input result
/// (DuckDB's `RewriteCorrelatedAggregates::Rewrite`).
pub(crate) fn rewrite_correlated_aggregates(
    op: &mut LogicalOperator,
    replacement_map: &HashMap<ColumnBinding, CorrelatedAggregateReplacement>,
) {
    roastedduck_common::stack::grow(|| {
        for child in &mut op.children {
            rewrite_correlated_aggregates(child, replacement_map);
        }
    });
    op.for_each_expression_mut(|expression| rewrite_aggregate_expression(expression, replacement_map));
}

fn rewrite_aggregate_expression(
    expression: &mut Expression,
    replacement_map: &HashMap<ColumnBinding, CorrelatedAggregateReplacement>,
) {
    if let ExpressionKind::ColumnRef(column) = &expression.kind
        && let Some(replacement) = replacement_map.get(&column.binding)
    {
        // CASE WHEN the group is missing THEN EMPTY_RESULT ELSE AGGREGATE END.
        let return_type = expression.return_type.clone();
        let check = Expression::operator(
            ExpressionType::OperatorIsNull,
            LogicalType::BOOLEAN,
            vec![Expression::column_ref(
                "",
                LogicalType::BIGINT,
                replacement.marker,
                0,
            )],
        );
        let result_if_true = Expression::column_ref("", return_type.clone(), replacement.empty_result, 0);
        let result_if_false = std::mem::replace(
            expression,
            Expression::constant(roastedduck_types::Value::null(LogicalType::SQLNULL)),
        );
        *expression = Expression::new(
            ExpressionType::CaseExpr,
            return_type,
            ExpressionKind::Case(Box::new(BoundCaseExpression {
                case_checks: vec![BoundCaseCheck {
                    when_expr: check,
                    then_expr: result_if_true,
                }],
                else_expr: result_if_false,
            })),
        );
        return;
    }
    roastedduck_common::stack::grow(|| {
        expression.for_each_child_mut(|child| rewrite_aggregate_expression(child, replacement_map));
    });
}
