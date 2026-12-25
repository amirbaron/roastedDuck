//! Extraction of the relations of a join tree (DuckDB's `RelationManager`): the inputs of
//! its reorderable joins, optimized on their own, with their statistics.
//!
//! DuckDB keeps pointers to the relations and filter operators inside the plan; here they
//! are addressed by their path of child indexes from the root of the plan being
//! optimized, which stays valid because the tree's shape does not change until the plan
//! is rebuilt.

use std::collections::{BTreeSet, HashMap};

use roastedduck_ast::JoinType;
use roastedduck_common::{Error, Result};
use roastedduck_planner::operator::{GroupingSet, LogicalAggregate, LogicalComparisonJoin};
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
};

use super::predicate::{RelationColumn, is_equality};
use super::reorderable::{
    is_non_reorderable, is_projected_recursive_reference, join_is_reorderable, needs_relation,
};
use super::{CteScope, JoinOrderOptimizer};
use crate::filter_pushdown::table_references;
use crate::relation_statistics::{
    ColumnLookup, ColumnStats, DistinctCount, DomainEvidence, RelationStats,
    estimate_semi_anti_join_operator, extract_aggregation_stats, extract_operator_stats,
};

/// The path of child indexes from the root to an operator.
pub type OpPath = Vec<usize>;

/// The operator at `path` below `root`.
pub fn node<'a>(root: &'a LogicalOperator, path: &[usize]) -> &'a LogicalOperator {
    path.iter().fold(root, |op, &index| &op.children[index])
}

pub fn node_mut<'a>(root: &'a mut LogicalOperator, path: &[usize]) -> &'a mut LogicalOperator {
    path.iter().fold(root, |op, &index| &mut op.children[index])
}

/// Takes an operator out of the plan, leaving one without columns.
pub fn take_operator(op: &mut LogicalOperator) -> LogicalOperator {
    std::mem::replace(
        op,
        LogicalOperator::new(LogicalKind::DummyScan {
            table_index: u64::MAX,
        }),
    )
}

/// An input of the join tree (DuckDB's `SingleJoinRelation`).
#[derive(Debug)]
pub struct Relation {
    pub path: OpPath,
    /// A column for each binding of the operator, in the same order.
    pub stats: RelationStats,
}

/// Where [`RelationManager::extract`] is in the plan.
#[derive(Clone, Copy)]
struct Position<'a> {
    path: &'a [usize],
    /// Whether the parent is a join with an equality.
    is_below_equality: bool,
}

/// The relations of a join tree.
#[derive(Debug)]
pub struct RelationManager {
    pub relations: Vec<Relation>,
    /// The filters and joins whose predicates can be moved, those evaluated first last.
    pub filter_operators: Vec<OpPath>,
    /// The relation each table index belongs to.
    relation_of_table: HashMap<u64, usize>,
    columns: HashMap<ColumnBinding, RelationColumn>,
    /// The relation of each operator that is one, by its node id.
    relation_of_operator: HashMap<u64, usize>,
    /// Whether all relations have statistics; without, their joins keep their order.
    has_complete_stats: bool,
}

impl RelationManager {
    /// Collects the relations of `plan`, and whether they can be reordered.
    pub fn extract_from(
        optimizer: &JoinOrderOptimizer<'_>,
        plan: &mut LogicalOperator,
    ) -> Result<(Self, bool)> {
        let mut manager = Self {
            relations: Vec::new(),
            filter_operators: Vec::new(),
            relation_of_table: HashMap::new(),
            columns: HashMap::new(),
            relation_of_operator: HashMap::new(),
            has_complete_stats: true,
        };
        let position = Position {
            path: &[],
            is_below_equality: false,
        };
        let can_reorder = manager.extract(optimizer, plan, position)?;
        let can_reorder = can_reorder && manager.relations.len() > 1;
        Ok((manager, can_reorder))
    }

    pub fn len(&self) -> usize {
        self.relations.len()
    }

    pub const fn has_complete_stats(&self) -> bool {
        self.has_complete_stats
    }

    pub fn stats(&self) -> Vec<&RelationStats> {
        self.relations.iter().map(|relation| &relation.stats).collect()
    }

    /// The relation's column with this binding (`TryNormalizeBinding`).
    pub fn column(&self, binding: ColumnBinding) -> Option<RelationColumn> {
        self.columns.get(&binding).copied()
    }

    /// The relation an operator is the root of.
    pub fn relation_of(&self, op: &LogicalOperator) -> Option<usize> {
        self.relation_of_operator.get(&op.node_id()).copied()
    }

    fn incomplete(&mut self) -> bool {
        self.has_complete_stats = false;
        false
    }

    /// Adds `op`, the top of a relation with statistics that describe it or an operator
    /// below it. Returns whether they could be derived (`AddRelation`).
    fn add_relation(
        &mut self,
        optimizer: &JoinOrderOptimizer<'_>,
        op: &mut LogicalOperator,
        path: &[usize],
        stats: Option<RelationStats>,
    ) -> bool {
        let Some(stats) = stats.and_then(|stats| align_stats(op, &stats, optimizer)) else {
            return self.incomplete();
        };
        let relation = self.relations.len();
        let table_indexes = op.table_indexes();
        let is_mark_join = matches!(&op.kind, LogicalKind::ComparisonJoin(join)
            if join.operator_type == LogicalOperatorType::LogicalComparisonJoin
                && join.join_type == JoinType::Mark);
        if table_indexes.is_empty() || is_mark_join {
            for table in table_references(op) {
                self.relation_of_table.entry(table).or_insert(relation);
            }
        } else {
            for table in table_indexes {
                self.relation_of_table.entry(table).or_insert(relation);
            }
        }
        for (column, stats) in stats.columns.iter().enumerate() {
            self.relation_of_table
                .entry(stats.binding.table_index)
                .or_insert(relation);
            self.columns
                .entry(stats.binding)
                .or_insert(RelationColumn { relation, column });
        }
        self.relation_of_operator.insert(op.node_id(), relation);
        op.estimated_cardinality = Some(stats.cardinality);
        self.relations.push(Relation {
            path: path.to_vec(),
            stats,
        });
        true
    }

    /// Collects the relations at and below `input`; returns whether they can be reordered
    /// (`ExtractJoinRelations`).
    fn extract(
        &mut self,
        optimizer: &JoinOrderOptimizer<'_>,
        input: &mut LogicalOperator,
        position: Position<'_>,
    ) -> Result<bool> {
        // Operators with one input that neither create columns nor have side effects are part
        // of what is below them.
        let first_filter = self.filter_operators.len();
        let mut path = position.path.to_vec();
        let mut row_changing = None;
        let mut op = &*input;
        while let [child] = op.children.as_slice() {
            if needs_relation(op.operator_type()) || is_non_reorderable(op) {
                break;
            }
            match op.kind {
                LogicalKind::Filter { .. } => self.filter_operators.push(path.clone()),
                LogicalKind::Order { .. } => {}
                // The filters above a LIMIT must not see other rows than it outputs.
                _ => {
                    self.filter_operators.truncate(first_filter);
                    row_changing.get_or_insert_with(|| path.clone());
                }
            }
            path.push(0);
            op = child;
        }
        if let Some(limit) = row_changing
            && !position.path.is_empty()
            && (is_join_tree(op) || self.filter_operators.len() > first_filter)
        {
            // Relations and filters below a LIMIT that is itself inside the join tree cannot
            // leave it: DuckDB drops the LIMIT, or evaluates the filter after it.
            self.filter_operators.truncate(first_filter);
            let limit = node_mut(input, &limit[position.path.len()..]);
            let stats = single_input_stats(optimizer, limit)?;
            return Ok(self.add_relation(optimizer, input, position.path, stats));
        }
        // The filters that were evaluated first are to be so again.
        self.filter_operators[first_filter..].reverse();
        let is_join = op.operator_type() == LogicalOperatorType::LogicalComparisonJoin;
        let is_reorderable_join = is_join && join_is_reorderable(op);
        let is_separate = is_non_reorderable(op) || is_join && !is_reorderable_join;
        if is_reorderable_join {
            self.filter_operators.push(path.clone());
        }

        let depth = position.path.len();
        let op = node_mut(input, &path[depth..]);
        if is_reorderable_join || matches!(op.kind, LogicalKind::CrossProduct) {
            return self.extract_join(optimizer, op, &path);
        }
        let mut can_reorder = true;
        let stats = if is_separate {
            separate_inputs_stats(optimizer, op)?
        } else {
            match &op.kind {
                LogicalKind::Projection { .. } => {
                    can_reorder = position.is_below_equality
                        || !is_projected_recursive_reference(op, |cte| optimizer.is_recursive_cte(cte));
                    single_input_stats(optimizer, op)?
                }
                LogicalKind::Aggregate(_) | LogicalKind::Window { .. } | LogicalKind::Unnest { .. } => {
                    single_input_stats(optimizer, op)?
                }
                LogicalKind::Get(_) if !op.children.is_empty() => single_input_stats(optimizer, op)?,
                LogicalKind::Get(_)
                | LogicalKind::DummyScan { .. }
                | LogicalKind::ExpressionGet { .. }
                | LogicalKind::ChunkGet { .. }
                | LogicalKind::EmptyResult { .. } => extract_operator_stats(op, &[], optimizer.context),
                LogicalKind::SecureView(_) => secure_view_stats(optimizer, op)?,
                LogicalKind::CteRef { cte_index, .. } => {
                    let scope = optimizer.cte(*cte_index)?;
                    can_reorder = !scope.is_recursive || position.is_below_equality;
                    let stats = scope.stats.as_ref();
                    stats.and_then(|stats| stats.rebind(&op.column_bindings()))
                }
                // DuckDB reorders these since it has statistics of them: without, it ran
                // into terrible join orders.
                LogicalKind::DelimGet { .. } => {
                    let stats = optimizer
                        .delim_scan_stats
                        .ok_or_else(|| Error::internal("Unable to find delim scan stats!"))?;
                    stats.rebind(&op.column_bindings())
                }
                LogicalKind::ComparisonJoin(_) => {
                    can_reorder = false;
                    delim_join_stats(optimizer, op)?
                }
                LogicalKind::MaterializedCte { .. } | LogicalKind::RecursiveCte { .. } => {
                    can_reorder = false;
                    cte_stats(optimizer, op)?
                }
                _ => return Ok(false),
            }
        };
        if let Some(stats) = &stats {
            op.estimated_cardinality = Some(stats.cardinality);
        }
        Ok(self.add_relation(optimizer, input, position.path, stats) && can_reorder)
    }

    /// Collects the relations of both inputs of a join.
    fn extract_join(
        &mut self,
        optimizer: &JoinOrderOptimizer<'_>,
        op: &mut LogicalOperator,
        path: &[usize],
    ) -> Result<bool> {
        let (is_below_equality, join_type) = match &op.kind {
            LogicalKind::ComparisonJoin(join) => (
                join.conditions
                    .iter()
                    .any(|condition| is_equality(Some(condition.comparison))),
                join.join_type,
            ),
            _ => (false, JoinType::Inner),
        };
        let [left, right] = op.children.as_mut_slice() else {
            return Err(Error::internal("join without two inputs"));
        };
        let child_path = |index| [path, &[index]].concat();
        let (left_path, right_path) = (child_path(0), child_path(1));
        let can_reorder_left = self.extract(
            optimizer,
            left,
            Position {
                path: &left_path,
                is_below_equality,
            },
        )?;
        let can_reorder_right = if join_type == JoinType::Inner {
            self.extract(
                optimizer,
                right,
                Position {
                    path: &right_path,
                    is_below_equality,
                },
            )?
        } else {
            // The right side of the others is one relation. What it consists of cannot leave
            // it, nor can other relations enter it: the join does not output its columns, or
            // NULLs in their place.
            let stats = optimize_child(&optimizer.child(), right)?;
            if !self.add_relation(optimizer, right, &right_path, stats) {
                return Ok(false);
            }
            let relation = self.relations.len() - 1;
            for binding in right.column_bindings() {
                self.relation_of_table.insert(binding.table_index, relation);
            }
            true
        };
        Ok(can_reorder_left && can_reorder_right)
    }

    /// Adds the relations an expression refers to; returns whether it can be moved
    /// (`ExtractBindings`).
    fn collect_relations(&self, expression: &Expression, relations: &mut BTreeSet<usize>) -> bool {
        match &expression.kind {
            ExpressionKind::ColumnRef(column) => {
                // A column of no relation is the result of an uncorrelated subquery ("SUBQUERY"),
                // or of an operator that is not part of the join tree.
                relations.extend(self.relation_of_table.get(&column.binding.table_index));
                true
            }
            ExpressionKind::Reference(_) => {
                relations.clear();
                false
            }
            _ => {
                let mut can_move = true;
                for child in expression.children() {
                    can_move &= self.collect_relations(child, relations);
                }
                can_move
            }
        }
    }

    /// The relations an expression refers to.
    pub fn referenced_relations(&self, expression: &Expression) -> BTreeSet<usize> {
        let mut relations = BTreeSet::new();
        self.collect_relations(expression, &mut relations);
        relations
    }

    /// The relations a filter refers to, `None` if it has to stay where it is
    /// (`ExtractFilterBindings`).
    pub fn filter_relations(&self, expression: &Expression) -> Option<BTreeSet<usize>> {
        let mut relations = BTreeSet::new();
        let can_move = self.collect_relations(expression, &mut relations);
        // Without relations it can only move if it does not refer to any column.
        let is_constant = || {
            let mut is_constant = true;
            crate::expression_util::visit_column_refs(expression, &mut |_| is_constant = false);
            is_constant
        };
        (!relations.is_empty() || can_move && is_constant()).then_some(relations)
    }
}

/// Whether the relations below `op` would become relations of the join tree above it.
fn is_join_tree(op: &LogicalOperator) -> bool {
    matches!(op.kind, LogicalKind::CrossProduct)
        || op.operator_type() == LogicalOperatorType::LogicalComparisonJoin && join_is_reorderable(op)
}

/// The statistics of `op` from those of an operator at or below it, derived through the
/// operators in between (`AlignStatsWithRelationRoot`).
fn align_stats(
    op: &LogicalOperator,
    stats: &RelationStats,
    optimizer: &JoinOrderOptimizer<'_>,
) -> Option<RelationStats> {
    let keeps_rows = || {
        needs_relation(op.operator_type())
            || is_non_reorderable(op)
            || matches!(
                op.kind,
                LogicalKind::Order { .. } | LogicalKind::EmptyResult { .. }
            )
    };
    let projected = stats.project(&op.column_bindings());
    match op.children.as_slice() {
        [child] if projected.is_none() || !keeps_rows() => {
            let child_stats = align_stats(child, stats, optimizer)?;
            extract_operator_stats(op, &[&child_stats], optimizer.context)
        }
        _ => projected,
    }
}

/// Optimizes an input of an operator on its own and returns its statistics.
fn optimize_child(
    optimizer: &JoinOrderOptimizer<'_>,
    child: &mut LogicalOperator,
) -> Result<Option<RelationStats>> {
    let (plan, stats) = optimizer.optimize_with_stats(take_operator(child))?;
    *child = plan;
    Ok(stats)
}

/// Optimizes the only input of `op`.
fn single_input_stats(
    optimizer: &JoinOrderOptimizer<'_>,
    op: &mut LogicalOperator,
) -> Result<Option<RelationStats>> {
    let child = optimize_child(&optimizer.child(), &mut op.children[0])?;
    Ok(child.and_then(|child| extract_operator_stats(op, &[&child], optimizer.context)))
}

/// Optimizes the inputs of an operator whose place in the plan is fixed
/// (`CombineNonReorderableStats`).
fn separate_inputs_stats(
    optimizer: &JoinOrderOptimizer<'_>,
    op: &mut LogicalOperator,
) -> Result<Option<RelationStats>> {
    let mut children = Vec::with_capacity(op.children.len());
    for child in &mut op.children {
        children.push(optimize_child(&optimizer.child(), child)?);
    }
    let Some(children) = children.iter().map(Option::as_ref).collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    if let Some(stats) = extract_operator_stats(op, &children, optimizer.context) {
        return Ok(Some(stats));
    }
    let rows = match (&op.kind, children.as_slice()) {
        (LogicalKind::ComparisonJoin(join), [left, right])
            if join.operator_type == LogicalOperatorType::LogicalAsofJoin =>
        {
            if matches!(join.join_type, JoinType::Right | JoinType::Outer) {
                right.cardinality
            } else {
                left.cardinality
            }
        }
        _ => children.iter().map(|child| child.cardinality).max().unwrap_or(0),
    };
    Ok(combine_children(op, &children, rows))
}

/// What a secure view reveals: how many rows it is estimated to have, and the domains of its
/// columns only if its statistics may be seen outside.
fn secure_view_stats(
    optimizer: &JoinOrderOptimizer<'_>,
    op: &mut LogicalOperator,
) -> Result<Option<RelationStats>> {
    let child = optimize_child(&optimizer.child(), &mut op.children[0])?;
    let rows = op.estimate_cardinality();
    let LogicalKind::SecureView(view) = &op.kind else {
        return Err(Error::internal("expected a secure view"));
    };
    let child = child.filter(|_| view.propagate_statistics);
    let mut stats = RelationStats::new(rows);
    stats.row_retention = child.as_ref().map_or(1.0, |child| child.row_retention);
    for binding in op.column_bindings() {
        let column = child.as_ref().and_then(|child| child.column(binding)).copied();
        stats
            .columns
            .push(column.unwrap_or_else(|| ColumnStats::new(binding, DistinctCount::fallback(rows.max(1)))));
    }
    stats.cap_current_domains();
    Ok(Some(stats))
}

/// Whether `op` outputs the rows that an INSERT, UPDATE, DELETE or MERGE returns.
fn returns_written_rows(op: &LogicalOperator) -> bool {
    match &op.kind {
        LogicalKind::Insert(_)
        | LogicalKind::Update(_)
        | LogicalKind::Delete(_)
        | LogicalKind::MergeInto(_) => true,
        LogicalKind::Projection { .. } => returns_written_rows(&op.children[0]),
        _ => false,
    }
}

/// Optimizes the inputs of a CTE, the second one with the statistics of the first, which its
/// references read.
fn cte_stats(optimizer: &JoinOrderOptimizer<'_>, op: &mut LogicalOperator) -> Result<Option<RelationStats>> {
    /// How often the recursive part is assumed to run.
    const ITERATIONS: u64 = 1000;

    let (index, is_recursive) = match op.kind {
        LogicalKind::RecursiveCte { table_index, .. } => (table_index, true),
        LogicalKind::MaterializedCte { table_index, .. } => (table_index, false),
        _ => return Err(Error::internal("expected a CTE")),
    };
    let mut definition = optimize_child(&optimizer.child(), &mut op.children[0])?;
    let input = &mut op.children[0];
    if definition.is_none() && returns_written_rows(input) {
        // The triggers of a table read them as such a CTE. DuckDB takes them for none and then
        // builds its hash tables on them.
        let rows = input.estimate_cardinality();
        definition = Some(RelationStats::uniform(input.column_bindings(), rows, rows));
    }
    let definition_rows = definition.as_ref().map_or(0, |stats| stats.cardinality);
    let scope = CteScope {
        index,
        is_recursive,
        stats: definition,
        outer: optimizer.ctes,
    };
    let consumer = JoinOrderOptimizer {
        ctes: Some(&scope),
        ..optimizer.child()
    };
    let result = optimize_child(&consumer, &mut op.children[1])?;
    let mut rows = result.as_ref().map_or(0, |stats| stats.cardinality);
    if is_recursive {
        rows = definition_rows.saturating_add(rows.saturating_mul(ITERATIONS));
    }
    op.estimated_cardinality = Some(rows);
    let bindings = op.column_bindings();
    let mut stats = result.and_then(|stats| stats.project(&bindings).or_else(|| stats.rebind(&bindings)));
    if is_recursive && let Some(stats) = &mut stats {
        // One step does not tell the values of all of them.
        stats.cardinality = rows;
        stats.row_retention = 1.0;
        for column in &mut stats.columns {
            *column = ColumnStats::new(column.binding, DistinctCount::fallback(rows));
        }
    }
    Ok(stats)
}

/// Optimizes the inputs of a delim join, the second one with the statistics of the distinct
/// values of the first that its delim scans read.
fn delim_join_stats(
    optimizer: &JoinOrderOptimizer<'_>,
    op: &mut LogicalOperator,
) -> Result<Option<RelationStats>> {
    let left = optimize_child(&optimizer.child(), &mut op.children[0])?;
    let LogicalKind::ComparisonJoin(join) = &op.kind else {
        return Err(Error::internal("expected a delim join"));
    };
    let Some(left) = left else { return Ok(None) };
    let Some(distinct) = delim_scan_stats(optimizer, join, &left) else {
        return Ok(None);
    };
    let consumer = JoinOrderOptimizer {
        delim_scan_stats: Some(&distinct),
        ..optimizer.child()
    };
    let right = optimize_child(&consumer, &mut op.children[1])?;
    let LogicalKind::ComparisonJoin(join) = &op.kind else {
        return Err(Error::internal("expected a delim join"));
    };
    let preserves_right = matches!(
        join.join_type,
        JoinType::Right | JoinType::RightSemi | JoinType::RightAnti
    );
    let is_semi_or_anti = matches!(
        join.join_type,
        JoinType::Semi | JoinType::Anti | JoinType::RightSemi | JoinType::RightAnti
    );
    if is_semi_or_anti {
        let unknown = RelationStats::default();
        let estimate = estimate_semi_anti_join_operator(join, &left, right.as_ref().unwrap_or(&unknown));
        let mut stats = if preserves_right { right } else { Some(left) };
        if let Some(stats) = &mut stats {
            stats.apply_cardinality(estimate.cardinality as u64);
        }
        return Ok(stats);
    }
    let mut stats = if preserves_right { right } else { Some(left) };
    for column in stats.iter_mut().flat_map(|stats| &mut stats.columns) {
        column.evidence = DomainEvidence::default();
    }
    Ok(stats)
}

/// The statistics of the duplicate-free columns a delim join passes to its right side.
fn delim_scan_stats(
    optimizer: &JoinOrderOptimizer<'_>,
    join: &LogicalComparisonJoin,
    left: &RelationStats,
) -> Option<RelationStats> {
    let groups = join.duplicate_eliminated_columns.clone();
    let all_groups: GroupingSet = (0..groups.len() as u64).collect();
    let aggregate = LogicalAggregate {
        group_index: u64::MAX - 1,
        aggregate_index: u64::MAX,
        groupings_index: u64::MAX,
        groups,
        grouping_sets: vec![all_groups],
        grouping_functions: Vec::new(),
        group_stats: Vec::new(),
        distinct_validity: roastedduck_planner::TupleDataValidityType::default(),
    };
    let op = LogicalOperator::new(LogicalKind::Aggregate(Box::new(aggregate)));
    let LogicalKind::Aggregate(aggregate) = &op.kind else {
        return None;
    };
    extract_aggregation_stats(&op, aggregate, left, optimizer.context)
}

/// The statistics of an operator that outputs columns of its inputs, `rows` rows.
fn combine_children(op: &LogicalOperator, children: &[&RelationStats], rows: u64) -> Option<RelationStats> {
    let lookup = ColumnLookup::new(children);
    let mut result = RelationStats::new(rows);
    for binding in op.column_bindings() {
        let column = lookup.find(binding)?;
        result.columns.push(ColumnStats {
            evidence: DomainEvidence::default(),
            ..*column
        });
    }
    result.cap_current_domains();
    Some(result)
}
