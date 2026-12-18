//! DuckDB's ProjectionPullup. A projection below a join can hide another
//! join from the enumerator. Remove aliases and lift independent expressions
//! to the top of a contiguous region of filters and joins.

use std::collections::HashSet;

use roastedduck_ast::JoinType;
use roastedduck_common::Result;
use roastedduck_planner::binding_rewrite::{projection_map_mut, remap_projection_map};
use roastedduck_planner::{ColumnBinding, Expression, LogicalKind, LogicalOperator, LogicalOperatorType};

use crate::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};
use crate::expression_util::{can_throw, visit_column_refs};
use crate::optimizer::Optimizer;

pub fn optimize(optimizer: &Optimizer, root: &mut LogicalOperator) -> Result<()> {
    Pullup {
        optimizer,
        root,
        path: Vec::new(),
    }
    .visit(0)
}

struct Pullup<'a> {
    optimizer: &'a Optimizer,
    root: &'a mut LogicalOperator,
    /// Child indices from root. Moving a projection above the region adds
    /// a zero here so the remaining siblings still refer to the same nodes.
    path: Vec<usize>,
}

fn at<'a>(root: &'a LogicalOperator, path: &[usize]) -> &'a LogicalOperator {
    path.iter().fold(root, |op, &i| &op.children[i])
}

fn at_mut<'a>(root: &'a mut LogicalOperator, path: &[usize]) -> &'a mut LogicalOperator {
    path.iter().fold(root, |op, &i| &mut op.children[i])
}

fn has_join_below(mut op: &LogicalOperator) -> bool {
    while let [child] = op.children.as_slice() {
        op = child;
    }
    op.children.len() > 1
}

impl Pullup<'_> {
    /// Ancestors in the current region are eligible to be crossed.
    /// A new region resets this count and owns any inserted projections.
    fn visit(&mut self, ancestors: usize) -> Result<()> {
        let height = self.path.len();
        let result = roastedduck_common::stack::grow(|| self.visit_here(ancestors));
        if ancestors == 0 {
            self.path.truncate(height);
        }
        result
    }

    fn child(&mut self, index: usize, ancestors: usize) -> Result<()> {
        // A nested join can pull up a projection even when the outer region
        // stops at a MARK join. Repair maps from the inside out, after the
        // child has reached its final layout.
        let parent = at_mut(self.root, &self.path);
        let before = projection_map_mut(parent, index)
            .is_some_and(|map| !map.is_empty())
            .then(|| parent.children[index].column_bindings());
        self.path.push(index);
        let result = self.visit(ancestors);
        self.path.pop();
        result?;
        if let Some(before) = before {
            let parent = at_mut(self.root, &self.path);
            let after = parent.children[index].column_bindings();
            if let Some(map) = projection_map_mut(parent, index) {
                remap_projection_map(map, &before, &after);
            }
        }
        Ok(())
    }

    /// Preserve positional interfaces. A set operation exposes fresh
    /// bindings, while a DISTINCT or CTE may pass through child bindings.
    fn barrier(&mut self, index: usize, set_operation: bool) -> Result<()> {
        let parent = at_mut(self.root, &self.path);
        let parent_id = parent.node_id();
        let child = &mut parent.children[index];
        if !matches!(child.kind, LogicalKind::Projection { .. }) {
            child.resolve_operator_types()?;
            let table = self.optimizer.generate_table_index();
            let mut replacer = ColumnBindingReplacer::default();
            let mut expressions = Vec::new();
            for (i, (binding, ty)) in child.column_bindings().into_iter().zip(&child.types).enumerate() {
                expressions.push(Expression::column_ref(String::new(), ty.clone(), binding, 0));
                replacer.replacement_bindings.push(ReplacementBinding::new(
                    binding,
                    ColumnBinding::new(table, i as u64),
                ));
            }
            let mut projection = LogicalOperator::new(LogicalKind::Projection { table_index: table })
                .with_expressions(expressions);
            projection.estimated_cardinality = child.estimated_cardinality;
            let old = std::mem::replace(child, projection);
            child.children.push(old);
            let stop = if set_operation { parent_id } else { child.node_id() };
            replacer.visit_operator_until(self.root, Some(stop));
        }
        self.path.push(index);
        let result = self.child(0, 0);
        self.path.pop();
        result
    }

    fn visit_here(&mut self, ancestors: usize) -> Result<()> {
        use LogicalOperatorType as T;
        let op = at(self.root, &self.path);
        let children = op.children.len();
        match op.operator_type() {
            T::LogicalUnion | T::LogicalExcept | T::LogicalIntersect => {
                for i in 0..children {
                    self.barrier(i, true)?;
                }
                return Ok(());
            }
            T::LogicalDistinct
            | T::LogicalRecursiveCte
            | T::LogicalMaterializedCte
            | T::LogicalCopyToFile
            | T::LogicalPivot => {
                for i in 0..children {
                    self.barrier(i, false)?;
                }
                return Ok(());
            }
            T::LogicalComparisonJoin | T::LogicalAnyJoin if children == 2 => {
                let join_type = op.join_type();
                if !matches!(
                    join_type,
                    Some(JoinType::Mark | JoinType::Single | JoinType::RightSemi | JoinType::RightAnti)
                ) {
                    self.child(0, ancestors + 1)?;
                    if matches!(join_type, Some(JoinType::Semi | JoinType::Anti)) {
                        return self.barrier(1, false);
                    }
                    return self.child(1, ancestors + 1);
                }
            }
            T::LogicalFilter if children == 1 => return self.child(0, ancestors + 1),
            T::LogicalProjection if children == 1 && ancestors > 0 => return self.pull(ancestors),
            _ => {}
        }
        for i in 0..children {
            self.child(i, 0)?;
        }
        Ok(())
    }

    fn pull(&mut self, ancestors: usize) -> Result<()> {
        let top = self.path.len() - ancestors;
        let op = at(self.root, &self.path);
        let LogicalKind::Projection { table_index } = op.kind else {
            unreachable!()
        };
        let child = &op.children[0];
        // DISTINCT and UNNEST depend on this projection for pruning.
        if matches!(
            child.kind,
            LogicalKind::Distinct { .. } | LogicalKind::Unnest { .. }
        ) || op.expressions.iter().any(|e| e.is_volatile() || can_throw(e))
        {
            return self.child(0, 0);
        }
        let computed = op.expressions.iter().any(|e| e.as_column_ref().is_none());
        let protect_errors = has_join_below(child);
        let mut parent = at(self.root, &self.path[..top]);
        for &i in &self.path[top..] {
            // Do not evaluate computed expressions after NULL extension, or
            // invalidate existing positional maps that prune input columns.
            if computed
                && matches!(
                    parent.join_type(),
                    Some(JoinType::Left | JoinType::Right | JoinType::Outer)
                )
            {
                return self.child(0, 0);
            }
            let mapped = match &parent.kind {
                LogicalKind::ComparisonJoin(join) => {
                    !join.left_projection_map.is_empty() || !join.right_projection_map.is_empty()
                }
                LogicalKind::AnyJoin {
                    left_projection_map,
                    right_projection_map,
                    ..
                } => !left_projection_map.is_empty() || !right_projection_map.is_empty(),
                LogicalKind::Filter { projection_map } => !projection_map.is_empty(),
                _ => false,
            };
            if mapped {
                return self.child(0, 0);
            }
            let mut blocked = false;
            parent.for_each_expression(|expr| {
                let throws = protect_errors && can_throw(expr);
                visit_column_refs(expr, &mut |reference| {
                    let binding = reference.binding;
                    if binding.table_index == table_index {
                        blocked |= throws
                            || op
                                .expressions
                                .get(binding.column_index as usize)
                                .is_none_or(|e| e.as_column_ref().is_none());
                    }
                });
            });
            if blocked {
                return self.child(0, 0);
            }
            parent = &parent.children[i];
        }

        let bindings = op.column_bindings();
        let mut replace = ColumnBindingReplacer::default();
        for (&binding, expression) in bindings.iter().zip(&op.expressions) {
            if let Some(column) = expression.as_column_ref() {
                replace
                    .replacement_bindings
                    .push(ReplacementBinding::new(binding, column.binding));
            }
        }
        let stop = op.node_id();
        if !computed {
            replace.visit_operator_until(self.root, Some(stop));
            let op = at_mut(self.root, &self.path);
            *op = op.children.remove(0);
            return self.visit(ancestors);
        }

        // Keep the projection's original bindings above the region. Only
        // operators below the insertion point must use the source columns.
        let region = at_mut(self.root, &self.path[..top]);
        replace.visit_operator_until(region, Some(stop));
        region.resolve_operator_types()?;
        let outputs = region.column_bindings();
        let types = region.types.clone();
        let op = at_mut(self.root, &self.path);
        let input = op.children.remove(0);
        let mut projection = std::mem::replace(op, input);
        let own: HashSet<_> = bindings.into_iter().collect();
        replace.replacement_bindings.clear();
        for (binding, ty) in outputs.into_iter().zip(types) {
            if own.contains(&binding) {
                continue;
            }
            let new = ColumnBinding::new(table_index, projection.expressions.len() as u64);
            projection
                .expressions
                .push(Expression::column_ref(String::new(), ty, binding, 0));
            replace
                .replacement_bindings
                .push(ReplacementBinding::new(binding, new));
        }
        let region = at_mut(self.root, &self.path[..top]);
        projection.estimated_cardinality = region.estimated_cardinality;
        let stop = region.node_id();
        replace.visit_operator_until(self.root, Some(stop));
        let region = at_mut(self.root, &self.path[..top]);
        let old = std::mem::replace(region, projection);
        region.children.push(old);
        self.path.insert(top, 0);
        Ok(())
    }
}
