//! The search for the cheapest join order (DuckDB's `PlanEnumerator`): the dynamic
//! programming over connected subgraphs of Moerkotte and Neumann's "Dynamic Programming
//! Strikes Back", and [`super::greedy`] for join trees with too many plans.

use std::collections::HashMap;
use std::rc::Rc;

use roastedduck_common::{Error, Result};

use super::JoinOrderSettings;
use super::cardinality_estimator::CardinalityEstimator;
use super::cardinality_value::CardinalityValue;
use super::join_model::JoinModel;
use super::join_operator::OperatorType;
use super::query_graph::{Edge, QueryGraph};
use super::relation_set::{RelationSets, SetId, SetMap};

/// How a join plan combines its inputs.
#[derive(Debug, Clone)]
pub struct JoinStep {
    pub left: SetId,
    pub right: SetId,
    /// The original join that is applied, if it must be; else the predicates are.
    pub operator: Option<usize>,
    pub is_generated: bool,
    pub predicates: Vec<usize>,
}

/// The cheapest plan found for a set of relations (DuckDB's `DPJoinNode`).
#[derive(Debug, Clone)]
pub struct JoinPlan {
    /// `None` for a single relation.
    pub step: Option<JoinStep>,
    pub cost: f64,
    pub cardinality: CardinalityValue,
}

/// The candidate of [`PlanEnumerator::choose_step`]: all edges with the same join.
struct Candidate {
    operator: Option<usize>,
    is_generated: bool,
    priority: u8,
}

impl Candidate {
    fn includes(&self, edge: &Edge) -> bool {
        self.operator == edge.operator && self.is_generated == edge.is_generated
    }
}

/// The dynamic program was stopped as it considered too many plans.
pub struct TooManyPlans;

#[derive(Debug)]
pub struct PlanEnumerator<'a> {
    pub model: &'a JoinModel,
    pub graph: QueryGraph,
    pub sets: RelationSets,
    pub relation_count: usize,
    settings: JoinOrderSettings,
    estimator: CardinalityEstimator<'a>,
    pub plans: SetMap<JoinPlan>,
    pair_count: usize,
    /// All subsets of a set of neighbors.
    subsets: HashMap<SetId, Rc<[SetId]>>,
}

impl<'a> PlanEnumerator<'a> {
    /// Pairs of plans the dynamic program considers before it gives way to the greedy search.
    const MAX_PAIRS: usize = 10_000;

    /// The dynamic program would consider more than [`Self::MAX_PAIRS`] pairs for a plan with
    /// so many neighbors: all their subsets.
    const MAX_NEIGHBORS: usize = 13;

    pub fn new(
        model: &'a JoinModel,
        graph: QueryGraph,
        mut sets: RelationSets,
        relation_count: usize,
        settings: JoinOrderSettings,
        mut estimator: CardinalityEstimator<'a>,
    ) -> Self {
        let mut plans = SetMap::default();
        for relation in 0..relation_count {
            let set = sets.single(relation);
            plans.insert(
                set,
                JoinPlan {
                    step: None,
                    cost: 0.0,
                    cardinality: estimator.estimate(set, &mut sets),
                },
            );
        }
        Self {
            model,
            graph,
            sets,
            relation_count,
            settings,
            estimator,
            plans,
            pair_count: 0,
            subsets: HashMap::new(),
        }
    }

    /// Finds a plan for all relations; `false` if there is none that respects the original
    /// joins, whose order is then kept (`SolveJoinOrder`).
    pub fn solve(&mut self) -> Result<bool> {
        let is_solved = if self.relation_count as u64 >= self.settings.approximate_threshold {
            self.solve_greedily()
        } else {
            let mut is_complete = self.solve_exactly().is_ok();
            if is_complete && !self.has_complete_plan() && self.activate_cross_products() {
                is_complete = self.solve_exactly().is_ok();
            }
            is_complete && self.has_complete_plan() || self.solve_greedily()
        };
        let is_solved = is_solved && self.has_complete_plan();
        if self.settings.force_no_cross_product {
            let all = self.all_relations();
            let is_missing = if is_solved {
                self.uses_cross_product(all)
            } else {
                self.graph.requires_cross_product()
            };
            if is_missing {
                return Err(Error::invalid_input(
                    "Query requires a cross-product, but 'force_no_cross_product' PRAGMA is enabled",
                ));
            }
        }
        Ok(is_solved)
    }

    /// The sets and the best plan of each.
    pub fn into_plans(self) -> (RelationSets, SetMap<JoinPlan>) {
        (self.sets, self.plans)
    }

    fn all_relations(&mut self) -> SetId {
        self.sets.of(0..self.relation_count)
    }

    fn has_complete_plan(&mut self) -> bool {
        let all = self.all_relations();
        self.plans.get(all).is_some()
    }

    fn uses_cross_product(&self, set: SetId) -> bool {
        let Some(step) = self.plans.get(set).and_then(|plan| plan.step.as_ref()) else {
            return false;
        };
        step.is_generated
            || step
                .operator
                .is_some_and(|operator| self.is_cross_product(operator))
            || self.uses_cross_product(step.left)
            || self.uses_cross_product(step.right)
    }

    fn is_cross_product(&self, operator: usize) -> bool {
        self.model.operators[operator].operator_type == OperatorType::CrossProduct
    }

    /// Lets the search use the cross products of the original plan.
    pub fn activate_cross_products(&mut self) -> bool {
        self.pair_count = 0;
        !self.settings.force_no_cross_product
            && self.graph.add_original_cross_products(self.model, &mut self.sets)
    }

    pub fn allows_cross_product(&self, left: SetId, right: SetId) -> bool {
        !self.settings.force_no_cross_product && self.model.can_create_cross_product(left, right, &self.sets)
    }

    /// Whether the joins and predicates of the candidate are all that must be applied where
    /// `left` and `right` are combined (`IsJoinOrderCandidate`).
    fn is_legal(&self, candidate: &Candidate, left: SetId, right: SetId, combined: SetId) -> bool {
        if candidate.is_generated && !self.allows_cross_product(left, right) {
            return false;
        }
        let sets = &self.sets;
        if let Some(operator) = candidate.operator.map(|operator| &self.model.operators[operator])
            && (operator.is_completed_by(left, sets)
                || operator.is_completed_by(right, sets)
                || !operator.is_completed_by(combined, sets))
        {
            return false;
        }
        self.model.operators.iter().enumerate().all(|(index, operator)| {
            let is_cross_product = operator.operator_type == OperatorType::CrossProduct;
            if !(operator.must_apply || is_cross_product)
                || !operator.is_completed_by(combined, sets)
                || operator.is_completed_by(left, sets)
                || operator.is_completed_by(right, sets)
            {
                return true;
            }
            if is_cross_product {
                operator.is_applicable(left, right, sets)
            } else {
                candidate.operator == Some(index)
            }
        })
    }

    /// The best way to join `left` and `right` (the first part of `CreateJoinTree`): with
    /// predicates rather than without, and an original join rather than a new cross product.
    fn choose_step(&self, left: SetId, right: SetId, combined: SetId) -> Option<Candidate> {
        let mut candidates: Vec<Candidate> = Vec::new();
        for edge in self.applicable_edges(left, right) {
            let priority = if !edge.predicates.is_empty() {
                3
            } else if edge.operator.is_some() {
                2
            } else {
                1
            };
            match candidates.iter_mut().find(|candidate| candidate.includes(edge)) {
                Some(candidate) => candidate.priority = candidate.priority.max(priority),
                None => candidates.push(Candidate {
                    operator: edge.operator,
                    is_generated: edge.is_generated,
                    priority,
                }),
            }
        }
        let mut best: Option<Candidate> = None;
        for candidate in candidates {
            if best
                .as_ref()
                .is_none_or(|best| candidate.priority > best.priority)
                && self.is_legal(&candidate, left, right, combined)
            {
                best = Some(candidate);
            }
        }
        best
    }

    /// The edges between two plans whose joins can be applied to them.
    fn applicable_edges(&self, left: SetId, right: SetId) -> impl Iterator<Item = &Edge> {
        self.graph
            .connections(left, right, &self.sets)
            .filter(move |edge| {
                let is_cross_product = edge.is_generated
                    || edge
                        .operator
                        .is_some_and(|operator| self.is_cross_product(operator));
                !(is_cross_product && self.settings.force_no_cross_product)
                    && edge.operator.is_none_or(|operator| {
                        self.model.operators[operator].is_applicable(left, right, &self.sets)
                    })
            })
    }

    /// Considers joining the plans of `left` and `right`. Returns the cost of the best plan
    /// of their relations, or `None` if the two cannot be joined (`EmitPair`).
    pub fn emit_pair(&mut self, left: SetId, right: SetId) -> Option<f64> {
        let combined = self.sets.union(left, right);
        let candidate = self.choose_step(left, right, combined)?;
        let left_cost = self.plans.get(left)?.cost;
        let right_plan = self.plans.get(right)?;
        let (right_cost, right_rows) = (right_plan.cost, right_plan.cardinality);
        let cardinality = self.estimator.estimate(combined, &mut self.sets);
        // A LEFT join always builds its hash table on the right input.
        let is_left_join = candidate
            .operator
            .is_some_and(|operator| self.model.operators[operator].operator_type == OperatorType::Left);
        let build_cost = if is_left_join { right_rows.as_f64() } else { 0.0 };
        let cost = left_cost + right_cost + build_cost + cardinality.as_f64();
        #[allow(clippy::float_cmp, reason = "equal products of the same estimates tie")]
        if let Some(existing) = self.plans.get(combined) {
            // Among equal costs, prefer the larger right side. All orders of LEFT joins that
            // keep the rows of the left side tie, and those with the smaller side on the
            // right would be turned around by the choice of the build side.
            let is_better = cost < existing.cost
                || cost == existing.cost
                    && existing
                        .step
                        .as_ref()
                        .and_then(|step| self.plans.get(step.right))
                        .is_some_and(|existing_right| right_rows > existing_right.cardinality);
            if !is_better {
                return Some(existing.cost);
            }
        }
        let predicates = self
            .applicable_edges(left, right)
            .filter(|edge| candidate.includes(edge))
            .flat_map(|edge| edge.predicates.iter().copied())
            .collect();
        self.plans.insert(
            combined,
            JoinPlan {
                step: Some(JoinStep {
                    left,
                    right,
                    operator: candidate.operator,
                    is_generated: candidate.is_generated,
                    predicates,
                }),
                cost,
                cardinality,
            },
        );
        Some(cost)
    }

    fn try_emit_pair(&mut self, left: SetId, right: SetId) -> Result<(), TooManyPlans> {
        if self.graph.connections(left, right, &self.sets).next().is_none() {
            return Ok(());
        }
        self.pair_count += 1;
        if self.pair_count >= Self::MAX_PAIRS {
            return Err(TooManyPlans);
        }
        self.emit_pair(left, right);
        Ok(())
    }

    /// `SolveJoinOrderExactly`.
    fn solve_exactly(&mut self) -> Result<(), TooManyPlans> {
        for relation in (0..self.relation_count).rev() {
            let start = self.sets.single(relation);
            self.emit_connected_subgraph(start)?;
            let excluded = self.sets.of(0..=relation);
            self.enumerate_connected_subgraphs(start, excluded)?;
        }
        Ok(())
    }

    /// Joins the plan of `set` with its neighbors and what they are connected to (`EmitCSG`).
    /// Neighbors below its smallest relation were or will be the start themselves.
    fn emit_connected_subgraph(&mut self, set: SetId) -> Result<(), TooManyPlans> {
        let lowest = self.sets.first(set).unwrap_or(0);
        let below = self.sets.of(0..lowest);
        let mut excluded = self.sets.union(below, set);
        let neighbors = self.graph.neighbors(set, excluded, &mut self.sets);
        excluded = self.sets.union(excluded, neighbors);
        let neighbors: Vec<_> = self.sets.relations(neighbors).collect();
        for neighbor in neighbors.into_iter().rev() {
            let neighbor = self.sets.single(neighbor);
            // The edge may lead to more relations than its smallest one.
            self.try_emit_pair(set, neighbor)?;
            self.enumerate_complements(set, neighbor, excluded)?;
            excluded = self.sets.difference(excluded, neighbor);
        }
        Ok(())
    }

    /// Joins the plan of `left` with extensions of `right` (`EnumerateCmpRecursive`).
    fn enumerate_complements(
        &mut self,
        left: SetId,
        right: SetId,
        excluded: SetId,
    ) -> Result<(), TooManyPlans> {
        let neighbors = self.graph.neighbors(right, excluded, &mut self.sets);
        let subsets = self.subsets(neighbors)?;
        for &subset in subsets.iter() {
            let extended = self.sets.union(right, subset);
            if self.plans.get(extended).is_some() {
                self.try_emit_pair(left, extended)?;
            }
        }
        let excluded = self.sets.union(excluded, neighbors);
        for &subset in subsets.iter() {
            let extended = self.sets.union(right, subset);
            self.enumerate_complements(left, extended, excluded)?;
        }
        Ok(())
    }

    /// Extends a connected subgraph by its neighbors (`EnumerateCSGRecursive`).
    fn enumerate_connected_subgraphs(&mut self, set: SetId, excluded: SetId) -> Result<(), TooManyPlans> {
        let neighbors = self.graph.neighbors(set, excluded, &mut self.sets);
        let subsets = self.subsets(neighbors)?;
        for &subset in subsets.iter() {
            let extended = self.sets.union(set, subset);
            if self.plans.get(extended).is_some() {
                self.emit_connected_subgraph(extended)?;
            }
        }
        let excluded = self.sets.union(excluded, neighbors);
        for &subset in subsets.iter() {
            let extended = self.sets.union(set, subset);
            self.enumerate_connected_subgraphs(extended, excluded)?;
        }
        Ok(())
    }

    /// The nonempty subsets of a set, the smaller ones first (`GetAllNeighborRelationSets`).
    fn subsets(&mut self, set: SetId) -> Result<Rc<[SetId]>, TooManyPlans> {
        if let Some(subsets) = self.subsets.get(&set) {
            return Ok(Rc::clone(subsets));
        }
        let members: Vec<_> = self.sets.relations(set).collect();
        if members.len() > Self::MAX_NEIGHBORS {
            return Err(TooManyPlans);
        }
        let mut subsets: Vec<(usize, SetId)> = vec![(0, SetId::EMPTY)];
        let mut position = 0;
        while let Some(&(next_member, subset)) = subsets.get(position) {
            for (index, &member) in members.iter().enumerate().skip(next_member) {
                let member = self.sets.single(member);
                subsets.push((index + 1, self.sets.union(subset, member)));
            }
            position += 1;
        }
        let subsets: Rc<[_]> = subsets.into_iter().skip(1).map(|(_, subset)| subset).collect();
        self.subsets.insert(set, Rc::clone(&subsets));
        Ok(subsets)
    }
}
