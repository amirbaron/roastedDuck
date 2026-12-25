//! Nearest-neighbor queries for each row of another table (`HNSWIndexJoinOptimizer`).

mod operator;
mod shape;

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Weak};

use roastedduck_common::{ByteString, Result};
use roastedduck_execution::operators::bind_expression_filters;
use roastedduck_optimizer::column_binding_replacer::{ColumnBindingReplacer, ReplacementBinding};
use roastedduck_optimizer::{Optimizer, OptimizerRule};
use roastedduck_planner::operator::{FileFilterInfo, LogicalGet};
use roastedduck_planner::{ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator};
use roastedduck_storage::TableFilterSet;
use roastedduck_types::{ColumnIndex, LogicalType};

use self::operator::{JoinData, join_function};
use self::shape::{Shape, distinct_ctes};
use super::optimize_scan::prefilter;
use super::scan::storage_columns;
use super::target::{Target, find_target};

#[derive(Debug)]
pub(super) struct JoinRule;

impl OptimizerRule for JoinRule {
    fn name(&self) -> &'static str {
        "vss.join"
    }

    fn post_optimize(&self, optimizer: &mut Optimizer, mut plan: LogicalOperator) -> Result<LogicalOperator> {
        plan.resolve_operator_types()?;
        let distinct = distinct_ctes(&plan);
        let mut path = Vec::new();
        while let Some(replacement) = find(optimizer, &plan, &distinct, &mut path)? {
            let mut node = &mut plan;
            for position in path.drain(..) {
                node = &mut node.children[position];
            }
            let projection = replacement.plan.node_id();
            *node = replacement.plan;
            let replacer = ColumnBindingReplacer {
                replacement_bindings: replacement.bindings,
            };
            replacer.visit_operator_until(&mut plan, Some(projection));
            plan.resolve_operator_types()?;
            estimate_again(&mut plan);
        }
        Ok(plan)
    }
}

/// The new plan for a part of a query, and the new names of its columns.
struct Replacement {
    plan: LogicalOperator,
    bindings: Vec<ReplacementBinding>,
}

/// The first part of a plan that an index join can replace, and where it is.
fn find(
    optimizer: &Optimizer,
    node: &LogicalOperator,
    distinct: &HashSet<u64>,
    path: &mut Vec<usize>,
) -> Result<Option<Replacement>> {
    if let Some(replacement) = replace(optimizer, node, distinct)? {
        return Ok(Some(replacement));
    }
    for (position, child) in node.children.iter().enumerate() {
        path.push(position);
        if let Some(replacement) = find(optimizer, child, distinct, path)? {
            return Ok(Some(replacement));
        }
        path.pop();
    }
    Ok(None)
}

fn replace(
    optimizer: &Optimizer,
    node: &LogicalOperator,
    distinct: &HashSet<u64>,
) -> Result<Option<Replacement>> {
    let Some(shape) = Shape::new(node, distinct) else {
        return Ok(None);
    };
    let context = optimizer.context();
    if !shape.inner.table_filters.is_empty() && !prefilter(context) {
        return Ok(None);
    }
    let vector = |expression: &Expression| Ok(shape.origin(expression));
    let Some((target, vector)) = find_target(context, shape.inner, shape.distance, vector)? else {
        return Ok(None);
    };
    let (join, projection) = (optimizer.generate_table_index(), optimizer.generate_table_index());
    let mut expressions = Vec::with_capacity(node.types.len());
    let mut bindings = Vec::with_capacity(node.types.len());
    for ((ty, binding), position) in node.types.iter().zip(node.column_bindings()).zip(0..) {
        let output = Expression::column_ref("", ty.clone(), binding, 0);
        let Some(expression) = shape.over_join(&output, join) else {
            return Ok(None);
        };
        expressions.push(expression);
        bindings.push(ReplacementBinding::new(
            binding,
            ColumnBinding::new(projection, position),
        ));
    }
    let columns = read_columns(&mut expressions, join, shape.inner.column_ids.len());
    let join = index_join(optimizer, &shape, target, vector, &columns, join)?;
    let mut plan = LogicalOperator::projection(projection, expressions, join);
    plan.resolve_operator_types()?;
    Ok(Some(Replacement { plan, bindings }))
}

/// The columns of the indexed table that `expressions` read, which are then the first ones of the
/// join: the vectors are most of a row, and few queries return them.
fn read_columns(expressions: &mut [Expression], join: u64, inner: usize) -> Vec<usize> {
    fn visit(expression: &mut Expression, join: u64, change: &mut impl FnMut(&mut u64)) {
        if let ExpressionKind::ColumnRef(column) = &mut expression.kind
            && column.binding.table_index == join
        {
            change(&mut column.binding.column_index);
        }
        expression.for_each_child_mut(|child| visit(child, join, change));
    }
    let mut read = BTreeSet::new();
    for expression in &mut *expressions {
        visit(expression, join, &mut |column| {
            read.extend(Some(*column as usize).filter(|&column| column < inner));
        });
    }
    let read: Vec<usize> = read.into_iter().collect();
    for expression in expressions {
        visit(expression, join, &mut |column| {
            let old = *column as usize;
            *column = read
                .binary_search(&old)
                .unwrap_or(old.saturating_sub(inner) + read.len()) as u64;
        });
    }
    read
}

fn index_join(
    optimizer: &Optimizer,
    shape: &Shape<'_>,
    target: Target,
    vector: usize,
    columns: &[usize],
    table_index: u64,
) -> Result<LogicalOperator> {
    let (inner, outer) = (shape.inner, shape.outer.node);
    let filtered = storage_columns(&target.entry, &inner.column_ids)?;
    let mut types: Vec<LogicalType> = columns
        .iter()
        .map(|&column| inner.column_type(&inner.column_ids[column]))
        .collect();
    types.push(LogicalType::BIGINT);
    types.extend(outer.types.iter().cloned());
    let count = types.len() as u64;
    let join = LogicalGet {
        table_index,
        function: join_function(),
        bind_data: Some(Arc::new(JoinData {
            columns: columns.iter().map(|&column| filtered[column].clone()).collect(),
            target,
            limit: shape.limit,
            filters: executable_filters(inner),
            filtered,
            vector,
            is_left: shape.is_left,
            client: Arc::clone(&optimizer.context().function_client),
        })),
        process_local: false,
        returned_types: types,
        names: (0..count)
            .map(|column| ByteString::from(format!("column{column}")))
            .collect(),
        column_ids: (0..count).map(ColumnIndex::new).collect(),
        input_table_types: outer.types.clone(),
        input_table_names: Vec::new(),
        projection_ids: Vec::new(),
        parameters: Vec::new(),
        named_parameters: Vec::new(),
        projected_input: Vec::new(),
        ordinality_index: None,
        shared_column_ids: None,
        scan_transaction: Weak::clone(&inner.scan_transaction),
        table: None,
        table_schema: None,
        table_filters: TableFilterSet::default(),
        dynamic_filters: None,
        sample_options: None,
        file_filters: FileFilterInfo::default(),
        row_group_order: None,
        is_create_index: false,
    };
    let mut join = LogicalOperator::new(LogicalKind::Get(Box::new(join))).with_children(vec![outer.clone()]);
    join.resolve_operator_types()?;
    Ok(join)
}

fn executable_filters(scan: &LogicalGet) -> Option<TableFilterSet> {
    let filters = &scan.table_filters.filters;
    (!filters.is_empty()).then(|| TableFilterSet {
        filters: filters
            .iter()
            .map(|(&column, filter)| (column, bind_expression_filters(filter.clone())))
            .collect(),
        row_group_filters: Vec::new(),
    })
}

/// A search per outer row changes what everything above it can expect (`CardinalityResetter`).
fn estimate_again(node: &mut LogicalOperator) {
    node.estimated_cardinality = None;
    node.children.iter_mut().for_each(estimate_again);
    let limit = match &node.kind {
        LogicalKind::Get(get) => get
            .bind_data
            .as_ref()
            .and_then(|data| data.as_any().downcast_ref::<JoinData>())
            .map(|data| data.limit as u64),
        _ => None,
    };
    if let (Some(limit), [outer]) = (limit, node.children.as_mut_slice()) {
        node.estimated_cardinality = Some(outer.estimate_cardinality().saturating_mul(limit));
    } else {
        node.estimate_cardinality();
    }
}
