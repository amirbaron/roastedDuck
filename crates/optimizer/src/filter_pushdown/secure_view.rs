//! Filter pushdown into secure views (DuckDB 2.0.1's `pushdown_secure_view.cpp`): a
//! caller's filters enter the view only where evaluating them on rows the view does not
//! emit cannot be observed from outside. A filter that can raise an error, is volatile or
//! holds a subquery goes in behind `__internal_barrier`, which the pushdown never moves
//! past an operator that removes rows, and which runs after the filters next to it.

use roastedduck_common::{Error, Result};
use roastedduck_planner::expression::BARRIER_FUNCTION_NAME;
use roastedduck_planner::{Expression, LogicalKind, LogicalOperator};

use super::{FilterPushdown, empty_result};
use crate::filter_combiner::FilterResult;

impl FilterPushdown<'_> {
    /// DuckDB's `FilterPushdown::PushdownSecureView`. The boundary node stays in place even
    /// when its child collapses into an empty result: the plan outside the view must not
    /// depend on what the optimizer learns about the view's contents.
    pub(super) fn pushdown_secure_view(&mut self, mut op: LogicalOperator) -> Result<LogicalOperator> {
        let LogicalKind::SecureView(view) = &op.kind else {
            return self.finish_pushdown(op);
        };
        // The view's cardinality estimate is frozen before anything is pushed into it, so
        // that the boundary does not report what the view's statistics say about the
        // caller's predicate. Views whose statistics cross the boundary need not: the
        // caller derives the same estimate above it.
        if !self.filters.is_empty() && !view.propagate_statistics && op.estimated_cardinality.is_none() {
            let child = op
                .children
                .first_mut()
                .ok_or_else(|| Error::internal("secure view without its plan"))?;
            op.estimated_cardinality = Some(child.estimate_cardinality());
        }
        let mut child_pushdown = self.child();
        for filter in std::mem::take(&mut self.filters) {
            let mut expression = filter.filter;
            // The operators inside the view are never shown: the boundary node reports the
            // filter.
            if let LogicalKind::SecureView(view) = &mut op.kind {
                if let Some(source) = &mut view.source {
                    source.retain_filter(&expression);
                }
                view.pushed_filters.push(expression.to_string().into());
            }
            if expression.barrier_required() && !expression.contains_barrier() {
                expression = self.wrap_barrier(expression)?;
            }
            if child_pushdown.add_filter(expression)? == FilterResult::Unsatisfiable {
                return empty_result(op);
            }
        }
        child_pushdown.generate_filters();
        let child = op
            .children
            .pop()
            .ok_or_else(|| Error::internal("secure view without its plan"))?;
        op.children.push(child_pushdown.rewrite(child)?);
        Ok(op)
    }

    /// `expression` wrapped in `__internal_barrier` (DuckDB's `ExpressionBarrier::Wrap`).
    fn wrap_barrier(&self, expression: Expression) -> Result<Expression> {
        let entry = self
            .optimizer
            .context()
            .get_entry(
                "system",
                &roastedduck_ast::SchemaKey::main(),
                roastedduck_catalog::CatalogType::ScalarFunction,
                BARRIER_FUNCTION_NAME,
                true,
            )?
            .ok_or_else(|| Error::internal("scalar function __internal_barrier not found"))?;
        let roastedduck_catalog::EntryKind::ScalarFunction(functions) = &entry.entry.kind else {
            return Err(Error::internal("__internal_barrier is not a scalar function"));
        };
        let mut function = functions
            .functions
            .first()
            .cloned()
            .ok_or_else(|| Error::internal("__internal_barrier without an overload"))?;
        // The function object itself, bound to the argument's type (`BarrierBind`).
        function.clear_catalog_entry();
        let return_type = expression.return_type.clone();
        function.arguments = vec![return_type.clone()];
        function.return_type = return_type;
        Ok(Expression::function(function, vec![expression], None, false))
    }
}
