//! Copying a plan subtree with fresh table indexes (DuckDB's `LogicalOperatorDeepCopy`
//! and `TableBindingReplacer`), so that the copy can be used next to the original.

use std::collections::HashMap;

use roastedduck_ast::JoinType;
use roastedduck_planner::{Expression, ExpressionKind, LogicalKind, LogicalOperator};

use crate::optimizer::Optimizer;

/// A copy of `op` whose operators define new table indexes, with every column
/// reference in the copy following them. `None` if it scans an object of this process, which may
/// give its rows only once.
pub fn deep_copy(optimizer: &Optimizer, op: &LogicalOperator) -> Option<LogicalOperator> {
    if !can_copy(op) {
        return None;
    }
    let mut copy = op.clone();
    let mut replacements = HashMap::new();
    replace_table_indexes(optimizer, &mut copy, &mut replacements);
    replace_bindings(&mut copy, &replacements);
    Some(copy)
}

/// Whether [`deep_copy`] can copy `op`.
pub fn can_copy(op: &LogicalOperator) -> bool {
    !matches!(&op.kind, LogicalKind::Get(get) if get.process_local) && op.children.iter().all(can_copy)
}

/// Gives every operator below and including `op` new table indexes, children first.
fn replace_table_indexes(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    replacements: &mut HashMap<u64, u64>,
) {
    for child in &mut op.children {
        replace_table_indexes(optimizer, child, replacements);
    }
    if let LogicalKind::EmptyResult { bindings, .. } = &op.kind {
        // The operators that defined these tables are gone.
        for binding in bindings {
            replacements
                .entry(binding.table_index)
                .or_insert_with(|| optimizer.generate_table_index());
        }
        return;
    }
    let mut replace = |index: &mut u64| {
        let new_index = optimizer.generate_table_index();
        replacements.insert(*index, new_index);
        *index = new_index;
    };
    match &mut op.kind {
        LogicalKind::Projection { table_index }
        | LogicalKind::ChunkGet { table_index, .. }
        | LogicalKind::DelimGet { table_index, .. }
        | LogicalKind::ExpressionGet { table_index, .. }
        | LogicalKind::DummyScan { table_index }
        | LogicalKind::CteRef { table_index, .. }
        | LogicalKind::SetOperation { table_index, .. }
        | LogicalKind::RecursiveCte { table_index, .. }
        | LogicalKind::MaterializedCte { table_index, .. } => replace(table_index),
        LogicalKind::Aggregate(aggregate) => {
            replace(&mut aggregate.group_index);
            replace(&mut aggregate.aggregate_index);
            replace(&mut aggregate.groupings_index);
        }
        LogicalKind::Window { window_index } => replace(window_index),
        LogicalKind::Unnest { unnest_index } => replace(unnest_index),
        LogicalKind::Pivot { pivot_index, .. } => replace(pivot_index),
        LogicalKind::Get(get) => replace(&mut get.table_index),
        LogicalKind::ComparisonJoin(join) if join.join_type == JoinType::Mark => {
            replace(&mut join.mark_index);
        }
        LogicalKind::DependentJoin(join) if join.join.join_type == JoinType::Mark => {
            replace(&mut join.join.mark_index);
        }
        LogicalKind::AnyJoin {
            join_type: JoinType::Mark,
            mark_index,
            ..
        } => replace(mark_index),
        LogicalKind::Insert(insert) => replace(&mut insert.table_index),
        LogicalKind::Delete(delete) => replace(&mut delete.table_index),
        LogicalKind::Update(update) => replace(&mut update.table_index),
        LogicalKind::CopyToFile(copy) => replace(&mut copy.table_index),
        LogicalKind::MergeInto(merge) => replace(&mut merge.table_index),
        _ => {}
    }
}

/// Points the column references and CTE references of the copy at the new table indexes
/// (DuckDB's `TableBindingReplacer`).
fn replace_bindings(op: &mut LogicalOperator, replacements: &HashMap<u64, u64>) {
    match &mut op.kind {
        LogicalKind::SecureView(view) => {
            if let Some(source) = &mut view.source {
                for (binding, _) in &mut source.outputs {
                    if let Some(&index) = replacements.get(&binding.table_index) {
                        binding.table_index = index;
                    }
                }
            }
        }
        LogicalKind::EmptyResult { bindings, .. } => {
            for binding in bindings {
                if let Some(&index) = replacements.get(&binding.table_index) {
                    binding.table_index = index;
                }
            }
        }
        LogicalKind::CteRef { cte_index, .. } => {
            if let Some(&new_index) = replacements.get(cte_index) {
                *cte_index = new_index;
            }
        }
        LogicalKind::RecursiveCte {
            correlated_columns, ..
        } => {
            for column in correlated_columns.iter_mut() {
                if let Some(&new_index) = replacements.get(&column.binding.table_index) {
                    column.binding.table_index = new_index;
                }
            }
        }
        LogicalKind::MaterializedCte {
            correlated_columns,
            filter_dependency,
            ..
        } => {
            for column in correlated_columns.iter_mut() {
                if let Some(&new_index) = replacements.get(&column.binding.table_index) {
                    column.binding.table_index = new_index;
                }
            }
            // DuckDB copies through serialization, which does not keep the dependency.
            *filter_dependency = None;
        }
        LogicalKind::DependentJoin(join) => {
            for column in &mut join.correlated_columns {
                if let Some(&new_index) = replacements.get(&column.binding.table_index) {
                    column.binding.table_index = new_index;
                }
            }
        }
        _ => {}
    }
    for child in &mut op.children {
        replace_bindings(child, replacements);
    }
    op.for_each_expression_mut(|expression| replace_expression_bindings(expression, replacements));
}

fn replace_expression_bindings(expression: &mut Expression, replacements: &HashMap<u64, u64>) {
    if let ExpressionKind::ColumnRef(column) = &mut expression.kind
        && let Some(&new_index) = replacements.get(&column.binding.table_index)
    {
        column.binding.table_index = new_index;
    }
    expression.for_each_child_mut(|child| replace_expression_bindings(child, replacements));
}
