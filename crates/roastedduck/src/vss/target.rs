//! Finding the index that knows the neighbors of a distance expression
//! (`HNSWIndex::TryMatchDistanceFunction` and `TryBindIndexExpression`).

use std::sync::Arc;

use roastedduck_catalog::{CatalogEntry, EntryKind, TableEntry};
use roastedduck_common::Result;
use roastedduck_execution::operators::{IndexBindIntent, bind_table_indexes_with_intent};
use roastedduck_planner::operator::LogicalGet;
use roastedduck_planner::{ClientContext, Expression, ExpressionKind};
use roastedduck_storage::DataTable;
use roastedduck_storage::index::hnsw::{HnswIndex, Metric};
use roastedduck_storage::index::{IndexEntry, IndexKeyExpressions, SecondaryIndex};
use roastedduck_types::LogicalType;

/// The index a scan or a join reads.
#[derive(Clone, Debug)]
pub(super) struct Target {
    pub entry: Arc<CatalogEntry>,
    pub table: Arc<DataTable>,
    pub index: Arc<IndexEntry>,
    pub dimensions: usize,
}

/// Loads the stored HNSW indexes of a table that no query has used yet.
pub(super) fn bind_indexes(context: &Arc<ClientContext>, entry: &Arc<CatalogEntry>) -> Result<()> {
    bind_table_indexes_with_intent(context, entry, IndexBindIntent::Read("HNSW"))
}

fn is_distance(function: &[u8], metric: Metric) -> bool {
    match metric {
        Metric::L2Squared => matches!(function, b"array_distance" | b"<->"),
        Metric::Cosine => matches!(function, b"array_cosine_distance" | b"<=>"),
        Metric::InnerProduct => matches!(function, b"array_negative_inner_product" | b"<#>"),
    }
}

/// Whether the scan reads columns of all rows, and its filters are all known now.
fn is_plain_scan(get: &LogicalGet) -> bool {
    get.function.name.as_ref() == "seq_scan"
        && get.sample_options.is_none()
        && get
            .column_ids
            .iter()
            .all(|column| column.is_row_id_column() || column.index < get.returned_types.len() as u64)
        && !get
            .dynamic_filters
            .as_ref()
            .is_some_and(|filters| filters.has_filters())
}

/// The first index of the scanned table that orders rows by `distance`, a distance between its
/// vector and another expression, which `accept` turns into what the caller needs of it.
pub(super) fn find_target<T>(
    context: &Arc<ClientContext>,
    get: &LogicalGet,
    distance: &Expression,
    mut accept: impl FnMut(&Expression) -> Result<Option<T>>,
) -> Result<Option<(Target, T)>> {
    let ExpressionKind::Function(function) = &distance.kind else {
        return Ok(None);
    };
    let [left, right] = function.children.as_slice() else {
        return Ok(None);
    };
    let Some(entry) = get.table.as_ref().filter(|_| is_plain_scan(get)) else {
        return Ok(None);
    };
    let EntryKind::Table(table) = &entry.kind else {
        return Ok(None);
    };
    let Some(storage) = &table.storage else {
        return Ok(None);
    };
    bind_indexes(context, entry)?;
    for index in storage.indexes().entries() {
        let state = index.lock();
        let Some(hnsw) = as_hnsw(state.index.as_secondary()) else {
            continue;
        };
        if !is_distance(function.function.name.as_bytes(), hnsw.metric()) {
            continue;
        }
        let vector = LogicalType::array(LogicalType::FLOAT, hnsw.dimensions() as u32);
        if left.return_type != vector || right.return_type != vector {
            continue;
        }
        for (key, other) in [(right, left), (left, right)] {
            if is_key(key, get, table, hnsw)
                && let Some(accepted) = accept(other)?
            {
                let dimensions = hnsw.dimensions();
                drop(state);
                let target = Target {
                    entry: Arc::clone(entry),
                    table: Arc::clone(storage),
                    index,
                    dimensions,
                };
                return Ok(Some((target, accepted)));
            }
        }
    }
    Ok(None)
}

pub(super) fn as_hnsw(index: Option<&dyn SecondaryIndex>) -> Option<&HnswIndex> {
    index.and_then(|index| index.as_any().downcast_ref())
}

/// Whether `expression` over the scan is what the index stores.
fn is_key(expression: &Expression, get: &LogicalGet, table: &TableEntry, index: &HnswIndex) -> bool {
    let mut key = expression.clone();
    if !read_physical_columns(&mut key, get, table) {
        return false;
    }
    match &index.spec().expressions {
        IndexKeyExpressions::Columns(_) => matches!(key.kind, ExpressionKind::Reference(reference)
            if index.spec().column_ids == [reference.index as usize]),
        IndexKeyExpressions::Custom(executor) => executor.matches_expression(&key),
    }
}

/// Makes references to the scan's columns ones to the columns of the table, as an index has them.
fn read_physical_columns(expression: &mut Expression, get: &LogicalGet, table: &TableEntry) -> bool {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        let physical = (column.binding.table_index == get.table_index && column.depth == 0)
            .then(|| get.column_ids.get(column.binding.column_index as usize))
            .flatten()
            .filter(|column| !column.is_row_id_column() && column.child_indexes.is_empty())
            .and_then(|column| table.logical_to_physical(column.index as usize));
        let Some(physical) = physical else {
            return false;
        };
        *expression = Expression::reference(
            expression.alias.clone(),
            expression.return_type.clone(),
            physical as u64,
        );
        return true;
    }
    let mut known = true;
    expression.for_each_child_mut(|child| known &= read_physical_columns(child, get, table));
    known
}
