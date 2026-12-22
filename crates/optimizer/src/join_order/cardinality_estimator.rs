//! The estimated rows of joined relations (DuckDB's `CardinalityEstimator`).
//!
//! Every plan of the same relations has the same estimate. Inner joins multiply the rows of
//! their inputs with the selectivity of all predicates between them. LEFT, SEMI and ANTI
//! joins are boundaries: what is joined below one is estimated first, then its own output,
//! then the predicates above it.

use roastedduck_ast::JoinType;

use super::cardinality_value::CardinalityValue;
use super::domain::{Domain, build_domains};
use super::join_model::JoinModel;
use super::join_operator::{JoinOperator, OperatorType};
use super::relation_set::{RelationSets, SetId, SetMap};
use super::selectivity::{PairDomains, SelectivityEstimator, comparison_selectivity};
use crate::relation_statistics::{DEFAULT_SELECTIVITY, RelationStats, semi_anti_join_fallback};

/// A LEFT, SEMI or ANTI join and what it keeps of the pairs of rows.
#[derive(Debug)]
struct Boundary {
    operator: usize,
    /// The relations of its original inputs.
    scope: SetId,
    selectivity: CardinalityValue,
}

/// A predicate estimated with the default selectivity.
#[derive(Debug)]
struct Residual {
    set: SetId,
    /// The join it is applied with.
    operator: Option<usize>,
}

#[derive(Debug)]
pub struct CardinalityEstimator<'a> {
    model: &'a JoinModel,
    leaf_rows: Vec<CardinalityValue>,
    boundaries: Vec<Boundary>,
    residuals: Vec<Residual>,
    selectivity: SelectivityEstimator<'a>,
    inner_selectivities: SetMap<CardinalityValue>,
    cardinalities: SetMap<CardinalityValue>,
}

impl<'a> CardinalityEstimator<'a> {
    pub fn new(model: &'a JoinModel, relations: &[&RelationStats], sets: &mut RelationSets) -> Self {
        let leaf_rows: Vec<_> = relations
            .iter()
            .map(|stats| CardinalityValue::new(stats.cardinality as f64))
            .collect();
        let mut cardinalities = SetMap::default();
        for (relation, &rows) in leaf_rows.iter().enumerate() {
            cardinalities.insert(sets.single(relation), rows);
        }
        let domains = build_domains(model, relations);
        let mut boundaries = Vec::new();
        for (index, operator) in model.operators.iter().enumerate() {
            let selectivity = match operator.operator_type {
                OperatorType::Inner | OperatorType::CrossProduct => continue,
                OperatorType::Left => {
                    left_join_selectivity(model, index, operator, &domains, &leaf_rows, sets)
                }
                OperatorType::Semi | OperatorType::Anti => CardinalityValue::one(),
            };
            boundaries.push(Boundary {
                operator: index,
                scope: sets.union(operator.left_relations, operator.right_relations),
                selectivity,
            });
        }
        let residuals = model
            .predicates
            .iter()
            .filter(|predicate| {
                predicate.is_residual() && (predicate.operator.is_some() || sets.count(predicate.set) >= 2)
            })
            .map(|predicate| Residual {
                set: predicate.set,
                operator: model.applied_with(predicate),
            })
            .collect();
        Self {
            model,
            selectivity: SelectivityEstimator::new(model, &domains, &leaf_rows, sets),
            leaf_rows,
            boundaries,
            residuals,
            inner_selectivities: SetMap::default(),
            cardinalities,
        }
    }

    /// The rows of the joined relations of `set`.
    pub fn estimate(&mut self, set: SetId, sets: &mut RelationSets) -> CardinalityValue {
        if let Some(&rows) = self.cardinalities.get(set) {
            return rows;
        }
        let rows = match self.last_boundary(set, sets) {
            None => self.estimate_inner_joins(set, sets),
            Some((_, region)) if region != set => {
                let rest = sets.difference(set, region);
                self.estimate(region, sets)
                    * self.estimate(rest, sets)
                    * self.selectivity_between(set, region, rest, sets)
            }
            Some((boundary, _)) => self.estimate_boundary(boundary, set, sets),
        };
        self.cardinalities.insert(set, rows);
        rows
    }

    /// The outermost LEFT, SEMI or ANTI join `set` includes, and the relations of `set`
    /// below it. The scopes are nested or disjoint, and the joins ordered bottom-up.
    fn last_boundary(&self, set: SetId, sets: &mut RelationSets) -> Option<(usize, SetId)> {
        let mut result: Option<(usize, SetId)> = None;
        for (index, boundary) in self.boundaries.iter().enumerate() {
            if !self.model.operators[boundary.operator].is_completed_by(set, sets) {
                continue;
            }
            let region = sets.intersection(set, boundary.scope);
            if result.is_none_or(|(_, last)| sets.count(region) >= sets.count(last)) {
                result = Some((index, region));
            }
        }
        result
    }

    fn estimate_inner_joins(&mut self, set: SetId, sets: &mut RelationSets) -> CardinalityValue {
        let rows = sets
            .relations(set)
            .fold(CardinalityValue::one(), |rows, relation| {
                rows * self.leaf_rows[relation]
            });
        if rows.is_zero() {
            return rows;
        }
        rows * self.inner_selectivity(set, sets)
    }

    fn estimate_boundary(&mut self, index: usize, set: SetId, sets: &mut RelationSets) -> CardinalityValue {
        let operator = &self.model.operators[self.boundaries[index].operator];
        let left = sets.intersection(set, operator.left_relations);
        let right = sets.intersection(set, operator.right_relations);
        let left_rows = self.estimate(left, sets);
        let right_rows = self.estimate(right, sets);
        let rows = match operator.operator_type {
            OperatorType::Left => left_rows.max(left_rows * right_rows * self.boundaries[index].selectivity),
            OperatorType::Anti => semi_anti_join_fallback(left_rows, right_rows.is_zero(), JoinType::Anti),
            _ => semi_anti_join_fallback(left_rows, right_rows.is_zero(), JoinType::Semi),
        };
        // Predicates above the join see its output, including the rows a LEFT join adds.
        rows * self.selectivity_between(set, left, right, sets)
    }

    /// The selectivity of the predicates of inner joins that `set` includes.
    fn inner_selectivity(&mut self, set: SetId, sets: &mut RelationSets) -> CardinalityValue {
        if let Some(&selectivity) = self.inner_selectivities.get(set) {
            return selectivity;
        }
        let mut result = self.selectivity.estimate(set, sets);
        for residual in &self.residuals {
            if sets.contains(set, residual.set)
                && residual
                    .operator
                    .is_none_or(|operator| self.model.operators[operator].is_completed_by(set, sets))
            {
                result *= CardinalityValue::new(DEFAULT_SELECTIVITY);
            }
        }
        self.inner_selectivities.insert(set, result);
        result
    }

    /// The selectivity of the predicates that `set` includes, but not its parts.
    fn selectivity_between(
        &mut self,
        set: SetId,
        left: SetId,
        right: SetId,
        sets: &mut RelationSets,
    ) -> CardinalityValue {
        let combined = self.inner_selectivity(set, sets);
        let left = self.inner_selectivity(left, sets);
        let right = self.inner_selectivity(right, sets);
        CardinalityValue::one().min(combined / left / right)
    }
}

/// The part of the pairs of rows that the conditions of a LEFT join match
/// (`GetLeftJoinSelectivity`).
fn left_join_selectivity(
    model: &JoinModel,
    index: usize,
    operator: &JoinOperator,
    domains: &[Domain],
    leaf_rows: &[CardinalityValue],
    sets: &RelationSets,
) -> CardinalityValue {
    let mut result = CardinalityValue::one();
    let mut groups = Vec::new();
    let mut accounted = Vec::new();
    let mut pairs: Vec<(SetId, CardinalityValue, PairDomains)> = Vec::new();
    for domain in domains {
        for &predicate_index in &domain.predicates {
            let predicate = &model.predicates[predicate_index];
            if predicate.operator != Some(index) {
                continue;
            }
            accounted.push(predicate_index);
            if let Some(group) = predicate.left_equality_group {
                if groups.contains(&group) {
                    continue;
                }
                groups.push(group);
            }
            let distinct = domain.distinct_count();
            let selectivity = comparison_selectivity(CardinalityValue::one(), predicate.comparison, distinct);
            let Some(pair) = predicate.composite_pair else {
                result *= selectivity;
                continue;
            };
            let position = pairs
                .iter()
                .position(|(existing, ..)| *existing == pair)
                .unwrap_or_else(|| {
                    pairs.push((
                        pair,
                        CardinalityValue::one(),
                        PairDomains::new(pair, leaf_rows, sets),
                    ));
                    pairs.len() - 1
                });
            let (_, product, statistics) = &mut pairs[position];
            *product *= selectivity;
            statistics.register(distinct);
        }
    }
    for (_, product, statistics) in pairs {
        result *= statistics.key_selectivity().unwrap_or(product);
    }
    for predicate in &operator.predicates {
        if !accounted.contains(predicate) {
            result *= CardinalityValue::new(DEFAULT_SELECTIVITY);
        }
    }
    for &selectivity in model.left_residuals.get(&index).into_iter().flatten() {
        result *= CardinalityValue::new(selectivity);
    }
    result
}
