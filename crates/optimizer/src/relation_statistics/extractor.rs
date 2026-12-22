//! Statistics of a plan on request (DuckDB's `RelationStatsExtractor`).

use std::collections::HashMap;

use roastedduck_planner::{ClientContext, LogicalKind, LogicalOperator};

use super::RelationStats;
use super::operator::{extract_explain_stats, extract_operator_stats};

/// Finds the plan that computes a CTE by the CTE's index.
type CteDefinition<'a> = Box<dyn Fn(u64) -> Option<&'a LogicalOperator> + 'a>;

/// Estimates the operators of a plan that does not change meanwhile, each only once.
pub struct RelationStatsExtractor<'a> {
    context: &'a ClientContext,
    cte_definition: Option<CteDefinition<'a>>,
    /// The statistics by [`LogicalOperator::node_id`], `None` if there are none (or not yet,
    /// so that a definition that refers to itself has none).
    cache: HashMap<u64, Option<RelationStats>>,
}

impl<'a> RelationStatsExtractor<'a> {
    pub fn new(context: &'a ClientContext) -> Self {
        Self {
            context,
            cte_definition: None,
            cache: HashMap::new(),
        }
    }

    /// An extractor that follows references to CTEs to what `definition` returns for them.
    pub fn with_ctes(
        context: &'a ClientContext,
        definition: impl Fn(u64) -> Option<&'a LogicalOperator> + 'a,
    ) -> Self {
        Self {
            cte_definition: Some(Box::new(definition)),
            ..Self::new(context)
        }
    }

    pub fn extract(&mut self, op: &LogicalOperator) -> Option<&RelationStats> {
        let id = op.node_id();
        if !self.cache.contains_key(&id) {
            self.cache.insert(id, None);
            let stats = roastedduck_common::stack::grow(|| self.compute(op))
                .filter(|stats| stats.matches_bindings(&op.column_bindings()));
            self.cache.insert(id, stats);
        }
        self.cache[&id].as_ref()
    }

    fn compute(&mut self, op: &LogicalOperator) -> Option<RelationStats> {
        match &op.kind {
            LogicalKind::CteRef {
                cte_index,
                is_recurring: false,
                ..
            } => {
                let definition = self.cte_definition.as_ref()?(*cte_index)?;
                self.extract(definition)?.rebind(&op.column_bindings())
            }
            LogicalKind::CteRef { .. } => None,
            LogicalKind::Explain { .. } => Some(extract_explain_stats(op)),
            _ => {
                for child in &op.children {
                    self.extract(child)?;
                }
                let children = op
                    .children
                    .iter()
                    .map(|child| self.cache.get(&child.node_id())?.as_ref())
                    .collect::<Option<Vec<_>>>()?;
                extract_operator_stats(op, &children, self.context)
            }
        }
    }
}

impl std::fmt::Debug for RelationStatsExtractor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelationStatsExtractor")
            .field("cache", &self.cache)
            .finish_non_exhaustive()
    }
}
