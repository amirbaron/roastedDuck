//! Shared plan construction for multi-stage aggregates. DISTINCT and
//! grouping sets precede CTE inlining. Join rewrites have separate passes.
mod distinct;
mod frequency;
mod grouping_sets;
pub(crate) mod partial;
pub(crate) mod reuse;
pub(crate) mod self_join;

use std::collections::HashMap;

use roastedduck_ast::CteMaterialize;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_planner::expression::BoundAggregateExpression;
use roastedduck_planner::operator::LogicalAggregate;
use roastedduck_planner::{
    ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator, LogicalOperatorType,
};
use roastedduck_types::{LogicalType, Value};

use crate::optimizer::{Optimizer, bind_aggregate_function};

type Bindings = HashMap<ColumnBinding, ColumnBinding>;

fn slot(table: u64, index: usize) -> ColumnBinding {
    ColumnBinding::new(table, index as u64)
}

fn column(binding: ColumnBinding, ty: &LogicalType) -> Expression {
    Expression::column_ref(ByteString::new(), ty.clone(), binding, 0)
}

fn rebind(expr: &mut Expression, replacements: &Bindings) {
    if replacements.is_empty() {
        return;
    }
    if let ExpressionKind::ColumnRef(reference) = &mut expr.kind
        && let Some(binding) = replacements.get(&reference.binding)
    {
        reference.binding = *binding;
    }
    expr.for_each_child_mut(|child| rebind(child, replacements));
}

fn rebound(expr: &Expression, replacements: &Bindings) -> Expression {
    let mut result = expr.clone();
    rebind(&mut result, replacements);
    result
}

fn identity(child: &LogicalOperator, table: u64) -> (Vec<Expression>, Bindings) {
    let mut expressions = Vec::with_capacity(child.types.len());
    let mut replacements = Bindings::new();
    for (i, (binding, ty)) in child.column_bindings().into_iter().zip(&child.types).enumerate() {
        expressions.push(column(binding, ty));
        replacements.insert(binding, slot(table, i));
    }
    (expressions, replacements)
}

/// Materialize a volatile argument once before duplicating it into a
/// comparison key and a representative value or several CTE readers.
fn stage_volatile(
    optimizer: &Optimizer,
    aggregate: &mut LogicalAggregate,
    calls: &mut [Expression],
    child: LogicalOperator,
) -> LogicalOperator {
    if !aggregate
        .groups
        .iter()
        .chain(calls.iter())
        .any(Expression::is_volatile)
    {
        return child;
    }
    let index = optimizer.generate_table_index();
    let (mut expressions, replacements) = identity(&child, index);
    let mut stage = |expr: &mut Expression| {
        if expr.is_volatile() {
            let reference = column(slot(index, expressions.len()), &expr.return_type);
            expressions.push(std::mem::replace(expr, reference));
        } else {
            rebind(expr, &replacements);
        }
    };
    for group in &mut aggregate.groups {
        stage(group);
    }
    for expr in calls {
        let ExpressionKind::Aggregate(call) = &mut expr.kind else {
            unreachable!()
        };
        for arg in &mut call.children {
            stage(arg);
        }
        if let Some(orders) = &mut call.order_bys {
            for order in &mut orders.orders {
                stage(&mut order.expression);
            }
        }
        if let Some(filter) = &mut call.filter {
            stage(filter);
        }
    }
    LogicalOperator::projection(index, expressions, child)
}

fn aggregate(expr: &Expression) -> &BoundAggregateExpression {
    let ExpressionKind::Aggregate(call) = &expr.kind else {
        unreachable!()
    };
    call
}

/// A specialized implementation can lose its logical result type or
/// change layout after rebinding by name. For example, `sum_no_overflow`
/// takes an integer even for a DECIMAL sum. Retain the original aggregate
/// when finalize would lose its scale.
fn can_rebind(exports: &[Expression], optimizer: &Optimizer, originals: &[Expression]) -> Result<bool> {
    for (export, original) in exports.iter().zip(originals) {
        let ty = &export.return_type;
        let state = Expression::reference("state", ty.clone(), 0);
        let combined = bind_aggregate_function(optimizer.context(), "combine_aggr", vec![state.clone()])?;
        let call = aggregate(&combined);
        let layout = roastedduck_function::aggregate::export::exportable_layout(
            &call.function,
            call.bind_info.as_ref(),
        )?;
        if &combined.return_type != ty
            || layout.ty != ty.without_alias()
            || optimizer
                .bind_scalar_function("finalize", vec![state])?
                .return_type
                != original.return_type
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn new_aggregate(optimizer: &Optimizer, groups: Vec<Expression>) -> LogicalAggregate {
    LogicalAggregate {
        group_index: optimizer.generate_table_index(),
        aggregate_index: optimizer.generate_table_index(),
        groupings_index: optimizer.generate_table_index(),
        groups,
        ..Default::default()
    }
}

fn group_by(input: LogicalOperator, info: LogicalAggregate, expressions: Vec<Expression>) -> LogicalOperator {
    LogicalOperator::new(LogicalKind::Aggregate(Box::new(info)))
        .with_expressions(expressions)
        .with_children(vec![input])
}

/// Reassemble the original visible columns after combining exported
/// aggregate states. Both join rewrites use the same state lifecycle.
fn finish_combined(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    input: LogicalOperator,
    groups: Vec<Expression>,
    calls: Vec<Expression>,
    replacements: &mut Bindings,
) -> Result<()> {
    let LogicalKind::Aggregate(info) = &op.kind else {
        unreachable!()
    };
    let mut upper = new_aggregate(optimizer, groups);
    upper.grouping_sets.clone_from(&info.grouping_sets);
    let table = optimizer.generate_table_index();
    let mut outputs = Vec::with_capacity(info.groups.len() + calls.len());
    for (i, group) in info.groups.iter().enumerate() {
        outputs.push(Expression::column_ref(
            group.alias.clone(),
            group.return_type.clone(),
            slot(upper.group_index, i),
            0,
        ));
        replacements.insert(slot(info.group_index, i), slot(table, i));
    }
    for (i, call) in calls.iter().enumerate() {
        let state = column(slot(upper.aggregate_index, i), &call.return_type);
        let mut finalized = optimizer.bind_scalar_function("finalize", vec![state])?;
        finalized.alias.clone_from(&op.expressions[i].alias);
        replacements.insert(slot(info.aggregate_index, i), slot(table, outputs.len()));
        outputs.push(finalized);
    }
    let mut grouped = group_by(input, upper, calls);
    grouped.estimated_cardinality = op.estimated_cardinality;
    let mut result = LogicalOperator::projection(table, outputs, grouped);
    result.estimated_cardinality = op.estimated_cardinality;
    result.resolve_operator_types()?;
    *op = result;
    Ok(())
}

struct Rewrite<'a> {
    optimizer: &'a Optimizer,
    groups: &'a [Expression],
    calls: &'a [Expression],
    estimate: Option<u64>,
}

/// A single branch consumes its input directly. Multiple branches share a
/// definition but each CTE scan must have its own table and column bindings.
#[derive(Default)]
struct BranchInput {
    definition: Option<LogicalOperator>,
    shared: Option<SharedInput>,
}

enum InputKind {
    Aggregate,
    GroupingSets,
    Cascade,
}

struct SharedInput {
    index: u64,
    bindings: Vec<ColumnBinding>,
    types: Vec<LogicalType>,
    kind: InputKind,
}

impl BranchInput {
    fn new(optimizer: &Optimizer, mut child: LogicalOperator, shared: bool, kind: InputKind) -> Result<Self> {
        if !shared {
            return Ok(Self {
                definition: Some(child),
                shared: None,
            });
        }
        child.resolve_operator_types()?;
        let shared = SharedInput {
            index: optimizer.generate_table_index(),
            bindings: child.column_bindings(),
            types: child.types.clone(),
            kind,
        };
        let projection = optimizer.generate_table_index();
        let (exprs, _) = identity(&child, projection);
        Ok(Self {
            definition: Some(LogicalOperator::projection(projection, exprs, child)),
            shared: Some(shared),
        })
    }

    fn reader(&mut self, optimizer: &Optimizer) -> Result<(LogicalOperator, Bindings)> {
        let Some(shared) = &self.shared else {
            return Ok((
                self.definition
                    .take()
                    .ok_or_else(|| Error::internal("Missing aggregate input"))?,
                Bindings::new(),
            ));
        };
        let table_index = optimizer.generate_table_index();
        let mapping = shared
            .bindings
            .iter()
            .enumerate()
            .map(|(i, &b)| (b, slot(table_index, i)))
            .collect();
        let prefix = match shared.kind {
            InputKind::Aggregate => "__aggregate_input",
            InputKind::GroupingSets => "__grouping_sets_input",
            InputKind::Cascade => "__grouping_sets_state",
        };
        let reference = LogicalOperator::new(LogicalKind::CteRef {
            table_index,
            cte_index: shared.index,
            chunk_types: shared.types.clone(),
            bound_columns: (0..shared.types.len())
                .map(|i| format!("{prefix}{i}").into())
                .collect(),
            correlated_columns: 0,
            is_recurring: false,
        });
        Ok((reference, mapping))
    }

    fn finish(self, mut result: LogicalOperator, estimate: Option<u64>) -> Result<LogicalOperator> {
        result.estimated_cardinality = estimate;
        if let Some(shared) = self.shared {
            let definition = self
                .definition
                .ok_or_else(|| Error::internal("Missing shared aggregate input"))?;
            let table_index = shared.index;
            let name = match shared.kind {
                InputKind::Aggregate => "__aggregate",
                InputKind::GroupingSets => "__grouping_sets_input",
                InputKind::Cascade => "__grouping_sets",
            };
            result = LogicalOperator::new(LogicalKind::MaterializedCte {
                ctename: format!("{name}_cte_{table_index}").into(),
                table_index,
                column_count: shared.types.len() as u64,
                materialize: CteMaterialize::CteMaterializeDefault,
                correlated_columns: roastedduck_planner::binder::CorrelatedColumns::default(),
                filter_dependency: None,
            })
            .with_children(vec![definition, result]);
            result.estimated_cardinality = estimate;
        }
        Ok(result)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    GroupingSets,
    FrequencyGroups,
    Frequency,
    Distinct,
}

/// Visit children first so an enclosing aggregation sees its inputs under
/// their new bindings. Each replacement preserves column order and count.
pub(crate) fn rewrite(optimizer: &Optimizer, plan: &mut LogicalOperator, phase: Phase) -> Result<()> {
    visit(optimizer, plan, &mut Bindings::new(), phase)
}

fn visit(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    replacements: &mut Bindings,
    phase: Phase,
) -> Result<()> {
    for child in &mut op.children {
        roastedduck_common::stack::grow(|| visit(optimizer, child, replacements, phase))?;
    }
    if !replacements.is_empty() {
        op.for_each_expression_mut(|e| rebind(e, replacements));
    }
    let LogicalKind::Aggregate(info) = &mut op.kind else {
        return Ok(());
    };
    let eligible = match phase {
        Phase::GroupingSets | Phase::FrequencyGroups => (2..=1024).contains(&info.grouping_sets.len()),
        Phase::Distinct | Phase::Frequency => {
            info.grouping_sets.len() <= 1
                && info.grouping_sets.iter().all(|set| {
                    set.len() == info.groups.len() && set.iter().copied().eq(0..info.groups.len() as u64)
                })
        }
    };
    if !eligible
        || op.children.len() != 1
        || !op
            .expressions
            .iter()
            .all(|expr| matches!(expr.kind, ExpressionKind::Aggregate(_)))
        || op.expressions.is_empty()
        || (matches!(phase, Phase::Frequency | Phase::FrequencyGroups)
            && !op.expressions.iter().any(frequency::eligible))
        || (matches!(phase, Phase::Distinct)
            && !op.expressions.iter().any(|expr| aggregate(expr).is_distinct()))
    {
        return Ok(());
    }
    let cascade = match phase {
        Phase::GroupingSets if !op.expressions.iter().any(frequency::eligible) => grouping_sets::Cascade::plan(info, &op.expressions),
        _ => None,
    };
    if let Some(cascade) = &cascade
        && !can_rebind(&cascade.exports, optimizer, &op.expressions)?
    {
        return Ok(());
    }
    let mut child = op.children.remove(0);
    child.resolve_operator_types()?;
    let child = if cascade.is_some() {
        child
    } else {
        stage_volatile(optimizer, info, &mut op.expressions, child)
    };
    let rewrite = Rewrite {
        optimizer,
        groups: &info.groups,
        calls: &op.expressions,
        estimate: op.estimated_cardinality,
    };
    *op = match phase {
        Phase::Frequency => frequency::rewrite(&rewrite, info, child, replacements)?,
        Phase::GroupingSets | Phase::FrequencyGroups => grouping_sets::rewrite(&rewrite, info, child, replacements, cascade.as_ref())?,
        Phase::Distinct => distinct::rewrite(&rewrite, info, child, replacements)?,
    };
    op.resolve_operator_types()?;
    Ok(())
}
