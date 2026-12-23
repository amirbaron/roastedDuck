//! The hypergraph whose edges connect sets of relations that can be joined (DuckDB's
//! `QueryGraphEdges`).

use super::join_model::JoinModel;
use super::join_operator::OperatorType;
use super::predicate::PredicateSource;
use super::relation_set::{RelationSets, SetId};
use super::union_find::UnionFind;

/// A way to join a plan with one that has the relations of `neighbor` (DuckDB's
/// `NeighborInfo`).
#[derive(Debug)]
pub struct Edge {
    pub neighbor: SetId,
    /// The original join that is applied; without one, the predicates are.
    pub operator: Option<usize>,
    /// Whether the optimizer introduced it as a cross product.
    pub is_generated: bool,
    pub predicates: Vec<usize>,
}

/// The edges from one set of relations.
#[derive(Debug)]
struct Source {
    set: SetId,
    /// The relations of `set`, by which the sources are sorted: the order in which DuckDB
    /// visits edges decides between equally cheap plans.
    relations: Vec<usize>,
    edges: Vec<Edge>,
}

#[derive(Debug)]
pub struct QueryGraph {
    /// The sources by their smallest relation.
    sources: Vec<Vec<Source>>,
    /// The relations edges connect.
    components: UnionFind,
    has_original_cross_products: bool,
}

impl QueryGraph {
    /// `CreateHyperGraphEdges`.
    pub fn new(model: &JoinModel, relation_count: usize, sets: &mut RelationSets) -> Self {
        let mut graph = Self {
            sources: (0..relation_count).map(|_| Vec::new()).collect(),
            components: UnionFind::new(relation_count),
            has_original_cross_products: false,
        };
        for (index, predicate) in model.predicates.iter().enumerate() {
            if let Some([left, right]) = predicate.sides
                && !sets.intersects(left, right)
                && model.applied_with(predicate).is_none()
            {
                graph.connect([left, right], Some(index), None, false, sets);
            }
        }
        for (index, operator) in model.operators.iter().enumerate() {
            if !operator.must_apply {
                continue;
            }
            let sides = [operator.left_total_set, operator.right_total_set];
            let mut predicates = operator
                .predicates
                .iter()
                .copied()
                .filter(|&predicate| {
                    let predicate = &model.predicates[predicate];
                    predicate.source != PredicateSource::Residual && predicate.sides.is_some()
                })
                .peekable();
            if predicates.peek().is_none() {
                graph.connect(sides, None, Some(index), false, sets);
            }
            for predicate in predicates {
                graph.connect(sides, Some(predicate), Some(index), false, sets);
            }
        }
        graph
    }

    /// Adds edges in both directions.
    fn connect(
        &mut self,
        [left, right]: [SetId; 2],
        predicate: Option<usize>,
        operator: Option<usize>,
        is_generated: bool,
        sets: &RelationSets,
    ) {
        self.add_edge(left, right, predicate, operator, is_generated, sets);
        self.add_edge(right, left, predicate, operator, is_generated, sets);
        self.components
            .merge_all(sets.relations(left).chain(sets.relations(right)));
    }

    fn add_edge(
        &mut self,
        from: SetId,
        neighbor: SetId,
        predicate: Option<usize>,
        operator: Option<usize>,
        is_generated: bool,
        sets: &RelationSets,
    ) {
        let relations: Vec<_> = sets.relations(from).collect();
        let Some(sources) = relations.first().map(|&first| &mut self.sources[first]) else {
            return;
        };
        let position = sources
            .binary_search_by(|source| source.relations.cmp(&relations))
            .unwrap_or_else(|position| {
                sources.insert(
                    position,
                    Source {
                        set: from,
                        relations,
                        edges: Vec::new(),
                    },
                );
                position
            });
        let edges = &mut sources[position].edges;
        let existing = edges.iter_mut().find(|edge| {
            edge.neighbor == neighbor && edge.operator == operator && edge.is_generated == is_generated
        });
        match existing {
            Some(edge) => edge.predicates.extend(predicate),
            None => edges.push(Edge {
                neighbor,
                operator,
                is_generated,
                predicates: predicate.into_iter().collect(),
            }),
        }
    }

    /// The edges that start in `set`.
    fn edges_from<'a>(&'a self, set: SetId, sets: &'a RelationSets) -> impl Iterator<Item = &'a Edge> + 'a {
        sets.relations(set)
            .flat_map(|relation| &self.sources[relation])
            .filter(move |source| sets.contains(set, source.set))
            .flat_map(|source| &source.edges)
    }

    /// The edges that connect the two sets.
    pub fn connections<'a>(
        &'a self,
        left: SetId,
        right: SetId,
        sets: &'a RelationSets,
    ) -> impl Iterator<Item = &'a Edge> + 'a {
        self.edges_from(left, sets)
            .filter(move |edge| sets.contains(right, edge.neighbor))
    }

    /// The sets `set` has edges to, each represented by its smallest relation, except those
    /// for which it is in `excluded`.
    pub fn neighbors(&self, set: SetId, excluded: SetId, sets: &mut RelationSets) -> SetId {
        let neighbors: Vec<_> = self
            .edges_from(set, sets)
            .filter_map(|edge| sets.first(edge.neighbor))
            .filter(|&relation| !sets.contains_relation(excluded, relation))
            .collect();
        sets.of(neighbors)
    }

    /// Whether the relations cannot all be joined without a cross product.
    pub fn requires_cross_product(&mut self) -> bool {
        !self.components.is_connected()
    }

    /// Adds an edge for a cross product the original plan does not have.
    pub fn add_cross_product(&mut self, left: SetId, right: SetId, sets: &RelationSets) {
        self.connect([left, right], None, None, true, sets);
    }

    /// Adds edges for the cross products of the original plan, once, if the others are not
    /// enough to join all relations. Whether they are legal is checked when they are used.
    /// Returns whether there are new ones (`ActivateRequiredCrossProducts`).
    pub fn add_original_cross_products(&mut self, model: &JoinModel, sets: &mut RelationSets) -> bool {
        if std::mem::replace(&mut self.has_original_cross_products, true) {
            return false;
        }
        let mut is_changed = false;
        for (index, operator) in model.operators.iter().enumerate() {
            if operator.operator_type != OperatorType::CrossProduct {
                continue;
            }
            let [left, right] = [operator.left_relations, operator.right_relations]
                .map(|set| sets.relations(set).collect::<Vec<_>>());
            for &left in &left {
                for &right in &right {
                    let pair = [sets.single(left), sets.single(right)];
                    self.connect(pair, None, Some(index), false, sets);
                }
            }
            is_changed = true;
        }
        is_changed
    }
}
