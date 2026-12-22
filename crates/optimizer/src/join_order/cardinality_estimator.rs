//! Join cardinality estimation (DuckDB's `CardinalityEstimator`): the product of the
//! relations' cardinalities divided by the total domains (distinct counts) of the joined
//! column equivalence classes.

use std::collections::{HashMap, HashSet};

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_planner::{ColumnBinding, Expression, ExpressionKind};

use super::cardinality_value::Product;
use super::query_graph_manager::FilterInfo;
use super::relation_set::RelationSet;
use super::relation_statistics::{DistinctCount, DomainSource, RelationStats, comparison_type};

/// The selectivity assumed for SEMI and ANTI joins (DuckDB's
/// `CardinalityEstimator::DEFAULT_SEMI_ANTI_SELECTIVITY`).
pub const DEFAULT_SEMI_ANTI_SELECTIVITY: f64 = 5.0;

/// Columns known equal through join filters and their total domain (DuckDB's
/// `RelationsSetToStats`).
#[derive(Clone, Debug)]
struct RelationsSetToStats {
    equivalent_relations: HashSet<ColumnBinding>,
    domain: DistinctCount,
    /// Indexes into the filter infos.
    filters: Vec<usize>,
}

impl RelationsSetToStats {
    fn new(equivalent_relations: HashSet<ColumnBinding>) -> Self {
        Self {
            equivalent_relations,
            domain: DistinctCount::fallback(u64::MAX),
            filters: Vec::new(),
        }
    }
}

/// A filter with the total domain of its equivalence class (DuckDB's
/// `FilterInfoWithTotalDomains`).
#[derive(Clone, Copy, Debug)]
struct FilterWithTotalDomains {
    filter: usize,
    domain: DistinctCount,
}

impl FilterWithTotalDomains {
    fn total_domain(&self) -> f64 {
        self.domain.count.max(1) as f64
    }
}

/// A connected part of the set being estimated (DuckDB's `Subgraph2Denominator`).
#[derive(Clone, Debug)]
struct Subgraph {
    relations: RelationSet,
    denom: Product,
}

/// Only equalities between columns (possibly through lossless casts) are
/// transitive. A predicate on a computed value may have the same statistics
/// binding without implying equality of the underlying columns.
pub(super) fn equality_binding(mut expr: &Expression) -> Option<ColumnBinding> {
    while let ExpressionKind::Cast(cast) = &expr.kind {
        if cast.try_cast
            || !crate::expression_util::cast_is_invertible(&cast.child.return_type, &expr.return_type)
        {
            return None;
        }
        expr = &cast.child;
    }
    expr.as_column_ref().filter(|c| c.depth == 0).map(|c| c.binding)
}

#[derive(Default)]
pub(super) struct EqualityGroups(HashMap<ColumnBinding, ColumnBinding>);

impl EqualityGroups {
    pub(super) fn root(&mut self, mut key: ColumnBinding) -> ColumnBinding {
        while let Some(&parent) = self.0.get(&key) {
            if let Some(&grandparent) = self.0.get(&parent) {
                self.0.insert(key, grandparent);
            }
            key = parent;
        }
        key
    }

    pub(super) fn connect(&mut self, lhs: &Expression, rhs: &Expression) -> Option<ColumnBinding> {
        let left = self.root(equality_binding(lhs)?);
        let right = self.root(equality_binding(rhs)?);
        if left != right {
            self.0.insert(left.max(right), left.min(right));
        }
        Some(left)
    }
}

pub(super) fn is_equality(cmp: ExpressionType) -> bool {
    matches!(
        cmp,
        ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
    )
}

pub(super) fn comparison_denominator(comparison: ExpressionType, d: f64) -> f64 {
    match comparison {
        ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom => d,
        ExpressionType::CompareNotequal | ExpressionType::CompareDistinctFrom if d > 1.0 => d / (d - 1.0),
        ExpressionType::CompareLessthan | ExpressionType::CompareGreaterthan => 2.0,
        ExpressionType::CompareLessthanorequalto | ExpressionType::CompareGreaterthanorequalto => {
            2.0 * d / (d + 1.0)
        }
        _ => 1.0,
    }
}

fn equality_classes(filters: &[FilterInfo]) -> Vec<Option<ColumnBinding>> {
    let mut groups = EqualityGroups::default();
    let mut classes = vec![None; filters.len()];
    for (index, filter) in filters.iter().enumerate() {
        if filter.join_type != JoinType::Inner || filter.left_set.is_none() || filter.right_set.is_none() {
            continue;
        }
        let Some(expr) = &filter.filter else { continue };
        if !matches!(
            expr.expression_type,
            ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
        ) {
            continue;
        }
        let ExpressionKind::Comparison(c) = &expr.kind else {
            continue;
        };
        classes[index] = groups.connect(&c.left, &c.right);
    }
    // An equality added later can merge two earlier components.
    for class in classes.iter_mut().flatten() {
        *class = groups.root(*class);
    }
    classes
}

/// Estimates join cardinalities (DuckDB's `CardinalityEstimator`).
#[derive(Debug, Default)]
pub struct CardinalityEstimator {
    relation_set_stats: Vec<RelationsSetToStats>,
    equality_classes: Vec<Option<ColumnBinding>>,
    /// Keep fractional and very large estimates until the conversion to rows.
    relation_set_cardinality: HashMap<RelationSet, Product>,
}

impl CardinalityEstimator {
    /// Whether a filter has no relations on either side (DuckDB's `EmptyFilter`).
    fn empty_filter(filter: &FilterInfo) -> bool {
        filter.left_set.is_none() && filter.right_set.is_none()
    }

    /// DuckDB's `SingleColumnFilter`.
    fn single_column_filter(filter: &FilterInfo) -> bool {
        if filter.left_set.is_some() && filter.right_set.is_some() && filter.set.count() > 1 {
            return false;
        }
        if Self::empty_filter(filter) {
            return false;
        }
        !matches!(filter.join_type, JoinType::Semi | JoinType::Anti)
    }

    /// DuckDB's `AddRelationStats`.
    fn add_relation_stats(&mut self, filter: &FilterInfo) {
        if self
            .relation_set_stats
            .iter()
            .any(|stats| stats.equivalent_relations.contains(&filter.left_binding))
        {
            return;
        }
        self.relation_set_stats
            .push(RelationsSetToStats::new(HashSet::from([filter.left_binding])));
    }

    /// DuckDB's `DetermineMatchingEquivalentSets`.
    fn matching_equivalent_sets(&self, filter: &FilterInfo) -> Vec<usize> {
        self.relation_set_stats
            .iter()
            .enumerate()
            .filter(|(_, stats)| {
                stats.equivalent_relations.contains(&filter.left_binding)
                    || stats.equivalent_relations.contains(&filter.right_binding)
            })
            .map(|(index, _)| index)
            .collect()
    }

    /// DuckDB's `AddToEquivalenceSets`.
    fn add_to_equivalence_sets(&mut self, filter_index: usize, filter: &FilterInfo, matching: &[usize]) {
        match matching {
            [first, second, ..] => {
                let moved: Vec<ColumnBinding> = self.relation_set_stats[*second]
                    .equivalent_relations
                    .drain()
                    .collect();
                let filters = std::mem::take(&mut self.relation_set_stats[*second].filters);
                self.relation_set_stats[*first].equivalent_relations.extend(moved);
                self.relation_set_stats[*first].filters.extend(filters);
                self.relation_set_stats[*first].filters.push(filter_index);
            }
            [single] => {
                let stats = &mut self.relation_set_stats[*single];
                stats.equivalent_relations.insert(filter.left_binding);
                stats.equivalent_relations.insert(filter.right_binding);
                stats.filters.push(filter_index);
            }
            [] => {
                let mut stats =
                    RelationsSetToStats::new(HashSet::from([filter.left_binding, filter.right_binding]));
                stats.filters.push(filter_index);
                self.relation_set_stats.push(stats);
            }
        }
    }

    /// Groups the join filters' columns into equivalence classes (DuckDB's
    /// `InitEquivalentRelations`).
    pub fn init_equivalent_relations(&mut self, filters: &[FilterInfo]) {
        self.equality_classes = equality_classes(filters);
        let mut comparisons = Vec::new();
        for (index, filter) in filters.iter().enumerate() {
            // A semi/anti join filters the preserved input. Its lookup
            // columns are not members of an inner equality class.
            if matches!(filter.join_type, JoinType::Semi | JoinType::Anti) {
                continue;
            }
            if Self::single_column_filter(filter) {
                self.add_relation_stats(filter);
                continue;
            }
            if Self::empty_filter(filter) {
                continue;
            }
            // Inequalities contribute their own selectivity. They do not
            // establish equality or widen an equality's key domain.
            if filter
                .filter
                .as_ref()
                .and_then(comparison_type)
                .is_some_and(|ty| !is_equality(ty))
            {
                let mut stats =
                    RelationsSetToStats::new(HashSet::from([filter.left_binding, filter.right_binding]));
                stats.filters.push(index);
                comparisons.push(stats);
                continue;
            }
            let matching = self.matching_equivalent_sets(filter);
            self.add_to_equivalence_sets(index, filter, &matching);
        }
        self.relation_set_stats.extend(comparisons);
        self.relation_set_stats
            .retain(|stats| !stats.equivalent_relations.is_empty());
    }

    /// Records a base relation's cardinality and distinct counts (DuckDB's
    /// `InitCardinalityEstimatorProps`).
    pub fn init_cardinality_estimator_props(&mut self, set: &RelationSet, stats: &RelationStats) {
        self.relation_set_cardinality
            .insert(set.clone(), Product::new(stats.cardinality as f64));
        self.update_total_domains(set, stats);
    }

    /// Only narrow an equality class when every member has a direct bound
    /// and a known original domain. A generic scan selectivity alone cannot
    /// justify tightening the denominator as well.
    pub fn restrict_filter_domains(&mut self, stats: &[RelationStats], filters: &[FilterInfo]) {
        for class in &mut self.relation_set_stats {
            if class.filters.is_empty() || !class.filters.iter().all(|&idx| {
                let edge=&filters[idx];
                edge.join_type==JoinType::Inner && edge.filter.as_ref().is_some_and(|expr|
                    matches!(expr.expression_type, ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom)
                    && matches!(&expr.kind, roastedduck_planner::ExpressionKind::Comparison(c) if c.left.as_column_ref().is_some() && c.right.as_column_ref().is_some()))
            }) {continue;}
            let bound = class.equivalent_relations.iter().try_fold(0, |maximum, binding| {
                let column = stats
                    .get(binding.table_index as usize)?
                    .columns
                    .get(binding.column_index as usize)?;
                if column.total.source == DomainSource::Cardinality {
                    return None;
                }
                Some(maximum.max(column.evidence.direct?))
            });
            if let Some(bound) = bound {
                class.domain.count = class.domain.count.min(bound);
            }
        }
        // Process equality edges first. A broad range condition must not
        // take the place of the equality when building the denominator.
        self.relation_set_stats.sort_by_cached_key(|group| {
            let range_only = !group.filters.is_empty()
                && group.filters.iter().all(|&i| {
                    filters[i]
                        .filter
                        .as_ref()
                        .and_then(comparison_type)
                        .is_some_and(|ty| !is_equality(ty))
                });
            (range_only, std::cmp::Reverse(group.domain.count))
        });
    }

    /// DuckDB's `UpdateTotalDomains`.
    fn update_total_domains(&mut self, set: &RelationSet, stats: &RelationStats) {
        let Some(&relation_id) = set.relations().first() else {
            return;
        };
        for (column, distinct) in stats.columns.iter().enumerate() {
            let key = ColumnBinding::new(relation_id as u64, column as u64);
            // A column can contribute to an equality component and to
            // separate range comparisons. Each needs its own domain.
            for domain in &mut self.relation_set_stats {
                if domain.equivalent_relations.contains(&key) {
                    domain.domain = domain.domain.combine(distinct.total);
                }
            }
        }
    }

    fn leaf(&self, relation: usize) -> Product {
        self.relation_set_cardinality
            .get(&RelationSet::single(relation))
            .copied()
            .unwrap_or(Product::ONE)
    }

    /// Whether an edge touches a subgraph (DuckDB's `EdgeConnects`).
    fn edge_connects(filter: &FilterInfo, subgraph: &Subgraph) -> bool {
        filter
            .left_set
            .as_ref()
            .is_some_and(|left| subgraph.relations.contains_set(left))
            || filter
                .right_set
                .as_ref()
                .is_some_and(|right| subgraph.relations.contains_set(right))
    }

    /// DuckDB's `SubgraphsConnectedByEdge`.
    fn subgraphs_connected_by_edge(filter: &FilterInfo, subgraphs: &[Subgraph]) -> Vec<usize> {
        for outer in 0..subgraphs.len() {
            for inner in outer + 1..subgraphs.len() {
                if Self::edge_connects(filter, &subgraphs[outer])
                    && Self::edge_connects(filter, &subgraphs[inner])
                {
                    return vec![outer, inner];
                }
            }
            if Self::edge_connects(filter, &subgraphs[outer]) {
                return vec![outer];
            }
        }
        Vec::new()
    }

    /// DuckDB's `CalculateUpdatedDenom`.
    fn calculate_updated_denom(
        left: &Subgraph,
        right: &Subgraph,
        edge: &FilterWithTotalDomains,
        filter: &FilterInfo,
    ) -> Product {
        let new_denom = left.denom * right.denom;
        match filter.join_type {
            JoinType::Inner => {
                let comparison = filter.filter.as_ref().and_then(comparison_type);
                let Some(comparison) = comparison else {
                    return new_denom * edge.total_domain();
                };
                let d = edge.total_domain();
                new_denom * comparison_denominator(comparison, d)
            }
            _ => new_denom,
        }
    }

    /// Only inner edges contribute to the product of domain factors.
    fn denominator(&self, set: &RelationSet, filters: &[FilterInfo]) -> Product {
        let mut subgraphs: Vec<Subgraph> = Vec::new();
        let mut unused_edge_tdoms: HashSet<u64> = HashSet::new();
        // Edges in order of decreasing total domain.
        let edges: Vec<FilterWithTotalDomains> = self
            .relation_set_stats
            .iter()
            .flat_map(|stats| {
                stats
                    .filters
                    .iter()
                    .filter(|&&filter| set.contains_set(&filters[filter].set))
                    .map(|&filter| FilterWithTotalDomains {
                        filter,
                        domain: stats.domain,
                    })
            })
            .collect();
        let mut applied = HashSet::new();
        for edge in &edges {
            let filter = &filters[edge.filter];
            let class = self.equality_classes[edge.filter];
            if subgraphs.len() == 1 && subgraphs[0].relations == *set {
                // Once connected, a third edge implied by A=B and B=C
                // must not halve the estimated join size again.
                if class.is_some_and(|id| applied.contains(&id)) {
                    continue;
                }
                if edge.domain.source == DomainSource::Observed {
                    unused_edge_tdoms.insert(edge.domain.count);
                }
                continue;
            }
            if let Some(id) = class {
                applied.insert(id);
            }
            let (Some(left_set), Some(right_set)) = (filter.left_set.clone(), filter.right_set.clone())
            else {
                continue;
            };
            let connections = Self::subgraphs_connected_by_edge(filter, &subgraphs);
            match connections.as_slice() {
                [] => {
                    let mut left = Subgraph {
                        relations: left_set.clone(),
                        denom: Product::ONE,
                    };
                    let right = Subgraph {
                        relations: right_set.clone(),
                        denom: Product::ONE,
                    };
                    left.relations = filter.set.clone();
                    left.denom = Self::calculate_updated_denom(&left, &right, edge, filter);
                    subgraphs.push(left);
                }
                [index] => {
                    let mut right = Subgraph {
                        relations: right_set.clone(),
                        denom: Product::ONE,
                    };
                    let left = &subgraphs[*index];
                    if left.relations.contains_set(&right.relations) {
                        right.relations = left_set.clone();
                    }
                    if left.relations.contains_set(&left_set)
                        && filter
                            .right_set
                            .as_ref()
                            .is_some_and(|set| left.relations.contains_set(set))
                    {
                        continue;
                    }
                    let relations = left.relations.union(&right.relations);
                    let mut updated = left.clone();
                    updated.relations = relations;
                    updated.denom = Self::calculate_updated_denom(&updated, &right, edge, filter);
                    subgraphs[*index] = updated;
                }
                [into, delete, ..] => {
                    let to_delete = subgraphs[*delete].clone();
                    let merge = &subgraphs[*into];
                    let mut updated = merge.clone();
                    updated.relations = merge.relations.union(&to_delete.relations);
                    updated.denom = Self::calculate_updated_denom(&updated, &to_delete, edge, filter);
                    subgraphs[*into] = updated;
                    subgraphs.remove(*delete);
                }
            }
        }
        let denom_multiplier = 1.0 + unused_edge_tdoms.len() as f64;
        // Disconnected subgraphs are joined by a cross product. All of
        // their internal selectivities still contribute.
        subgraphs
            .iter()
            .fold(Product::ONE, |product, g| product * g.denom)
            * denom_multiplier
    }

    fn estimate(&mut self, set: &RelationSet, filters: &[FilterInfo]) -> Product {
        if let Some(&estimate) = self.relation_set_cardinality.get(set) {
            return estimate;
        }
        // A semi/anti lookup is optimized separately into one leaf. Never
        // multiply its cardinality into the output of the preserved side.
        let mut lookups = HashSet::new();
        let mut nonempty = 0;
        let mut zero = false;
        for filter in filters {
            if !matches!(filter.join_type, JoinType::Semi | JoinType::Anti) || !set.contains_set(&filter.set)
            {
                continue;
            }
            let Some(right) = &filter.right_set else { continue };
            for &relation in right.relations() {
                if lookups.insert(relation) {
                    if self.leaf(relation).is_zero() {
                        zero |= filter.join_type == JoinType::Semi;
                    } else {
                        nonempty += 1;
                    }
                }
            }
        }
        let numerator = set
            .relations()
            .iter()
            .filter(|&&r| !lookups.contains(&r))
            .fold(Product::ONE, |acc, &r| acc * self.leaf(r));
        let mut result = if zero {
            Product::new(0.0)
        } else {
            numerator / self.denominator(set, filters)
        };
        for _ in 0..nonempty {
            if result.value() <= 1.0 {
                break;
            }
            result = result * super::relation_statistics::DEFAULT_SELECTIVITY;
            if result.value() < 1.0 {
                result = Product::ONE;
            }
        }
        self.relation_set_cardinality.insert(set.clone(), result);
        result
    }

    /// The rows of a join estimated to be empty if each of its empty relations had one row.
    pub fn estimate_populated(&self, set: &RelationSet, filters: &[FilterInfo]) -> f64 {
        let is_lookup = |relation: usize| {
            filters.iter().any(|filter| {
                matches!(filter.join_type, JoinType::Semi | JoinType::Anti)
                    && set.contains_set(&filter.set)
                    && filter
                        .right_set
                        .as_ref()
                        .is_some_and(|right| right.relations().contains(&relation))
            })
        };
        let rows = set
            .relations()
            .iter()
            .filter(|&&relation| !is_lookup(relation))
            .map(|&relation| self.leaf(relation))
            .filter(|leaf| !leaf.is_zero())
            .fold(Product::ONE, |product, leaf| product * leaf);
        (rows / self.denominator(set, filters)).value()
    }

    pub fn estimate_cardinality(&mut self, set: &RelationSet, filters: &[FilterInfo]) -> f64 {
        self.estimate(set, filters).value()
    }

    pub fn estimate_cardinality_rows(&mut self, set: &RelationSet, filters: &[FilterInfo]) -> u64 {
        self.estimate(set, filters).rows()
    }
}
