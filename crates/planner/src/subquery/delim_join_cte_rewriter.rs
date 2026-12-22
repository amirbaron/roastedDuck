//! Rewriting decorrelated delim joins into materialized CTEs (DuckDB 2.0.1's
//! `planner/subquery/delim_join_cte_rewriter.cpp`, run when `delim_join_as_cte` is set).
//!
//! A delim join passes the distinct values of its correlated columns to the `DELIM_GET`s of
//! its right side. The rewrite materializes the left side as a CTE (`__duckdb_delim_N`),
//! reads it as the join's left input, and replaces every `DELIM_GET` by a reference to a
//! second CTE (`__duckdb_delim_dedup_M`) that groups the first one by the correlated
//! columns. Before materializing, the generated dedup references that only restrict the
//! right side to the correlation domain are removed or kept as semi joins
//! (`GeneratedDedupRefEliminator`); afterwards the joins between generated CTEs and the
//! domain CTEs they were deduplicated from are removed across the plan
//! (`GeneratedDomainJoinEliminator`). A join left without dedup references needs no CTE.
//!
//! DuckDB walks the plan with references into it and replaces bindings across the whole
//! plan in the middle of a rewrite. Here a walk carries the child-index path of its
//! operator from the root and looks the operator up again at each step, so that the root
//! stays available for those plan-wide replacements.

use std::collections::{BTreeSet, HashMap, HashSet};

use roastedduck_ast::{CteMaterialize, JoinType};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_types::LogicalType;

use super::flatten_dependent_join::{create_identity_projection, expression_becomes_null};
use crate::binder::Binder;
use crate::binder::tableref::flip_comparison;
use crate::binding_rewrite::{
    BindingReplacementGraph, ColumnBindingReplacer, ColumnBindingRewrite, ReplacementBinding,
    has_projection_map,
};
use crate::column_binding::generate_column_bindings;
use crate::expression::{BoundColumnRefExpression, Expression, ExpressionKind};
use crate::expression_nullability::NotNullExpressionAnalyzer;
use crate::operator::{
    CteFilterDependency, JoinCondition, LogicalAggregate, LogicalKind, LogicalOperator,
    table_filter_is_not_null,
};
use crate::{ColumnBinding, ExpressionType, LogicalOperatorType};

// ---------------------------------------------------------------------------------------
// Paths
// ---------------------------------------------------------------------------------------

/// The operator at `path` below `root`.
fn at<'a>(root: &'a LogicalOperator, path: &[usize]) -> &'a LogicalOperator {
    path.iter().fold(root, |op, &index| &op.children[index])
}

/// The operator at `path` below `root`, mutably.
fn at_mut<'a>(root: &'a mut LogicalOperator, path: &[usize]) -> &'a mut LogicalOperator {
    path.iter().fold(root, |op, &index| &mut op.children[index])
}

fn child_path(path: &[usize], child_index: usize) -> Vec<usize> {
    let mut result = Vec::with_capacity(path.len() + 1);
    result.extend_from_slice(path);
    result.push(child_index);
    result
}

/// An operator moved out of `op`, leaving a placeholder that is overwritten before it is
/// read (DuckDB moves the `unique_ptr`).
fn take(op: &mut LogicalOperator) -> LogicalOperator {
    std::mem::replace(
        op,
        LogicalOperator::new(LogicalKind::DummyScan { table_index: 0 }),
    )
}

fn is_delim_join(op: &LogicalOperator) -> bool {
    op.operator_type() == LogicalOperatorType::LogicalDelimJoin
}

/// A `LOGICAL_COMPARISON_JOIN` (not a delim or as-of join).
fn is_comparison_join(op: &LogicalOperator) -> bool {
    op.operator_type() == LogicalOperatorType::LogicalComparisonJoin
}

/// The join of a comparison, delim or as-of join operator.
fn comparison_join(op: &LogicalOperator) -> Option<&crate::operator::LogicalComparisonJoin> {
    match &op.kind {
        LogicalKind::ComparisonJoin(join) => Some(join),
        _ => None,
    }
}

fn comparison_join_mut(op: &mut LogicalOperator) -> Result<&mut crate::operator::LogicalComparisonJoin> {
    match &mut op.kind {
        LogicalKind::ComparisonJoin(join) => Ok(join),
        _ => Err(Error::internal(
            "delim join CTE rewriter: expected a comparison join",
        )),
    }
}

fn is_filter_without_projection_map(op: &LogicalOperator) -> bool {
    matches!(&op.kind, LogicalKind::Filter { projection_map } if projection_map.is_empty())
}

// ---------------------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------------------

/// DuckDB's `VerifyNoDelim`: every delim join and delim scan was rewritten.
fn verify_no_delim(op: &LogicalOperator) -> Result<()> {
    match op.operator_type() {
        LogicalOperatorType::LogicalDelimJoin => {
            return Err(Error::internal(
                "Found DELIM_JOIN after flattening dependent joins",
            ));
        }
        LogicalOperatorType::LogicalDelimGet => {
            return Err(Error::internal(
                "Found DELIM_GET after flattening dependent joins",
            ));
        }
        _ => {}
    }
    roastedduck_common::stack::grow(|| op.children.iter().try_for_each(verify_no_delim))
}

/// DuckDB's `GenerateCTEColumnNames`.
fn generate_cte_column_names(column_count: usize, prefix: &str) -> Vec<ByteString> {
    (0..column_count)
        .map(|i| ByteString::from(format!("{prefix}{i}")))
        .collect()
}

/// DuckDB's `CreateConstructedBindingReplacements`: old to new by position, skipping equal
/// pairs.
fn create_constructed_binding_replacements(
    old_bindings: &[ColumnBinding],
    new_bindings: &[ColumnBinding],
) -> Result<BindingReplacementGraph> {
    if old_bindings.len() != new_bindings.len() {
        return Err(Error::internal(
            "delim join CTE rewriter: binding lists of different sizes",
        ));
    }
    let mut result = BindingReplacementGraph::default();
    for (old, new) in old_bindings.iter().zip(new_bindings) {
        if old != new {
            result.add(*old, *new)?;
        }
    }
    Ok(result)
}

/// An identity projection over `child` and the replacements from the child's bindings to
/// the projection's (DuckDB's `CreateIdentityProjection` of this file).
fn create_identity_projection_with_replacements(
    binder: &Binder,
    child: LogicalOperator,
) -> Result<(LogicalOperator, BindingReplacementGraph)> {
    let mut projection = create_identity_projection(binder.generate_table_index(), child)?;
    projection.resolve_operator_types()?;
    let bindings = projection.children[0].column_bindings();
    let replacements = create_constructed_binding_replacements(&bindings, &projection.column_bindings())?;
    Ok((projection, replacements))
}

fn cte_ref(table_index: u64, cte_index: u64, chunk_types: Vec<LogicalType>, prefix: &str) -> LogicalOperator {
    let bound_columns = generate_cte_column_names(chunk_types.len(), prefix);
    LogicalOperator::new(LogicalKind::CteRef {
        table_index,
        cte_index,
        chunk_types,
        bound_columns,
        correlated_columns: 0,
        is_recurring: false,
    })
}

/// Replaces the delim scans of `op` with references to CTE `delim_scan_index`; a nested
/// delim join only on its left side (DuckDB's `RewriteDelimScanReferences`). Returns how
/// many it replaced.
fn rewrite_delim_scan_references(op: &mut LogicalOperator, delim_scan_index: u64) -> usize {
    if is_delim_join(op) {
        return op
            .children
            .first_mut()
            .map_or(0, |child| rewrite_delim_scan_references(child, delim_scan_index));
    }
    let mut rewritten_count = roastedduck_common::stack::grow(|| {
        op.children
            .iter_mut()
            .map(|child| rewrite_delim_scan_references(child, delim_scan_index))
            .sum()
    });
    if let LogicalKind::DelimGet {
        table_index,
        chunk_types,
    } = &op.kind
    {
        *op = cte_ref(
            *table_index,
            delim_scan_index,
            chunk_types.clone(),
            "__duckdb_delim_scan_",
        );
        rewritten_count += 1;
    }
    rewritten_count
}

/// DuckDB's `FindBindingIndex`.
fn find_binding_index(bindings: &[ColumnBinding], binding: ColumnBinding) -> Option<usize> {
    bindings.iter().position(|candidate| *candidate == binding)
}

/// Adds `filter` to `child` if it is a filter without a projection map, else puts a new
/// filter on top of it (DuckDB's `AddFilterToOperator`).
fn add_filter_to_operator(child: &mut LogicalOperator, filter: Expression) {
    if is_filter_without_projection_map(child) {
        child.expressions.push(filter);
        return;
    }
    let below = take(child);
    *child = LogicalOperator::new(LogicalKind::Filter {
        projection_map: Vec::new(),
    })
    .with_expressions(vec![filter])
    .with_children(vec![below]);
}

/// Calls `callback` on every column reference of `expression` (DuckDB's
/// `ExpressionIterator::VisitExpression<BoundColumnRefExpression>`).
fn visit_column_refs(expression: &Expression, callback: &mut dyn FnMut(&BoundColumnRefExpression)) {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        callback(column);
    }
    roastedduck_common::stack::grow(|| {
        for child in expression.children() {
            visit_column_refs(child, callback);
        }
    });
}

/// Calls `callback` on every column reference of `expression`, mutably.
fn visit_column_refs_mut(
    expression: &mut Expression,
    callback: &mut dyn FnMut(&mut BoundColumnRefExpression),
) {
    if let ExpressionKind::ColumnRef(column) = &mut expression.kind {
        callback(column);
        return;
    }
    roastedduck_common::stack::grow(|| {
        expression.for_each_child_mut(|child| visit_column_refs_mut(child, callback));
    });
}

/// The bindings `expression` references at depth 0; false if it references an outer query
/// (DuckDB's `GetExpressionColumnBindings`).
fn get_expression_column_bindings(expression: &Expression, bindings: &mut HashSet<ColumnBinding>) -> bool {
    let mut depth_zero = true;
    visit_column_refs(expression, &mut |column| {
        if column.depth == 0 {
            bindings.insert(column.binding);
        } else {
            depth_zero = false;
        }
    });
    depth_zero
}

/// DuckDB's `ChildContainsBindings`.
fn child_contains_bindings(child: &LogicalOperator, bindings: &HashSet<ColumnBinding>) -> bool {
    let child_bindings: HashSet<ColumnBinding> = child.column_bindings().into_iter().collect();
    bindings.iter().all(|binding| child_bindings.contains(binding))
}

/// Whether `filter` reads only the left input of the delim join (DuckDB's
/// `FilterReferencesDelimInput`).
fn filter_references_delim_input(delim_join: &LogicalOperator, filter: &Expression) -> bool {
    let mut filter_bindings = HashSet::new();
    if !get_expression_column_bindings(filter, &mut filter_bindings) || filter_bindings.is_empty() {
        return false;
    }
    child_contains_bindings(&delim_join.children[0], &filter_bindings)
}

/// DuckDB's `ExpressionReferencesChild`.
fn expression_references_child(expression: &Expression, child: &LogicalOperator) -> bool {
    let mut expression_bindings = HashSet::new();
    if !get_expression_column_bindings(expression, &mut expression_bindings) || expression_bindings.is_empty()
    {
        return false;
    }
    let child_bindings: HashSet<ColumnBinding> = child.column_bindings().into_iter().collect();
    expression_bindings
        .iter()
        .any(|binding| child_bindings.contains(binding))
}

fn is_comparison(expression: &Expression) -> bool {
    matches!(expression.kind, ExpressionKind::Comparison(_))
}

fn comparison_sides(expression: &Expression) -> Option<(&Expression, &Expression)> {
    match &expression.kind {
        ExpressionKind::Comparison(comparison) => Some((&comparison.left, &comparison.right)),
        _ => None,
    }
}

/// Whether `expression` is false or NULL when the right side of the delim join produced
/// NULLs (DuckDB's `ExpressionNullRejectsDelimJoinRHS`).
fn expression_null_rejects_delim_join_rhs(expression: &Expression, delim_join: &LogicalOperator) -> bool {
    let rhs = &delim_join.children[1];
    if !expression_references_child(expression, rhs) {
        return false;
    }
    if is_comparison(expression) {
        return expression.propagates_null_values();
    }
    if let ExpressionKind::Operator(operator) = &expression.kind
        && expression.expression_type == ExpressionType::OperatorIsNotNull
    {
        let rhs_bindings: HashSet<ColumnBinding> = rhs.column_bindings().into_iter().collect();
        let column_becomes_null =
            |column: &BoundColumnRefExpression| column.depth == 0 && rhs_bindings.contains(&column.binding);
        return operator
            .children
            .iter()
            .any(|child| expression_becomes_null(child, &column_becomes_null));
    }
    false
}

/// Whether a filter above a SINGLE delim join removes the rows its right side did not
/// match (DuckDB's `FilterNullRejectsDelimJoinRHS`).
fn filter_null_rejects_delim_join_rhs(filter: &LogicalOperator, delim_join: &LogicalOperator) -> bool {
    if has_projection_map(filter) || delim_join.join_type() != Some(JoinType::Single) {
        return false;
    }
    filter
        .expressions
        .iter()
        .any(|expression| expression_null_rejects_delim_join_rhs(expression, delim_join))
}

/// DuckDB's `ExpressionIsMarkerRef`.
fn expression_is_marker_ref(expression: &Expression, mark_index: u64) -> bool {
    matches!(&expression.kind, ExpressionKind::ColumnRef(column) if column.depth == 0 && column.binding.table_index == mark_index)
}

/// Whether a filter keeps the rows a MARK delim join did not match, `NOT marker` (DuckDB's
/// `FilterNegatesDelimJoinMarker`).
fn filter_negates_delim_join_marker(filter: &LogicalOperator, join: &LogicalOperator) -> bool {
    let Some(delim_join) = comparison_join(join) else {
        return false;
    };
    if has_projection_map(filter) || delim_join.join_type != JoinType::Mark {
        return false;
    }
    filter.expressions.iter().any(|expression| {
        expression.expression_type == ExpressionType::OperatorNot
            && matches!(&expression.kind, ExpressionKind::Operator(operator)
                if operator.children.first().is_some_and(|child| expression_is_marker_ref(child, delim_join.mark_index)))
    })
}

/// The mark indexes of the MARK delim joins of the plan (DuckDB's
/// `CollectDelimJoinMarkerIndexes`).
fn collect_delim_join_marker_indexes(op: &LogicalOperator, marker_indexes: &mut BTreeSet<u64>) {
    if is_delim_join(op)
        && let Some(join) = comparison_join(op)
        && join.join_type == JoinType::Mark
    {
        marker_indexes.insert(join.mark_index);
    }
    roastedduck_common::stack::grow(|| {
        for child in &op.children {
            collect_delim_join_marker_indexes(child, marker_indexes);
        }
    });
}

// ---------------------------------------------------------------------------------------
// Marker references
// ---------------------------------------------------------------------------------------

/// The markers a binding derives from, and whether it is the marker or its negation
/// (DuckDB's `MarkerBindingInfo`).
#[derive(Clone, Debug, Default)]
struct MarkerBindingInfo {
    marker_indexes: BTreeSet<u64>,
    simple: bool,
}

type MarkerBindingMap = HashMap<ColumnBinding, MarkerBindingInfo>;

/// The markers of `marker_indexes` that `expression` references (DuckDB's
/// `CollectExpressionMarkerReferences` over a set of mark indexes).
fn collect_expression_marker_indexes(
    expression: &Expression,
    marker_indexes: &BTreeSet<u64>,
    referenced_markers: &mut BTreeSet<u64>,
) {
    visit_column_refs(expression, &mut |column| {
        if column.depth == 0 && marker_indexes.contains(&column.binding.table_index) {
            referenced_markers.insert(column.binding.table_index);
        }
    });
}

/// DuckDB's `CreateMarkerBindingMap`.
fn create_marker_binding_map(marker_indexes: &BTreeSet<u64>) -> MarkerBindingMap {
    marker_indexes
        .iter()
        .map(|&marker_index| {
            (
                ColumnBinding::new(marker_index, 0),
                MarkerBindingInfo {
                    marker_indexes: BTreeSet::from([marker_index]),
                    simple: true,
                },
            )
        })
        .collect()
}

/// The markers the bindings `expression` references derive from (DuckDB's
/// `CollectExpressionMarkerReferences` over a binding map).
fn collect_expression_marker_references(
    expression: &Expression,
    marker_bindings: &MarkerBindingMap,
    referenced_markers: &mut BTreeSet<u64>,
) {
    visit_column_refs(expression, &mut |column| {
        if column.depth != 0 {
            return;
        }
        if let Some(info) = marker_bindings.get(&column.binding) {
            referenced_markers.extend(info.marker_indexes.iter().copied());
        }
    });
}

/// DuckDB's `ExpressionIsSimpleMarkerBinding`.
fn expression_is_simple_marker_binding(expression: &Expression, marker_bindings: &MarkerBindingMap) -> bool {
    let ExpressionKind::ColumnRef(column) = &expression.kind else {
        return false;
    };
    column.depth == 0
        && marker_bindings
            .get(&column.binding)
            .is_some_and(|info| info.simple)
}

/// A marker binding or its negation (DuckDB's `ExpressionIsSimpleMarkerReference`).
fn expression_is_simple_marker_reference(
    expression: &Expression,
    marker_bindings: &MarkerBindingMap,
) -> bool {
    if expression_is_simple_marker_binding(expression, marker_bindings) {
        return true;
    }
    if expression.expression_type != ExpressionType::OperatorNot {
        return false;
    }
    matches!(&expression.kind, ExpressionKind::Operator(operator)
        if operator.children.len() == 1 && expression_is_simple_marker_binding(&operator.children[0], marker_bindings))
}

/// DuckDB's `GetMarkerBindingInfo`.
fn get_marker_binding_info(expression: &Expression, marker_bindings: &MarkerBindingMap) -> MarkerBindingInfo {
    let mut result = MarkerBindingInfo::default();
    collect_expression_marker_references(expression, marker_bindings, &mut result.marker_indexes);
    result.simple = !result.marker_indexes.is_empty()
        && expression_is_simple_marker_reference(expression, marker_bindings);
    result
}

/// The projection's outputs that derive from markers (DuckDB's
/// `AddProjectionMarkerBindings`).
fn add_projection_marker_bindings(projection: &LogicalOperator, marker_bindings: &mut MarkerBindingMap) {
    let projection_bindings = projection.column_bindings();
    for (binding, expression) in projection_bindings.iter().zip(&projection.expressions) {
        let info = get_marker_binding_info(expression, marker_bindings);
        if info.marker_indexes.is_empty() {
            continue;
        }
        marker_bindings.entry(*binding).or_insert(info);
    }
}

/// Classifies the uses of the markers: a marker read other than as itself or its negation
/// must keep its evidence side; one read plainly outside filters is "simple" (DuckDB's
/// `CollectMarkerReferences`).
fn collect_marker_references(
    op: &LogicalOperator,
    marker_bindings: &mut MarkerBindingMap,
    preserve_marker_indexes: &mut BTreeSet<u64>,
    simple_marker_indexes: &mut BTreeSet<u64>,
) {
    roastedduck_common::stack::grow(|| {
        for child in &op.children {
            collect_marker_references(
                child,
                marker_bindings,
                preserve_marker_indexes,
                simple_marker_indexes,
            );
        }
    });
    let mut simple_filter_markers = BTreeSet::new();
    let mut has_complex_marker_reference = false;
    let is_filter = op.operator_type() == LogicalOperatorType::LogicalFilter;
    op.for_each_expression(|expression| {
        let info = get_marker_binding_info(expression, marker_bindings);
        if info.marker_indexes.is_empty() {
            return;
        }
        if !info.simple {
            preserve_marker_indexes.extend(info.marker_indexes.iter().copied());
            has_complex_marker_reference = true;
        } else if is_filter {
            simple_filter_markers.extend(info.marker_indexes.iter().copied());
        } else {
            simple_marker_indexes.extend(info.marker_indexes.iter().copied());
        }
    });
    if has_complex_marker_reference {
        simple_marker_indexes.extend(simple_filter_markers);
    }
    if op.operator_type() == LogicalOperatorType::LogicalProjection {
        add_projection_marker_bindings(op, marker_bindings);
    }
}

// ---------------------------------------------------------------------------------------
// Pushing filters into delim join inputs
// ---------------------------------------------------------------------------------------

/// Points `expression`'s references through a chain of projections, top first; false if
/// one reads something other than a plain column (DuckDB's
/// `RewriteFilterThroughProjections`).
fn rewrite_filter_through_projections(
    expression: &mut Expression,
    projections: &[&LogicalOperator],
) -> Result<bool> {
    for projection in projections {
        let LogicalKind::Projection { table_index } = &projection.kind else {
            return Err(Error::internal("delim join CTE rewriter: expected a projection"));
        };
        let mut can_push = true;
        let mut mismatch = false;
        visit_column_refs_mut(expression, &mut |column| {
            if column.depth != 0 {
                can_push = false;
                return;
            }
            if column.binding.table_index != *table_index {
                mismatch = true;
                return;
            }
            let Some(projected) = projection.expressions.get(column.binding.column_index as usize) else {
                mismatch = true;
                return;
            };
            match &projected.kind {
                ExpressionKind::ColumnRef(input) if input.depth == 0 => column.binding = input.binding,
                _ => can_push = false,
            }
        });
        if mismatch {
            return Err(Error::internal(
                "LogicalProjection::GetExpression - table index mismatch",
            ));
        }
        if !can_push {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Moves the conjuncts of the filter at `plan` that read only a delim join's left input
/// (below projections of plain columns) into that input (DuckDB's
/// `PushEligibleFilterExpressionsIntoDelimJoinInputs`).
fn push_eligible_filter_expressions_into_delim_join_inputs(plan: &mut LogicalOperator) -> Result<bool> {
    if has_projection_map(plan) {
        return Ok(false);
    }
    // Find the delim join below projections.
    let mut projection_count = 0;
    {
        let mut input = &plan.children[0];
        while input.operator_type() == LogicalOperatorType::LogicalProjection {
            projection_count += 1;
            input = &input.children[0];
        }
        if !is_delim_join(input) {
            return Ok(false);
        }
        let join_type = input.join_type().unwrap_or(JoinType::Inner);
        if projection_count > 0 && propagates_build_side(join_type) {
            return Ok(false);
        }
    }
    let mut projections: Vec<&LogicalOperator> = Vec::with_capacity(projection_count);
    {
        let mut input = &plan.children[0];
        for _ in 0..projection_count {
            projections.push(input);
            input = &input.children[0];
        }
    }
    for projection in &projections {
        if projection
            .expressions
            .iter()
            .any(|expression| expression.barrier_required() || expression.contains_barrier())
        {
            return Ok(false);
        }
    }
    let delim_join = {
        let mut input = &plan.children[0];
        for _ in 0..projection_count {
            input = &input.children[0];
        }
        input
    };

    let mut expressions = plan.expressions.clone();
    crate::operator::split_predicates(&mut expressions);
    // Decide first: adding filters to the delim join's input keeps its bindings.
    let mut pushed = Vec::new();
    let mut remaining_expressions = Vec::new();
    for expression in expressions {
        if !projections.is_empty() {
            if !expression.barrier_required() && !expression.contains_barrier() {
                let mut rewritten = expression.copy();
                if rewrite_filter_through_projections(&mut rewritten, &projections)?
                    && filter_references_delim_input(delim_join, &rewritten)
                {
                    pushed.push(rewritten);
                    continue;
                }
            }
            remaining_expressions.push(expression);
            continue;
        }
        if filter_references_delim_input(delim_join, &expression) {
            pushed.push(expression);
            continue;
        }
        remaining_expressions.push(expression);
    }
    let changed = !pushed.is_empty();
    {
        let mut input = &mut plan.children[0];
        for _ in 0..projection_count {
            input = &mut input.children[0];
        }
        for filter in pushed {
            add_filter_to_operator(&mut input.children[0], filter);
        }
    }
    if remaining_expressions.is_empty() {
        let child = take(&mut plan.children[0]);
        *plan = child;
    } else {
        plan.expressions = remaining_expressions;
    }
    Ok(changed)
}

/// DuckDB's `PropagatesBuildSide`.
const fn propagates_build_side(join_type: JoinType) -> bool {
    matches!(
        join_type,
        JoinType::Outer | JoinType::Right | JoinType::RightAnti | JoinType::RightSemi
    )
}

/// DuckDB's `PushEligibleFiltersIntoDelimJoinInputs`, bottom-up.
fn push_eligible_filters_into_delim_join_inputs(plan: &mut LogicalOperator) -> Result<bool> {
    let mut changed = false;
    roastedduck_common::stack::grow(|| {
        for child in &mut plan.children {
            changed = push_eligible_filters_into_delim_join_inputs(child)? || changed;
        }
        Ok::<_, Error>(())
    })?;
    if plan.operator_type() == LogicalOperatorType::LogicalFilter {
        changed = push_eligible_filter_expressions_into_delim_join_inputs(plan)? || changed;
    }
    Ok(changed)
}

// ---------------------------------------------------------------------------------------
// Selections and evidence sides
// ---------------------------------------------------------------------------------------

/// DuckDB's `IsColumnEqualityPredicate`.
fn is_column_equality_predicate(expression: &Expression) -> bool {
    if !matches!(
        expression.expression_type,
        ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
    ) {
        return false;
    }
    let Some((left, right)) = comparison_sides(expression) else {
        return false;
    };
    matches!((&left.kind, &right.kind), (ExpressionKind::ColumnRef(l), ExpressionKind::ColumnRef(r)) if l.depth == 0 && r.depth == 0)
}

/// DuckDB's `IsNonSelectiveJoinPredicate`: column equalities, or a conjunction of them.
fn is_non_selective_join_predicate(expression: &Expression) -> bool {
    if expression.expression_type == ExpressionType::ConjunctionAnd {
        return expression
            .children()
            .into_iter()
            .all(is_non_selective_join_predicate);
    }
    is_column_equality_predicate(expression)
}

/// The side of a subquery join that only checks for existence (DuckDB's
/// `IsSubqueryEvidenceSide`).
fn is_subquery_evidence_side(op: &LogicalOperator, child_index: usize) -> bool {
    if !matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalComparisonJoin | LogicalOperatorType::LogicalDelimJoin
    ) {
        return false;
    }
    match op.join_type() {
        Some(JoinType::Mark | JoinType::Semi | JoinType::Anti) => child_index == 1,
        Some(JoinType::RightSemi | JoinType::RightAnti) => child_index == 0,
        _ => false,
    }
}

/// Replaces the references of `expression` to `bindings` by copies of `expressions`
/// (DuckDB's `ExpressionBindingReplacer` over one expression).
fn replace_expression_bindings(
    expression: &mut Expression,
    bindings: &[ColumnBinding],
    expressions: &[Expression],
) {
    if bindings.is_empty() {
        return;
    }
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        if column.depth == 0
            && let Some(index) = find_binding_index(bindings, column.binding)
        {
            *expression = expressions[index].copy();
        }
        return;
    }
    roastedduck_common::stack::grow(|| {
        expression.for_each_child_mut(|child| replace_expression_bindings(child, bindings, expressions));
    });
}

/// Replaces the references to `bindings` across `op` and its subtree, but for the subtree of
/// the operator `stop_operator` (DuckDB's `ReplaceOperatorBindings`).
fn replace_operator_bindings(
    op: &mut LogicalOperator,
    bindings: &[ColumnBinding],
    expressions: &[Expression],
    stop_operator: Option<u64>,
) {
    if bindings.is_empty() || stop_operator == Some(op.node_id()) {
        return;
    }
    roastedduck_common::stack::grow(|| {
        for child in &mut op.children {
            replace_operator_bindings(child, bindings, expressions, stop_operator);
        }
    });
    op.for_each_expression_mut(|expression| replace_expression_bindings(expression, bindings, expressions));
}

/// The correlated columns as seen by child `child_index` of `op` (DuckDB's
/// `TraceCorrelatedColumnsIntoChild`).
fn trace_correlated_columns_into_child(
    op: &LogicalOperator,
    child_index: usize,
    correlated_columns: &[Expression],
) -> Vec<Expression> {
    let mut result: Vec<Expression> = correlated_columns.iter().map(Expression::copy).collect();
    match &op.kind {
        LogicalKind::Projection { table_index } if child_index == 0 => {
            let projection_bindings = generate_column_bindings(*table_index, op.expressions.len());
            for column in &mut result {
                replace_expression_bindings(column, &projection_bindings, &op.expressions);
            }
        }
        LogicalKind::Aggregate(aggregate) if child_index == 0 => {
            let group_bindings = generate_column_bindings(aggregate.group_index, aggregate.groups.len());
            for column in &mut result {
                replace_expression_bindings(column, &group_bindings, &aggregate.groups);
            }
        }
        _ => {}
    }
    result
}

/// DuckDB's `CorrelatedColumnsReferenceOnlyChild`.
fn correlated_columns_reference_only_child(
    correlated_columns: &[Expression],
    child: &LogicalOperator,
) -> bool {
    if correlated_columns.is_empty() {
        return false;
    }
    correlated_columns.iter().all(|column| {
        let mut bindings = HashSet::new();
        get_expression_column_bindings(column, &mut bindings)
            && !bindings.is_empty()
            && child_contains_bindings(child, &bindings)
    })
}

/// The NULL-padded side of an outer join whose other side holds all correlated columns
/// (DuckDB's `IsUnrelatedNullableJoinSide`).
fn is_unrelated_nullable_join_side(
    op: &LogicalOperator,
    child_index: usize,
    correlated_columns: &[Expression],
) -> bool {
    if !matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalComparisonJoin | LogicalOperatorType::LogicalDelimJoin
    ) {
        return false;
    }
    match op.join_type() {
        Some(JoinType::Left | JoinType::Single) if child_index == 1 => {
            correlated_columns_reference_only_child(correlated_columns, &op.children[0])
        }
        Some(JoinType::Right) if child_index == 0 => {
            correlated_columns_reference_only_child(correlated_columns, &op.children[1])
        }
        _ => false,
    }
}

/// Whether a scan's filters select rows (anything but `IS NOT NULL`).
fn scan_has_selective_filter(op: &LogicalOperator) -> bool {
    matches!(&op.kind, LogicalKind::Get(get)
        if get.table_filters.filters.values().any(|filter| !table_filter_is_not_null(filter)))
}

/// Whether `op` or an operator below it removes rows by a filter other than column
/// equalities (DuckDB's `HasSelection` of this file).
fn has_selection(op: &LogicalOperator) -> bool {
    if scan_has_selective_filter(op) {
        return true;
    }
    if op.operator_type() == LogicalOperatorType::LogicalFilter
        && op
            .expressions
            .iter()
            .any(|expression| !is_non_selective_join_predicate(expression))
    {
        return true;
    }
    roastedduck_common::stack::grow(|| op.children.iter().any(has_selection))
}

/// Whether the left side of a delim join selects its rows (so that the domain the right
/// side is restricted to is selective), outside evidence sides and unrelated outer join
/// sides (DuckDB's `HasDelimiterDomainSelection`).
fn has_delimiter_domain_selection(
    op: &LogicalOperator,
    marker_indexes: &BTreeSet<u64>,
    ignore_marker_filters: bool,
    correlated_columns: &[Expression],
) -> bool {
    if scan_has_selective_filter(op) {
        return true;
    }
    if op.operator_type() == LogicalOperatorType::LogicalFilter {
        for expression in &op.expressions {
            if ignore_marker_filters {
                let mut referenced_markers = BTreeSet::new();
                collect_expression_marker_indexes(expression, marker_indexes, &mut referenced_markers);
                if !referenced_markers.is_empty() {
                    continue;
                }
            }
            if !is_non_selective_join_predicate(expression) {
                return true;
            }
        }
    }
    roastedduck_common::stack::grow(|| {
        (0..op.children.len()).any(|child_index| {
            if is_subquery_evidence_side(op, child_index)
                || is_unrelated_nullable_join_side(op, child_index, correlated_columns)
            {
                return false;
            }
            let child_correlated_columns =
                trace_correlated_columns_into_child(op, child_index, correlated_columns);
            has_delimiter_domain_selection(
                &op.children[child_index],
                marker_indexes,
                ignore_marker_filters,
                &child_correlated_columns,
            )
        })
    })
}

/// DuckDB's `IsEvidenceSide`: the side of a MARK / ANTI comparison join that is only
/// checked.
fn is_evidence_side(op: &LogicalOperator, child_index: usize) -> bool {
    if !is_comparison_join(op) {
        return false;
    }
    match op.join_type() {
        Some(JoinType::Mark | JoinType::Anti) => child_index == 1,
        Some(JoinType::RightAnti) => child_index == 0,
        _ => false,
    }
}

/// DuckDB's `HasEvidenceSide`.
const fn has_evidence_side(join_type: JoinType) -> bool {
    matches!(join_type, JoinType::Mark | JoinType::Anti | JoinType::RightAnti)
}

/// DuckDB's `ContainsSubqueryJoin`.
fn contains_subquery_join(op: &LogicalOperator) -> bool {
    if matches!(
        op.operator_type(),
        LogicalOperatorType::LogicalComparisonJoin | LogicalOperatorType::LogicalDelimJoin
    ) && matches!(
        op.join_type(),
        Some(
            JoinType::Mark
                | JoinType::Semi
                | JoinType::Anti
                | JoinType::RightSemi
                | JoinType::RightAnti
                | JoinType::Single
        )
    ) {
        return true;
    }
    roastedduck_common::stack::grow(|| op.children.iter().any(contains_subquery_join))
}

/// Whether a delim join below `op` deduplicates columns besides `correlated_columns`
/// (DuckDB's `NestedDelimJoinUsesAdditionalCorrelation`).
fn nested_delim_join_uses_additional_correlation(
    op: &LogicalOperator,
    correlated_columns: &[Expression],
) -> bool {
    if is_delim_join(op)
        && let Some(join) = comparison_join(op)
        && join.duplicate_eliminated_columns.iter().any(|nested_column| {
            !correlated_columns
                .iter()
                .any(|column| nested_column.equals(column))
        })
    {
        return true;
    }
    roastedduck_common::stack::grow(|| {
        (0..op.children.len()).any(|child_index| {
            if is_subquery_evidence_side(op, child_index)
                || is_unrelated_nullable_join_side(op, child_index, correlated_columns)
            {
                return false;
            }
            let child_correlated_columns =
                trace_correlated_columns_into_child(op, child_index, correlated_columns);
            nested_delim_join_uses_additional_correlation(
                &op.children[child_index],
                &child_correlated_columns,
            )
        })
    })
}

// ---------------------------------------------------------------------------------------
// Join conditions
// ---------------------------------------------------------------------------------------

/// DuckDB's `IsEqualityComparison`.
const fn is_equality_comparison(comparison: ExpressionType) -> bool {
    matches!(
        comparison,
        ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
    )
}

/// DuckDB's `IsEqualityJoinCondition` (every roastedDuck join condition is a comparison).
const fn is_equality_join_condition(condition: &JoinCondition) -> bool {
    is_equality_comparison(condition.comparison)
}

/// DuckDB's `HasSingleEqualityJoinCondition`.
fn has_single_equality_join_condition(op: &LogicalOperator) -> bool {
    comparison_join(op)
        .is_some_and(|join| join.conditions.len() == 1 && is_equality_join_condition(&join.conditions[0]))
}

/// The simple markers of MARK delim joins with one equality condition (DuckDB's
/// `CollectEligibleSimpleMarkerIndexes`).
fn collect_eligible_simple_marker_indexes(
    op: &LogicalOperator,
    simple_marker_indexes: &BTreeSet<u64>,
    preserve_marker_indexes: &mut BTreeSet<u64>,
) {
    if is_delim_join(op)
        && let Some(join) = comparison_join(op)
        && join.join_type == JoinType::Mark
        && simple_marker_indexes.contains(&join.mark_index)
        && has_single_equality_join_condition(op)
    {
        preserve_marker_indexes.insert(join.mark_index);
    }
    roastedduck_common::stack::grow(|| {
        for child in &op.children {
            collect_eligible_simple_marker_indexes(child, simple_marker_indexes, preserve_marker_indexes);
        }
    });
}

/// `x IS NOT DISTINCT FROM x` (DuckDB's `IsTautologicalNotDistinctComparison`).
fn is_tautological_not_distinct_comparison(expression: &Expression) -> bool {
    if expression.expression_type != ExpressionType::CompareNotDistinctFrom {
        return false;
    }
    let Some((left, right)) = comparison_sides(expression) else {
        return false;
    };
    matches!((&left.kind, &right.kind), (ExpressionKind::ColumnRef(l), ExpressionKind::ColumnRef(r))
        if l.depth == r.depth && l.binding == r.binding)
}

/// Traces bindings through a projection's plain column references (DuckDB's
/// `FindAndReplaceBindings`).
fn find_and_replace_bindings(traced_bindings: &mut [ColumnBinding], projection: &LogicalOperator) -> bool {
    let current_bindings = projection.column_bindings();
    for binding in traced_bindings.iter_mut() {
        let Some(index) =
            (0..projection.expressions.len()).find(|&index| *binding == current_bindings[index])
        else {
            return false;
        };
        let ExpressionKind::ColumnRef(column) = &projection.expressions[index].kind else {
            return false;
        };
        *binding = column.binding;
    }
    true
}

/// DuckDB's `GetBoundColumnRefBinding`.
fn get_bound_column_ref_binding(expression: &Expression) -> Option<ColumnBinding> {
    match &expression.kind {
        ExpressionKind::ColumnRef(column) if column.depth == 0 => Some(column.binding),
        _ => None,
    }
}

/// Adds the plain-column replacements among `expressions` to the graph (DuckDB's
/// `MergeBindingExpressionReplacements`).
fn merge_binding_expression_replacements(
    replacements: &mut BindingReplacementGraph,
    bindings: &[ColumnBinding],
    expressions: &[Expression],
) -> Result<()> {
    for (binding, expression) in bindings.iter().zip(expressions) {
        if let Some(target) = get_bound_column_ref_binding(expression) {
            replacements.add_replacement(&ReplacementBinding {
                old_binding: *binding,
                new_binding: target,
                new_type: Some(expression.return_type.clone()),
            })?;
        }
    }
    Ok(())
}

/// DuckDB's `ExpressionReferencesBinding`.
fn expression_references_binding(expression: &Expression, bindings: &[ColumnBinding]) -> bool {
    let mut found = false;
    visit_column_refs(expression, &mut |column| {
        if column.depth == 0 && find_binding_index(bindings, column.binding).is_some() {
            found = true;
        }
    });
    found
}

/// Whether `covered_bindings` holds each of `all_bindings` exactly once (DuckDB's
/// `CoversAllBindings`).
fn covers_all_bindings(all_bindings: &[ColumnBinding], covered_bindings: &[ColumnBinding]) -> bool {
    all_bindings.len() == covered_bindings.len()
        && all_bindings.iter().all(|binding| {
            covered_bindings
                .iter()
                .filter(|covered| *covered == binding)
                .count()
                == 1
        })
}

/// Records `binding -> expression` unless `binding` already maps to a different expression
/// (DuckDB's `AddExpressionReplacement`).
fn add_expression_replacement(
    bindings: &mut Vec<ColumnBinding>,
    expressions: &mut Vec<Expression>,
    binding: ColumnBinding,
    expression: Expression,
) -> bool {
    if let Some(index) = find_binding_index(bindings, binding) {
        return expressions[index].equals(&expression);
    }
    bindings.push(binding);
    expressions.push(expression);
    true
}

/// Applies the resolved replacements of `graph` across `root`, but for the subtree of
/// `stop_operator` (a `ColumnBindingReplacer` built from the graph).
fn apply_graph(
    root: &mut LogicalOperator,
    graph: &BindingReplacementGraph,
    stop_operator: Option<u64>,
) -> Result<()> {
    let mut replacer = ColumnBindingReplacer::default();
    graph.add_to(&mut replacer)?;
    replacer.build_index();
    replacer.stop_operator = stop_operator;
    replacer.visit_operator(root, None);
    Ok(())
}

/// `IS NOT NULL` of `child`.
fn is_not_null(child: Expression) -> Expression {
    Expression::operator(
        ExpressionType::OperatorIsNotNull,
        LogicalType::BOOLEAN,
        vec![child],
    )
}

/// A filter with `expressions` over `child`.
fn filter_over(expressions: Vec<Expression>, child: LogicalOperator) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::Filter {
        projection_map: Vec::new(),
    })
    .with_expressions(expressions)
    .with_children(vec![child])
}

// ---------------------------------------------------------------------------------------
// Generated dedup references
// ---------------------------------------------------------------------------------------

/// A reference to a generated dedup CTE, possibly below filters and projections, with
/// what its outputs and filters are in terms of the reference's own columns (DuckDB's
/// `GeneratedDedupRef`).
#[derive(Debug)]
struct GeneratedDedupRef {
    /// The table index of the `CTE_REF`.
    cte_ref_table_index: u64,
    /// The CTE the reference reads.
    cte_ref_cte_index: u64,
    cte_ref_chunk_types: Vec<LogicalType>,
    output_bindings: Vec<ColumnBinding>,
    output_expressions: Vec<Expression>,
    filters: Vec<Expression>,
    has_projection: bool,
}

/// The dedup reference at `op`, if `op` is a reference to a CTE `is_generated` accepts
/// below filters (and projections if `allow_projection`) (the `GetGeneratedDedupRef` of
/// both eliminators).
fn get_generated_dedup_ref(
    op: &LogicalOperator,
    is_generated: &dyn Fn(u64) -> bool,
    collect_filters: bool,
    allow_projection: bool,
) -> Option<GeneratedDedupRef> {
    match &op.kind {
        LogicalKind::CteRef {
            table_index,
            cte_index,
            chunk_types,
            ..
        } => {
            if !is_generated(*cte_index) {
                return None;
            }
            let output_bindings = op.column_bindings();
            let output_expressions = output_bindings
                .iter()
                .zip(chunk_types)
                .map(|(binding, ty)| Expression::column_ref("", ty.clone(), *binding, 0))
                .collect();
            Some(GeneratedDedupRef {
                cte_ref_table_index: *table_index,
                cte_ref_cte_index: *cte_index,
                cte_ref_chunk_types: chunk_types.clone(),
                output_bindings,
                output_expressions,
                filters: Vec::new(),
                has_projection: false,
            })
        }
        LogicalKind::Filter { projection_map } => {
            if !projection_map.is_empty() || op.children.len() != 1 {
                return None;
            }
            let mut result =
                get_generated_dedup_ref(&op.children[0], is_generated, collect_filters, allow_projection)?;
            if collect_filters {
                for expression in &op.expressions {
                    let mut filter = expression.copy();
                    replace_expression_bindings(
                        &mut filter,
                        &result.output_bindings,
                        &result.output_expressions,
                    );
                    result.filters.push(filter);
                }
            }
            Some(result)
        }
        LogicalKind::Projection { .. } if allow_projection => {
            if op.children.len() != 1 {
                return None;
            }
            let mut result =
                get_generated_dedup_ref(&op.children[0], is_generated, collect_filters, allow_projection)?;
            let child_bindings = std::mem::take(&mut result.output_bindings);
            let child_expressions = std::mem::take(&mut result.output_expressions);
            result.output_bindings = op.column_bindings();
            result.output_expressions = op
                .expressions
                .iter()
                .map(|expression| {
                    let mut rewritten = expression.copy();
                    replace_expression_bindings(&mut rewritten, &child_bindings, &child_expressions);
                    rewritten
                })
                .collect();
            result.has_projection = true;
            Some(result)
        }
        _ => None,
    }
}

/// Removes or reduces the joins of a delim join's right side with references to the
/// join's dedup CTE that only restrict the right side to the correlation domain (DuckDB's
/// `GeneratedDedupRefEliminator`).
struct GeneratedDedupRefEliminator<'a> {
    binder: &'a Binder,
    /// The path of the delim join (DuckDB's `delim_join_op`).
    delim_join_path: Vec<usize>,
    dedup_cte_index: u64,
    dedup_ref_count: usize,
    preserve_evidence_side: bool,
    preserve_nested_evidence_side: bool,
}

/// What removing or reducing a join with a dedup reference replaces (shared by the
/// rewrites of [`GeneratedDedupRefEliminator`]).
struct DedupJoinAnalysis {
    replacement_bindings: BindingReplacementGraph,
    covered_dedup_bindings: Vec<ColumnBinding>,
    base_replacement_bindings: Vec<ColumnBinding>,
    base_replacement_expressions: Vec<Expression>,
}

impl DedupJoinAnalysis {
    fn new() -> Self {
        Self {
            replacement_bindings: BindingReplacementGraph::default(),
            covered_dedup_bindings: Vec::new(),
            base_replacement_bindings: Vec::new(),
            base_replacement_expressions: Vec::new(),
        }
    }

    /// Records that `generated_index`'s output of `dedup_ref` equals `other_side`; false if
    /// that conflicts (the body shared by the condition loops of `PreserveJoinAsSemi`,
    /// `PreserveFilterCrossProductAsSemi` and `RemoveJoin`).
    fn add_equality(
        &mut self,
        dedup_ref: &GeneratedDedupRef,
        generated_index: usize,
        other_side: &Expression,
        with_type: bool,
    ) -> Result<bool> {
        let generated_binding = dedup_ref.output_bindings[generated_index];
        let generated_expression = &dedup_ref.output_expressions[generated_index];
        let Some(other_binding) = get_bound_column_ref_binding(other_side) else {
            return Ok(false);
        };
        if !self.replacement_bindings.try_add(&ReplacementBinding {
            old_binding: generated_binding,
            new_binding: other_binding,
            new_type: with_type.then(|| generated_expression.return_type.clone()),
        })? {
            return Ok(false);
        }
        if let Some(base_binding) = get_bound_column_ref_binding(generated_expression)
            && base_binding.table_index == dedup_ref.cte_ref_table_index
        {
            if !self
                .replacement_bindings
                .try_add(&ReplacementBinding::new(base_binding, other_binding))?
            {
                return Ok(false);
            }
            self.covered_dedup_bindings.push(base_binding);
            self.base_replacement_bindings.push(base_binding);
            self.base_replacement_expressions.push(other_side.copy());
        }
        Ok(true)
    }
}

impl GeneratedDedupRefEliminator<'_> {
    fn is_dedup_cte(&self, cte_index: u64) -> bool {
        cte_index == self.dedup_cte_index
    }

    fn get_generated_dedup_ref(
        &self,
        op: &LogicalOperator,
        collect_filters: bool,
        allow_projection: bool,
    ) -> Option<GeneratedDedupRef> {
        get_generated_dedup_ref(
            op,
            &|cte_index| self.is_dedup_cte(cte_index),
            collect_filters,
            allow_projection,
        )
    }

    /// DuckDB's `ExpressionReferencesGeneratedDedupRef`.
    fn expression_references_generated_dedup_ref(
        expression: &Expression,
        dedup_ref: &GeneratedDedupRef,
    ) -> bool {
        let mut found = false;
        visit_column_refs(expression, &mut |column| {
            if column.depth == 0 && column.binding.table_index == dedup_ref.cte_ref_table_index {
                found = true;
            }
        });
        found
    }

    /// DuckDB's `CoversAllDedupColumns`.
    fn covers_all_dedup_columns(dedup_ref: &GeneratedDedupRef, bindings: &[ColumnBinding]) -> bool {
        let cte_bindings =
            generate_column_bindings(dedup_ref.cte_ref_table_index, dedup_ref.cte_ref_chunk_types.len());
        covers_all_bindings(&cte_bindings, bindings)
    }

    /// DuckDB's `FindGeneratedOutputBinding`.
    fn find_generated_output_binding(
        expression: &Expression,
        dedup_ref: &GeneratedDedupRef,
    ) -> Option<usize> {
        find_binding_index(
            &dedup_ref.output_bindings,
            get_bound_column_ref_binding(expression)?,
        )
    }

    /// DuckDB's `ExpressionReferencesGeneratedSide`.
    fn expression_references_generated_side(expression: &Expression, dedup_ref: &GeneratedDedupRef) -> bool {
        if Self::expression_references_generated_dedup_ref(expression, dedup_ref) {
            return true;
        }
        expression_references_binding(expression, &dedup_ref.output_bindings)
    }

    /// DuckDB's `FilterIsGeneratedDedupCrossProduct`.
    fn filter_is_generated_dedup_cross_product(&self, op: &LogicalOperator) -> bool {
        if !is_filter_without_projection_map(op) || op.children.len() != 1 {
            return false;
        }
        let cross_product = &op.children[0];
        cross_product.operator_type() == LogicalOperatorType::LogicalCrossProduct
            && cross_product.children.len() == 2
            && (self
                .get_generated_dedup_ref(&cross_product.children[0], false, false)
                .is_some()
                || self
                    .get_generated_dedup_ref(&cross_product.children[1], false, false)
                    .is_some())
    }

    /// DuckDB's `RewriteSubtree`.
    fn rewrite_subtree(
        &self,
        root: &mut LogicalOperator,
        path: &[usize],
        preserve_selected_domain: bool,
        replacements: &mut BindingReplacementGraph,
        under_aggregate: bool,
        under_evidence_side: bool,
    ) -> Result<bool> {
        let op = at(root, path);
        if is_delim_join(op) {
            if op.children.is_empty() {
                return Ok(false);
            }
            return self.rewrite_subtree(
                root,
                &child_path(path, 0),
                preserve_selected_domain,
                replacements,
                under_aggregate,
                under_evidence_side,
            );
        }

        let mut rewritten = false;
        let child_under_aggregate =
            under_aggregate || op.operator_type() == LogicalOperatorType::LogicalAggregateAndGroupBy;
        let child_count = op.children.len();
        for child_index in 0..child_count {
            let old_child_bindings = at(root, path).children[child_index].column_bindings();
            let mut child_replacements = BindingReplacementGraph::default();
            let rewrote_child = roastedduck_common::stack::grow(|| {
                self.rewrite_subtree(
                    root,
                    &child_path(path, child_index),
                    preserve_selected_domain,
                    &mut child_replacements,
                    child_under_aggregate,
                    under_evidence_side,
                )
            })?;
            if rewrote_child {
                let op = at_mut(root, path);
                ColumnBindingRewrite::apply_to_child(
                    op,
                    child_index,
                    old_child_bindings,
                    &child_replacements,
                    Some(self.binder),
                )?;
                replacements.merge(
                    &child_replacements.scoped_to_boundary(&op.children[child_index].column_bindings())?,
                )?;
                rewritten = true;
            }
        }

        let op = at(root, path);
        let filter_cross_product = if is_comparison_join(op)
            && (self
                .get_generated_dedup_ref(&op.children[0], false, true)
                .is_some()
                || self
                    .get_generated_dedup_ref(&op.children[1], false, true)
                    .is_some())
        {
            false
        } else if self.filter_is_generated_dedup_cross_product(op) {
            true
        } else {
            return Ok(rewritten);
        };

        let mut local_replacements = BindingReplacementGraph::default();
        let local_rewrite = if preserve_selected_domain && (under_aggregate || under_evidence_side) {
            // This join is a semijoin reduction for a grouped RHS or an existence-check evidence
            // side. Removing it is valid, but can turn a selective correlated subquery into a
            // global aggregate or full evidence scan.
            if filter_cross_product {
                self.preserve_filter_cross_product_as_semi(root, path, &mut local_replacements)?
            } else {
                self.preserve_join_as_semi(root, path, &mut local_replacements)?
            }
        } else if filter_cross_product {
            self.remove_filter_cross_product(root, path, &mut local_replacements)?
        } else {
            self.remove_join(root, path, &mut local_replacements)?
        };
        if local_rewrite {
            replacements.merge(&local_replacements)?;
        }
        Ok(rewritten || local_rewrite)
    }

    /// DuckDB's `CountGeneratedDedupRefs`.
    fn count_generated_dedup_refs(&self, op: &LogicalOperator) -> usize {
        if is_delim_join(op) {
            return op
                .children
                .first()
                .map_or(0, |child| self.count_generated_dedup_refs(child));
        }
        let own = usize::from(
            matches!(&op.kind, LogicalKind::CteRef { cte_index, .. } if *cte_index == self.dedup_cte_index),
        );
        own + roastedduck_common::stack::grow(|| {
            op.children
                .iter()
                .map(|child| self.count_generated_dedup_refs(child))
                .sum::<usize>()
        })
    }

    /// Moves the inequalities of a join with the only dedup reference into the delim join's
    /// conditions, which then check them against the left side directly (DuckDB's
    /// `RemoveInequalityJoinConditions`). `target_path` is the join or filter being removed.
    fn remove_inequality_join_conditions(
        &self,
        root: &mut LogicalOperator,
        target_path: &[usize],
        join_conditions: &[JoinCondition],
        dedup_index: usize,
    ) -> Result<bool> {
        let delim_op = at(root, &self.delim_join_path);
        let Some(delim_join) = comparison_join(delim_op) else {
            return Ok(false);
        };
        let delim_conditions = &delim_join.conditions;
        if self.dedup_ref_count != 1 || delim_conditions.len() != join_conditions.len() {
            return Ok(false);
        }
        if !matches!(
            delim_join.join_type,
            JoinType::Anti | JoinType::Mark | JoinType::Semi | JoinType::Single
        ) {
            return Ok(false);
        }
        if matches!(delim_join.join_type, JoinType::Single | JoinType::Mark)
            && !join_conditions.iter().any(is_equality_join_condition)
        {
            return Ok(false);
        }
        let nullability = NotNullExpressionAnalyzer::new(Some(root)).with_context(&self.binder.context);

        let mut traced_bindings = Vec::with_capacity(delim_conditions.len());
        for condition in delim_conditions {
            let ExpressionKind::ColumnRef(column) = &condition.right.kind else {
                return Ok(false);
            };
            traced_bindings.push(column.binding);
        }

        // Walk from the delim join's right child down to the target through projections
        // and filters.
        let right_path = child_path(&self.delim_join_path, 1);
        if !target_path.starts_with(&right_path) {
            return Ok(false);
        }
        let mut current = &delim_op.children[1];
        for &step in &target_path[right_path.len()..] {
            if current.children.len() != 1 {
                return Ok(false);
            }
            match current.operator_type() {
                LogicalOperatorType::LogicalProjection => {
                    if !find_and_replace_bindings(&mut traced_bindings, current) {
                        return Ok(false);
                    }
                }
                LogicalOperatorType::LogicalFilter => {}
                _ => return Ok(false),
            }
            current = &current.children[step];
        }

        let mut rewritten_conditions: Vec<JoinCondition> = delim_conditions
            .iter()
            .map(|condition| JoinCondition {
                left: condition.left.copy(),
                right: condition.right.copy(),
                comparison: condition.comparison,
            })
            .collect();
        let mut found_all = true;
        for (condition_index, delim_condition) in delim_conditions.iter().enumerate() {
            let traced_binding = traced_bindings[condition_index];
            let mut found = false;
            for join_condition in join_conditions {
                let dedup_side = if dedup_index == 0 {
                    &join_condition.left
                } else {
                    &join_condition.right
                };
                let ExpressionKind::ColumnRef(column) = &dedup_side.kind else {
                    continue;
                };
                if column.binding != traced_binding {
                    continue;
                }
                let mut join_comparison = join_condition.comparison;
                let original_join_comparison = join_condition.comparison;
                // DISTINCT FROM changes regular inequality semantics when the MARK probe key
                // can be NULL.
                if delim_join.join_type == JoinType::Mark
                    && original_join_comparison == ExpressionType::CompareNotequal
                    && !nullability.is_not_null(&delim_op.children[0], &delim_condition.left)
                {
                    return Ok(false);
                }
                if matches!(
                    delim_condition.comparison,
                    ExpressionType::CompareDistinctFrom | ExpressionType::CompareNotDistinctFrom
                ) {
                    match join_comparison {
                        ExpressionType::CompareEqual => {
                            join_comparison = ExpressionType::CompareNotDistinctFrom;
                        }
                        ExpressionType::CompareNotequal => {
                            join_comparison = ExpressionType::CompareDistinctFrom;
                        }
                        ExpressionType::CompareDistinctFrom | ExpressionType::CompareNotDistinctFrom => {}
                        _ => {
                            found = false;
                            break;
                        }
                    }
                }
                rewritten_conditions[condition_index] = JoinCondition {
                    left: delim_condition.left.copy(),
                    right: delim_condition.right.copy(),
                    comparison: flip_comparison(join_comparison)?,
                };
                if delim_join.join_type != JoinType::Mark
                    && !matches!(
                        original_join_comparison,
                        ExpressionType::CompareDistinctFrom | ExpressionType::CompareNotDistinctFrom
                    )
                {
                    let condition = &mut rewritten_conditions[condition_index];
                    condition.comparison = match condition.comparison {
                        ExpressionType::CompareDistinctFrom => ExpressionType::CompareNotequal,
                        ExpressionType::CompareNotDistinctFrom => ExpressionType::CompareEqual,
                        other => other,
                    };
                }
                found = true;
                break;
            }
            found_all = found_all && found;
        }
        if !found_all {
            return Ok(false);
        }
        comparison_join_mut(at_mut(root, &self.delim_join_path))?.conditions = rewritten_conditions;
        Ok(true)
    }

    /// Generated outputs in terms of the other side, or `None` if one still reads the
    /// generated side (the `generated_output_replacements` loops).
    fn generated_output_replacements(
        dedup_ref: &GeneratedDedupRef,
        analysis: &DedupJoinAnalysis,
    ) -> Option<Vec<Expression>> {
        let mut result = Vec::with_capacity(dedup_ref.output_expressions.len());
        for expression in &dedup_ref.output_expressions {
            let mut rewritten = expression.copy();
            replace_expression_bindings(
                &mut rewritten,
                &analysis.base_replacement_bindings,
                &analysis.base_replacement_expressions,
            );
            if Self::expression_references_generated_side(&rewritten, dedup_ref) {
                return None;
            }
            result.push(rewritten);
        }
        Some(result)
    }

    /// Applies a completed rewrite of the join at `path` across the plan: the binding
    /// replacements, then the generated outputs (shared by DuckDB's rewrites).
    fn finish_rewrite(
        root: &mut LogicalOperator,
        replacements: &mut BindingReplacementGraph,
        replacement_bindings: &BindingReplacementGraph,
        output_bindings: &[ColumnBinding],
        generated_output_replacements: &[Expression],
        stop_operator: Option<u64>,
    ) -> Result<()> {
        apply_graph(root, replacement_bindings, stop_operator)?;
        replace_operator_bindings(
            root,
            output_bindings,
            generated_output_replacements,
            stop_operator,
        );
        replacements.merge(replacement_bindings)?;
        merge_binding_expression_replacements(replacements, output_bindings, generated_output_replacements)
    }

    /// Turns an INNER or SEMI join with a dedup reference into a SEMI join that keeps the
    /// selected domain (DuckDB's `PreserveJoinAsSemi`).
    fn preserve_join_as_semi(
        &self,
        root: &mut LogicalOperator,
        path: &[usize],
        replacements: &mut BindingReplacementGraph,
    ) -> Result<bool> {
        let join_op = at(root, path);
        let Some(join) = comparison_join(join_op) else {
            return Ok(false);
        };
        if !matches!(join.join_type, JoinType::Inner | JoinType::Semi) || has_projection_map(join_op) {
            return Ok(false);
        }
        let left_is_generated = self
            .get_generated_dedup_ref(&join_op.children[0], false, true)
            .is_some();
        let right_is_generated = self
            .get_generated_dedup_ref(&join_op.children[1], false, true)
            .is_some();
        if left_is_generated == right_is_generated {
            return Ok(false);
        }
        let dedup_index = usize::from(!left_is_generated);
        if join.join_type == JoinType::Semi && dedup_index == 0 {
            return Ok(false);
        }
        let Some(dedup_ref) = self.get_generated_dedup_ref(&join_op.children[dedup_index], false, true)
        else {
            return Ok(false);
        };

        let mut analysis = DedupJoinAnalysis::new();
        let mut semi_conditions = Vec::with_capacity(join.conditions.len());
        for condition in &join.conditions {
            if !is_equality_join_condition(condition) {
                return Ok(false);
            }
            let left_generated = Self::find_generated_output_binding(&condition.left, &dedup_ref);
            let right_generated = Self::find_generated_output_binding(&condition.right, &dedup_ref);
            if left_generated.is_some() == right_generated.is_some() {
                return Ok(false);
            }
            let generated_index = left_generated.or(right_generated).unwrap_or_default();
            let (generated_side, other_side) = if left_generated.is_some() {
                (&condition.left, &condition.right)
            } else {
                (&condition.right, &condition.left)
            };
            if !analysis.add_equality(&dedup_ref, generated_index, other_side, true)? {
                return Ok(false);
            }
            let comparison = if left_generated.is_some() {
                flip_comparison(condition.comparison)?
            } else {
                condition.comparison
            };
            semi_conditions.push(JoinCondition {
                left: other_side.copy(),
                right: generated_side.copy(),
                comparison,
            });
        }
        if !Self::covers_all_dedup_columns(&dedup_ref, &analysis.covered_dedup_bindings) {
            return Ok(false);
        }
        let Some(generated_output_replacements) = Self::generated_output_replacements(&dedup_ref, &analysis)
        else {
            return Ok(false);
        };

        let join_op = at_mut(root, path);
        if dedup_index == 0 {
            join_op.children.swap(0, 1);
        }
        {
            let join = comparison_join_mut(join_op)?;
            join.join_type = JoinType::Semi;
            join.conditions = semi_conditions;
            join.left_projection_map.clear();
            join.right_projection_map.clear();
        }
        join_op.resolve_operator_types()?;
        let stop_operator = Some(join_op.node_id());
        Self::finish_rewrite(
            root,
            replacements,
            &analysis.replacement_bindings,
            &dedup_ref.output_bindings,
            &generated_output_replacements,
            stop_operator,
        )?;
        Ok(true)
    }

    /// Turns a filter over a cross product with a dedup reference into a SEMI join that
    /// keeps the selected domain (DuckDB's `PreserveFilterCrossProductAsSemi`).
    fn preserve_filter_cross_product_as_semi(
        &self,
        root: &mut LogicalOperator,
        path: &[usize],
        replacements: &mut BindingReplacementGraph,
    ) -> Result<bool> {
        {
            let filter = at(root, path);
            if has_projection_map(filter)
                || filter.children.len() != 1
                || filter.children[0].operator_type() != LogicalOperatorType::LogicalCrossProduct
                || filter.children[0].children.len() != 2
            {
                return Ok(false);
            }
        }
        let dedup_index = usize::from(
            self.get_generated_dedup_ref(&at(root, path).children[0].children[0], false, true)
                .is_none(),
        );
        let Some(dedup_ref) =
            self.get_generated_dedup_ref(&at(root, path).children[0].children[dedup_index], false, true)
        else {
            return Ok(false);
        };

        // DuckDB splits the filter's predicates in place, before deciding.
        crate::operator::split_predicates(&mut at_mut(root, path).expressions);
        let filter = at(root, path);
        let mut consumed = vec![false; filter.expressions.len()];
        let mut analysis = DedupJoinAnalysis::new();
        let mut semi_conditions = Vec::new();
        for (expression_index, expression) in filter.expressions.iter().enumerate() {
            if !is_equality_comparison(expression.expression_type) {
                continue;
            }
            let Some((left, right)) = comparison_sides(expression) else {
                continue;
            };
            let left_generated = Self::find_generated_output_binding(left, &dedup_ref);
            let right_generated = Self::find_generated_output_binding(right, &dedup_ref);
            if left_generated.is_some() == right_generated.is_some() {
                continue;
            }
            let generated_index = left_generated.or(right_generated).unwrap_or_default();
            let (generated_side, other_side) = if left_generated.is_some() {
                (left, right)
            } else {
                (right, left)
            };
            if !analysis.add_equality(&dedup_ref, generated_index, other_side, true)? {
                return Ok(false);
            }
            let comparison = if left_generated.is_some() {
                flip_comparison(expression.expression_type)?
            } else {
                expression.expression_type
            };
            semi_conditions.push(JoinCondition {
                left: other_side.copy(),
                right: generated_side.copy(),
                comparison,
            });
            consumed[expression_index] = true;
        }
        if semi_conditions.is_empty()
            || !Self::covers_all_dedup_columns(&dedup_ref, &analysis.covered_dedup_bindings)
        {
            return Ok(false);
        }
        if filter
            .expressions
            .iter()
            .zip(&consumed)
            .any(|(expression, consumed)| {
                !consumed && Self::expression_references_generated_side(expression, &dedup_ref)
            })
        {
            return Ok(false);
        }
        let Some(generated_output_replacements) = Self::generated_output_replacements(&dedup_ref, &analysis)
        else {
            return Ok(false);
        };

        let filter_op = at_mut(root, path);
        let mut cross_product = take(&mut filter_op.children[0]);
        let dedup_side = take(&mut cross_product.children[dedup_index]);
        let other_side = take(&mut cross_product.children[1 - dedup_index]);
        let mut semi_join = crate::operator::LogicalComparisonJoin::new(
            JoinType::Semi,
            LogicalOperatorType::LogicalComparisonJoin,
        );
        semi_join.conditions = semi_conditions;
        let mut replacement_op = LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(semi_join)))
            .with_children(vec![other_side, dedup_side]);
        replacement_op.resolve_operator_types()?;
        let expressions = std::mem::take(&mut filter_op.expressions);
        for (expression, consumed) in expressions.into_iter().zip(consumed) {
            if !consumed {
                add_filter_to_operator(&mut replacement_op, expression);
            }
        }
        *filter_op = replacement_op;
        let stop_operator = Some(filter_op.node_id());
        Self::finish_rewrite(
            root,
            replacements,
            &analysis.replacement_bindings,
            &dedup_ref.output_bindings,
            &generated_output_replacements,
            stop_operator,
        )?;
        Ok(true)
    }

    /// Replaces an INNER or SEMI join with a dedup reference by its other side, its
    /// conditions becoming filters (DuckDB's `RemoveJoin`).
    fn remove_join(
        &self,
        root: &mut LogicalOperator,
        path: &[usize],
        replacements: &mut BindingReplacementGraph,
    ) -> Result<bool> {
        let join_op = at(root, path);
        let Some(join) = comparison_join(join_op) else {
            return Ok(false);
        };
        if !matches!(join.join_type, JoinType::Inner | JoinType::Semi) {
            return Ok(false);
        }
        let left_is_generated = self
            .get_generated_dedup_ref(&join_op.children[0], false, true)
            .is_some();
        let right_is_generated = self
            .get_generated_dedup_ref(&join_op.children[1], false, true)
            .is_some();
        if left_is_generated == right_is_generated {
            return Ok(false);
        }
        let dedup_index = usize::from(!left_is_generated);
        let Some(mut dedup_ref) = self.get_generated_dedup_ref(&join_op.children[dedup_index], true, true)
        else {
            return Ok(false);
        };

        let mut analysis = DedupJoinAnalysis::new();
        let mut all_equality_conditions = true;
        let mut join_filter_expressions = Vec::new();
        let mut not_null_filter_expressions = Vec::new();
        for condition in &join.conditions {
            all_equality_conditions = all_equality_conditions && is_equality_join_condition(condition);
            let left_generated = Self::find_generated_output_binding(&condition.left, &dedup_ref);
            let right_generated = Self::find_generated_output_binding(&condition.right, &dedup_ref);
            if left_generated.is_some() == right_generated.is_some() {
                return Ok(false);
            }
            let generated_index = left_generated.or(right_generated).unwrap_or_default();
            let other_side = if left_generated.is_some() {
                &condition.right
            } else {
                &condition.left
            };
            if !analysis.add_equality(&dedup_ref, generated_index, other_side, true)? {
                return Ok(false);
            }
            join_filter_expressions.push(Expression::comparison(
                condition.comparison,
                condition.left.copy(),
                condition.right.copy(),
            ));
            if !matches!(
                condition.comparison,
                ExpressionType::CompareNotDistinctFrom | ExpressionType::CompareDistinctFrom
            ) {
                not_null_filter_expressions.push(is_not_null(other_side.copy()));
            }
        }
        if !Self::covers_all_dedup_columns(&dedup_ref, &analysis.covered_dedup_bindings) {
            return Ok(false);
        }
        let Some(generated_output_replacements) = Self::generated_output_replacements(&dedup_ref, &analysis)
        else {
            return Ok(false);
        };

        let mut filter_expressions = Vec::new();
        if all_equality_conditions {
            for mut expression in std::mem::take(&mut dedup_ref.filters) {
                replace_expression_bindings(
                    &mut expression,
                    &analysis.base_replacement_bindings,
                    &analysis.base_replacement_expressions,
                );
                if Self::expression_references_generated_side(&expression, &dedup_ref) {
                    return Ok(false);
                }
                filter_expressions.push(expression);
            }
            for mut expression in join_filter_expressions {
                replace_expression_bindings(
                    &mut expression,
                    &dedup_ref.output_bindings,
                    &generated_output_replacements,
                );
                replace_expression_bindings(
                    &mut expression,
                    &analysis.base_replacement_bindings,
                    &analysis.base_replacement_expressions,
                );
                if Self::expression_references_generated_side(&expression, &dedup_ref) {
                    return Ok(false);
                }
                if is_tautological_not_distinct_comparison(&expression) {
                    continue;
                }
                filter_expressions.push(expression);
            }
        } else {
            let conditions = join.conditions.clone();
            if dedup_ref.has_projection
                || !self.remove_inequality_join_conditions(root, path, &conditions, dedup_index)?
            {
                return Ok(false);
            }
            filter_expressions = std::mem::take(&mut dedup_ref.filters);
            filter_expressions.extend(not_null_filter_expressions);
        }

        let join_op = at_mut(root, path);
        let mut replacement_op = take(&mut join_op.children[1 - dedup_index]);
        if !filter_expressions.is_empty() {
            replacement_op = filter_over(filter_expressions, replacement_op);
        }
        *join_op = replacement_op;
        Self::finish_rewrite(
            root,
            replacements,
            &analysis.replacement_bindings,
            &dedup_ref.output_bindings,
            &generated_output_replacements,
            None,
        )?;
        Ok(true)
    }

    /// Replaces a filter over a cross product with a dedup reference by the other side of
    /// the product, the comparisons with the reference becoming filters (DuckDB's
    /// `RemoveFilterCrossProduct`).
    fn remove_filter_cross_product(
        &self,
        root: &mut LogicalOperator,
        path: &[usize],
        replacements: &mut BindingReplacementGraph,
    ) -> Result<bool> {
        let dedup_index = usize::from(
            self.get_generated_dedup_ref(&at(root, path).children[0].children[0], false, false)
                .is_none(),
        );
        let Some(mut dedup_ref) =
            self.get_generated_dedup_ref(&at(root, path).children[0].children[dedup_index], true, false)
        else {
            return Ok(false);
        };
        let mut generated_filter_expressions = std::mem::take(&mut dedup_ref.filters);

        crate::operator::split_predicates(&mut at_mut(root, path).expressions);
        let filter = at(root, path);
        let mut consumed = vec![false; filter.expressions.len()];
        let mut join_conditions = Vec::new();
        let mut replacement_bindings = BindingReplacementGraph::default();
        let mut all_equality_conditions = true;
        let mut covered_dedup_bindings = Vec::new();
        for (expression_index, expression) in filter.expressions.iter().enumerate() {
            let Some((left, right)) = comparison_sides(expression) else {
                continue;
            };
            let (ExpressionKind::ColumnRef(left_column), ExpressionKind::ColumnRef(right_column)) =
                (&left.kind, &right.kind)
            else {
                continue;
            };
            let left_dedup = left_column.binding.table_index == dedup_ref.cte_ref_table_index;
            let right_dedup = right_column.binding.table_index == dedup_ref.cte_ref_table_index;
            if left_dedup == right_dedup {
                continue;
            }
            let comparison_type = expression.expression_type;
            let (dedup_column, other_column, other_expression) = if left_dedup {
                (left_column, right_column, right)
            } else {
                (right_column, left_column, left)
            };
            if !replacement_bindings.try_add(&ReplacementBinding::new(
                dedup_column.binding,
                other_column.binding,
            ))? {
                return Ok(false);
            }
            covered_dedup_bindings.push(dedup_column.binding);
            // The condition with the dedup side on side `dedup_index`.
            let condition = if left_dedup == (dedup_index == 0) {
                JoinCondition {
                    left: left.copy(),
                    right: right.copy(),
                    comparison: comparison_type,
                }
            } else {
                JoinCondition {
                    left: right.copy(),
                    right: left.copy(),
                    comparison: flip_comparison(comparison_type)?,
                }
            };
            if !matches!(
                comparison_type,
                ExpressionType::CompareNotDistinctFrom | ExpressionType::CompareDistinctFrom
            ) {
                generated_filter_expressions.push(is_not_null(other_expression.copy()));
            }
            all_equality_conditions = all_equality_conditions && is_equality_join_condition(&condition);
            join_conditions.push(condition);
            consumed[expression_index] = true;
        }
        if join_conditions.len() != dedup_ref.cte_ref_chunk_types.len()
            || !Self::covers_all_dedup_columns(&dedup_ref, &covered_dedup_bindings)
        {
            return Ok(false);
        }
        if filter
            .expressions
            .iter()
            .zip(&consumed)
            .any(|(expression, consumed)| {
                !consumed && Self::expression_references_generated_dedup_ref(expression, &dedup_ref)
            })
        {
            return Ok(false);
        }
        if !all_equality_conditions
            && !self.remove_inequality_join_conditions(root, path, &join_conditions, dedup_index)?
        {
            return Ok(false);
        }

        let filter_op = at_mut(root, path);
        let mut cross_product = take(&mut filter_op.children[0]);
        let mut replacement_op = take(&mut cross_product.children[1 - dedup_index]);
        let expressions = std::mem::take(&mut filter_op.expressions);
        for (expression, consumed) in expressions.into_iter().zip(consumed) {
            if !consumed {
                generated_filter_expressions.push(expression);
            }
        }
        if !generated_filter_expressions.is_empty() {
            replacement_op = filter_over(generated_filter_expressions, replacement_op);
        }
        *filter_op = replacement_op;
        apply_graph(root, &replacement_bindings, None)?;
        replacements.merge(&replacement_bindings)?;
        Ok(true)
    }

    /// DuckDB's `Remove`: rewrites the delim join's right side, returns the dedup
    /// references left.
    fn remove(&mut self, root: &mut LogicalOperator) -> Result<usize> {
        let delim_op = at(root, &self.delim_join_path);
        let Some(delim_join) = comparison_join(delim_op) else {
            return Err(Error::internal("delim join CTE rewriter: expected a delim join"));
        };
        let marker_indexes = BTreeSet::new();
        let preserve_selected_domain = has_delimiter_domain_selection(
            &delim_op.children[0],
            &marker_indexes,
            false,
            &delim_join.duplicate_eliminated_columns,
        );
        let selected_evidence_side = preserve_selected_domain
            && self.preserve_evidence_side
            && has_evidence_side(delim_join.join_type)
            && (!contains_subquery_join(&delim_op.children[0])
                || (self.preserve_nested_evidence_side && has_single_equality_join_condition(delim_op)));
        let old_right_bindings = delim_op.children[1].column_bindings();
        let mut right_replacements = BindingReplacementGraph::default();
        let right_path = child_path(&self.delim_join_path, 1);
        if self.rewrite_subtree(
            root,
            &right_path,
            preserve_selected_domain,
            &mut right_replacements,
            false,
            selected_evidence_side,
        )? {
            ColumnBindingRewrite::apply_to_child(
                at_mut(root, &self.delim_join_path),
                1,
                old_right_bindings,
                &right_replacements,
                Some(self.binder),
            )?;
        }
        self.dedup_ref_count = self.count_generated_dedup_refs(&at(root, &self.delim_join_path).children[1]);
        Ok(self.dedup_ref_count)
    }
}

// ---------------------------------------------------------------------------------------
// Generated domain joins
// ---------------------------------------------------------------------------------------

/// A reference to a CTE whose definition is a generated dedup reference, possibly below
/// filters and projections (DuckDB's `GeneratedDomainRef`).
#[derive(Debug)]
struct GeneratedDomainRef {
    source_bindings: Vec<ColumnBinding>,
    output_bindings: Vec<ColumnBinding>,
    output_expressions: Vec<Expression>,
    filters: Vec<Expression>,
    has_selection: bool,
}

/// The CTE (materialized or recursive) `cte_index` of the plan, in pre-order (DuckDB's
/// `CollectCTEs` and `FindCTE`).
fn find_cte(op: &LogicalOperator, cte_index: u64) -> Option<&LogicalOperator> {
    match &op.kind {
        LogicalKind::MaterializedCte { table_index, .. } | LogicalKind::RecursiveCte { table_index, .. }
            if *table_index == cte_index =>
        {
            return Some(op);
        }
        _ => {}
    }
    roastedduck_common::stack::grow(|| op.children.iter().find_map(|child| find_cte(child, cte_index)))
}

/// The indexes of the recursive CTEs of a plan.
fn collect_recursive_ctes(op: &LogicalOperator, recursive_ctes: &mut HashSet<u64>) {
    if let LogicalKind::RecursiveCte { table_index, .. } = &op.kind {
        recursive_ctes.insert(*table_index);
    }
    roastedduck_common::stack::grow(|| {
        for child in &op.children {
            collect_recursive_ctes(child, recursive_ctes);
        }
    });
}

/// Removes the joins between a generated dedup reference and the domain CTE it was
/// deduplicated from, across the whole plan (DuckDB's `GeneratedDomainJoinEliminator`).
struct GeneratedDomainJoinEliminator<'a> {
    binder: &'a Binder,
    generated_dedup_cte_indexes: &'a [u64],
    preserve_marker_indexes: &'a BTreeSet<u64>,
    /// Collected once: the rewrite asks for them at every join, and makes none itself.
    recursive_ctes: HashSet<u64>,
}

impl GeneratedDomainJoinEliminator<'_> {
    fn is_generated(&self, cte_index: u64) -> bool {
        self.generated_dedup_cte_indexes.contains(&cte_index)
    }

    fn get_generated_dedup_ref(
        &self,
        op: &LogicalOperator,
        collect_filters: bool,
        allow_projection: bool,
    ) -> Option<GeneratedDedupRef> {
        get_generated_dedup_ref(
            op,
            &|cte_index| self.is_generated(cte_index),
            collect_filters,
            allow_projection,
        )
    }

    /// DuckDB's `CTEHasSelection`.
    fn cte_has_selection(root: &LogicalOperator, cte_index: u64, seen_ctes: &mut Vec<u64>) -> bool {
        if seen_ctes.contains(&cte_index) {
            return false;
        }
        seen_ctes.push(cte_index);
        let Some(cte) = find_cte(root, cte_index) else {
            return false;
        };
        cte.children
            .first()
            .is_some_and(|definition| Self::operator_has_selection(root, definition, seen_ctes))
    }

    /// DuckDB's `OperatorHasSelection`.
    fn operator_has_selection(
        root: &LogicalOperator,
        op: &LogicalOperator,
        seen_ctes: &mut Vec<u64>,
    ) -> bool {
        if has_selection(op) {
            return true;
        }
        if let LogicalKind::CteRef { cte_index, .. } = &op.kind {
            return Self::cte_has_selection(root, *cte_index, seen_ctes);
        }
        roastedduck_common::stack::grow(|| {
            op.children
                .iter()
                .any(|child| Self::operator_has_selection(root, child, seen_ctes))
        })
    }

    /// DuckDB's `GeneratedDedupRefHasSelection`.
    fn generated_dedup_ref_has_selection(root: &LogicalOperator, dedup_ref: &GeneratedDedupRef) -> bool {
        let mut seen_ctes = Vec::new();
        Self::cte_has_selection(root, dedup_ref.cte_ref_cte_index, &mut seen_ctes)
    }

    /// The definition of a domain CTE when it is a generated dedup reference (DuckDB's
    /// `GetGeneratedDomainDefinition`).
    fn get_generated_domain_definition(&self, op: &LogicalOperator) -> Option<GeneratedDomainRef> {
        match &op.kind {
            LogicalKind::CteRef {
                cte_index,
                chunk_types,
                ..
            } => {
                if !self.is_generated(*cte_index) {
                    return None;
                }
                let source_bindings = op.column_bindings();
                let output_expressions = source_bindings
                    .iter()
                    .zip(chunk_types)
                    .map(|(binding, ty)| Expression::column_ref("", ty.clone(), *binding, 0))
                    .collect();
                Some(GeneratedDomainRef {
                    output_bindings: source_bindings.clone(),
                    source_bindings,
                    output_expressions,
                    filters: Vec::new(),
                    has_selection: false,
                })
            }
            LogicalKind::Filter { projection_map } => {
                if !projection_map.is_empty() || op.children.len() != 1 {
                    return None;
                }
                let mut result = self.get_generated_domain_definition(&op.children[0])?;
                for expression in &op.expressions {
                    let mut filter = expression.copy();
                    replace_expression_bindings(
                        &mut filter,
                        &result.output_bindings,
                        &result.output_expressions,
                    );
                    result.filters.push(filter);
                }
                Some(result)
            }
            LogicalKind::Projection { .. } => {
                if op.children.len() != 1 {
                    return None;
                }
                let mut result = self.get_generated_domain_definition(&op.children[0])?;
                Self::project_domain_ref(&mut result, op);
                Some(result)
            }
            _ => None,
        }
    }

    /// The outputs of `projection` in terms of the domain's source.
    fn project_domain_ref(result: &mut GeneratedDomainRef, projection: &LogicalOperator) {
        let child_bindings = std::mem::take(&mut result.output_bindings);
        let child_expressions = std::mem::take(&mut result.output_expressions);
        result.output_bindings = projection.column_bindings();
        result.output_expressions = projection
            .expressions
            .iter()
            .map(|expression| {
                let mut rewritten = expression.copy();
                replace_expression_bindings(&mut rewritten, &child_bindings, &child_expressions);
                rewritten
            })
            .collect();
    }

    /// A reference to a (non-generated, non-recursive) CTE whose definition is a generated
    /// dedup reference (DuckDB's `GetGeneratedDomainRef`).
    fn get_generated_domain_ref(
        &self,
        root: &LogicalOperator,
        op: &LogicalOperator,
        collect_filters: bool,
        allow_projection: bool,
    ) -> Option<GeneratedDomainRef> {
        match &op.kind {
            LogicalKind::CteRef {
                cte_index,
                chunk_types,
                ..
            } => {
                if self.is_generated(*cte_index) {
                    return None;
                }
                let cte = find_cte(root, *cte_index)?;
                let definition = cte.children.first()?;
                if matches!(cte.kind, LogicalKind::RecursiveCte { .. }) {
                    return None;
                }
                let mut result = self.get_generated_domain_definition(definition)?;
                if result.output_expressions.len() != chunk_types.len() {
                    return None;
                }
                result.output_bindings = op.column_bindings();
                let mut seen_ctes = Vec::new();
                result.has_selection = Self::cte_has_selection(root, *cte_index, &mut seen_ctes);
                Some(result)
            }
            LogicalKind::Filter { projection_map } => {
                if !projection_map.is_empty() || op.children.len() != 1 {
                    return None;
                }
                let mut result =
                    self.get_generated_domain_ref(root, &op.children[0], collect_filters, allow_projection)?;
                if collect_filters {
                    for expression in &op.expressions {
                        let mut filter = expression.copy();
                        replace_expression_bindings(
                            &mut filter,
                            &result.output_bindings,
                            &result.output_expressions,
                        );
                        result.filters.push(filter);
                    }
                }
                Some(result)
            }
            LogicalKind::Projection { .. } if allow_projection => {
                if op.children.len() != 1 {
                    return None;
                }
                let mut result =
                    self.get_generated_domain_ref(root, &op.children[0], collect_filters, allow_projection)?;
                Self::project_domain_ref(&mut result, op);
                Some(result)
            }
            _ => None,
        }
    }

    /// DuckDB's `FindOutputBinding`.
    fn find_output_binding(expression: &Expression, bindings: &[ColumnBinding]) -> Option<usize> {
        find_binding_index(bindings, get_bound_column_ref_binding(expression)?)
    }

    /// DuckDB's `ContainsRecursiveCTERef`.
    fn contains_recursive_cte_ref(&self, op: &LogicalOperator) -> bool {
        if let LogicalKind::CteRef { cte_index, .. } = &op.kind {
            return self.recursive_ctes.contains(cte_index);
        }
        roastedduck_common::stack::grow(|| {
            op.children
                .iter()
                .any(|child| self.contains_recursive_cte_ref(child))
        })
    }

    /// Replaces an INNER join (or a SEMI join into a generated reference) with a generated
    /// dedup reference by its other side (DuckDB's `RemoveGeneratedDedupJoin`).
    fn remove_generated_dedup_join(
        &self,
        root: &mut LogicalOperator,
        path: &[usize],
        replacements: &mut BindingReplacementGraph,
        under_aggregate: bool,
        under_evidence_side: bool,
    ) -> Result<bool> {
        let join_op = at(root, path);
        let Some(join) = comparison_join(join_op) else {
            return Ok(false);
        };
        if join.join_type != JoinType::Inner
            && (join.join_type != JoinType::Semi
                || self
                    .get_generated_dedup_ref(&join_op.children[1], false, true)
                    .is_none())
        {
            return Ok(false);
        }
        let left_is_generated = self
            .get_generated_dedup_ref(&join_op.children[0], false, true)
            .is_some();
        let right_is_generated = self
            .get_generated_dedup_ref(&join_op.children[1], false, true)
            .is_some();
        if left_is_generated == right_is_generated {
            return Ok(false);
        }
        let dedup_index = usize::from(!left_is_generated);
        if self.contains_recursive_cte_ref(&join_op.children[1 - dedup_index]) {
            return Ok(false);
        }
        let Some(mut dedup_ref) = self.get_generated_dedup_ref(&join_op.children[dedup_index], true, true)
        else {
            return Ok(false);
        };
        if (under_aggregate || under_evidence_side)
            && Self::generated_dedup_ref_has_selection(root, &dedup_ref)
        {
            // The first CTE rewrite can preserve selected domains below aggregates or
            // existence checks as regular joins. Do not substitute that selected generated
            // CTE away in the cleanup pass.
            return Ok(false);
        }

        let mut covered_dedup_bindings = Vec::new();
        let mut base_replacement_bindings = Vec::new();
        let mut base_replacement_expressions = Vec::new();
        let mut join_filter_expressions = Vec::new();
        let mut replacement_bindings = BindingReplacementGraph::default();
        for condition in &join.conditions {
            if !is_equality_join_condition(condition) {
                return Ok(false);
            }
            let left_generated = Self::find_output_binding(&condition.left, &dedup_ref.output_bindings);
            let right_generated = Self::find_output_binding(&condition.right, &dedup_ref.output_bindings);
            if left_generated.is_some() == right_generated.is_some() {
                return Ok(false);
            }
            let generated_index = left_generated.or(right_generated).unwrap_or_default();
            let generated_binding = dedup_ref.output_bindings[generated_index];
            let generated_expression = &dedup_ref.output_expressions[generated_index];
            let other_side = if left_generated.is_some() {
                &condition.right
            } else {
                &condition.left
            };
            let Some(other_binding) = get_bound_column_ref_binding(other_side) else {
                return Ok(false);
            };
            if !replacement_bindings.try_add(&ReplacementBinding::new(generated_binding, other_binding))? {
                return Ok(false);
            }
            if let Some(base_binding) = get_bound_column_ref_binding(generated_expression)
                && base_binding.table_index == dedup_ref.cte_ref_table_index
            {
                if !replacement_bindings.try_add(&ReplacementBinding::new(base_binding, other_binding))? {
                    return Ok(false);
                }
                covered_dedup_bindings.push(base_binding);
                if !add_expression_replacement(
                    &mut base_replacement_bindings,
                    &mut base_replacement_expressions,
                    base_binding,
                    other_side.copy(),
                ) {
                    return Ok(false);
                }
            }
            join_filter_expressions.push(Expression::comparison(
                condition.comparison,
                condition.left.copy(),
                condition.right.copy(),
            ));
        }

        let cte_bindings =
            generate_column_bindings(dedup_ref.cte_ref_table_index, dedup_ref.cte_ref_chunk_types.len());
        if !covers_all_bindings(&cte_bindings, &covered_dedup_bindings) {
            return Ok(false);
        }
        let references_generated = |expression: &Expression, dedup_ref: &GeneratedDedupRef| {
            expression_references_binding(expression, &dedup_ref.output_bindings)
                || expression_references_binding(expression, &cte_bindings)
        };
        let mut generated_output_replacements = Vec::with_capacity(dedup_ref.output_expressions.len());
        for expression in &dedup_ref.output_expressions {
            let mut rewritten = expression.copy();
            replace_expression_bindings(
                &mut rewritten,
                &base_replacement_bindings,
                &base_replacement_expressions,
            );
            if references_generated(&rewritten, &dedup_ref) {
                return Ok(false);
            }
            generated_output_replacements.push(rewritten);
        }
        let mut filter_expressions = Vec::new();
        for mut expression in std::mem::take(&mut dedup_ref.filters) {
            replace_expression_bindings(
                &mut expression,
                &base_replacement_bindings,
                &base_replacement_expressions,
            );
            if references_generated(&expression, &dedup_ref) {
                return Ok(false);
            }
            filter_expressions.push(expression);
        }
        for mut expression in join_filter_expressions {
            replace_expression_bindings(
                &mut expression,
                &dedup_ref.output_bindings,
                &generated_output_replacements,
            );
            replace_expression_bindings(
                &mut expression,
                &base_replacement_bindings,
                &base_replacement_expressions,
            );
            if references_generated(&expression, &dedup_ref) {
                return Ok(false);
            }
            if is_tautological_not_distinct_comparison(&expression) {
                continue;
            }
            filter_expressions.push(expression);
        }

        let join_op = at_mut(root, path);
        let mut replacement_op = take(&mut join_op.children[1 - dedup_index]);
        for expression in filter_expressions {
            add_filter_to_operator(&mut replacement_op, expression);
        }
        *join_op = replacement_op;
        apply_graph(root, &replacement_bindings, None)?;
        replace_operator_bindings(
            root,
            &dedup_ref.output_bindings,
            &generated_output_replacements,
            None,
        );
        replacements.merge(&replacement_bindings)?;
        merge_binding_expression_replacements(
            replacements,
            &dedup_ref.output_bindings,
            &generated_output_replacements,
        )?;
        Ok(true)
    }

    /// Replaces an INNER join of a generated dedup reference with a reference to the
    /// domain CTE it was deduplicated from by the generated side (DuckDB's
    /// `RemoveGeneratedDomainJoin`).
    fn remove_generated_domain_join(
        &self,
        root: &mut LogicalOperator,
        path: &[usize],
        replacements: &mut BindingReplacementGraph,
        under_aggregate: bool,
        under_evidence_side: bool,
    ) -> Result<bool> {
        let join_op = at(root, path);
        let Some(join) = comparison_join(join_op) else {
            return Ok(false);
        };
        if join.join_type != JoinType::Inner {
            return Ok(false);
        }
        let left_is_generated = self
            .get_generated_dedup_ref(&join_op.children[0], false, true)
            .is_some();
        let right_is_generated = self
            .get_generated_dedup_ref(&join_op.children[1], false, true)
            .is_some();
        let left_is_domain = self
            .get_generated_domain_ref(root, &join_op.children[0], false, true)
            .is_some();
        let right_is_domain = self
            .get_generated_domain_ref(root, &join_op.children[1], false, true)
            .is_some();
        if left_is_generated == right_is_generated || left_is_domain == right_is_domain {
            return Ok(false);
        }
        if left_is_generated == left_is_domain {
            return Ok(false);
        }
        let generated_index = usize::from(!left_is_generated);
        let domain_index = 1 - generated_index;
        let generated_ref = self.get_generated_dedup_ref(&join_op.children[generated_index], true, true);
        let domain_ref = self.get_generated_domain_ref(root, &join_op.children[domain_index], true, true);
        let (Some(generated_ref), Some(mut domain_ref)) = (generated_ref, domain_ref) else {
            return Ok(false);
        };
        if (under_aggregate || under_evidence_side)
            && (domain_ref.has_selection || !domain_ref.filters.is_empty())
        {
            // Same invariant as above: selected domains below aggregates or existence
            // checks are part of the physical reduction.
            return Ok(false);
        }

        let mut source_replacement_bindings = Vec::new();
        let mut source_replacement_expressions = Vec::new();
        let mut covered_source_bindings = Vec::new();
        let mut join_filter_expressions = Vec::new();
        for condition in &join.conditions {
            if !is_equality_join_condition(condition) {
                return Ok(false);
            }
            let left_generated =
                Self::find_output_binding(&condition.left, &generated_ref.output_bindings).is_some();
            let right_generated =
                Self::find_output_binding(&condition.right, &generated_ref.output_bindings).is_some();
            let left_domain_index = Self::find_output_binding(&condition.left, &domain_ref.output_bindings);
            let right_domain_index = Self::find_output_binding(&condition.right, &domain_ref.output_bindings);
            let left_domain = left_domain_index.is_some();
            let right_domain = right_domain_index.is_some();
            if left_generated == right_generated
                || left_domain == right_domain
                || left_generated == left_domain
            {
                return Ok(false);
            }
            let domain_output_index = left_domain_index.or(right_domain_index).unwrap_or_default();
            let domain_expression = &domain_ref.output_expressions[domain_output_index];
            if let Some(source_binding) = get_bound_column_ref_binding(domain_expression)
                && find_binding_index(&domain_ref.source_bindings, source_binding).is_some()
            {
                let generated_expression = if left_generated {
                    condition.left.copy()
                } else {
                    condition.right.copy()
                };
                if !add_expression_replacement(
                    &mut source_replacement_bindings,
                    &mut source_replacement_expressions,
                    source_binding,
                    generated_expression,
                ) {
                    return Ok(false);
                }
                covered_source_bindings.push(source_binding);
            }
            join_filter_expressions.push(Expression::comparison(
                condition.comparison,
                condition.left.copy(),
                condition.right.copy(),
            ));
        }
        if !covers_all_bindings(&domain_ref.source_bindings, &covered_source_bindings) {
            return Ok(false);
        }
        let references_domain = |expression: &Expression, domain_ref: &GeneratedDomainRef| {
            expression_references_binding(expression, &domain_ref.output_bindings)
                || expression_references_binding(expression, &domain_ref.source_bindings)
        };
        let mut domain_output_replacements = Vec::with_capacity(domain_ref.output_expressions.len());
        for expression in &domain_ref.output_expressions {
            let mut rewritten = expression.copy();
            replace_expression_bindings(
                &mut rewritten,
                &source_replacement_bindings,
                &source_replacement_expressions,
            );
            if references_domain(&rewritten, &domain_ref) {
                return Ok(false);
            }
            domain_output_replacements.push(rewritten);
        }
        let mut filter_expressions = Vec::new();
        for mut expression in std::mem::take(&mut domain_ref.filters) {
            replace_expression_bindings(
                &mut expression,
                &source_replacement_bindings,
                &source_replacement_expressions,
            );
            if references_domain(&expression, &domain_ref) {
                return Ok(false);
            }
            filter_expressions.push(expression);
        }
        for mut expression in join_filter_expressions {
            replace_expression_bindings(
                &mut expression,
                &domain_ref.output_bindings,
                &domain_output_replacements,
            );
            replace_expression_bindings(
                &mut expression,
                &source_replacement_bindings,
                &source_replacement_expressions,
            );
            if references_domain(&expression, &domain_ref) {
                return Ok(false);
            }
            if is_tautological_not_distinct_comparison(&expression) {
                continue;
            }
            filter_expressions.push(expression);
        }

        let join_op = at_mut(root, path);
        let mut replacement_op = take(&mut join_op.children[generated_index]);
        for expression in filter_expressions {
            add_filter_to_operator(&mut replacement_op, expression);
        }
        *join_op = replacement_op;
        replace_operator_bindings(
            root,
            &domain_ref.output_bindings,
            &domain_output_replacements,
            None,
        );
        merge_binding_expression_replacements(
            replacements,
            &domain_ref.output_bindings,
            &domain_output_replacements,
        )?;
        Ok(true)
    }

    /// One rewrite somewhere in the subtree at `path`, deepest first (DuckDB's
    /// `TryRewriteOnce`).
    fn try_rewrite_once(
        &self,
        root: &mut LogicalOperator,
        path: &[usize],
        replacements: &mut BindingReplacementGraph,
        under_aggregate: bool,
        under_evidence_side: bool,
        negated_marker_filter_above: bool,
    ) -> Result<bool> {
        let op = at(root, path);
        let child_under_aggregate =
            under_aggregate || op.operator_type() == LogicalOperatorType::LogicalAggregateAndGroupBy;
        let child_count = op.children.len();
        for child_index in 0..child_count {
            let op = at(root, path);
            let child = &op.children[child_index];
            let old_child_bindings = child.column_bindings();
            let mut child_under_evidence_side = under_evidence_side;
            if negated_marker_filter_above && is_evidence_side(op, child_index) {
                child_under_evidence_side = true;
            } else if !under_evidence_side
                && is_comparison_join(op)
                && let Some(join) = comparison_join(op)
            {
                let preserve_mark_evidence = join.join_type == JoinType::Mark
                    && self.preserve_marker_indexes.contains(&join.mark_index);
                if (matches!(join.join_type, JoinType::Anti | JoinType::RightAnti) || preserve_mark_evidence)
                    && is_evidence_side(op, child_index)
                {
                    child_under_evidence_side = true;
                }
            }
            let child_negated_marker_filter_above = op.operator_type() == LogicalOperatorType::LogicalFilter
                && child_index == 0
                && is_comparison_join(child)
                && filter_negates_delim_join_marker(op, child);

            let mut child_replacements = BindingReplacementGraph::default();
            let rewrote = roastedduck_common::stack::grow(|| {
                self.try_rewrite_once(
                    root,
                    &child_path(path, child_index),
                    &mut child_replacements,
                    child_under_aggregate,
                    child_under_evidence_side,
                    child_negated_marker_filter_above,
                )
            })?;
            if rewrote {
                let op = at_mut(root, path);
                ColumnBindingRewrite::apply_to_child(
                    op,
                    child_index,
                    old_child_bindings,
                    &child_replacements,
                    Some(self.binder),
                )?;
                replacements.merge(
                    &child_replacements.scoped_to_boundary(&op.children[child_index].column_bindings())?,
                )?;
                return Ok(true);
            }
        }
        if !is_comparison_join(at(root, path)) {
            return Ok(false);
        }
        Ok(self.remove_generated_domain_join(
            root,
            path,
            replacements,
            under_aggregate,
            under_evidence_side,
        )? || self.remove_generated_dedup_join(
            root,
            path,
            replacements,
            under_aggregate,
            under_evidence_side,
        )?)
    }

    /// DuckDB's `Rewrite`: one rewrite at a time until none applies.
    fn rewrite(&self, root: &mut LogicalOperator) -> Result<bool> {
        if self.generated_dedup_cte_indexes.is_empty() {
            return Ok(false);
        }
        let mut changed = false;
        loop {
            let mut replacements = BindingReplacementGraph::default();
            if !self.try_rewrite_once(root, &[], &mut replacements, false, false, false)? {
                break;
            }
            changed = true;
        }
        Ok(changed)
    }
}

// ---------------------------------------------------------------------------------------
// Materializing delim joins
// ---------------------------------------------------------------------------------------

/// Whether the right side of a SINGLE join is grouped by exactly the join's keys, so each
/// left row matches at most one row (DuckDB's `SingleJoinRHSIsDeduplicated`).
fn single_join_rhs_is_deduplicated(op: &LogicalOperator) -> bool {
    let Some(join) = comparison_join(op) else {
        return false;
    };
    if join.join_type != JoinType::Single {
        return false;
    }
    let mut join_bindings = Vec::with_capacity(join.conditions.len());
    for condition in &join.conditions {
        if !is_equality_join_condition(condition) {
            return false;
        }
        let ExpressionKind::ColumnRef(column) = &condition.right.kind else {
            return false;
        };
        join_bindings.push(column.binding);
    }
    let mut current = &op.children[1];
    while current.operator_type() != LogicalOperatorType::LogicalAggregateAndGroupBy {
        if current.children.len() != 1 {
            return false;
        }
        match current.operator_type() {
            LogicalOperatorType::LogicalProjection => {
                if !find_and_replace_bindings(&mut join_bindings, current) {
                    return false;
                }
            }
            LogicalOperatorType::LogicalFilter => {}
            _ => return false,
        }
        current = &current.children[0];
    }
    let LogicalKind::Aggregate(aggregate) = &current.kind else {
        return false;
    };
    if !aggregate.grouping_functions.is_empty() {
        return false;
    }
    if aggregate.grouping_sets.len() > 1 {
        // multiple grouping sets emit one row per set, so the groups do not determine a
        // unique row
        return false;
    }
    (0..aggregate.groups.len()).all(|group_index| {
        join_bindings.contains(&ColumnBinding::new(aggregate.group_index, group_index as u64))
    })
}

/// DuckDB's `HasPartitionedRecursiveReferences`: every reference to the recursive CTE
/// carries its correlated columns.
fn has_partitioned_recursive_references(
    op: &LogicalOperator,
    cte_table_index: u64,
    correlated_count: u64,
) -> bool {
    if let LogicalKind::CteRef {
        cte_index,
        correlated_columns,
        ..
    } = &op.kind
        && *cte_index == cte_table_index
        && *correlated_columns != correlated_count
    {
        return false;
    }
    roastedduck_common::stack::grow(|| {
        op.children
            .iter()
            .all(|child| has_partitioned_recursive_references(child, cte_table_index, correlated_count))
    })
}

/// Whether a recursive CTE keeps the correlation tuple in its USING KEY targets (DuckDB's
/// `HasPartitionedRecursiveKeys`).
fn has_partitioned_recursive_keys(op: &LogicalOperator) -> bool {
    let LogicalKind::RecursiveCte {
        table_index,
        column_count,
        key_targets,
        correlated_columns,
        ref_recurring,
        ..
    } = &op.kind
    else {
        return false;
    };
    if key_targets.is_empty() && !ref_recurring {
        return true;
    }
    let correlated_count = correlated_columns.len() as u64;
    if correlated_columns.is_empty() || *column_count < correlated_count {
        return false;
    }
    // Decorrelation appends the correlation tuple to both recursive rows and USING KEY
    // targets.
    let offset = column_count - correlated_count;
    for i in offset..*column_count {
        let found = key_targets.iter().any(|key| {
            matches!(&key.kind, ExpressionKind::ColumnRef(column) if column.binding == ColumnBinding::new(*table_index, i))
        });
        if !found {
            return false;
        }
    }
    has_partitioned_recursive_references(&op.children[1], *table_index, correlated_count)
}

/// Whether a function must see its rows in order (DuckDB's `RequiresOrderedExecution`, set
/// for `nextval` and `setval`, `nextval.cpp`).
fn requires_ordered_execution(expression: &Expression) -> bool {
    expression.any(&|node| {
        matches!(&node.kind, ExpressionKind::Function(function)
            if matches!(function.function.name.as_bytes(), b"nextval" | b"setval"))
    })
}

/// Decorrelation partitions the RHS by its domain. Only retain this fact for repeatable,
/// locally owned inputs (DuckDB's `CanRestrictCorrelationDomain`).
fn can_restrict_correlation_domain(op: &LogicalOperator, local_ctes: &mut HashSet<u64>) -> bool {
    match &op.kind {
        LogicalKind::Get(get) => {
            if get.table.is_none() {
                return false;
            }
        }
        LogicalKind::RecursiveCte { table_index, .. } => {
            if !has_partitioned_recursive_keys(op) {
                return false;
            }
            local_ctes.insert(*table_index);
        }
        LogicalKind::MaterializedCte { table_index, .. } => {
            local_ctes.insert(*table_index);
        }
        LogicalKind::CteRef { cte_index, .. } => {
            if !local_ctes.contains(cte_index) {
                return false;
            }
        }
        _ => {
            if !matches!(
                op.operator_type(),
                LogicalOperatorType::LogicalComparisonJoin
                    | LogicalOperatorType::LogicalProjection
                    | LogicalOperatorType::LogicalFilter
                    | LogicalOperatorType::LogicalAggregateAndGroupBy
                    | LogicalOperatorType::LogicalCrossProduct
                    | LogicalOperatorType::LogicalDistinct
                    | LogicalOperatorType::LogicalWindow
                    | LogicalOperatorType::LogicalLimit
                    | LogicalOperatorType::LogicalOrderBy
                    | LogicalOperatorType::LogicalUnion
                    | LogicalOperatorType::LogicalDummyScan
                    | LogicalOperatorType::LogicalEmptyResult
                    | LogicalOperatorType::LogicalExpressionGet
            ) {
                return false;
            }
        }
    }
    let mut repeatable = true;
    op.for_each_expression(|expression| {
        repeatable &= !expression.is_volatile()
            && !expression.contains_barrier()
            && !requires_ordered_execution(expression);
    });
    if !repeatable {
        return false;
    }
    roastedduck_common::stack::grow(|| {
        op.children
            .iter()
            .all(|child| can_restrict_correlation_domain(child, local_ctes))
    })
}

/// DuckDB's `DelimJoinCTERewriter`.
struct DelimJoinCteRewriter<'a> {
    binder: &'a Binder,
    cte_deliminator_enabled: bool,
    generated_dedup_cte_indexes: Vec<u64>,
    marker_indexes: BTreeSet<u64>,
    preserve_marker_indexes: BTreeSet<u64>,
    preserve_nested_marker_indexes: BTreeSet<u64>,
}

impl<'a> DelimJoinCteRewriter<'a> {
    fn new(binder: &'a Binder) -> Self {
        Self {
            binder,
            cte_deliminator_enabled: binder.context.config.enable_optimizer
                && binder.context.config.cte_deliminator,
            generated_dedup_cte_indexes: Vec::new(),
            marker_indexes: BTreeSet::new(),
            preserve_marker_indexes: BTreeSet::new(),
            preserve_nested_marker_indexes: BTreeSet::new(),
        }
    }

    /// Rewrites the delim join at `path` into its two CTEs (DuckDB's
    /// `MaterializeDelimJoinAsCTE`). Returns where its output bindings moved.
    fn materialize_delim_join_as_cte(
        &mut self,
        root: &mut LogicalOperator,
        path: &[usize],
        null_rejecting_filter_above: bool,
        preserve_evidence_side: bool,
        preserve_nested_evidence_side: bool,
    ) -> Result<BindingReplacementGraph> {
        let binder = self.binder;
        let mut output_replacements = BindingReplacementGraph::default();
        let dedup_cte_index;
        let mut dedup_ref_count;
        {
            let plan = at_mut(root, path);
            let join = comparison_join_mut(plan)?;
            if join.delim_flipped {
                return Err(Error::internal(
                    "Flatten dependent joins - flipped delim join CTE rewrite not supported",
                ));
            }
            join.operator_type = LogicalOperatorType::LogicalComparisonJoin;
            dedup_cte_index = binder.generate_table_index();
            dedup_ref_count = rewrite_delim_scan_references(&mut plan.children[1], dedup_cte_index);
        }
        if self.cte_deliminator_enabled {
            let mut eliminator = GeneratedDedupRefEliminator {
                binder,
                delim_join_path: path.to_vec(),
                dedup_cte_index,
                dedup_ref_count,
                preserve_evidence_side,
                preserve_nested_evidence_side,
            };
            dedup_ref_count = eliminator.remove(root)?;
            let plan = at_mut(root, path);
            if single_join_rhs_is_deduplicated(plan) {
                comparison_join_mut(plan)?.join_type = if null_rejecting_filter_above {
                    JoinType::Inner
                } else {
                    JoinType::Left
                };
            }
        }
        let plan = at_mut(root, path);
        if dedup_ref_count == 0 {
            comparison_join_mut(plan)?.duplicate_eliminated_columns.clear();
            return Ok(BindingReplacementGraph::default());
        }
        self.generated_dedup_cte_indexes.push(dedup_cte_index);
        let mut local_ctes = HashSet::from([dedup_cte_index]);
        let join_type = plan.join_type().unwrap_or(JoinType::Inner);
        let requires_left_row = matches!(
            join_type,
            JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti | JoinType::Mark
        );
        // Only RHS partitions are removed; ordinary filter pushdown handles the producer.
        let can_restrict_input =
            requires_left_row && can_restrict_correlation_domain(&plan.children[1], &mut local_ctes);

        let mut left_bindings = plan.children[0].column_bindings();
        let visible_left_column_count = left_bindings.len();

        let duplicate_eliminated_columns = comparison_join_mut(plan)?.duplicate_eliminated_columns.clone();
        let mut dedup_column_indices = Vec::with_capacity(duplicate_eliminated_columns.len());
        let mut dedup_types = Vec::with_capacity(duplicate_eliminated_columns.len());
        let mut dedup_names = Vec::with_capacity(duplicate_eliminated_columns.len());
        let mut extra_left_expressions = Vec::new();
        for expression in &duplicate_eliminated_columns {
            let binding_index = match &expression.kind {
                ExpressionKind::ColumnRef(column) => find_binding_index(&left_bindings, column.binding),
                _ => None,
            };
            if let Some(binding_index) = binding_index {
                dedup_column_indices.push(binding_index);
            } else {
                dedup_column_indices.push(left_bindings.len() + extra_left_expressions.len());
                extra_left_expressions.push(expression.copy());
            }
            dedup_types.push(expression.return_type.clone());
            dedup_names.push(expression.name());
        }

        if !extra_left_expressions.is_empty() {
            let old_left_bindings = left_bindings.clone();
            let mut projection =
                create_identity_projection(binder.generate_table_index(), take(&mut plan.children[0]))?;
            projection.expressions.extend(extra_left_expressions);
            plan.children[0] = projection;
            left_bindings = plan.children[0].column_bindings();
            let projected_left_bindings = &left_bindings[..old_left_bindings.len()];
            let projection_replacements =
                create_constructed_binding_replacements(&old_left_bindings, projected_left_bindings)?;
            let mut projection_replacer = ColumnBindingReplacer::correlated();
            projection_replacements.add_to(&mut projection_replacer)?;
            projection_replacer.build_index();
            projection_replacer.stop_operator = Some(plan.children[1].node_id());
            projection_replacer.visit_operator(plan, Some(binder));
            output_replacements.merge(&projection_replacements)?;
            let join = comparison_join_mut(plan)?;
            if join.left_projection_map.is_empty() {
                join.left_projection_map = (0..visible_left_column_count as u64).collect();
            }
        }

        let left_column_count = left_bindings.len();
        let cte_source_bindings = left_bindings;
        let mut cte_source =
            create_identity_projection(binder.generate_table_index(), take(&mut plan.children[0]))?;
        cte_source.resolve_operator_types()?;
        let left_types = cte_source.types.clone();

        let cte_index = binder.generate_table_index();
        let cte_name = ByteString::from(format!("__duckdb_delim_{cte_index}"));

        let left_cte_ref_index = binder.generate_table_index();
        let left_cte_ref = cte_ref(
            left_cte_ref_index,
            cte_index,
            left_types.clone(),
            "__duckdb_delim_col_",
        );
        let new_left_bindings = left_cte_ref.column_bindings();
        let binding_replacements =
            create_constructed_binding_replacements(&cte_source_bindings, &new_left_bindings)?;
        output_replacements.merge(&binding_replacements)?;

        plan.children[0] = left_cte_ref;
        let right_id = plan.children[1].node_id();
        apply_graph(plan, &binding_replacements, Some(right_id))?;

        comparison_join_mut(plan)?.duplicate_eliminated_columns.clear();

        let dedup_group_index = binder.generate_table_index();
        let dedup_aggregate_index = binder.generate_table_index();
        let dedup_child_index = binder.generate_table_index();
        let dedup_child = cte_ref(dedup_child_index, cte_index, left_types, "__duckdb_delim_col_");
        let dedup_child_bindings = dedup_child.column_bindings();
        let mut groups = Vec::with_capacity(dedup_column_indices.len());
        for (i, &column_index) in dedup_column_indices.iter().enumerate() {
            groups.push(Expression::column_ref(
                dedup_names[i].clone(),
                dedup_types[i].clone(),
                dedup_child_bindings[column_index],
                0,
            ));
        }
        let dedup = LogicalOperator::new(LogicalKind::Aggregate(Box::new(LogicalAggregate {
            group_index: dedup_group_index,
            aggregate_index: dedup_aggregate_index,
            groupings_index: u64::MAX,
            groups,
            ..LogicalAggregate::default()
        })))
        .with_children(vec![dedup_child]);

        let dedup_cte_name = ByteString::from(format!("__duckdb_delim_dedup_{dedup_cte_index}"));
        let (dedup_cte_child, dedup_output_replacements) =
            create_identity_projection_with_replacements(binder, take(plan))?;
        output_replacements.merge(&dedup_output_replacements)?;
        let dedup_cte = materialized_cte(
            dedup_cte_name,
            dedup_cte_index,
            dedup_types.len(),
            dedup,
            dedup_cte_child,
        );
        let (cte_child, cte_output_replacements) =
            create_identity_projection_with_replacements(binder, dedup_cte)?;
        output_replacements.merge(&cte_output_replacements)?;
        let mut cte = materialized_cte(cte_name, cte_index, left_column_count, cte_source, cte_child);
        if can_restrict_input
            && let LogicalKind::MaterializedCte {
                filter_dependency, ..
            } = &mut cte.kind
        {
            *filter_dependency = Some(CteFilterDependency {
                row_scan: left_cte_ref_index,
                domain_scan: dedup_child_index,
            });
        }
        *plan = cte;
        Ok(output_replacements)
    }

    /// Rewrites the delim joins of the subtree at `path`, deepest first (DuckDB's
    /// `RewriteDelimJoinsToCTEs`).
    fn rewrite_delim_joins_to_ctes(
        &mut self,
        root: &mut LogicalOperator,
        path: &[usize],
        null_rejecting_filter_above: bool,
        mut preserve_evidence_side: bool,
    ) -> Result<BindingReplacementGraph> {
        let mut output_replacements = BindingReplacementGraph::default();
        let mut preserve_nested_evidence_side = false;
        let mut has_non_subquery_selection = false;
        {
            let plan = at(root, path);
            if is_delim_join(plan)
                && let Some(join) = comparison_join(plan)
            {
                preserve_nested_evidence_side = nested_delim_join_uses_additional_correlation(
                    &plan.children[0],
                    &join.duplicate_eliminated_columns,
                );
                has_non_subquery_selection = has_delimiter_domain_selection(
                    &plan.children[0],
                    &self.marker_indexes,
                    true,
                    &join.duplicate_eliminated_columns,
                );
            }
        }
        let child_count = at(root, path).children.len();
        for child_index in 0..child_count {
            let plan = at(root, path);
            let child = &plan.children[child_index];
            let old_child_bindings = child.column_bindings();
            let (child_null_rejecting_filter_above, child_preserve_evidence_side) =
                if plan.operator_type() == LogicalOperatorType::LogicalFilter && is_delim_join(child) {
                    (
                        filter_null_rejects_delim_join_rhs(plan, child),
                        filter_negates_delim_join_marker(plan, child),
                    )
                } else {
                    (false, false)
                };
            let child_replacements = roastedduck_common::stack::grow(|| {
                self.rewrite_delim_joins_to_ctes(
                    root,
                    &child_path(path, child_index),
                    child_null_rejecting_filter_above,
                    child_preserve_evidence_side,
                )
            })?;
            let plan = at_mut(root, path);
            ColumnBindingRewrite::apply_to_child(
                plan,
                child_index,
                old_child_bindings,
                &child_replacements,
                Some(self.binder),
            )?;
            // Scope to the child's output boundary: operators above cannot see bindings
            // that no longer resolve into it
            output_replacements.merge(
                &child_replacements.scoped_to_boundary(&plan.children[child_index].column_bindings())?,
            )?;
        }
        let plan = at(root, path);
        if is_delim_join(plan)
            && let Some(join) = comparison_join(plan)
        {
            if join.join_type == JoinType::Mark && self.preserve_marker_indexes.contains(&join.mark_index) {
                preserve_evidence_side = true;
                preserve_nested_evidence_side = preserve_nested_evidence_side
                    || has_non_subquery_selection
                    || self.preserve_nested_marker_indexes.contains(&join.mark_index);
            }
            let materialize_replacements = self.materialize_delim_join_as_cte(
                root,
                path,
                null_rejecting_filter_above,
                preserve_evidence_side,
                preserve_nested_evidence_side,
            )?;
            output_replacements
                .merge(&materialize_replacements.scoped_to_boundary(&at(root, path).column_bindings())?)?;
        }
        Ok(output_replacements)
    }

    /// DuckDB's `DelimJoinCTERewriter::Rewrite`.
    fn rewrite(&mut self, plan: &mut LogicalOperator) -> Result<()> {
        self.marker_indexes.clear();
        self.preserve_marker_indexes.clear();
        self.preserve_nested_marker_indexes.clear();
        collect_delim_join_marker_indexes(plan, &mut self.marker_indexes);
        let mut marker_bindings = create_marker_binding_map(&self.marker_indexes);
        let mut simple_marker_indexes = BTreeSet::new();
        collect_marker_references(
            plan,
            &mut marker_bindings,
            &mut self.preserve_marker_indexes,
            &mut simple_marker_indexes,
        );
        collect_eligible_simple_marker_indexes(
            plan,
            &simple_marker_indexes,
            &mut self.preserve_nested_marker_indexes,
        );
        self.preserve_marker_indexes
            .extend(self.preserve_nested_marker_indexes.iter().copied());
        while push_eligible_filters_into_delim_join_inputs(plan)? {}
        self.rewrite_delim_joins_to_ctes(plan, &[], false, false)?;
        if self.cte_deliminator_enabled {
            let mut recursive_ctes = HashSet::new();
            collect_recursive_ctes(plan, &mut recursive_ctes);
            let eliminator = GeneratedDomainJoinEliminator {
                binder: self.binder,
                generated_dedup_cte_indexes: &self.generated_dedup_cte_indexes,
                preserve_marker_indexes: &self.preserve_marker_indexes,
                recursive_ctes,
            };
            eliminator.rewrite(plan)?;
        }
        verify_no_delim(plan)
    }
}

/// `LOGICAL_MATERIALIZED_CTE` named `name` with `definition` and `query` (DuckDB's
/// `LogicalMaterializedCTE(..., CTE_MATERIALIZE_DEFAULT)`).
fn materialized_cte(
    name: ByteString,
    table_index: u64,
    column_count: usize,
    definition: LogicalOperator,
    query: LogicalOperator,
) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::MaterializedCte {
        ctename: name,
        table_index,
        column_count: column_count as u64,
        materialize: CteMaterialize::CteMaterializeDefault,
        correlated_columns: crate::binder::CorrelatedColumns::default(),
        filter_dependency: None,
    })
    .with_children(vec![definition, query])
}

/// DuckDB's `DelimJoinCTERewriter::Rewrite(binder, plan)`.
pub(crate) fn rewrite(binder: &Binder, plan: &mut LogicalOperator) -> Result<()> {
    if crate::operator::debug_plan_enabled() {
        eprintln!(
            "--- before the delim join CTE rewrite\n{}",
            crate::operator::debug_plan(plan)
        );
    }
    DelimJoinCteRewriter::new(binder).rewrite(plan)?;
    if crate::operator::debug_plan_enabled() {
        eprintln!(
            "--- after the delim join CTE rewrite\n{}",
            crate::operator::debug_plan(plan)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_each_binding_once() {
        let a = ColumnBinding::new(1, 0);
        let b = ColumnBinding::new(1, 1);
        assert!(covers_all_bindings(&[a, b], &[b, a]));
        assert!(!covers_all_bindings(&[a, b], &[a, a]));
        assert!(!covers_all_bindings(&[a, b], &[a]));
    }

    #[test]
    fn filter_dependency_matches_one_row_scan_and_one_domain_scan() {
        let dependency = CteFilterDependency {
            row_scan: 3,
            domain_scan: 5,
        };
        assert!(dependency.matches_consumers(&[5, 3]));
        assert!(!dependency.matches_consumers(&[3, 3]));
        assert!(!dependency.matches_consumers(&[3, 5, 5]));
    }
}
