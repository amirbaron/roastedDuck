//! Flattening of dependent joins (DuckDB 2.0.1's `planner/subquery/flatten_dependent_join.cpp`,
//! after "Unnesting Arbitrary Subqueries" and "Improving Unnesting of Complex Queries").
//!
//! 2.0.1 passes the correlation state explicitly: pushing a dependent join through a subtree
//! returns an [`UnnestingState`], the bindings that carry the correlated columns at the
//! subtree's output and the graph of the output bindings the rewrite moved. The operator
//! above applies that graph to its references and projection maps
//! ([`ColumnBindingRewrite::apply_to_child`]).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use roastedduck_ast::{JoinRefType, JoinType};
use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, Value};

use super::rewrite_correlated_expressions::{
    CorrelatedAggregateReplacement, rewrite_correlated_aggregates, rewrite_correlated_expressions,
};
use crate::binder::query_node::builtin_aggregate;
use crate::binder::tableref::{JoinSide, extract_join_conditions_from};
use crate::binder::{Binder, CorrelatedColumns};
use crate::binding_rewrite::{
    BindingReplacementGraph, ColumnBindingLayout, ColumnBindingReplacer, ColumnBindingRewrite,
    projection_map_mut,
};
use crate::column_binding::generate_column_bindings;
use crate::expression::{BoundColumnRefExpression, BoundOrderByNode, Expression, ExpressionKind, can_throw};
use crate::operator::{
    BoundLimitNode, JoinCondition, LogicalAggregate, LogicalComparisonJoin, LogicalKind, LogicalOperator,
};
use crate::{ColumnBinding, ExpressionType, LogicalOperatorType};

/// `row_number() OVER (PARTITION BY partitions ORDER BY orders ROWS UNBOUNDED PRECEDING)`
/// with alias `alias` (DuckDB binds `RowNumberFun` with these frame bounds).
pub(crate) fn row_number(
    partitions: Vec<Expression>,
    orders: Vec<BoundOrderByNode>,
    alias: impl Into<roastedduck_common::ByteString>,
) -> Expression {
    use roastedduck_ast::{WindowBoundary, WindowExcludeMode};
    Expression::new(
        ExpressionType::WindowRowNumber,
        LogicalType::BIGINT,
        ExpressionKind::Window(Box::new(crate::expression::BoundWindowExpression {
            partition_stats: Vec::new(),
            aggregate: None,
            bind_info: None,
            children: Vec::new(),
            partitions,
            orders,
            filter_expr: None,
            ignore_nulls: false,
            distinct: false,
            start: WindowBoundary::UnboundedPreceding,
            end: WindowBoundary::CurrentRowRows,
            exclude_clause: WindowExcludeMode::NoOther,
            start_expr: None,
            end_expr: None,
            offset_expr: None,
            default_expr: None,
            arg_orders: Vec::new(),
            dropped_arguments: Vec::new(),
        })),
    )
    .with_alias(alias)
}

/// The correlation state after a subtree was flattened (DuckDB's `UnnestingState`).
#[derive(Clone, Debug, Default)]
pub(crate) struct UnnestingState {
    pub bindings: Vec<ColumnBinding>,
    pub replacement_graph: BindingReplacementGraph,
}

impl UnnestingState {
    fn new(bindings: Vec<ColumnBinding>) -> Self {
        Self {
            bindings,
            replacement_graph: BindingReplacementGraph::default(),
        }
    }
}

/// The payload a dependent join emits besides the correlation state (DuckDB's
/// `DependentJoinOutput`).
#[derive(Default)]
struct DependentJoinOutput {
    left_payload: Vec<ColumnBinding>,
    right_payload: Vec<ColumnBinding>,
}

/// Whether a subtree references the active correlated columns, and whether it has volatile
/// expressions (DuckDB's `SubtreeAccess`).
#[derive(Clone, Copy, Debug, Default)]
struct SubtreeAccess {
    correlated: bool,
    volatile_expression: bool,
}

impl SubtreeAccess {
    fn merge(&mut self, other: Self) {
        self.correlated |= other.correlated;
        self.volatile_expression |= other.volatile_expression;
    }
}

/// An operator moved out of `op`, leaving a placeholder that is overwritten before it is
/// read (DuckDB moves the `unique_ptr`).
fn take(op: &mut LogicalOperator) -> LogicalOperator {
    std::mem::replace(op, placeholder())
}

fn placeholder() -> LogicalOperator {
    LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 })
}

fn delim_get(table_index: u64, types: &[LogicalType]) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::DelimGet {
        table_index,
        chunk_types: types.to_vec(),
    })
}

fn comparison_join(
    join_type: JoinType,
    conditions: Vec<JoinCondition>,
    children: Vec<LogicalOperator>,
) -> LogicalOperator {
    let mut join = LogicalComparisonJoin::new(join_type, LogicalOperatorType::LogicalComparisonJoin);
    join.conditions = conditions;
    LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join))).with_children(children)
}

fn not_distinct(left: Expression, right: Expression) -> JoinCondition {
    JoinCondition {
        left,
        right,
        comparison: ExpressionType::CompareNotDistinctFrom,
    }
}

/// DuckDB's `HasCTEAccessor`.
fn has_cte_accessor(op: &LogicalOperator, table_index: u64) -> bool {
    if let LogicalKind::CteRef { cte_index, .. } = &op.kind
        && *cte_index == table_index
    {
        return true;
    }
    roastedduck_common::stack::grow(|| {
        op.children
            .iter()
            .any(|child| has_cte_accessor(child, table_index))
    })
}

/// Removes the bindings of dummy scans in `op` from `bindings` (DuckDB's
/// `RemoveDummyScanBindings`).
fn remove_dummy_scan_bindings(op: &LogicalOperator, bindings: &mut Vec<ColumnBinding>) {
    if matches!(op.kind, LogicalKind::DummyScan { .. })
        && let Some(dummy) = op.column_bindings().first().copied()
    {
        bindings.retain(|binding| *binding != dummy);
    }
    roastedduck_common::stack::grow(|| {
        for child in &op.children {
            remove_dummy_scan_bindings(child, bindings);
        }
    });
}

/// `row_number() OVER (PARTITION BY partitions ORDER BY orders)` as window `table_index`
/// over `child` (DuckDB's `CreateRowNumberWindow`).
fn create_row_number_window(
    table_index: u64,
    child: LogicalOperator,
    partitions: Vec<Expression>,
    orders: Vec<BoundOrderByNode>,
) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::Window {
        window_index: table_index,
    })
    .with_expressions(vec![row_number(partitions, orders, "limit_rownum")])
    .with_children(vec![child])
}

/// DuckDB's `LogicalProjection::CreateIdentity`.
pub(crate) fn create_identity_projection(
    table_index: u64,
    mut child: LogicalOperator,
) -> Result<LogicalOperator> {
    child.resolve_operator_types()?;
    let bindings = child.column_bindings();
    let expressions = bindings
        .iter()
        .zip(&child.types)
        .map(|(binding, ty)| Expression::column_ref("", ty.clone(), *binding, 0))
        .collect();
    Ok(LogicalOperator::projection(table_index, expressions, child))
}

/// Whether `projection_map` selects `index` (DuckDB's `ProjectionMapContains`).
fn projection_map_contains(projection_map: &[u64], index: u64) -> bool {
    projection_map.contains(&index)
}

/// Appends the state columns to a non-empty projection map (DuckDB's
/// `AppendStateToProjectionMap`).
fn append_state_to_projection_map(
    projection_map: &mut Vec<u64>,
    output: &ColumnBindingLayout,
    state: &[ColumnBinding],
) -> Result<()> {
    if projection_map.is_empty() {
        return Ok(());
    }
    for binding in state {
        let index = output.position(*binding)? as u64;
        if !projection_map_contains(projection_map, index) {
            projection_map.push(index);
        }
    }
    Ok(())
}

/// The join type of a join operator.
fn join_type_of(op: &LogicalOperator) -> Result<JoinType> {
    op.join_type().ok_or_else(|| Error::internal("expected a join"))
}

fn child_projection_map(op: &mut LogicalOperator, child_index: usize) -> Result<&mut Vec<u64>> {
    projection_map_mut(op, child_index).ok_or_else(|| Error::internal("join without a projection map"))
}

/// DuckDB's `IsJoinWithProjectionMap`.
fn is_join_with_projection_map(op: &LogicalOperator) -> bool {
    matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalAnyJoin
            | LogicalOperatorType::LogicalAsofJoin
            | LogicalOperatorType::LogicalComparisonJoin
            | LogicalOperatorType::LogicalDelimJoin
    )
}

/// Whether the expression becomes NULL when the columns `column_becomes_null` selects
/// become NULL (DuckDB 2.0.1's `ExpressionBecomesNull`).
pub(crate) fn expression_becomes_null(
    expression: &Expression,
    column_becomes_null: &dyn Fn(&BoundColumnRefExpression) -> bool,
) -> bool {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        return column_becomes_null(column);
    }
    if !expression.propagates_null_values() {
        return false;
    }
    roastedduck_common::stack::grow(|| {
        expression
            .children()
            .into_iter()
            .any(|child| expression_becomes_null(child, column_becomes_null))
    })
}

/// Whether a child of `expression` can raise an error before a NULL input reaches it
/// (DuckDB's `ExpressionCanThrowOnNullInput`).
fn expression_can_throw_on_null_input(
    binder: &Binder,
    expression: &Expression,
    column_becomes_null: &dyn Fn(&BoundColumnRefExpression) -> bool,
) -> bool {
    roastedduck_common::stack::grow(|| {
        expression.children().into_iter().any(|child| {
            if !can_throw(child) {
                return false;
            }
            // CanThrow is conservative for foldable children such as implicit constant casts.
            if child.is_consistent()
                && child.is_foldable()
                && binder.context.evaluator.evaluate_scalar(child).is_ok()
            {
                return false;
            }
            // Independent children are evaluated before the parent can propagate NULL.
            !expression_becomes_null(child, column_becomes_null)
                || expression_can_throw_on_null_input(binder, child, column_becomes_null)
        })
    })
}

/// Converts ANY joins whose condition allows it into comparison joins, bottom-up (DuckDB's
/// `FinalizeAnyJoins`).
fn finalize_any_joins(plan: &mut LogicalOperator) -> Result<()> {
    roastedduck_common::stack::grow(|| {
        for child in &mut plan.children {
            finalize_any_joins(child)?;
        }
        Ok::<_, roastedduck_common::Error>(())
    })?;
    try_specialize_any_join(plan)?;
    promote_any_join_projection_maps(plan);
    Ok(())
}

/// An ANY join that keeps projection maps selects its output with a filter without
/// conditions instead (as DuckDB's `LogicalJoin::PromoteJoinSide` carries a side's map):
/// the blockwise nested loop join and the optimizer passes over ANY joins see whole input
/// rows, and the filter keeps the output bindings.
fn promote_any_join_projection_maps(plan: &mut LogicalOperator) {
    let target = if matches!(plan.kind, LogicalKind::Filter { .. }) && plan.expressions.is_empty() {
        return;
    } else {
        plan
    };
    let LogicalKind::AnyJoin {
        join_type,
        left_projection_map,
        right_projection_map,
        ..
    } = &mut target.kind
    else {
        return;
    };
    if left_projection_map.is_empty() && right_projection_map.is_empty() {
        return;
    }
    let left_count = target.children[0].column_bindings().len() as u64;
    let right_count = target.children[1].column_bindings().len() as u64;
    let left_map: Vec<u64> = if left_projection_map.is_empty() {
        (0..left_count).collect()
    } else {
        std::mem::take(left_projection_map)
    };
    let right_map: Vec<u64> = if right_projection_map.is_empty() {
        (0..right_count).collect()
    } else {
        std::mem::take(right_projection_map)
    };
    left_projection_map.clear();
    right_projection_map.clear();
    let projection_map: Vec<u64> = match join_type {
        JoinType::Semi | JoinType::Anti => left_map,
        JoinType::Mark => left_map.into_iter().chain(std::iter::once(left_count)).collect(),
        JoinType::RightSemi | JoinType::RightAnti => right_map,
        _ => left_map
            .into_iter()
            .chain(right_map.into_iter().map(|index| left_count + index))
            .collect(),
    };
    let join = take(target);
    *target = LogicalOperator::new(LogicalKind::Filter { projection_map }).with_children(vec![join]);
}

/// A stable, non-volatile ANY join becomes a comparison join when its condition compares
/// the two sides (DuckDB 2.0.1's `LogicalAnyJoin::TrySpecialize`). roastedDuck keeps a
/// comparison join's other predicates as 1.5.6 did ([`crate::create_join`]): above an INNER
/// join as a filter, else the whole condition stays an ANY join.
fn try_specialize_any_join(op: &mut LogicalOperator) -> Result<()> {
    let LogicalKind::AnyJoin {
        condition, join_type, ..
    } = &op.kind
    else {
        return Ok(());
    };
    if condition.is_volatile() {
        return Ok(());
    }
    let join_type = *join_type;
    let left_tables = crate::binder::tableref::table_references(&op.children[0]);
    let right_tables = crate::binder::tableref::table_references(&op.children[1]);
    let mut expressions = vec![(**condition).clone()];
    crate::operator::split_predicates(&mut expressions);
    let mut conditions = Vec::new();
    let mut arbitrary = Vec::new();
    for expression in expressions {
        if let ExpressionKind::Comparison(comparison) = &expression.kind {
            let left_side = JoinSide::current(&comparison.left, &left_tables, &right_tables);
            let right_side = JoinSide::current(&comparison.right, &left_tables, &right_tables);
            if (left_side == JoinSide::Left && right_side == JoinSide::Right)
                || (left_side == JoinSide::Right && right_side == JoinSide::Left)
            {
                let comparison_type = expression.expression_type;
                let ExpressionKind::Comparison(comparison) = expression.kind else {
                    unreachable!("matched above")
                };
                let (mut left, mut right, mut comparison_type) =
                    (comparison.left, comparison.right, comparison_type);
                if left_side == JoinSide::Right {
                    std::mem::swap(&mut left, &mut right);
                    comparison_type = crate::binder::tableref::flip_comparison(comparison_type)?;
                }
                conditions.push(JoinCondition {
                    left,
                    right,
                    comparison: comparison_type,
                });
                continue;
            }
        }
        arbitrary.push(expression);
    }
    if conditions.is_empty() {
        return Ok(());
    }
    let LogicalKind::AnyJoin {
        mark_index,
        left_projection_map,
        right_projection_map,
        ..
    } = &mut op.kind
    else {
        unreachable!("matched above")
    };
    let (mark_index, left_map, right_map) = (
        *mark_index,
        std::mem::take(left_projection_map),
        std::mem::take(right_projection_map),
    );
    let estimated_cardinality = op.estimated_cardinality;
    let right = op
        .children
        .pop()
        .ok_or_else(|| Error::internal("join without inputs"))?;
    let left = op
        .children
        .pop()
        .ok_or_else(|| Error::internal("join without inputs"))?;
    let mut specialized = crate::create_join(
        join_type,
        JoinRefType::Regular,
        left,
        right,
        conditions,
        arbitrary,
    )?;
    {
        // LogicalJoin::MoveJoinState
        let target = if matches!(specialized.kind, LogicalKind::Filter { .. }) {
            &mut specialized.children[0]
        } else {
            &mut specialized
        };
        target.estimated_cardinality = estimated_cardinality;
        match &mut target.kind {
            LogicalKind::ComparisonJoin(join) => {
                join.mark_index = mark_index;
                join.left_projection_map = left_map;
                join.right_projection_map = right_map;
            }
            LogicalKind::AnyJoin {
                mark_index: target_mark,
                left_projection_map,
                right_projection_map,
                ..
            } => {
                *target_mark = mark_index;
                *left_projection_map = left_map;
                *right_projection_map = right_map;
            }
            _ => {}
        }
    }
    *op = specialized;
    Ok(())
}

/// One flattening pass for the correlated columns of one dependent join (DuckDB's
/// `FlattenDependentJoins`).
pub(crate) struct FlattenDependentJoins<'a> {
    binder: &'a Binder,
    /// Every binding known to stand for a correlated column, to its base binding.
    correlated_aliases: HashMap<ColumnBinding, ColumnBinding>,
    replacement_map: HashMap<ColumnBinding, CorrelatedAggregateReplacement>,
    correlated_columns: CorrelatedColumns,
    delim_types: Vec<LogicalType>,
    perform_delim: bool,
    any_join: bool,
    /// Whether this pass runs inside the flattening of an enclosing dependent join (DuckDB
    /// keeps the parent pointer; after construction only its presence matters).
    has_parent: bool,
    /// Subtree access by operator (DuckDB keys its cache by address).
    access_cache: RefCell<HashMap<u64, SubtreeAccess>>,
}

impl<'a> FlattenDependentJoins<'a> {
    fn new(
        binder: &'a Binder,
        correlated: &CorrelatedColumns,
        perform_delim: bool,
        any_join: bool,
        parent: Option<&FlattenDependentJoins<'_>>,
    ) -> Self {
        let mut flatten = Self {
            binder,
            correlated_aliases: HashMap::new(),
            replacement_map: HashMap::new(),
            correlated_columns: correlated.clone(),
            delim_types: Vec::with_capacity(correlated.len()),
            perform_delim,
            any_join,
            has_parent: parent.is_some(),
            access_cache: RefCell::new(HashMap::new()),
        };
        for column in correlated {
            let base = parent
                .and_then(|parent| parent.correlated_base(column.binding))
                .unwrap_or(column.binding);
            flatten.correlated_aliases.insert(column.binding, base);
            flatten.delim_types.push(column.logical_type.clone());
        }
        if let Some(parent) = parent {
            flatten.merge_correlated_aliases(parent);
        }
        flatten
    }

    /// DuckDB's `CreateContiguousState`.
    fn create_contiguous_state(&self, base: ColumnBinding) -> Vec<ColumnBinding> {
        (0..self.correlated_columns.len() as u64)
            .map(|i| ColumnBinding::new(base.table_index, base.column_index + i))
            .collect()
    }

    /// DuckDB's `GetCurrentBindings`.
    fn current_bindings(&self, state: &[ColumnBinding]) -> Result<HashMap<ColumnBinding, ColumnBinding>> {
        if state.len() != self.correlated_columns.len() {
            return Err(Error::internal(
                "correlation state does not match the correlated columns",
            ));
        }
        let mut map = HashMap::with_capacity(state.len());
        for (column, binding) in self.correlated_columns.iter().zip(state) {
            let base = self
                .correlated_base(column.binding)
                .ok_or_else(|| Error::internal("correlated column without a base binding"))?;
            map.insert(base, *binding);
        }
        Ok(map)
    }

    /// DuckDB's `RewriteCorrelatedBindings`.
    fn rewrite_correlated_bindings(
        &mut self,
        op: &mut LogicalOperator,
        state: &[ColumnBinding],
    ) -> Result<()> {
        if !self.correlated_aliases.is_empty() {
            // Only references to correlated columns are rewritten.
            let current = self.current_bindings(state)?;
            rewrite_correlated_expressions(op, &current, &mut self.correlated_aliases)?;
        }
        self.invalidate_access_cache();
        Ok(())
    }

    fn invalidate_access_cache(&self) {
        self.access_cache.borrow_mut().clear();
    }

    /// DuckDB's `GetSubtreeAccess`.
    fn subtree_access(&self, op: &LogicalOperator) -> SubtreeAccess {
        if let Some(access) = self.access_cache.borrow().get(&op.node_id()) {
            return *access;
        }
        let mut result = SubtreeAccess::default();
        match &op.kind {
            LogicalKind::DependentJoin(join) => {
                result.correlated = join
                    .correlated_columns
                    .iter()
                    .any(|column| self.correlated_aliases.contains_key(&column.binding));
            }
            LogicalKind::CteRef {
                cte_index,
                correlated_columns,
                ..
            } if *correlated_columns > 0 => {
                if let Some(cte_columns) = self.binder.recursive_cte(*cte_index) {
                    let start = cte_columns.len().saturating_sub(*correlated_columns as usize);
                    result.correlated = cte_columns
                        .iter()
                        .skip(start)
                        .any(|column| self.correlated_aliases.contains_key(&column.binding));
                }
            }
            _ => {}
        }
        op.for_each_expression(|expression| {
            result.volatile_expression |= expression.is_volatile();
            if !result.correlated {
                result.correlated |= expression.any(&|e| {
                    e.as_column_ref().is_some_and(|column| {
                        column.depth > 0 && self.correlated_aliases.contains_key(&column.binding)
                    })
                });
            }
        });
        roastedduck_common::stack::grow(|| {
            for child in &op.children {
                result.merge(self.subtree_access(child));
            }
        });
        self.access_cache.borrow_mut().insert(op.node_id(), result);
        result
    }

    /// Whether a subtree must be evaluated in this pass's active domain (DuckDB's
    /// `RequiresDomain`).
    fn requires_domain(&self, op: &LogicalOperator) -> bool {
        let access = self.subtree_access(op);
        access.correlated || (!self.perform_delim && access.volatile_expression)
    }

    fn correlated_base(&self, binding: ColumnBinding) -> Option<ColumnBinding> {
        self.correlated_aliases.get(&binding).copied()
    }

    /// DuckDB's `GetCorrelatedIndex`.
    fn correlated_index(&self, binding: ColumnBinding) -> Option<usize> {
        let target = self.correlated_base(binding).unwrap_or(binding);
        self.correlated_columns
            .iter()
            .position(|column| self.correlated_base(column.binding) == Some(target))
    }

    /// DuckDB's `MergeCorrelatedAliases`.
    fn merge_correlated_aliases(&mut self, source: &FlattenDependentJoins<'_>) {
        let mut changed = false;
        for (alias, base) in &source.correlated_aliases {
            if self.correlated_index(*base).is_none() {
                continue;
            }
            if !self.correlated_aliases.contains_key(alias) {
                self.correlated_aliases.insert(*alias, *base);
                changed = true;
            }
        }
        if changed {
            self.invalidate_access_cache();
        }
    }

    /// DuckDB's `AddReplacementAliases`.
    fn add_replacement_aliases(&mut self, replacements: &BindingReplacementGraph) {
        let mut changed = false;
        for replacement in replacements {
            let current = replacements.resolve(replacement.old_binding);
            if let Some(base) = self.correlated_base(current)
                && self.correlated_aliases.get(&replacement.old_binding) != Some(&base)
            {
                self.correlated_aliases.insert(replacement.old_binding, base);
                changed = true;
            }
        }
        if changed {
            self.invalidate_access_cache();
        }
    }

    /// DuckDB's `GetDelimKeyIndex`.
    fn delim_key_index(&self, index: usize) -> usize {
        if self.perform_delim {
            index
        } else {
            usize::try_from(self.correlated_columns.delim_index()).unwrap_or(usize::MAX)
        }
    }

    fn delim_key_count(&self) -> usize {
        if self.perform_delim {
            self.correlated_columns.len()
        } else {
            1
        }
    }

    fn column(&self, index: usize) -> Result<&crate::binder::CorrelatedColumnInfo> {
        self.correlated_columns
            .get(index)
            .ok_or_else(|| Error::internal("correlated column index out of range"))
    }

    /// DuckDB's `PatchAccessingOperators`.
    fn patch_accessing_operators(
        subtree_root: &mut LogicalOperator,
        table_index: u64,
        correlated: &CorrelatedColumns,
    ) {
        if let LogicalKind::CteRef {
            cte_index,
            chunk_types,
            bound_columns,
            correlated_columns,
            ..
        } = &mut subtree_root.kind
            && *cte_index == table_index
            && *correlated_columns == 0
        {
            for column in correlated {
                chunk_types.push(column.logical_type.clone());
                bound_columns.push(column.name.clone());
            }
            *correlated_columns += correlated.len() as u64;
        }
        if matches!(subtree_root.kind, LogicalKind::DependentJoin(_)) {
            let has_cte_ref_child = subtree_root
                .children
                .iter()
                .any(|child| has_cte_accessor(child, table_index));
            if has_cte_ref_child && let LogicalKind::DependentJoin(join) = &mut subtree_root.kind {
                for column in correlated {
                    if !join.correlated_columns.contains(column.binding) {
                        join.correlated_columns.add_column_to_back(column.clone());
                    }
                }
            }
        }
        roastedduck_common::stack::grow(|| {
            for child in &mut subtree_root.children {
                Self::patch_accessing_operators(child, table_index, correlated);
            }
        });
    }

    /// DuckDB's `CreateDelimJoinConditions`.
    fn create_delim_join_conditions(
        conditions: &mut Vec<JoinCondition>,
        correlated: &CorrelatedColumns,
        state: &[ColumnBinding],
        perform_delim: bool,
    ) -> Result<()> {
        if state.len() != correlated.len() {
            return Err(Error::internal(
                "correlation state does not match the delim join's columns",
            ));
        }
        let key_count = if perform_delim { correlated.len() } else { 1 };
        for i in 0..key_count {
            let delim_index = if perform_delim {
                i
            } else {
                usize::try_from(correlated.delim_index()).unwrap_or(usize::MAX)
            };
            let column = correlated
                .get(delim_index)
                .ok_or_else(|| Error::internal("delim index out of range"))?;
            conditions.push(not_distinct(
                Expression::column_ref(
                    column.name.clone(),
                    column.logical_type.clone(),
                    column.binding,
                    0,
                ),
                Expression::column_ref(
                    column.name.clone(),
                    column.logical_type.clone(),
                    state[delim_index],
                    0,
                ),
            ));
        }
        Ok(())
    }

    /// DuckDB's `DecorrelateIndependentSubtree`.
    fn decorrelate_independent_subtree(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
    ) -> Result<UnnestingState> {
        let correlated = CorrelatedColumns::default();
        let mut flatten = FlattenDependentJoins::new(self.binder, &correlated, true, false, None);
        let result = flatten.decorrelate_subtree(plan, propagate_null_values, Vec::new())?;
        self.merge_correlated_aliases(&flatten);
        Ok(result)
    }

    /// DuckDB's `DecorrelateSubtree`.
    fn decorrelate_subtree(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let result = roastedduck_common::stack::grow(|| {
            self.decorrelate_subtree_internal(plan, propagate_null_values, state)
        })?;
        self.invalidate_access_cache();
        Ok(result)
    }

    /// DuckDB's `DecorrelateSubtreeInternal`.
    fn decorrelate_subtree_internal(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let LogicalKind::DependentJoin(op) = &plan.kind else {
            let mut result = UnnestingState::new(state);
            for child_index in 0..plan.children.len() {
                let old_child_bindings = plan.children[child_index].column_bindings();
                let child_state = self.decorrelate_subtree(
                    &mut plan.children[child_index],
                    propagate_null_values,
                    std::mem::take(&mut result.bindings),
                )?;
                ColumnBindingRewrite::apply_to_child(
                    plan,
                    child_index,
                    old_child_bindings,
                    &child_state.replacement_graph,
                    Some(self.binder),
                )?;
                result.bindings = child_state.bindings;
                result.replacement_graph.merge(&child_state.replacement_graph)?;
                self.rewrite_correlated_bindings(plan, &result.bindings.clone())?;
            }
            return Ok(result);
        };
        let mut output = DependentJoinOutput::default();
        let left_output = ColumnBindingLayout::new(plan.children[0].column_bindings());
        let right_output = ColumnBindingLayout::new(plan.children[1].column_bindings());
        match op.join.join_type {
            JoinType::Semi | JoinType::Anti | JoinType::Mark => {
                output.left_payload = left_output.project_bindings(&op.join.left_projection_map)?;
            }
            JoinType::RightSemi | JoinType::RightAnti => {
                output.right_payload = right_output.project_bindings(&op.join.right_projection_map)?;
            }
            _ => {
                output.left_payload = left_output.project_bindings(&op.join.left_projection_map)?;
                output.right_payload = right_output.project_bindings(&op.join.right_projection_map)?;
            }
        }
        let (correlated, perform_delim, any_join, op_propagate_null_values) = (
            op.correlated_columns.clone(),
            op.perform_delim,
            op.any_join,
            op.propagate_null_values,
        );
        remove_dummy_scan_bindings(&plan.children[0], &mut output.left_payload);
        remove_dummy_scan_bindings(&plan.children[1], &mut output.right_payload);
        for binding in &state {
            if let Some(position) = output.left_payload.iter().position(|b| b == binding) {
                output.left_payload.remove(position);
            }
            if let Some(position) = output.right_payload.iter().position(|b| b == binding) {
                output.right_payload.remove(position);
            }
        }
        // Phase 1: prepare the left side in this pass's context.
        let outer_state = self.prepare_dependent_join_left(plan, propagate_null_values, state)?;
        // Phase 2: push the active state through the right side in a child pass.
        let mut child_flatten =
            FlattenDependentJoins::new(self.binder, &correlated, perform_delim, any_join, Some(self));
        child_flatten.add_replacement_aliases(&outer_state.replacement_graph);

        let mut detached_cte = None;
        if let LogicalKind::MaterializedCte { .. } = &plan.children[1].kind
            && !child_flatten.requires_domain(&plan.children[1].children[0])
        {
            let mut cte = take(&mut plan.children[1]);
            plan.children[1] = take(&mut cte.children[1]);
            // The definition is outside this join's domain, but may hold dependent joins.
            let old_definition_bindings = cte.children[0].column_bindings();
            let definition_state = self.decorrelate_independent_subtree(&mut cte.children[0], true)?;
            ColumnBindingRewrite::apply_to_child(
                &mut cte,
                0,
                old_definition_bindings,
                &definition_state.replacement_graph,
                Some(self.binder),
            )?;
            child_flatten.invalidate_access_cache();
            detached_cte = Some(cte);
        }

        let old_right_bindings = plan.children[1].column_bindings();
        let right_state =
            child_flatten.push_down_correlated_node_root(&mut plan.children[1], op_propagate_null_values)?;
        self.merge_correlated_aliases(&child_flatten);
        drop(child_flatten);
        ColumnBindingRewrite::apply_to_child(
            plan,
            1,
            old_right_bindings,
            &right_state.replacement_graph,
            Some(self.binder),
        )?;
        let mut outer_state = outer_state;
        if !self.has_parent && !self.correlated_columns.is_empty() {
            outer_state.bindings.clone_from(&right_state.bindings);
        }
        // Phase 3: finalize this dependent join with the state of its right side.
        let result = self.finalize_dependent_join(plan, outer_state, &right_state, output)?;
        if let Some(mut cte) = detached_cte {
            cte.children[1] = take(plan);
            *plan = cte;
        }
        Ok(result)
    }

    /// DuckDB's `PrepareDependentJoinLeft`.
    fn prepare_dependent_join_left(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let mut result = UnnestingState::new(state);
        if self.has_parent {
            // The left side of a nested dependent join is unnested in this pass.
            let old_left_bindings = plan.children[0].column_bindings();
            if self.requires_domain(plan) {
                if self.subtree_access(&plan.children[0]).correlated {
                    result = self.push_down_correlated_node(
                        &mut plan.children[0],
                        propagate_null_values,
                        std::mem::take(&mut result.bindings),
                    )?;
                } else {
                    result = self
                        .attach_domain_to_independent_subtree(&mut plan.children[0], propagate_null_values)?;
                }
                ColumnBindingRewrite::apply_to_child(
                    plan,
                    0,
                    old_left_bindings,
                    &result.replacement_graph,
                    Some(self.binder),
                )?;
            } else {
                // There might be unrelated correlation below.
                let independent_state = self.decorrelate_independent_subtree(&mut plan.children[0], true)?;
                ColumnBindingRewrite::apply_to_child(
                    plan,
                    0,
                    old_left_bindings,
                    &independent_state.replacement_graph,
                    Some(self.binder),
                )?;
                result
                    .replacement_graph
                    .merge(&independent_state.replacement_graph)?;
            }
            self.rewrite_correlated_bindings(plan, &result.bindings.clone())?;
        } else {
            let old_left_bindings = plan.children[0].column_bindings();
            result =
                self.decorrelate_subtree(&mut plan.children[0], true, std::mem::take(&mut result.bindings))?;
            ColumnBindingRewrite::apply_to_child(
                plan,
                0,
                old_left_bindings,
                &result.replacement_graph,
                Some(self.binder),
            )?;
        }
        let LogicalKind::DependentJoin(op) = &plan.kind else {
            return Err(Error::internal("expected a dependent join"));
        };
        if !op.perform_delim {
            // Without duplicate elimination, a row_number() OVER () on the left side is the
            // key all duplicate elimination happens on.
            let delim_index = usize::try_from(op.correlated_columns.delim_index()).unwrap_or(usize::MAX);
            let window_index = op
                .correlated_columns
                .get(delim_index)
                .ok_or_else(|| Error::internal("missing delim index column"))?
                .binding
                .table_index;
            let left = take(&mut plan.children[0]);
            plan.children[0] = create_row_number_window(window_index, left, Vec::new(), Vec::new());
        }
        Ok(result)
    }

    /// DuckDB's `PushDownChild`.
    fn push_down_child(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
        rewrite_parent: bool,
        child_index: usize,
    ) -> Result<UnnestingState> {
        let old_child_bindings = plan.children[child_index].column_bindings();
        let result =
            self.push_down_correlated_node(&mut plan.children[child_index], propagate_null_values, state)?;
        ColumnBindingRewrite::apply_to_child(
            plan,
            child_index,
            old_child_bindings,
            &result.replacement_graph,
            Some(self.binder),
        )?;
        if matches!(plan.kind, LogicalKind::Filter { .. }) {
            let output = ColumnBindingLayout::new(plan.children[child_index].column_bindings());
            if let LogicalKind::Filter { projection_map } = &mut plan.kind {
                append_state_to_projection_map(projection_map, &output, &result.bindings)?;
            }
        }
        if rewrite_parent {
            self.rewrite_correlated_bindings(plan, &result.bindings)?;
        }
        Ok(result)
    }

    /// DuckDB's `GetCTERefCorrelatedPositions`.
    fn cte_ref_correlated_positions(&self, op: &LogicalOperator) -> Result<Vec<Option<usize>>> {
        let LogicalKind::CteRef {
            cte_index,
            chunk_types,
            correlated_columns,
            ..
        } = &op.kind
        else {
            return Err(Error::internal("expected a CTE reference"));
        };
        let mut positions = vec![None; self.correlated_columns.len()];
        let reference_correlated = *correlated_columns as usize;
        if reference_correlated == 0 {
            return Ok(positions);
        }
        let cte_columns = self.binder.recursive_cte(*cte_index).ok_or_else(|| {
            Error::internal(format!(
                "Correlated CTE reference has no CTE metadata (CTE index: {cte_index}, reference correlated columns: \
                 {reference_correlated}, reference columns: {}, required correlated columns: {})",
                chunk_types.len(),
                self.correlated_columns.len()
            ))
        })?;
        if reference_correlated > cte_columns.len() || reference_correlated > chunk_types.len() {
            return Err(Error::internal(format!(
                "Correlated CTE reference has inconsistent column counts (CTE index: {cte_index}, reference correlated \
                 columns: {reference_correlated}, CTE correlated columns: {}, reference columns: {})",
                cte_columns.len(),
                chunk_types.len()
            )));
        }
        // A nested dependent join can request another order or subset of the CTE's
        // correlated columns: match their original bindings.
        let reference_offset = chunk_types.len() - reference_correlated;
        let cte_start = cte_columns.len() - reference_correlated;
        for i in 0..reference_correlated {
            if let Some(column) = cte_columns.get(cte_start + i)
                && let Some(index) = self.correlated_index(column.binding)
            {
                positions[index] = Some(reference_offset + i);
            }
        }
        Ok(positions)
    }

    /// DuckDB's `AddCorrelatedJoinConditions`.
    fn add_correlated_join_conditions(
        &self,
        join: &mut LogicalOperator,
        left_state: &[ColumnBinding],
        right_state: &[ColumnBinding],
    ) -> Result<()> {
        for (i, column) in self.correlated_columns.iter().enumerate() {
            let left = Expression::column_ref("", column.logical_type.clone(), left_state[i], 0);
            let right = Expression::column_ref("", column.logical_type.clone(), right_state[i], 0);
            match &mut join.kind {
                LogicalKind::ComparisonJoin(join) => join.conditions.push(not_distinct(left, right)),
                LogicalKind::AnyJoin { condition, .. } => {
                    let comparison =
                        Expression::comparison(ExpressionType::CompareNotDistinctFrom, left, right);
                    let previous =
                        std::mem::replace(&mut **condition, Expression::constant(Value::boolean(true)));
                    **condition =
                        Expression::conjunction(ExpressionType::ConjunctionAnd, vec![comparison, previous]);
                }
                _ => return Err(Error::internal("correlated join conditions on a non-join")),
            }
        }
        Ok(())
    }

    /// DuckDB's `CreateDelimCrossProduct`.
    fn create_delim_cross_product(
        &self,
        plan: &mut LogicalOperator,
        delim_scan: LogicalOperator,
        mut state: Vec<ColumnBinding>,
    ) -> Vec<ColumnBinding> {
        let cross_product = LogicalOperator::cross_product(take(plan), delim_scan);
        if !matches!(cross_product.kind, LogicalKind::CrossProduct) {
            let bindings = cross_product.column_bindings();
            state = bindings.into_iter().take(self.correlated_columns.len()).collect();
        }
        *plan = cross_product;
        state
    }

    /// DuckDB's `AttachDelimToIndependentJoinLeft`.
    fn attach_delim_to_independent_join_left(
        &mut self,
        plan: &mut LogicalOperator,
    ) -> Result<UnnestingState> {
        let left_map = child_projection_map(plan, 0)?.clone();
        let original_left_output = ColumnBindingLayout::new(plan.children[0].column_bindings());
        let mut projected_left_bindings = original_left_output.project_bindings(&left_map)?;
        let old_left_bindings = plan.children[0].column_bindings();
        let mut result = self.decorrelate_independent_subtree(&mut plan.children[0], true)?;
        ColumnBindingRewrite::apply_to_child(
            plan,
            0,
            old_left_bindings,
            &result.replacement_graph,
            Some(self.binder),
        )?;
        for binding in &mut projected_left_bindings {
            *binding = result.replacement_graph.resolve(*binding);
        }
        let delim_index = self.binder.generate_table_index();
        let left_state = self.create_contiguous_state(ColumnBinding::new(delim_index, 0));
        let delim_scan = delim_get(delim_index, &self.delim_types);
        let left_state = self.create_delim_cross_product(&mut plan.children[0], delim_scan, left_state);
        let attached_output = ColumnBindingLayout::new(plan.children[0].column_bindings());
        projected_left_bindings.extend(left_state.iter().copied());
        let new_map = if attached_output.has_same_layout(&projected_left_bindings) {
            Vec::new()
        } else {
            attached_output.create_projection_map(&projected_left_bindings)?
        };
        *child_projection_map(plan, 0)? = new_map;
        result.bindings = left_state;
        Ok(result)
    }

    /// DuckDB's `MaterializeCorrelatedAggregateRewrites`.
    fn materialize_correlated_aggregate_rewrites(
        &self,
        plan: &mut LogicalOperator,
        outer_state: &mut UnnestingState,
    ) -> Result<()> {
        let LogicalKind::DependentJoin(op) = &plan.kind else {
            return Err(Error::internal("expected a dependent join"));
        };
        if !op
            .correlated_columns
            .iter()
            .any(|column| self.replacement_map.contains_key(&column.binding))
        {
            return Ok(());
        }
        // A correlation key only gets its empty-group value through the deferred aggregate
        // rewrite, but delim join keys must stay plain columns: materialize the left side
        // in a projection whose expressions receive the rewrite.
        let old_left_bindings = plan.children[0].column_bindings();
        let projection_index = self.binder.generate_table_index();
        let left = take(&mut plan.children[0]);
        plan.children[0] = create_identity_projection(projection_index, left)?;
        let mut replacements = BindingReplacementGraph::default();
        for (i, binding) in old_left_bindings.iter().enumerate() {
            replacements.add(*binding, ColumnBinding::new(projection_index, i as u64))?;
        }
        // The projection keeps the left layout, so the projection maps stay valid; only the
        // join's own bindings move.
        ColumnBindingRewrite::apply_to_operator_bindings(plan, &replacements, Some(self.binder))?;
        for binding in &mut outer_state.bindings {
            *binding = replacements.resolve(*binding);
        }
        outer_state.replacement_graph.merge(&replacements)
    }

    /// DuckDB's `FinalizeDependentJoin`: the dependent join becomes a delim join.
    fn finalize_dependent_join(
        &mut self,
        plan: &mut LogicalOperator,
        mut outer_state: UnnestingState,
        right_state: &UnnestingState,
        output: DependentJoinOutput,
    ) -> Result<UnnestingState> {
        self.materialize_correlated_aggregate_rewrites(plan, &mut outer_state)?;
        self.rewrite_correlated_bindings(plan, &outer_state.bindings.clone())?;
        let LogicalKind::DependentJoin(op) = &plan.kind else {
            return Err(Error::internal("expected a dependent join"));
        };
        let duplicate_eliminated_columns: Vec<Expression> = op
            .correlated_columns
            .iter()
            .map(|column| Expression::column_ref("", column.logical_type.clone(), column.binding, 0))
            .collect();
        outer_state
            .replacement_graph
            .merge(&right_state.replacement_graph)?;
        let DependentJoinOutput {
            mut left_payload,
            mut right_payload,
        } = output;
        for binding in left_payload.iter_mut().chain(right_payload.iter_mut()) {
            *binding = outer_state.replacement_graph.resolve(*binding);
        }
        // Correlated aggregate rewrites reference marker columns that must survive the
        // projection maps below.
        let keep_rewrite_inputs = |payload: &mut Vec<ColumnBinding>| {
            let count = payload.len();
            for i in 0..count {
                let Some(entry) = self.replacement_map.get(&payload[i]).copied() else {
                    continue;
                };
                for extra in [entry.marker, entry.empty_result] {
                    let resolved = outer_state.replacement_graph.resolve(extra);
                    if !payload.contains(&resolved) {
                        payload.push(resolved);
                    }
                }
            }
        };
        keep_rewrite_inputs(&mut left_payload);
        keep_rewrite_inputs(&mut right_payload);
        for binding in &mut outer_state.bindings {
            *binding = outer_state.replacement_graph.resolve(*binding);
        }
        let join_type = op.join.join_type;
        let left_output = ColumnBindingLayout::with_context(
            plan.children[0].column_bindings(),
            "decorrelated dependent join left",
        );
        let right_output = ColumnBindingLayout::with_context(
            plan.children[1].column_bindings(),
            "decorrelated dependent join right",
        );
        let mut left_selected = left_payload;
        let mut right_selected = right_payload;
        for binding in &outer_state.bindings {
            let in_left = left_output.contains(*binding);
            let in_right = right_output.contains(*binding);
            if in_left == in_right {
                return Err(Error::internal(format!(
                    "Dependent-join state binding #[{}.{}] must be owned by exactly one input",
                    binding.table_index, binding.column_index
                )));
            }
            if in_left {
                if matches!(join_type, JoinType::RightSemi | JoinType::RightAnti) {
                    return Err(Error::internal(
                        "Dependent-join state is not emitted by the right-only join output",
                    ));
                }
                if !left_selected.contains(binding) {
                    left_selected.push(*binding);
                }
            } else {
                if matches!(join_type, JoinType::Semi | JoinType::Anti | JoinType::Mark) {
                    return Err(Error::internal(
                        "Dependent-join state is not emitted by the left-only join output",
                    ));
                }
                if !right_selected.contains(binding) {
                    right_selected.push(*binding);
                }
            }
        }
        let left_map = if left_selected.is_empty() {
            None
        } else if left_output.has_same_bindings(&left_selected) {
            // The complete child output keeps its physical order.
            Some(Vec::new())
        } else {
            Some(left_output.create_projection_map(&left_selected)?)
        };
        let right_map = if right_selected.is_empty() {
            None
        } else if right_output.has_same_bindings(&right_selected) {
            Some(Vec::new())
        } else {
            Some(right_output.create_projection_map(&right_selected)?)
        };

        let LogicalKind::DependentJoin(op) = &mut plan.kind else {
            return Err(Error::internal("expected a dependent join"));
        };
        if let Some(map) = left_map {
            op.join.left_projection_map = map;
        }
        if let Some(map) = right_map {
            op.join.right_projection_map = map;
        }
        let mut conditions = Vec::new();
        Self::create_delim_join_conditions(
            &mut conditions,
            &op.correlated_columns,
            &right_state.bindings,
            op.perform_delim,
        )?;
        let mark_types: Vec<LogicalType> = conditions
            .iter()
            .map(|condition| condition.left.return_type.clone())
            .collect();
        let any_join = op.any_join;
        let condition = op.condition.take();
        let mut arbitrary = Vec::new();
        if let Some(condition) = condition {
            if any_join {
                let comparison_type = condition.expression_type;
                let ExpressionKind::Comparison(comparison) = condition.kind else {
                    return Err(Error::internal(
                        "the condition of an ANY dependent join must be a comparison",
                    ));
                };
                conditions.push(JoinCondition {
                    left: comparison.left,
                    right: comparison.right,
                    comparison: comparison_type,
                });
            } else {
                let context = self.binder.context.clone();
                let [left, right] = plan.children.as_mut_slice() else {
                    return Err(Error::internal("dependent join without two inputs"));
                };
                extract_join_conditions_from(
                    &context,
                    join_type,
                    JoinRefType::Regular,
                    left,
                    right,
                    condition,
                    &mut conditions,
                    &mut arbitrary,
                )?;
            }
        }
        let LogicalKind::DependentJoin(op) = &mut plan.kind else {
            return Err(Error::internal("expected a dependent join"));
        };
        let mut finalized = LogicalComparisonJoin::new(join_type, LogicalOperatorType::LogicalDelimJoin);
        finalized.conditions = conditions;
        finalized.mark_types = mark_types;
        finalized.duplicate_eliminated_columns = duplicate_eliminated_columns;
        // LogicalJoin::MoveJoinState
        finalized.mark_index = op.join.mark_index;
        finalized.left_projection_map = std::mem::take(&mut op.join.left_projection_map);
        finalized.right_projection_map = std::mem::take(&mut op.join.right_projection_map);
        plan.kind = LogicalKind::ComparisonJoin(Box::new(finalized));
        if !arbitrary.is_empty() {
            // DuckDB 2.0.1 keeps these as non-comparison conditions of the delim join, which
            // its hash join evaluates as a residual predicate; roastedDuck's hash join has
            // none, so an INNER join filters above, as 1.5.6 did.
            if join_type != JoinType::Inner {
                return Err(Error::not_implemented(
                    "Join condition for non-inner LATERAL JOIN must be a comparison between the left and right side",
                ));
            }
            let join = take(plan);
            *plan = LogicalOperator::new(LogicalKind::Filter {
                projection_map: Vec::new(),
            })
            .with_expressions(arbitrary)
            .with_children(vec![join]);
        }
        Ok(outer_state)
    }

    /// DuckDB's `PushDownSingleCorrelatedChild`.
    fn push_down_single_correlated_child(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
        correlated_left: bool,
    ) -> Result<UnnestingState> {
        let (correlated_index, independent_index) = if correlated_left { (0, 1) } else { (1, 0) };
        let old_correlated_bindings = plan.children[correlated_index].column_bindings();
        let mut result = self.push_down_correlated_node(
            &mut plan.children[correlated_index],
            propagate_null_values,
            state,
        )?;
        ColumnBindingRewrite::apply_to_child(
            plan,
            correlated_index,
            old_correlated_bindings,
            &result.replacement_graph,
            Some(self.binder),
        )?;
        self.rewrite_correlated_bindings(plan, &result.bindings)?;
        if is_join_with_projection_map(plan) {
            let output = ColumnBindingLayout::new(plan.children[correlated_index].column_bindings());
            append_state_to_projection_map(
                child_projection_map(plan, correlated_index)?,
                &output,
                &result.bindings,
            )?;
        }
        let old_independent_bindings = plan.children[independent_index].column_bindings();
        let independent_state =
            self.decorrelate_independent_subtree(&mut plan.children[independent_index], true)?;
        ColumnBindingRewrite::apply_to_child(
            plan,
            independent_index,
            old_independent_bindings,
            &independent_state.replacement_graph,
            Some(self.binder),
        )?;
        result
            .replacement_graph
            .merge(&independent_state.replacement_graph)?;
        Ok(result)
    }

    /// The entry point of a pass (DuckDB's two-argument `PushDownCorrelatedNode`): pushes
    /// the state into `plan` and applies the deferred aggregate rewrites.
    fn push_down_correlated_node_root(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
    ) -> Result<UnnestingState> {
        let state = self.push_down_correlated_node(plan, propagate_null_values, Vec::new())?;
        if !self.replacement_map.is_empty() {
            rewrite_correlated_aggregates(plan, &self.replacement_map);
        }
        Ok(state)
    }

    /// DuckDB's `AppendCorrelatedColumns`.
    fn append_correlated_columns(
        &self,
        expressions: &mut Vec<Expression>,
        state: &[ColumnBinding],
        include_names: bool,
    ) {
        for (column, binding) in self.correlated_columns.iter().zip(state) {
            let name = if include_names {
                column.name.clone()
            } else {
                roastedduck_common::ByteString::new()
            };
            expressions.push(Expression::column_ref(
                name,
                column.logical_type.clone(),
                *binding,
                0,
            ));
        }
    }

    /// DuckDB's `AddDelimColumnsToGroup`.
    fn add_delim_columns_to_group(
        &self,
        aggregate: &mut LogicalAggregate,
        state: &[ColumnBinding],
    ) -> Result<()> {
        for i in 0..self.delim_key_count() {
            let key = self.delim_key_index(i);
            let column = self.column(key)?;
            let group =
                Expression::column_ref(column.name.clone(), column.logical_type.clone(), state[key], 0);
            let new_group_index = aggregate.groups.len() as u64;
            aggregate.groups.push(group);
            for set in &mut aggregate.grouping_sets {
                set.insert(new_group_index);
            }
        }
        Ok(())
    }

    /// DuckDB's `AddCorrelatedFirstAggregates`.
    fn add_correlated_first_aggregates(
        &self,
        expressions: &mut Vec<Expression>,
        state: &[ColumnBinding],
    ) -> Result<()> {
        for (column, binding) in self.correlated_columns.iter().zip(state) {
            let reference =
                Expression::column_ref(column.name.clone(), column.logical_type.clone(), *binding, 0);
            expressions.push(builtin_aggregate(&self.binder.context, "first", vec![reference])?);
        }
        Ok(())
    }

    /// DuckDB's `PushDownProjection`.
    fn push_down_projection(
        &mut self,
        plan: &mut LogicalOperator,
        mut propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        if propagate_null_values {
            let child_bindings: HashSet<ColumnBinding> =
                plan.children[0].column_bindings().into_iter().collect();
            let column_becomes_null = |column: &BoundColumnRefExpression| {
                column.depth == 0 && child_bindings.contains(&column.binding)
            };
            for expression in &plan.expressions {
                if expression.is_volatile()
                    || !expression_becomes_null(expression, &column_becomes_null)
                    || expression_can_throw_on_null_input(self.binder, expression, &column_becomes_null)
                {
                    propagate_null_values = false;
                    break;
                }
            }
        }
        propagate_null_values &= !matches!(plan.children[0].kind, LogicalKind::DependentJoin(_));
        let mut result = self.push_down_child(plan, propagate_null_values, state, true, 0)?;
        let mut expressions = std::mem::take(&mut plan.expressions);
        self.append_correlated_columns(&mut expressions, &result.bindings, true);
        plan.expressions = expressions;
        let LogicalKind::Projection { table_index } = &plan.kind else {
            return Err(Error::internal("expected a projection"));
        };
        let offset = (plan.expressions.len() - self.correlated_columns.len()) as u64;
        result.bindings = self.create_contiguous_state(ColumnBinding::new(*table_index, offset));
        Ok(result)
    }

    /// DuckDB's `PushDownAggregate`.
    #[allow(clippy::too_many_lines)]
    fn push_down_aggregate(
        &mut self,
        plan: &mut LogicalOperator,
        mut propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        for expression in &plan.expressions {
            propagate_null_values &= !expression.is_volatile() && expression.propagates_null_values();
        }
        // The aggregate observes child row presence through its groups, grouping sets and
        // GROUPING().
        let mut result = self.push_down_child(plan, false, state, true, 0)?;
        let new_group_count = self.delim_key_count();
        let LogicalOperator {
            kind,
            expressions,
            children,
            ..
        } = plan;
        let LogicalKind::Aggregate(aggregate) = kind else {
            return Err(Error::internal("expected an aggregate"));
        };
        self.add_delim_columns_to_group(aggregate, &result.bindings)?;
        let (delim_table_index, delim_column_offset) = if self.perform_delim {
            (
                aggregate.group_index,
                (aggregate.groups.len() - self.correlated_columns.len()) as u64,
            )
        } else {
            let offset = expressions.len() as u64;
            self.add_correlated_first_aggregates(expressions, &result.bindings)?;
            (aggregate.aggregate_index, offset)
        };
        // Grouping sets that hold only the delim columns were empty: each emits a row per
        // delim key.
        let empty_set_count = if aggregate.grouping_sets.is_empty() {
            usize::from(aggregate.groups.len() == new_group_count)
        } else {
            aggregate
                .grouping_sets
                .iter()
                .filter(|set| set.len() == new_group_count)
                .count()
        };
        if empty_set_count == 0 {
            result.bindings =
                self.create_contiguous_state(ColumnBinding::new(delim_table_index, delim_column_offset));
            return Ok(result);
        }
        // Dropping missing keys is only equivalent when the single recovered row would be
        // all-NULL: repeated empty sets need one row per set and GROUPING() outputs are
        // non-NULL constants.
        let drop_missing_keys = !self.any_join
            && propagate_null_values
            && empty_set_count == 1
            && aggregate.grouping_functions.is_empty();
        let join_type = if drop_missing_keys {
            JoinType::Inner
        } else {
            JoinType::Left
        };
        let left_index = self.binder.generate_table_index();
        let mut conditions = Vec::with_capacity(new_group_count);
        for i in 0..new_group_count {
            let column = self.column(self.delim_key_index(i))?;
            conditions.push(not_distinct(
                Expression::column_ref(
                    column.name.clone(),
                    column.logical_type.clone(),
                    ColumnBinding::new(left_index, i as u64),
                    0,
                ),
                Expression::column_ref(
                    "",
                    column.logical_type.clone(),
                    ColumnBinding::new(delim_table_index, delim_column_offset + i as u64),
                    0,
                ),
            ));
        }
        let mut special_handling_bindings = Vec::new();
        let mut empty_aggregates = Vec::new();
        let mut special_handling_types = Vec::new();
        for (i, expression) in expressions.iter().enumerate() {
            let ExpressionKind::Aggregate(bound) = &expression.kind else {
                return Err(Error::internal(
                    "aggregate operator with a non-aggregate expression",
                ));
            };
            if bound.function.null_handling == roastedduck_function::NullHandling::Special {
                special_handling_bindings.push(ColumnBinding::new(aggregate.aggregate_index, i as u64));
                special_handling_types.push(expression.return_type.clone());
                empty_aggregates.push(expression.copy());
            }
        }
        // Recovered rows belong to an empty grouping set: they take the empty-input
        // aggregate values and GROUPING() masks, one recovered row per empty set.
        let grouping_count = aggregate.grouping_functions.len();
        let needs_empty_results = !empty_aggregates.is_empty() || grouping_count > 0;
        let needs_multiplier = empty_set_count > 1;
        let mut marker_binding = ColumnBinding::new(0, 0);
        if needs_empty_results || needs_multiplier {
            // A recovered row has a NULL marker: count(*) is non-NULL for every group.
            let marker_index = expressions.len() as u64;
            expressions.push(builtin_aggregate(&self.binder.context, "count_star", Vec::new())?);
            marker_binding = ColumnBinding::new(aggregate.aggregate_index, marker_index);
        }
        let groupings_index = aggregate.groupings_index;
        let grouping_functions = aggregate.grouping_functions.clone();
        let mut empty_results = None;
        if needs_empty_results {
            let special_count = empty_aggregates.len();
            let mut empty_aggregate_index = 0;
            let empty_child = if empty_aggregates.is_empty() {
                LogicalOperator::new(LogicalKind::DummyScan {
                    table_index: self.binder.generate_table_index(),
                })
            } else {
                children[0].resolve_operator_types()?;
                let child_bindings = children[0].column_bindings();
                let empty_input_bindings =
                    generate_column_bindings(self.binder.generate_table_index(), child_bindings.len());
                let empty_input = LogicalOperator::new(LogicalKind::EmptyResult {
                    return_types: children[0].types.clone(),
                    bindings: empty_input_bindings.clone(),
                });
                empty_aggregate_index = self.binder.generate_table_index();
                let mut empty_aggregate =
                    LogicalOperator::new(LogicalKind::Aggregate(Box::new(LogicalAggregate {
                        group_index: self.binder.generate_table_index(),
                        aggregate_index: empty_aggregate_index,
                        groupings_index: u64::MAX,
                        ..LogicalAggregate::default()
                    })))
                    .with_expressions(std::mem::take(&mut empty_aggregates));
                let mut replacer = ColumnBindingReplacer::default();
                replacer.add_replacements(&child_bindings, &empty_input_bindings)?;
                replacer.visit_operator_bindings(&mut empty_aggregate, None);
                empty_aggregate.children.push(empty_input);
                empty_aggregate
            };
            let mut empty_result_bindings = Vec::new();
            if grouping_count == 0 {
                for i in 0..special_count {
                    empty_result_bindings.push(ColumnBinding::new(empty_aggregate_index, i as u64));
                }
                empty_results = Some(empty_child);
            } else {
                // The empty-input aggregate values plus the GROUPING() masks of an empty set.
                let mut empty_expressions = Vec::new();
                for (i, ty) in special_handling_types.iter().enumerate() {
                    empty_expressions.push(Expression::column_ref(
                        "",
                        ty.clone(),
                        ColumnBinding::new(empty_aggregate_index, i as u64),
                        0,
                    ));
                }
                for grouping_function in &grouping_functions {
                    // No column of an empty grouping set is grouped.
                    let size = grouping_function.len();
                    let grouping_value: i64 = (0..size).map(|i| 1_i64 << (size - (i + 1))).sum();
                    empty_expressions.push(Expression::constant(Value::bigint(grouping_value)));
                }
                let projection_index = self.binder.generate_table_index();
                empty_results = Some(LogicalOperator::projection(
                    projection_index,
                    empty_expressions,
                    empty_child,
                ));
                for i in 0..special_count + grouping_count {
                    empty_result_bindings.push(ColumnBinding::new(projection_index, i as u64));
                }
            }
            for i in 0..special_count {
                self.replacement_map.insert(
                    special_handling_bindings[i],
                    CorrelatedAggregateReplacement {
                        marker: marker_binding,
                        empty_result: empty_result_bindings[i],
                    },
                );
            }
            for i in 0..grouping_count {
                self.replacement_map.insert(
                    ColumnBinding::new(groupings_index, i as u64),
                    CorrelatedAggregateReplacement {
                        marker: marker_binding,
                        empty_result: empty_result_bindings[special_count + i],
                    },
                );
            }
        }
        let aggregate_plan = take(plan);
        *plan = comparison_join(
            join_type,
            conditions,
            vec![delim_get(left_index, &self.delim_types), aggregate_plan],
        );
        if let Some(empty_results) = empty_results {
            // The right side always produces one row: a cross product, kept a LEFT join so
            // that it is not reordered (projection maps depend on the output order).
            let join = take(plan);
            *plan = comparison_join(JoinType::Left, Vec::new(), vec![join, empty_results]);
        }
        if needs_multiplier {
            // Recovered rows repeat once per empty grouping set: the all-NULL rows match
            // every multiplier row, aggregate rows match none.
            let multiplier_index = self.binder.generate_table_index();
            let rows = (0..empty_set_count)
                .map(|_| vec![Expression::constant(Value::null(LogicalType::BIGINT))])
                .collect();
            let multiplier = LogicalOperator::new(LogicalKind::ExpressionGet {
                table_index: multiplier_index,
                expr_types: vec![LogicalType::BIGINT],
                expressions: rows,
            })
            .with_children(vec![LogicalOperator::new(LogicalKind::DummyScan {
                table_index: self.binder.generate_table_index(),
            })]);
            let condition = not_distinct(
                Expression::column_ref("", LogicalType::BIGINT, marker_binding, 0),
                Expression::column_ref(
                    "",
                    LogicalType::BIGINT,
                    ColumnBinding::new(multiplier_index, 0),
                    0,
                ),
            );
            let join = take(plan);
            *plan = comparison_join(JoinType::Left, vec![condition], vec![join, multiplier]);
        }
        result.bindings = self.create_contiguous_state(ColumnBinding::new(left_index, 0));
        Ok(result)
    }

    /// DuckDB's `PushDownCrossProduct`.
    fn push_down_cross_product(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        if !self.requires_domain(&plan.children[1]) {
            return self.push_down_single_correlated_child(plan, propagate_null_values, state, true);
        }
        if !self.requires_domain(&plan.children[0]) {
            return self.push_down_single_correlated_child(plan, propagate_null_values, state, false);
        }
        let right_state =
            self.push_down_correlated_node(&mut plan.children[1], propagate_null_values, state)?;
        let mut left_state = self.push_down_correlated_node(
            &mut plan.children[0],
            propagate_null_values,
            right_state.bindings.clone(),
        )?;
        let children = std::mem::take(&mut plan.children);
        let mut join = comparison_join(JoinType::Inner, Vec::new(), children);
        self.add_correlated_join_conditions(&mut join, &left_state.bindings, &right_state.bindings)?;
        left_state
            .replacement_graph
            .merge(&right_state.replacement_graph)?;
        *plan = join;
        Ok(left_state)
    }

    /// DuckDB's `PushDownFullOuterJoin`.
    fn push_down_full_outer_join(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let left_map = child_projection_map(plan, 0)?.clone();
        let right_map = child_projection_map(plan, 1)?.clone();
        let mut left_payload =
            ColumnBindingLayout::new(plan.children[0].column_bindings()).project_bindings(&left_map)?;
        let mut right_payload =
            ColumnBindingLayout::new(plan.children[1].column_bindings()).project_bindings(&right_map)?;
        let mut left_state = self.push_down_child(plan, propagate_null_values, state, false, 0)?;
        let right_state =
            self.push_down_child(plan, propagate_null_values, left_state.bindings.clone(), false, 1)?;
        self.add_correlated_join_conditions(plan, &left_state.bindings, &right_state.bindings)?;
        self.rewrite_correlated_bindings(plan, &right_state.bindings)?;
        for binding in &mut left_payload {
            *binding = left_state.replacement_graph.resolve(*binding);
        }
        for binding in &mut right_payload {
            *binding = right_state.replacement_graph.resolve(*binding);
        }
        let left_output = ColumnBindingLayout::new(plan.children[0].column_bindings());
        let right_output = ColumnBindingLayout::new(plan.children[1].column_bindings());
        let mut new_left_map = left_output.create_projection_map(&left_payload)?;
        let mut new_right_map = right_output.create_projection_map(&right_payload)?;
        append_state_to_projection_map(&mut new_left_map, &left_output, &left_state.bindings)?;
        append_state_to_projection_map(&mut new_right_map, &right_output, &right_state.bindings)?;
        *child_projection_map(plan, 0)? = new_left_map;
        *child_projection_map(plan, 1)? = new_right_map;
        plan.resolve_operator_types()?;
        let join_bindings = plan.column_bindings();
        let join_types = plan.types.clone();
        let join_output = ColumnBindingLayout::new(join_bindings);
        let mut payload_bindings = left_payload;
        payload_bindings.extend(right_payload);
        let mut expressions = Vec::with_capacity(payload_bindings.len() + self.correlated_columns.len());
        for binding in &payload_bindings {
            let position = join_output.position(*binding)?;
            expressions.push(Expression::column_ref(
                "",
                join_types[position].clone(),
                *binding,
                0,
            ));
        }
        for (i, column) in self.correlated_columns.iter().enumerate() {
            expressions.push(Expression::operator(
                ExpressionType::OperatorCoalesce,
                column.logical_type.clone(),
                vec![
                    Expression::column_ref("", column.logical_type.clone(), left_state.bindings[i], 0),
                    Expression::column_ref("", column.logical_type.clone(), right_state.bindings[i], 0),
                ],
            ));
        }
        let projection_index = self.binder.generate_table_index();
        let projection = LogicalOperator::projection(projection_index, expressions, take(plan));
        let projection_bindings = projection.column_bindings();
        left_state
            .replacement_graph
            .merge(&right_state.replacement_graph)?;
        for (i, binding) in payload_bindings.iter().enumerate() {
            left_state
                .replacement_graph
                .add(*binding, projection_bindings[i])?;
        }
        *plan = projection;
        left_state.bindings = self.create_contiguous_state(ColumnBinding::new(
            projection_index,
            payload_bindings.len() as u64,
        ));
        Ok(left_state)
    }

    /// DuckDB's `PushDownJoin`.
    #[allow(clippy::too_many_lines)]
    fn push_down_join(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let join_type = join_type_of(plan)?;
        let left_requires_domain = self.requires_domain(&plan.children[0]);
        let right_requires_domain = self.requires_domain(&plan.children[1]);
        // An ASOF join picks at most one match per left row from its whole right input: if
        // the right input varies per domain, the left input must carry the domain too.
        let selects_over_right = plan.operator_type() == LogicalOperatorType::LogicalAsofJoin;
        let can_push_left_only =
            !right_requires_domain && matches!(join_type, JoinType::Inner | JoinType::Left);
        let can_push_right_only = !left_requires_domain
            && !selects_over_right
            && matches!(join_type, JoinType::Inner | JoinType::Right);
        if can_push_left_only {
            return self.push_down_single_correlated_child(plan, propagate_null_values, state, true);
        }
        if can_push_right_only {
            return self.push_down_single_correlated_child(plan, propagate_null_values, state, false);
        }
        if matches!(join_type, JoinType::Semi | JoinType::Anti) {
            if !left_requires_domain && !right_requires_domain {
                // The correlation is only in the predicate: attach the active delim state to
                // the output side and decorrelate the other side independently.
                let old_right_bindings = plan.children[1].column_bindings();
                let right_state = self.decorrelate_independent_subtree(&mut plan.children[1], true)?;
                ColumnBindingRewrite::apply_to_child(
                    plan,
                    1,
                    old_right_bindings,
                    &right_state.replacement_graph,
                    Some(self.binder),
                )?;
                let mut left_state = self.attach_delim_to_independent_join_left(plan)?;
                self.rewrite_correlated_bindings(plan, &left_state.bindings)?;
                left_state
                    .replacement_graph
                    .merge(&right_state.replacement_graph)?;
                return Ok(left_state);
            }
            if left_requires_domain && !right_requires_domain {
                return self.push_down_single_correlated_child(plan, propagate_null_values, state, true);
            }
            if !left_requires_domain && right_requires_domain {
                // The output side is independent: pair it with the active delim state before
                // the SEMI/ANTI predicate.
                let mut right_state = self.push_down_child(plan, propagate_null_values, state, false, 1)?;
                let left_state = self.attach_delim_to_independent_join_left(plan)?;
                self.add_correlated_join_conditions(plan, &left_state.bindings, &right_state.bindings)?;
                self.rewrite_correlated_bindings(plan, &left_state.bindings)?;
                right_state
                    .replacement_graph
                    .merge(&left_state.replacement_graph)?;
                right_state.bindings = left_state.bindings;
                return Ok(right_state);
            }
            // Both sides: decorrelate both and join on the state columns, returning the
            // state of the output side.
            let right_state = self.push_down_child(plan, propagate_null_values, state, false, 1)?;
            let mut left_state = self.push_down_child(
                plan,
                propagate_null_values,
                right_state.bindings.clone(),
                false,
                0,
            )?;
            let output = ColumnBindingLayout::new(plan.children[0].column_bindings());
            append_state_to_projection_map(child_projection_map(plan, 0)?, &output, &left_state.bindings)?;
            self.add_correlated_join_conditions(plan, &left_state.bindings, &right_state.bindings)?;
            self.rewrite_correlated_bindings(plan, &left_state.bindings)?;
            left_state
                .replacement_graph
                .merge(&right_state.replacement_graph)?;
            return Ok(left_state);
        }
        if join_type == JoinType::Mark {
            if right_requires_domain {
                let right_state = self.push_down_child(plan, propagate_null_values, state, false, 1)?;
                let mut left_state = self.push_down_child(
                    plan,
                    propagate_null_values,
                    right_state.bindings.clone(),
                    false,
                    0,
                )?;
                let output = ColumnBindingLayout::new(plan.children[0].column_bindings());
                append_state_to_projection_map(
                    child_projection_map(plan, 0)?,
                    &output,
                    &left_state.bindings,
                )?;
                let LogicalKind::ComparisonJoin(join) = &mut plan.kind else {
                    return Err(Error::internal(
                        "a correlated MARK join must be a comparison join",
                    ));
                };
                let conditions = std::mem::take(&mut join.conditions);
                self.add_correlated_join_conditions(plan, &left_state.bindings, &right_state.bindings)?;
                let LogicalKind::ComparisonJoin(join) = &mut plan.kind else {
                    unreachable!("checked above")
                };
                // The correlation keys come before the IN predicate for per-group NULL and
                // empty-set handling.
                let mut mark_types = self.delim_types.clone();
                mark_types.append(&mut join.mark_types);
                join.mark_types = mark_types;
                join.conditions.extend(conditions);
                self.rewrite_correlated_bindings(plan, &left_state.bindings)?;
                left_state
                    .replacement_graph
                    .merge(&right_state.replacement_graph)?;
                return Ok(left_state);
            }
            let mut left_state = self.push_down_child(plan, propagate_null_values, state, false, 0)?;
            let output = ColumnBindingLayout::new(plan.children[0].column_bindings());
            append_state_to_projection_map(child_projection_map(plan, 0)?, &output, &left_state.bindings)?;
            let old_right_bindings = plan.children[1].column_bindings();
            let independent_state = self.decorrelate_independent_subtree(&mut plan.children[1], true)?;
            ColumnBindingRewrite::apply_to_child(
                plan,
                1,
                old_right_bindings,
                &independent_state.replacement_graph,
                Some(self.binder),
            )?;
            left_state
                .replacement_graph
                .merge(&independent_state.replacement_graph)?;
            self.rewrite_correlated_bindings(plan, &left_state.bindings)?;
            return Ok(left_state);
        }
        if join_type == JoinType::Outer {
            return self.push_down_full_outer_join(plan, propagate_null_values, state);
        }
        if !matches!(join_type, JoinType::Inner | JoinType::Left | JoinType::Right) {
            return Err(Error::not_implemented(
                "Unsupported join type for flattening correlated subquery",
            ));
        }
        let mut left_state = self.push_down_child(plan, propagate_null_values, state, false, 0)?;
        let right_state =
            self.push_down_child(plan, propagate_null_values, left_state.bindings.clone(), false, 1)?;
        self.add_correlated_join_conditions(plan, &left_state.bindings, &right_state.bindings)?;
        self.rewrite_correlated_bindings(plan, &right_state.bindings)?;
        left_state
            .replacement_graph
            .merge(&right_state.replacement_graph)?;
        if join_type == JoinType::Left {
            let output = ColumnBindingLayout::new(plan.children[0].column_bindings());
            append_state_to_projection_map(child_projection_map(plan, 0)?, &output, &left_state.bindings)?;
            return Ok(left_state);
        }
        let output = ColumnBindingLayout::new(plan.children[1].column_bindings());
        append_state_to_projection_map(child_projection_map(plan, 1)?, &output, &right_state.bindings)?;
        left_state.bindings = right_state.bindings;
        Ok(left_state)
    }

    /// DuckDB's `PushDownLimit`.
    fn push_down_limit(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let LogicalKind::Limit { limit, offset } = &plan.kind else {
            return Err(Error::internal("expected a limit"));
        };
        match limit {
            BoundLimitNode::ConstantPercentage(_) | BoundLimitNode::ExpressionPercentage(_) => {
                return Err(Error::parser(
                    "Limit percent operator not supported in correlated subquery",
                ));
            }
            BoundLimitNode::ExpressionValue(_) => {
                return Err(Error::parser(
                    "Non-constant limit not supported in correlated subquery",
                ));
            }
            _ => {}
        }
        match offset {
            BoundLimitNode::ExpressionValue(_) => {
                return Err(Error::parser(
                    "Non-constant offset not supported in correlated subquery",
                ));
            }
            BoundLimitNode::ConstantPercentage(_) | BoundLimitNode::ExpressionPercentage(_) => {
                return Err(Error::internal("Percentage offset in FlattenDependentJoin"));
            }
            _ => {}
        }
        let (limit, offset) = (limit.clone(), offset.clone());
        // An ORDER BY below the LIMIT becomes the window's order; it leaves the tree.
        let mut order_by = None;
        if let LogicalKind::Order { .. } = &plan.children[0].kind {
            let mut order = take(&mut plan.children[0]);
            plan.children[0] = take(&mut order.children[0]);
            order_by = Some(order);
        }
        let result = self.push_down_correlated_node(&mut plan.children[0], propagate_null_values, state)?;
        if let Some(order) = &mut order_by {
            ColumnBindingRewrite::apply_to_operator_bindings(
                order,
                &result.replacement_graph,
                Some(self.binder),
            )?;
        }
        let child = take(&mut plan.children[0]);
        let child_column_count = child.column_bindings().len();
        let window_index = self.binder.generate_table_index();
        let mut partitions = Vec::new();
        for i in 0..self.delim_key_count() {
            let key = self.delim_key_index(i);
            let column = self.column(key)?;
            partitions.push(Expression::column_ref(
                column.name.clone(),
                column.logical_type.clone(),
                result.bindings[key],
                0,
            ));
        }
        let orders = match order_by.map(|order| order.kind) {
            Some(LogicalKind::Order { orders, .. }) => orders,
            _ => Vec::new(),
        };
        let window = create_row_number_window(window_index, child, partitions, orders);
        let row_number_ref = Expression::column_ref(
            "limit_rownum",
            LogicalType::BIGINT,
            ColumnBinding::new(window_index, 0),
            0,
        );
        let mut condition = None;
        if let BoundLimitNode::ConstantValue(limit_value) = limit {
            let mut limit_value = limit_value;
            if let BoundLimitNode::ConstantValue(offset_value) = offset {
                limit_value = limit_value.saturating_add(offset_value);
            }
            limit_value = limit_value.min(i64::MAX as u64);
            condition = Some(Expression::comparison(
                ExpressionType::CompareLessthanorequalto,
                row_number_ref.clone(),
                Expression::constant(Value::bigint(limit_value as i64)),
            ));
        }
        if let BoundLimitNode::ConstantValue(offset_value) = offset {
            let lower = Expression::comparison(
                ExpressionType::CompareGreaterthan,
                row_number_ref.clone(),
                Expression::constant(Value::bigint(offset_value as i64)),
            );
            condition = Some(match condition {
                Some(upper) => Expression::conjunction(ExpressionType::ConjunctionAnd, vec![lower, upper]),
                None => lower,
            });
        }
        let condition = condition.ok_or_else(|| Error::internal("correlated LIMIT without bounds"))?;
        *plan = LogicalOperator::new(LogicalKind::Filter {
            projection_map: (0..child_column_count as u64).collect(),
        })
        .with_expressions(vec![condition])
        .with_children(vec![window]);
        Ok(result)
    }

    /// DuckDB's `PushDownWindow`.
    fn push_down_window(
        &mut self,
        plan: &mut LogicalOperator,
        _propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        // Window functions such as row_number() observe child row presence.
        let result = self.push_down_child(plan, false, state, true, 0)?;
        for expression in &mut plan.expressions {
            let ExpressionKind::Window(window) = &mut expression.kind else {
                return Err(Error::internal("window operator with a non-window expression"));
            };
            self.append_correlated_columns(&mut window.partitions, &result.bindings, false);
        }
        Ok(result)
    }

    /// DuckDB's `PushDownSetOperation`.
    fn push_down_set_operation(
        &mut self,
        plan: &mut LogicalOperator,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let mut result = UnnestingState::new(state);
        for child_index in 0..plan.children.len() {
            // A dropped all-NULL branch row changes the cardinality beside the other branches.
            let child_state = self.push_down_correlated_node(
                &mut plan.children[child_index],
                false,
                std::mem::take(&mut result.bindings),
            )?;
            result.bindings = child_state.bindings;
            result.replacement_graph.merge(&child_state.replacement_graph)?;
        }
        for child in &mut plan.children {
            if matches!(child.kind, LogicalKind::CrossProduct) {
                let input = take(child);
                *child = create_identity_projection(self.binder.generate_table_index(), input)?;
            }
        }
        let LogicalKind::SetOperation {
            table_index,
            column_count,
            ..
        } = &mut plan.kind
        else {
            return Err(Error::internal("expected a set operation"));
        };
        result.bindings = self.create_contiguous_state(ColumnBinding::new(*table_index, *column_count));
        *column_count += self.correlated_columns.len() as u64;
        Ok(result)
    }

    /// DuckDB's `PushDownDistinct`.
    fn push_down_distinct(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let result = self.push_down_child(plan, propagate_null_values, state, false, 0)?;
        let LogicalKind::Distinct { distinct_targets, .. } = &mut plan.kind else {
            return Err(Error::internal("expected a DISTINCT"));
        };
        let mut targets = std::mem::take(distinct_targets);
        self.append_correlated_columns(&mut targets, &result.bindings, false);
        if let LogicalKind::Distinct { distinct_targets, .. } = &mut plan.kind {
            *distinct_targets = targets;
        }
        Ok(result)
    }

    /// DuckDB's `PushDownExpressionGet`.
    fn push_down_expression_get(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let mut result = self.push_down_child(plan, propagate_null_values, state, true, 0)?;
        // Rewrite correlated references already in the rows (VALUES (NEW.col)) before the
        // delim bindings are appended.
        self.rewrite_correlated_bindings(plan, &result.bindings)?;
        let LogicalKind::ExpressionGet {
            table_index,
            expr_types,
            expressions,
        } = &mut plan.kind
        else {
            return Err(Error::internal("expected an expression get"));
        };
        for row in expressions.iter_mut() {
            for (column, binding) in self.correlated_columns.iter().zip(&result.bindings) {
                row.push(Expression::column_ref(
                    "",
                    column.logical_type.clone(),
                    *binding,
                    0,
                ));
            }
        }
        for column in &self.correlated_columns {
            expr_types.push(column.logical_type.clone());
        }
        let offset = (expr_types.len() - self.correlated_columns.len()) as u64;
        result.bindings = self.create_contiguous_state(ColumnBinding::new(*table_index, offset));
        Ok(result)
    }

    /// DuckDB's `PushDownDML`.
    fn push_down_dml(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let mut result = self.push_down_child(plan, propagate_null_values, state, true, 0)?;
        if matches!(plan.kind, LogicalKind::Insert(_) | LogicalKind::Update(_)) {
            // The child projection got the correlated columns appended. An insert needs its
            // exact column count and an update the row id last: drop them; the DELIM_GET
            // below supplies them again. A DELETE reads the row id at a fixed index.
            let count = self.correlated_columns.len();
            let child = &mut plan.children[0];
            if matches!(child.kind, LogicalKind::Projection { .. }) && child.expressions.len() > count {
                let keep = child.expressions.len() - count;
                child.expressions.truncate(keep);
                child.resolve_operator_types()?;
            }
        }
        // The DML output does not carry its input's columns: a separate DELIM_GET exposes
        // the correlation keys to the delim join above.
        let expose_index = self.binder.generate_table_index();
        let expose = delim_get(expose_index, &self.delim_types);
        let dml = take(plan);
        *plan = LogicalOperator::cross_product(dml, expose);
        result.bindings = self.create_contiguous_state(ColumnBinding::new(expose_index, 0));
        Ok(result)
    }

    /// DuckDB's `PushDownGet` (a table function with an input subquery).
    fn push_down_get(
        &mut self,
        plan: &mut LogicalOperator,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        if plan.children.len() != 1 {
            return Err(Error::internal(
                "Flatten dependent joins - logical get encountered without children",
            ));
        }
        let old_child_bindings = plan.children[0].column_bindings();
        let result = self.push_down_correlated_node(&mut plan.children[0], true, state)?;
        ColumnBindingRewrite::apply_to_child(
            plan,
            0,
            old_child_bindings,
            &result.replacement_graph,
            Some(self.binder),
        )?;
        let child_bindings = plan.children[0].column_bindings();
        let LogicalKind::Get(get) = &mut plan.kind else {
            return Err(Error::internal("expected a get"));
        };
        for binding in result.bindings.iter().take(self.correlated_columns.len()) {
            let position = child_bindings.iter().position(|b| b == binding).ok_or_else(|| {
                Error::internal("Flatten dependent joins - correlated binding not found in child output")
            })?;
            get.projected_input.push(position as u64);
        }
        self.rewrite_correlated_bindings(plan, &result.bindings)?;
        // The state bindings pass through the get's projected input.
        Ok(result)
    }

    /// DuckDB's `PushDownCTE`.
    fn push_down_cte(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let materialized = matches!(plan.kind, LogicalKind::MaterializedCte { .. });
        if materialized && !self.requires_domain(&plan.children[0]) {
            let mut result = UnnestingState::new(state);
            if self.requires_domain(&plan.children[1]) {
                let old_right_bindings = plan.children[1].column_bindings();
                result = self.push_down_correlated_node(
                    &mut plan.children[1],
                    propagate_null_values,
                    std::mem::take(&mut result.bindings),
                )?;
                ColumnBindingRewrite::apply_to_child(
                    plan,
                    1,
                    old_right_bindings,
                    &result.replacement_graph,
                    Some(self.binder),
                )?;
                self.decorrelate_independent_subtree(&mut plan.children[0], true)?;
            }
            return Ok(result);
        }
        let old_left_bindings = plan.children[0].column_bindings();
        // The CTE definition is scanned in contexts this chain does not see.
        let mut result = self.push_down_correlated_node(&mut plan.children[0], false, state)?;
        ColumnBindingRewrite::apply_to_child(
            plan,
            0,
            old_left_bindings,
            &result.replacement_graph,
            Some(self.binder),
        )?;
        let correlated = self.correlated_columns.clone();
        let (table_index, column_count) = match &mut plan.kind {
            LogicalKind::RecursiveCte {
                table_index,
                column_count,
                correlated_columns,
                ..
            }
            | LogicalKind::MaterializedCte {
                table_index,
                column_count,
                correlated_columns,
                ..
            } => {
                correlated_columns.clone_from(&correlated);
                (*table_index, *column_count)
            }
            _ => return Err(Error::internal("expected a CTE")),
        };
        self.binder
            .register_recursive_cte(table_index, correlated.clone());
        Self::patch_accessing_operators(&mut plan.children[1], table_index, &correlated);
        self.invalidate_access_cache();
        // The CTE outputs a contiguous block of bindings.
        let cte_state = self.create_contiguous_state(ColumnBinding::new(table_index, column_count));
        if let LogicalKind::RecursiveCte { key_targets, .. } = &mut plan.kind
            && !key_targets.is_empty()
        {
            let mut targets = std::mem::take(key_targets);
            self.append_correlated_columns(&mut targets, &cte_state, false);
            if let LogicalKind::RecursiveCte { key_targets, .. } = &mut plan.kind {
                *key_targets = targets;
            }
        }
        let old_right_bindings = plan.children[1].column_bindings();
        let right_state = self.push_down_correlated_node(&mut plan.children[1], false, cte_state.clone())?;
        ColumnBindingRewrite::apply_to_child(
            plan,
            1,
            old_right_bindings,
            &right_state.replacement_graph,
            Some(self.binder),
        )?;
        self.rewrite_correlated_bindings(plan, &right_state.bindings)?;
        result.replacement_graph.merge(&right_state.replacement_graph)?;
        let recursive = matches!(plan.kind, LogicalKind::RecursiveCte { .. });
        match &mut plan.kind {
            LogicalKind::RecursiveCte { column_count, .. }
            | LogicalKind::MaterializedCte { column_count, .. } => {
                *column_count += self.correlated_columns.len() as u64;
            }
            _ => {}
        }
        result.bindings = if recursive {
            cte_state
        } else {
            right_state.bindings
        };
        Ok(result)
    }

    /// DuckDB's `PushDownCTERef`.
    fn push_down_cte_ref(&mut self, plan: &mut LogicalOperator) -> Result<UnnestingState> {
        let positions = self.cte_ref_correlated_positions(plan)?;
        let LogicalKind::CteRef { table_index, .. } = &plan.kind else {
            return Err(Error::internal("expected a CTE reference"));
        };
        let reference_index = *table_index;
        let mut cte_state = Vec::with_capacity(positions.len());
        for position in &positions {
            let Some(position) = position else {
                break;
            };
            cte_state.push(ColumnBinding::new(reference_index, *position as u64));
        }
        if cte_state.len() == self.correlated_columns.len() {
            return Ok(UnnestingState::new(cte_state));
        }
        // Missing correlations need a domain scan, constrained by every correlation the CTE
        // shares.
        let delim_index = self.binder.generate_table_index();
        let delim_state = self.create_contiguous_state(ColumnBinding::new(delim_index, 0));
        let delim_scan = delim_get(delim_index, &self.delim_types);
        let mut conditions = Vec::new();
        for (i, position) in positions.iter().enumerate() {
            let Some(position) = position else {
                continue;
            };
            let ty = self.column(i)?.logical_type.clone();
            conditions.push(not_distinct(
                Expression::column_ref(
                    "",
                    ty.clone(),
                    ColumnBinding::new(reference_index, *position as u64),
                    0,
                ),
                Expression::column_ref("", ty, delim_state[i], 0),
            ));
        }
        if !conditions.is_empty() {
            let reference = take(plan);
            *plan = comparison_join(JoinType::Inner, conditions, vec![reference, delim_scan]);
            return Ok(UnnestingState::new(delim_state));
        }
        Ok(UnnestingState::new(self.create_delim_cross_product(
            plan,
            delim_scan,
            delim_state,
        )))
    }

    /// DuckDB's three-argument `PushDownCorrelatedNode`. Recursion follows the plan, whose
    /// depth binding bounded: the stack grows here when it runs low.
    fn push_down_correlated_node(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        let result = roastedduck_common::stack::grow(|| {
            self.push_down_correlated_node_internal(plan, propagate_null_values, state)
        })?;
        self.invalidate_access_cache();
        Ok(result)
    }

    /// DuckDB's `PushDownCorrelatedNodeInternal`.
    fn push_down_correlated_node_internal(
        &mut self,
        plan: &mut LogicalOperator,
        mut propagate_null_values: bool,
        state: Vec<ColumnBinding>,
    ) -> Result<UnnestingState> {
        use LogicalOperatorType as T;
        if !self.requires_domain(plan) {
            if matches!(plan.kind, LogicalKind::CteRef { .. }) {
                return self.push_down_cte_ref(plan);
            }
            return self.attach_domain_to_independent_subtree(plan, propagate_null_values);
        }
        match plan.operator_type() {
            T::LogicalFilter => {
                if plan
                    .expressions
                    .iter()
                    .any(|expression| expression.is_volatile() || can_throw(expression))
                {
                    propagate_null_values = false;
                }
                self.push_down_child(plan, propagate_null_values, state, true, 0)
            }
            T::LogicalUnnest | T::LogicalOrderBy => {
                self.push_down_child(plan, propagate_null_values, state, true, 0)
            }
            T::LogicalProjection => self.push_down_projection(plan, propagate_null_values, state),
            T::LogicalAggregateAndGroupBy => self.push_down_aggregate(plan, propagate_null_values, state),
            // A dropped all-NULL row multiplies with the other side's rows.
            T::LogicalCrossProduct => self.push_down_cross_product(plan, false, state),
            T::LogicalDependentJoin => self.decorrelate_subtree(plan, false, state),
            T::LogicalAnyJoin | T::LogicalAsofJoin | T::LogicalComparisonJoin => {
                self.push_down_join(plan, false, state)
            }
            T::LogicalLimit => self.push_down_limit(plan, propagate_null_values, state),
            T::LogicalWindow => self.push_down_window(plan, propagate_null_values, state),
            T::LogicalExcept | T::LogicalIntersect | T::LogicalUnion => {
                self.push_down_set_operation(plan, state)
            }
            T::LogicalDistinct => self.push_down_distinct(plan, propagate_null_values, state),
            // Emits its rows once per input row.
            T::LogicalExpressionGet => self.push_down_expression_get(plan, false, state),
            // The modified row count is a side effect.
            T::LogicalInsert | T::LogicalUpdate | T::LogicalDelete => self.push_down_dml(plan, false, state),
            T::LogicalPivot => Err(Error::binder(
                "PIVOT is not supported in correlated subqueries yet",
            )),
            T::LogicalGet => self.push_down_get(plan, state),
            T::LogicalMaterializedCte | T::LogicalRecursiveCte => {
                self.push_down_cte(plan, propagate_null_values, state)
            }
            T::LogicalCteRef => self.push_down_cte_ref(plan),
            T::LogicalDelimJoin => Err(Error::binder(
                "Nested lateral joins or lateral joins in correlated subqueries are not (yet) supported",
            )),
            T::LogicalSample => Err(Error::binder(
                "Sampling in correlated subqueries is not (yet) supported",
            )),
            T::LogicalPositionalJoin => Err(Error::binder(
                "Positional join in correlated subqueries is not (yet) supported",
            )),
            other => Err(Error::internal(format!(
                "Logical operator type \"{}\" for dependent join",
                crate::operator::logical_operator_name(other)
            ))),
        }
    }

    /// DuckDB's `AttachDomainToIndependentSubtree`: the subtree does not see the state yet;
    /// its own dependent joins are decorrelated and the state is attached above it.
    fn attach_domain_to_independent_subtree(
        &mut self,
        plan: &mut LogicalOperator,
        propagate_null_values: bool,
    ) -> Result<UnnestingState> {
        let delim_index = self.binder.generate_table_index();
        let delim_state = self.create_contiguous_state(ColumnBinding::new(delim_index, 0));
        let delim_scan = delim_get(delim_index, &self.delim_types);
        let mut result = self.decorrelate_independent_subtree(plan, propagate_null_values)?;
        result.bindings = self.create_delim_cross_product(plan, delim_scan, delim_state);
        Ok(result)
    }
}

/// Flattens every dependent join of `plan` (DuckDB's
/// `FlattenDependentJoins::DecorrelateIndependent`), then rewrites delim joins into CTEs
/// when `delim_join_as_cte` is set and specializes the ANY joins.
pub fn decorrelate_independent(binder: &Binder, mut plan: LogicalOperator) -> Result<LogicalOperator> {
    let correlated = CorrelatedColumns::default();
    let mut flatten = FlattenDependentJoins::new(binder, &correlated, true, false, None);
    flatten.decorrelate_subtree(&mut plan, true, Vec::new())?;
    if binder.context.config.delim_join_as_cte {
        super::delim_join_cte_rewriter::rewrite(binder, &mut plan)?;
    }
    // ANY joins keep their general shape until the enclosing decorrelation and binding
    // rewrites are complete.
    finalize_any_joins(&mut plan)?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contiguous_state_counts_up_from_its_base() {
        let state: Vec<ColumnBinding> = (0..3).map(|i| ColumnBinding::new(7, 2 + i)).collect();
        assert_eq!(state[2], ColumnBinding::new(7, 4));
    }
}
