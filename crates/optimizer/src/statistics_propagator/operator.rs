//! Statistics of operators (DuckDB's `statistics/operator/propagate_*.cpp`).

use std::sync::Arc;

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_common::Result;
use roastedduck_function::NullHandling;
use roastedduck_planner::operator::ExpressionTableFilter;
use roastedduck_planner::{
    BoundLimitNode, ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator,
    LogicalOperatorType,
};
use roastedduck_storage::TableFilter;
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult};
use roastedduck_types::compare::CompareOp;
use roastedduck_types::{LogicalTypeId, Value};

use super::expression::is_compare_distinct;
use super::{
    NodeStatistics, StatisticsPropagator, greater, has_min_max, is_always_false, numeric_max, numeric_min,
    numeric_value, set_max, set_min,
};
use roastedduck_planner::binding_rewrite::promote_join_side;

use crate::expression_util::{flip_comparison, try_evaluate_scalar};
use crate::filter_pushdown::{FilterPushdown, empty_result};
use crate::relation_statistics::{table_column_statistics, try_table_function_statistics};

/// A placeholder while an operator is moved out of the plan.
fn placeholder() -> LogicalOperator {
    LogicalOperator::new(LogicalKind::CrossProduct)
}

/// Replaces `node` by an empty result with its columns (DuckDB's
/// `ReplaceWithEmptyResult`).
fn replace_with_empty_result(node: &mut LogicalOperator) -> Result<()> {
    let op = std::mem::replace(node, placeholder());
    *node = empty_result(op)?;
    Ok(())
}

/// The comparison of a constant table filter as an expression type.
const fn comparison_type(op: CompareOp) -> ExpressionType {
    match op {
        CompareOp::Equal => ExpressionType::CompareEqual,
        CompareOp::NotEqual => ExpressionType::CompareNotequal,
        CompareOp::LessThan => ExpressionType::CompareLessthan,
        CompareOp::LessThanOrEqual => ExpressionType::CompareLessthanorequalto,
        CompareOp::GreaterThan => ExpressionType::CompareGreaterthan,
        CompareOp::GreaterThanOrEqual => ExpressionType::CompareGreaterthanorequalto,
    }
}

/// Whether the join type pads the left side with NULLs (DuckDB's `IsRightOuterJoin`).
const fn is_right_outer_join(join_type: JoinType) -> bool {
    matches!(join_type, JoinType::Outer | JoinType::Right)
}

/// Whether the join type pads the right side with NULLs (DuckDB's `IsLeftOuterJoin`).
const fn is_left_outer_join(join_type: JoinType) -> bool {
    matches!(join_type, JoinType::Left | JoinType::Outer)
}

/// Sets whether statistics can contain NULLs (DuckDB's `StatsInfo::CAN_HAVE_NULL_VALUES`
/// / `CANNOT_HAVE_NULL_VALUES`).
fn set_can_have_null(stats: &mut BaseStatistics, can_have_null: bool) {
    stats.set_validity(can_have_null, stats.can_have_no_null());
}

/// `stats_a.max * stats_b.max` style combination of cardinalities for joins (DuckDB's
/// `MultiplyCardinalities`).
fn multiply_cardinalities(
    stats: Option<NodeStatistics>,
    new_stats: NodeStatistics,
) -> Option<NodeStatistics> {
    let stats = stats?;
    let (Some(estimate), Some(max), Some(new_estimate), Some(new_max)) = (
        stats.estimated_cardinality,
        stats.max_cardinality,
        new_stats.estimated_cardinality,
        new_stats.max_cardinality,
    ) else {
        return None;
    };
    let product = i128::from(max) * i128::from(new_max);
    if product >= i128::from(i64::MAX) {
        return None;
    }
    Some(NodeStatistics::new(
        estimate.max(new_estimate),
        u64::try_from(product).ok()?,
    ))
}

/// The sum of cardinalities for unions (DuckDB's `AddCardinalities`).
fn add_cardinalities(stats: Option<NodeStatistics>, new_stats: NodeStatistics) -> Option<NodeStatistics> {
    let stats = stats?;
    let (Some(estimate), Some(max), Some(new_estimate), Some(new_max)) = (
        stats.estimated_cardinality,
        stats.max_cardinality,
        new_stats.estimated_cardinality,
        new_stats.max_cardinality,
    ) else {
        return None;
    };
    let sum = i128::from(max) + i128::from(new_max);
    if sum >= i128::from(i64::MAX) {
        return None;
    }
    Some(NodeStatistics::new(
        estimate + new_estimate,
        u64::try_from(sum).ok()?,
    ))
}

impl StatisticsPropagator<'_> {
    /// Propagates statistics through `node` and its subtree, possibly replacing it
    /// (DuckDB's `PropagateStatistics`).
    pub fn propagate_statistics(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        let result = self.propagate_node(node)?;
        // Materializing operators store their inputs compressed where statistics allow.
        if !self.simplify_filters {
            self.compress_materialization(node)?;
        }
        Ok(result)
    }

    /// DuckDB's `PropagateStatistics` dispatch by operator type.
    fn propagate_node(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        match node.operator_type() {
            LogicalOperatorType::LogicalAggregateAndGroupBy => self.propagate_aggregate(node),
            LogicalOperatorType::LogicalCopyToFile => self.propagate_copy_to_file(node),
            LogicalOperatorType::LogicalCrossProduct => self.propagate_cross_product(node),
            LogicalOperatorType::LogicalMaterializedCte => self.propagate_materialized_cte(node),
            LogicalOperatorType::LogicalCteRef => Ok(self.propagate_cte_ref(node)),
            LogicalOperatorType::LogicalFilter => self.propagate_filter(node),
            LogicalOperatorType::LogicalGet => self.propagate_get(node),
            LogicalOperatorType::LogicalProjection => self.propagate_projection(node),
            LogicalOperatorType::LogicalAnyJoin
            | LogicalOperatorType::LogicalAsofJoin
            | LogicalOperatorType::LogicalComparisonJoin
            | LogicalOperatorType::LogicalDelimJoin => self.propagate_join(node),
            LogicalOperatorType::LogicalPositionalJoin => self.propagate_positional_join(node),
            LogicalOperatorType::LogicalUnion
            | LogicalOperatorType::LogicalExcept
            | LogicalOperatorType::LogicalIntersect => self.propagate_set_operation(node),
            LogicalOperatorType::LogicalOrderBy => self.propagate_order(node),
            LogicalOperatorType::LogicalSecureView => self.propagate_secure_view(node),
            LogicalOperatorType::LogicalWindow => self.propagate_window(node),
            LogicalOperatorType::LogicalUnnest => {
                let result = self.propagate_child(node, 0)?;
                // UNNEST emits its input row once per unnested entry.
                self.reset_additive_statistics(&node.children[0].column_bindings());
                let _ = result;
                Ok(None)
            }
            LogicalOperatorType::LogicalLimit => {
                // DuckDB's `PropagateStatistics(LogicalLimit)`: a constant limit bounds the
                // rows, and has no effect on fewer rows than that.
                let child = self.propagate_child(node, 0)?;
                let LogicalKind::Limit {
                    limit: BoundLimitNode::ConstantValue(limit),
                    offset,
                    ..
                } = &node.kind
                else {
                    return Ok(None);
                };
                let limit = *limit;
                if matches!(offset, BoundLimitNode::Unset)
                    && child.is_some_and(|child| child.max_cardinality.is_some_and(|max| max < limit))
                {
                    let input = node.children.remove(0);
                    *node = input;
                    return Ok(child);
                }
                Ok(Some(NodeStatistics::new(limit, limit)))
            }
            _ => {
                for index in 0..node.children.len() {
                    self.propagate_child(node, index)?;
                }
                Ok(None)
            }
        }
    }

    /// The definition runs once. Its column ranges and row bounds describe
    /// each scan, while the CTE operator itself emits the consumer's rows.
    fn propagate_materialized_cte(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        let LogicalKind::MaterializedCte {
            table_index,
            column_count,
            ..
        } = node.kind
        else {
            unreachable!()
        };
        let rows = self.propagate_child(node, 0)?;
        let columns = node.children[0]
            .column_bindings()
            .into_iter()
            .take(column_count as usize)
            .map(|binding| self.statistics_map.get(&binding).cloned())
            .collect();
        self.cte_stats
            .insert(table_index, super::CteStatistics { columns, rows });
        self.propagate_child(node, 1)
    }

    fn propagate_cte_ref(&mut self, node: &LogicalOperator) -> Option<NodeStatistics> {
        let LogicalKind::CteRef {
            cte_index,
            chunk_types,
            is_recurring: false,
            ..
        } = &node.kind
        else {
            // A recurring table is populated during execution.
            return None;
        };
        let stats = self.cte_stats.get(cte_index)?;
        for ((binding, ty), column) in node
            .column_bindings()
            .into_iter()
            .zip(chunk_types)
            .zip(&stats.columns)
        {
            if let Some(column) = column
                && column.logical_type() == ty
            {
                self.statistics_map.insert(binding, column.clone());
            }
        }
        stats.rows
    }

    /// DuckDB's `PropagateStatistics(LogicalCopyToFile)`: the format learns from the
    /// statistics of the copied columns (`copy_to_propagate_statistics`), e.g. which ones
    /// cannot hold NULLs.
    fn propagate_copy_to_file(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        for index in 0..node.children.len() {
            self.propagate_child(node, index)?;
        }
        let Some(child) = node.children.first() else {
            return Ok(None);
        };
        let bindings = child.column_bindings();
        let LogicalKind::CopyToFile(copy) = &mut node.kind else {
            return Ok(None);
        };
        let Some(propagate) = copy.function.copy_to_propagate_statistics.clone() else {
            return Ok(None);
        };
        let column_can_have_null: Vec<Option<bool>> = bindings
            .iter()
            .map(|binding| {
                self.statistics_map
                    .get(binding)
                    .map(BaseStatistics::can_have_null)
            })
            .collect();
        if let Some(bind_data) = propagate(copy.bind_data.as_ref(), &column_can_have_null) {
            copy.bind_data = bind_data;
        }
        Ok(None)
    }

    /// Whether `expression` is (or folds to) `value` (DuckDB's `ExpressionIsConstant`).
    pub(super) fn expression_is_constant(&self, expression: &Expression, value: &Value) -> bool {
        let constant = if let Some(constant) = expression.as_constant() {
            constant.clone()
        } else if expression.is_foldable() {
            match try_evaluate_scalar(self.optimizer.context(), expression) {
                Some(constant) => constant,
                None => return false,
            }
        } else {
            return false;
        };
        constant == *value
    }

    /// DuckDB's `HandleFilter`: what the statistics say about a filter condition; the
    /// statistics are narrowed by conditions that cannot be decided.
    fn handle_filter(&mut self, condition: &mut Expression) -> Result<FilterPropagateResult> {
        let before = self
            .simplify_filters
            .then(|| super::filter_statistics::bindings(condition));
        self.propagate_expression(condition)?;
        if let Some(before) = before {
            self.simplify_filter(condition);
            self.filter_bindings_changed |= before != super::filter_statistics::bindings(condition);
        }
        let result = self.classify_filter(condition);
        if result == FilterPropagateResult::NoPruningPossible {
            self.update_filter_statistics(condition);
        }
        Ok(result)
    }

    /// A join tests candidate pairs, so classifying its condition must
    /// not narrow statistics as if it filtered the input rows themselves.
    fn classify_filter(&self, condition: &Expression) -> FilterPropagateResult {
        if self.expression_is_constant(condition, &Value::boolean(true)) {
            FilterPropagateResult::FilterAlwaysTrue
        } else if is_constant_or_null(condition, true) {
            FilterPropagateResult::FilterTrueOrNull
        } else if self.expression_is_constant(condition, &Value::boolean(false)) {
            FilterPropagateResult::FilterAlwaysFalse
        } else if is_constant_or_null(condition, false)
            || self.expression_is_constant(condition, &Value::null(roastedduck_types::LogicalType::BOOLEAN))
        {
            FilterPropagateResult::FilterFalseOrNull
        } else {
            FilterPropagateResult::NoPruningPossible
        }
    }

    /// Narrows statistics by a filter condition (DuckDB's `UpdateFilterStatistics(Expression)`).
    fn update_filter_statistics(&mut self, condition: &Expression) {
        match &condition.kind {
            ExpressionKind::Between(between) => {
                self.update_filter_statistics_comparison(
                    &between.input,
                    &between.lower,
                    between.lower_comparison_type(),
                );
                self.update_filter_statistics_comparison(
                    &between.input,
                    &between.upper,
                    between.upper_comparison_type(),
                );
            }
            ExpressionKind::Comparison(comparison) => {
                self.update_filter_statistics_comparison(
                    &comparison.left,
                    &comparison.right,
                    condition.expression_type,
                );
            }
            _ => {}
        }
    }

    /// Marks a column as free of NULLs (DuckDB's `SetStatisticsNotNull`).
    fn set_statistics_not_null(&mut self, binding: ColumnBinding) {
        if let Some(stats) = self.statistics_map.get_mut(&binding) {
            set_can_have_null(stats, false);
        }
    }

    /// DuckDB's `UpdateFilterStatistics(Expression &left, Expression &right, ...)`.
    fn update_filter_statistics_comparison(
        &mut self,
        left: &Expression,
        right: &Expression,
        comparison: ExpressionType,
    ) {
        let compare_distinct = is_compare_distinct(comparison);
        if !compare_distinct {
            if let ExpressionKind::ColumnRef(column) = &left.kind {
                self.set_statistics_not_null(column.binding);
            }
            if let ExpressionKind::ColumnRef(column) = &right.kind {
                self.set_statistics_not_null(column.binding);
            }
        }
        match (&left.kind, &right.kind) {
            (ExpressionKind::Constant(constant), ExpressionKind::ColumnRef(column)) => {
                if let Some(stats) = self.statistics_map.get_mut(&column.binding) {
                    update_filter_statistics_constant(stats, flip_comparison(comparison), &constant.value);
                }
            }
            (ExpressionKind::ColumnRef(column), ExpressionKind::Constant(constant)) => {
                if let Some(stats) = self.statistics_map.get_mut(&column.binding) {
                    update_filter_statistics_constant(stats, comparison, &constant.value);
                }
            }
            (ExpressionKind::ColumnRef(left), ExpressionKind::ColumnRef(right)) => {
                if left.binding == right.binding {
                    let Some(stats) = self.statistics_map.get_mut(&left.binding) else {
                        return;
                    };
                    let mut copy = stats.clone();
                    update_filter_statistics_pair(stats, &mut copy, comparison);
                    return;
                }
                if !self.statistics_map.contains_key(&left.binding)
                    || !self.statistics_map.contains_key(&right.binding)
                {
                    return;
                }
                let (Some(mut lstats), Some(mut rstats)) = (
                    self.statistics_map.remove(&left.binding),
                    self.statistics_map.remove(&right.binding),
                ) else {
                    return;
                };
                update_filter_statistics_pair(&mut lstats, &mut rstats, comparison);
                self.statistics_map.insert(left.binding, lstats);
                self.statistics_map.insert(right.binding, rstats);
            }
            _ => {}
        }
    }

    /// A true-or-NULL conjunct is redundant if another conjunct would
    /// already reject NULL for each argument. Check the remaining list
    /// after each removal so two candidates cannot justify each other.
    pub(super) fn simplify_constant_or_null(&mut self, expressions: &mut Vec<Expression>) {
        if expressions.len() < 2
            || !expressions.iter().any(|e| is_constant_or_null(e, true))
            || expressions
                .iter()
                .any(|e| e.is_volatile() || e.contains_barrier() || crate::expression_util::can_throw(e))
        {
            return;
        }
        let mut idx = 0;
        while idx < expressions.len() {
            let expr = &expressions[idx];
            if is_constant_or_null(expr, true)
                && let ExpressionKind::Function(call) = &expr.kind
                && call.children.len() >= 2
                && call.children.iter().skip(1).all(|arg| {
                    if let Some(value) = arg.as_constant() {
                        return !value.is_null();
                    }
                    expressions.iter().enumerate().any(|(other, filter)| {
                        other != idx
                            && roastedduck_planner::expression_nullability::filter_rejects_null(filter, arg)
                    })
                })
            {
                expressions.remove(idx);
                self.removed_expressions = true;
            } else {
                idx += 1;
            }
        }
    }

    /// DuckDB's `PropagateStatistics(LogicalFilter)`.
    fn propagate_filter(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        self.node_stats = self.propagate_child(node, 0)?;
        if node.children[0].operator_type() == LogicalOperatorType::LogicalEmptyResult {
            replace_with_empty_result(node)?;
            return Ok(Some(NodeStatistics::new(0, 0)));
        }
        let mut index = 0;
        while index < node.expressions.len() {
            let mut condition = std::mem::replace(
                &mut node.expressions[index],
                Expression::constant(Value::boolean(true)),
            );
            let result = self.handle_filter(&mut condition)?;
            node.expressions[index] = condition;
            match result {
                FilterPropagateResult::FilterAlwaysTrue => {
                    self.removed_expressions = true;
                    node.expressions.remove(index);
                    if node.expressions.is_empty() {
                        // Keep a filter with a projection map; the physical planner skips it.
                        let keep = matches!(&node.kind, LogicalKind::Filter { projection_map } if !projection_map.is_empty());
                        if !keep && let Some(child) = node.children.pop() {
                            *node = child;
                        }
                        break;
                    }
                }
                FilterPropagateResult::FilterAlwaysFalse | FilterPropagateResult::FilterFalseOrNull => {
                    replace_with_empty_result(node)?;
                    return Ok(Some(NodeStatistics::new(0, 0)));
                }
                _ => index += 1,
            }
        }
        if matches!(node.kind, LogicalKind::Filter { .. }) {
            self.simplify_constant_or_null(&mut node.expressions);
        }
        Ok(self.node_stats.take())
    }

    /// DuckDB's `PropagateStatistics(LogicalGet)`: the table's column statistics,
    /// narrowed by (and pruning) the pushed-down table filters.
    fn propagate_get(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        let LogicalKind::Get(get) = &mut node.kind else {
            return Ok(None);
        };
        // Like DuckDB's member `node_stats`, only set when the function has a cardinality.
        if let Some(rows) = get.table_cardinality() {
            let is_maximum = get.is_native_table() || get.function.cardinality_is_maximum;
            self.node_stats = Some(NodeStatistics {
                estimated_cardinality: Some(rows),
                max_cardinality: is_maximum.then_some(rows),
            });
        }
        if !get.is_native_table() && get.function.statistics.is_none() {
            // Only base table scans and functions with statistics have column statistics.
            return Ok(self.node_stats.take());
        }
        for (index, column) in get.column_ids.iter().enumerate() {
            // A table function's statistics callback can fail (corrupt file statistics); the
            // error fails the query, as in C++.
            let stats = if get.is_native_table()
                || column.index == roastedduck_planner::operator::COLUMN_IDENTIFIER_ROW_ID
            {
                table_column_statistics(self.optimizer.context(), get, column)
            } else {
                try_table_function_statistics(get, column)?
            };
            if let Some(stats) = stats {
                self.statistics_map
                    .insert(ColumnBinding::new(get.table_index, index as u64), stats);
            }
        }
        let filter_columns: Vec<usize> = get.table_filters.filters.keys().copied().collect();
        for filter_column in filter_columns {
            let stats_binding = ColumnBinding::new(get.table_index, filter_column as u64);
            let Some(mut stats) = self.statistics_map.remove(&stats_binding) else {
                continue;
            };
            let Some(mut filter) = get.table_filters.filters.remove(&filter_column) else {
                self.statistics_map.insert(stats_binding, stats);
                continue;
            };
            let result = self.propagate_table_filter(stats_binding, &mut stats, &mut filter)?;
            match result {
                FilterPropagateResult::FilterAlwaysTrue => {
                    self.removed_expressions = true;
                }
                FilterPropagateResult::FilterTrueOrNull => {
                    update_filter_statistics_table_filter(&mut stats, &filter);
                    // Only a filter that is NULL exactly for the NULLs of the column.
                    let replacement = if is_null_only_for_null_column(&filter) {
                        TableFilter::IsNotNull
                    } else {
                        filter
                    };
                    get.table_filters.filters.insert(filter_column, replacement);
                }
                FilterPropagateResult::FilterFalseOrNull | FilterPropagateResult::FilterAlwaysFalse => {
                    self.statistics_map.insert(stats_binding, stats);
                    replace_with_empty_result(node)?;
                    return Ok(Some(NodeStatistics::new(0, 0)));
                }
                FilterPropagateResult::NoPruningPossible => {
                    update_filter_statistics_table_filter(&mut stats, &filter);
                    get.table_filters.filters.insert(filter_column, filter);
                }
            }
            self.statistics_map.insert(stats_binding, stats);
        }
        Ok(self.node_stats.take())
    }

    /// DuckDB's `PropagateTableFilter`: expression filters are propagated as
    /// expressions first, then the statistics are checked against the filter.
    fn propagate_table_filter(
        &mut self,
        stats_binding: ColumnBinding,
        stats: &mut BaseStatistics,
        filter: &mut TableFilter,
    ) -> Result<FilterPropagateResult> {
        // Evaluate each safe conjunct independently. Combining several
        // column predicates must not hide a no-match proof such as NOT IN
        // with a NULL element.
        if let TableFilter::And(children) = &*filter
            && !filter.can_throw()
            && !filter.contains_barrier()
            && children
                .iter()
                .all(|child| expression_filter(child).is_none_or(Expression::is_consistent))
        {
            let settings = super::DivisionSettings::from_client(self.optimizer.context());
            if children.iter().filter_map(expression_filter).any(|predicate| {
                matches!(
                    super::check_scan_filter(predicate, std::slice::from_ref(stats), settings),
                    FilterPropagateResult::FilterAlwaysFalse | FilterPropagateResult::FilterFalseOrNull
                )
            }) {
                return Ok(FilterPropagateResult::FilterAlwaysFalse);
            }
        }
        if let TableFilter::And(children) = filter {
            let before = children.len();
            let result = drop_redundant_conjuncts(children, stats);
            self.removed_expressions |= before != children.len();
            if result != FilterPropagateResult::NoPruningPossible {
                return Ok(result);
            }
            if children.len() == 1 {
                *filter = children.remove(0);
            }
        }
        // Filters on one scan column may have been grouped into an
        // implicit AND before the conjunction simplifier could see them.
        if !filter.can_throw()
            && !filter.contains_barrier()
            && let TableFilter::And(children) = filter
            && children
                .iter()
                .all(|f| expression_filter(f).is_none_or(|e| !e.is_volatile()))
            && children
                .iter()
                .any(roastedduck_planner::operator::table_filter_rejects_null)
        {
            let before = children.len();
            children.retain(|f| !(is_constant_or_null_filter(f) && can_replace_constant_or_null(f)));
            self.removed_expressions |= before != children.len();
            if children.len() == 1 {
                *filter = children.remove(0);
            }
        }
        if let TableFilter::Expression(expression_filter) = filter
            && let Some(table_filter) = expression_filter.as_any().downcast_ref::<ExpressionTableFilter>()
        {
            // What the statistics of the full column say about the predicate, before it
            // narrows them: its own bounds cannot justify removing the filter.
            let checked =
                if table_filter.expression.contains_barrier() || !table_filter.expression.is_consistent() {
                    FilterPropagateResult::NoPruningPossible
                } else {
                    match super::check_scan_filter(
                        &table_filter.expression,
                        std::slice::from_ref(stats),
                        super::DivisionSettings::from_client(self.optimizer.context()),
                    ) {
                        // Functions that check statistics themselves, such as `&&`.
                        FilterPropagateResult::NoPruningPossible => expression_filter.check_statistics(stats),
                        result => result,
                    }
                };
            if checked == FilterPropagateResult::FilterAlwaysFalse {
                return Ok(checked);
            }
            // Run the predicate on the column binding, with the column's statistics.
            let mut reference = None;
            let mut condition = table_filter.expression.clone();
            replace_references(&mut condition, &mut |expression| {
                reference = Some(expression.clone());
                let mut column = Expression::column_ref(
                    expression.alias.clone(),
                    stats.logical_type().clone(),
                    stats_binding,
                    0,
                );
                column.alias.clone_from(&expression.alias);
                column
            });
            self.statistics_map.insert(stats_binding, stats.clone());
            // Propagation can replace a decided comparison, which narrows the column, too.
            let comparison = matches!(
                condition.kind,
                ExpressionKind::Comparison(_) | ExpressionKind::Between(_)
            )
            .then(|| condition.clone());
            let result = self.handle_filter(&mut condition)?;
            self.update_filter_statistics(comparison.as_ref().unwrap_or(&condition));
            if let Some(updated) = self.statistics_map.remove(&stats_binding) {
                *stats = updated;
            }
            if let Some(reference) = reference {
                replace_column_refs_with(&mut condition, &reference);
            }
            *filter = TableFilter::Expression(Arc::new(ExpressionTableFilter {
                expression: condition,
            }));
            return Ok(if result == FilterPropagateResult::NoPruningPossible {
                checked
            } else {
                result
            });
        }
        Ok(column_filter_result(filter, stats))
    }

    /// DuckDB's `PropagateStatistics(LogicalProjection)`.
    fn propagate_projection(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        self.node_stats = self.propagate_child(node, 0)?;
        if node.children[0].operator_type() == LogicalOperatorType::LogicalEmptyResult {
            replace_with_empty_result(node)?;
            return Ok(self.node_stats.take());
        }
        let LogicalKind::Projection { table_index } = node.kind else {
            return Ok(self.node_stats.take());
        };
        for (index, expression) in node.expressions.iter_mut().enumerate() {
            if let Some(stats) = self.propagate_expression(expression)? {
                self.statistics_map
                    .entry(ColumnBinding::new(table_index, index as u64))
                    .or_insert(stats);
            }
        }
        Ok(self.node_stats.take())
    }

    /// DuckDB's `PropagateStatistics(LogicalAggregate)`.
    fn propagate_aggregate(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        self.node_stats = self.propagate_child(node, 0)?;
        let LogicalKind::Aggregate(aggregate) = &mut node.kind else {
            return Ok(self.node_stats.take());
        };
        let multiple_grouping_sets = aggregate.grouping_sets.len() > 1;
        let grouping_sets = aggregate.grouping_sets.len().max(1) as u64;
        let is_ungrouped = aggregate.groups.is_empty();
        let group_index = aggregate.group_index;
        let aggregate_index = aggregate.aggregate_index;
        aggregate.group_stats = vec![None; aggregate.groups.len()];
        for (index, group) in aggregate.groups.iter_mut().enumerate() {
            let Some(stats) = self.propagate_expression(group)? else {
                continue;
            };
            // With several grouping sets a key is emitted once per set.
            let mut stats = stats;
            if multiple_grouping_sets {
                stats.reset_additive_statistics();
            }
            aggregate.group_stats[index] = Some(stats.clone());
            if multiple_grouping_sets {
                // Grouping sets can introduce NULLs into the groups.
                continue;
            }
            self.statistics_map
                .insert(ColumnBinding::new(group_index, index as u64), stats);
        }
        for (index, expression) in node.expressions.iter_mut().enumerate() {
            if let Some(stats) = self.propagate_expression(expression)? {
                self.statistics_map
                    .insert(ColumnBinding::new(aggregate_index, index as u64), stats);
            }
        }
        // Whether the aggregates' inputs, column references all, cannot be NULL.
        let inputs_valid = node.expressions.iter().all(|expression| {
            let ExpressionKind::Aggregate(aggregate) = &expression.kind else {
                return false;
            };
            aggregate.children.iter().all(|child| {
                child.as_column_ref().is_some_and(|column| {
                    self.statistics_map
                        .get(&column.binding)
                        .is_some_and(|stats| !stats.can_have_null())
                })
            })
        });
        if let LogicalKind::Aggregate(aggregate) = &mut node.kind {
            aggregate.distinct_validity = if inputs_valid {
                roastedduck_planner::TupleDataValidityType::CannotHaveNullValues
            } else {
                roastedduck_planner::TupleDataValidityType::CanHaveNullValues
            };
        }
        // Whole-table count/min/max may be answered by the row group statistics.
        self.try_execute_aggregates(node)?;
        let input = self.node_stats.take();
        if is_ungrouped {
            // One row, even without input.
            return Ok(Some(NodeStatistics::new(grouping_sets, grouping_sets)));
        }
        if multiple_grouping_sets {
            // Every set has as many groups as the input rows at most, and `()` always has one.
            let sets = NodeStatistics::new(1, grouping_sets);
            return Ok(input.and_then(|mut input| {
                input.max_cardinality = input.max_cardinality.map(|rows| rows.max(1));
                multiply_cardinalities(Some(input), sets)
            }));
        }
        Ok(input)
    }

    /// DuckDB's `PropagateStatistics(LogicalCrossProduct)`.
    fn propagate_cross_product(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        let left = self.propagate_child(node, 0)?;
        let right = self.propagate_child(node, 1)?;
        // Every row of each side is emitted once per row of the other.
        self.reset_additive_statistics(&node.children[0].column_bindings());
        self.reset_additive_statistics(&node.children[1].column_bindings());
        let (Some(left), Some(right)) = (left, right) else {
            return Ok(None);
        };
        Ok(multiply_cardinalities(Some(left), right))
    }

    /// DuckDB 2.0.1's `PropagateStatistics(LogicalSecureView)`: the view's contents are
    /// optimized with their own statistics, but only the statistics of the columns it emits
    /// may cross the boundary, and only if it emits every row it reads; otherwise they
    /// would expose values of rows it does not return (through `stats()`, or by pruning a
    /// filter above it). No cardinality escapes a view that hides rows either.
    fn propagate_secure_view(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        let before: std::collections::HashSet<ColumnBinding> = self.statistics_map.keys().copied().collect();
        let child_stats = self.propagate_child(node, 0)?;
        let propagate = matches!(&node.kind, LogicalKind::SecureView(view) if view.propagate_statistics);
        let exposed: std::collections::HashSet<ColumnBinding> = if propagate {
            node.column_bindings().into_iter().collect()
        } else {
            std::collections::HashSet::new()
        };
        self.statistics_map
            .retain(|binding, _| before.contains(binding) || exposed.contains(binding));
        Ok(if propagate { child_stats } else { None })
    }

    /// DuckDB's `PropagateStatistics(LogicalOrder)`.
    fn propagate_order(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        self.node_stats = self.propagate_child(node, 0)?;
        // Sorting preserves its input cardinality. Cache that estimate
        // before compression can put another projection above this order.
        // The early pass runs before the join order optimizer, which would
        // take the estimates cached here and below for its own.
        if !self.simplify_filters && node.estimated_cardinality.is_none() {
            node.estimate_cardinality();
        }
        if let LogicalKind::Order { orders, .. } = &mut node.kind {
            for order in orders {
                self.propagate_expression(&mut order.expression)?;
            }
        }
        Ok(self.node_stats.take())
    }

    /// DuckDB's `PropagateStatistics(LogicalWindow)`: the partitions, orders and frame
    /// expressions of the window functions.
    fn propagate_window(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        self.node_stats = self.propagate_child(node, 0)?;
        for expression in &mut node.expressions {
            let ExpressionKind::Window(window) = &mut expression.kind else {
                continue;
            };
            window.partition_stats.clear();
            for partition in &mut window.partitions {
                window.partition_stats.push(self.propagate_expression(partition)?);
            }
            for order in &mut window.orders {
                self.propagate_expression(&mut order.expression)?;
            }
            for frame in [
                &mut window.start_expr,
                &mut window.end_expr,
                &mut window.offset_expr,
                &mut window.default_expr,
            ]
            .into_iter()
            .flatten()
            {
                self.propagate_expression(frame)?;
            }
            for order in &mut window.arg_orders {
                self.propagate_expression(&mut order.expression)?;
            }
            if window.aggregate.is_some() {
                let mut stats = Vec::with_capacity(window.children.len());
                for arg in &mut window.children {
                    stats.push(
                        self.propagate_expression(arg)?
                            .unwrap_or_else(|| BaseStatistics::create_unknown(arg.return_type.clone())),
                    );
                }
                super::function::propagate_aggregate_function(self, expression, &stats)?;
            }
        }
        Ok(self.node_stats.take())
    }

    /// DuckDB's `PropagateUnion` / `PropagateStatistics(LogicalSetOperation)`.
    fn propagate_set_operation(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        let LogicalKind::SetOperation {
            table_index,
            column_count,
            ..
        } = node.kind
        else {
            return Ok(None);
        };
        let is_union = node.operator_type() == LogicalOperatorType::LogicalUnion;
        let mut child_stats = Vec::with_capacity(node.children.len());
        for index in 0..node.children.len() {
            child_stats.push(self.propagate_child(node, index)?);
        }
        let child_bindings: Vec<Vec<ColumnBinding>> = node
            .children
            .iter()
            .map(LogicalOperator::column_bindings)
            .collect();
        for column in 0..column_count as usize {
            let new_stats = if is_union {
                let mut merged: Option<BaseStatistics> = None;
                let mut complete = true;
                for bindings in &child_bindings {
                    let Some(stats) = bindings
                        .get(column)
                        .and_then(|binding| self.statistics_map.get(binding))
                    else {
                        complete = false;
                        break;
                    };
                    match &mut merged {
                        Some(merged) => merged.merge(stats),
                        None => merged = Some(stats.clone()),
                    }
                }
                if complete { merged } else { None }
            } else {
                // EXCEPT/INTERSECT: the left side's statistics are correct.
                let left = child_bindings[0]
                    .get(column)
                    .and_then(|binding| self.statistics_map.get(binding));
                let right = child_bindings
                    .get(1)
                    .and_then(|bindings| bindings.get(column))
                    .and_then(|binding| self.statistics_map.get(binding));
                left.filter(|_| right.is_some()).cloned()
            };
            if let Some(stats) = new_stats {
                self.statistics_map
                    .insert(ColumnBinding::new(table_index, column as u64), stats);
            }
        }
        if is_union {
            let mut stats = child_stats.into_iter();
            let mut result = stats.next().flatten();
            for other in stats {
                let Some(other) = other else {
                    return Ok(None);
                };
                result = add_cardinalities(result, other);
            }
            return Ok(result);
        }
        match (
            child_stats.first().copied().flatten(),
            child_stats.get(1).copied().flatten(),
        ) {
            (Some(left), Some(_)) => Ok(Some(left)),
            _ => Ok(None),
        }
    }

    /// DuckDB's `PropagateStatistics(LogicalPositionalJoin)`: both sides may be padded
    /// with NULLs.
    fn propagate_positional_join(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        // As in DuckDB, the cardinality lives in the member `node_stats`, which the
        // propagation of the other children moves out (so it is usually gone).
        self.node_stats = self.propagate_child(node, 0)?;
        for index in 1..node.children.len() {
            let child_stats = self.propagate_child(node, index)?;
            self.node_stats = match (self.node_stats, child_stats) {
                (Some(stats), Some(child)) => match (
                    stats.estimated_cardinality,
                    stats.max_cardinality,
                    child.estimated_cardinality,
                    child.max_cardinality,
                ) {
                    (Some(estimate), Some(max), Some(child_estimate), Some(child_max)) => Some(
                        NodeStatistics::new(estimate.max(child_estimate), max.max(child_max)),
                    ),
                    _ => None,
                },
                _ => None,
            };
        }
        for child in &node.children {
            for binding in child.column_bindings() {
                if let Some(stats) = self.statistics_map.get_mut(&binding) {
                    set_can_have_null(stats, true);
                }
            }
        }
        Ok(self.node_stats.take())
    }

    /// Simplifies the condition of a comparison join that is no comparison; one that always
    /// holds is dropped.
    fn propagate_residual(&mut self, node: &mut LogicalOperator) -> Result<()> {
        let LogicalKind::ComparisonJoin(join) = &mut node.kind else {
            return Ok(());
        };
        let Some(predicate) = &mut join.predicate else {
            return Ok(());
        };
        self.propagate_expression(predicate)?;
        if self.expression_is_constant(predicate, &Value::boolean(true)) {
            join.predicate = None;
            self.removed_expressions = true;
        }
        Ok(())
    }

    /// DuckDB's `PropagateStatistics(LogicalJoin)`.
    fn propagate_join(&mut self, node: &mut LogicalOperator) -> Result<Option<NodeStatistics>> {
        // As in DuckDB, the cardinality lives in the member `node_stats`, which the
        // propagation of the right child moves out (so join cardinalities are usually
        // unknown).
        self.node_stats = self.propagate_child(node, 0)?;
        for index in 1..node.children.len() {
            let child_stats = self.propagate_child(node, index)?;
            self.node_stats = match child_stats {
                None => None,
                Some(child) => self
                    .node_stats
                    .and_then(|stats| multiply_cardinalities(Some(stats), child)),
            };
        }
        let Some(join_type) = node.join_type() else {
            return Ok(self.node_stats.take());
        };
        if !matches!(join_type, JoinType::Inner | JoinType::Semi) {
            // The others can emit rows without a match: more than the product.
            self.node_stats = None;
        }
        let adds_null_on_left = is_right_outer_join(join_type);
        let adds_null_on_right = is_left_outer_join(join_type) || join_type == JoinType::Single;
        let left_bindings = if adds_null_on_left {
            node.children[0].column_bindings()
        } else {
            Vec::new()
        };
        let right_bindings = if adds_null_on_right {
            node.children[1].column_bindings()
        } else {
            Vec::new()
        };
        // Joins that can emit a row of a side several times invalidate that side's additive
        // statistics.
        let duplicates_left = matches!(
            join_type,
            JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Outer
        );
        let duplicates_right = duplicates_left || join_type == JoinType::Single;
        if duplicates_left {
            self.reset_additive_statistics(&node.children[0].column_bindings());
        }
        if duplicates_right {
            self.reset_additive_statistics(&node.children[1].column_bindings());
        }
        if matches!(node.kind, LogicalKind::ComparisonJoin(_)) {
            // 2.0.1: every condition is evaluated over the candidate pairs of the inputs, so
            // its verification statistics come from the input statistics, before any
            // condition narrows them; the narrowing pass below attaches none.
            if self.optimizer.config.verify_stats
                && let LogicalKind::ComparisonJoin(join) = &mut node.kind
            {
                for condition in &mut join.conditions {
                    self.propagate_expression(&mut condition.left)?;
                    self.propagate_expression(&mut condition.right)?;
                }
                if let Some(predicate) = &mut join.predicate {
                    self.propagate_expression(predicate)?;
                }
            }
            let attach = std::mem::replace(&mut self.attach_verification_stats, false);
            let result = self
                .propagate_comparison_join(node)
                .and_then(|()| self.propagate_residual(node));
            self.attach_verification_stats = attach;
            result?;
            // The conditions run over pairs that repeat rows of either side: no additive
            // totals in their verification statistics.
            if let LogicalKind::ComparisonJoin(join) = &mut node.kind {
                for condition in &mut join.conditions {
                    reset_additive_verification_stats(&mut condition.left);
                    reset_additive_verification_stats(&mut condition.right);
                }
                if let Some(predicate) = &mut join.predicate {
                    reset_additive_verification_stats(predicate);
                }
            }
        } else if let LogicalKind::AnyJoin { condition, .. } = &mut node.kind {
            self.propagate_expression(condition)?;
            reset_additive_verification_stats(condition);
            match self.classify_filter(condition) {
                FilterPropagateResult::FilterAlwaysTrue => {
                    handle_join_always_matches(node)?;
                }
                FilterPropagateResult::FilterAlwaysFalse | FilterPropagateResult::FilterFalseOrNull => {
                    handle_join_never_matches(node)?;
                }
                _ => {}
            }
        }
        for binding in right_bindings.iter().chain(&left_bindings) {
            if let Some(stats) = self.statistics_map.get_mut(binding) {
                set_can_have_null(stats, true);
            }
        }
        Ok(self.node_stats.take())
    }

    /// DuckDB's `PropagateStatistics(LogicalComparisonJoin)`: conditions the statistics
    /// decide simplify or eliminate the join; inner joins narrow the statistics of both
    /// sides and filter the inputs accordingly.
    #[allow(clippy::too_many_lines)]
    fn propagate_comparison_join(&mut self, node: &mut LogicalOperator) -> Result<()> {
        let mut index = 0;
        loop {
            let LogicalKind::ComparisonJoin(join) = &mut node.kind else {
                return Ok(());
            };
            if index >= join.conditions.len() {
                return Ok(());
            }
            let join_type = join.join_type;
            let is_asof = join.operator_type == LogicalOperatorType::LogicalAsofJoin;
            let condition_count = join.conditions.len();
            let condition = &mut join.conditions[index];
            let comparison = condition.comparison;
            let stats_left = self.propagate_expression(&mut condition.left)?;
            let stats_right = self.propagate_expression(&mut condition.right)?;
            if let (Some(left), Some(right)) = (&stats_left, &stats_right) {
                if is_compare_distinct(comparison) && left.can_have_null() && right.can_have_null() {
                    // NULLs compare equal and both sides have them: nothing to do.
                    index += 1;
                    continue;
                }
                let prune_result = Self::propagate_comparison(left, right, comparison);
                if is_always_false(prune_result) {
                    // None of the join conditions matter.
                    if handle_join_never_matches(node)? {
                        return Ok(());
                    }
                } else if prune_result == FilterPropagateResult::FilterAlwaysTrue {
                    let asof_inequality = is_asof
                        && matches!(
                            comparison,
                            ExpressionType::CompareGreaterthan
                                | ExpressionType::CompareGreaterthanorequalto
                                | ExpressionType::CompareLessthan
                                | ExpressionType::CompareLessthanorequalto
                        );
                    if asof_inequality {
                        // The ASOF inequality also means "closest match only".
                        index += 1;
                        continue;
                    }
                    // Retain the hash key if its residual still decides which
                    // candidate pairs match.
                    if join.predicate.is_some() && !is_asof {
                        index += 1;
                        continue;
                    }
                    if condition_count > 1 {
                        self.removed_expressions = true;
                        join.conditions.remove(index);
                        continue;
                    }
                    // The only condition is always true.
                    if handle_join_always_matches(node)? {
                        self.removed_expressions = true;
                        return Ok(());
                    }
                }
            }
            if is_compare_distinct(comparison) {
                index += 1;
                continue;
            }
            if matches!(join_type, JoinType::Inner | JoinType::Semi | JoinType::RightSemi) {
                let LogicalKind::ComparisonJoin(join) = &mut node.kind else {
                    return Ok(());
                };
                let condition = &mut join.conditions[index];
                self.update_filter_statistics_comparison(&condition.left, &condition.right, comparison);
                let updated_left = self.propagate_expression(&mut condition.left)?;
                let updated_right = self.propagate_expression(&mut condition.right)?;
                if let (Some(before_left), Some(before_right), Some(after_left), Some(after_right)) =
                    (&stats_left, &stats_right, &updated_left, &updated_right)
                    && matches!(condition.left.kind, ExpressionKind::ColumnRef(_))
                    && matches!(condition.right.kind, ExpressionKind::ColumnRef(_))
                {
                    let left_expression = condition.left.clone();
                    let right_expression = condition.right.clone();
                    self.create_filter_from_join_stats(
                        &mut node.children[0],
                        &left_expression,
                        before_left,
                        after_left,
                    )?;
                    self.create_filter_from_join_stats(
                        &mut node.children[1],
                        &right_expression,
                        before_right,
                        after_right,
                    )?;
                }
            }
            index += 1;
        }
    }

    /// Filters the input of a join to the range the join keeps (DuckDB's
    /// `CreateFilterFromJoinStats`).
    fn create_filter_from_join_stats(
        &mut self,
        child: &mut LogicalOperator,
        expression: &Expression,
        before: &BaseStatistics,
        after: &BaseStatistics,
    ) -> Result<()> {
        if self.simplify_filters
            || !matches!(expression.kind, ExpressionKind::ColumnRef(_))
            || !is_integral(&expression.return_type)
            || !has_min_max(before)
            || !has_min_max(after)
        {
            return Ok(());
        }
        let (Some(min_before), Some(max_before), Some(min_after), Some(max_after)) = (
            numeric_min(before),
            numeric_max(before),
            numeric_min(after),
            numeric_max(after),
        ) else {
            return Ok(());
        };
        let ty = &expression.return_type;
        let mut filters = Vec::new();
        if greater(min_after, min_before) {
            filters.push(Expression::comparison(
                ExpressionType::CompareGreaterthanorequalto,
                expression.clone(),
                Expression::constant(min_after.to_value(ty)),
            ));
        }
        if greater(max_before, max_after) {
            filters.push(Expression::comparison(
                ExpressionType::CompareLessthanorequalto,
                expression.clone(),
                Expression::constant(max_after.to_value(ty)),
            ));
        }
        if filters.is_empty() {
            return Ok(());
        }
        let input = std::mem::replace(child, placeholder());
        let filter = LogicalOperator::new(LogicalKind::Filter {
            projection_map: Vec::new(),
        })
        .with_expressions(filters)
        .with_children(vec![input]);
        // Mark joins must not become semi joins here.
        *child = FilterPushdown::new(self.optimizer, false).rewrite(filter)?;
        Ok(())
    }
}

/// Appends the columns a join emits of one side to the projection map of its replacement
/// (DuckDB's `AddProjectedColumns`).
fn add_projected_columns(result: &mut Vec<u64>, projection_map: &[u64], column_count: usize, offset: usize) {
    if projection_map.is_empty() {
        result.extend((0..column_count).map(|column| (offset + column) as u64));
    } else {
        result.extend(projection_map.iter().map(|&column| offset as u64 + column));
    }
}

/// Both kinds of joins may project columns out of either input.
fn join_layout(kind: &mut LogicalKind) -> Option<(JoinType, &mut Vec<u64>, &mut Vec<u64>)> {
    match kind {
        LogicalKind::ComparisonJoin(join) => Some((
            join.join_type,
            &mut join.left_projection_map,
            &mut join.right_projection_map,
        )),
        LogicalKind::AnyJoin {
            join_type,
            left_projection_map,
            right_projection_map,
            ..
        } => Some((*join_type, left_projection_map, right_projection_map)),
        _ => None,
    }
}

/// A join whose condition never matches (DuckDB's `HandleJoinNeverMatches`): inner and
/// semi joins are empty, an anti join is the side it emits, an outer join pads an empty
/// side. Returns whether the join was replaced.
fn handle_join_never_matches(node: &mut LogicalOperator) -> Result<bool> {
    let Some((join_type, left_map, right_map)) = join_layout(&mut node.kind) else {
        return Ok(false);
    };
    match join_type {
        JoinType::RightSemi | JoinType::Semi | JoinType::Inner => {
            replace_with_empty_result(node)?;
        }
        // The output is exactly one side: promote it with its projection map, so that the
        // output layout stays the same.
        JoinType::RightAnti => {
            let projection_map = std::mem::take(right_map);
            let child = std::mem::replace(&mut node.children[1], placeholder());
            *node = promote_join_side(child, projection_map)?;
        }
        JoinType::Anti => {
            let projection_map = std::mem::take(left_map);
            let child = std::mem::replace(&mut node.children[0], placeholder());
            *node = promote_join_side(child, projection_map)?;
        }
        JoinType::Left => replace_with_empty_result(&mut node.children[1])?,
        JoinType::Right => replace_with_empty_result(&mut node.children[0])?,
        // A full outer join needs both sides; mark and single joins need to know whether
        // the right side has NULLs.
        _ => return Ok(false),
    }
    Ok(true)
}

/// A join whose only condition always matches (DuckDB's `HandleJoinAlwaysMatches`): an
/// inner join is a cross product and a semi join a cross product with one row of the other
/// side, both keeping the columns the join emitted. Anti joins stay: with no rows on the
/// other side every row survives. Returns whether the join was replaced.
fn handle_join_always_matches(node: &mut LogicalOperator) -> Result<bool> {
    let Some((join_type, left_map, right_map)) = join_layout(&mut node.kind) else {
        return Ok(false);
    };
    let estimated_cardinality = node.estimated_cardinality;
    match join_type {
        JoinType::RightSemi | JoinType::Semi => {
            let emitted = if join_type == JoinType::RightSemi {
                std::mem::take(right_map)
            } else {
                std::mem::take(left_map)
            };
            if join_type == JoinType::RightSemi {
                node.children.swap(0, 1);
            }
            // The cross product also emits the other side: project it out again.
            let mut projection_map = Vec::new();
            add_projected_columns(
                &mut projection_map,
                &emitted,
                node.children[0].column_bindings().len(),
                0,
            );
            // The other side only has to produce a row.
            let right = std::mem::replace(&mut node.children[1], placeholder());
            let mut limit = LogicalOperator::new(LogicalKind::Limit {
                limit: BoundLimitNode::ConstantValue(1),
                offset: BoundLimitNode::Unset,
                unpruned_offset: None,
            })
            .with_children(vec![right]);
            limit.estimated_cardinality = Some(1);
            let left = std::mem::replace(&mut node.children[0], placeholder());
            let mut product = cross_product(left, limit);
            product.estimated_cardinality = estimated_cardinality;
            *node = promote_join_side(product, projection_map)?;
        }
        JoinType::Inner => {
            // Keep the columns the join emits.
            let mut projection_map = Vec::new();
            if !left_map.is_empty() || !right_map.is_empty() {
                let left_count = node.children[0].column_bindings().len();
                add_projected_columns(&mut projection_map, left_map, left_count, 0);
                add_projected_columns(
                    &mut projection_map,
                    right_map,
                    node.children[1].column_bindings().len(),
                    left_count,
                );
            }
            let left = std::mem::replace(&mut node.children[0], placeholder());
            let right = std::mem::replace(&mut node.children[1], placeholder());
            let mut product = cross_product(left, right);
            product.estimated_cardinality = estimated_cardinality;
            *node = promote_join_side(product, projection_map)?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// A cross product of two inputs (DuckDB's `LogicalCrossProduct::Create`).
fn cross_product(left: LogicalOperator, right: LogicalOperator) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::CrossProduct).with_children(vec![left, right])
}

/// DuckDB's `LogicalType::IsIntegral`.
fn is_integral(ty: &roastedduck_types::LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::TinyInt
            | LogicalTypeId::SmallInt
            | LogicalTypeId::Integer
            | LogicalTypeId::BigInt
            | LogicalTypeId::UTinyInt
            | LogicalTypeId::USmallInt
            | LogicalTypeId::UInteger
            | LogicalTypeId::UBigInt
            | LogicalTypeId::HugeInt
            | LogicalTypeId::UHugeInt
    )
}

/// Whether `expression` is `constant_or_null(value, ...)` (DuckDB's
/// `ConstantOrNull::IsConstantOrNull`).
pub(super) fn is_constant_or_null(expression: &Expression, value: bool) -> bool {
    let ExpressionKind::Function(function) = &expression.kind else {
        return false;
    };
    &*function.function.name == b"constant_or_null"
        && function
            .children
            .first()
            .and_then(Expression::as_constant)
            .is_some_and(|constant| *constant == Value::boolean(value))
}

/// Whether a table filter is a `constant_or_null(TRUE, ...)` expression filter.
fn is_constant_or_null_filter(filter: &TableFilter) -> bool {
    expression_filter(filter).is_some_and(|expression| is_constant_or_null(expression, true))
}

/// Whether a `constant_or_null` table filter only reads the column and constants (DuckDB's
/// `CanReplaceConstantOrNull`).
fn can_replace_constant_or_null(filter: &TableFilter) -> bool {
    let Some(expression) = expression_filter(filter) else {
        return true;
    };
    let ExpressionKind::Function(function) = &expression.kind else {
        return true;
    };
    function.children.iter().skip(1).all(|child| {
        matches!(child.kind, ExpressionKind::Reference(_))
            || child.as_constant().is_some_and(|v| !v.is_null())
    })
}

/// What the statistics of a whole column say about a filter on it. Unlike the zone maps of
/// row groups, they also prove comparisons of strings.
fn column_filter_result(filter: &TableFilter, stats: &BaseStatistics) -> FilterPropagateResult {
    match filter.check_statistics(stats) {
        FilterPropagateResult::NoPruningPossible => match filter {
            TableFilter::ConstantComparison { op, constant } if stats.string().is_some() => {
                StatisticsPropagator::propagate_comparison(
                    stats,
                    &BaseStatistics::from_constant(constant),
                    comparison_type(*op),
                )
            }
            _ => FilterPropagateResult::NoPruningPossible,
        },
        result => result,
    }
}

/// Drops the conjuncts of a table filter that hold for every row by the statistics of the
/// column, and those that also are NULL for its NULLs if another conjunct rejects those (in
/// 2.0.1 such a conjunct becomes a `constant_or_null`, which the conjunction then loses).
/// The result is `NoPruningPossible` unless it holds for all that is left.
fn drop_redundant_conjuncts(
    conjuncts: &mut Vec<TableFilter>,
    stats: &BaseStatistics,
) -> FilterPropagateResult {
    conjuncts.retain(|conjunct| {
        conjunct.has_dynamic_filter()
            || column_filter_result(conjunct, stats) != FilterPropagateResult::FilterAlwaysTrue
    });
    if conjuncts.is_empty() {
        return FilterPropagateResult::FilterAlwaysTrue;
    }
    let only_rejects_null = |conjunct: &TableFilter| {
        !conjunct.has_dynamic_filter()
            && column_filter_result(conjunct, stats) == FilterPropagateResult::FilterTrueOrNull
            && is_null_only_for_null_column(conjunct)
    };
    if conjuncts.iter().all(only_rejects_null) {
        return FilterPropagateResult::FilterTrueOrNull;
    }
    if conjuncts.iter().any(|conjunct| {
        !only_rejects_null(conjunct) && roastedduck_planner::operator::table_filter_rejects_null(conjunct)
    }) {
        conjuncts.retain(|conjunct| !only_rejects_null(conjunct));
    }
    FilterPropagateResult::NoPruningPossible
}

/// Whether a filter is NULL exactly when its column is, so that a filter the statistics
/// prove to be true or NULL can become `IS NOT NULL` (DuckDB's `IsNullOnlyForNullColumn`).
fn is_null_only_for_null_column(filter: &TableFilter) -> bool {
    match filter {
        TableFilter::ConstantComparison { .. } | TableFilter::In(_) => true,
        TableFilter::And(children) | TableFilter::Or(children) => {
            children.iter().all(is_null_only_for_null_column)
        }
        _ => expression_filter(filter).is_some_and(expression_is_null_only_for_null_column),
    }
}

/// [`is_null_only_for_null_column`] of an expression over the column.
fn expression_is_null_only_for_null_column(expression: &Expression) -> bool {
    /// Whether all arguments are the column or constants, and one is the column.
    fn column_or_constants<'e>(arguments: impl IntoIterator<Item = &'e Expression>) -> bool {
        let mut has_column = false;
        for argument in arguments {
            if matches!(argument.kind, ExpressionKind::Reference(_)) {
                has_column = true;
            } else if argument.as_constant().is_none_or(Value::is_null) {
                // CASE or COALESCE can be NULL independently of the column.
                return false;
            }
        }
        has_column
    }
    match &expression.kind {
        ExpressionKind::Reference(_) => true,
        ExpressionKind::Function(_) if is_constant_or_null(expression, true) => {
            column_or_constants(expression.children().into_iter().skip(1))
        }
        ExpressionKind::Function(function) => {
            function.function.null_handling == NullHandling::Default
                && column_or_constants(&function.children)
        }
        ExpressionKind::Comparison(comparison) => {
            !is_compare_distinct(expression.expression_type)
                && column_or_constants([&comparison.left, &comparison.right])
        }
        ExpressionKind::Between(between) => {
            column_or_constants([&between.input, &between.lower, &between.upper])
        }
        ExpressionKind::Cast(cast) => !cast.try_cast && column_or_constants([&cast.child]),
        ExpressionKind::Operator(operator) => match expression.expression_type {
            ExpressionType::OperatorNot => operator
                .children
                .iter()
                .all(expression_is_null_only_for_null_column),
            ExpressionType::CompareIn => {
                matches!(operator.children.first(), Some(key) if matches!(key.kind, ExpressionKind::Reference(_)))
                    && column_or_constants(&operator.children)
            }
            _ => false,
        },
        ExpressionKind::Conjunction(conjunction) => conjunction
            .children
            .iter()
            .all(expression_is_null_only_for_null_column),
        _ => false,
    }
}

/// The predicate of an expression table filter.
fn expression_filter(filter: &TableFilter) -> Option<&Expression> {
    let TableFilter::Expression(expression) = filter else {
        return None;
    };
    expression
        .as_any()
        .downcast_ref::<ExpressionTableFilter>()
        .map(|filter| &filter.expression)
}

/// Replaces the input references of a table filter predicate.
fn replace_references(expression: &mut Expression, replace: &mut impl FnMut(&Expression) -> Expression) {
    if matches!(expression.kind, ExpressionKind::Reference(_)) {
        *expression = replace(expression);
        return;
    }
    expression.for_each_child_mut(|child| replace_references(child, replace));
}

/// Turns the column references back into the table filter's input reference.
fn replace_column_refs_with(expression: &mut Expression, reference: &Expression) {
    if matches!(expression.kind, ExpressionKind::ColumnRef(_)) {
        let alias = std::mem::take(&mut expression.alias);
        *expression = reference.clone();
        if !alias.is_empty() {
            expression.alias = alias;
        }
        return;
    }
    expression.for_each_child_mut(|child| replace_column_refs_with(child, reference));
}

/// Narrows statistics by `x <comparison> constant` (DuckDB's
/// `UpdateFilterStatistics(BaseStatistics &, ExpressionType, const Value &)`).
fn update_filter_statistics_constant(
    stats: &mut BaseStatistics,
    comparison: ExpressionType,
    constant: &Value,
) {
    if !is_compare_distinct(comparison) {
        set_can_have_null(stats, false);
    }
    if !stats.logical_type().is_numeric() || !has_min_max(stats) {
        return;
    }
    let bound = numeric_value(constant);
    if bound.is_some_and(|bound| numeric_min(stats).is_some_and(|min| min.compare(bound).is_none())) {
        return;
    }
    match comparison {
        ExpressionType::CompareLessthan | ExpressionType::CompareLessthanorequalto => set_max(stats, bound),
        ExpressionType::CompareGreaterthan | ExpressionType::CompareGreaterthanorequalto => {
            set_min(stats, bound);
        }
        ExpressionType::CompareEqual => {
            set_min(stats, bound);
            set_max(stats, bound);
        }
        _ => {}
    }
}

/// Narrows the statistics of both sides of `left <comparison> right` (DuckDB's
/// `UpdateFilterStatistics(BaseStatistics &, BaseStatistics &, ExpressionType)`).
fn update_filter_statistics_pair(
    left: &mut BaseStatistics,
    right: &mut BaseStatistics,
    comparison: ExpressionType,
) {
    if !is_compare_distinct(comparison) {
        set_can_have_null(left, false);
        set_can_have_null(right, false);
    }
    if !left.logical_type().is_numeric() || !has_min_max(left) || !has_min_max(right) {
        return;
    }
    let (Some(lmin), Some(lmax), Some(rmin), Some(rmax)) = (
        numeric_min(left),
        numeric_max(left),
        numeric_min(right),
        numeric_max(right),
    ) else {
        return;
    };
    if lmin.compare(rmin).is_none() {
        return;
    }
    match comparison {
        ExpressionType::CompareLessthan | ExpressionType::CompareLessthanorequalto => {
            if greater(lmax, rmax) {
                set_max(left, Some(rmax));
            }
            if greater(lmin, rmin) {
                set_min(right, Some(lmin));
            }
        }
        ExpressionType::CompareGreaterthan | ExpressionType::CompareGreaterthanorequalto => {
            if greater(rmax, lmax) {
                set_max(right, Some(lmax));
            }
            if greater(rmin, lmin) {
                set_min(left, Some(rmin));
            }
        }
        ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom => {
            if greater(lmin, rmin) {
                set_min(right, Some(lmin));
            } else {
                set_min(left, Some(rmin));
            }
            if greater(rmax, lmax) {
                set_max(right, Some(lmax));
            } else {
                set_max(left, Some(rmax));
            }
        }
        _ => {}
    }
}

/// Narrows statistics by a table filter (DuckDB's `UpdateFilterStatistics(BaseStatistics &,
/// const TableFilter &)`).
fn update_filter_statistics_table_filter(stats: &mut BaseStatistics, filter: &TableFilter) {
    match filter {
        TableFilter::And(children) => {
            for child in children {
                update_filter_statistics_table_filter(stats, child);
            }
        }
        TableFilter::ConstantComparison { op, constant } => {
            update_filter_statistics_constant(stats, comparison_type(*op), constant);
        }
        _ => {}
    }
}

/// `StatisticsPropagator::ResetAdditiveVerificationStats`.
fn reset_additive_verification_stats(expression: &mut Expression) {
    if let Some(stats) = &mut expression.verification_stats {
        std::sync::Arc::make_mut(stats).reset_additive_statistics();
    }
    expression.for_each_child_mut(reset_additive_verification_stats);
}
