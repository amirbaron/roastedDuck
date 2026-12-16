//! A plan dump with column bindings, for debugging binding rewrites (set
//! `ROASTEDDUCK_DEBUG_PLAN` to print each statement's plan after decorrelation).

use std::fmt::Write as _;

use super::{LogicalKind, LogicalOperator};
use crate::expression::{Expression, ExpressionKind};

fn expression(e: &Expression, out: &mut String) {
    match &e.kind {
        ExpressionKind::ColumnRef(column) => {
            let _ = write!(out, "#[{}.{}]", column.binding.table_index, column.binding.column_index);
            if column.depth > 0 {
                let _ = write!(out, "^{}", column.depth);
            }
        }
        ExpressionKind::Subquery(subquery) => {
            out.push_str("SUBQUERY(corr=[");
            for column in &subquery.binder.correlated_columns {
                let _ = write!(
                    out,
                    "#[{}.{}]^{} ",
                    column.binding.table_index, column.binding.column_index, column.depth
                );
            }
            out.push_str("] plan=\n");
            render(&subquery.subquery.plan, 6, out);
            out.push(')');
        }
        _ => {
            let children = e.children();
            if children.is_empty() {
                out.push_str(&String::from_utf8_lossy(&e.to_bytes()));
            } else {
                let _ = write!(out, "{:?}(", e.expression_type);
                for (i, child) in children.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    expression(child, out);
                }
                out.push(')');
            }
        }
    }
}

fn render(op: &LogicalOperator, depth: usize, out: &mut String) {
    let _ = write!(out, "{}{:?}", "  ".repeat(depth), op.operator_type());
    let bindings: Vec<String> = op
        .column_bindings()
        .iter()
        .map(|b| format!("{}.{}", b.table_index, b.column_index))
        .collect();
    let _ = write!(out, " out=[{}]", bindings.join(" "));
    match &op.kind {
        LogicalKind::ComparisonJoin(join) => {
            let _ = write!(
                out,
                " {:?} lmap={:?} rmap={:?} mark={} conds=[",
                join.join_type, join.left_projection_map, join.right_projection_map, join.mark_index
            );
            for c in &join.conditions {
                expression(&c.left, out);
                let _ = write!(out, " {:?} ", c.comparison);
                expression(&c.right, out);
                out.push_str("; ");
            }
            out.push_str("] dup=[");
            for e in &join.duplicate_eliminated_columns {
                expression(e, out);
                out.push(' ');
            }
            out.push(']');
            if let Some(predicate) = &join.predicate {
                out.push_str(" pred=");
                expression(predicate, out);
            }
        }
        LogicalKind::AnyJoin {
            join_type,
            condition,
            left_projection_map,
            right_projection_map,
            ..
        } => {
            let _ = write!(out, " {join_type:?} lmap={left_projection_map:?} rmap={right_projection_map:?} cond=");
            expression(condition, out);
        }
        LogicalKind::DependentJoin(join) => {
            let _ = write!(out, " {:?} corr=[", join.join.join_type);
            for column in &join.correlated_columns {
                let _ = write!(
                    out,
                    "#[{}.{}]^{} ",
                    column.binding.table_index, column.binding.column_index, column.depth
                );
            }
            out.push(']');
        }
        LogicalKind::Filter { projection_map } => {
            let _ = write!(out, " map={projection_map:?}");
        }
        LogicalKind::Aggregate(aggregate) => {
            out.push_str(" groups=[");
            for g in &aggregate.groups {
                expression(g, out);
                out.push_str(", ");
            }
            out.push(']');
        }
        LogicalKind::CteRef {
            cte_index,
            correlated_columns,
            ..
        } => {
            let _ = write!(out, " cte={cte_index} corr={correlated_columns}");
        }
        _ => {}
    }
    if !op.expressions.is_empty() {
        out.push_str(" exprs=[");
        for e in &op.expressions {
            expression(e, out);
            out.push_str(", ");
        }
        out.push(']');
    }
    out.push('\n');
    for child in &op.children {
        render(child, depth + 1, out);
    }
}

/// Whether `ROASTEDDUCK_DEBUG_PLAN` is set (read once per process).
pub fn debug_plan_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var_os("ROASTEDDUCK_DEBUG_PLAN").is_some())
}

/// The plan with its column bindings, one operator per line.
pub fn debug_plan(op: &LogicalOperator) -> String {
    let mut out = String::new();
    render(op, 0, &mut out);
    out
}
