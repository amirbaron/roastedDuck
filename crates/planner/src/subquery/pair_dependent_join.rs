//! Rewriting non-inner join conditions whose subqueries reference both sides (DuckDB
//! 2.0.1's `planner/subquery/pair_dependent_join.cpp`): the condition becomes a filter on
//! one side inside a LATERAL join with the other, or for FULL OUTER joins the
//! match-domain plan of [`super::pair_dependent_full_outer_join`].

use std::collections::HashSet;

use roastedduck_ast::JoinType;
use roastedduck_common::{Error, Result};

use super::pair_dependent_full_outer_join::plan_pair_dependent_full_outer_join;
use crate::binder::Binder;
use crate::binder::query_node::plan_lateral_join_with;
use crate::binder::tableref::{JoinSide, table_references};
use crate::binding_rewrite::{BindingReplacementGraph, ColumnBindingLayout};
use crate::expression::{Expression, ExpressionKind};
use crate::expression_binder::insert_lateral_scope;
use crate::operator::{LogicalKind, LogicalOperator};

/// DuckDB's `RecursiveDependentJoinPlanner::PlanPairDependentLateralJoin`.
fn plan_pair_dependent_lateral_join(
    binder: &Binder,
    left: LogicalOperator,
    right: LogicalOperator,
    condition: Expression,
    left_bindings: &HashSet<u64>,
    join_type: JoinType,
) -> Result<LogicalOperator> {
    let mut right = LogicalOperator::filter(condition, right);
    let mut correlated_columns = insert_lateral_scope(&mut right, left_bindings);
    if correlated_columns.is_empty() {
        return Err(Error::internal(
            "Pair-dependent join condition did not produce lateral correlations",
        ));
    }
    plan_lateral_join_with(binder, left, right, &mut correlated_columns, join_type, None)
}

/// DuckDB's `HasPairDependentSubquery`.
fn has_pair_dependent_subquery(expression: &Expression, left: &HashSet<u64>, right: &HashSet<u64>) -> bool {
    if matches!(expression.kind, ExpressionKind::Subquery(_))
        && JoinSide::current(expression, left, right) == JoinSide::Both
    {
        return true;
    }
    roastedduck_common::stack::grow(|| {
        expression
            .children()
            .into_iter()
            .any(|child| has_pair_dependent_subquery(child, left, right))
    })
}

/// DuckDB's `SupportsPairDependentRewrite`.
const fn supports_pair_dependent_rewrite(join_type: JoinType) -> bool {
    matches!(
        join_type,
        JoinType::Left
            | JoinType::Right
            | JoinType::Semi
            | JoinType::Anti
            | JoinType::RightSemi
            | JoinType::RightAnti
            | JoinType::Outer
    )
}

/// DuckDB's `CanRewritePairDependentJoinCondition`.
fn can_rewrite_pair_dependent_join_condition(op: &LogicalOperator) -> bool {
    let LogicalKind::AnyJoin {
        condition, join_type, ..
    } = &op.kind
    else {
        return false;
    };
    if op.children.len() != 2 || !supports_pair_dependent_rewrite(*join_type) {
        return false;
    }
    let left = table_references(&op.children[0]);
    let right = table_references(&op.children[1]);
    has_pair_dependent_subquery(condition, &left, &right)
}

/// A projection restoring `expected_bindings` when the rewritten join emits them in another
/// order (DuckDB's `RestoreJoinOutput`).
fn restore_join_output(
    binder: &Binder,
    mut plan: LogicalOperator,
    expected_bindings: &[crate::ColumnBinding],
    replacements: &mut BindingReplacementGraph,
) -> Result<LogicalOperator> {
    plan.resolve_operator_types()?;
    let output =
        ColumnBindingLayout::with_context(plan.column_bindings(), "normalized pair-dependent join output");
    if output.has_same_layout(expected_bindings) {
        return Ok(plan);
    }
    let mut expressions = Vec::with_capacity(expected_bindings.len());
    for binding in expected_bindings {
        let position = output.position(*binding)?;
        expressions.push(Expression::column_ref(
            "",
            plan.types[position].clone(),
            *binding,
            0,
        ));
    }
    let projection = LogicalOperator::projection(binder.generate_table_index(), expressions, plan);
    let projection_bindings = projection.column_bindings();
    for (expected, projected) in expected_bindings.iter().zip(projection_bindings) {
        replacements.add(*expected, projected)?;
    }
    Ok(projection)
}

/// DuckDB's `RecursiveDependentJoinPlanner::TryRewritePairDependentJoinCondition`.
pub(crate) fn try_rewrite_pair_dependent_join_condition(
    binder: &mut Binder,
    op: &mut LogicalOperator,
    replacements: &mut BindingReplacementGraph,
) -> Result<bool> {
    if !can_rewrite_pair_dependent_join_condition(op) {
        return Ok(false);
    }
    let LogicalKind::AnyJoin { join_type, .. } = &op.kind else {
        return Ok(false);
    };
    let join_type = *join_type;
    let expected_bindings = op.column_bindings();
    let left_bindings = table_references(&op.children[0]);
    let right_bindings = table_references(&op.children[1]);
    if join_type == JoinType::Outer {
        op.children[0].resolve_operator_types()?;
        op.children[1].resolve_operator_types()?;
        if op.children[0].column_bindings().is_empty() || op.children[1].column_bindings().is_empty() {
            return Ok(false);
        }
    }
    let LogicalKind::AnyJoin { condition, .. } = &mut op.kind else {
        return Ok(false);
    };
    let condition = std::mem::replace(
        &mut **condition,
        Expression::constant(roastedduck_types::Value::boolean(true)),
    );
    let right = op
        .children
        .pop()
        .ok_or_else(|| Error::internal("join without inputs"))?;
    let left = op
        .children
        .pop()
        .ok_or_else(|| Error::internal("join without inputs"))?;
    *op = match join_type {
        JoinType::Left | JoinType::Semi | JoinType::Anti => {
            plan_pair_dependent_lateral_join(binder, left, right, condition, &left_bindings, join_type)?
        }
        JoinType::Right => {
            let plan = plan_pair_dependent_lateral_join(
                binder,
                right,
                left,
                condition,
                &right_bindings,
                JoinType::Left,
            )?;
            restore_join_output(binder, plan, &expected_bindings, replacements)?
        }
        JoinType::RightSemi | JoinType::RightAnti => {
            let normalized = if join_type == JoinType::RightSemi {
                JoinType::Semi
            } else {
                JoinType::Anti
            };
            plan_pair_dependent_lateral_join(binder, right, left, condition, &right_bindings, normalized)?
        }
        JoinType::Outer => {
            let (plan, output_replacements) = plan_pair_dependent_full_outer_join(
                binder,
                condition,
                left,
                right,
                &left_bindings,
                &right_bindings,
            )?;
            *replacements = output_replacements;
            plan
        }
        _ => return Err(Error::internal("unsupported pair-dependent join type")),
    };
    Ok(true)
}
