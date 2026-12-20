//! Statistics propagation (DuckDB's `StatisticsPropagator`): column statistics of the
//! scans are propagated up through the expressions and operators of the plan. On the
//! way, comparisons whose outcome the statistics decide are folded, filters that are
//! always true are removed, subtrees that cannot produce rows become empty results and
//! joins derive filters for their inputs.
//!
//! The statistics callbacks DuckDB attaches to functions live in [`function`], keyed by
//! the function name.

mod arithmetic;
mod compressed_materialization;
mod execute_aggregates;
mod expression;
mod filter_statistics;
mod function;
mod geometry;
mod nested;
mod scalar_bounds;
mod scan;

pub use arithmetic::DivisionSettings;
pub use scan::check_scan_filter;

pub(crate) use filter_statistics::needs_filter_statistics;

pub(crate) use expression::pushdown_extract_statistics;
pub use function::WithoutStatistics;
mod operator;

use std::cmp::Ordering;
use std::collections::HashMap;

use roastedduck_common::Result;
use roastedduck_planner::{ColumnBinding, LogicalOperator};
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult, NumericValue};
use roastedduck_types::Value;

use crate::optimizer::Optimizer;

/// Cardinality bounds of an operator's output (DuckDB's `NodeStatistics`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NodeStatistics {
    pub estimated_cardinality: Option<u64>,
    pub max_cardinality: Option<u64>,
}

impl NodeStatistics {
    /// Statistics with both an estimate and a maximum.
    pub const fn new(estimated_cardinality: u64, max_cardinality: u64) -> Self {
        Self {
            estimated_cardinality: Some(estimated_cardinality),
            max_cardinality: Some(max_cardinality),
        }
    }
}

struct CteStatistics {
    columns: Vec<Option<BaseStatistics>>,
    rows: Option<NodeStatistics>,
}

/// Propagates statistics through a plan (DuckDB's `StatisticsPropagator`).
pub struct StatisticsPropagator<'a> {
    optimizer: &'a Optimizer,
    simplify_filters: bool,
    filter_bindings_changed: bool,
    /// A removed predicate or aggregate argument can leave its scan column unused.
    pub(crate) removed_expressions: bool,
    /// The statistics of every column binding seen so far.
    statistics_map: HashMap<ColumnBinding, BaseStatistics>,
    /// Each reference gets its own copy so filters on one read never narrow another.
    cte_stats: HashMap<u64, CteStatistics>,
    /// Whether propagated statistics are attached to their expressions under
    /// `debug_verify_stats` (2.0.1 suspends it where statistics only narrow a join).
    attach_verification_stats: bool,
    /// The cardinality statistics of the current node.
    node_stats: Option<NodeStatistics>,
    /// The binding rewrites of compressed materialization, in order; every operator
    /// above the rewritten one applies them when the propagation returns to it.
    replacements: Vec<crate::column_binding_replacer::ColumnBindingReplacer>,
}

impl std::fmt::Debug for StatisticsPropagator<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatisticsPropagator")
            .field("statistics_map", &self.statistics_map.len())
            .finish_non_exhaustive()
    }
}

impl<'a> StatisticsPropagator<'a> {
    /// A propagator for `root`, whose types are resolved first.
    pub fn new(optimizer: &'a Optimizer, root: &mut LogicalOperator) -> Result<Self> {
        root.resolve_operator_types()?;
        Ok(Self::empty(optimizer))
    }

    fn empty(optimizer: &'a Optimizer) -> Self {
        Self {
            optimizer,
            statistics_map: HashMap::new(),
            cte_stats: HashMap::new(),
            simplify_filters: false,
            filter_bindings_changed: false,
            removed_expressions: false,
            attach_verification_stats: true,
            node_stats: None,
            replacements: Vec::new(),
        }
    }

    /// Test a copy using only base-column bounds. A predicate above the
    /// scan may remove precisely the values that could cause an error.
    pub(crate) fn argument_can_throw(
        optimizer: &'a Optimizer,
        mut argument: roastedduck_planner::Expression,
        columns: HashMap<ColumnBinding, BaseStatistics>,
    ) -> Result<bool> {
        if columns.is_empty() {
            return Ok(true);
        }
        let mut propagator = Self::empty(optimizer);
        propagator.statistics_map = columns;
        propagator.attach_verification_stats = false;
        propagator.propagate_expression(&mut argument)?;
        Ok(roastedduck_planner::expression::can_throw(&argument))
    }

    /// Run the early pass without inserting compression projections or join filters.
    pub(crate) fn simplify_filters(mut self, plan: &mut LogicalOperator) -> Result<bool> {
        self.simplify_filters = true;
        self.propagate_statistics(plan)?;
        Ok(self.filter_bindings_changed)
    }

    /// Propagates statistics through child `index` of `node`, then rewrites the bindings
    /// in `node`'s expressions that compressed materialization below changed (DuckDB's
    /// `ColumnBindingReplacer` over the whole plan).
    fn propagate_child(
        &mut self,
        node: &mut LogicalOperator,
        index: usize,
    ) -> Result<Option<NodeStatistics>> {
        let start = self.replacements.len();
        let Some(child) = node.children.get_mut(index) else {
            return Ok(None);
        };
        let result = self.propagate_statistics(child)?;
        for replacer in &self.replacements[start..] {
            node.for_each_expression_mut(|expression| replacer.visit_expression(expression));
        }
        Ok(result)
    }

    /// The statistics of the column bindings (DuckDB's `GetStatisticsMap`).
    /// `StatisticsPropagator::ResetAdditiveStatistics`: an operator that can emit an input
    /// row more than once invalidates the additive statistics of its pass-through columns.
    pub(super) fn reset_additive_statistics(&mut self, bindings: &[ColumnBinding]) {
        for binding in bindings {
            if let Some(stats) = self.statistics_map.get_mut(binding) {
                stats.reset_additive_statistics();
            }
        }
    }

    pub fn into_statistics_map(self) -> HashMap<ColumnBinding, BaseStatistics> {
        self.statistics_map
    }
}

/// The minimum of numeric statistics with a valid range.
fn numeric_min(stats: &BaseStatistics) -> Option<NumericValue> {
    stats.numeric().and_then(|numeric| numeric.min)
}

/// The maximum of numeric statistics with a valid range.
fn numeric_max(stats: &BaseStatistics) -> Option<NumericValue> {
    stats.numeric().and_then(|numeric| numeric.max)
}

/// Whether numeric statistics have a valid range (DuckDB's `NumericStats::HasMinMax`).
fn has_min_max(stats: &BaseStatistics) -> bool {
    stats
        .numeric()
        .is_some_and(roastedduck_storage::statistics::NumericStats::has_min_max)
}

/// Sets the minimum of numeric statistics (DuckDB's `NumericStats::SetMin`); a NULL value
/// makes it unknown.
fn set_min(stats: &mut BaseStatistics, value: Option<NumericValue>) {
    if let Some(numeric) = stats.numeric_mut() {
        numeric.min = value;
    }
}

/// Sets the maximum of numeric statistics (DuckDB's `NumericStats::SetMax`).
fn set_max(stats: &mut BaseStatistics, value: Option<NumericValue>) {
    if let Some(numeric) = stats.numeric_mut() {
        numeric.max = value;
    }
}

/// `left > right` for two bounds of the same type.
fn greater(left: NumericValue, right: NumericValue) -> bool {
    left.compare(right) == Some(Ordering::Greater)
}

/// `left >= right` for two bounds of the same type.
fn greater_equal(left: NumericValue, right: NumericValue) -> bool {
    matches!(left.compare(right), Some(Ordering::Greater | Ordering::Equal))
}

/// The two sentinel values of temporal types, in their storage type.
fn temporal_infinities(ty: roastedduck_types::LogicalTypeId) -> Option<[NumericValue; 2]> {
    use roastedduck_types::{Date, LogicalTypeId as T, Timestamp};
    Some(match ty {
        T::Date => [
            NumericValue::I32(Date::NEG_INFINITY.0),
            NumericValue::I32(Date::INFINITY.0),
        ],
        T::Timestamp
        | T::TimestampNs
        | T::TimestampMs
        | T::TimestampSec
        | T::TimestampTz
        | T::TimestampTzNs => [
            NumericValue::I64(Timestamp::NEG_INFINITY.0),
            NumericValue::I64(Timestamp::INFINITY.0),
        ],
        _ => return None,
    })
}

/// The bound of a constant for statistics of its type.
fn numeric_value(value: &Value) -> Option<NumericValue> {
    NumericValue::from_value(value)
}

/// Whether a prune result means the filter never passes a row.
const fn is_always_false(result: FilterPropagateResult) -> bool {
    matches!(
        result,
        FilterPropagateResult::FilterAlwaysFalse | FilterPropagateResult::FilterFalseOrNull
    )
}
