//! Rebasing a subtree onto a new lateral scope (DuckDB 2.0.1's `LateralScopeInserter` in
//! `expression_binder/lateral_binder.cpp`).

use std::collections::HashSet;

use crate::ColumnBinding;
use crate::binder::{CorrelatedColumnInfo, CorrelatedColumns};
use crate::expression::{Expression, ExpressionKind};
use crate::operator::{LogicalKind, LogicalOperator};

/// References to `lateral_bindings`, and references that already leave the subtree, move
/// one level deeper; the columns of `lateral_bindings` it references become the correlated
/// columns of the new scope.
struct LateralScopeInserter<'a> {
    lateral_bindings: &'a HashSet<u64>,
    local_bindings: HashSet<u64>,
    correlated_columns: CorrelatedColumns,
    scope_depth: u64,
}

impl LateralScopeInserter<'_> {
    fn collect_local_bindings(&mut self, op: &LogicalOperator) {
        for binding in op.column_bindings() {
            self.local_bindings.insert(binding.table_index);
        }
        roastedduck_common::stack::grow(|| {
            for child in &op.children {
                self.collect_local_bindings(child);
            }
        });
    }

    fn needs_rebase(&self, binding: ColumnBinding, depth: u64, current_scope_depth: u64) -> bool {
        if self.local_bindings.contains(&binding.table_index) {
            return false;
        }
        if self.lateral_bindings.contains(&binding.table_index) {
            return true;
        }
        if current_scope_depth == 0 {
            depth > 0
        } else {
            depth > current_scope_depth
        }
    }

    /// DuckDB's `AddCorrelation`.
    fn add_correlation(&mut self, info: CorrelatedColumnInfo) {
        if !self.correlated_columns.contains(info.binding) {
            self.correlated_columns.add_column(info);
        }
    }

    fn adjust_correlated_columns(&mut self, columns: &mut CorrelatedColumns, current_scope_depth: u64) {
        for column in columns.iter_mut() {
            if !self.needs_rebase(column.binding, column.depth, current_scope_depth) {
                continue;
            }
            column.depth += 1;
            self.add_correlation(column.clone());
        }
    }

    fn visit_operator(&mut self, op: &mut LogicalOperator) {
        match &mut op.kind {
            LogicalKind::DependentJoin(join) => {
                let mut columns = std::mem::take(&mut join.correlated_columns);
                self.adjust_correlated_columns(&mut columns, self.scope_depth + 1);
                join.correlated_columns = columns;
                self.scope_depth += 1;
                self.visit_children_and_expressions(op);
                self.scope_depth -= 1;
                return;
            }
            LogicalKind::RecursiveCte {
                correlated_columns, ..
            }
            | LogicalKind::MaterializedCte {
                correlated_columns, ..
            } => {
                let mut columns = std::mem::take(correlated_columns);
                self.adjust_correlated_columns(&mut columns, self.scope_depth);
                *correlated_columns = columns;
            }
            _ => {}
        }
        self.visit_children_and_expressions(op);
    }

    fn visit_children_and_expressions(&mut self, op: &mut LogicalOperator) {
        roastedduck_common::stack::grow(|| {
            for child in &mut op.children {
                self.visit_operator(child);
            }
            op.for_each_expression_mut(|expression| self.visit_expression(expression));
        });
    }

    fn visit_expression(&mut self, expression: &mut Expression) {
        match &mut expression.kind {
            ExpressionKind::ColumnRef(column) => {
                if self.needs_rebase(column.binding, column.depth, self.scope_depth) {
                    column.depth += 1;
                    if let Some(info) = CorrelatedColumnInfo::from_expression(expression) {
                        self.add_correlation(info);
                    }
                }
                return;
            }
            ExpressionKind::Subquery(subquery) => {
                let mut columns = std::mem::take(&mut subquery.binder.correlated_columns);
                self.adjust_correlated_columns(&mut columns, self.scope_depth + 1);
                subquery.binder.correlated_columns = columns;
                self.collect_local_bindings(&subquery.subquery.plan);
                self.scope_depth += 1;
                self.visit_operator(&mut subquery.subquery.plan);
                self.scope_depth -= 1;
            }
            _ => {}
        }
        roastedduck_common::stack::grow(|| {
            expression.for_each_child_mut(|child| self.visit_expression(child));
        });
    }
}

/// DuckDB 2.0.1's `LateralBinder::InsertLateralScope`: the correlated columns of the new
/// lateral scope over `op`.
pub(crate) fn insert_lateral_scope(
    op: &mut LogicalOperator,
    lateral_bindings: &HashSet<u64>,
) -> CorrelatedColumns {
    let mut inserter = LateralScopeInserter {
        lateral_bindings,
        local_bindings: HashSet::new(),
        correlated_columns: CorrelatedColumns::default(),
        scope_depth: 0,
    };
    inserter.collect_local_bindings(op);
    inserter.visit_operator(op);
    inserter.correlated_columns
}
