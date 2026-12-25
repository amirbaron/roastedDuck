//! DuckDB's partial aggregate pushdown. Group the larger input
//! by its join keys, send states through the join and combine them at the
//! original grouping granularity. Every matching dimension row contributes
//! one copy of the state, including when dimension keys repeat.

use super::{
    Bindings, ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
    Optimizer, Result, bind_aggregate_function, can_rebind, column, finish_combined, group_by, new_aggregate,
    rebind, slot,
};
use crate::expression_util::{can_throw, column_bindings};
use crate::relation_statistics::{DomainSource, RelationStatsExtractor, table_column_statistics};
use crate::statistics_propagator::StatisticsPropagator;
use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_common::STANDARD_VECTOR_SIZE;
use roastedduck_planner::expression_binder::export_bound_aggregate;
use roastedduck_storage::statistics::BaseStatistics;
use roastedduck_types::{LogicalType, PhysicalType};

pub(crate) fn optimize(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    visit(optimizer, plan, &mut Bindings::new())
}

fn visit(optimizer: &Optimizer, op: &mut LogicalOperator, replacements: &mut Bindings) -> Result<()> {
    for child in &mut op.children {
        roastedduck_common::stack::grow(|| visit(optimizer, child, replacements))?;
    }
    if !replacements.is_empty() {
        op.for_each_expression_mut(|expr| rebind(expr, replacements));
    }
    if !matches!(op.kind, LogicalKind::Aggregate(_)) {
        return Ok(());
    }
    if let Some(plan) = OuterCount::plan(optimizer, op) {
        return plan.apply(optimizer, op, replacements);
    }
    let Some(plan) = Pushdown::plan(op) else {
        return Ok(());
    };
    if !plan.safe(optimizer, op)? || !can_rebind(&plan.exports, optimizer, &op.expressions)? {
        return Ok(());
    }
    plan.apply(optimizer, op, replacements)
}

/// Locate the scan without using ranges inferred from filters or joins.
fn base_stats(optimizer: &Optimizer, op: &LogicalOperator, binding: ColumnBinding) -> Option<BaseStatistics> {
    let idx = binding.column_index as usize;
    match &op.kind {
        LogicalKind::Projection { table_index } if *table_index == binding.table_index => {
            let source = op.expressions.get(idx)?.as_column_ref()?.binding;
            base_stats(optimizer, op.children.first()?, source)
        }
        LogicalKind::Get(get) if get.table_index == binding.table_index => {
            let mut stats = table_column_statistics(optimizer.context(), get, get.column_ids.get(idx)?)?;
            // Null-extension below this join remains possible.
            stats.set_validity(true, stats.can_have_no_null());
            Some(stats)
        }
        _ => op
            .children
            .iter()
            .find_map(|child| base_stats(optimizer, child, binding)),
    }
}

fn contains(op: &LogicalOperator, kind: LogicalOperatorType) -> bool {
    op.operator_type() == kind || op.children.iter().any(|child| contains(child, kind))
}

fn worth_grouping(join: &LogicalOperator, side: usize) -> bool {
    let (Some(fact), Some(joined)) = (
        join.children[side].estimated_cardinality,
        join.estimated_cardinality,
    ) else {
        return true;
    };
    if joined > fact {
        return true;
    }
    // DuckDB's minimum 70% retention and 4:1 fact-to-dimension ratio.
    u128::from(joined) * 10 >= u128::from(fact) * 7
        && join.children[1 - side]
            .estimated_cardinality
            .is_none_or(|dim| dim <= fact / 4)
}

fn inline(expr: &mut Expression, projection: &LogicalOperator) {
    let LogicalKind::Projection { table_index } = projection.kind else {
        return;
    };
    if let Some(c) = expr.as_column_ref()
        && c.binding.table_index == table_index
    {
        *expr = projection.expressions[c.binding.column_index as usize].clone();
        return;
    }
    expr.for_each_child_mut(|child| inline(child, projection));
}

/// The estimated number of distinct join keys from |L| * |R| / |join|.
/// Avoid building two state tables for little reduction on either side.
fn collapse(join: &LogicalOperator) -> Option<u64> {
    let left = join.children[0].estimated_cardinality?.max(1);
    let right = join.children[1].estimated_cardinality?.max(1);
    let rows = join.estimated_cardinality?.max(1);
    let product = u128::from(left) * u128::from(right);
    let ndv = (product / u128::from(rows)).clamp(1, u128::from(left.min(right))) as u64;
    let factor = if ndv <= 2 * STANDARD_VECTOR_SIZE as u64 {
        2
    } else {
        8
    };
    // Compare against the unrounded estimate. Divide before multiplying
    // back so large row counts cannot overflow the intermediate product.
    (left.min(right) >= factor && left.max(right) <= rows / factor).then_some(ndv)
}

enum Strategy {
    Single(usize),
    Both(u64),
}

struct Pushdown {
    depth: usize,
    strategy: Strategy,
    owners: Vec<usize>,
    lower: [Vec<Expression>; 2],
    upper: Vec<Expression>,
    exports: Vec<Expression>,
}

impl Pushdown {
    fn plan(op: &LogicalOperator) -> Option<Self> {
        let LogicalKind::Aggregate(info) = &op.kind else {
            return None;
        };
        if info.groups.is_empty()
            || !info.grouping_functions.is_empty()
            || info.grouping_sets.len() > 1
            || info.grouping_sets.iter().any(|s| s.len() != info.groups.len())
            || op.expressions.is_empty()
        {
            return None;
        }
        let mut input = op.children.first()?;
        let mut projections = Vec::new();
        while matches!(input.kind, LogicalKind::Projection { .. }) {
            if input.expressions.iter().any(Expression::is_volatile) {
                return None;
            }
            projections.push(input);
            input = input.children.first()?;
        }
        let LogicalKind::ComparisonJoin(join) = &input.kind else {
            return None;
        };
        if join.operator_type != LogicalOperatorType::LogicalComparisonJoin
            || !matches!(join.join_type, JoinType::Inner | JoinType::Left | JoinType::Right)
            || !join.left_projection_map.is_empty()
            || !join.right_projection_map.is_empty()
            || join.predicate.is_some()
            || join.conditions.is_empty()
            || contains(input, LogicalOperatorType::LogicalDelimGet)
        {
            return None;
        }
        let [left, right] = input.children.as_slice() else {
            return None;
        };
        let bindings = [left.column_bindings(), right.column_bindings()];
        let side_of = |expr: &Expression| {
            let used = column_bindings(expr);
            if used.is_empty() {
                return None;
            }
            bindings
                .iter()
                .position(|side| used.iter().all(|b| side.contains(b)))
        };
        // Inline on copies. An ineligible query keeps the original projection
        // and evaluation order even if a later type or safety check fails.
        let mut upper = info.groups.clone();
        let mut exports = op.expressions.clone();
        for projection in &projections {
            for expr in upper.iter_mut().chain(&mut exports) {
                inline(expr, projection);
            }
        }
        let mut owners = Vec::with_capacity(exports.len());
        let mut repeatable = join.join_type == JoinType::Inner;
        for expr in &exports {
            let ExpressionKind::Aggregate(call) = &expr.kind else {
                return None;
            };
            if call.is_distinct()
                || call.filter.is_some()
                || call.order_bys.is_some()
                || expr.is_volatile()
                || call.function.ops.is_state_export()
                || &*call.function.name == "decimal_average"
                || call.children.len() > 1
            {
                return None;
            }
            if let [arg] = call.children.as_slice() {
                if arg.return_type.is_aggregate_state() {
                    return None;
                }
                if matches!(&*call.function.name, "sum" | "avg")
                    && arg.return_type.physical_type() == PhysicalType::Int128
                {
                    repeatable = false;
                }
                owners.push(Some(side_of(arg)?));
            } else {
                owners.push(None);
            }
        }
        let mut lower: [Vec<Expression>; 2] = [Vec::new(), Vec::new()];
        let mut direct = [true; 2];
        for condition in &join.conditions {
            if condition.comparison != ExpressionType::CompareEqual
                || side_of(&condition.left)? != 0
                || side_of(&condition.right)? != 1
            {
                return None;
            }
            for (side, key) in [&condition.left, &condition.right].into_iter().enumerate() {
                direct[side] &= key.as_column_ref().is_some();
                if !lower[side].iter().any(|e| e.equals(key)) {
                    lower[side].push(key.clone());
                }
            }
        }
        let key_counts = lower.each_ref().map(Vec::len);
        let mut grouped = [false; 2];
        for group in &upper {
            group.as_column_ref()?;
            let side = side_of(group)?;
            grouped[side] = true;
            if !lower[side].iter().any(|e| e.equals(group)) {
                lower[side].push(group.clone());
            }
        }
        let strategy = if repeatable
            && direct == [true, true]
            && let Some(ndv) = collapse(input)
        {
            Strategy::Both(ndv)
        } else {
            let side = owners.iter().flatten().copied().next()?;
            if !direct[side]
                || !grouped[1 - side]
                || lower[side].len() >= upper.len()
                || lower[side].len() > key_counts[side] + 1
                || owners.iter().flatten().any(|&s| s != side)
                || (join.join_type == JoinType::Left && side != 0)
                || (join.join_type == JoinType::Right && side != 1)
                || contains(
                    &input.children[side],
                    LogicalOperatorType::LogicalAggregateAndGroupBy,
                )
                || !worth_grouping(input, side)
            {
                return None;
            }
            Strategy::Single(side)
        };
        // COUNT(*) has no argument. Either input can supply the state.
        let default = match strategy {
            Strategy::Single(s) => s,
            Strategy::Both(_) => 0,
        };
        let owners = owners.into_iter().map(|side| side.unwrap_or(default)).collect();
        for expr in &mut exports {
            let ExpressionKind::Aggregate(call) = &mut expr.kind else {
                unreachable!()
            };
            call.function = export_bound_aggregate(call).ok()?;
            expr.return_type = call.function.return_type.clone();
            if !expr.return_type.is_aggregate_state() {
                return None;
            }
        }
        Some(Self {
            depth: projections.len(),
            strategy,
            owners,
            lower,
            upper,
            exports,
        })
    }

    fn safe(&self, optimizer: &Optimizer, op: &LogicalOperator) -> Result<bool> {
        let mut join = &op.children[0];
        for _ in 0..self.depth {
            join = &join.children[0];
        }
        if join.join_type() != Some(JoinType::Inner) {
            return Ok(true);
        }
        // An inner join could suppress a conversion or arithmetic error on
        // an unmatched row. Only the unfiltered base bounds can rule it out.
        for call in &self.exports {
            for arg in &super::aggregate(call).children {
                if can_throw(arg) {
                    let stats = column_bindings(arg)
                        .into_iter()
                        .filter_map(|b| Some((b, base_stats(optimizer, join, b)?)))
                        .collect();
                    if StatisticsPropagator::argument_can_throw(optimizer, arg.clone(), stats)? {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn apply(
        self,
        optimizer: &Optimizer,
        op: &mut LogicalOperator,
        replacements: &mut Bindings,
    ) -> Result<()> {
        let mut lower = self.lower.map(|groups| new_aggregate(optimizer, groups));
        let mut states: [Vec<Expression>; 2] = [Vec::new(), Vec::new()];
        let mut map = Bindings::new();
        let both = matches!(self.strategy, Strategy::Both(_));
        for (side, info) in lower.iter().enumerate() {
            if matches!(self.strategy,Strategy::Single(i) if i!=side) {
                continue;
            }
            for (i, group) in info.groups.iter().enumerate() {
                let Some(key) = group.as_column_ref() else {
                    return Ok(());
                };
                map.insert(key.binding, slot(info.group_index, i));
            }
            if both {
                states[side].push(bind_aggregate_function(
                    optimizer.context(),
                    "count_star",
                    vec![],
                )?);
            }
        }
        let mut upper = self.upper;
        for group in &mut upper {
            rebind(group, &map);
        }
        let mut calls = Vec::new();
        for (side, state) in self.owners.into_iter().zip(self.exports) {
            let binding = slot(lower[side].aggregate_index, states[side].len());
            let mut args = vec![column(binding, &state.return_type)];
            if both {
                // Each partial represents a group of rows. It is repeated
                // once for every matching row on the opposite side.
                args.push(column(
                    slot(lower[1 - side].aggregate_index, 0),
                    &LogicalType::BIGINT,
                ));
            }
            let combine = bind_aggregate_function(optimizer.context(), "combine_aggr", args)?;
            if combine.return_type != state.return_type {
                return Ok(());
            }
            calls.push(combine);
            states[side].push(state);
        }
        let mut join = op.children.remove(0);
        for _ in 0..self.depth {
            join = join.children.remove(0);
        }
        join.for_each_expression_mut(|expr| rebind(expr, &map));
        let estimate = match self.strategy {
            Strategy::Single(_) => op.estimated_cardinality,
            Strategy::Both(keys) => {
                join.estimated_cardinality = Some(keys);
                Some(keys)
            }
        };
        for (side, aggregates) in states.into_iter().enumerate() {
            if aggregates.is_empty() {
                continue;
            }
            let source = join.children.remove(side);
            let mut grouped = group_by(source, std::mem::take(&mut lower[side]), aggregates);
            grouped.estimated_cardinality = estimate;
            join.children.insert(side, grouped);
        }
        finish_combined(optimizer, op, join, upper, calls, replacements)
    }
}

/// A single count grouped by the preserved key of an outer join. For an
/// unmatched owner COUNT(*) includes the null-extended row, COUNT(x) does
/// not. Repeated owners each contribute their own copy of the count.
struct OuterCount {
    side: usize,
    key: Expression,
    keys: u64,
    star: bool,
}

impl OuterCount {
    fn plan(optimizer: &Optimizer, op: &LogicalOperator) -> Option<Self> {
        let LogicalKind::Aggregate(info) = &op.kind else {
            return None;
        };
        let ([group], [expr], [input]) = (
            info.groups.as_slice(),
            op.expressions.as_slice(),
            op.children.as_slice(),
        ) else {
            return None;
        };
        let LogicalKind::ComparisonJoin(join) = &input.kind else {
            return None;
        };
        let [cond] = join.conditions.as_slice() else {
            return None;
        };
        let ExpressionKind::Aggregate(count) = &expr.kind else {
            return None;
        };
        if !super::reuse::complete(info)
            || super::reuse::comparison_join(input).is_none()
            || cond.comparison != ExpressionType::CompareEqual
            || count.is_distinct()
            || count.order_bys.is_some()
            || count.filter.is_some()
            || count.function.ops.is_state_export()
            || expr.is_volatile()
            || contains(input, LogicalOperatorType::LogicalDelimGet)
        {
            return None;
        }
        let (side, key, owner) = match join.join_type {
            JoinType::Left => (1, &cond.right, &cond.left),
            JoinType::Right => (0, &cond.left, &cond.right),
            _ => return None,
        };
        let binding = key.as_column_ref()?.binding;
        if owner.as_column_ref()?.binding != group.as_column_ref()?.binding {
            return None;
        }
        let source = &input.children[side];
        let star = match (&*count.function.name, count.children.as_slice()) {
            ("count_star", []) => true,
            ("count", [arg]) if source.column_bindings().contains(&arg.as_column_ref()?.binding) => false,
            _ => return None,
        };
        // Use measured distinct counts only. A min/max span cannot
        // establish the collapse ratio for sparse or computed keys.
        let mut extractor = RelationStatsExtractor::new(optimizer.context());
        let stats = extractor.extract(source)?;
        let domain = stats.column(binding)?.total;
        if domain.source != DomainSource::Observed {
            return None;
        }
        let rows = stats.cardinality;
        let keys = domain.count.min(rows);
        input.children[1 - side].estimated_cardinality?;
        if keys == 0
            || keys > rows / 4
            || u128::from(input.estimated_cardinality?) * 10 < u128::from(rows) * 7
        {
            return None;
        }
        Some(Self {
            side,
            key: key.clone(),
            keys,
            star,
        })
    }

    fn apply(
        self,
        optimizer: &Optimizer,
        op: &mut LogicalOperator,
        replacements: &mut Bindings,
    ) -> Result<()> {
        let LogicalKind::Aggregate(info) = &op.kind else {
            unreachable!()
        };
        let lower = new_aggregate(optimizer, vec![self.key.clone()]);
        let count = column(slot(lower.aggregate_index, 0), &LogicalType::BIGINT);
        let value = Expression::operator(
            ExpressionType::OperatorCoalesce,
            LogicalType::BIGINT,
            vec![
                count,
                Expression::constant(super::Value::bigint(i64::from(self.star))),
            ],
        );
        let sum = bind_aggregate_function(optimizer.context(), "sum", vec![value])?;
        let mut upper = new_aggregate(optimizer, info.groups.clone());
        upper.grouping_sets.clone_from(&info.grouping_sets);
        let total = column(slot(upper.aggregate_index, 0), &sum.return_type);
        let mut result = roastedduck_planner::function_binder::add_cast_to_type(
            optimizer.context(),
            total,
            &LogicalType::BIGINT,
            false,
        )?;
        result.alias.clone_from(&op.expressions[0].alias);
        let group = column(slot(upper.group_index, 0), &info.groups[0].return_type);
        let table = optimizer.generate_table_index();
        replacements.insert(slot(info.group_index, 0), slot(table, 0));
        replacements.insert(slot(info.aggregate_index, 0), slot(table, 1));

        let mut input = op.children.remove(0);
        let LogicalKind::ComparisonJoin(join) = &mut input.kind else {
            unreachable!()
        };
        let cond = &mut join.conditions[0];
        let key = if self.side == 0 {
            &mut cond.left
        } else {
            &mut cond.right
        };
        *key = column(slot(lower.group_index, 0), &self.key.return_type);
        input.estimated_cardinality = input.children[1 - self.side].estimated_cardinality;
        let source = input.children.remove(self.side);
        let mut grouped = group_by(source, lower, std::mem::take(&mut op.expressions));
        grouped.estimated_cardinality = Some(self.keys);
        input.children.insert(self.side, grouped);
        let mut combined = group_by(input, upper, vec![sum]);
        combined.estimated_cardinality = op.estimated_cardinality;
        let mut projection = LogicalOperator::projection(table, vec![group, result], combined);
        projection.estimated_cardinality = op.estimated_cardinality;
        projection.resolve_operator_types()?;
        *op = projection;
        Ok(())
    }
}
