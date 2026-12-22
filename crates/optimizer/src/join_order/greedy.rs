//! Greedy operator ordering for join trees the dynamic program cannot search: joins the
//! cheapest pair of plans until one is left (DuckDB's `SolveJoinOrderApproximately`).

use super::plan_enumerator::PlanEnumerator;
use super::relation_set::SetId;

/// Two plans that can be joined, and the cost of the result.
#[derive(Debug, Clone, Copy)]
struct Pair {
    left: SetId,
    right: SetId,
    cost: f64,
}

/// The first of the cheapest pairs.
fn cheapest(pairs: impl Iterator<Item = Pair>) -> Option<Pair> {
    pairs.reduce(|best, pair| if pair.cost < best.cost { pair } else { best })
}

impl PlanEnumerator<'_> {
    pub(super) fn solve_greedily(&mut self) -> bool {
        // The original order is a candidate, too.
        for operator in &self.model.operators {
            let (left, right) = (operator.left_relations, operator.right_relations);
            if self.plans.get(left).is_some() && self.plans.get(right).is_some() {
                self.emit_pair(left, right);
            }
        }
        let mut trees: Vec<_> = (0..self.relation_count)
            .map(|relation| self.sets.single(relation))
            .collect();
        let mut pairs = self.all_pairs(&trees);
        while trees.len() > 1 {
            let best = match cheapest(pairs.iter().copied()) {
                Some(best) => best,
                None if self.activate_cross_products() => {
                    pairs = self.all_pairs(&trees);
                    continue;
                }
                None => match self.create_cross_product(&trees) {
                    Some(pair) => pair,
                    None => return false,
                },
            };
            let is_joined = |set: SetId| set == best.left || set == best.right;
            trees.retain(|&tree| !is_joined(tree));
            pairs.retain(|pair| !is_joined(pair.left) && !is_joined(pair.right));
            let joined = self.sets.union(best.left, best.right);
            for &tree in &trees {
                pairs.extend(self.join_either_way(tree, joined));
            }
            trees.push(joined);
        }
        true
    }

    fn all_pairs(&mut self, trees: &[SetId]) -> Vec<Pair> {
        let mut pairs = Vec::new();
        for (index, &left) in trees.iter().enumerate() {
            for &right in &trees[index + 1..] {
                pairs.extend(self.join_either_way(left, right));
            }
        }
        pairs
    }

    /// LEFT, SEMI and ANTI joins accept their inputs in one order only.
    fn join_either_way(&mut self, left: SetId, right: SetId) -> Option<Pair> {
        let cost = match self.emit_pair(left, right) {
            Some(cost) => cost,
            None => self.emit_pair(right, left)?,
        };
        Some(Pair { left, right, cost })
    }

    /// Joins the two cheapest plans without a predicate, where that is correct.
    fn create_cross_product(&mut self, trees: &[SetId]) -> Option<Pair> {
        let mut pairs = Vec::new();
        for (index, &left) in trees.iter().enumerate() {
            for &right in &trees[index + 1..] {
                if self.allows_cross_product(left, right) {
                    let cost = self.plans.get(left)?.cost + self.plans.get(right)?.cost;
                    pairs.push(Pair { left, right, cost });
                }
            }
        }
        let best = cheapest(pairs.into_iter())?;
        self.graph.add_cross_product(best.left, best.right, &self.sets);
        self.emit_pair(best.left, best.right)?;
        Some(best)
    }
}
