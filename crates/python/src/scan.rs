//! `pandas_scan`: the scan of a pandas data frame or of a dict of NumPy arrays.
//!
//! The columns are bound once, with the GIL; threads then take the rows in partitions, and only a
//! column of objects needs the GIL again.

mod analyze;
mod arrow_strings;
pub mod column;
pub mod declared;
pub mod frame;
mod implied;
mod items;

use crate::engine::connection::ConnectionState;
use crate::engine::tables::function_call;
use crate::error::Result;
use crate::gil;
use column::{Column, ScanContext};
use declared::Declared;
use frame::{Frame, copy_with_names, names_of};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use roastedduck_ast::TableRef;
use roastedduck_common::Error;
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_function::{
    FunctionClient, FunctionData, ParallelTableScan, TableFunction, TableFunctionBindInput,
    TableFunctionBindOutput, TableFunctionSet, TableScanState,
};
use roastedduck_planner::context::ClientContext;
use roastedduck_planner::operator::COLUMN_IDENTIFIER_ROW_ID;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, STANDARD_VECTOR_SIZE, Vector};
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const NAME: &str = "pandas_scan";

/// How many rows a thread takes at a time.
const PARTITION_ROWS: usize = 50 * STANDARD_VECTOR_SIZE;

/// What a scan was asked to read.
pub struct FrameSource {
    /// A data frame under the names its columns are bound under, or a dict of arrays.
    data: Py<PyAny>,
    /// The caller's object. Its columns are those of `data`.
    _original: Py<PyAny>,
    declared: Vec<Option<Declared>>,
}

impl FrameSource {
    /// A data frame, whose columns have the declared types, or their own where one is INVALID or
    /// none is declared.
    pub fn of_frame(frame: &Bound<'_, PyAny>, declared: Vec<LogicalType>) -> Result<Self> {
        let names = names_of(&frame.getattr("columns")?)?;
        let declared = declared.into_iter().map(|kind| {
            (kind.id() != LogicalTypeId::Invalid).then_some(Declared {
                kind,
                implied: false,
                bits_refused: false,
            })
        });
        Ok(Self {
            data: copy_with_names(frame, &names)?.unbind(),
            _original: frame.clone().unbind(),
            declared: declared.collect(),
        })
    }

    /// The arrays taken from an object, by the names of their columns.
    pub fn of_arrays(object: &Bound<'_, PyAny>, columns: Bound<'_, PyDict>) -> Self {
        Self {
            data: columns.into_any().unbind(),
            _original: object.clone().unbind(),
            declared: Vec::new(),
        }
    }

    pub fn table(self) -> TableRef {
        function_call(NAME, Vec::new(), Arc::new(self))
    }
}

/// The columns of one bind.
struct BindData {
    frame: Frame,
    state: Arc<ConnectionState>,
    client: Arc<FunctionClient>,
    casts: Arc<CastFunctionSet>,
}

impl std::fmt::Debug for BindData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BindData")
            .field("frame", &self.frame)
            .finish_non_exhaustive()
    }
}

impl FunctionData for BindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn bind_data(data: Option<&dyn FunctionData>) -> Result<&BindData, Error> {
    data.and_then(|data| data.as_any().downcast_ref())
        .ok_or_else(|| Error::internal("pandas_scan without its bind data"))
}

pub fn functions() -> TableFunctionSet {
    let mut function = TableFunction::new(NAME, Vec::new())
        .with_bind(bind)
        .with_cardinality(|data| Some(bind_data(data).ok()?.frame.rows as u64))
        .with_scan(scan_alone);
    function.parallel_scan = Some(parallel_scan());
    function.projection_pushdown = true;
    function.projected_output = true;
    function.empty_column = true;
    function.verify_serialization = false;
    function.serialize = Some(Arc::new(|_, _, _| {
        Err(Error::not_implemented("PandasScan function cannot be serialized"))
    }));
    let mut functions = TableFunctionSet::new(NAME);
    functions.add(function);
    functions
}

/// How many cells of a column of objects decide its type.
pub fn sample_size(client: &FunctionClient) -> Result<usize, Error> {
    let settings = client
        .settings()
        .ok_or_else(|| Error::internal("a scan bound without the settings of its connection"))?;
    let rows = settings.current_setting("pandas_analyze_sample")?;
    Ok(rows
        .as_i128()
        .and_then(|rows| usize::try_from(rows).ok())
        .unwrap_or(0))
}

fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput, Error> {
    let source = input
        .bind_info
        .and_then(|info| info.downcast_ref::<FrameSource>())
        .ok_or_else(|| Error::binder("pandas_scan requires a dataframe bind input"))?;
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("pandas_scan bound without a client"))?;
    let client = Arc::clone(&context.function_client);
    let state = ConnectionState::of(&client);
    let sample_size = sample_size(&client)?;
    let frame = gil::enter(Some(&state), |py| {
        let data = source.data.bind(py);
        if data.is_instance_of::<PyDict>() {
            Frame::of_arrays(data, sample_size)
        } else {
            Frame::of_pandas(data, source.declared.clone(), &[], sample_size)
        }
    })?;
    Ok(TableFunctionBindOutput {
        return_types: frame.types(),
        names: frame.names(),
        bind_data: Some(Arc::new(BindData {
            frame,
            state,
            client,
            casts: Arc::clone(&context.casts),
        })),
    })
}

fn column_of(data: &BindData, id: u64) -> Option<&Column> {
    data.frame.columns.get(usize::try_from(id).ok()?)
}

/// The type of a column the frame does not have: its row numbers, or the one a scan of no column
/// reads.
fn virtual_type(id: u64) -> LogicalType {
    if id == COLUMN_IDENTIFIER_ROW_ID {
        LogicalType::BIGINT
    } else {
        LogicalType::BOOLEAN
    }
}

/// The partitions of one execution.
struct GlobalState {
    next_row: AtomicUsize,
    rows: usize,
    rows_read: AtomicU64,
    max_threads: usize,
}

#[derive(Default)]
struct LocalState {
    next_row: usize,
    end: usize,
    batch_index: u64,
}

impl GlobalState {
    fn new(data: &BindData) -> Self {
        let rows = data.frame.rows;
        // The engine uses as many threads as it has.
        let verify = data
            .client
            .settings()
            .is_some_and(|settings| settings.verify_parallelism());
        Self {
            next_row: AtomicUsize::new(0),
            rows,
            rows_read: AtomicU64::new(0),
            max_threads: if verify {
                usize::MAX
            } else {
                rows / PARTITION_ROWS + 1
            },
        }
    }

    /// Gives a thread its next rows; false when there are none left.
    fn claim(&self, local: &mut LocalState) -> bool {
        let start = self.next_row.fetch_add(PARTITION_ROWS, Ordering::Relaxed);
        if start >= self.rows {
            return false;
        }
        local.next_row = start;
        local.end = (start + PARTITION_ROWS).min(self.rows);
        local.batch_index = (start / PARTITION_ROWS) as u64;
        true
    }
}

fn parallel_scan() -> ParallelTableScan {
    let missing = || Error::internal("pandas_scan without its state");
    ParallelTableScan {
        init_global: Arc::new(|data, _, _, _| Ok(Arc::new(GlobalState::new(bind_data(data)?)))),
        init_local: Arc::new(|_| Ok(Box::new(LocalState::default()))),
        scan: Arc::new(move |data, column_ids, global, local, output| {
            let global = global.downcast_ref().ok_or_else(missing)?;
            let local = local.downcast_mut().ok_or_else(missing)?;
            scan(bind_data(data)?, column_ids, global, local, output)
        }),
        max_threads: Arc::new(|global| {
            global
                .downcast_ref::<GlobalState>()
                .map_or(1, |global| global.max_threads)
        }),
        batch_index: Arc::new(|_, local| {
            local
                .downcast_ref::<LocalState>()
                .map_or(0, |local| local.batch_index)
        }),
        partition_data: None,
        dynamic_to_string: None,
        metrics: None,
    }
}

/// The scan for a caller that runs it on one thread.
fn scan_alone(
    data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    state: &mut TableScanState,
    output: &mut DataChunk,
) -> Result<bool, Error> {
    let data = bind_data(data)?;
    let (global, local) = state
        .local
        .get_or_insert_with(|| Box::new((GlobalState::new(data), LocalState::default())))
        .downcast_mut::<(GlobalState, LocalState)>()
        .ok_or_else(|| Error::internal("pandas_scan without its state"))?;
    let more = scan(data, column_ids, global, local, output)?;
    state.progress = Some((global.rows_read.load(Ordering::Relaxed), global.rows as u64));
    Ok(more)
}

fn scan(
    data: &BindData,
    column_ids: &[u64],
    global: &GlobalState,
    local: &mut LocalState,
    output: &mut DataChunk,
) -> Result<bool, Error> {
    if local.next_row >= local.end && !global.claim(local) {
        let types = column_ids.iter().map(|&id| match column_of(data, id) {
            Some(column) => column.kind.clone(),
            None => virtual_type(id),
        });
        *output = DataChunk::new(types.map(Vector::constant_null).collect(), 0);
        return Ok(false);
    }
    let start = local.next_row;
    let count = (local.end - start).min(STANDARD_VECTOR_SIZE);
    let context = ScanContext {
        state: &data.state,
        casts: &data.casts,
    };
    let vectors = column_ids
        .iter()
        .map(|&id| match column_of(data, id) {
            Some(column) => column.scan(&context, start, count),
            None if id == COLUMN_IDENTIFIER_ROW_ID => Ok(Vector::sequence_with_count(
                LogicalType::BIGINT,
                start as i64,
                1,
                count,
            )),
            None => Ok(Vector::constant_null(virtual_type(id))),
        })
        .collect::<Result<Vec<_>, _>>()?;
    *output = DataChunk::new(vectors, count);
    local.next_row += count;
    global.rows_read.fetch_add(count as u64, Ordering::Relaxed);
    Ok(true)
}
