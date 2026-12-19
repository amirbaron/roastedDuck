//! Dense `ROW_NUMBER` over unfiltered native scans (DuckDB's `RowNumberRewriter`).

use roastedduck_ast::ExpressionType;
use roastedduck_planner::{ColumnBinding, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_storage::COLUMN_IDENTIFIER_ROW_NUMBER;
use roastedduck_types::{ColumnIndex, LogicalType};

use crate::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};

pub(crate) fn rewrite(plan: &mut LogicalOperator) {
    let mut replacer = ColumnBindingReplacer::default();
    visit(plan, &mut replacer);
    if !replacer.replacement_bindings.is_empty() {
        replacer.visit_operator(plan);
    }
}

fn visit(op: &mut LogicalOperator, replacer: &mut ColumnBindingReplacer) {
    for child in &mut op.children {
        visit(child, replacer);
    }
    let LogicalKind::Window { window_index } = op.kind else {
        return;
    };
    let [expr] = op.expressions.as_slice() else { return };
    let ExpressionKind::Window(window) = &expr.kind else {
        return;
    };
    if expr.expression_type != ExpressionType::WindowRowNumber
        || !window.partitions.is_empty()
        || !window.orders.is_empty()
        || !window.arg_orders.is_empty()
    {
        return;
    }
    let [child] = op.children.as_mut_slice() else {
        return;
    };
    let LogicalKind::Get(get) = &mut child.kind else {
        return;
    };
    // A file-local number from a table function has different semantics.
    // Also keep a real window whenever the scan might discard or reorder rows.
    if !get.is_native_table()
        || !get.table_filters.is_empty()
        || get.dynamic_filters.is_some()
        || get.sample_options.is_some()
        || get.row_group_order.is_some()
        || !child.children.is_empty()
    {
        return;
    }
    let index = get.column_ids.len() as u64;
    get.column_ids
        .push(ColumnIndex::new(COLUMN_IDENTIFIER_ROW_NUMBER));
    if !get.projection_ids.is_empty() {
        get.projection_ids.push(index);
    }
    child.types.push(LogicalType::BIGINT);
    replacer.replacement_bindings.push(ReplacementBinding::new(
        ColumnBinding::new(window_index, 0),
        ColumnBinding::new(get.table_index, index),
    ));
    *op = op.children.remove(0);
}
