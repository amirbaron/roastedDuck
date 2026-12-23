//! Filter pushdown through projections (DuckDB's `pushdown_projection.cpp`): column
//! references are replaced by the projected expressions.

use std::collections::HashMap;

use roastedduck_common::Result;
use roastedduck_planner::{ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_types::{LogicalType, Value};

use super::{FilterPushdown, ProjectionMode, empty_result};
use crate::expression_util::{can_throw, replace_column_refs, visit_column_refs};
use crate::filter_combiner::FilterResult;

impl FilterPushdown<'_> {
    pub(super) fn pushdown_projection(&mut self, mut op: LogicalOperator) -> Result<LogicalOperator> {
        let mut child_pushdown = self.child();
        let mut remain_expressions = Vec::new();
        // Volatile and throwing filters, and those over compressed columns, cannot cross the
        // projection. Filters with a barrier
        // are the exception: a projection removes no rows, so they are evaluated on the same
        // rows below it - unless another filter stays on top, which they must follow.
        let stays_on_top = |filter: &super::Filter| {
            let mut is_bound_to_projection = false;
            visit_column_refs(&filter.filter, &mut |column| {
                if op
                    .expressions
                    .get(column.binding.column_index as usize)
                    .is_some_and(|expression| expression.is_volatile() || compresses_input(expression))
                {
                    is_bound_to_projection = true;
                }
            });
            is_bound_to_projection || (can_throw(&filter.filter) && !filter.has_barrier)
        };
        // 2.0.1: in `PreserveComputedExpressions` mode a filter over a computed expression is
        // split off below the projection, which computes the expression once.
        let preserve_computed = self.projection_mode == ProjectionMode::PreserveComputedExpressions;
        let splits_off = |filter: &super::Filter| {
            let mut references_computed_expression = false;
            visit_column_refs(&filter.filter, &mut |column| {
                if op
                    .expressions
                    .get(column.binding.column_index as usize)
                    .is_some_and(|expression| !matches!(expression.kind, ExpressionKind::ColumnRef(_)))
                {
                    references_computed_expression = true;
                }
            });
            preserve_computed && references_computed_expression
        };
        // barred expressions may only cross the projection if every other filter does: a
        // filter kept on top of the projection, or split off below it, would otherwise be
        // evaluated after them
        let hold_back_barriers = self
            .filters
            .iter()
            .any(|filter| !filter.has_barrier && (stays_on_top(filter) || splits_off(filter)));
        let placement: Vec<(bool, bool)> = self
            .filters
            .iter()
            .map(|filter| {
                (
                    stays_on_top(filter) || (filter.has_barrier && hold_back_barriers),
                    splits_off(filter),
                )
            })
            .collect();
        let mut split_expressions = Vec::new();
        for (filter, (keep_on_top, split_off)) in std::mem::take(&mut self.filters).into_iter().zip(placement)
        {
            if keep_on_top {
                remain_expressions.push(filter.filter);
                continue;
            }
            if split_off {
                // Compute filter-dependent projection expressions once, below the filter.
                split_expressions.push(filter.filter);
                continue;
            }
            let mut expression = filter.filter;
            replace_column_refs(&mut expression, &mut |column| {
                let binding = column.as_column_ref()?.binding;
                let mut copy = op.expressions.get(binding.column_index as usize)?.clone();
                if !column.alias.is_empty() {
                    copy.alias.clone_from(&column.alias);
                }
                Some(copy)
            });
            if child_pushdown.add_filter(expression)? == FilterResult::Unsatisfiable {
                return empty_result(op);
            }
        }
        child_pushdown.generate_filters();
        op.children = child_pushdown.rewrite_children_with_self(std::mem::take(&mut op.children))?;
        if op
            .children
            .first()
            .is_some_and(|child| matches!(child.kind, LogicalKind::EmptyResult { .. }))
        {
            return empty_result(op);
        }
        if !split_expressions.is_empty() {
            op = self.split_projection(op, split_expressions);
        }
        Ok(Self::add_logical_filter(op, remain_expressions))
    }

    /// Puts the split-off filters below the projection: the expressions they reference move
    /// into a projection of their own under the filters, which the projection reads (DuckDB
    /// 2.0.1's `SplitProjection`).
    fn split_projection(
        &self,
        mut op: LogicalOperator,
        mut split_expressions: Vec<Expression>,
    ) -> LogicalOperator {
        let mut referenced_projections = vec![false; op.expressions.len()];
        for expression in &split_expressions {
            visit_column_refs(expression, &mut |column| {
                if let Some(referenced) = referenced_projections.get_mut(column.binding.column_index as usize)
                {
                    *referenced = true;
                }
            });
        }
        if referenced_projections.iter().all(|referenced| *referenced) {
            return Self::add_logical_filter(op, split_expressions);
        }

        let lower_table_index = self.optimizer.generate_table_index();
        let mut lower_projection_indexes = vec![0_u64; op.expressions.len()];
        let mut lower_expressions = Vec::new();
        for (projection_index, referenced) in referenced_projections.iter().enumerate() {
            if !referenced {
                continue;
            }
            lower_projection_indexes[projection_index] = lower_expressions.len() as u64;
            let expression = std::mem::replace(
                &mut op.expressions[projection_index],
                Expression::constant(Value::null(LogicalType::SQLNULL)),
            );
            // DuckDB's `CreateColumnReference`.
            let reference = Expression::column_ref(
                expression.alias.clone(),
                expression.return_type.clone(),
                ColumnBinding::new(lower_table_index, lower_projection_indexes[projection_index]),
                0,
            );
            lower_expressions.push(expression);
            op.expressions[projection_index] = reference;
        }
        // DuckDB's `AddPassThroughColumns`.
        let mut pass_through_indexes: HashMap<ColumnBinding, u64> = HashMap::new();
        for (projection_index, referenced) in referenced_projections.iter().enumerate() {
            if *referenced {
                continue;
            }
            replace_column_refs(&mut op.expressions[projection_index], &mut |column_expression| {
                let column = column_expression.as_column_ref()?;
                if column.depth != 0 {
                    return None;
                }
                let index = *pass_through_indexes.entry(column.binding).or_insert_with(|| {
                    lower_expressions.push(column_expression.copy());
                    lower_expressions.len() as u64 - 1
                });
                let mut moved = column_expression.clone();
                if let ExpressionKind::ColumnRef(moved_column) = &mut moved.kind {
                    moved_column.binding = ColumnBinding::new(lower_table_index, index);
                }
                Some(moved)
            });
        }
        // DuckDB's `ReplaceFilterBindings`.
        for expression in &mut split_expressions {
            replace_column_refs(expression, &mut |column_expression| {
                let column = column_expression.as_column_ref()?;
                let index = lower_projection_indexes[column.binding.column_index as usize];
                let mut moved = column_expression.clone();
                if let ExpressionKind::ColumnRef(moved_column) = &mut moved.kind {
                    moved_column.binding = ColumnBinding::new(lower_table_index, index);
                }
                Some(moved)
            });
        }
        let child = op.children.remove(0);
        let estimated_cardinality = child.estimated_cardinality;
        let mut lower_projection = LogicalOperator::projection(lower_table_index, lower_expressions, child);
        lower_projection.estimated_cardinality = estimated_cardinality;
        op.children
            .insert(0, Self::add_logical_filter(lower_projection, split_expressions));
        op
    }
}

/// Whether `expression` stores its input in a smaller type (`CMUtils::CompressesInput`). It
/// only holds for the rows it was placed over: below, there may be values that do not fit.
fn compresses_input(expression: &Expression) -> bool {
    match &expression.kind {
        ExpressionKind::Function(function) => function.function.name.starts_with(b"__internal_compress_"),
        ExpressionKind::Cast(cast) => {
            let size = |ty: &LogicalType| ty.physical_type().size();
            cast.materialization && size(&expression.return_type) < size(&cast.child.return_type)
        }
        _ => false,
    }
}
