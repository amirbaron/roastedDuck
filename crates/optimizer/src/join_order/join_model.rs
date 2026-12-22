//! What is known of the joins of a tree before an order is chosen: its original joins, their
//! predicates and which columns these make equal (DuckDB's `JoinPredicateModel` and the
//! parts of `QueryGraphManager` that build it).

use std::collections::{HashMap, HashSet};

use roastedduck_ast::ExpressionType;
use roastedduck_planner::{Expression, ExpressionKind};

use super::join_operator::{JoinOperator, OperatorType};
use super::predicate::{Predicate, PredicateSource, RelationColumn, equal_column, is_equality};
use super::relation_manager::RelationManager;
use super::relation_set::{RelationSets, SetId};
use super::union_find::UnionFind;
use crate::expression_util::visit_column_refs;
use crate::relation_statistics::DEFAULT_SELECTIVITY;

/// Columns that inner equalities make equal, directly or through each other.
#[derive(Debug, Default)]
pub struct EqualityClass {
    pub columns: Vec<RelationColumn>,
    pub predicates: Vec<usize>,
}

/// The joins and predicates of one join tree.
#[derive(Debug)]
pub struct JoinModel {
    pub predicates: Vec<Predicate>,
    pub operators: Vec<JoinOperator>,
    pub equality_classes: Vec<EqualityClass>,
    /// Pairs of relations that several columns of both sides connect.
    composite_pairs: HashSet<SetId>,
    /// Of each LEFT join, the selectivities of the conditions no predicate stands for.
    pub left_residuals: HashMap<usize, Vec<f64>>,
    /// The group of relations each relation belongs to that inner joins connect: cross
    /// products within a group are correct wherever they are applied.
    companions: Vec<usize>,
}

/// Columns in groups of equal ones (DuckDB's `JoinEqualityGroups`).
#[derive(Debug, Default)]
struct ColumnGroups {
    members: HashMap<RelationColumn, usize>,
    groups: UnionFind,
}

impl ColumnGroups {
    fn member(&mut self, column: RelationColumn) -> usize {
        *self.members.entry(column).or_insert_with(|| self.groups.add())
    }

    fn add_equality(&mut self, [left, right]: [RelationColumn; 2]) {
        let (left, right) = (self.member(left), self.member(right));
        self.groups.merge(left, right);
    }

    fn group(&mut self, column: RelationColumn) -> usize {
        let member = self.member(column);
        self.groups.find(member)
    }
}

/// The equalities between two relations (DuckDB's `RelationPairEqualitySummary`).
#[derive(Debug, Default)]
struct PairSummary {
    groups: HashSet<usize>,
    columns: [HashSet<RelationColumn>; 2],
}

impl PairSummary {
    fn add(&mut self, group: usize, mut key: [RelationColumn; 2]) {
        key.sort_by_key(|column| column.relation);
        self.groups.insert(group);
        for (columns, column) in self.columns.iter_mut().zip(key) {
            columns.insert(column);
        }
    }

    fn is_composite(&self) -> bool {
        self.groups.len() >= 2 && self.columns.iter().all(|columns| columns.len() >= 2)
    }
}

impl JoinModel {
    pub fn new(
        mut predicates: Vec<Predicate>,
        operators: Vec<JoinOperator>,
        relations: &RelationManager,
        sets: &mut RelationSets,
    ) -> Self {
        for predicate in &mut predicates {
            bind_sides(predicate, relations, sets);
        }
        let equality_classes = equality_classes(&mut predicates);
        let composite_pairs = composite_pairs(&predicates, &equality_classes, sets);
        let mut companions = UnionFind::new(relations.len());
        for operator in &operators {
            if operator.operator_type == OperatorType::Inner {
                companions.merge_all(sets.relations(operator.syntactic_set));
            }
        }
        for predicate in &predicates {
            if predicate.operator.is_none() {
                companions.merge_all(sets.relations(predicate.set));
            }
        }
        let mut model = Self {
            predicates,
            operators,
            equality_classes,
            composite_pairs,
            left_residuals: HashMap::new(),
            companions: (0..relations.len())
                .map(|relation| companions.find(relation))
                .collect(),
        };
        for index in 0..model.operators.len() {
            if model.operators[index].operator_type == OperatorType::Left {
                model.analyze_left_join(index, relations, sets);
            }
        }
        model
    }

    /// The join the predicate can only be applied with, if any.
    pub fn applied_with(&self, predicate: &Predicate) -> Option<usize> {
        predicate
            .operator
            .filter(|&operator| self.operators[operator].must_apply)
    }

    pub fn has_composite_equality(&self, pair: SetId) -> bool {
        self.composite_pairs.contains(&pair)
    }

    /// Whether the optimizer may introduce a cross product of the two sets
    /// (`CanCreateCrossProduct`).
    pub fn can_create_cross_product(&self, left: SetId, right: SetId, sets: &RelationSets) -> bool {
        let mut groups = sets
            .relations(left)
            .chain(sets.relations(right))
            .map(|relation| self.companions[relation]);
        let first = groups.next();
        first.is_some() && groups.all(|group| Some(group) == first)
    }

    /// Finds the columns a LEFT join makes equal in the rows it matches, whether several
    /// connect the same relations, and the selectivities of its other conditions
    /// (`BuildLeftJoinPredicates`).
    fn analyze_left_join(&mut self, index: usize, relations: &RelationManager, sets: &mut RelationSets) {
        let operator = &self.operators[index];
        let mut groups = ColumnGroups::default();
        let mut modeled = Vec::new();
        for condition in &operator.conditions {
            if is_equality(Some(condition.comparison))
                && let Some(key) = key_columns([&condition.left, &condition.right], relations)
            {
                groups.add_equality(key);
                modeled.push(key[0]);
            }
        }
        let mut residuals = Vec::new();
        for expression in &operator.residuals {
            collect_residuals(expression, &mut |expression| {
                // Equalities within one input can connect keys, too.
                let key = match &expression.kind {
                    ExpressionKind::Comparison(comparison)
                        if is_equality(Some(expression.expression_type)) =>
                    {
                        key_columns([&comparison.left, &comparison.right], relations)
                    }
                    _ => None,
                };
                if let Some(key) = key {
                    groups.add_equality(key);
                }
                residuals.push((residual_selectivity(expression), key));
            });
        }

        let mut summaries: HashMap<SetId, PairSummary> = HashMap::new();
        let mut pairs = Vec::new();
        for &predicate_index in &operator.predicates {
            let predicate = &mut self.predicates[predicate_index];
            let Some(key) = predicate.key else { continue };
            if !predicate.has_own_domain()
                || !is_equality(predicate.comparison)
                || key[0].relation == key[1].relation
            {
                continue;
            }
            let group = groups.group(key[0]);
            predicate.left_equality_group = Some(group);
            let pair = sets.of(key.map(|column| column.relation));
            summaries.entry(pair).or_default().add(group, key);
            pairs.push((predicate_index, pair));
        }
        for (predicate, pair) in pairs {
            if summaries[&pair].is_composite() {
                self.predicates[predicate].composite_pair = Some(pair);
            }
        }

        let mut accounted: HashSet<_> = modeled.into_iter().map(|column| groups.group(column)).collect();
        let selectivities = residuals
            .into_iter()
            .filter(|(_, key)| key.is_none_or(|key| accounted.insert(groups.group(key[0]))))
            .map(|(selectivity, _)| selectivity)
            .collect();
        self.left_residuals.insert(index, selectivities);
    }
}

/// Finds the relations a comparison connects and the columns that describe its sides
/// (`BindFilterEndpoints`).
fn bind_sides(predicate: &mut Predicate, relations: &RelationManager, sets: &mut RelationSets) {
    if matches!(
        predicate.source,
        PredicateSource::PinnedFilter | PredicateSource::RootFilter
    ) {
        return;
    }
    let Some(Expression {
        kind: ExpressionKind::Comparison(comparison),
        ..
    }) = &predicate.expression
    else {
        return;
    };
    let sides = [&comparison.left, &comparison.right];
    predicate.columns = sides.map(|side| last_column(side, relations));
    predicate.key = key_columns(sides, relations);
    let [left, right] = sides.map(|side| sets.of(relations.referenced_relations(side)));
    if left.is_empty() || right.is_empty() {
        return;
    }
    let sides = *predicate.sides.get_or_insert([left, right]);
    // A condition that waits for a LEFT join below it needs more than it refers to.
    if sets.union(sides[0], sides[1]) != predicate.set {
        predicate.sides = None;
    }
}

/// The last column an expression refers to (`GetColumnBinding`).
fn last_column(expression: &Expression, relations: &RelationManager) -> Option<RelationColumn> {
    let mut result = None;
    visit_column_refs(expression, &mut |column| {
        result = relations.column(column.binding).or(result);
    });
    result
}

fn key_columns(sides: [&Expression; 2], relations: &RelationManager) -> Option<[RelationColumn; 2]> {
    let [left, right] = sides.map(|side| relations.column(equal_column(side)?));
    Some([left?, right?])
}

/// Numbers the classes of columns that inner equalities make equal, in the order of their
/// first predicates.
fn equality_classes(predicates: &mut [Predicate]) -> Vec<EqualityClass> {
    let mut groups = ColumnGroups::default();
    for predicate in predicates
        .iter()
        .filter(|predicate| predicate.builds_equality_class())
    {
        if let Some(key) = predicate.key {
            groups.add_equality(key);
        }
    }
    let mut classes: Vec<EqualityClass> = Vec::new();
    let mut class_of_group = HashMap::new();
    for (index, predicate) in predicates.iter_mut().enumerate() {
        let Some(key) = predicate.key.filter(|_| predicate.builds_equality_class()) else {
            continue;
        };
        let class = *class_of_group.entry(groups.group(key[0])).or_insert_with(|| {
            classes.push(EqualityClass::default());
            classes.len() - 1
        });
        predicate.equality_class = Some(class);
        classes[class].predicates.push(index);
        for column in key {
            if !classes[class].columns.contains(&column) {
                classes[class].columns.push(column);
            }
        }
    }
    classes
}

fn composite_pairs(
    predicates: &[Predicate],
    classes: &[EqualityClass],
    sets: &mut RelationSets,
) -> HashSet<SetId> {
    let mut summaries: HashMap<SetId, PairSummary> = HashMap::new();
    for (index, class) in classes.iter().enumerate() {
        for key in class.predicates.iter().filter_map(|&edge| predicates[edge].key) {
            let pair = sets.of(key.map(|column| column.relation));
            summaries.entry(pair).or_default().add(index, key);
        }
    }
    summaries
        .into_iter()
        .filter(|(_, summary)| summary.is_composite())
        .map(|(pair, _)| pair)
        .collect()
}

/// Calls `callback` for each part of a conjunction.
fn collect_residuals(expression: &Expression, callback: &mut impl FnMut(&Expression)) {
    match &expression.kind {
        ExpressionKind::Conjunction(conjunction)
            if expression.expression_type == ExpressionType::ConjunctionAnd =>
        {
            for child in &conjunction.children {
                collect_residuals(child, callback);
            }
        }
        _ => callback(expression),
    }
}

/// The matches a condition of a LEFT join keeps that no domain describes
/// (`GetResidualOnSelectivity`).
fn residual_selectivity(expression: &Expression) -> f64 {
    match expression.as_constant() {
        Some(value) => f64::from(u8::from(value.as_bool() == Some(true))),
        None => DEFAULT_SELECTIVITY,
    }
}
