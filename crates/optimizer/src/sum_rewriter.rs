//! DuckDB's `AggregateFunctionRewriter`. Decompose averages that can share
//! work, pull constants out of sums and sort lists after aggregation.

use roastedduck_ast::{OrderByNullType, OrderType};
use roastedduck_planner::expression_nullability::NotNullExpressionAnalyzer;
use std::collections::{HashMap, HashSet};

use roastedduck_common::Result;
use roastedduck_planner::function_binder::add_cast_to_type;
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use crate::optimizer::{Optimizer, OptimizerType, bind_aggregate_function};

#[derive(Clone, Copy)]
enum Rule<'a> {
    Average(&'a HashSet<ColumnBinding>),
    Sum,
    List,
}

pub(crate) fn rewrite_functions(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    // Analyze the immutable input first so nullability proofs can follow
    // materialized CTE references back to their definitions.
    let mut averages = HashSet::new();
    collect_averages(
        optimizer,
        &NotNullExpressionAnalyzer::new(Some(plan)).with_context(optimizer.context()),
        plan,
        &mut averages,
    )?;
    if !averages.is_empty() {
        optimize(optimizer, plan, &mut HashMap::new(), Rule::Average(&averages))?;
    }
    rewrite_sums(optimizer, plan)?;
    optimize(optimizer, plan, &mut HashMap::new(), Rule::List)
}

/// Rewrite SUM(x + C) independently of the AVG and LIST passes.
pub fn rewrite_sums(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    optimize(optimizer, plan, &mut HashMap::new(), Rule::Sum)
}

fn ordinary_call(expr: &Expression) -> Option<&roastedduck_planner::expression::BoundAggregateExpression> {
    let ExpressionKind::Aggregate(call) = &expr.kind else {
        return None;
    };
    (!call.is_distinct()
        && !call.function.ops.is_state_export()
        && call.filter.is_none()
        && call.order_bys.is_none()
        && !expr.is_volatile())
    .then_some(call)
}

fn collect_averages(
    optimizer: &Optimizer,
    analyzer: &NotNullExpressionAnalyzer<'_>,
    op: &LogicalOperator,
    selected: &mut HashSet<ColumnBinding>,
) -> Result<()> {
    for child in &op.children {
        roastedduck_common::stack::grow(|| collect_averages(optimizer, analyzer, child, selected))?;
    }
    let LogicalKind::Aggregate(info) = &op.kind else {
        return Ok(());
    };
    let [input] = op.children.as_slice() else {
        return Ok(());
    };
    if !info.grouping_functions.is_empty()
        || (!info.groups.is_empty() && optimizer.optimizer_disabled(OptimizerType::CommonAggregate))
    {
        return Ok(());
    }
    let non_null = |arg: &Expression| {
        arg.as_constant().is_some_and(|v| !v.is_null()) || analyzer.is_not_null(input, arg)
    };
    for (idx, expr) in op.expressions.iter().enumerate() {
        let Some(avg) = ordinary_call(expr) else { continue };
        let [arg] = avg.children.as_slice() else { continue };
        if &*avg.function.name != "avg" || !arg.return_type.is_numeric() || !expr.return_type.is_numeric() {
            continue;
        }
        let binding = ColumnBinding::new(info.aggregate_index, idx as u64);
        if info.groups.is_empty() {
            selected.insert(binding);
            continue;
        }
        let sum = bind_aggregate_function(optimizer.context(), "sum", vec![arg.clone()])?;
        let count = bind_aggregate_function(optimizer.context(), "count", vec![arg.clone()])?;
        let shared_count =
            !optimizer.optimizer_disabled(OptimizerType::StatisticsPropagation) && non_null(arg);
        if op.expressions.iter().any(|other| {
            if other.equals(expr) {
                return false;
            }
            if other.equals(&sum) || other.equals(&count) {
                return true;
            }
            let Some(call) = ordinary_call(other) else {
                return false;
            };
            if !shared_count {
                return false;
            }
            match (&*call.function.name, call.children.as_slice()) {
                ("count_star" | "count", []) => true,
                ("count", [x]) => non_null(x),
                ("avg", [x]) => x.return_type.is_numeric() && other.return_type.is_numeric() && non_null(x),
                _ => false,
            }
        }) {
            selected.insert(binding);
        }
    }
    Ok(())
}

/// DuckDB's `Optimize`: rewrites an aggregate, then visits the result.
fn optimize(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    aggregate_map: &mut HashMap<ColumnBinding, ColumnBinding>,
    rule: Rule<'_>,
) -> Result<()> {
    if op.operator_type() == LogicalOperatorType::LogicalAggregateAndGroupBy {
        rewrite_aggregate(optimizer, op, aggregate_map, rule)?;
    }
    visit_operator(optimizer, op, aggregate_map, rule)
}

/// DuckDB's `VisitOperator`: set operations, CTEs and projections start a new scope of
/// remapped aggregates.
fn visit_operator(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    aggregate_map: &mut HashMap<ColumnBinding, ColumnBinding>,
    rule: Rule<'_>,
) -> Result<()> {
    match op.operator_type() {
        LogicalOperatorType::LogicalUnion
        | LogicalOperatorType::LogicalExcept
        | LogicalOperatorType::LogicalIntersect
        | LogicalOperatorType::LogicalMaterializedCte
        | LogicalOperatorType::LogicalProjection => {
            standard_visit_operator(optimizer, op, &mut HashMap::new(), rule)
        }
        _ => standard_visit_operator(optimizer, op, aggregate_map, rule),
    }
}

/// Visits the children, then points this operator's references to rewritten aggregates
/// at the projection that recomputes them.
fn standard_visit_operator(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    aggregate_map: &mut HashMap<ColumnBinding, ColumnBinding>,
    rule: Rule<'_>,
) -> Result<()> {
    for child in &mut op.children {
        roastedduck_common::stack::grow(|| optimize(optimizer, child, aggregate_map, rule))?;
    }
    if !aggregate_map.is_empty() {
        op.for_each_expression_mut(|expression| remap(expression, aggregate_map));
    }
    Ok(())
}

fn remap(expression: &mut Expression, aggregate_map: &HashMap<ColumnBinding, ColumnBinding>) {
    if let ExpressionKind::ColumnRef(column) = &mut expression.kind {
        if let Some(&binding) = aggregate_map.get(&column.binding) {
            column.binding = binding;
        }
        return;
    }
    expression.for_each_child_mut(|child| remap(child, aggregate_map));
}

/// DuckDB's `GetSmallIntegerTypesMatcher`.
fn is_small_integer(expression: &Expression) -> bool {
    matches!(
        expression.return_type.id(),
        LogicalTypeId::TinyInt
            | LogicalTypeId::SmallInt
            | LogicalTypeId::Integer
            | LogicalTypeId::BigInt
            | LogicalTypeId::UTinyInt
            | LogicalTypeId::USmallInt
            | LogicalTypeId::UInteger
            | LogicalTypeId::UBigInt
    )
}

/// DuckDB's `IntegerTypeMatcher` (`LogicalType::IsIntegral`).
fn is_integral(expression: &Expression) -> bool {
    is_small_integer(expression)
        || matches!(
            expression.return_type.id(),
            LogicalTypeId::HugeInt | LogicalTypeId::UHugeInt
        )
}

/// The position of the constant in `SUM(x + C)` / `SUM(C + x)`, if `expression` is one
/// (DuckDB's `sum_matcher`).
fn match_sum_of_addition(expression: &Expression) -> Option<usize> {
    let ExpressionKind::Aggregate(aggregate) = &expression.kind else {
        return None;
    };
    // An exported state does not match (2.0.1's `ExpressionMatcher` skips state exports).
    if &*aggregate.function.name != "sum"
        || expression.return_type.is_aggregate_state()
        || aggregate.filter.is_some()
        || aggregate.order_bys.is_some()
        || aggregate.is_distinct()
        || aggregate.children.len() != 1
    {
        return None;
    }
    let addition = &aggregate.children[0];
    let ExpressionKind::Function(function) = &addition.kind else {
        return None;
    };
    if &*function.function.name != b"+" || !is_integral(addition) || function.children.len() != 2 {
        return None;
    }
    let is_constant =
        |child: &Expression| matches!(child.kind, ExpressionKind::Constant(_)) && is_small_integer(child);
    let is_stable = |child: &Expression| !child.is_volatile() && is_small_integer(child);
    let (first, second) = (&function.children[0], &function.children[1]);
    // SOME policy: the constant and the stable expression match different children.
    if !((is_constant(first) && is_stable(second)) || (is_constant(second) && is_stable(first))) {
        return None;
    }
    Some(usize::from(!matches!(first.kind, ExpressionKind::Constant(_))))
}

enum Finish {
    Average(usize),
    Shift(usize, Expression),
    Sort(OrderType, OrderByNullType),
}

fn rewrite_aggregate(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    aggregate_map: &mut HashMap<ColumnBinding, ColumnBinding>,
    rule: Rule<'_>,
) -> Result<()> {
    let LogicalKind::Aggregate(aggregate) = &op.kind else {
        return Ok(());
    };
    if matches!(rule, Rule::Sum) && !aggregate.groups.is_empty() {
        return Ok(());
    }
    let aggregate_index = aggregate.aggregate_index;
    let aggregate_count = op.expressions.len();
    let mut rewrites = HashMap::new();
    for idx in 0..aggregate_count {
        let binding = ColumnBinding::new(aggregate_index, idx as u64);
        let expr = &mut op.expressions[idx];
        let finish = match rule {
            Rule::Average(selected) => {
                // The new projection's child is visited again. The replacement
                // SUM keeps the old binding, but is no longer an AVG.
                let ExpressionKind::Aggregate(avg) = &expr.kind else {
                    continue;
                };
                if &*avg.function.name != "avg" || !selected.contains(&binding) {
                    continue;
                }
                let sum = bind_aggregate_function(optimizer.context(), "sum", avg.children.clone())?;
                let count = bind_aggregate_function(optimizer.context(), "count", avg.children.clone())?;
                *expr = sum;
                op.expressions.push(count);
                Finish::Average(op.expressions.len() - 1)
            }
            Rule::Sum => {
                let Some(constant_index) = match_sum_of_addition(expr) else {
                    continue;
                };
                let ExpressionKind::Aggregate(sum) = &mut expr.kind else {
                    unreachable!()
                };
                let ExpressionKind::Function(add) = &mut sum.children[0].kind else {
                    unreachable!()
                };
                let constant = add.children.remove(constant_index);
                let input = add.children.remove(0);
                sum.children[0] = input.clone();
                let count = bind_aggregate_function(optimizer.context(), "count", vec![input])?;
                op.expressions.push(count);
                Finish::Shift(op.expressions.len() - 1, constant)
            }
            Rule::List => {
                let ExpressionKind::Aggregate(list) = &mut expr.kind else {
                    continue;
                };
                if &*list.function.name != "list" || list.function.ops.is_state_export() {
                    continue;
                }
                let ([arg], Some(orders)) = (list.children.as_slice(), &list.order_bys) else {
                    continue;
                };
                let [order] = orders.orders.as_slice() else {
                    continue;
                };
                if arg.is_volatile() || !arg.equals(&order.expression) {
                    continue;
                }
                let finish = Finish::Sort(order.order_type, order.null_order);
                list.order_bys = None;
                finish
            }
        };
        rewrites.insert(idx, finish);
    }
    if rewrites.is_empty() {
        return Ok(());
    }
    // Only original outputs are public. In particular, helper counts must
    // never displace GROUPING() results.
    let projection_index = optimizer.generate_table_index();
    let mut expressions =
        Vec::with_capacity(aggregate.groups.len() + aggregate_count + aggregate.grouping_functions.len());
    let mut expose = |binding: ColumnBinding, expr: Expression| {
        aggregate_map.insert(
            binding,
            ColumnBinding::new(projection_index, expressions.len() as u64),
        );
        expressions.push(expr);
    };
    for (idx, group) in aggregate.groups.iter().enumerate() {
        let binding = ColumnBinding::new(aggregate.group_index, idx as u64);
        expose(
            binding,
            Expression::column_ref(String::new(), group.return_type.clone(), binding, 0),
        );
    }
    let reference = |i: usize| {
        Expression::column_ref(
            String::new(),
            op.expressions[i].return_type.clone(),
            ColumnBinding::new(aggregate_index, i as u64),
            0,
        )
    };
    for idx in 0..aggregate_count {
        let value = reference(idx);
        let expr = match rewrites.remove(&idx) {
            Some(Finish::Average(count)) => {
                optimizer.bind_scalar_function("/", vec![value, reference(count)])?
            }
            Some(Finish::Shift(count, constant)) => {
                let count =
                    add_cast_to_type(optimizer.context(), reference(count), &value.return_type, false)?;
                let constant = add_cast_to_type(optimizer.context(), constant, &value.return_type, false)?;
                let multiply = optimizer.bind_scalar_function("*", vec![count, constant])?;
                optimizer.bind_scalar_function("+", vec![value, multiply])?
            }
            Some(Finish::Sort(direction, nulls)) => optimizer.bind_scalar_function(
                "list_sort",
                vec![
                    value,
                    Expression::constant(Value::varchar(direction.name())),
                    Expression::constant(Value::varchar(nulls.name())),
                ],
            )?,
            None => value,
        };
        expose(ColumnBinding::new(aggregate_index, idx as u64), expr);
    }
    for idx in 0..aggregate.grouping_functions.len() {
        let binding = ColumnBinding::new(aggregate.groupings_index, idx as u64);
        expose(
            binding,
            Expression::column_ref(String::new(), LogicalType::BIGINT, binding, 0),
        );
    }
    let input = std::mem::replace(op, LogicalOperator::new(LogicalKind::CrossProduct));
    let estimate = input.estimated_cardinality;
    *op = LogicalOperator::projection(projection_index, expressions, input);
    op.estimated_cardinality = estimate;
    Ok(())
}
