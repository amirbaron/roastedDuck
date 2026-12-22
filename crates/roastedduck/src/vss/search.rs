//! Nearest-neighbor searches as a transaction sees the table.
//!
//! The graph has the committed rows, also those that the transaction does not see. The rows that
//! the transaction added are not in it, and are compared one by one.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_planner::ClientContext;
use roastedduck_storage::MAX_ROW_ID;
use roastedduck_storage::checkpoint_lock::SharedCheckpointGuard;
use roastedduck_storage::index::hnsw::{HnswSearcher, Metric, Neighbor, vectors};
use roastedduck_storage::index::{SecondaryIndex, SecondaryIndexSpec};
use roastedduck_storage::table::{StorageIndex, TableScanState};
use roastedduck_types::{DataChunk, SelectionVector, Vector};

use super::row_set::RowSet;
use super::target::{Target, as_hnsw};

pub(super) const ADDED_ROWS: &str = "Exact scan of transaction-local rows";
pub(super) const STALE_INDEX: &str = "Exact scan (index replaced or dropped)";

fn ef_search(context: &ClientContext) -> Option<usize> {
    let settings = context.function_client.settings()?;
    let value = settings.current_setting("hnsw_ef_search").ok()?.as_i64()?;
    usize::try_from(value).ok().filter(|&value| value > 0)
}

#[derive(Debug)]
pub(super) struct Search {
    context: Arc<ClientContext>,
    target: Target,
    spec: SecondaryIndexSpec,
    metric: Metric,
    /// The setting `hnsw_ef_search`.
    expansion: Option<usize>,
    /// `None` if the index was dropped since the query was planned.
    graph: Option<HnswSearcher>,
    /// The rows that a filter accepts.
    allowed: Option<RowSet>,
    /// The rows that the transaction sees, once a search has found others.
    visible: Option<RowSet>,
    /// Row identifiers stay valid until the rows are fetched.
    _vacuum_guard: Option<SharedCheckpointGuard>,
}

impl Search {
    pub fn new(context: Arc<ClientContext>, target: Target, allowed: Option<RowSet>) -> Result<Self> {
        let vacuum_guard = target.table.io().index_scan_vacuum_guard();
        let (spec, metric, searcher) = {
            let state = target.index.lock();
            let index = as_hnsw(state.index.as_secondary())
                .ok_or_else(|| Error::internal("an HNSW search reads another type of index"))?;
            (index.spec().clone(), index.metric(), index.searcher())
        };
        // A dropped index leaves the list before it loses its graph.
        let is_current = target
            .table
            .indexes()
            .find_id(target.index.id())
            .is_some_and(|current| Arc::ptr_eq(&current, &target.index));
        Ok(Self {
            expansion: ef_search(&context),
            context,
            target,
            spec,
            metric,
            graph: is_current.then_some(searcher),
            allowed,
            visible: None,
            _vacuum_guard: vacuum_guard,
        })
    }

    fn has_added_rows(&self) -> bool {
        self.context
            .transaction
            .local_storage()
            .storage(&self.target.table)
            .is_some()
    }

    /// How the search differs from a traversal of the graph.
    pub fn exact_part(&self) -> Option<&'static str> {
        if self.graph.is_none() {
            return Some(STALE_INDEX);
        }
        self.has_added_rows().then_some(ADDED_ROWS)
    }

    /// The rows nearest to each query, nearest first.
    pub fn nearest(&mut self, queries: &[&[f32]], limit: usize) -> Result<Vec<Vec<i64>>> {
        let mut found = match self.graph.clone() {
            Some(graph) => self.traverse(&graph, queries, limit)?,
            None => vec![Vec::new(); queries.len()],
        };
        if self.graph.is_none() || self.has_added_rows() {
            for (found, compared) in found.iter_mut().zip(self.compare(queries, limit)?) {
                found.extend(compared);
                found.sort_by(|left, right| left.distance.total_cmp(&right.distance));
                found.truncate(limit);
            }
        }
        let rows = |found: Vec<Neighbor>| found.into_iter().map(|neighbor| neighbor.key).collect();
        Ok(found.into_iter().map(rows).collect())
    }

    fn traverse(
        &mut self,
        graph: &HnswSearcher,
        queries: &[&[f32]],
        limit: usize,
    ) -> Result<Vec<Vec<Neighbor>>> {
        let search = |rows: Option<&RowSet>| {
            queries
                .iter()
                .map(|query| {
                    graph.search(query, limit, self.expansion, |row| {
                        rows.is_none_or(|rows| rows.contains(row))
                    })
                })
                .collect::<Result<Vec<_>>>()
        };
        if let Some(rows) = self.allowed.as_ref().or(self.visible.as_ref()) {
            return search(Some(rows));
        }
        let found = search(None)?;
        if self.sees_all(&found)? {
            return Ok(found);
        }
        // Rows of other transactions took the places of rows that this one sees.
        let visible = RowSet::scan(&self.context, &self.target.table, &[], None, None)?;
        let found = search(Some(&visible));
        self.visible = Some(visible);
        found
    }

    fn sees_all(&self, found: &[Vec<Neighbor>]) -> Result<bool> {
        let rows: Vec<i64> = found.iter().flatten().map(|neighbor| neighbor.key).collect();
        let mut chunk = DataChunk::default();
        for rows in rows.chunks(STANDARD_VECTOR_SIZE) {
            self.fetch(&[StorageIndex::row_id()], rows, &mut chunk)?;
            if chunk.len() < rows.len() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The nearest of the rows that the graph does not have.
    fn compare(&self, queries: &[&[f32]], limit: usize) -> Result<Vec<Vec<Neighbor>>> {
        let table = &self.target.table;
        let transaction = &self.context.transaction;
        let mut columns: Vec<StorageIndex> = self
            .spec
            .column_ids
            .iter()
            .copied()
            .map(StorageIndex::from)
            .collect();
        let row_id = columns.len();
        columns.push(StorageIndex::row_id());
        let mut state = TableScanState::default();
        if self.graph.is_some() {
            table.initialize_local_scan(transaction, &mut state, columns, None)?;
        } else {
            table.initialize_scan(transaction, &mut state, columns, None)?;
        }
        let unread: Vec<Vector> = table.types().into_iter().map(Vector::constant_null).collect();
        let mut nearest: Vec<BinaryHeap<Farthest>> = queries.iter().map(|_| BinaryHeap::new()).collect();
        let mut chunk = DataChunk::default();
        loop {
            table.scan(transaction, &mut chunk, &mut state)?;
            if chunk.is_empty() {
                break;
            }
            let mut columns = unread.clone();
            for (position, &column) in self.spec.column_ids.iter().enumerate() {
                columns[column] = chunk.column(position).clone();
            }
            let keys = self
                .spec
                .execute_expressions(&DataChunk::new(columns, chunk.len()))?;
            let ids = chunk.column(row_id).flattened(chunk.len());
            let ids = ids.values::<i64>();
            vectors(
                keys.column(0),
                chunk.len(),
                self.target.dimensions,
                &mut |row, vector| {
                    let key = ids[row];
                    if self.allowed.as_ref().is_some_and(|rows| !rows.contains(key)) {
                        return;
                    }
                    for (query, nearest) in queries.iter().zip(&mut nearest) {
                        let distance = self.metric.distance(query, vector);
                        nearest.push(Farthest(Neighbor { key, distance }));
                        if nearest.len() > limit {
                            nearest.pop();
                        }
                    }
                },
            )?;
        }
        let sorted = |nearest: BinaryHeap<Farthest>| {
            let sorted = nearest.into_sorted_vec();
            sorted.into_iter().map(|Farthest(neighbor)| neighbor).collect()
        };
        Ok(nearest.into_iter().map(sorted).collect())
    }

    /// Reads rows that a search returned, in their order. At most one vector of them.
    pub fn fetch(&self, columns: &[StorageIndex], rows: &[i64], output: &mut DataChunk) -> Result<()> {
        let table = &self.target.table;
        table.fetch(&self.context.transaction, output, columns, rows)?;
        // The rows of the table come before the added ones.
        let is_added = |row: i64| row as u64 >= MAX_ROW_ID;
        if output.len() == rows.len() && !rows.is_sorted_by_key(|&row| is_added(row)) {
            let mut next = [0, rows.iter().filter(|&&row| !is_added(row)).count() as u32];
            let order: Vec<u32> = rows
                .iter()
                .map(|&row| {
                    let position = &mut next[usize::from(is_added(row))];
                    *position += 1;
                    *position - 1
                })
                .collect();
            let order = SelectionVector::new(order);
            output.set_columns(Vector::slice_all(output.columns(), &order), rows.len());
        }
        Ok(())
    }
}

/// The farthest neighbor, and of equal ones the latest row, is the greatest.
#[derive(Debug)]
struct Farthest(Neighbor);

impl Ord for Farthest {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .distance
            .total_cmp(&other.0.distance)
            .then(self.0.key.cmp(&other.0.key))
    }
}

impl PartialOrd for Farthest {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Farthest {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Farthest {}
