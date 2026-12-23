//! Restrict a dependent CTE producer to the join keys its row scan can
//! match. Its other reader generates the distinct keys for a dependent
//! plan, so filtering the producer can avoid whole recursive partitions.

use crate::expression_util::{can_throw, column_bindings, replace_column_refs};
use crate::join_order::relation_statistics::{self, DomainSource, RelationStats};
use crate::logical_operator_deep_copy::deep_copy;
use crate::optimizer::Optimizer;
use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_common::{Result, stack::grow};
use roastedduck_planner::operator::{JoinCondition, LogicalComparisonJoin};
use roastedduck_planner::{
    ColumnBinding, DistinctType, Expression, ExpressionKind, LogicalKind, LogicalOperator,
    LogicalOperatorType,
};
use roastedduck_types::LogicalType;
use std::collections::HashMap;

fn safe(expr: &Expression) -> bool {
    !expr.is_volatile() && !expr.contains_barrier() && !can_throw(expr)
        && !expr.any(&|e|matches!(&e.kind,ExpressionKind::Function(f) if matches!(f.function.name.as_bytes(),b"nextval"|b"setval")))
}

fn can_pass(op: &LogicalOperator) -> bool {
    let mut allowed = true;
    op.for_each_expression(|expr| allowed &= safe(expr));
    allowed
}

#[derive(Clone)]
struct Key {
    expr: Expression,
    binding: ColumnBinding,
}

impl Key {
    fn new(expr: &Expression) -> Option<Self> {
        let [binding] = column_bindings(expr)[..] else {
            return None;
        };
        safe(expr).then(|| Self {
            expr: expr.clone(),
            binding,
        })
    }

    /// Substitute only the single column, preserving casts and functions
    /// around it. Grouping by a computed value can change which rows match.
    fn map(&mut self, mapped: &Expression) -> Option<()> {
        let next = Self::new(mapped)?;
        replace_column_refs(&mut self.expr, &mut |_| Some(mapped.clone()));
        self.binding = next.binding;
        Some(())
    }

    fn bind(&self, bindings: &[ColumnBinding], types: &[LogicalType]) -> Option<Expression> {
        let i = self.binding.column_index as usize;
        let col = Expression::column_ref("", types.get(i)?.clone(), *bindings.get(i)?, 0);
        let mut result = self.expr.clone();
        replace_column_refs(&mut result, &mut |_| Some(col.clone()));
        Some(result)
    }
}

fn contains(op: &LogicalOperator, keys: &[Key]) -> bool {
    let columns = op.column_bindings();
    keys.iter().all(|k| columns.contains(&k.binding))
}

/// Only a key present in every grouping set is guaranteed to be an
/// input value. DISTINCT ON chooses a representative and is a boundary.
fn descend(op: &LogicalOperator, keys: &mut [Key]) -> Option<()> {
    match &op.kind {
        LogicalKind::Projection { table_index } => {
            for key in keys {
                if key.binding.table_index != *table_index {
                    return None;
                }
                key.map(op.expressions.get(key.binding.column_index as usize)?)?;
            }
        }
        LogicalKind::Aggregate(aggr) => {
            for key in keys {
                let col = key.binding.column_index;
                if key.binding.table_index != aggr.group_index
                    || aggr.grouping_sets.iter().any(|s| !s.contains(&col))
                {
                    return None;
                }
                key.map(aggr.groups.get(col as usize)?)?;
            }
        }
        LogicalKind::Distinct {
            distinct_type: DistinctType::Distinct,
            ..
        }
        | LogicalKind::Filter { .. } => {}
        _ => return None,
    }
    Some(())
}

fn find_source(mut op: &LogicalOperator, keys: &mut [Key]) -> Option<u64> {
    loop {
        if !contains(op, keys) {
            return None;
        }
        if let LogicalKind::CteRef {
            cte_index,
            is_recurring: false,
            ..
        } = op.kind
        {
            return Some(cte_index);
        }
        descend(op, keys)?;
        op = op.children.first()?;
    }
}

/// Re-executing a scan is only worthwhile if its unfiltered size is
/// bounded. A selective predicate alone does not make a large scan cheap.
fn copyable_rows(mut op: &LogicalOperator) -> Option<u64> {
    loop {
        if !can_pass(op) {
            return None;
        }
        match &op.kind {
            LogicalKind::Projection { .. } | LogicalKind::Filter { .. } => op = op.children.first()?,
            LogicalKind::Get(scan)
                if scan.table.is_some() && scan.sample_options.is_none() && op.children.is_empty() =>
            {
                return scan.table_cardinality();
            }
            _ => return None,
        }
    }
}

enum Source {
    Reader(u64),
    Scan(Box<LogicalOperator>, u64),
}

struct Candidate {
    source: Source,
    source_keys: Vec<Key>,
    target_keys: Vec<Key>,
    comparisons: Vec<ExpressionType>,
}

/// Trace the target down the join's other input. A source can constrain
/// either side of an INNER join, but only the preserved side of a LEFT join.
fn targets(op: &LogicalOperator, mut keys: Vec<Key>, emit: &mut impl FnMut(u64, u64, Vec<Key>)) {
    if !contains(op, &keys) || !can_pass(op) {
        return;
    }
    match &op.kind {
        LogicalKind::CteRef {
            table_index,
            cte_index,
            is_recurring: false,
            ..
        } => emit(*cte_index, *table_index, keys),
        LogicalKind::MaterializedCte { .. } => grow(|| targets(&op.children[1], keys, emit)),
        LogicalKind::SetOperation {
            operator_type: LogicalOperatorType::LogicalUnion,
            ..
        } => {
            let bindings = op.column_bindings();
            for child in &op.children {
                let columns = child.column_bindings();
                let mut mapped = keys.clone();
                for key in &mut mapped {
                    let Some(index) = bindings.iter().position(|b| *b == key.binding) else {
                        return;
                    };
                    let Some(&binding) = columns.get(index) else {
                        return;
                    };
                    key.binding = binding;
                }
                grow(|| targets(child, mapped, emit));
            }
        }
        LogicalKind::ComparisonJoin(join)
            if join.operator_type == LogicalOperatorType::LogicalComparisonJoin =>
        {
            match join.join_type {
                JoinType::Inner => {
                    grow(|| targets(&op.children[0], keys.clone(), emit));
                    grow(|| targets(&op.children[1], keys, emit));
                }
                JoinType::Left | JoinType::Semi | JoinType::Anti | JoinType::Mark => {
                    grow(|| targets(&op.children[0], keys, emit));
                }
                _ => {}
            }
        }
        _ => {
            if (matches!(op.kind, LogicalKind::Order { .. }) || descend(op, &mut keys).is_some())
                && let [child] = op.children.as_slice()
            {
                grow(|| targets(child, keys, emit));
            }
        }
    }
}

type Candidates = HashMap<u64, Vec<Candidate>>;

fn collect(op: &LogicalOperator, eligible: &HashMap<u64, u64>, filters: &mut Candidates) {
    for child in &op.children {
        grow(|| collect(child, eligible, filters));
    }
    let LogicalKind::ComparisonJoin(join) = &op.kind else {
        return;
    };
    if join.operator_type != LogicalOperatorType::LogicalComparisonJoin
        || join.join_type != JoinType::Inner
        || !can_pass(op)
    {
        return;
    }
    let mut columns = [Vec::new(), Vec::new()];
    let mut comparisons = Vec::new();
    for cond in &join.conditions {
        if matches!(
            cond.comparison,
            ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
        ) && let (Some(left), Some(right)) = (Key::new(&cond.left), Key::new(&cond.right))
        {
            columns[0].push(left);
            columns[1].push(right);
            comparisons.push(cond.comparison);
        }
    }
    if comparisons.is_empty() {
        return;
    }
    for side in 0..2 {
        let source = &op.children[side];
        let mut source_keys = columns[side].clone();
        let reader = find_source(source, &mut source_keys);
        let mut size = None;
        if reader.is_none() {
            size = copyable_rows(source);
            if size.is_none() || !contains(source, &columns[side]) {
                continue;
            }
            let bindings = source.column_bindings();
            source_keys.clone_from(&columns[side]);
            for key in &mut source_keys {
                let Some(position) = bindings.iter().position(|b| *b == key.binding) else {
                    return;
                };
                key.binding = ColumnBinding::new(0, position as u64);
            }
        }
        targets(
            &op.children[1 - side],
            columns[1 - side].clone(),
            &mut |id, scan, target_keys| {
                if eligible.get(&id) != Some(&scan) || reader == Some(id) {
                    return;
                }
                let source = match (reader, size) {
                    (Some(index), _) => Source::Reader(index),
                    (_, Some(n)) => Source::Scan(Box::new(source.clone()), n),
                    _ => return,
                };
                filters.entry(id).or_default().push(Candidate {
                    source,
                    source_keys: source_keys.clone(),
                    target_keys,
                    comparisons: comparisons.clone(),
                });
            },
        );
    }
}

struct Producer {
    stats: RelationStats,
    types: Vec<LogicalType>,
}

type Scope = HashMap<u64, Producer>;

/// Use the same domain evidence as join ordering, before it has run. Do
/// not guess an input size for an unrecognized or recursive producer.
fn estimate(optimizer: &Optimizer, op: &mut LogicalOperator, scope: &Scope) -> Option<RelationStats> {
    match &op.kind {
        LogicalKind::Get(_) if op.children.is_empty() => {
            Some(relation_statistics::extract_get_stats(op, optimizer.context()))
        }
        LogicalKind::CteRef {
            cte_index,
            is_recurring: false,
            ..
        } => {
            let mut stats = scope.get(cte_index)?.stats.clone();
            stats.rebind(&op.column_bindings());
            Some(stats)
        }
        LogicalKind::Projection { .. }
        | LogicalKind::Filter { .. }
        | LogicalKind::Aggregate(_)
        | LogicalKind::Distinct { .. } => {
            let mut input = grow(|| estimate(optimizer, &mut op.children[0], scope))?;
            match &op.kind {
                LogicalKind::Projection { .. } => {
                    Some(relation_statistics::extract_projection_stats(op, &input))
                }
                LogicalKind::Aggregate(a) => Some(relation_statistics::extract_aggregation_stats(
                    a,
                    &op.column_bindings(),
                    &input,
                )),
                LogicalKind::Filter { .. } => {
                    input.apply_filter(&op.expressions);
                    Some(input)
                }
                LogicalKind::Distinct { distinct_targets, .. } => {
                    input.apply_distinct(distinct_targets);
                    Some(input)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

impl Candidate {
    /// Require a build at most a quarter the size of the producer and a
    /// measured domain reduction of at least half on one of the keys.
    #[allow(clippy::cast_precision_loss, reason = "ratios of estimated row counts")]
    fn cost(&mut self, optimizer: &Optimizer, scope: &Scope, target: &RelationStats) -> Option<(f64, u64)> {
        let stats;
        let source = match &mut self.source {
            Source::Reader(index) => &scope.get(index)?.stats,
            Source::Scan(scan, rows) => {
                if *rows > target.cardinality {
                    return None;
                }
                stats = estimate(optimizer, scan, scope)?;
                &stats
            }
        };
        if source.cardinality > target.cardinality / 4 {
            return None;
        }
        let mut fraction = 1.0_f64;
        for (left, right) in self.target_keys.iter().zip(&self.source_keys) {
            let domain = target.columns.get(left.binding.column_index as usize)?.total;
            let keys = source.columns.get(right.binding.column_index as usize)?.total;
            if domain.source == DomainSource::Cardinality || domain.count == 0 {
                continue;
            }
            let kept = keys.count.min(source.cardinality);
            fraction = fraction.min(kept as f64 / domain.count.min(target.cardinality) as f64);
        }
        (fraction <= 0.5).then_some((fraction, source.cardinality))
    }

    fn build(self, optimizer: &Optimizer, scope: &Scope, target: &mut LogicalOperator) -> Result<bool> {
        let mut source = match self.source {
            Source::Scan(scan, _) => match deep_copy(optimizer, &scan) {
                Some(copy) => copy,
                None => return Ok(false),
            },
            Source::Reader(index) => {
                let types = scope[&index].types.clone();
                LogicalOperator::new(LogicalKind::CteRef {
                    table_index: optimizer.generate_table_index(),
                    cte_index: index,
                    bound_columns: (0..types.len()).map(|i| format!("key_{i}").into()).collect(),
                    chunk_types: types,
                    correlated_columns: 0,
                    is_recurring: false,
                })
            }
        };
        source.resolve_operator_types()?;
        let source_columns = source.column_bindings();
        let target_columns = target.column_bindings();
        let mut join = LogicalComparisonJoin::new(JoinType::Semi, LogicalOperatorType::LogicalComparisonJoin);
        for ((target_key, source_key), comparison) in self
            .target_keys
            .iter()
            .zip(&self.source_keys)
            .zip(self.comparisons)
        {
            let Some(left) = target_key.bind(&target_columns, &target.types) else {
                return Ok(false);
            };
            let Some(right) = source_key.bind(&source_columns, &source.types) else {
                return Ok(false);
            };
            if left.return_type != right.return_type {
                return Ok(false);
            }
            join.conditions.push(JoinCondition {
                left,
                right,
                comparison,
            });
        }
        let input = std::mem::replace(
            target,
            LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join))),
        );
        target.children = vec![input, source];
        target.resolve_operator_types()?;
        Ok(true)
    }
}

fn restrict(
    optimizer: &Optimizer,
    scope: &Scope,
    producer: &mut LogicalOperator,
    mut candidates: Vec<Candidate>,
) -> Result<Option<Producer>> {
    let Some(mut stats) = estimate(optimizer, producer, scope) else {
        return Ok(None);
    };
    producer.resolve_operator_types()?;
    if stats.cardinality != 0 {
        let best = candidates
            .iter_mut()
            .enumerate()
            .filter_map(|(i, c)| Some((i, c.cost(optimizer, scope, &stats)?)))
            .min_by(|(_, a), (_, b)| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        if let Some((index, (fraction, _))) = best
            && candidates.swap_remove(index).build(optimizer, scope, producer)?
        {
            #[allow(
                clippy::cast_precision_loss,
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "estimated selectivity lies in [0,1]"
            )]
            let rows = (stats.cardinality as f64 * fraction).ceil() as u64;
            stats.apply_cardinality(rows);
            for col in &mut stats.columns {
                col.evidence = relation_statistics::DomainEvidence::default();
            }
        }
    }
    Ok(Some(Producer {
        stats,
        types: producer.types.clone(),
    }))
}

/// A definition may read only enclosing CTEs that are already available.
/// Visiting outer definitions first also carries their restricted counts
/// into cost estimates for nested producers.
fn apply(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    filters: &mut Candidates,
    scope: &mut Scope,
) -> Result<()> {
    if let LogicalKind::MaterializedCte { table_index, .. } = op.kind
        && let [producer, consumer] = op.children.as_mut_slice()
    {
        let entry = if let Some(candidates) = filters.remove(&table_index) {
            restrict(optimizer, scope, producer, candidates)?
        } else {
            None
        };
        grow(|| apply(optimizer, producer, filters, scope))?;
        if let Some(entry) = entry {
            scope.insert(table_index, entry);
        }
        grow(|| apply(optimizer, consumer, filters, scope))?;
        scope.remove(&table_index);
    } else {
        for child in &mut op.children {
            grow(|| apply(optimizer, child, filters, scope))?;
        }
    }
    Ok(())
}

pub(super) fn push(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    let mut ctes = Vec::new();
    super::find_candidates(plan, &mut Vec::new(), &mut ctes);
    let eligible = ctes
        .iter()
        .filter_map(|info| Some((info.table_index, super::valid_dependency(plan, info)?.row_scan)))
        .collect::<HashMap<_, _>>();
    if eligible.is_empty() {
        return Ok(());
    }
    let mut filters = Candidates::new();
    collect(plan, &eligible, &mut filters);
    let sources = filters
        .values()
        .flatten()
        .filter_map(|f| match f.source {
            Source::Reader(id) => Some(id),
            Source::Scan(..) => None,
        })
        .collect::<Vec<_>>();
    for id in sources {
        filters.entry(id).or_default();
    }
    if filters.is_empty() {
        return Ok(());
    }
    apply(optimizer, plan, &mut filters, &mut Scope::new())
}
