//! The join order optimizer (DuckDB's `optimizer/join_order`): reorders the inner, LEFT,
//! SEMI and ANTI joins and cross products of a plan, moves filters over several inputs into
//! join conditions and sets the estimated cardinalities of the plan's operators.
//!
//! [`relation_manager`] finds the inputs of the join tree and [`edge_extraction`] its
//! predicates and original joins; [`join_operator`] derives from these where each may be
//! applied. [`plan_enumerator`] and [`greedy`] search the cheapest order on the
//! [`query_graph`], with the rows [`cardinality_estimator`] expects as costs, and
//! [`reconstruct`] builds it. `docs/v2.0-join-order.md` describes the design.

mod cardinality_estimator;
mod cardinality_value;
mod domain;
mod edge_extraction;
mod greedy;
mod join_model;
mod join_operator;
mod plan_enumerator;
mod predicate;
mod query_graph;
mod reconstruct;
mod relation_manager;
mod relation_set;
mod reorderable;
mod selectivity;
mod union_find;

use roastedduck_common::{Error, Result};
use roastedduck_planner::{ClientContext, ColumnBinding, LogicalKind, LogicalOperator};

use cardinality_estimator::CardinalityEstimator;
use edge_extraction::extract_edges;
use join_model::{EqualityClass, JoinModel};
use plan_enumerator::PlanEnumerator;
use predicate::RelationColumn;
use query_graph::QueryGraph;
use reconstruct::Reconstruction;
use relation_manager::RelationManager;
use relation_set::RelationSets;

use crate::relation_statistics::{DomainEvidence, RelationStats};

/// The settings the join order depends on.
#[derive(Clone, Copy, Debug)]
pub struct JoinOrderSettings {
    /// `approximate_join_order_threshold`: from this many relations on, the greedy search is
    /// used.
    pub approximate_threshold: u64,
    /// `debug_force_no_cross_product`.
    pub force_no_cross_product: bool,
}

/// A CTE whose consumers are being optimized.
#[derive(Debug)]
struct CteScope<'a> {
    index: u64,
    is_recursive: bool,
    /// The statistics of its definition.
    stats: Option<RelationStats>,
    outer: Option<&'a Self>,
}

/// Optimizes the join order of a plan (DuckDB's `JoinOrderOptimizer`).
#[derive(Clone, Debug)]
pub struct JoinOrderOptimizer<'a> {
    context: &'a ClientContext,
    settings: JoinOrderSettings,
    depth: usize,
    /// The CTEs that can be referenced, the innermost first.
    ctes: Option<&'a CteScope<'a>>,
    /// The statistics of the delim scans of the delim join being optimized.
    delim_scan_stats: Option<&'a RelationStats>,
}

impl<'a> JoinOrderOptimizer<'a> {
    /// Deeper plans keep their order, as each level needs stack space.
    const MAX_RECURSION_DEPTH: usize = 128;

    pub const fn new(context: &'a ClientContext, settings: JoinOrderSettings) -> Self {
        Self {
            context,
            settings,
            depth: 1,
            ctes: None,
            delim_scan_stats: None,
        }
    }

    /// An optimizer for a subtree (DuckDB's `CreateChildOptimizer`).
    fn child(&self) -> Self {
        Self {
            depth: self.depth + 1,
            ..self.clone()
        }
    }

    /// The CTE with this index (DuckDB's `GetMaterializedCTEStats`).
    fn cte(&self, index: u64) -> Result<&'a CteScope<'a>> {
        std::iter::successors(self.ctes, |scope| scope.outer)
            .find(|scope| scope.index == index)
            .ok_or_else(|| {
                Error::internal(format!(
                    "Unable to find materialized CTE stats with index {index}"
                ))
            })
    }

    fn is_recursive_cte(&self, index: u64) -> bool {
        self.cte(index).is_ok_and(|scope| scope.is_recursive)
    }

    /// Reorders the joins of `plan` (DuckDB's `JoinOrderOptimizer::Optimize`).
    pub fn optimize(&self, plan: LogicalOperator) -> Result<LogicalOperator> {
        Ok(self.optimize_with_stats(plan)?.0)
    }

    /// Reorders the joins of `plan` and returns the statistics of its output, if known.
    fn optimize_with_stats(
        &self,
        mut plan: LogicalOperator,
    ) -> Result<(LogicalOperator, Option<RelationStats>)> {
        if self.depth > Self::MAX_RECURSION_DEPTH {
            return Ok((plan, None));
        }
        let (relations, can_reorder) = RelationManager::extract_from(self, &mut plan)?;
        let mut equality_classes = Vec::new();
        if can_reorder {
            (plan, equality_classes) = self.reorder(plan, &relations)?;
        } else if let [relation] = relations.relations.as_slice() {
            plan.estimated_cardinality = Some(relation.stats.cardinality);
        }
        let rows = plan.estimate_cardinality();
        let stats = combined_stats(&plan.column_bindings(), &relations, &equality_classes, rows);
        if matches!(plan.kind, LogicalKind::Explain { .. }) {
            plan.estimated_cardinality = Some(3);
        }
        Ok((plan, stats))
    }

    /// Joins the relations of `plan` in the best order found. Also returns the columns its
    /// inner joins make equal.
    fn reorder(
        &self,
        plan: LogicalOperator,
        relations: &RelationManager,
    ) -> Result<(LogicalOperator, Vec<EqualityClass>)> {
        let mut sets = RelationSets::new(relations.len());
        let (predicates, operators) = extract_edges(&plan, relations, &mut sets)?;
        let mut model = JoinModel::new(predicates, operators, relations, &mut sets);
        let graph = QueryGraph::new(&model, relations.len(), &mut sets);
        let estimator = CardinalityEstimator::new(&model, &relations.stats(), &mut sets);
        let mut enumerator =
            PlanEnumerator::new(&model, graph, sets, relations.len(), self.settings, estimator);
        let solution = enumerator.solve()?.then(|| enumerator.into_plans());
        let equality_classes = std::mem::take(&mut model.equality_classes);
        // Without a solution, the original order is still valid.
        let plan = match solution {
            Some((sets, plans)) => Reconstruction::new(relations, model, sets, plans).rebuild(plan)?,
            None => plan,
        };
        Ok((plan, equality_classes))
    }
}

/// The statistics of the output of a join tree of `rows` rows (DuckDB's
/// `CombineReorderableStats`).
fn combined_stats(
    bindings: &[ColumnBinding],
    relations: &RelationManager,
    equality_classes: &[EqualityClass],
    rows: u64,
) -> Option<RelationStats> {
    if !relations.has_complete_stats() {
        return None;
    }
    let inputs = relations.stats();
    let stats_of = |column: RelationColumn| &inputs[column.relation].columns[column.column];
    // Inner joins on equality leave only values that all their columns have.
    let bounds: Vec<_> = equality_classes
        .iter()
        .map(|class| class.columns.iter().map(|&column| stats_of(column).current).min())
        .collect();
    let only_input = match inputs.as_slice() {
        [input] => Some(input),
        _ => None,
    };
    let mut result = RelationStats::new(rows);
    if let Some(input) = only_input {
        result.row_retention = input.row_retention;
    }
    for &binding in bindings {
        let column = relations.column(binding)?;
        let mut stats = *stats_of(column);
        stats.binding = binding;
        for (class, bound) in equality_classes.iter().zip(&bounds) {
            if class.columns.contains(&column) {
                stats.current = stats.current.min(bound.unwrap_or(u64::MAX));
            }
        }
        if only_input.is_none() {
            stats.evidence = DomainEvidence::default();
        }
        stats.current = stats.current.min(stats.total.count);
        result.columns.push(stats);
    }
    result.cap_current_domains();
    Some(result)
}
