//! Pushing filters into materialized CTEs (DuckDB 2.0.1's `CTEFilterPusher`): when every
//! reference of a materialized CTE is filtered, the OR of those filters (rewritten to the
//! CTE definition's bindings) is pushed into the definition. A delim-join CTE whose row scan
//! is filtered takes the row scan's filter alone: its other consumer only deduplicates the
//! rows the row scan reads (`CTEFilterDependency`).

use std::collections::BTreeSet;

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_planner::{Expression, LogicalKind, LogicalOperator};

use crate::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};
use crate::expression_rewriter::ExpressionRewriter;
use crate::filter_pushdown::{FilterPushdown, ProjectionMode};
use crate::join_filter_pushdown::operator_at_path;
use crate::optimizer::Optimizer;

/// A materialized CTE and its references (DuckDB's `MaterializedCTEInfo`).
struct CteInfo {
    /// The CTE's table index.
    table_index: u64,
    /// The path of the `MATERIALIZED_CTE` operator.
    cte_path: Vec<usize>,
    /// The paths of the filters directly above its references.
    filter_paths: Vec<Vec<usize>>,
    /// The table indexes of its references, filtered or not.
    references: Vec<u64>,
    all_cte_refs_are_filtered: bool,
    has_filter_dependency: bool,
}

/// Pushes filters into the materialized CTEs of `plan`, deepest first (DuckDB's
/// `CTEFilterPusher::Optimize`).
pub fn push_cte_filters(optimizer: &Optimizer, mut plan: LogicalOperator) -> Result<LogicalOperator> {
    let mut ctes = Vec::new();
    find_candidates(&plan, &mut Vec::new(), &mut ctes);
    if ctes.is_empty() {
        return Ok(plan);
    }
    // Scalar producer pushdown must preserve markers referenced by CTE consumers.
    FilterPushdown::check_mark_to_semi(&mut plan, &BTreeSet::new());
    for cte in ctes.iter().rev() {
        if cte.filter_paths.is_empty() || (!cte.all_cte_refs_are_filtered && !cte.has_filter_dependency) {
            continue;
        }
        // Earlier pushes move operators, so the paths are found again.
        let mut current = Vec::new();
        find_candidates(&plan, &mut Vec::new(), &mut current);
        if let Some(info) = current
            .into_iter()
            .find(|info| info.table_index == cte.table_index)
            && can_push_filter(&plan, &info)
        {
            push_filter_into_cte(optimizer, &mut plan, &info)?;
        }
    }
    // DuckDB 2.0.1 then runs its `CTEJoinFilterPusher`, a cost-based semi-join reduction of
    // delim-join CTEs from 2.0.1's relation statistics, which roastedDuck does not have.
    Ok(plan)
}

/// Drops the filter dependencies of the plan's CTEs once the CTE filter pusher has run
/// (DuckDB's `CTEFilterPusher::ClearDependencies`).
pub fn clear_dependencies(op: &mut LogicalOperator) {
    if let LogicalKind::MaterializedCte {
        filter_dependency, ..
    } = &mut op.kind
    {
        *filter_dependency = None;
    }
    roastedduck_common::stack::grow(|| {
        for child in &mut op.children {
            clear_dependencies(child);
        }
    });
}

/// The filter dependency of the CTE, if its consumers are its row scan and its domain scan
/// (DuckDB's `HasValidDependency`).
fn valid_dependency(
    plan: &LogicalOperator,
    info: &CteInfo,
) -> Option<roastedduck_planner::operator::CteFilterDependency> {
    let cte = operator_at(plan, &info.cte_path)?;
    let LogicalKind::MaterializedCte {
        filter_dependency: Some(dependency),
        ..
    } = &cte.kind
    else {
        return None;
    };
    dependency
        .matches_consumers(&info.references)
        .then_some(*dependency)
}

/// DuckDB's `CanPushFilter`: every reference is filtered, or the only filtered one is the
/// row scan of a valid dependency.
fn can_push_filter(plan: &LogicalOperator, info: &CteInfo) -> bool {
    if info.all_cte_refs_are_filtered {
        return true;
    }
    let [filter_path] = info.filter_paths.as_slice() else {
        return false;
    };
    let Some(dependency) = valid_dependency(plan, info) else {
        return false;
    };
    let filtered_ref = operator_at(plan, filter_path).and_then(|filter| filter.children.first());
    matches!(filtered_ref.map(|op| &op.kind), Some(LogicalKind::CteRef { table_index, .. }) if *table_index == dependency.row_scan)
}

/// Collects the materialized CTEs in pre-order and their (filtered) references (DuckDB's
/// `FindCandidates`).
fn find_candidates(op: &LogicalOperator, path: &mut Vec<usize>, ctes: &mut Vec<CteInfo>) {
    match &op.kind {
        LogicalKind::MaterializedCte {
            table_index,
            filter_dependency,
            ..
        } => {
            if !ctes.iter().any(|info| info.table_index == *table_index) {
                ctes.push(CteInfo {
                    table_index: *table_index,
                    cte_path: path.clone(),
                    filter_paths: Vec::new(),
                    references: Vec::new(),
                    all_cte_refs_are_filtered: true,
                    has_filter_dependency: filter_dependency.is_some(),
                });
            }
        }
        LogicalKind::Filter { .. } => {
            if let Some(LogicalKind::CteRef {
                cte_index,
                table_index,
                ..
            }) = op.children.first().map(|child| &child.kind)
            {
                if let Some(info) = ctes.iter_mut().find(|info| info.table_index == *cte_index) {
                    info.filter_paths.push(path.clone());
                    info.references.push(*table_index);
                }
                return;
            }
        }
        LogicalKind::CteRef {
            cte_index,
            table_index,
            ..
        } => {
            if let Some(info) = ctes.iter_mut().find(|info| info.table_index == *cte_index) {
                info.all_cte_refs_are_filtered = false;
                info.references.push(*table_index);
            }
            return;
        }
        _ => {}
    }
    for (index, child) in op.children.iter().enumerate() {
        path.push(index);
        roastedduck_common::stack::grow(|| find_candidates(child, path, ctes));
        path.pop();
    }
}

/// The operator at `path` below `op`.
fn operator_at<'a>(op: &'a LogicalOperator, path: &[usize]) -> Option<&'a LogicalOperator> {
    path.iter().try_fold(op, |node, &index| node.children.get(index))
}

/// Combines `left` and `right` with a binary conjunction (DuckDB's two-child
/// `BoundConjunctionExpression`).
fn combine(expression_type: ExpressionType, left: Option<Expression>, right: Expression) -> Expression {
    match left {
        Some(left) => Expression::conjunction(expression_type, vec![left, right]),
        None => right,
    }
}

/// DuckDB's `PushFilterIntoCTE`.
fn push_filter_into_cte(optimizer: &Optimizer, plan: &mut LogicalOperator, info: &CteInfo) -> Result<()> {
    if info.filter_paths.is_empty() {
        return Ok(());
    }
    let Some(definition) = operator_at(plan, &info.cte_path).and_then(|cte| cte.children.first()) else {
        return Ok(());
    };
    let new_bindings = definition.column_bindings();
    // The OR over the references of the AND of each reference's filters.
    let mut outer = None;
    for filter_path in &info.filter_paths {
        let Some(filter) = operator_at(plan, filter_path) else {
            continue;
        };
        let Some(cte_ref) = filter.children.first() else {
            continue;
        };
        let replacer = ColumnBindingReplacer {
            replacement_bindings: cte_ref
                .column_bindings()
                .into_iter()
                .zip(new_bindings.iter().copied())
                .map(|(old, new)| ReplacementBinding::new(old, new))
                .collect(),
        };
        // 2.0.1: volatile and barred conjuncts stay with their reference, and so do the
        // ones that can throw when another conjunct does: dropping a conjunct must not
        // expose errors it short-circuited before.
        let all_conjuncts_repeatable = filter
            .expressions
            .iter()
            .all(|expression| !expression.is_volatile() && !expression.contains_barrier());
        let mut inner = None;
        for expression in &filter.expressions {
            if expression.is_volatile()
                || expression.contains_barrier()
                || (!all_conjuncts_repeatable && crate::expression_util::can_throw(expression))
            {
                continue;
            }
            let mut copy = expression.clone();
            replacer.visit_expression(&mut copy);
            inner = Some(combine(ExpressionType::ConjunctionAnd, inner, copy));
        }
        // A reference without a filter that can move takes every row of the CTE.
        let Some(inner) = inner else {
            return Ok(());
        };
        outer = Some(combine(ExpressionType::ConjunctionOr, outer, inner));
    }
    let Some(outer) = outer else {
        return Ok(());
    };
    let Some(cte) = operator_at_path(plan, &info.cte_path) else {
        return Ok(());
    };
    if cte.children.is_empty() {
        return Ok(());
    }
    // The filter's expressions are rewritten before it gets its (already rewritten) child.
    let mut new_cte = LogicalOperator::new(LogicalKind::Filter {
        projection_map: Vec::new(),
    })
    .with_expressions(vec![outer]);
    roastedduck_planner::operator::split_predicates(&mut new_cte.expressions);
    ExpressionRewriter::new(optimizer).visit_operator(&mut new_cte)?;
    new_cte.children.push(cte.children.remove(0));
    let new_cte =
        FilterPushdown::with_projection_mode(optimizer, true, ProjectionMode::PreserveComputedExpressions)
            .rewrite(new_cte)?;
    cte.children.insert(0, new_cte);
    Ok(())
}
