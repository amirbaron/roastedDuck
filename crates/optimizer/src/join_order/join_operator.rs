//! The joins of the original plan and where they may be applied (DuckDB's
//! `JoinOrderOperator` and `JoinOrderConflictDetector`), after Moerkotte, Fender and Eich,
//! "On the Correct and Complete Enumeration of the Core Search Space" (CD-C).

use roastedduck_ast::JoinType;
use roastedduck_planner::Expression;
use roastedduck_planner::operator::JoinCondition;

use super::relation_set::{RelationSets, SetId};

/// The joins that can be reordered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperatorType {
    Inner,
    Left,
    Semi,
    Anti,
    CrossProduct,
}

impl OperatorType {
    pub const fn join_type(self) -> JoinType {
        match self {
            Self::Inner | Self::CrossProduct => JoinType::Inner,
            Self::Left => JoinType::Left,
            Self::Semi => JoinType::Semi,
            Self::Anti => JoinType::Anti,
        }
    }

    /// Whether the inputs can be exchanged. A cross product is an inner join on TRUE.
    const fn is_inner(self) -> bool {
        matches!(self, Self::Inner | Self::CrossProduct)
    }
}

/// If one of the relations of `trigger` is joined, those of `requirement` must be, too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConflictRule {
    trigger: SetId,
    requirement: SetId,
}

/// One join of the original plan.
#[derive(Debug)]
pub struct JoinOperator {
    pub operator_type: OperatorType,
    /// The relations below its original inputs.
    pub left_relations: SetId,
    pub right_relations: SetId,
    /// The relations its conditions refer to (the syntactic eligibility set).
    pub syntactic_set: SetId,
    /// The relations of each input that must be there before it can be applied (the parts
    /// of the total eligibility set).
    pub left_total_set: SetId,
    pub right_total_set: SetId,
    /// What the eligibility set does not cover.
    conflict_rules: Vec<ConflictRule>,
    /// All its conditions, the comparisons with the side of the left input first.
    pub conditions: Vec<JoinCondition>,
    /// Its conditions that are not comparisons between its inputs.
    pub residuals: Vec<Expression>,
    /// The predicates that represent the conditions in estimates and in the join graph.
    pub predicates: Vec<usize>,
    /// Whether the conditions hold only where this join is applied. If not, it is an inner
    /// join whose predicates can be applied one by one.
    pub must_apply: bool,
}

impl JoinOperator {
    /// `below` are the joins below its inputs.
    pub fn new<'a>(
        operator_type: OperatorType,
        inputs: [SetId; 2],
        syntactic_set: SetId,
        below: impl Iterator<Item = &'a Self>,
        sets: &mut RelationSets,
    ) -> Self {
        let conflict_rules = conflict_rules(below, sets);
        let must_apply = match operator_type {
            OperatorType::CrossProduct => false,
            OperatorType::Inner => !conflict_rules.is_empty(),
            _ => true,
        };
        let [left_relations, right_relations] = inputs;
        let mut result = Self {
            operator_type,
            left_relations,
            right_relations,
            syntactic_set,
            left_total_set: SetId::EMPTY,
            right_total_set: SetId::EMPTY,
            conflict_rules,
            conditions: Vec::new(),
            residuals: Vec::new(),
            predicates: Vec::new(),
            must_apply,
        };
        result.simplify(sets);
        result
    }

    /// Rules that the eligibility set triggers anyway become part of it.
    fn simplify(&mut self, sets: &mut RelationSets) {
        let mut total = self.syntactic_set;
        loop {
            let before = total;
            for rule in &self.conflict_rules {
                if sets.intersects(total, rule.trigger) {
                    total = sets.union(total, rule.requirement);
                }
            }
            if total == before {
                break;
            }
        }
        self.conflict_rules
            .retain(|rule| !sets.contains(total, rule.requirement));
        self.left_total_set = sets.intersection(total, self.left_relations);
        self.right_total_set = sets.intersection(total, self.right_relations);
    }

    /// Whether the join can combine plans of `left` and `right` (`IsApplicable`).
    pub fn is_applicable(&self, left: SetId, right: SetId, sets: &RelationSets) -> bool {
        (self.accepts(left, right, sets) || self.operator_type.is_inner() && self.accepts(right, left, sets))
            && self.conflict_rules.iter().all(|rule| {
                !(sets.intersects(rule.trigger, left) || sets.intersects(rule.trigger, right))
                    || sets.relations(rule.requirement).all(|relation| {
                        sets.contains_relation(left, relation) || sets.contains_relation(right, relation)
                    })
            })
    }

    /// Whether `left` and `right` provide what the join needs from its inputs, in this
    /// order. The conditions of a cross product do not refer to any relation, so it needs
    /// something of both.
    pub fn accepts(&self, left: SetId, right: SetId, sets: &RelationSets) -> bool {
        sets.contains(left, self.left_total_set)
            && sets.contains(right, self.right_total_set)
            && (self.operator_type != OperatorType::CrossProduct
                || sets.intersects(left, self.left_relations) && sets.intersects(right, self.right_relations))
    }

    /// Whether a plan of `relations` includes this join (`IsCompletedBy`).
    pub fn is_completed_by(&self, relations: SetId, sets: &RelationSets) -> bool {
        self.accepts(relations, relations, sets)
    }
}

/// What the joins `below` a join demand of it (`BuildConflictRules`).
///
/// CD-C derives the rules from tables of the joins that are associative and commutative
/// with each other. Of these, only the following matters here. Rows of an inner join can be
/// combined in any order. The right input of the others is always a single relation, since it
/// is optimized on its own; after such a join its relation cannot be separated from what the
/// join's conditions refer to on the left. The exception of the paper, two SEMI joins of
/// which the upper one rejects NULLs from the right side of the lower one, cannot occur: a
/// SEMI join does not output that side.
fn conflict_rules<'a>(
    below: impl Iterator<Item = &'a JoinOperator>,
    sets: &mut RelationSets,
) -> Vec<ConflictRule> {
    let mut rules = Vec::new();
    for child in below.filter(|child| !child.operator_type.is_inner()) {
        let referenced = sets.intersection(child.left_relations, child.syntactic_set);
        let rule = ConflictRule {
            trigger: child.right_relations,
            requirement: if referenced.is_empty() {
                child.left_relations
            } else {
                referenced
            },
        };
        if !rules.contains(&rule) {
            rules.push(rule);
        }
    }
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    fn join(
        operator_type: OperatorType,
        inputs: [SetId; 2],
        referenced: &[usize],
        below: &[&JoinOperator],
        sets: &mut RelationSets,
    ) -> JoinOperator {
        let referenced = sets.of(referenced.iter().copied());
        JoinOperator::new(operator_type, inputs, referenced, below.iter().copied(), sets)
    }

    #[test]
    fn inner_join_on_the_nullable_side_waits_for_the_left_join() {
        let mut sets = RelationSets::new(3);
        let [a, b, c] = [0, 1, 2].map(|relation| sets.single(relation));
        let ab = sets.union(a, b);
        let left = join(OperatorType::Left, [a, b], &[0, 1], &[], &mut sets);
        assert!(left.must_apply && left.is_applicable(a, b, &sets) && !left.is_applicable(b, a, &sets));
        // a LEFT b, joined with c on b: c cannot be joined to b alone.
        let on_b = join(OperatorType::Inner, [ab, c], &[1, 2], &[&left], &mut sets);
        assert!(on_b.must_apply && !on_b.is_applicable(b, c, &sets));
        assert!(on_b.is_applicable(ab, c, &sets) && on_b.is_applicable(c, ab, &sets));
        // On a, c can be joined first.
        let on_a = join(OperatorType::Inner, [ab, c], &[0, 2], &[&left], &mut sets);
        assert!(on_a.is_applicable(a, c, &sets) && on_a.is_applicable(ab, c, &sets));
    }

    #[test]
    fn cross_products_need_both_inputs() {
        let mut sets = RelationSets::new(3);
        let [a, b, c] = [0, 1, 2].map(|relation| sets.single(relation));
        let ab = sets.union(a, b);
        let cross = join(OperatorType::CrossProduct, [ab, c], &[], &[], &mut sets);
        assert!(!cross.must_apply && !cross.is_applicable(a, b, &sets));
        assert!(cross.is_applicable(c, a, &sets));
        assert!(!cross.is_completed_by(ab, &sets));
    }
}
