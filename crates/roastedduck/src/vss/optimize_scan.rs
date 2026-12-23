//! Replaces the table scan below a nearest-neighbor query by a scan of the index, for
//! `ORDER BY distance LIMIT k` (`HNSWIndexScanOptimizer`) and `min_by(row, distance, k)`
//! (`HNSWTopKOptimizer`).

use std::collections::HashSet;
use std::sync::Arc;

use roastedduck_ast::{JoinType, OrderByNullType, OrderType};
use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_optimizer::remove_unused_columns::{is_predicate, table_filter_expression};
use roastedduck_optimizer::{Optimizer, OptimizerRule};
use roastedduck_planner::expression::{BoundOrderByNode, BoundOrderModifier};
use roastedduck_planner::operator::LogicalGet;
use roastedduck_planner::{
    ClientContext, ColumnBinding, Expression, ExpressionKind, ExpressionType, LogicalKind, LogicalOperator,
};
use roastedduck_row::hash::hash_vector;
use roastedduck_types::{ColumnIndex, LogicalType, Value, Vector};

use super::scan::{ConstantIn, ScanData, scan_function};
use super::target::find_target;

/// How many rows the planner expects of the scan.
#[derive(Clone, Copy)]
enum Estimate {
    /// As before the change.
    Table,
    Limit,
}

/// Whether the conditions of a query choose the rows of a search, or are checked afterwards.
pub(super) fn prefilter(context: &ClientContext) -> bool {
    context
        .function_client
        .settings()
        .and_then(|settings| settings.current_setting("hnsw_prefilter").ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

pub(super) fn column(expression: &Expression) -> Option<ColumnBinding> {
    match &expression.kind {
        ExpressionKind::ColumnRef(column) if column.depth == 0 => Some(column.binding),
        _ => None,
    }
}

/// The elements of a constant vector.
fn constant_vector(expression: &Expression) -> Result<Option<Vec<f32>>> {
    let ExpressionKind::Constant(constant) = &expression.kind else {
        return Ok(None);
    };
    let element = |value: &Value| {
        value
            .as_f32()
            .ok_or_else(|| Error::internal("Calling GetValueInternal on a value that is NULL"))
    };
    constant
        .value
        .children()
        .map(|elements| elements.iter().map(element).collect())
        .transpose()
}

/// The join that a long list of constants after `IN` became, if a filter on its marker is all
/// there is above it (`HNSWTryExtractConstantInFilter`). The scan is its first child.
fn constant_in(node: &LogicalOperator) -> Result<Option<ConstantIn>> {
    let (LogicalKind::Filter { .. }, [marker], [join_node]) =
        (&node.kind, node.expressions.as_slice(), node.children.as_slice())
    else {
        return Ok(None);
    };
    let LogicalKind::ComparisonJoin(join) = &join_node.kind else {
        return Ok(None);
    };
    let ([condition], [scan, values]) = (join.conditions.as_slice(), join_node.children.as_slice()) else {
        return Ok(None);
    };
    let (
        LogicalKind::Get(get),
        LogicalKind::ChunkGet {
            table_index,
            chunk_types,
            column_ids,
            collection,
        },
    ) = (&scan.kind, &values.kind)
    else {
        return Ok(None);
    };
    let (Some(probe), Some(constant)) = (column(&condition.left), column(&condition.right)) else {
        return Ok(None);
    };
    if join.join_type != JoinType::Mark
        || join.predicate.is_some()
        || column(marker) != Some(ColumnBinding::new(join.mark_index, 0))
        || condition.comparison != ExpressionType::CompareEqual
        || column_ids.as_slice() != [0]
        || chunk_types.as_slice() != std::slice::from_ref(&condition.left.return_type)
        || probe.table_index != get.table_index
        || constant != ColumnBinding::new(*table_index, 0)
    {
        return Ok(None);
    }
    let Some(column) = stored_column(get, probe) else {
        return Ok(None);
    };
    let mut hashes = HashSet::new();
    for chunk in collection.iter() {
        let chunk = chunk?;
        let values = chunk.column(0).flattened(chunk.len());
        let mut hashed = Vector::flat(LogicalType::UBIGINT, chunk.len());
        hash_vector(&values, chunk.len(), &mut hashed)?;
        let hashed = hashed.flattened(chunk.len());
        let hashed = hashed.values::<u64>().iter().enumerate();
        hashes.extend(
            hashed
                .filter(|(row, _)| !values.is_null(*row))
                .map(|(_, hash)| *hash),
        );
    }
    Ok(Some(ConstantIn { column, hashes }))
}

/// The scanned column, if it is a whole column of the table.
fn stored_column(get: &LogicalGet, binding: ColumnBinding) -> Option<ColumnIndex> {
    get.column_ids
        .get(binding.column_index as usize)
        .filter(|column| {
            !column.is_row_id_column() && !column.has_children() && !column.is_pushdown_extract()
        })
        .cloned()
}

/// What happened to the scan below a query.
struct Replaced {
    /// A join above the scan checks the values of an `IN`, and gives its rows in any order.
    is_joined: bool,
}

/// Replaces the scan in `node`, which is the scan itself or an `IN` above it, by the search for
/// the `limit` nearest rows if an index orders them by `distance`.
fn use_index(
    optimizer: &Optimizer,
    node: &mut LogicalOperator,
    distance: &Expression,
    limit: usize,
    estimate: Estimate,
) -> Result<Option<Replaced>> {
    let context = optimizer.context();
    let prefilter = prefilter(context);
    let is_joined = !matches!(node.kind, LogicalKind::Get(_));
    let constant_in = if is_joined { constant_in(node)? } else { None };
    if is_joined && (constant_in.is_none() || !prefilter) {
        return Ok(None);
    }
    let scan = if is_joined {
        &mut node.children[0].children[0]
    } else {
        node
    };
    let LogicalKind::Get(get) = &mut scan.kind else {
        return Ok(None);
    };
    let Some((target, query)) = find_target(context, get, distance, constant_vector)? else {
        return Ok(None);
    };
    let cardinality = match estimate {
        Estimate::Table => get.table_cardinality().unwrap_or(0),
        Estimate::Limit => limit as u64,
    };
    get.function = scan_function();
    get.bind_data = Some(Arc::new(ScanData {
        target,
        query,
        limit,
        prefilter,
        constant_in: constant_in.map(Arc::new),
        filters: None,
        client: Arc::clone(&context.function_client),
        cardinality,
    }));
    // The table is in the bind data. With it here, the scan would be one of the table.
    get.table = None;
    scan.estimated_cardinality = Some(cardinality);
    if !prefilter {
        filter_afterwards(optimizer, scan)?;
    }
    Ok(Some(Replaced { is_joined }))
}

/// Checks the filters of a scan above it. The scan keeps them for `EXPLAIN`.
fn filter_afterwards(optimizer: &Optimizer, scan: &mut LogicalOperator) -> Result<()> {
    let LogicalKind::Get(get) = &mut scan.kind else {
        return Ok(());
    };
    let filters = &get.table_filters.filters;
    if filters.is_empty() {
        return Ok(());
    }
    // The columns that only the filters read are needed above the scan now.
    get.projection_ids.clear();
    let mut predicates = Vec::with_capacity(filters.len());
    for (position, filter) in filters {
        let column = get
            .column_ids
            .get(*position)
            .ok_or_else(|| Error::internal("a filter of an HNSW scan has no column"))?;
        let binding = ColumnBinding::new(get.table_index, *position as u64);
        let column = Expression::column_ref("", get.column_type(column), binding, 0);
        // The others only skip rows that an operator above removes.
        if is_predicate(filter) {
            predicates.extend(table_filter_expression(optimizer, filter, &column)?);
        }
    }
    scan.resolve_operator_types()?;
    let filter = LogicalKind::Filter {
        projection_map: Vec::new(),
    };
    let inner = std::mem::replace(scan, LogicalOperator::new(filter));
    scan.expressions = predicates;
    scan.children = vec![inner];
    // DuckDB has no estimate for it.
    scan.estimated_cardinality = Some(0);
    scan.resolve_operator_types()
}

#[derive(Debug)]
pub(super) struct ScanRule;

impl OptimizerRule for ScanRule {
    fn name(&self) -> &'static str {
        "vss.scan"
    }

    fn post_optimize(&self, optimizer: &mut Optimizer, mut plan: LogicalOperator) -> Result<LogicalOperator> {
        if rewrite_top_n(optimizer, &mut plan)? {
            drop_unread_expressions(&mut plan);
            plan.resolve_operator_types()?;
        }
        Ok(plan)
    }
}

fn rewrite_top_n(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<bool> {
    let mut replaced = None;
    if let LogicalKind::TopN { orders, limit, .. } = &plan.kind
        && let [order] = orders.as_slice()
        && order.order_type == OrderType::Ascending
        && let Some(order) = column(&order.expression)
        && let Ok(limit) = usize::try_from(*limit)
        && limit > 0
        && let [projection] = plan.children.as_mut_slice()
        && let LogicalKind::Projection { table_index } = projection.kind
        && order.table_index == table_index
        && let Some(distance) = projection.expressions.get(order.column_index as usize)
        && let [input] = projection.children.as_mut_slice()
    {
        replaced = use_index(optimizer, input, distance, limit, Estimate::Table)?;
    }
    // The scan returns the rows in order. An OFFSET goes with the operator, as in DuckDB.
    if let Some(Replaced { is_joined: false }) = replaced
        && let Some(projection) = plan.children.pop()
    {
        *plan = projection;
    }
    let mut any = replaced.is_some();
    for child in &mut plan.children {
        any |= rewrite_top_n(optimizer, child)?;
    }
    Ok(any)
}

/// Replaces what a projection computes for the one above it to ignore, which is mostly the
/// distance, by a constant (`MergeProjections`).
fn drop_unread_expressions(plan: &mut LogicalOperator) {
    if let LogicalKind::Projection { .. } = plan.kind
        && let [child] = plan.children.as_mut_slice()
        && let LogicalKind::Projection { table_index } = child.kind
        && let [scan] = child.children.as_slice()
        && let LogicalKind::Get(get) = &scan.kind
        && get.function.name.as_ref() == "hnsw_index_scan"
    {
        let mut read = HashSet::new();
        for expression in &plan.expressions {
            collect_columns(expression, &mut read);
        }
        for (expression, position) in child.expressions.iter_mut().zip(0..) {
            if !read.contains(&ColumnBinding::new(table_index, position)) {
                *expression = Expression::constant(Value::null(LogicalType::TINYINT));
            }
        }
        return;
    }
    plan.children.iter_mut().for_each(drop_unread_expressions);
}

fn collect_columns(expression: &Expression, columns: &mut HashSet<ColumnBinding>) {
    columns.extend(column(expression));
    for child in expression.children() {
        collect_columns(child, columns);
    }
}

#[derive(Debug)]
pub(super) struct TopKRule;

impl OptimizerRule for TopKRule {
    fn name(&self) -> &'static str {
        "vss.topk"
    }

    fn post_optimize(&self, optimizer: &mut Optimizer, mut plan: LogicalOperator) -> Result<LogicalOperator> {
        rewrite_min_by(optimizer, &mut plan)?;
        Ok(plan)
    }
}

fn rewrite_min_by(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    if let LogicalKind::Aggregate(groups) = &plan.kind
        && groups.groups.is_empty()
        && let [call] = plan.expressions.as_mut_slice()
        && let ExpressionKind::Aggregate(min_by) = &call.kind
        && min_by.function.name.as_ref() == "min_by"
        && let [row, distance, limit] = min_by.children.as_slice()
        && let ExpressionKind::Constant(limit) = &limit.kind
        && let Some(limit) = limit
            .value
            .as_i128()
            .and_then(|limit| usize::try_from(limit).ok())
        && (1..STANDARD_VECTOR_SIZE).contains(&limit)
        && let [input] = plan.children.as_mut_slice()
        && use_index(optimizer, input, distance, limit, Estimate::Limit)?.is_some()
    {
        *call = list_by_distance(optimizer, call, row, distance, min_by.filter.as_ref())?;
        return Ok(());
    }
    plan.children
        .iter_mut()
        .try_for_each(|child| rewrite_min_by(optimizer, child))
}

/// `list(row ORDER BY distance)`, for a scan that has no other rows than the nearest.
fn list_by_distance(
    optimizer: &Optimizer,
    min_by: &Expression,
    row: &Expression,
    distance: &Expression,
    filter: Option<&Expression>,
) -> Result<Expression> {
    let mut call = optimizer.bind_aggregate_function("list", vec![row.clone()])?;
    call.alias.clone_from(&min_by.alias);
    if let ExpressionKind::Aggregate(list) = &mut call.kind {
        list.filter = filter.cloned();
        list.order_bys = Some(BoundOrderModifier {
            orders: vec![BoundOrderByNode::new(
                OrderType::Ascending,
                OrderByNullType::NullsLast,
                distance.clone(),
            )],
        });
    }
    Ok(call)
}
