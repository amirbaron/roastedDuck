//! Reuse a materialized join as the input to a duplicate-insensitive aggregate.
//! The extra relation must be joined exactly on the SEMI join's domain keys.
//! It can then repeat a group, but cannot add or remove values within it.

use super::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, Optimizer, Origin, Result,
    Scope, column, comparison_join, complete, invertible, origin, reference, slot,
};
use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_catalog::CatalogEntry;
use roastedduck_function::aggregate::DistinctDependence;
use roastedduck_planner::operator::{ExpressionTableFilter, LogicalGet};
use roastedduck_storage::TableFilter;
use std::sync::Arc;

type Edge<'a> = (Origin<'a>, Origin<'a>);

struct Domain<'a> {
    reader: &'a LogicalOperator,
    keys: Vec<(Origin<'a>, usize)>,
}

fn trace(
    mut op: &LogicalOperator,
    mut binding: ColumnBinding,
    count: usize,
) -> Option<(&LogicalOperator, usize)> {
    let mut grouped = false;
    loop {
        let index = binding.column_index as usize;
        let expr = match &op.kind {
            LogicalKind::CteRef {
                table_index,
                is_recurring: false,
                ..
            } if *table_index == binding.table_index => return Some((op, index)),
            LogicalKind::Projection { table_index }
                if *table_index == binding.table_index
                    && !op.expressions.iter().any(Expression::is_volatile) =>
            {
                op.expressions.get(index)?
            }
            LogicalKind::Aggregate(info)
                if !grouped
                    && complete(info)
                    && op.expressions.is_empty()
                    && info.groups.len() == count
                    && info.group_index == binding.table_index =>
            {
                grouped = true;
                info.groups.get(index)?
            }
            _ => return None,
        };
        op = op.children.first()?;
        binding = reference(invertible(expr), op)?;
    }
}

#[derive(Default)]
struct Graph<'a> {
    sources: Vec<&'a LogicalGet>,
    edges: Vec<Edge<'a>>,
    domain: Option<Domain<'a>>,
}

fn source<'a>(op: &'a LogicalOperator, expr: &Expression) -> Option<Origin<'a>> {
    origin(op, reference(expr, op)?, true)
}

impl<'a> Graph<'a> {
    fn scan(&self, table: &Arc<CatalogEntry>) -> Option<&'a LogicalGet> {
        self.sources
            .iter()
            .copied()
            .find(|get| get.table.as_ref().is_some_and(|t| Arc::ptr_eq(table, t)))
    }

    fn collect(&mut self, op: &'a LogicalOperator, allow_domain: bool) -> Option<()> {
        match &op.kind {
            LogicalKind::Projection { .. } if !op.expressions.iter().any(Expression::is_volatile) => {}
            LogicalKind::Filter { .. } if op.expressions.is_empty() => {}
            LogicalKind::Get(get)
                if op.children.is_empty()
                    && get.sample_options.is_none()
                    && get.dynamic_filters.is_none()
                    && self.scan(get.table.as_ref()?).is_none() =>
            {
                self.sources.push(get);
                return Some(());
            }
            LogicalKind::ComparisonJoin(_) => {
                let join = comparison_join(op)?;
                if join
                    .conditions
                    .iter()
                    .any(|c| c.comparison != ExpressionType::CompareEqual)
                {
                    return None;
                }
                let [left, right] = op.children.as_slice() else {
                    return None;
                };
                match join.join_type {
                    JoinType::Inner => {
                        for cond in &join.conditions {
                            self.edges
                                .push((source(left, &cond.left)?, source(right, &cond.right)?));
                        }
                        roastedduck_common::stack::grow(|| self.collect(left, allow_domain))?;
                        return roastedduck_common::stack::grow(|| self.collect(right, allow_domain));
                    }
                    JoinType::Semi | JoinType::RightSemi if allow_domain && self.domain.is_none() => {
                        let reverse = join.join_type == JoinType::RightSemi;
                        let (core, domain) = if reverse { (right, left) } else { (left, right) };
                        let mut keys = Vec::new();
                        let mut reader = None;
                        for cond in &join.conditions {
                            let (key, other) = if reverse {
                                (&cond.right, &cond.left)
                            } else {
                                (&cond.left, &cond.right)
                            };
                            let (cte, col) = trace(domain, reference(other, domain)?, join.conditions.len())?;
                            if reader.replace(cte).is_some_and(|prev| !std::ptr::eq(prev, cte)) {
                                return None;
                            }
                            keys.push((source(core, key)?, col));
                        }
                        self.domain = Some(Domain {
                            reader: reader?,
                            keys,
                        });
                        return roastedduck_common::stack::grow(|| self.collect(core, false));
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        roastedduck_common::stack::grow(|| self.collect(op.children.first()?, allow_domain))
    }
}

/// The scan filter map is keyed by stored column id, independently of projection order.
fn same_filter(left: &TableFilter, right: &TableFilter) -> bool {
    use TableFilter as T;
    match (left, right) {
        (T::ConstantComparison { op: l, constant: x }, T::ConstantComparison { op: r, constant: y }) => {
            l == r && x == y
        }
        (T::IsNull, T::IsNull) | (T::IsNotNull, T::IsNotNull) => true,
        (T::Expression(l), T::Expression(r)) => {
            let Some(lhs) = l.as_any().downcast_ref::<ExpressionTableFilter>() else {
                return false;
            };
            let Some(rhs) = r.as_any().downcast_ref::<ExpressionTableFilter>() else {
                return false;
            };
            !lhs.expression.is_volatile() && lhs.expression.equals(&rhs.expression)
        }
        (T::And(l), T::And(r)) | (T::Or(l), T::Or(r)) => {
            l.len() == r.len() && l.iter().zip(r).all(|(x, y)| same_filter(x, y))
        }
        _ => false,
    }
}

fn matches_sources(core: &Graph<'_>, producer: &Graph<'_>) -> bool {
    if core.sources.is_empty() || producer.sources.len() != core.sources.len() + 1 {
        return false;
    }
    core.sources.iter().all(|get| {
        let Some(other) = get.table.as_ref().and_then(|table| producer.scan(table)) else {
            return false;
        };
        let filters = &get.table_filters.filters;
        filters.len() == other.table_filters.filters.len()
            && filters.iter().all(|(&position, filter)| {
                let column = get.column_ids.get(position);
                other.table_filters.filters.iter().any(|(&position, candidate)| {
                    other.column_ids.get(position) == column && same_filter(filter, candidate)
                })
            })
    })
}

struct Mapping<'a> {
    keys: Vec<Edge<'a>>,
    outputs: Vec<Option<Origin<'a>>>,
    reader: &'a LogicalOperator,
}

impl Mapping<'_> {
    fn rewrite(&self, scope: &LogicalOperator, expr: &mut Expression) -> Option<()> {
        if matches!(
            expr.kind,
            ExpressionKind::ColumnRef(_) | ExpressionKind::Reference(_)
        ) {
            let binding = reference(expr, scope)?;
            if let LogicalKind::Projection { .. } = scope.kind {
                *expr = scope.expressions.get(binding.column_index as usize)?.clone();
                return self.rewrite(scope.children.first()?, expr);
            }
            let value = origin(scope, binding, true)?;
            let mapped = self
                .keys
                .iter()
                .find(|(key, _)| *key == value)
                .map_or(value, |(_, other)| *other);
            let idx = self.outputs.iter().position(|&o| o == Some(mapped))?;
            let LogicalKind::CteRef {
                table_index,
                chunk_types,
                ..
            } = &self.reader.kind
            else {
                unreachable!()
            };
            if expr.return_type != chunk_types[idx] {
                return None;
            }
            *expr = column(slot(*table_index, idx), &chunk_types[idx]);
            return Some(());
        }
        expr.try_for_each_child_mut(|child| self.rewrite(scope, child).ok_or(()))
            .ok()
    }
}

pub(super) struct Replacement {
    groups: Vec<Expression>,
    calls: Vec<Expression>,
    reader: LogicalOperator,
}

impl Replacement {
    pub(super) fn plan(optimizer: &Optimizer, op: &LogicalOperator, mut scope: &Scope<'_>) -> Option<Self> {
        let LogicalKind::Aggregate(info) = &op.kind else {
            return None;
        };
        let [input] = op.children.as_slice() else {
            return None;
        };
        if !complete(info)
            || op.expressions.is_empty()
            || info.groups.iter().any(Expression::is_volatile)
            || !op.expressions.iter().all(|expr| {
                let ExpressionKind::Aggregate(call) = &expr.kind else {
                    return false;
                };
                !expr.is_volatile()
                    && (call.is_distinct()
                        || call.function.distinct_dependence == DistinctDependence::NotDistinctDependent)
            })
        {
            return None;
        }
        let mut core = Graph::default();
        core.collect(input, true)?;
        let domain = core.domain.as_ref()?;
        if domain.keys.len() != info.groups.len() {
            return None;
        }
        // Join ordering can rebuild projections without resolving their output
        // types. The existing reference already has the bound CTE schema.
        let LogicalKind::CteRef {
            cte_index,
            chunk_types,
            ..
        } = &domain.reader.kind
        else {
            unreachable!()
        };
        while scope.index != *cte_index {
            scope = scope.parent?;
        }
        let producer = scope.producer;
        let mut graph = Graph::default();
        graph.collect(producer, false)?;
        if !matches_sources(&core, &graph) {
            return None;
        }
        let outputs = producer
            .column_bindings()
            .into_iter()
            .take(scope.count)
            .map(|b| origin(producer, b, true))
            .collect::<Vec<_>>();
        let mut keys = Vec::new();
        for (&(key, idx), group) in domain.keys.iter().zip(&info.groups) {
            let other = (*outputs.get(idx)?)?;
            if source(input, group)? != key || core.scan(other.table).is_some() {
                return None;
            }
            keys.push((key, other));
        }
        // Match the full multiset of edges, including the link to the extra source.
        for &(a, b) in core.edges.iter().chain(&keys) {
            let i = graph
                .edges
                .iter()
                .position(|&(x, y)| (a == x && b == y) || (a == y && b == x))?;
            graph.edges.swap_remove(i);
        }
        if !graph.edges.is_empty() {
            return None;
        }
        let types = chunk_types.get(..scope.count)?.to_vec();
        let mut reader = LogicalOperator::new(LogicalKind::CteRef {
            table_index: optimizer.generate_table_index(),
            cte_index: *cte_index,
            chunk_types: types,
            bound_columns: (0..scope.count)
                .map(|i| format!("__aggregate_reuse{i}").into())
                .collect(),
            correlated_columns: 0,
            is_recurring: false,
        });
        reader.estimated_cardinality = producer.estimated_cardinality;
        let mapping = Mapping {
            keys,
            outputs,
            reader: &reader,
        };
        let mut groups = info.groups.clone();
        let mut calls = op.expressions.clone();
        for expr in groups.iter_mut().chain(&mut calls) {
            mapping.rewrite(input, expr)?;
        }
        Some(Self {
            groups,
            calls,
            reader,
        })
    }

    pub(super) fn apply(self, op: &mut LogicalOperator) -> Result<()> {
        let LogicalKind::Aggregate(info) = &mut op.kind else {
            unreachable!()
        };
        info.groups = self.groups;
        op.expressions = self.calls;
        op.children[0] = self.reader;
        op.resolve_operator_types()
    }
}
