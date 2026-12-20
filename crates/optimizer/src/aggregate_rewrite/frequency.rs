//! Frequency aggregates share a GROUP BY on the original groups, value
//! and filter. The second stage ignores NULL buckets and false filters,
//! keeping groups even when none of their rows contribute to the result.

use super::{
    Bindings, BranchInput, Error, Expression, ExpressionKind, InputKind, LogicalAggregate, LogicalOperator,
    LogicalType, Optimizer, Result, Rewrite, Value, aggregate, bind_aggregate_function, column,
    distinct::{self, Branch},
    group_by, new_aggregate, rebound, slot,
};
use roastedduck_ast::ExpressionType;
use roastedduck_function::aggregate::FrequencyAggregate;
use roastedduck_planner::expression::BoundOrderModifier;
use roastedduck_planner::function_binder::add_cast_to_type;

pub(super) fn eligible(expr: &Expression) -> bool {
    matches!(&expr.kind, ExpressionKind::Aggregate(call)
        if call.function.frequency.is_some() && call.children.len() == 1 && !expr.return_type.is_aggregate_state())
}

fn compatible(left: &Expression, right: &Expression) -> bool {
    let left = aggregate(left);
    let right = aggregate(right);
    left.children[0].equals(&right.children[0])
        && left.children[0]
            .return_type
            .equals_including_collation(&right.children[0].return_type)
        && match (&left.filter, &right.filter) {
            (None, None) => true,
            (Some(l), Some(r)) => l.equals(r),
            _ => false,
        }
}

pub(super) fn rewrite(
    rewrite: &Rewrite<'_>,
    info: &LogicalAggregate,
    child: LogicalOperator,
    replacements: &mut Bindings,
) -> Result<LogicalOperator> {
    let optimizer = rewrite.optimizer;
    let mut sets: Vec<Vec<usize>> = Vec::new();
    let mut regular = Vec::new();
    for (index, expr) in rewrite.calls.iter().enumerate() {
        if !eligible(expr) {
            regular.push(index);
        } else if let Some(set) = sets
            .iter_mut()
            .find(|indices| compatible(expr, &rewrite.calls[indices[0]]))
        {
            set.push(index);
        } else {
            sets.push(vec![index]);
        }
    }
    let shared = sets.len() + usize::from(!regular.is_empty()) > 1;
    let mut input = BranchInput::new(optimizer, child, shared, InputKind::Aggregate)?;
    let mut branches = Vec::new();
    for indices in sets {
        let (source, mapping) = input.reader(optimizer)?;
        branches.push(frequency_branch(rewrite, source, &mapping, indices)?);
    }
    if !regular.is_empty() {
        let (source, mapping) = input.reader(optimizer)?;
        branches.push(rewrite.regular(source, &mapping, regular));
    }
    distinct::assemble(rewrite, info, input, branches, replacements)
}

/// The earliest ordering key per value breaks ties for ordered mode.
fn order_key(optimizer: &Optimizer, order: &BoundOrderModifier, mapping: &Bindings) -> Result<Expression> {
    let mut inputs = Vec::new();
    for term in &order.orders {
        inputs.push(rebound(&term.expression, mapping));
        inputs.push(Expression::constant(Value::varchar(crate::rule::order_modifier(
            term,
        ))));
    }
    optimizer.bind_scalar_function("create_sort_key", inputs)
}

fn frequency_branch(
    rewrite: &Rewrite<'_>,
    child: LogicalOperator,
    mapping: &Bindings,
    indices: Vec<usize>,
) -> Result<Branch> {
    let optimizer = rewrite.optimizer;
    let call = aggregate(&rewrite.calls[indices[0]]);
    let n = rewrite.groups.len();
    let mut keys: Vec<_> = rewrite
        .groups
        .iter()
        .map(|group| rebound(group, mapping))
        .collect();
    keys.push(rebound(&call.children[0], mapping));
    if let Some(filter) = &call.filter {
        keys.push(rebound(filter, mapping));
    }
    let lower = new_aggregate(optimizer, keys);
    let mut counts = Vec::new();
    if indices
        .iter()
        .any(|&i| !aggregate(&rewrite.calls[i]).is_distinct())
    {
        counts.push(bind_aggregate_function(
            optimizer.context(),
            "count_star",
            vec![],
        )?);
    }
    let mut orders = Vec::with_capacity(indices.len());
    for &index in &indices {
        let other = aggregate(&rewrite.calls[index]);
        let order = if let Some(order) = &other.order_bys
            && other.function.frequency == Some(FrequencyAggregate::Mode)
        {
            let key = order_key(optimizer, order, mapping)?;
            let earliest = bind_aggregate_function(optimizer.context(), "min", vec![key])?;
            let reference = column(slot(lower.aggregate_index, counts.len()), &earliest.return_type);
            counts.push(earliest);
            Some(reference)
        } else {
            None
        };
        orders.push(order);
    }

    let value = column(slot(lower.group_index, n), &call.children[0].return_type);
    let present = Expression::operator(
        ExpressionType::OperatorIsNotNull,
        LogicalType::BOOLEAN,
        vec![value.clone()],
    );
    let filter = if call.filter.is_some() {
        let keep = column(slot(lower.group_index, n + 1), &LogicalType::BOOLEAN);
        Expression::conjunction(ExpressionType::ConjunctionAnd, vec![keep, present])
    } else {
        present
    };
    let groups = rewrite
        .groups
        .iter()
        .enumerate()
        .map(|(i, group)| column(slot(lower.group_index, i), &group.return_type))
        .collect();
    let upper = new_aggregate(optimizer, groups);
    let mut outputs: Vec<_> = rewrite
        .groups
        .iter()
        .enumerate()
        .map(|(i, group)| column(slot(upper.group_index, i), &group.return_type))
        .collect();
    let mut stage = FinalStage {
        optimizer,
        table: upper.aggregate_index,
        filter,
        calls: Vec::new(),
    };
    for (&index, order) in indices.iter().zip(orders) {
        let original = &rewrite.calls[index];
        let call = aggregate(original);
        let frequency = if call.is_distinct() {
            Expression::constant(Value::bigint(1))
        } else {
            column(slot(lower.aggregate_index, 0), &LogicalType::BIGINT)
        };
        let mut result = match call.function.frequency {
            Some(FrequencyAggregate::Mode) => stage.mode(value.clone(), frequency, order)?,
            Some(FrequencyAggregate::Entropy) => stage.entropy(frequency)?,
            Some(FrequencyAggregate::Histogram) => stage.histogram(value.clone(), frequency)?,
            None => return Err(Error::internal("Missing frequency aggregate")),
        };
        if !result
            .return_type
            .equals_including_collation(&original.return_type)
        {
            return Err(Error::internal(format!(
                "Frequency rewrite for {} returned {} instead of {}",
                call.function.name, result.return_type, original.return_type
            )));
        }
        result.alias.clone_from(&original.alias);
        outputs.push(result);
    }
    let buckets = group_by(child, lower, counts);
    let mut grouped = group_by(buckets, upper, stage.calls);
    grouped.estimated_cardinality = rewrite.estimate;
    let table = optimizer.generate_table_index();
    let mut plan = LogicalOperator::projection(table, outputs, grouped);
    plan.estimated_cardinality = rewrite.estimate;
    Ok(Branch { table, plan, indices })
}

struct FinalStage<'a> {
    optimizer: &'a Optimizer,
    table: u64,
    filter: Expression,
    calls: Vec<Expression>,
}

impl FinalStage<'_> {
    fn add(&mut self, name: &str, inputs: Vec<Expression>) -> Result<Expression> {
        let mut expr = bind_aggregate_function(self.optimizer.context(), name, inputs)?;
        let ExpressionKind::Aggregate(call) = &mut expr.kind else {
            return Err(Error::internal("Expected a bound frequency aggregate"));
        };
        call.filter = Some(self.filter.clone());
        let reference = column(slot(self.table, self.calls.len()), &expr.return_type);
        self.calls.push(expr);
        Ok(reference)
    }

    fn mode(&mut self, value: Expression, freq: Expression, order: Option<Expression>) -> Result<Expression> {
        if let Some(order) = order {
            let key = self.optimizer.bind_scalar_function(
                "create_sort_key",
                vec![
                    freq,
                    Expression::constant(Value::varchar("DESC NULLS LAST")),
                    order,
                    Expression::constant(Value::varchar("ASC NULLS LAST")),
                ],
            )?;
            self.add("arg_min", vec![value, key])
        } else {
            self.add("arg_max", vec![value, freq])
        }
    }

    fn entropy(&mut self, freq: Expression) -> Result<Expression> {
        let total = self.add("sum", vec![freq.clone()])?;
        let log = self.optimizer.bind_scalar_function("log2", vec![freq.clone()])?;
        let product = self.optimizer.bind_scalar_function("*", vec![freq, log])?;
        let weighted = self.add("sum", vec![product])?;
        let log_total = self.optimizer.bind_scalar_function("log2", vec![total.clone()])?;
        let normalized = self.optimizer.bind_scalar_function("/", vec![weighted, total])?;
        let entropy = self
            .optimizer
            .bind_scalar_function("-", vec![log_total, normalized])?;
        Ok(Expression::operator(
            ExpressionType::OperatorCoalesce,
            LogicalType::DOUBLE,
            vec![entropy, Expression::constant(Value::double(0.0))],
        ))
    }

    fn histogram(&mut self, value: Expression, freq: Expression) -> Result<Expression> {
        let freq = add_cast_to_type(self.optimizer.context(), freq, &LogicalType::UBIGINT, false)?;
        let entry = self.optimizer.bind_scalar_function("row", vec![value, freq])?;
        let list = self.add("list", vec![entry])?;
        let sorted = self.optimizer.bind_scalar_function("list_sort", vec![list])?;
        self.optimizer
            .bind_scalar_function("map_from_entries", vec![sorted])
    }
}
