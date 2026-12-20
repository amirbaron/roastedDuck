//! DISTINCT branches of DuckDB's `MultiStageAggregateRewriter`. The first
//! aggregation groups by comparison keys. The second consumes one original
//! argument tuple per key, sharing a branch across compatible calls.

use super::{
    Bindings, BoundAggregateExpression, BranchInput, Error, Expression, ExpressionKind, InputKind,
    LogicalAggregate, LogicalKind, LogicalOperator, LogicalOperatorType, LogicalType, Optimizer, Result,
    Rewrite, Value, aggregate, bind_aggregate_function, column, group_by, new_aggregate, rebound, slot,
};
use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_function::AggregateCollation;
use roastedduck_planner::collation_binding::push_collation;
use roastedduck_planner::expression::AggregateType;
use roastedduck_planner::operator::{JoinCondition, LogicalComparisonJoin};

fn find(args: &[Expression], needle: &Expression) -> Option<usize> {
    args.iter().position(|arg| arg.equals(needle))
}

struct DistinctSet {
    indices: Vec<usize>,
    keys: Vec<Expression>,
    extra_orders: Vec<Expression>,
}

impl DistinctSet {
    fn new(optimizer: &Optimizer, index: usize, call: &BoundAggregateExpression) -> Result<Self> {
        let keys = call
            .children
            .iter()
            .map(|arg| {
                if matches!(call.function.collation, AggregateCollation::PushDistinct) {
                    // COUNT has already had its arguments normalized by the binder.
                    Ok(arg.clone())
                } else {
                    push_collation(optimizer.context(), arg.clone(), &arg.return_type)
                }
            })
            .collect::<Result<_>>()?;
        let mut extra_orders = Vec::new();
        if let Some(orders) = &call.order_bys {
            for order in &orders.orders {
                if find(&call.children, &order.expression).is_none()
                    && find(&extra_orders, &order.expression).is_none()
                {
                    extra_orders.push(order.expression.clone());
                }
            }
        }
        Ok(Self {
            indices: vec![index],
            keys,
            extra_orders,
        })
    }

    fn compatible(&self, other: &Self, calls: &[Expression]) -> bool {
        let left = aggregate(&calls[self.indices[0]]);
        let right = aggregate(&calls[other.indices[0]]);
        left.children.len() == right.children.len()
            && left
                .children
                .iter()
                .zip(&right.children)
                .all(|(a, b)| a.return_type.equals_including_collation(&b.return_type) && a.equals(b))
            && self.keys.iter().zip(&other.keys).all(|(a, b)| a.equals(b))
            && match (&left.filter, &right.filter) {
                (Some(a), Some(b)) => a.equals(b),
                (None, None) => true,
                _ => false,
            }
            && self.extra_orders.len() == other.extra_orders.len()
            && self
                .extra_orders
                .iter()
                .all(|order| find(&other.extra_orders, order).is_some())
    }
}

pub(super) struct Branch {
    pub(super) table: u64,
    pub(super) plan: LogicalOperator,
    pub(super) indices: Vec<usize>,
}

/// Expose each branch through a stable, contiguous output layout.
fn project_branch(
    optimizer: &Optimizer,
    input: LogicalOperator,
    info: LogicalAggregate,
    calls: Vec<Expression>,
    indices: Vec<usize>,
    estimate: Option<u64>,
) -> Branch {
    let table = optimizer.generate_table_index();
    let mut expressions = Vec::new();
    for (i, group) in info.groups.iter().enumerate() {
        expressions.push(column(slot(info.group_index, i), &group.return_type));
    }
    for (i, call) in calls.iter().enumerate() {
        expressions.push(column(slot(info.aggregate_index, i), &call.return_type));
    }
    let mut aggregate = group_by(input, info, calls);
    aggregate.estimated_cardinality = estimate;
    let mut plan = LogicalOperator::projection(table, expressions, aggregate);
    plan.estimated_cardinality = estimate;
    Branch { table, plan, indices }
}

impl Rewrite<'_> {
    fn distinct(&self, input: LogicalOperator, replacements: &Bindings, set: DistinctSet) -> Result<Branch> {
        let source = aggregate(&self.calls[set.indices[0]]);
        let groups = self.groups.iter().map(|g| rebound(g, replacements)).collect();
        let mut inner = new_aggregate(self.optimizer, groups);
        let mut representatives = Vec::new();
        let mut values = Vec::new();
        for (arg, key) in source.children.iter().zip(&set.keys) {
            let value = if key.equals(arg) {
                slot(inner.group_index, inner.groups.len())
            } else {
                let first = bind_aggregate_function(
                    self.optimizer.context(),
                    "first",
                    vec![rebound(arg, replacements)],
                )?;
                let binding = slot(inner.aggregate_index, representatives.len());
                representatives.push(first);
                binding
            };
            values.push(value);
            inner.groups.push(rebound(key, replacements));
        }
        let order_offset = inner.groups.len();
        inner
            .groups
            .extend(set.extra_orders.iter().map(|e| rebound(e, replacements)));
        // FILTER participates in deduplication rather than removing rows:
        // groups with no qualifying rows must still reach the final stage.
        let filter = source.filter.as_ref().map(|expr| {
            let binding = slot(inner.group_index, inner.groups.len());
            inner.groups.push(rebound(expr, replacements));
            binding
        });
        let final_groups = self
            .groups
            .iter()
            .enumerate()
            .map(|(i, g)| column(slot(inner.group_index, i), &g.return_type))
            .collect();
        let mut final_calls = Vec::new();
        for &index in &set.indices {
            let mut expr = self.calls[index].clone();
            let ExpressionKind::Aggregate(call) = &mut expr.kind else {
                unreachable!()
            };
            call.aggr_type = AggregateType::NonDistinct;
            if let Some(orders) = &mut call.order_bys {
                for order in &mut orders.orders {
                    let binding = if let Some(i) = find(&call.children, &order.expression) {
                        values[i]
                    } else {
                        let i = find(&set.extra_orders, &order.expression)
                            .ok_or_else(|| Error::internal("Missing DISTINCT order expression"))?;
                        slot(inner.group_index, order_offset + i)
                    };
                    order.expression = column(binding, &order.expression.return_type);
                }
            }
            for (arg, &binding) in call.children.iter_mut().zip(&values) {
                *arg = column(binding, &arg.return_type);
            }
            call.filter = filter.map(|binding| column(binding, &LogicalType::BOOLEAN));
            final_calls.push(expr);
        }
        let distinct = group_by(input, inner, representatives);
        let info = new_aggregate(self.optimizer, final_groups);
        Ok(project_branch(
            self.optimizer,
            distinct,
            info,
            final_calls,
            set.indices,
            self.estimate,
        ))
    }

    pub(super) fn regular(
        &self,
        input: LogicalOperator,
        replacements: &Bindings,
        indices: Vec<usize>,
    ) -> Branch {
        let groups = self.groups.iter().map(|g| rebound(g, replacements)).collect();
        let calls = indices
            .iter()
            .map(|&i| rebound(&self.calls[i], replacements))
            .collect();
        project_branch(
            self.optimizer,
            input,
            new_aggregate(self.optimizer, groups),
            calls,
            indices,
            self.estimate,
        )
    }

    fn join(&self, left: LogicalOperator, anchor: u64, right: Branch) -> LogicalOperator {
        if self.groups.is_empty() {
            // Both sides produce one row even when the input was empty.
            return LogicalOperator::cross_product(left, right.plan);
        }
        let mut join =
            LogicalComparisonJoin::new(JoinType::Inner, LogicalOperatorType::LogicalComparisonJoin);
        for (i, group) in self.groups.iter().enumerate() {
            join.conditions.push(JoinCondition {
                left: column(slot(anchor, i), &group.return_type),
                right: column(slot(right.table, i), &group.return_type),
                comparison: ExpressionType::CompareNotDistinctFrom,
            });
        }
        LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join)))
            .with_children(vec![left, right.plan])
    }
}

pub(super) fn rewrite(
    rewrite: &Rewrite<'_>,
    info: &LogicalAggregate,
    child: LogicalOperator,
    replacements: &mut Bindings,
) -> Result<LogicalOperator> {
    let optimizer = rewrite.optimizer;
    let calls = rewrite.calls;
    let mut distinct: Vec<DistinctSet> = Vec::new();
    let mut regular = Vec::new();
    for (index, expr) in calls.iter().enumerate() {
        let call = aggregate(expr);
        if call.is_distinct() {
            let set = DistinctSet::new(optimizer, index, call)?;
            if let Some(existing) = distinct.iter_mut().find(|s| s.compatible(&set, calls)) {
                existing.indices.push(index);
            } else {
                distinct.push(set);
            }
        } else {
            regular.push(index);
        }
    }
    let shared = distinct.len() + usize::from(!regular.is_empty()) > 1;
    let mut input = BranchInput::new(optimizer, child, shared, InputKind::Aggregate)?;
    let mut branches = Vec::new();
    for set in distinct {
        let (source, mapping) = input.reader(optimizer)?;
        branches.push(rewrite.distinct(source, &mapping, set)?);
    }
    if !regular.is_empty() {
        let (source, mapping) = input.reader(optimizer)?;
        branches.push(rewrite.regular(source, &mapping, regular));
    }
    assemble(rewrite, info, input, branches, replacements)
}

/// Join independent aggregate stages on the original grouping keys, then
/// restore their result columns to the order of the source calls.
pub(super) fn assemble(
    rewrite: &Rewrite<'_>,
    info: &LogicalAggregate,
    input: BranchInput,
    branches: Vec<Branch>,
    replacements: &mut Bindings,
) -> Result<LogicalOperator> {
    let calls = rewrite.calls;
    let optimizer = rewrite.optimizer;
    let mut outputs = vec![None; calls.len()];
    for branch in &branches {
        for (i, &original) in branch.indices.iter().enumerate() {
            outputs[original] = Some(slot(branch.table, info.groups.len() + i));
        }
    }
    let mut branches = branches.into_iter();
    let first = branches
        .next()
        .ok_or_else(|| Error::internal("No aggregate branch"))?;
    let joined = branches.fold(first.plan, |plan, next| rewrite.join(plan, first.table, next));
    let table = optimizer.generate_table_index();
    let mut expressions = Vec::new();
    for (i, group) in info.groups.iter().enumerate() {
        replacements.insert(slot(info.group_index, i), slot(table, expressions.len()));
        expressions.push(column(slot(first.table, i), &group.return_type));
    }
    for (i, expr) in calls.iter().enumerate() {
        replacements.insert(slot(info.aggregate_index, i), slot(table, expressions.len()));
        let binding = outputs[i].ok_or_else(|| Error::internal("Missing aggregate result column"))?;
        expressions.push(column(binding, &expr.return_type));
    }
    for i in 0..info.grouping_functions.len() {
        replacements.insert(slot(info.groupings_index, i), slot(table, expressions.len()));
        expressions.push(Expression::constant(Value::bigint(0)));
    }
    let result = LogicalOperator::projection(table, expressions, joined);
    input.finish(result, rewrite.estimate)
}
