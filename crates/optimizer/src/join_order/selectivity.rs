//! The selectivity of the predicates of inner joins (the denominators of DuckDB's
//! `CardinalityEstimator`).

use std::collections::HashSet;

use roastedduck_ast::ExpressionType;

use super::cardinality_value::CardinalityValue;
use super::domain::Domain;
use super::join_model::JoinModel;
use super::relation_set::{RelationSets, SetId};

/// The pairs of rows a comparison keeps, `distinct` the size of the domain (DuckDB's
/// `ApplyComparisonRatio`).
pub fn comparison_selectivity(
    base: CardinalityValue,
    comparison: Option<ExpressionType>,
    distinct: f64,
) -> CardinalityValue {
    use ExpressionType as E;
    let value = CardinalityValue::new;
    match comparison {
        Some(E::CompareNotequal | E::CompareDistinctFrom) => {
            if distinct > 1.0 {
                base * value(distinct - 1.0) / value(distinct)
            } else {
                base
            }
        }
        Some(E::CompareLessthan | E::CompareGreaterthan) => base / value(2.0),
        Some(E::CompareLessthanorequalto | E::CompareGreaterthanorequalto) => {
            base * value(distinct + 1.0) / value(2.0 * distinct)
        }
        _ => base / value(distinct),
    }
}

/// The domains of the columns that connect two relations (DuckDB's
/// `CompositeJoinPairStats`). Several columns together are likely a key of the smaller
/// relation: then they are as selective as it has rows, not as the product of their domains.
#[derive(Debug, Clone, Copy)]
pub struct PairDomains {
    /// The rows of the smaller relation.
    key_rows: f64,
    first: f64,
    largest: f64,
}

impl PairDomains {
    /// A key has about as many values as its columns. Many more rows than that belong to
    /// two fact tables, neither of which has a key among the columns.
    const MAX_ROWS_TO_DOMAIN_RATIO: f64 = 8.0;

    pub fn new(pair: SetId, leaf_rows: &[CardinalityValue], sets: &RelationSets) -> Self {
        Self {
            key_rows: sets
                .relations(pair)
                .map(|relation| leaf_rows[relation].as_f64())
                .map(|rows| if rows == 0.0 { 1.0 } else { rows })
                .fold(f64::MAX, f64::min),
            first: 0.0,
            largest: 0.0,
        }
    }

    pub fn register(&mut self, distinct: f64) {
        if self.first == 0.0 {
            self.first = distinct;
        }
        self.largest = self.largest.max(distinct);
    }

    fn is_key(&self) -> bool {
        self.largest > 0.0 && self.key_rows <= self.largest * Self::MAX_ROWS_TO_DOMAIN_RATIO
    }

    /// The selectivity of the columns as a key.
    pub fn key_selectivity(&self) -> Option<CardinalityValue> {
        self.is_key()
            .then(|| CardinalityValue::one() / CardinalityValue::new(self.key_rows))
    }
}

/// A predicate of an inner join or a filter that compares two sets of relations.
#[derive(Debug)]
struct SelectivityEdge {
    set: SetId,
    /// The join it is applied with.
    operator: Option<usize>,
    endpoints: [SetId; 2],
    comparison: Option<ExpressionType>,
    distinct: f64,
    /// The size of the domain, if it was observed.
    observed: Option<u64>,
    equality_class: Option<usize>,
    /// The two relations, if several equalities connect them.
    composite_pair: Option<SetId>,
}

/// The part of the relations some edges connect.
#[derive(Debug, Clone, Copy)]
struct Subgraph {
    relations: SetId,
    selectivity: CardinalityValue,
}

#[derive(Debug)]
struct PairState {
    pair: SetId,
    domains: PairDomains,
    is_capped: bool,
}

/// What was applied while the edges of one set are visited.
#[derive(Debug, Default)]
struct State {
    subgraphs: Vec<Subgraph>,
    classes: Vec<usize>,
    pairs: Vec<PairState>,
    unused_domains: HashSet<u64>,
}

#[derive(Debug)]
pub struct SelectivityEstimator<'a> {
    model: &'a JoinModel,
    leaf_rows: Vec<CardinalityValue>,
    edges: Vec<SelectivityEdge>,
}

impl<'a> SelectivityEstimator<'a> {
    pub fn new(
        model: &'a JoinModel,
        domains: &[Domain],
        leaf_rows: &[CardinalityValue],
        sets: &mut RelationSets,
    ) -> Self {
        let mut edges = Vec::new();
        for domain in domains {
            for predicate in domain.predicates.iter().map(|&index| &model.predicates[index]) {
                let Some(sides) = predicate.endpoints() else {
                    continue;
                };
                if !predicate.is_inner() || predicate.is_residual() {
                    continue;
                }
                let mut endpoints = sides;
                for (endpoint, column) in endpoints.iter_mut().zip(predicate.columns) {
                    if let Some(column) = column {
                        *endpoint = sets.single(column.relation);
                    }
                }
                let composite_pair = predicate
                    .key
                    .filter(|key| predicate.equality_class.is_some() && key[0].relation != key[1].relation)
                    .map(|key| sets.of(key.map(|column| column.relation)))
                    .filter(|&pair| model.has_composite_equality(pair));
                edges.push(SelectivityEdge {
                    set: predicate.set,
                    operator: model.applied_with(predicate),
                    endpoints,
                    comparison: predicate.comparison,
                    distinct: domain.distinct_count(),
                    observed: domain.is_observed().then(|| domain.distinct_count() as u64),
                    equality_class: predicate.equality_class,
                    composite_pair,
                });
            }
        }
        Self {
            model,
            leaf_rows: leaf_rows.to_vec(),
            edges,
        }
    }

    /// The selectivity of the predicates that `set` includes (`GetSelectivity`).
    pub fn estimate(&self, set: SetId, sets: &mut RelationSets) -> CardinalityValue {
        let mut state = State::default();
        for edge in &self.edges {
            if sets.contains(set, edge.set)
                && edge
                    .operator
                    .is_none_or(|operator| self.model.operators[operator].is_completed_by(set, sets))
            {
                self.apply(edge, set, &mut state, sets);
            }
        }
        let selectivity = state
            .subgraphs
            .iter()
            .map(|subgraph| subgraph.selectivity)
            .reduce(|product, selectivity| product * selectivity)
            .unwrap_or(CardinalityValue::one());
        selectivity / CardinalityValue::new(1.0 + state.unused_domains.len() as f64)
    }

    /// `ProcessSelectivityEdge`: the edges form a spanning tree of the relations, starting
    /// from the largest domains; those that close a circle are redundant or correlated.
    fn apply(&self, edge: &SelectivityEdge, set: SetId, state: &mut State, sets: &mut RelationSets) {
        let is_applied = edge
            .equality_class
            .is_some_and(|class| state.classes.contains(&class));
        if let [subgraph] = state.subgraphs.as_mut_slice()
            && subgraph.relations == set
        {
            apply_keys(subgraph, &mut state.pairs, sets);
            if is_applied
                || edge
                    .composite_pair
                    .is_some_and(|pair| is_capped(&state.pairs, pair))
            {
                return;
            }
            state.unused_domains.extend(edge.observed);
            return;
        }
        if let Some(class) = edge.equality_class
            && !is_applied
        {
            state.classes.push(class);
        }
        if let Some(pair) = edge.composite_pair {
            self.register_pair(pair, edge.distinct, state, sets);
        }
        let mut connected = (0..state.subgraphs.len()).filter(|&index| {
            edge.endpoints
                .iter()
                .any(|&endpoint| sets.contains(state.subgraphs[index].relations, endpoint))
        });
        let connected = (connected.next(), connected.next());
        let [left, right] = edge.endpoints;
        let index = match connected {
            (None, _) => {
                state.subgraphs.push(Subgraph {
                    relations: sets.union(left, right),
                    selectivity: comparison_selectivity(
                        CardinalityValue::one(),
                        edge.comparison,
                        edge.distinct,
                    ),
                });
                state.subgraphs.len() - 1
            }
            (Some(index), None) => {
                let subgraph = &mut state.subgraphs[index];
                let contains = [left, right].map(|endpoint| sets.contains(subgraph.relations, endpoint));
                if contains != [true, true] {
                    subgraph.selectivity =
                        comparison_selectivity(subgraph.selectivity, edge.comparison, edge.distinct);
                    let added = if contains[1] { left } else { right };
                    subgraph.relations = sets.union(subgraph.relations, added);
                }
                index
            }
            (Some(index), Some(other)) => {
                let other = state.subgraphs.remove(other);
                let subgraph = &mut state.subgraphs[index];
                subgraph.selectivity = comparison_selectivity(
                    subgraph.selectivity * other.selectivity,
                    edge.comparison,
                    edge.distinct,
                );
                subgraph.relations = sets.union(subgraph.relations, other.relations);
                index
            }
        };
        apply_keys(&mut state.subgraphs[index], &mut state.pairs, sets);
    }

    fn register_pair(&self, pair: SetId, distinct: f64, state: &mut State, sets: &RelationSets) {
        let position = state
            .pairs
            .iter()
            .position(|state| state.pair == pair)
            .unwrap_or_else(|| {
                state.pairs.push(PairState {
                    pair,
                    domains: PairDomains::new(pair, &self.leaf_rows, sets),
                    is_capped: false,
                });
                state.pairs.len() - 1
            });
        state.pairs[position].domains.register(distinct);
    }
}

fn is_capped(pairs: &[PairState], pair: SetId) -> bool {
    pairs.iter().any(|state| state.pair == pair && state.is_capped)
}

/// If several columns that connect two relations look like a key, raises the selectivity of
/// the first of them to that of the key (`ApplyCompositeJoinPairCaps`).
fn apply_keys(subgraph: &mut Subgraph, pairs: &mut [PairState], sets: &RelationSets) {
    for state in pairs {
        let domains = &state.domains;
        if state.is_capped
            || !sets.contains(subgraph.relations, state.pair)
            || !domains.is_key()
            || domains.first > domains.key_rows
        {
            continue;
        }
        if domains.first < domains.key_rows {
            subgraph.selectivity = subgraph.selectivity * CardinalityValue::new(domains.first)
                / CardinalityValue::new(domains.key_rows);
        }
        state.is_capped = true;
    }
}
