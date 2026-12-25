//! `HNSW_INDEX_JOIN`: for each outer row, the nearest rows of the indexed table
//! (`PhysicalHNSWIndexJoin`).

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE, byte_format};
use roastedduck_function::{FunctionClient, FunctionData, InOutResult, TableFunction, TableScanState};
use roastedduck_storage::TableFilterSet;
use roastedduck_storage::index::hnsw::coordinates;
use roastedduck_storage::table::StorageIndex;
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, Vector};

use crate::vss::catalog::current_context;
use crate::vss::row_set::RowSet;
use crate::vss::search::Search;
use crate::vss::target::Target;

#[derive(Debug)]
pub(super) struct JoinData {
    pub target: Target,
    pub limit: usize,
    /// The columns of the indexed table that the query reads.
    pub columns: Vec<StorageIndex>,
    /// The conditions on the indexed table, by position in `filtered`.
    pub filters: Option<TableFilterSet>,
    pub filtered: Vec<StorageIndex>,
    /// The column of the outer rows with the vectors.
    pub vector: usize,
    /// An outer row without neighbors stays, with NULLs.
    pub is_left: bool,
    pub client: Arc<FunctionClient>,
}

impl FunctionData for JoinData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn data(bind: Option<&dyn FunctionData>) -> Result<&JoinData> {
    bind.and_then(|bind| bind.as_any().downcast_ref())
        .ok_or_else(|| Error::internal("HNSW join without optimizer bind data"))
}

#[derive(Debug)]
struct JoinState {
    search: Search,
    /// The outer rows of the chunk that are done.
    done: usize,
}

impl JoinState {
    fn new(data: &JoinData) -> Result<Self> {
        let context = current_context(&data.client)?;
        let table = &data.target.table;
        let filters = data.filters.as_ref();
        let allowed = filters
            .map(|filters| RowSet::scan(&context, table, &data.filtered, Some(filters), None))
            .transpose()?;
        Ok(Self {
            search: Search::new(context, data.target.clone(), allowed)?,
            done: 0,
        })
    }
}

fn execute(
    bind: Option<&dyn FunctionData>,
    scan: &mut TableScanState,
    input: &DataChunk,
    output: &mut DataChunk,
) -> Result<InOutResult> {
    let data = data(bind)?;
    if scan.local.is_none() {
        scan.local = Some(Box::new(JoinState::new(data)?));
    }
    let state = scan
        .local
        .as_mut()
        .and_then(|state| state.downcast_mut::<JoinState>())
        .ok_or_else(|| Error::internal("HNSW join lost its state"))?;
    let start = state.done;
    let batch = (STANDARD_VECTOR_SIZE / data.limit).min(input.len() - start);
    let dimensions = data.target.dimensions;
    let rows: Vec<u32> = (start as u32..).take(batch).collect();
    let rows = SelectionVector::new(rows);
    // Without a vector all distances are NULL and any rows are the nearest: those of its slot.
    let vectors = coordinates(&input.column(data.vector).slice(&rows), batch, dimensions)?;
    let vectors = vectors.values::<f32>().chunks_exact(dimensions).take(batch);
    let nearest = state.search.nearest(&vectors.collect::<Vec<_>>(), data.limit)?;
    let rows = nearest.concat();
    let mut inner = DataChunk::default();
    state.search.fetch(&data.columns, &rows, &mut inner)?;
    if inner.len() != rows.len() {
        return Err(Error::internal(
            "HNSW join lost rows between its search and their fetch",
        ));
    }
    *output = join(start, &nearest, inner, input, data.is_left);
    state.done += batch;
    if state.done < input.len() {
        return Ok(InOutResult::HaveMoreOutput);
    }
    state.done = 0;
    Ok(InOutResult::NeedMoreInput)
}

/// Puts the outer rows from `start` on next to their neighbors, which `inner` has one after the
/// other, and the numbers of the neighbors between them.
fn join(start: usize, nearest: &[Vec<i64>], inner: DataChunk, input: &DataChunk, is_left: bool) -> DataChunk {
    let is_padded = is_left && nearest.iter().any(Vec::is_empty);
    let count = if is_padded {
        nearest.iter().map(|rows| rows.len().max(1)).sum()
    } else {
        inner.len()
    };
    let mut outer = Vec::with_capacity(count);
    let mut neighbors = Vec::with_capacity(count);
    let mut numbers = Vector::flat(LogicalType::BIGINT, count.max(1));
    let mut next = 0;
    for (rows, row) in nearest.iter().zip(start as u32..) {
        for number in 1..=rows.len() as i64 {
            numbers.values_mut::<i64>()[outer.len()] = number;
            outer.push(row);
            neighbors.push(next);
            next += 1;
        }
        if rows.is_empty() && is_padded {
            numbers.set_null(outer.len());
            outer.push(row);
            neighbors.push(inner.len() as u32);
        }
    }
    let mut columns = inner.into_columns();
    if is_padded {
        // The row after the last one is for those without neighbors.
        for column in &mut columns {
            column.set_null(next as usize);
        }
        columns = Vector::slice_all(&columns, &SelectionVector::new(neighbors));
    }
    columns.push(numbers);
    columns.extend(Vector::slice_all(input.columns(), &SelectionVector::new(outer)));
    DataChunk::new(columns, count)
}

fn exact_part(scan: &TableScanState) -> Option<&'static str> {
    let state = scan.local.as_ref()?.downcast_ref::<JoinState>()?;
    state.search.exact_part()
}

pub(super) fn join_function() -> TableFunction {
    let mut function = TableFunction::new("hnsw_index_join", Vec::new()).with_in_out(execute);
    function.in_out = true;
    function.static_explain = Some(Arc::new(|bind| {
        data(bind).map_or_else(
            |_| Vec::new(),
            |data| {
                vec![
                    ("table".into(), data.target.entry.name().into()),
                    ("index".into(), data.target.index.name().clone()),
                    ("limit".into(), byte_format!("{}", data.limit)),
                ]
            },
        )
    }));
    function.in_out_explain = Some(Arc::new(|scan| {
        let exact = exact_part(scan);
        exact
            .map(|part| ("Execution".into(), part.into()))
            .into_iter()
            .collect()
    }));
    function
}
