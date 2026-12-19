//! Push a unary function into a reader only if every use of its
//! input requests the same value. A passthrough projection (such as a
//! simple view) may sit between a use and the scan.

use roastedduck_common::Result;
use roastedduck_planner::{ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_types::LogicalType;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
struct Analysis {
    scans: HashSet<u64>,
    passthrough: HashMap<u64, Vec<ColumnBinding>>,
    // None denotes a conflict, either a bare column or different calls.
    calls: HashMap<ColumnBinding, Option<Expression>>,
    pushed: HashMap<ColumnBinding, LogicalType>,
}

impl Analysis {
    fn register(&mut self, op: &LogicalOperator) {
        for child in &op.children {
            self.register(child);
        }
        match &op.kind {
            LogicalKind::Get(get) if get.function.projection_expression_pushdown.is_some() => {
                self.scans.insert(get.table_index);
            }
            LogicalKind::Projection { table_index } if !op.expressions.is_empty() => {
                let Some(child) = op.children.first() else { return };
                let get = if matches!(child.kind, LogicalKind::Limit { .. }) {
                    child.children.first()
                } else {
                    Some(child)
                };
                if matches!(get.map(|op|&op.kind),Some(LogicalKind::Get(get)) if self.scans.contains(&get.table_index))
                    && let Some(bindings) = op
                        .expressions
                        .iter()
                        .map(|e| e.as_column_ref().map(|c| c.binding))
                        .collect::<Option<Vec<_>>>()
                {
                    self.passthrough.insert(*table_index, bindings);
                }
            }
            _ => {}
        }
    }

    fn resolve(&self, binding: ColumnBinding) -> Option<ColumnBinding> {
        if self.scans.contains(&binding.table_index) {
            return Some(binding);
        }
        self.passthrough
            .get(&binding.table_index)?
            .get(binding.column_index as usize)
            .copied()
    }

    fn input(&self, expr: &Expression) -> Option<ColumnBinding> {
        let ExpressionKind::Function(call) = &expr.kind else {
            return None;
        };
        let [child] = call.children.as_slice() else {
            return None;
        };
        if !call.dropped_arguments.is_empty() || call.lambda.is_some() {
            return None;
        }
        self.resolve(child.as_column_ref()?.binding)
    }

    fn collect_expression(&mut self, expr: &Expression) {
        if let Some(binding) = self.input(expr) {
            let entry = self.calls.entry(binding).or_insert_with(|| Some(expr.clone()));
            if entry.as_ref().is_some_and(|previous| !previous.equals(expr)) {
                *entry = None;
            }
            return;
        }
        if let Some(column) = expr.as_column_ref()
            && let Some(binding) = self.resolve(column.binding)
        {
            self.calls.insert(binding, None);
            return;
        }
        for child in expr.children() {
            self.collect_expression(child);
        }
    }

    fn collect(&mut self, op: &LogicalOperator) {
        if !matches!(op.kind, LogicalKind::Projection {table_index} if self.passthrough.contains_key(&table_index))
        {
            op.for_each_expression(|expr| self.collect_expression(expr));
        }
        for child in &op.children {
            self.collect(child);
        }
    }

    fn push(&mut self, op: &mut LogicalOperator) {
        if let LogicalKind::Get(get) = &mut op.kind
            && let Some(callback) = &get.function.projection_expression_pushdown
        {
            for (index, column) in get.column_ids.iter().enumerate() {
                let binding = ColumnBinding::new(get.table_index, index as u64);
                let Some(Some(expr)) = self.calls.get(&binding) else {
                    continue;
                };
                let ExpressionKind::Function(call) = &expr.kind else {
                    continue;
                };
                let id = column.index as usize;
                if id >= get.returned_types.len()
                    || column.is_pushdown_extract()
                    || column.has_type()
                    || get.table_filters.filters.contains_key(&id)
                    || get.dynamic_filters.is_some()
                    || get
                        .column_ids
                        .iter()
                        .filter(|col| col.index == column.index)
                        .count()
                        != 1
                {
                    continue;
                }
                let Some(data) = get.bind_data.as_deref() else {
                    continue;
                };
                if let Some(bound) = callback(data, id, &call.function.name, &expr.return_type) {
                    get.bind_data = Some(bound);
                    get.returned_types[id] = expr.return_type.clone();
                    self.pushed.insert(binding, expr.return_type.clone());
                }
            }
        }
        for child in &mut op.children {
            self.push(child);
        }
    }

    fn rewrite(&self, expr: &mut Expression) {
        if let Some(binding) = self.input(expr)
            && let Some(ty) = self.pushed.get(&binding)
            && let ExpressionKind::Function(call) = &mut expr.kind
        {
            let mut column = call.children.remove(0);
            column.set_return_type(ty.clone());
            column.alias.clone_from(&expr.alias);
            *expr = column;
            return;
        }
        if let Some(column) = expr.as_column_ref()
            && let Some(binding) = self.resolve(column.binding)
            && let Some(ty) = self.pushed.get(&binding)
        {
            expr.set_return_type(ty.clone());
            return;
        }
        expr.for_each_child_mut(|child| self.rewrite(child));
    }

    fn replace(&self, op: &mut LogicalOperator) {
        op.for_each_expression_mut(|e| self.rewrite(e));
        for child in &mut op.children {
            self.replace(child);
        }
    }
}

pub(crate) fn optimize(plan: &mut LogicalOperator) -> Result<()> {
    let mut analysis = Analysis::default();
    analysis.register(plan);
    if !analysis.scans.is_empty() {
        analysis.collect(plan);
        analysis.push(plan);
        if !analysis.pushed.is_empty() {
            analysis.replace(plan);
            plan.resolve_operator_types()?;
        }
    }
    Ok(())
}
