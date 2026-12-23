//! Turning windows of whole-partition aggregates into a join with a grouped aggregate
//! (DuckDB's `WindowSelfJoinOptimizer`): `count(*) OVER (PARTITION BY k)` is the same for
//! every row of a partition, so the window becomes an inner join (on `k IS NOT DISTINCT
//! FROM k`) of its input with the aggregate of a copy of the input grouped by `k`.

use roastedduck_ast::{ExpressionType, JoinType, WindowBoundary, WindowExcludeMode};
use roastedduck_common::Result;
use roastedduck_function::aggregate::{AggregateFunction, OrderDependence};
use roastedduck_planner::expression::{
    AggregateType, BoundAggregateExpression, BoundOrderByNode, BoundOrderModifier, BoundWindowExpression,
};
use roastedduck_planner::expression_binder::is_functionally_dependent;
use roastedduck_planner::operator::{JoinCondition, LogicalAggregate, LogicalComparisonJoin};
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
};

use crate::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};
use crate::logical_operator_deep_copy::deep_copy;
use crate::optimizer::Optimizer;

/// Rewrites the windows of `plan` that only compute whole-partition aggregates (DuckDB's
/// `WindowSelfJoinOptimizer::Optimize`).
pub fn optimize_window_self_joins(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    let mut replacer = ColumnBindingReplacer::default();
    optimize_internal(optimizer, plan, &mut replacer)?;
    if !replacer.replacement_bindings.is_empty() {
        replacer.visit_operator(plan);
    }
    Ok(())
}

/// Whether the window's ORDER BY cannot change the aggregate: rows that tie on the argument
/// ordering have equal arguments (2.0.1's `FrameOrderIsRedundant`).
fn frame_order_is_redundant(window: &BoundWindowExpression) -> bool {
    !window.arg_orders.is_empty()
        && window.children.iter().all(|argument| {
            is_functionally_dependent(argument, window.arg_orders.iter().map(|order| &order.expression))
        })
}

/// The orderings the aggregate must see its rows in: the argument ordering, with ties broken
/// by the window's.
fn aggregate_orders(window: &BoundWindowExpression) -> Vec<BoundOrderByNode> {
    let mut orders = window.arg_orders.clone();
    if !frame_order_is_redundant(window) {
        orders.extend_from_slice(&window.orders);
    }
    orders
}

/// An ordered DISTINCT aggregate may only be ordered by what its arguments determine
/// (2.0.1's `IsOrderableDistinctAggregate`).
fn is_orderable_distinct_aggregate(window: &BoundWindowExpression, function: &AggregateFunction) -> bool {
    function.order_dependence == OrderDependence::NotOrderDependent
        || !window.distinct
        || aggregate_orders(window)
            .iter()
            .all(|order| is_functionally_dependent(&order.expression, &window.children))
}

/// Whether the window function is an aggregate over its whole partition (DuckDB's
/// `CanOptimize(BoundWindowExpression, BoundWindowExpression)`). Without an ORDER BY all
/// rows of a partition are peers of the current one.
fn can_optimize_window(window: &BoundWindowExpression, first: &BoundWindowExpression) -> bool {
    let all_peers = window.orders.is_empty();
    window
        .aggregate
        .as_ref()
        .is_some_and(|function| is_orderable_distinct_aggregate(window, function))
        && !window.partitions.is_empty()
        && window.exclude_clause == WindowExcludeMode::NoOther
        && window.partitions_are_equivalent(first)
        && match window.start {
            WindowBoundary::UnboundedPreceding => true,
            WindowBoundary::CurrentRowRange | WindowBoundary::CurrentRowGroups => all_peers,
            _ => false,
        }
        && match window.end {
            WindowBoundary::UnboundedFollowing => true,
            WindowBoundary::CurrentRowRange | WindowBoundary::CurrentRowGroups => all_peers,
            _ => false,
        }
}

/// Whether the window's input can be copied and evaluated twice (DuckDB's
/// `CanOptimize(LogicalOperator)`): a chain of scans, projections, aggregates and filters.
fn can_optimize_input(op: &LogicalOperator) -> bool {
    match op.operator_type() {
        LogicalOperatorType::LogicalGet
        | LogicalOperatorType::LogicalExpressionGet
        | LogicalOperatorType::LogicalProjection
        | LogicalOperatorType::LogicalAggregateAndGroupBy
        | LogicalOperatorType::LogicalDummyScan
        | LogicalOperatorType::LogicalFilter => op.children.first().is_none_or(can_optimize_input),
        _ => false,
    }
}

/// The window function as a plain aggregate (DuckDB's `TranslateAggregate`).
fn translate_aggregate(
    window: &BoundWindowExpression,
    return_type: &roastedduck_types::LogicalType,
) -> Option<Expression> {
    let function = window.aggregate.clone()?;
    // An ORDER BY changes nothing for an aggregate that does not depend on the order.
    let orders = if function.order_dependence == OrderDependence::NotOrderDependent {
        Vec::new()
    } else {
        aggregate_orders(window)
    };
    let order_bys = (!orders.is_empty()).then_some(BoundOrderModifier { orders });
    Some(Expression::new(
        ExpressionType::BoundAggregate,
        return_type.clone(),
        ExpressionKind::Aggregate(Box::new(BoundAggregateExpression {
            function,
            children: window.children.clone(),
            bind_info: window.bind_info.clone(),
            aggr_type: if window.distinct {
                AggregateType::Distinct
            } else {
                AggregateType::NonDistinct
            },
            filter: window.filter_expr.clone(),
            order_bys,
            dropped_arguments: Vec::new(),
        })),
    ))
}

/// The window calls of a window operator, if all are whole-partition aggregates.
fn optimizable_windows(op: &LogicalOperator) -> Option<Vec<&BoundWindowExpression>> {
    let windows: Vec<&BoundWindowExpression> = op
        .expressions
        .iter()
        .map(|expression| match &expression.kind {
            ExpressionKind::Window(window)
                if expression.expression_type == ExpressionType::WindowAggregate =>
            {
                Some(&**window)
            }
            _ => None,
        })
        .collect::<Option<_>>()?;
    let first = *windows.first()?;
    windows
        .iter()
        .all(|window| can_optimize_window(window, first))
        .then_some(windows)
}

/// DuckDB's `OptimizeInternal`.
fn optimize_internal(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    replacer: &mut ColumnBindingReplacer,
) -> Result<()> {
    let LogicalKind::Window { window_index } = op.kind else {
        for child in &mut op.children {
            optimize_internal(optimizer, child, replacer)?;
        }
        return Ok(());
    };
    let Some(child) = op.children.first_mut() else {
        return Ok(());
    };
    optimize_internal(optimizer, child, replacer)?;
    // 2.0.1's `VolatileExpressionCounter::HasVolatiles`: no self-join over volatile
    // expressions in the window or below it, whose two evaluations would differ.
    if has_volatiles(op) {
        return Ok(());
    }
    let Some(child) = op.children.first_mut() else {
        return Ok(());
    };
    if !can_optimize_input(child) {
        return Ok(());
    }
    let Some(windows) = optimizable_windows(op) else {
        return Ok(());
    };
    let partitions = windows[0].partitions.clone();
    let aggregates: Option<Vec<Expression>> = windows
        .iter()
        .zip(&op.expressions)
        .map(|(window, expression)| translate_aggregate(window, &expression.return_type))
        .collect();
    let Some(aggregates) = aggregates else {
        return Ok(());
    };
    let window_count = op.expressions.len();

    // The aggregate reads a copy of the input, whose bindings differ only in table index.
    let Some(copy) = deep_copy(optimizer, &op.children[0]) else {
        return Ok(());
    };
    let original = op.children.swap_remove(0);
    let local_replacer = ColumnBindingReplacer {
        replacement_bindings: original
            .column_bindings()
            .into_iter()
            .zip(copy.column_bindings())
            .map(|(old, new)| ReplacementBinding::new(old, new))
            .collect(),
    };
    let aggregate_index = optimizer.generate_table_index();
    let group_index = optimizer.generate_table_index();
    let mut aggregate = LogicalOperator::new(LogicalKind::Aggregate(Box::new(LogicalAggregate {
        group_index,
        aggregate_index,
        groupings_index: u64::MAX,
        groups: partitions.clone(),
        grouping_sets: Vec::new(),
        grouping_functions: Vec::new(),
        group_stats: Vec::new(),
        distinct_validity: roastedduck_planner::TupleDataValidityType::default(),
    })))
    .with_expressions(aggregates)
    .with_children(vec![copy]);
    // The groups and aggregates read the copy (not its children).
    aggregate.for_each_expression_mut(|expression| local_replacer.visit_expression(expression));
    aggregate.resolve_operator_types()?;

    let mut join = LogicalComparisonJoin::new(JoinType::Inner, LogicalOperatorType::LogicalComparisonJoin);
    for (index, partition) in partitions.iter().enumerate() {
        join.conditions.push(JoinCondition {
            left: partition.clone(),
            right: Expression::column_ref(
                String::new(),
                partition.return_type.clone(),
                ColumnBinding::new(group_index, index as u64),
                0,
            ),
            comparison: ExpressionType::CompareNotDistinctFrom,
        });
    }
    let mut join = LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join)))
        .with_children(vec![original, aggregate]);
    join.resolve_operator_types()?;
    *op = join;
    // The window's columns are now the aggregate's.
    for column in 0..window_count as u64 {
        replacer.replacement_bindings.push(ReplacementBinding::new(
            ColumnBinding::new(window_index, column),
            ColumnBinding::new(aggregate_index, column),
        ));
    }
    Ok(())
}

/// Whether an expression of `op` or of an operator below it is volatile (2.0.1's
/// `VolatileExpressionCounter`).
fn has_volatiles(op: &LogicalOperator) -> bool {
    let mut volatile = false;
    op.for_each_expression(|expression| volatile |= expression.is_volatile());
    volatile || op.children.iter().any(has_volatiles)
}
