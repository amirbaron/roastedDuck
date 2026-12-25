//! Projecting columns out as soon as they are no longer needed (DuckDB's
//! `ColumnLifetimeAnalyzer`): filters, ORDER BYs and hash joins get projection maps
//! listing the input columns the operators above still use.

use std::collections::HashSet;

use roastedduck_common::{Error, Result};
use roastedduck_planner::{
    ColumnBinding, DistinctType, Expression, ExpressionType, LogicalKind, LogicalOperator,
    LogicalOperatorType,
};

use crate::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};
use crate::expression_util::visit_column_refs;
use crate::optimizer::Optimizer;
use crate::topn::can_optimize as topn_can_optimize;

/// Sets the projection maps in `plan` (DuckDB's `ColumnLifetimeAnalyzer` run from the
/// root, where everything the plan outputs is referenced). Under
/// `debug_verification_projection` the inputs of joins, filters and ORDER BYs are first
/// shuffled through a projection (`ColumnLifetimeAnalyzer::Verify`).
pub fn analyze_column_lifetime(plan: &mut LogicalOperator, optimizer: &Optimizer) -> Result<()> {
    let mut verification = optimizer
        .config
        .verification_projection
        .then(|| VerificationProjections {
            optimizer,
            replacements: Vec::new(),
        });
    ColumnLifetimeAnalyzer::new(optimizer.config.prefer_range_joins, true, verification.as_mut()).visit_operator(plan)?;
    // `replacer.VisitOperator(root)` with `stop_operator`: the operators above each inserted
    // projection read its columns.
    if let Some(verification) = verification {
        for (replacements, stop) in verification.replacements {
            ColumnBindingReplacer {
                replacement_bindings: replacements,
            }
            .visit_operator_until(plan, Some(stop));
        }
    }
    Ok(())
}

/// The projections `debug_verification_projection` inserted, with the bindings they
/// replace above them.
struct VerificationProjections<'a> {
    optimizer: &'a Optimizer,
    replacements: Vec<(Vec<ReplacementBinding>, u64)>,
}

/// One analysis scope: the bindings referenced by the operators above, up to the closest
/// operator that defines new bindings.
struct ColumnLifetimeAnalyzer<'a, 'b> {
    prefer_range_joins: bool,
    everything_referenced: bool,
    column_references: HashSet<ColumnBinding>,
    verification: Option<&'b mut VerificationProjections<'a>>,
}

impl<'a, 'b> ColumnLifetimeAnalyzer<'a, 'b> {
    fn new(
        prefer_range_joins: bool,
        everything_referenced: bool,
        verification: Option<&'b mut VerificationProjections<'a>>,
    ) -> Self {
        Self {
            prefer_range_joins,
            everything_referenced,
            column_references: HashSet::new(),
            verification,
        }
    }

    /// A scope for the children of an operator that defines new bindings.
    fn child_scope(&mut self, everything_referenced: bool) -> ColumnLifetimeAnalyzer<'a, '_> {
        ColumnLifetimeAnalyzer::new(
            self.prefer_range_joins,
            everything_referenced,
            self.verification.as_deref_mut(),
        )
    }

    /// `ColumnLifetimeAnalyzer::Verify`: the inputs of joins, filters and ORDER BYs are
    /// read through a projection that shuffles them between NULL columns, so that a
    /// projection map computed from stale positions shows.
    fn verify(&mut self, op: &mut LogicalOperator) -> Result<()> {
        if self.everything_referenced || self.verification.is_none() {
            return Ok(());
        }
        match op.operator_type() {
            LogicalOperatorType::LogicalAsofJoin
            | LogicalOperatorType::LogicalDelimJoin
            | LogicalOperatorType::LogicalComparisonJoin => {
                self.add_verification_projection(op, 0)?;
                // The mark index cannot move.
                if op.join_type() != Some(roastedduck_ast::JoinType::Mark) {
                    self.add_verification_projection(op, 1)?;
                }
            }
            LogicalOperatorType::LogicalOrderBy | LogicalOperatorType::LogicalFilter => {
                self.add_verification_projection(op, 0)?;
            }
            _ => {}
        }
        Ok(())
    }

    /// `AddVerificationProjection`: child `[i, j]` is read as `[NULL, j, NULL, i, NULL]`.
    fn add_verification_projection(&mut self, op: &mut LogicalOperator, child_index: usize) -> Result<()> {
        let Some(verification) = self.verification.as_deref_mut() else {
            return Ok(());
        };
        let child = &mut op.children[child_index];
        child.resolve_operator_types()?;
        let child_types = child.types.clone();
        let child_bindings = child.column_bindings();
        let column_count = child_bindings.len();
        let projection_column_count = column_count * 2 + 1;
        let mut expressions: Vec<Expression> = (0..projection_column_count)
            .map(|_| Expression::constant(roastedduck_types::Value::null(roastedduck_types::LogicalType::UTINYINT)))
            .collect();
        let table_index = verification.optimizer.generate_table_index();
        let mut replacements = Vec::with_capacity(column_count);
        for (column, old_binding) in child_bindings.iter().enumerate() {
            let new_column = projection_column_count - 2 - column * 2;
            expressions[new_column] =
                Expression::column_ref(roastedduck_common::ByteString::new(), child_types[column].clone(), *old_binding, 0);
            replacements.push(ReplacementBinding::new(
                *old_binding,
                ColumnBinding::new(table_index, new_column as u64),
            ));
        }
        let estimated_cardinality = child.estimated_cardinality;
        let input = std::mem::replace(child, LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 }));
        let mut projection = LogicalOperator::new(LogicalKind::Projection { table_index })
            .with_expressions(expressions)
            .with_children(vec![input]);
        projection.estimated_cardinality = estimated_cardinality;
        projection.resolve_operator_types()?;
        let stop = projection.node_id();
        *child = projection;
        // The operator itself reads the projection now; its ancestors follow once the
        // analysis is done.
        let replacer = ColumnBindingReplacer {
            replacement_bindings: replacements.clone(),
        };
        op.for_each_expression_mut(|expression| replacer.visit_expression(expression));
        verification.replacements.push((replacements, stop));
        Ok(())
    }

    /// The bindings of `bindings` nobody above references (DuckDB's
    /// `ExtractUnusedColumnBindings`).
    fn unused_bindings(&self, bindings: &[ColumnBinding]) -> HashSet<ColumnBinding> {
        bindings
            .iter()
            .filter(|binding| !self.column_references.contains(binding))
            .copied()
            .collect()
    }

    fn visit_expression(&mut self, expression: &Expression) {
        visit_column_refs(expression, &mut |column| {
            self.column_references.insert(column.binding);
        });
    }

    fn visit_operator_expressions(&mut self, op: &mut LogicalOperator) {
        op.for_each_expression_mut(|expression| self.visit_expression(expression));
    }

    /// DuckDB's `StandardVisitOperator`: the expressions, then the children.
    fn standard_visit_operator(&mut self, op: &mut LogicalOperator) -> Result<()> {
        self.visit_operator_expressions(op);
        for child in &mut op.children {
            self.visit_operator(child)?;
        }
        Ok(())
    }

    fn visit_operator(&mut self, op: &mut LogicalOperator) -> Result<()> {
        self.verify(op)?;
        if topn_can_optimize(op)
            && op
                .children
                .first()
                .is_some_and(|child| child.operator_type() == LogicalOperatorType::LogicalOrderBy)
        {
            // TopN matters more than projection maps (and has none).
            self.visit_operator_expressions(op);
            let order = &mut op.children[0];
            self.visit_operator_expressions(order);
            if let Some(input) = order.children.first_mut() {
                self.standard_visit_operator(input)?;
            }
            return Ok(());
        }
        match op.operator_type() {
            LogicalOperatorType::LogicalAggregateAndGroupBy | LogicalOperatorType::LogicalProjection => {
                return self.child_scope(false).standard_visit_operator(op);
            }
            LogicalOperatorType::LogicalAsofJoin
            | LogicalOperatorType::LogicalDelimJoin
            | LogicalOperatorType::LogicalComparisonJoin => {
                if !self.everything_referenced {
                    return self.visit_comparison_join(op);
                }
            }
            LogicalOperatorType::LogicalInsert
            | LogicalOperatorType::LogicalUpdate
            | LogicalOperatorType::LogicalDelete
            | LogicalOperatorType::LogicalMergeInto
            | LogicalOperatorType::LogicalGet
            | LogicalOperatorType::LogicalUnion
            | LogicalOperatorType::LogicalExcept
            | LogicalOperatorType::LogicalIntersect
            | LogicalOperatorType::LogicalRecursiveCte
            | LogicalOperatorType::LogicalMaterializedCte => {
                // Nothing is removed below set operations and CTEs.
                return self.child_scope(true).standard_visit_operator(op);
            }
            LogicalOperatorType::LogicalOrderBy | LogicalOperatorType::LogicalFilter => {
                if !self.everything_referenced {
                    let unused = self.unused_bindings(&op.children[0].column_bindings());
                    self.standard_visit_operator(op)?;
                    let map = projection_map(&op.children[0].column_bindings(), &unused);
                    match &mut op.kind {
                        LogicalKind::Order { projection_map, .. }
                        | LogicalKind::Filter { projection_map } => {
                            *projection_map = map;
                        }
                        _ => return Err(Error::internal("expected an ORDER BY or a filter")),
                    }
                    return Ok(());
                }
            }
            LogicalOperatorType::LogicalDistinct => {
                if let LogicalKind::Distinct {
                    distinct_type,
                    distinct_targets,
                    order_by,
                } = &op.kind
                {
                    if *distinct_type == DistinctType::DistinctOn {
                        // DISTINCT ON references only its targets and ORDER BY.
                        let mut bindings = Vec::new();
                        for target in distinct_targets {
                            visit_column_refs(target, &mut |column| bindings.push(column.binding));
                        }
                        if let Some(order_by) = order_by {
                            for order in &order_by.orders {
                                visit_column_refs(&order.expression, &mut |column| {
                                    bindings.push(column.binding);
                                });
                            }
                        }
                        self.column_references.extend(bindings);
                    } else {
                        self.everything_referenced = true;
                    }
                }
            }
            _ => {}
        }
        self.standard_visit_operator(op)
    }

    /// Projection maps for hash joins (DuckDB's comparison join case): columns only the
    /// join conditions use are dropped from the join's output.
    fn visit_comparison_join(&mut self, op: &mut LogicalOperator) -> Result<()> {
        let LogicalKind::ComparisonJoin(join) = &op.kind else {
            return Err(Error::internal("expected a comparison join"));
        };
        let mut has_equality = false;
        for condition in &join.conditions {
            match condition.comparison {
                ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom => has_equality = true,
                ExpressionType::CompareLessthan
                | ExpressionType::CompareGreaterthan
                | ExpressionType::CompareLessthanorequalto
                | ExpressionType::CompareGreaterthanorequalto
                | ExpressionType::CompareNotequal
                | ExpressionType::CompareDistinctFrom => {}
                _ => return Err(Error::not_implemented("Unimplemented comparison join")),
            }
        }
        if !has_equality || self.prefer_range_joins {
            return Ok(());
        }
        let is_asof = join.operator_type == LogicalOperatorType::LogicalAsofJoin;
        // The hash join evaluates its residual on the projected pair.
        // Keep predicate-only columns until that check has run.
        if !is_asof && let Some(predicate) = &join.predicate {
            self.visit_expression(predicate);
        }
        let lhs_unused = self.unused_bindings(&op.children[0].column_bindings());
        let rhs_unused = self.unused_bindings(&op.children[1].column_bindings());
        self.standard_visit_operator(op)?;
        let left_map = projection_map(&op.children[0].column_bindings(), &lhs_unused);
        let right_map = projection_map(&op.children[1].column_bindings(), &rhs_unused);
        if let LogicalKind::ComparisonJoin(join) = &mut op.kind {
            if !is_asof {
                join.left_projection_map = left_map;
            }
            join.right_projection_map = right_map;
        }
        Ok(())
    }
}

/// The positions of `bindings` that are not unused; empty when nothing is dropped
/// (DuckDB's `GenerateProjectionMap`).
fn projection_map(bindings: &[ColumnBinding], unused: &HashSet<ColumnBinding>) -> Vec<u64> {
    if unused.is_empty() {
        return Vec::new();
    }
    let map: Vec<u64> = bindings
        .iter()
        .enumerate()
        .filter(|(_, binding)| !unused.contains(binding))
        .map(|(position, _)| position as u64)
        .collect();
    if map.len() == bindings.len() {
        Vec::new()
    } else {
        map
    }
}
