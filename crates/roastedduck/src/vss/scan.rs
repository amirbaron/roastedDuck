//! `hnsw_index_scan`: the rows nearest to a constant vector (`HNSWIndexScanFunction`).

use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use roastedduck_catalog::{CatalogEntry, EntryKind};
use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::{FunctionClient, FunctionData, ParallelTableScan, TableFunction};
use roastedduck_storage::TableFilterSet;
use roastedduck_storage::table::StorageIndex;
use roastedduck_types::ColumnIndex;

use super::catalog::current_context;
use super::row_set::{AllowedValues, RowSet};
use super::search::Search;
use super::target::Target;

/// The values of `column IN (...)`, as hashes.
#[derive(Clone, Debug)]
pub(super) struct ConstantIn {
    pub column: ColumnIndex,
    pub hashes: HashSet<u64>,
}

#[derive(Clone, Debug)]
pub(super) struct ScanData {
    pub target: Target,
    pub query: Vec<f32>,
    pub limit: usize,
    /// Whether conditions choose the rows of the search. If not, the plan checks them afterwards.
    pub prefilter: bool,
    pub constant_in: Option<Arc<ConstantIn>>,
    pub filters: Option<TableFilterSet>,
    pub client: Arc<FunctionClient>,
    /// What the planner expects: DuckDB estimates `ORDER BY` with the size of the table.
    pub cardinality: u64,
}

impl FunctionData for ScanData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn data(bind: Option<&dyn FunctionData>) -> Result<&ScanData> {
    bind.and_then(|bind| bind.as_any().downcast_ref())
        .ok_or_else(|| Error::internal("HNSW scan without optimizer bind data"))
}

#[derive(Debug)]
struct ScanState {
    search: Search,
    columns: Vec<StorageIndex>,
    rows: Vec<i64>,
    position: AtomicUsize,
}

/// Where the table stores the columns of a scan.
pub(super) fn storage_columns(entry: &CatalogEntry, columns: &[ColumnIndex]) -> Result<Vec<StorageIndex>> {
    let EntryKind::Table(table) = &entry.kind else {
        return Err(Error::internal("an HNSW index of something that is not a table"));
    };
    columns
        .iter()
        .map(|column| {
            if column.is_row_id_column() {
                return Ok(StorageIndex::row_id());
            }
            let physical = table
                .logical_to_physical(column.index as usize)
                .ok_or_else(|| Error::internal("HNSW scan of a generated column"))?;
            Ok(StorageIndex::from_column_index(column, physical as u64))
        })
        .collect()
}

fn initialize(bind: Option<&dyn FunctionData>, columns: &[ColumnIndex]) -> Result<ScanState> {
    let bind = data(bind)?;
    let context = current_context(&bind.client)?;
    let storage_columns = storage_columns(&bind.target.entry, columns)?;
    let filters = bind.filters.as_ref().filter(|filters| !filters.is_empty());
    let values = bind.constant_in.as_ref().map(|constant_in| {
        let column = columns
            .iter()
            .position(|column| *column == constant_in.column)
            .ok_or_else(|| {
                Error::internal("HNSW constant IN filter column is missing from the scan projection")
            })?;
        Ok::<_, Error>(AllowedValues {
            column,
            hashes: &constant_in.hashes,
        })
    });
    let values = values.transpose()?;
    let allowed = (filters.is_some() || values.is_some())
        .then(|| RowSet::scan(&context, &bind.target.table, &storage_columns, filters, values))
        .transpose()?;
    let mut search = Search::new(context, bind.target.clone(), allowed)?;
    let rows = search
        .nearest(&[&bind.query], bind.limit)?
        .pop()
        .unwrap_or_default();
    Ok(ScanState {
        search,
        columns: storage_columns,
        rows,
        position: AtomicUsize::new(0),
    })
}

/// Only the optimizer makes such a scan, so there is no `bind`.
pub(super) fn scan_function() -> TableFunction {
    let mut function = TableFunction::new("hnsw_index_scan", Vec::new());
    function.static_explain = Some(Arc::new(|bind| {
        data(bind).map_or_else(
            |_| Vec::new(),
            |bind| {
                vec![
                    ("Table".into(), bind.target.entry.name().into()),
                    ("HNSW Index".into(), bind.target.index.name().clone()),
                ]
            },
        )
    }));
    function.projection_pushdown = true;
    function.projected_output = true;
    function.filter_pushdown = true;
    function.pushdown_filters = Some(Arc::new(|bind, _, filters| {
        let filters = filters
            .downcast_ref::<TableFilterSet>()
            .ok_or_else(|| Error::internal("the filters of an HNSW scan have the wrong type"))?;
        let bind = data(Some(bind))?;
        Ok(Arc::new(ScanData {
            filters: bind.prefilter.then(|| filters.clone()),
            ..bind.clone()
        }))
    }));
    function.cardinality = Some(Arc::new(|bind| data(bind).ok().map(|bind| bind.cardinality)));
    function.parallel_scan = Some(ParallelTableScan {
        init_global: Arc::new(|bind, _, columns, _| Ok(Arc::new(initialize(bind, columns)?))),
        init_local: Arc::new(|_| Ok(Box::new(0_u64))),
        scan: Arc::new(|_, _, global, local, output| {
            let state = global
                .downcast_ref::<ScanState>()
                .ok_or_else(|| Error::internal("HNSW scan lost its state"))?;
            let batch = local
                .downcast_mut::<u64>()
                .ok_or_else(|| Error::internal("HNSW scan lost its batch"))?;
            let start = state.position.fetch_add(STANDARD_VECTOR_SIZE, Ordering::Relaxed);
            let Some(rows) = state.rows.get(start..).filter(|rows| !rows.is_empty()) else {
                return Ok(false);
            };
            *batch = (start / STANDARD_VECTOR_SIZE) as u64;
            let rows = &rows[..rows.len().min(STANDARD_VECTOR_SIZE)];
            state.search.fetch(&state.columns, rows, output)?;
            Ok(true)
        }),
        max_threads: Arc::new(|_| 1),
        batch_index: Arc::new(|_, local| local.downcast_ref().copied().unwrap_or(0)),
        partition_data: None,
        dynamic_to_string: Some(Arc::new(|_, global| {
            let state = global.downcast_ref::<ScanState>();
            let exact = state.and_then(|state| state.search.exact_part());
            exact
                .map(|part| ("Execution".into(), part.into()))
                .into_iter()
                .collect()
        })),
        metrics: None,
    });
    function
}
