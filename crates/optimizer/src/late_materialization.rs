//! Late materialization (DuckDB's `LateMaterialization`): a Top-N, LIMIT with OFFSET or
//! row-count SAMPLE over a table scan only needs a few columns to pick its rows. The scan
//! below it then reads just those columns plus the row ids, and a semi join on the row id
//! with a second scan of the table fetches the remaining columns for the chosen rows.

use std::collections::BTreeSet;

use roastedduck_ast::{ExpressionType, JoinType, OrderByNullType, OrderType};
use roastedduck_common::{Error, Result};
use roastedduck_planner::expression::BoundOrderByNode;
use roastedduck_planner::operator::{
    COLUMN_IDENTIFIER_ROW_ID, ColumnIndex, JoinCondition, LogicalComparisonJoin, LogicalGet,
};
use roastedduck_planner::{
    BoundLimitNode, ColumnBinding, Expression, ExpressionKind, LogicalKind, LogicalOperator,
    LogicalOperatorType,
};
use roastedduck_types::LogicalType;

use crate::expression_util::visit_column_refs;
use crate::optimizer::Optimizer;
use crate::remove_unused_columns::remove_unused_columns;

/// The name of the row id column (the table scan's virtual column).
const ROW_ID_NAME: &str = "rowid";

/// Limits above this many rows are only rewritten without filters (`LIMIT_MAX_VAL`).
const LIMIT_MAX_VAL: u64 = 1_000_000;

/// Rewrites the Top-N, LIMIT and SAMPLE operators of `plan` that benefit (DuckDB's
/// `LateMaterialization::Optimize`).
pub fn late_materialize(optimizer: &Optimizer, plan: &mut LogicalOperator) -> Result<()> {
    let max_row_count = optimizer.config.late_materialization_max_rows;
    let candidate = match &plan.kind {
        LogicalKind::Limit {
            limit: BoundLimitNode::ConstantValue(limit_val),
            offset,
        } => {
            let has_offset = !matches!(offset, BoundLimitNode::Unset);
            if *limit_val > max_row_count {
                // Large limits are worth it over consecutive row ids only.
                optimize_large_limit(optimizer, plan, *limit_val, has_offset)
            } else {
                // Small limits only gain with an offset.
                has_offset
            }
        }
        LogicalKind::TopN { limit, .. } => *limit <= max_row_count,
        LogicalKind::Sample { sample_options } => {
            !sample_options.is_percentage
                && sample_options
                    .sample_size
                    .as_i128()
                    .and_then(|size| u64::try_from(size).ok())
                    .is_some_and(|size| size <= max_row_count)
        }
        _ => false,
    };
    if candidate && try_late_materialization(optimizer, plan)? {
        return Ok(());
    }
    for child in &mut plan.children {
        late_materialize(optimizer, child)?;
    }
    Ok(())
}

/// DuckDB's `OptimizeLargeLimit`: only projections over an unfiltered scan, and only
/// while the insertion order is kept (or with an offset).
fn optimize_large_limit(
    optimizer: &Optimizer,
    limit: &LogicalOperator,
    limit_val: u64,
    has_offset: bool,
) -> bool {
    if !has_offset && !optimizer.config.preserve_insertion_order {
        return false;
    }
    if limit_val > LIMIT_MAX_VAL {
        return false;
    }
    let mut current = limit.children.first();
    while let Some(op) = current {
        match &op.kind {
            LogicalKind::Get(get) => return get.table_filters.is_empty(),
            LogicalKind::Projection { .. } => current = op.children.first(),
            _ => return false,
        }
    }
    false
}

/// The operator at `depth` steps down the first-child chain.
fn chain(op: &LogicalOperator, depth: usize) -> Option<&LogicalOperator> {
    let mut node = op;
    for _ in 0..depth {
        node = node.children.first()?;
    }
    Some(node)
}

/// The operator at `depth` steps down the first-child chain, mutably.
fn chain_mut(op: &mut LogicalOperator, depth: usize) -> Option<&mut LogicalOperator> {
    let mut node = op;
    for _ in 0..depth {
        node = node.children.first_mut()?;
    }
    Some(node)
}

/// The column references of `op`'s own expressions.
fn add_references(op: &mut LogicalOperator, references: &mut BTreeSet<ColumnBinding>) {
    op.for_each_expression_mut(|expression| {
        visit_column_refs(expression, &mut |column| {
            references.insert(column.binding);
        });
    });
}

/// The row id's position in the scan's columns, adding it if it is not scanned yet
/// (DuckDB's `LateMaterializationHelper::GetOrInsertRowIds`).
pub(crate) fn get_or_insert_row_id(get: &mut LogicalGet) -> u64 {
    get_or_insert_row_ids(get, &[RowIdColumn::table_row_id()])[0]
}

/// A column identifying the rows of a scan (DuckDB's row id `TableColumn`s).
#[derive(Clone, Debug)]
struct RowIdColumn {
    id: u64,
    name: roastedduck_common::ByteString,
    ty: LogicalType,
}

impl RowIdColumn {
    /// The `rowid` of a table.
    fn table_row_id() -> Self {
        Self {
            id: COLUMN_IDENTIFIER_ROW_ID,
            name: roastedduck_common::ByteString::from(ROW_ID_NAME),
            ty: LogicalType::BIGINT,
        }
    }

    fn reference(&self, binding: ColumnBinding) -> Expression {
        Expression::column_ref(self.name.clone(), self.ty.clone(), binding, 0)
    }
}

/// The columns identifying the rows of `get`, if it supports late materialization: a
/// table's row id, or a table function's `get_row_id_columns`.
fn row_id_columns(get: &LogicalGet) -> Result<Option<Vec<RowIdColumn>>> {
    if get.is_native_table() {
        return Ok(Some(vec![RowIdColumn::table_row_id()]));
    }
    let Some(get_row_id_columns) = &get.function.get_row_id_columns else {
        return Ok(None);
    };
    let ids = get_row_id_columns(get.bind_data.as_deref());
    if ids.is_empty() {
        return Err(Error::internal("Row Id Columns must not be empty"));
    }
    ids.into_iter()
        .map(|id| {
            let (name, ty) = get
                .virtual_column(id)
                .ok_or_else(|| Error::internal("Row id column id not found in virtual column list"))?;
            Ok(RowIdColumn { id, name, ty })
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

/// The positions of the row id columns in the scan's columns, adding those not scanned
/// yet (DuckDB's `LateMaterializationHelper::GetOrInsertRowIds`).
fn get_or_insert_row_ids(get: &mut LogicalGet, row_ids: &[RowIdColumn]) -> Vec<u64> {
    row_ids
        .iter()
        .map(|row_id| {
            if let Some(position) = get.column_ids.iter().position(|column| column.index == row_id.id) {
                return position as u64;
            }
            get.column_ids.push(ColumnIndex::new(row_id.id));
            let position = get.column_ids.len() as u64 - 1;
            if !get.projection_ids.is_empty() {
                get.projection_ids.push(position);
            }
            position
        })
        .collect()
}

/// Column `column_index` of `op` as an expression over `op`'s input (DuckDB's
/// `GetExpression`): a projection's expression or a reference to a scanned column.
fn get_expression(op: &LogicalOperator, column_index: u64) -> Result<Expression> {
    match &op.kind {
        LogicalKind::Get(get) => {
            let column = get
                .column_ids
                .get(column_index as usize)
                .ok_or_else(|| Error::internal("late materialization: column out of range"))?;
            let name = if column.is_row_id_column() {
                roastedduck_common::ByteString::from(ROW_ID_NAME)
            } else {
                get.column_name(column)
            };
            Ok(Expression::column_ref(
                name,
                get.column_type(column),
                ColumnBinding::new(get.table_index, column_index),
                0,
            ))
        }
        LogicalKind::Projection { .. } => op
            .expressions
            .get(column_index as usize)
            .cloned()
            .ok_or_else(|| Error::internal("late materialization: projection column out of range")),
        _ => Err(Error::internal(
            "Unsupported operator type for LateMaterialization::GetExpression",
        )),
    }
}

/// Replaces every column reference in `expression` by the expression `next` computes
/// for it (DuckDB's `ReplaceExpressionReferences`).
fn replace_expression_references(next: &LogicalOperator, expression: &mut Expression) -> Result<()> {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        *expression = get_expression(next, column.binding.column_index)?;
        return Ok(());
    }
    let mut result = Ok(());
    expression.for_each_child_mut(|child| {
        if result.is_ok() {
            result = replace_expression_references(next, child);
        }
    });
    result
}

/// Sets the table index of every column reference in `expression` (DuckDB's
/// `ReplaceTableReferences`).
fn replace_table_references(expression: &mut Expression, table_index: u64) {
    if let ExpressionKind::ColumnRef(column) = &mut expression.kind {
        column.binding.table_index = table_index;
    }
    expression.for_each_child_mut(|child| replace_table_references(child, table_index));
}

/// Gives the top of the chain below `op` (the first projection or the scan) the table
/// index `new_index`, and points the references on the way at it (DuckDB's
/// `ReplaceTopLevelTableIndex`).
fn replace_top_level_table_index(op: &mut LogicalOperator, new_index: u64) -> Result<()> {
    let mut current = op;
    loop {
        match &mut current.kind {
            LogicalKind::Projection { table_index } => {
                *table_index = new_index;
                return Ok(());
            }
            LogicalKind::Get(get) => {
                get.table_index = new_index;
                return Ok(());
            }
            LogicalKind::TopN { orders, .. } => {
                for order in orders {
                    replace_table_references(&mut order.expression, new_index);
                }
            }
            LogicalKind::Filter { .. } | LogicalKind::Sample { .. } | LogicalKind::Limit { .. } => {
                for expression in &mut current.expressions {
                    replace_table_references(expression, new_index);
                }
            }
            _ => {
                return Err(Error::internal(
                    "Unsupported operator type in LateMaterialization::ReplaceTopLevelTableIndex",
                ));
            }
        }
        current = current
            .children
            .first_mut()
            .ok_or_else(|| Error::internal("late materialization: chain without a scan"))?;
    }
}

/// Projects the row ids up from the scan at `depth` below `op` through the operators in
/// between (DuckDB's `ConstructRHS`); returns their bindings at the top of the chain.
fn construct_rhs(
    op: &mut LogicalOperator,
    depth: usize,
    row_ids: &[RowIdColumn],
) -> Result<Vec<ColumnBinding>> {
    let scan = chain_mut(op, depth).ok_or_else(|| Error::internal("late materialization: missing scan"))?;
    let LogicalKind::Get(get) = &mut scan.kind else {
        return Err(Error::internal("late materialization: missing scan"));
    };
    let row_id_indexes = get_or_insert_row_ids(get, row_ids);
    let mut column_count = if get.projection_ids.is_empty() {
        get.column_ids.len()
    } else {
        get.projection_ids.len()
    };
    let mut bindings: Vec<ColumnBinding> = row_id_indexes
        .into_iter()
        .map(|index| ColumnBinding::new(get.table_index, index))
        .collect();
    for level in (1..depth).rev() {
        let node =
            chain_mut(op, level).ok_or_else(|| Error::internal("late materialization: broken chain"))?;
        match &mut node.kind {
            LogicalKind::Projection { table_index } => {
                let table_index = *table_index;
                for (row_id, binding) in row_ids.iter().zip(bindings.iter_mut()) {
                    node.expressions.push(row_id.reference(*binding));
                    *binding = ColumnBinding::new(table_index, node.expressions.len() as u64 - 1);
                }
                column_count = node.expressions.len();
            }
            LogicalKind::Filter { projection_map } => {
                if !projection_map.is_empty() {
                    projection_map.push(column_count as u64 - 1);
                }
            }
            _ => {
                return Err(Error::internal(
                    "Unsupported logical operator in LateMaterialization::ConstructRHS",
                ));
            }
        }
    }
    Ok(bindings)
}

/// DuckDB's `TryLateMaterialization`.
fn try_late_materialization(optimizer: &Optimizer, op: &mut LogicalOperator) -> Result<bool> {
    // The columns the root needs, traced down through projections and filters.
    let mut references = BTreeSet::new();
    add_references(op, &mut references);
    let mut source_depths = Vec::new();
    let mut depth = 1;
    let scan_depth = loop {
        let Some(child) = chain_mut(op, depth) else {
            return Ok(false);
        };
        match child.operator_type() {
            LogicalOperatorType::LogicalGet => break depth,
            LogicalOperatorType::LogicalProjection => {
                let LogicalKind::Projection { table_index } = child.kind else {
                    return Ok(false);
                };
                source_depths.push(depth);
                if child.expressions.iter().any(Expression::is_volatile) {
                    return Ok(false);
                }
                let referenced: BTreeSet<u64> = references
                    .iter()
                    .filter(|binding| binding.table_index == table_index)
                    .map(|binding| binding.column_index)
                    .collect();
                references.clear();
                for index in referenced {
                    if let Some(expression) = child.expressions.get(index as usize) {
                        visit_column_refs(expression, &mut |column| {
                            references.insert(column.binding);
                        });
                    }
                }
            }
            LogicalOperatorType::LogicalFilter => add_references(child, &mut references),
            _ => return Ok(false),
        }
        depth += 1;
    };
    let Some(LogicalKind::Get(get)) = chain(op, scan_depth).map(|scan| &scan.kind) else {
        return Ok(false);
    };
    // Filter-only columns are already needed to pick the rows. A pushed-down
    // SYSTEM row sample would also duplicate a scan that can stop early.
    for &key in get.table_filters.filters.keys() {
        if let Some(index) = get.column_ids.iter().position(|id| id.index == key as u64) {
            references.insert(ColumnBinding::new(get.table_index, index as u64));
        }
    }
    if references.len() >= get.column_ids.len()
        || get
            .sample_options
            .as_ref()
            .is_some_and(|sample| !sample.is_percentage)
    {
        return Ok(false);
    }
    let Some(row_ids) = row_id_columns(get)? else {
        return Ok(false);
    };

    // The second scan of the table, which fetches the rows' columns (DuckDB's
    // `CreateLHSGet`). Rows were already selected by the right side.
    // Static predicates can still rule out whole row groups here.
    let mut lhs_get = get.clone();
    lhs_get.table_index = optimizer.generate_table_index();
    lhs_get.table_filters = roastedduck_storage::TableFilterSet::default();
    for (&column, filter) in &get.table_filters.filters {
        if !filter.has_dynamic_filter() {
            lhs_get.table_filters.push_filter(
                column,
                roastedduck_storage::TableFilter::Optional(Some(Box::new(filter.clone()))),
            );
        }
    }
    lhs_get.dynamic_filters = None;
    lhs_get.file_filters = roastedduck_planner::operator::FileFilterInfo::default();
    let lhs_index = lhs_get.table_index;
    let lhs_columns = lhs_get.column_ids.len();
    let lhs_row_ids: Vec<ColumnBinding> = get_or_insert_row_ids(&mut lhs_get, &row_ids)
        .into_iter()
        .map(|index| ColumnBinding::new(lhs_index, index))
        .collect();
    let lhs = LogicalOperator::new(LogicalKind::Get(lhs_get));

    // The final columns: the root projection inlined down to the second scan.
    let mut final_proj_list = Vec::new();
    if let Some(&root_depth) = source_depths.first() {
        let root =
            chain(op, root_depth).ok_or_else(|| Error::internal("late materialization: broken chain"))?;
        final_proj_list.clone_from(&root.expressions);
        for (i, _) in source_depths.iter().enumerate() {
            let next = match source_depths.get(i + 1) {
                Some(&next_depth) => chain(op, next_depth)
                    .ok_or_else(|| Error::internal("late materialization: broken chain"))?,
                None => &lhs,
            };
            for expression in &mut final_proj_list {
                replace_expression_references(next, expression)?;
            }
        }
    } else {
        for column in 0..lhs_columns {
            final_proj_list.push(get_expression(&lhs, column as u64)?);
        }
    }

    // The order to restore: the Top-N's, or the row ids'.
    let is_top_n = op.operator_type() == LogicalOperatorType::LogicalTopN;
    let mut final_orders: Vec<BoundOrderByNode> = match &op.kind {
        LogicalKind::TopN { orders, .. } => orders.clone(),
        _ => row_ids
            .iter()
            .zip(&lhs_row_ids)
            .map(|(row_id, binding)| {
                BoundOrderByNode::new(
                    OrderType::Ascending,
                    OrderByNullType::NullsLast,
                    row_id.reference(*binding),
                )
            })
            .collect(),
    };

    // The original plan, with the row id projected up to it.
    let mut rhs_row_ids = construct_rhs(op, scan_depth, &row_ids)?;
    // The final projection keeps the original top-level table index; the original chain
    // gets a new one.
    let final_index = rhs_row_ids
        .first()
        .ok_or_else(|| Error::internal("late materialization: no row ids"))?
        .table_index;
    let rhs_table_index = optimizer.generate_table_index();
    for binding in &mut rhs_row_ids {
        binding.table_index = rhs_table_index;
    }
    replace_top_level_table_index(op, rhs_table_index)?;
    if rhs_row_ids.len() != lhs_row_ids.len() {
        return Err(Error::internal("Mismatch in late materialization binding sizes"));
    }

    let original = std::mem::replace(op, LogicalOperator::new(LogicalKind::CrossProduct));
    let mut join = LogicalComparisonJoin::new(JoinType::Semi, LogicalOperatorType::LogicalComparisonJoin);
    for ((row_id, left), right) in row_ids.iter().zip(&lhs_row_ids).zip(&rhs_row_ids) {
        join.conditions.push(JoinCondition {
            left: row_id.reference(*left),
            right: row_id.reference(*right),
            comparison: ExpressionType::CompareEqual,
        });
    }
    let join =
        LogicalOperator::new(LogicalKind::ComparisonJoin(Box::new(join))).with_children(vec![lhs, original]);
    let order = |orders: Vec<BoundOrderByNode>, child: LogicalOperator| {
        LogicalOperator::new(LogicalKind::Order {
            orders,
            projection_map: Vec::new(),
        })
        .with_children(vec![child])
    };
    *op = if is_top_n {
        // Top-N orders on expressions: order after the final projection.
        let projection = LogicalOperator::projection(final_index, final_proj_list, join);
        for order in &mut final_orders {
            replace_table_references(&mut order.expression, final_index);
        }
        order(final_orders, projection)
    } else {
        // LIMIT and SAMPLE order on the row ids, which the final projection drops.
        LogicalOperator::projection(final_index, final_proj_list, order(final_orders, join))
    };
    remove_unused_columns(optimizer, op)?;
    Ok(true)
}
