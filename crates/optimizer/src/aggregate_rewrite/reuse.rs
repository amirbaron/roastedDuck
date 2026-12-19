//! DuckDB's `AggregateReuseOptimizer`. A SEMI join on a grouped key already
//! computed the per-key state. Expose it through an INNER join, then combine
//! it once for each surviving owner, including duplicates.

mod materialized;

use std::sync::Arc;

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_catalog::CatalogEntry;
use roastedduck_planner::expression::cast_is_invertible;
use roastedduck_planner::expression_binder::export_bound_aggregate;
use roastedduck_planner::operator::LogicalComparisonJoin;
use roastedduck_types::ColumnIndex;

use super::{
    Bindings, ColumnBinding, Expression, ExpressionKind, LogicalAggregate, LogicalKind, LogicalOperator,
    LogicalOperatorType, LogicalType, Optimizer, Result, bind_aggregate_function, can_rebind, column,
    group_by, new_aggregate, rebind, slot,
};

pub(crate) fn optimize(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    visit(optimizer, plan, &mut Bindings::new(), None)
}

/// Keep the optimized producer visible only while visiting its consumers.
struct Scope<'a> {
    parent: Option<&'a Scope<'a>>,
    index: u64,
    count: usize,
    producer: &'a LogicalOperator,
}

fn visit(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    replacements: &mut Bindings,
    scope: Option<&Scope<'_>>,
) -> Result<()> {
    if let LogicalKind::MaterializedCte {
        table_index,
        column_count,
        ..
    } = &op.kind
        && let [producer, consumer] = op.children.as_mut_slice()
    {
        roastedduck_common::stack::grow(|| visit(optimizer, producer, replacements, scope))?;
        let inner = Scope {
            parent: scope,
            index: *table_index,
            count: *column_count as usize,
            producer,
        };
        return roastedduck_common::stack::grow(|| visit(optimizer, consumer, replacements, Some(&inner)));
    }
    for child in &mut op.children {
        roastedduck_common::stack::grow(|| visit(optimizer, child, replacements, scope))?;
    }
    if !replacements.is_empty() {
        op.for_each_expression_mut(|expr| rebind(expr, replacements));
    }
    if let Some(scope) = scope
        && let Some(rewrite) = materialized::Replacement::plan(optimizer, op, scope)
    {
        return rewrite.apply(op);
    }
    if let Some(candidate) = Candidate::find(op)
        && can_rebind(
            std::slice::from_ref(&candidate.export),
            optimizer,
            &op.expressions,
        )?
    {
        candidate.apply(optimizer, op, replacements)?;
    }
    Ok(())
}

fn complete(info: &LogicalAggregate) -> bool {
    !info.groups.is_empty()
        && info.grouping_functions.is_empty()
        && info.grouping_sets.len() <= 1
        && info
            .grouping_sets
            .iter()
            .all(|s| s.iter().copied().eq(0..info.groups.len() as u64))
}

fn reference(expr: &Expression, input: &LogicalOperator) -> Option<ColumnBinding> {
    match &expr.kind {
        ExpressionKind::ColumnRef(c) if c.depth == 0 && input.column_bindings().contains(&c.binding) => {
            Some(c.binding)
        }
        ExpressionKind::Reference(r) => input.column_bindings().get(r.index as usize).copied(),
        _ => None,
    }
}

fn invertible(mut expr: &Expression) -> &Expression {
    while let ExpressionKind::Cast(cast) = &expr.kind {
        if cast.try_cast || !cast_is_invertible(&cast.child.return_type, &expr.return_type) {
            break;
        }
        expr = &cast.child;
    }
    expr
}

#[derive(Clone, Copy)]
struct Origin<'a> {
    table: &'a Arc<CatalogEntry>,
    column: &'a ColumnIndex,
}

impl PartialEq for Origin<'_> {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(self.table, other.table) && self.column == other.column
    }
}

/// A bare probe and its matching aggregate input must read the entire table.
/// A materialized relation may have filters, checked separately by its graph.
fn origin(mut op: &LogicalOperator, mut binding: ColumnBinding, filtered: bool) -> Option<Origin<'_>> {
    loop {
        match &op.kind {
            LogicalKind::Projection { table_index } if binding.table_index == *table_index => {
                let expr = op.expressions.get(binding.column_index as usize)?;
                op = op.children.first()?;
                binding = reference(if filtered { invertible(expr) } else { expr }, op)?;
            }
            LogicalKind::Filter { .. } if filtered => op = op.children.first()?,
            LogicalKind::ComparisonJoin(_) if filtered => {
                op = op
                    .children
                    .iter()
                    .find(|child| child.column_bindings().contains(&binding))?;
            }
            LogicalKind::Get(get)
                if get.table_index == binding.table_index
                    && op.children.is_empty()
                    && get.sample_options.is_none()
                    && (filtered || (get.table_filters.is_empty() && get.dynamic_filters.is_none())) =>
            {
                return Some(Origin {
                    table: get.table.as_ref()?,
                    column: get.column_ids.get(binding.column_index as usize)?,
                });
            }
            _ => return None,
        }
    }
}

fn comparison_join(op: &LogicalOperator) -> Option<&LogicalComparisonJoin> {
    let LogicalKind::ComparisonJoin(join) = &op.kind else {
        return None;
    };
    (join.operator_type == LogicalOperatorType::LogicalComparisonJoin
        && op.children.len() == 2
        && join.left_projection_map.is_empty()
        && join.right_projection_map.is_empty()
        && join.predicate.is_none())
    .then_some(join)
}

fn keys(op: &LogicalOperator, join: &LogicalComparisonJoin) -> Option<[ColumnBinding; 2]> {
    let [condition] = join.conditions.as_slice() else {
        return None;
    };
    if condition.comparison != ExpressionType::CompareEqual
        || condition.left.return_type != condition.right.return_type
    {
        return None;
    }
    Some([
        reference(&condition.left, &op.children[0])?,
        reference(&condition.right, &op.children[1])?,
    ])
}

struct Candidate {
    owner: usize,
    // Child indexes from the owner to the matching aggregate, through the SEMI join.
    path: Vec<usize>,
    group_bindings: Vec<ColumnBinding>,
    payload: ColumnBinding,
    export: Expression,
}

impl Candidate {
    fn find(op: &LogicalOperator) -> Option<Self> {
        let LogicalKind::Aggregate(info) = &op.kind else {
            return None;
        };
        let [outer] = op.expressions.as_slice() else {
            return None;
        };
        let [input] = op.children.as_slice() else {
            return None;
        };
        let join = comparison_join(input)?;
        if join.join_type != JoinType::Inner || !complete(info) || outer.is_volatile() {
            return None;
        }
        let ExpressionKind::Aggregate(call) = &outer.kind else {
            return None;
        };
        let [arg] = call.children.as_slice() else {
            return None;
        };
        if call.is_distinct()
            || call.function.ops.is_state_export()
            || call.filter.is_some()
            || call.order_bys.is_some()
            || call.function.has_state_destructor
        {
            return None;
        }
        let keys = keys(input, join)?;
        let arg_binding = reference(arg, input)?;
        let probe = input
            .children
            .iter()
            .position(|child| child.column_bindings().contains(&arg_binding))?;
        let owner = 1 - probe;
        let owner_op = &input.children[owner];
        let owner_bindings = owner_op.column_bindings();
        let group_bindings = info
            .groups
            .iter()
            .map(|e| reference(e, input).filter(|b| owner_bindings.contains(b)))
            .collect::<Option<_>>()?;
        let key = origin(&input.children[probe], keys[probe], false)?;
        let value = origin(&input.children[probe], arg_binding, false)?;
        let mut path = Vec::new();
        let (inner, inner_key) = find_grouped(owner_op, keys[owner], &mut path)?;
        let LogicalKind::Aggregate(groups) = &inner.kind else {
            return None;
        };
        let [source] = inner.children.as_slice() else {
            return None;
        };
        let [group] = groups.groups.as_slice() else {
            return None;
        };
        if !complete(groups)
            || inner_key != slot(groups.group_index, 0)
            || origin(source, reference(group, source)?, false)? != key
        {
            return None;
        }

        // Compare the bound functions and bind data after aligning their input
        // bindings. Same name alone is insufficient for overloaded aggregates.
        let mut matches = inner.expressions.iter().enumerate().filter(|(_, expr)| {
            let ExpressionKind::Aggregate(inner) = &expr.kind else {
                return false;
            };
            let [child] = inner.children.as_slice() else {
                return false;
            };
            if reference(child, source).and_then(|b| origin(source, b, false)) != Some(value) {
                return false;
            }
            let mut normalized = (*expr).clone();
            let ExpressionKind::Aggregate(inner) = &mut normalized.kind else {
                unreachable!()
            };
            inner.children[0] = arg.clone();
            normalized.equals(outer)
        });
        let (idx, expr) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        let mut export = expr.clone();
        let ExpressionKind::Aggregate(inner) = &mut export.kind else {
            unreachable!()
        };
        inner.function = export_bound_aggregate(inner).ok()?;
        export.return_type = inner.function.return_type.clone();
        if !export.return_type.is_aggregate_state()
            || export.return_type != export_bound_aggregate(call).ok()?.return_type
        {
            return None;
        }
        Some(Self {
            owner,
            path,
            group_bindings,
            payload: slot(groups.aggregate_index, idx),
            export,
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
        let mut owner = op.children[0].children.remove(self.owner);
        let ty = self.export.return_type.clone();
        let payload = promote(optimizer, &mut owner, &self.path, self.payload, self.export)?;
        let combine =
            bind_aggregate_function(optimizer.context(), "combine_aggr", vec![column(payload, &ty)])?;
        let groups = info
            .groups
            .iter()
            .zip(self.group_bindings)
            .map(|(expr, b)| Expression::column_ref(expr.alias.clone(), expr.return_type.clone(), b, 0))
            .collect();
        let mut upper = new_aggregate(optimizer, groups);
        upper.grouping_sets.clone_from(&info.grouping_sets);
        let table = optimizer.generate_table_index();
        let mut outputs = Vec::with_capacity(info.groups.len() + 1);
        for (i, group) in info.groups.iter().enumerate() {
            outputs.push(Expression::column_ref(
                group.alias.clone(),
                group.return_type.clone(),
                slot(upper.group_index, i),
                0,
            ));
            replacements.insert(slot(info.group_index, i), slot(table, i));
        }
        let state = column(slot(upper.aggregate_index, 0), &ty);
        let mut finalized = optimizer.bind_scalar_function("finalize", vec![state])?;
        finalized.alias.clone_from(&op.expressions[0].alias);
        replacements.insert(slot(info.aggregate_index, 0), slot(table, outputs.len()));
        outputs.push(finalized);
        let mut grouped = group_by(owner, upper, vec![combine]);
        grouped.estimated_cardinality = op.estimated_cardinality;
        let mut result = LogicalOperator::projection(table, outputs, grouped);
        result.estimated_cardinality = op.estimated_cardinality;
        result.resolve_operator_types()?;
        *op = result;
        Ok(())
    }
}

/// Validate the whole path before modifying anything. Above the SEMI join,
/// follow its owner key through INNER joins. Below it, the projected key
/// must trace to the sole grouping column, never an aggregate result.
fn find_grouped<'a>(
    mut op: &'a LogicalOperator,
    mut key: ColumnBinding,
    path: &mut Vec<usize>,
) -> Option<(&'a LogicalOperator, ColumnBinding)> {
    let mut grouped = false;
    loop {
        let side = match &op.kind {
            LogicalKind::Projection { table_index } if key.table_index == *table_index => {
                let expr = op.expressions.get(key.column_index as usize)?;
                key = reference(
                    if grouped { invertible(expr) } else { expr },
                    op.children.first()?,
                )?;
                0
            }
            LogicalKind::Filter { .. } => 0,
            LogicalKind::ComparisonJoin(_) if !grouped => {
                let join = comparison_join(op)?;
                match join.join_type {
                    JoinType::Inner => op
                        .children
                        .iter()
                        .position(|child| child.column_bindings().contains(&key))?,
                    JoinType::Semi => {
                        let [left, right] = keys(op, join)?;
                        if left != key || !matches!(op.children[1].kind, LogicalKind::Projection { .. }) {
                            return None;
                        }
                        grouped = true;
                        key = right;
                        1
                    }
                    _ => return None,
                }
            }
            LogicalKind::Aggregate(_) if grouped => return Some((op, key)),
            _ => return None,
        };
        path.push(side);
        op = op.children.get(side)?;
    }
}

/// HAVING and other existing consumers still need the scalar value.
fn finalize(
    optimizer: &Optimizer,
    expr: &mut Expression,
    binding: ColumnBinding,
    ty: &LogicalType,
) -> Result<()> {
    if expr.as_column_ref().is_some_and(|c| c.binding == binding) {
        let state = Expression::column_ref(expr.alias.clone(), ty.clone(), binding, 0);
        *expr = optimizer.bind_scalar_function("finalize", vec![state])?;
        return Ok(());
    }
    expr.try_for_each_child_mut(|child| finalize(optimizer, child, binding, ty))
}

fn promote(
    optimizer: &Optimizer,
    op: &mut LogicalOperator,
    path: &[usize],
    binding: ColumnBinding,
    export: Expression,
) -> Result<ColumnBinding> {
    let Some((&side, rest)) = path.split_first() else {
        op.expressions[binding.column_index as usize] = export;
        return Ok(binding);
    };
    let ty = export.return_type.clone();
    let payload = roastedduck_common::stack::grow(|| {
        promote(optimizer, &mut op.children[side], rest, binding, export)
    })?;
    for expr in &mut op.expressions {
        finalize(optimizer, expr, binding, &ty)?;
    }
    match &mut op.kind {
        LogicalKind::Projection { table_index } => {
            let next = slot(*table_index, op.expressions.len());
            op.expressions.push(column(payload, &ty));
            return Ok(next);
        }
        LogicalKind::Filter { projection_map } if !projection_map.is_empty() => {
            let idx = op.children[0]
                .column_bindings()
                .iter()
                .position(|b| *b == payload)
                .ok_or_else(|| super::Error::internal("Missing grouped join payload"))?;
            if !projection_map.contains(&(idx as u64)) {
                projection_map.push(idx as u64);
            }
        }
        LogicalKind::ComparisonJoin(join) if join.join_type == JoinType::Semi => {
            join.join_type = JoinType::Inner;
        }
        _ => {}
    }
    Ok(payload)
}
