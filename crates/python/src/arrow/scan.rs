//! `python_arrow_scan`: the scan of a source of Arrow data.
//!
//! The source is asked for the columns and told the filters it accepted at bind time. Its stream is
//! only borrowed until everything it declares was checked, so a scan that is refused before its first
//! row leaves a source that can be read once readable. Threads take the batches in turn, in ranges.

use super::filter_nodes;
use super::predicate::{PredicateColumns, translate};
use super::single_use::ConsumedMark;
use super::source::{
    ArrowSource, Exported, ExportedData, SourceStream, column_names, held_stream, resolve, take_array,
    take_schema, wrap_array, wrap_schema,
};
use super::source_call::{ReleaseRoute, route_release};
use crate::engine::connection::{CallbackScope, ConnectionState};
use crate::engine::tables::function_call;
use crate::error::{Result, explained, invalid_input};
use crate::gil;
use pyo3::prelude::*;
use roastedduck_arrow::ffi::{ArrowArrayWrapper, ArrowSchemaWrapper};
use roastedduck_arrow::{ArrowBatchImporter, ArrowTableSchema};
use roastedduck_ast::TableRef;
use roastedduck_common::{ByteString, Error};
use roastedduck_function::{
    FunctionClient, FunctionData, ParallelScanGlobal, ParallelScanLocal, ParallelTableScan, TableFunction,
    TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet, TableScanState,
};
use roastedduck_planner::context::ClientContext;
use roastedduck_planner::expression::Expression;
use roastedduck_types::{DataChunk, LogicalType, STANDARD_VECTOR_SIZE, Vector};
use std::any::Any;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

const NAME: &str = "python_arrow_scan";

/// The engine uses as many threads as it has, so a large limit asks for all of them.
const STREAM_THREADS: usize = 1024;

/// A batch is handed out in ranges of this many rows; the last one takes a shorter remainder too.
const RANGE_ROWS: usize = 122_880;

/// A filter the source promised to apply, and its text for the plan.
#[derive(Clone)]
struct Accepted {
    node: Arc<Py<PyAny>>,
    text: String,
}

/// What one bind of the scan knows. Plans copy it, so nothing of one execution is in it.
#[derive(Clone)]
struct BindData {
    source: Arc<ArrowSource>,
    state: Arc<ConnectionState>,
    client: Arc<FunctionClient>,
    /// The Arrow names of the columns, which can be empty or repeated.
    raw_names: Vec<ByteString>,
    /// The names the scan has them under.
    names: Vec<ByteString>,
    types: Vec<LogicalType>,
    columns: PredicateColumns,
    rows: Option<u64>,
    accepted: Vec<Accepted>,
}

impl std::fmt::Debug for BindData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BindData")
            .field("names", &self.names)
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
        .ok_or_else(|| Error::internal("python_arrow_scan without its bind data"))
}

pub fn table_of(source: ArrowSource) -> TableRef {
    function_call(NAME, Vec::new(), Arc::new(Arc::new(source)))
}

pub fn functions() -> Vec<TableFunctionSet> {
    [scan_function(), super::probe::function()]
        .into_iter()
        .map(|function| {
            let mut set = TableFunctionSet::new(Arc::clone(&function.name));
            set.add(function);
            set
        })
        .collect()
}

fn scan_function() -> TableFunction {
    let mut function = TableFunction::new(NAME, Vec::new())
        .with_bind(bind)
        // An estimate: an object can grow in place after the bind.
        .with_cardinality(|data| bind_data(data).ok()?.rows)
        .with_scan(scan_alone);
    function.parallel_scan = Some(parallel_scan());
    function.projection_pushdown = true;
    function.projected_output = true;
    function.pushdown_complex_filter = Some(Arc::new(|data, column_ids, filters| {
        let filters = filters
            .downcast_mut::<Vec<Expression>>()
            .ok_or_else(|| Error::internal("python_arrow_scan offered something else than filters"))?;
        offer_filters(bind_data(Some(data))?, column_ids, filters)
    }));
    function.static_explain = Some(Arc::new(explain));
    function.verify_serialization = false;
    function
}

fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput, Error> {
    let source = input
        .bind_info
        .and_then(|info| info.downcast_ref::<Arc<ArrowSource>>())
        .ok_or_else(|| Error::binder("python_arrow_scan requires a Python Arrow source bind input"))?;
    let client = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .map(|context| Arc::clone(&context.function_client))
        .ok_or_else(|| Error::internal("python_arrow_scan bound without a client"))?;
    let state = ConnectionState::of(&client);
    let (schema, rows) = gil::enter_continuing(Some(&state), false, |py, admitted_during_exit| {
        Ok((source.schema(py, admitted_during_exit)?, source.rows(py)?))
    })?;
    let arrow_schema = &schema.schema.arrow_schema;
    let table = resolve(arrow_schema)?;
    let types = table.types().to_vec();
    if types.is_empty() {
        return Err(Error::invalid_input(
            "Provided table/dataframe must have at least one column",
        ));
    }
    // SAFETY: the schema of a producer that follows the C data interface.
    let raw_names = unsafe { column_names(arrow_schema) };
    let names: Vec<_> = table
        .names()
        .iter()
        .zip(&raw_names)
        // Plain values have no column name of their own; the engine would say v0.
        .map(|(name, raw)| {
            if schema.wrapped && raw.is_empty() {
                "value".into()
            } else {
                name.clone()
            }
        })
        .collect();
    Ok(TableFunctionBindOutput {
        return_types: types.clone(),
        names: names.clone(),
        bind_data: Some(Arc::new(BindData {
            columns: PredicateColumns::of_schema(arrow_schema, &types),
            source: Arc::clone(source),
            state,
            client,
            raw_names,
            names,
            types,
            rows,
            accepted: Vec::new(),
        })),
    })
}

/// Offers each filter the nodes carry exactly to the source. One it accepts leaves the plan, so only
/// the answer True accepts.
fn offer_filters(
    data: &BindData,
    column_ids: &[u64],
    filters: &mut Vec<Expression>,
) -> Result<Option<Arc<dyn FunctionData>>, Error> {
    if filters.is_empty() {
        return Ok(None);
    }
    let accepted = gil::enter(Some(&data.state), |py| {
        let what = || format!("offering a filter to {} failed", data.source.subject("source"));
        explained(py, what, || {
            let source = data.source.object.bind(py);
            let mut accepted = Vec::new();
            let mut kept = Vec::new();
            for filter in filters.drain(..) {
                let node = translate(py, &filter, &data.columns, column_ids)?;
                let taken = match &node {
                    Some(node) => source
                        .call_method1("accepts", (node,))?
                        .cast::<pyo3::types::PyBool>()
                        .is_ok_and(pyo3::types::PyBoolMethods::is_true),
                    None => false,
                };
                match node {
                    Some(node) if taken => accepted.push(Accepted {
                        text: filter_nodes(py)?
                            .getattr("fragment")?
                            .call1((&node,))?
                            .extract()?,
                        node: Arc::new(node.unbind()),
                    }),
                    _ => kept.push(filter),
                }
            }
            *filters = kept;
            Ok(accepted)
        })
    })?;
    if accepted.is_empty() {
        return Ok(None);
    }
    let mut data = data.clone();
    data.accepted.extend(accepted);
    Ok(Some(Arc::new(data)))
}

fn explain(data: Option<&dyn FunctionData>) -> Vec<(ByteString, ByteString)> {
    let mut lines = vec![("Function".into(), "PYTHON_ARROW_SCAN".into())];
    if let Ok(data) = bind_data(data)
        && !data.accepted.is_empty()
    {
        let filters: Vec<_> = data.accepted.iter().map(|filter| filter.text.as_str()).collect();
        lines.push(("Filters".into(), filters.join("\n").into()));
    }
    lines
}

/// One execution of the scan, shared by its threads.
struct GlobalState {
    source: Arc<ArrowSource>,
    state: Arc<ConnectionState>,
    schema: Arc<ArrowTableSchema>,
    /// The column of the stream that each output column reads.
    picks: Vec<usize>,
    /// Whether the arrays are plain values, each read as a batch of one column.
    wrap: bool,
    max_threads: usize,
    range_rows: usize,
    started_during_exit: bool,
    pull: Mutex<Pull>,
}

enum Batches {
    Stream(SourceStream),
    Single(Arc<ArrowArrayWrapper>),
    Exhausted,
}

/// What threads take ranges from, one at a time.
struct Pull {
    batches: Batches,
    /// The stream after its last batch: its producer sees the release when the scan goes.
    drained: Option<SourceStream>,
    /// The batch whose ranges are being handed out.
    current: Option<Arc<ArrowArrayWrapper>>,
    next_row: usize,
    next_index: u64,
}

/// A range of rows for one thread.
struct Claimed {
    batch: Arc<ArrowArrayWrapper>,
    rows: Range<usize>,
    /// Whether it ends the batch.
    last: bool,
    index: u64,
}

struct LocalState {
    importer: ArrowBatchImporter,
    batch_index: u64,
}

fn parallel_scan() -> ParallelTableScan {
    ParallelTableScan {
        init_global: Arc::new(|data, column_ids, _, _| {
            Ok(Arc::new(GlobalState::open(bind_data(data)?, column_ids)?))
        }),
        init_local: Arc::new(|global| Ok(Box::new(global_state(global)?.local()))),
        scan: Arc::new(|_, _, global, local, output| {
            scan(global_state(global)?, local_state(local)?, output)
        }),
        max_threads: Arc::new(|global| global_state(global).map_or(1, |global| global.max_threads)),
        // A thread claims rising indexes from one counter, as the engine requires.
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

fn global_state(global: &ParallelScanGlobal) -> Result<&GlobalState, Error> {
    global
        .downcast_ref()
        .ok_or_else(|| Error::internal("python_arrow_scan without its global state"))
}

fn local_state(local: &mut ParallelScanLocal) -> Result<&mut LocalState, Error> {
    local
        .downcast_mut()
        .ok_or_else(|| Error::internal("python_arrow_scan without its local state"))
}

/// The scan for a caller that runs it on one thread.
fn scan_alone(
    data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    state: &mut TableScanState,
    output: &mut DataChunk,
) -> Result<bool, Error> {
    if state.local.is_none() {
        let global = GlobalState::open(bind_data(data)?, column_ids)?;
        let local = global.local();
        state.local = Some(Box::new((global, local)));
    }
    let (global, local) = state
        .local
        .as_mut()
        .and_then(|state| state.downcast_mut::<(GlobalState, LocalState)>())
        .ok_or_else(|| Error::internal("python_arrow_scan without its state"))?;
    scan(global, local, output)
}

impl GlobalState {
    /// Asks the source for its data and checks it against what was declared, by width, names and
    /// types: the scan reads columns by position, so a mismatch is refused rather than read.
    fn open(data: &BindData, column_ids: &[u64]) -> Result<Self, Error> {
        if let Some(column) = column_ids
            .iter()
            .find(|&&column| column >= data.types.len() as u64)
        {
            return Err(Error::internal(format!(
                "python_arrow_scan was asked for column {column}, which it does not declare"
            )));
        }
        gil::enter_continuing(Some(&data.state), false, |py, started_during_exit| {
            Self::open_attached(py, data, column_ids, started_during_exit)
        })
    }

    fn open_attached(
        py: Python<'_>,
        data: &BindData,
        column_ids: &[u64],
        started_during_exit: bool,
    ) -> Result<Self> {
        let source = &data.source;
        let subject = source.subject("object");
        let requested: Vec<usize> = column_ids.iter().map(|&column| column as usize).collect();
        let all = requested.iter().copied().eq(0..data.types.len());
        let what = || format!("exporting a stream from {subject} failed");
        let (
            mark,
            route,
            Exported {
                data: exported,
                projected,
            },
        ) = explained(py, what, || {
            let object = source.object.bind(py);
            let route = ReleaseRoute {
                under_gil: source.pulls_under_gil(py)?,
                started_during_exit,
            };
            let underlying = object.getattr_opt("obj")?.unwrap_or_else(|| object.clone());
            // Kept once every check passed.
            let mark = ConsumedMark::new(&underlying)?;
            let predicates = data.accepted.iter().map(|filter| filter.node.bind(py).clone());
            let exported = source.export(py, (!all).then_some(column_ids), predicates)?;
            Ok((mark, route, exported))
        })?;
        let mut schema;
        let mut single = None;
        match &exported {
            ExportedData::Array {
                schema: capsule,
                array,
            } => {
                schema = ArrowSchemaWrapper {
                    arrow_schema: take_schema(capsule, &subject)?,
                };
                let mut array = take_array(array, &subject)?;
                route_release(&mut array.arrow_array, route);
                single = Some(array);
            }
            ExportedData::Stream(capsule) => {
                // SAFETY: a capsule of this name holds a stream, which stays in it.
                schema = source.stream_schema(unsafe { &mut *held_stream(capsule, &subject)? })?;
            }
        }
        route_release(&mut schema.arrow_schema, route);
        let wrap = wrap_schema(&mut schema.arrow_schema);
        let single = single.map(|array| if wrap { wrap_array(array) } else { array });
        let columns = Self::check_columns(data, &schema, &requested, projected)?;

        let verify = data
            .client
            .settings()
            .is_some_and(|settings| settings.verify_parallelism());
        let range_rows = if verify { STANDARD_VECTOR_SIZE } else { RANGE_ROWS };
        let (batches, max_threads) = match (exported, single) {
            (_, Some(array)) => {
                let rows = usize::try_from(array.arrow_array.length).unwrap_or(0);
                (Batches::Single(Arc::new(array)), (rows / range_rows).max(1))
            }
            (ExportedData::Stream(capsule), None) => (
                Batches::Stream(SourceStream::take(&capsule, &subject, route)?),
                STREAM_THREADS,
            ),
            (ExportedData::Array { .. }, None) => (Batches::Exhausted, 1),
        };
        mark.keep();
        Ok(Self {
            source: Arc::clone(source),
            state: Arc::clone(&data.state),
            schema: Arc::new(columns),
            picks: if projected {
                (0..requested.len()).collect()
            } else {
                requested
            },
            wrap,
            max_threads,
            range_rows,
            started_during_exit,
            pull: Mutex::new(Pull {
                batches,
                drained: None,
                current: None,
                next_row: 0,
                next_index: 0,
            }),
        })
    }

    /// The columns of the stream, under the names the scan has them.
    fn check_columns(
        data: &BindData,
        schema: &ArrowSchemaWrapper,
        requested: &[usize],
        projected: bool,
    ) -> Result<ArrowTableSchema> {
        let subject = data.source.subject("source");
        // SAFETY: the schema of a producer that follows the C data interface.
        let raw_names = unsafe { column_names(&schema.arrow_schema) };
        let width = raw_names.len();
        if projected && width != requested.len() {
            return Err(invalid_input(format!(
                "{subject} answered with {width} columns where {} were requested",
                requested.len()
            )));
        }
        if !projected && width != data.types.len() {
            return Err(invalid_input(format!(
                "{subject} answered with {width} columns where it declared {}",
                data.types.len()
            )));
        }
        let resolved = resolve(&schema.arrow_schema)?;
        let mut columns = ArrowTableSchema::default();
        for (index, (name, kind)) in raw_names.iter().zip(resolved.types()).enumerate() {
            let declared = if projected { requested[index] } else { index };
            let expected = &data.raw_names[declared];
            if name != expected {
                return Err(invalid_input(format!(
                    "{subject} answered with column '{}' at position {index} where '{}' was expected",
                    String::from_utf8_lossy(name),
                    String::from_utf8_lossy(expected)
                )));
            }
            if *kind != data.types[declared] {
                return Err(invalid_input(format!(
                    "{subject} answered with column '{}' of type {kind} where {} was declared",
                    String::from_utf8_lossy(name),
                    data.types[declared]
                )));
            }
            columns.add_column(resolved.columns()[index].clone(), data.names[declared].clone());
        }
        Ok(columns)
    }

    fn local(&self) -> LocalState {
        LocalState {
            importer: ArrowBatchImporter::new(Arc::clone(&self.schema), self.picks.clone()),
            batch_index: 0,
        }
    }

    /// The next range of rows for a thread.
    fn claim(&self, importer: &ArrowBatchImporter) -> Result<Option<Claimed>, Error> {
        // Released after the lock, as that may take the GIL.
        let _refused;
        let mut pull = self.pull.lock().unwrap_or_else(PoisonError::into_inner);
        let batch = if let Some(batch) = pull.current.take() {
            batch
        } else {
            // A stream that failed is not asked again while the query is cancelled, so it only
            // goes back when all went well.
            let array = match std::mem::replace(&mut pull.batches, Batches::Exhausted) {
                Batches::Stream(mut stream) => {
                    let Some(array) = self.pull_next(&mut stream)? else {
                        pull.drained = Some(stream);
                        return Ok(None);
                    };
                    pull.batches = Batches::Stream(stream);
                    if self.wrap {
                        let values = Arc::into_inner(array)
                            .ok_or_else(|| Error::internal("A pulled batch is in use already"))?;
                        Arc::new(wrap_array(values))
                    } else {
                        array
                    }
                }
                Batches::Single(array) => array,
                Batches::Exhausted => return Ok(None),
            };
            pull.next_row = 0;
            // SAFETY: the producer follows the C data interface, and its schema was checked.
            if let Err(error) = unsafe { importer.check(&array.arrow_array) } {
                pull.batches = Batches::Exhausted;
                _refused = array;
                return Err(error);
            }
            array
        };
        let length = usize::try_from(batch.arrow_array.length).unwrap_or(0);
        let start = pull.next_row;
        let remaining = length - start;
        let rows = if remaining < 2 * self.range_rows {
            remaining
        } else {
            self.range_rows
        };
        pull.next_row = start + rows;
        if pull.next_row < length {
            pull.current = Some(Arc::clone(&batch));
        }
        let index = pull.next_index;
        pull.next_index += 1;
        Ok(Some(Claimed {
            batch,
            rows: start..start + rows,
            last: start + rows == length,
            index,
        }))
    }

    fn pull_next(&self, stream: &mut SourceStream) -> Result<Option<Arc<ArrowArrayWrapper>>, Error> {
        // A pyarrow reader of a generator runs its code on this thread.
        let _scope = CallbackScope::new(&self.state);
        let failed = |error: &str| {
            Error::invalid_input(format!(
                "reading {} failed: {error}",
                self.source.subject("stream")
            ))
        };
        let Some(_call) = stream.begin_call() else {
            return Err(failed("the Python interpreter is shutting down"));
        };
        let pulled = if stream.pulls_under_gil() {
            gil::enter_continuing(Some(&self.state), self.started_during_exit, |_, _| {
                Ok(stream.next())
            })?
        } else {
            stream.next()
        };
        pulled.map_err(|error| failed(&error))
    }
}

fn scan(global: &GlobalState, local: &mut LocalState, output: &mut DataChunk) -> Result<bool, Error> {
    loop {
        if let Some(chunk) = local.importer.next_chunk()? {
            *output = chunk;
            return Ok(true);
        }
        let Some(claimed) = global.claim(&local.importer)? else {
            let types = global
                .picks
                .iter()
                .map(|&pick| global.schema.types()[pick].clone());
            *output = DataChunk::new(types.map(Vector::constant_null).collect(), 0);
            return Ok(false);
        };
        local.batch_index = claimed.index;
        local.importer.read(claimed.batch, claimed.rows, claimed.last);
    }
}
