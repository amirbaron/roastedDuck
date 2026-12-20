//! Remove duplicate and derived grouping keys. Reconstruct expressions of
//! a single grouped input above the aggregate (DuckDB's `RemoveDuplicateGroups`).

use std::collections::HashMap;

use roastedduck_planner::{ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_types::LogicalTypeId;

use crate::expression_util::column_bindings;
use crate::optimizer::Optimizer;

type Bindings = HashMap<ColumnBinding, ColumnBinding>;

pub fn remove_duplicate_groups(optimizer: &Optimizer, plan: &mut LogicalOperator) {
    visit(optimizer, plan, &mut Bindings::new());
}

fn visit(optimizer: &Optimizer, op: &mut LogicalOperator, replacements: &mut Bindings) {
    // Apply child remaps before creating a new projection. The projection
    // itself refers to the compacted aggregate, never to its own outputs.
    for child in &mut op.children {
        visit(optimizer, child, replacements);
    }
    if !replacements.is_empty() {
        op.for_each_expression_mut(|expression| replace_expression(expression, replacements));
    }
    let LogicalKind::Aggregate(aggregate) = &mut op.kind else {
        return;
    };
    if !aggregate.grouping_functions.is_empty() || aggregate.grouping_sets.len() > 1 {
        return;
    }

    let mut first = HashMap::new();
    for (i, group) in aggregate.groups.iter().enumerate() {
        if let Some(column) = group.as_column_ref() {
            first.entry(column.binding).or_insert(i);
        }
    }
    let groups = &aggregate.groups;
    let targets: Vec<_> = groups
        .iter()
        .enumerate()
        .map(|(i, group)| {
            if let Some(column) = group.as_column_ref() {
                return (first[&column.binding] != i).then_some(first[&column.binding]);
            }
            if group.is_foldable() || group.is_volatile() {
                return None;
            }
            let bindings = column_bindings(group);
            let base = bindings.first()?;
            if bindings.iter().any(|binding| binding != base) {
                return None;
            }
            let target = *first.get(base)?;
            // Equality can identify distinct representations (e.g. ±0 and
            // equivalent intervals). A function can still distinguish them.
            let ambiguous = groups[target].return_type.contains_type(|ty| {
                matches!(
                    ty.id(),
                    LogicalTypeId::Float | LogicalTypeId::Double | LogicalTypeId::Interval
                )
            });
            (!ambiguous).then_some(target)
        })
        .collect();
    if targets.iter().all(Option::is_none) {
        return;
    }

    let group_index = aggregate.group_index;
    let group_count = groups.len();
    let mut positions = vec![0; group_count];
    let mut derived = Vec::new();
    aggregate.group_stats.clear();
    for (i, group) in std::mem::take(&mut aggregate.groups).into_iter().enumerate() {
        if targets[i].is_none() {
            positions[i] = aggregate.groups.len() as u64;
            aggregate.groups.push(group);
        } else if group.as_column_ref().is_none() {
            derived.push((i, group));
        }
    }
    for (i, target) in targets.into_iter().enumerate() {
        if let Some(target) = target {
            positions[i] = positions[target];
        }
    }
    for set in &mut aggregate.grouping_sets {
        *set = set.iter().map(|&i| positions[i as usize]).collect();
    }
    if derived.is_empty() {
        for (i, position) in positions.into_iter().enumerate() {
            if position != i as u64 {
                replacements.insert(
                    ColumnBinding::new(group_index, i as u64),
                    ColumnBinding::new(group_index, position),
                );
            }
        }
        return;
    }

    let projection = optimizer.generate_table_index();
    let mut expressions = Vec::with_capacity(group_count + op.expressions.len());
    for (i, &position) in positions.iter().enumerate() {
        let group = &aggregate.groups[position as usize];
        expressions.push(Expression::column_ref(
            "",
            group.return_type.clone(),
            ColumnBinding::new(group_index, position),
            0,
        ));
        replacements.insert(
            ColumnBinding::new(group_index, i as u64),
            ColumnBinding::new(projection, i as u64),
        );
    }
    for (i, output) in op.expressions.iter().enumerate() {
        let binding = ColumnBinding::new(aggregate.aggregate_index, i as u64);
        replacements.insert(binding, ColumnBinding::new(projection, expressions.len() as u64));
        expressions.push(Expression::column_ref("", output.return_type.clone(), binding, 0));
    }
    for (i, mut group) in derived {
        let post = positions[i];
        let base = &aggregate.groups[post as usize];
        if let Some(column) = base.as_column_ref() {
            let mapping = Bindings::from([(column.binding, ColumnBinding::new(group_index, post))]);
            replace_expression(&mut group, &mapping);
        }
        expressions[i] = group;
    }

    let input = std::mem::replace(op, LogicalOperator::new(LogicalKind::CrossProduct));
    let estimate = input.estimated_cardinality;
    *op = LogicalOperator::projection(projection, expressions, input);
    op.estimated_cardinality = estimate;
}

fn replace_expression(expression: &mut Expression, replacements: &Bindings) {
    if let ExpressionKind::ColumnRef(column) = &mut expression.kind {
        if let Some(&binding) = replacements.get(&column.binding) {
            column.binding = binding;
        }
        return;
    }
    expression.for_each_child_mut(|child| replace_expression(child, replacements));
}
