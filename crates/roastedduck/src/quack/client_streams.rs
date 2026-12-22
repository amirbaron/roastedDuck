//! The rows a client sends into a statement of its session, and the table function that reads
//! them there (`QuackInsertStreamRegistry`, `scan_data_from_quack_client`).
//!
//! An INSERT on the client runs as `INSERT INTO t SELECT * FROM
//! scan_data_from_quack_client('<stream>', <types>)` on the server. The function makes the
//! stream when it is bound; from then on the client may send batches into it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use roastedduck_common::{Error, Result};
use roastedduck_function::{
    FunctionClient, FunctionData, ParallelScanGlobal, ParallelTableScan, TableFunction,
    TableFunctionBindInput, TableFunctionBindOutput,
};
use roastedduck_quack::stream_buffer::{Claim, Pop, StreamBuffer};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId};

use super::result_stream::ResultStream;
use super::settings;

const NAME: &str = "scan_data_from_quack_client";

/// The key of the [`ClientStreams`] in the cache of a session's connection.
const CONNECTION_KEY: &str = "quack_session";

/// The batches of one stream, each in the chunks the client sent.
#[derive(Debug)]
pub(super) struct ClientStream {
    pub buffer: StreamBuffer<Vec<DataChunk>>,
    pub types: Vec<LogicalType>,
    /// Whether the rows must keep the client's order.
    ordered: bool,
}

/// The streams of one session, by name. A stream stays until the next statement, so that a
/// message the client repeats still finds out how it ended.
#[derive(Debug)]
pub(super) struct ClientStreams {
    /// The id of the session.
    connection_id: String,
    streams: Mutex<Streams>,
}

#[derive(Debug, Default)]
struct Streams {
    by_name: HashMap<String, Arc<ClientStream>>,
    /// The result of the statement that runs, to tell that it waits for the client.
    statement: Weak<ResultStream>,
}

/// The id of the session a client's statements run for, if a server runs them
/// (`QuackSessionState::Get`).
pub(super) fn session_id(client: &FunctionClient) -> Option<String> {
    let streams = client.connection_cache().get::<ClientStreams>(CONNECTION_KEY)?;
    Some(streams.connection_id.clone())
}

impl ClientStreams {
    pub(super) fn new(connection_id: String) -> Self {
        Self {
            connection_id,
            streams: Mutex::default(),
        }
    }

    /// Lets the statements of a connection find the streams (`QuackSessionState`).
    pub(super) fn register(self: &Arc<Self>, client: &FunctionClient) {
        client.connection_cache().put(CONNECTION_KEY, Arc::clone(self));
    }

    fn lock(&self) -> MutexGuard<'_, Streams> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn set_statement(&self, statement: &Arc<ResultStream>) {
        self.lock().statement = Arc::downgrade(statement);
    }

    pub(super) fn find(&self, name: &str) -> Option<Arc<ClientStream>> {
        self.lock().by_name.get(name).cloned()
    }

    fn create(&self, name: String, stream: ClientStream) -> Result<Arc<ClientStream>> {
        let stream = Arc::new(stream);
        let mut streams = self.lock();
        if streams.by_name.contains_key(&name) {
            return Err(Error::invalid_input(format!(
                "{NAME}: a data stream '{name}' already exists"
            )));
        }
        streams.by_name.insert(name, Arc::clone(&stream));
        let statement = streams.statement.upgrade();
        drop(streams);
        if let Some(statement) = statement {
            statement.set_awaits_client();
        }
        Ok(stream)
    }

    /// Ends every stream with `error`, the reason why the statement failed. The client gets it
    /// with the next batch it sends.
    pub(super) fn fail(&self, error: &Error) {
        for stream in self.lock().by_name.values() {
            stream.buffer.fail(error.clone());
        }
    }

    /// Forgets the streams; a statement that still reads one ends for this `reason`.
    pub(super) fn clear(&self, reason: &str) {
        let dropped = std::mem::take(&mut self.lock().by_name);
        for stream in dropped.values() {
            stream.buffer.fail(Error::invalid_input(reason));
        }
    }
}

/// A bound scan, which is also what its threads share.
#[derive(Clone, Debug)]
struct ScanData {
    stream: Arc<ClientStream>,
    threads: usize,
}

impl FunctionData for ScanData {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// `QuackScanFromClientBind`.
fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let context = super::client_context(input, NAME)?;
    let streams = context
        .function_client
        .connection_cache()
        .get::<ClientStreams>(CONNECTION_KEY)
        .ok_or_else(|| {
            Error::invalid_input(format!(
                "{NAME} is an internal function driven by the quack server"
            ))
        })?;
    let name = input.inputs[0].to_varchar()?;
    // Only the type of the second argument counts: with it the statement can be planned before
    // the client sends a row.
    let prototype = input.inputs[1].logical_type();
    if prototype.id() != LogicalTypeId::Struct {
        return Err(Error::invalid_input(format!(
            "{NAME}: the second argument must be a STRUCT prototype, for example NULL::STRUCT(a INTEGER)"
        )));
    }
    let ordered = super::named_parameter(input, "ordered")
        .and_then(roastedduck_types::Value::as_bool)
        .unwrap_or(true);
    let (names, types): (Vec<_>, Vec<_>) = prototype
        .struct_children()
        .unwrap_or_default()
        .iter()
        .map(|(name, ty)| (name.clone(), ty.clone()))
        .unzip();
    if types.is_empty() {
        return Err(Error::invalid_input(format!(
            "{NAME}: the STRUCT prototype has no columns"
        )));
    }
    let instance = super::instance(context)?;
    let stream = streams.create(
        name,
        ClientStream {
            buffer: StreamBuffer::new(settings::stream_buffer_bytes(&instance)),
            types: types.clone(),
            ordered,
        },
    )?;
    Ok(TableFunctionBindOutput {
        return_types: types,
        names,
        bind_data: Some(Arc::new(ScanData {
            stream,
            threads: instance.env.threads(),
        })),
    })
}

/// What one thread of a scan keeps.
#[derive(Default)]
struct ThreadScan {
    /// The batch the thread takes next.
    claim: Option<Claim>,
    chunks: std::vec::IntoIter<DataChunk>,
    batch_index: u64,
}

impl ThreadScan {
    /// The batch of the last chunk, or the one the thread waits for.
    const fn batch_index(&self) -> u64 {
        match self.claim {
            Some(Claim::Batch(index)) => index,
            Some(Claim::Any) | None => self.batch_index,
        }
    }

    fn claim(&mut self, stream: &ClientStream) -> Claim {
        *self.claim.get_or_insert_with(|| {
            if stream.ordered {
                stream.buffer.claim()
            } else {
                Claim::Any
            }
        })
    }

    /// Produces the next chunk, an empty one if the thread has to wait. Returns `false` at the
    /// end of the stream.
    fn next(&mut self, stream: &ClientStream, output: &mut DataChunk) -> Result<bool> {
        loop {
            if let Some(chunk) = self.chunks.find(|chunk| !chunk.is_empty()) {
                *output = chunk;
                return Ok(true);
            }
            let has_ended = match stream.buffer.pop(self.claim(stream)) {
                Pop::Batch(index, chunks) => {
                    self.claim = None;
                    self.batch_index = index;
                    self.chunks = chunks.into_iter();
                    continue;
                }
                Pop::Empty => false,
                Pop::Finished => true,
                Pop::Failed(error) => return Err(error),
            };
            *output = DataChunk::default();
            return Ok(!has_ended);
        }
    }
}

fn scan_data(data: Option<&dyn FunctionData>) -> Result<&ScanData> {
    data.and_then(|data| data.as_any().downcast_ref())
        .ok_or_else(|| Error::internal(format!("{NAME} without its bind data")))
}

fn shared(global: &ParallelScanGlobal) -> Result<&ScanData> {
    global.downcast_ref().ok_or_else(state_error)
}

fn state_error() -> Error {
    Error::internal(format!("{NAME} with the state of another scan"))
}

/// `QuackScanFromClientFunction::GetFunction`.
pub(super) fn function() -> TableFunction {
    let mut function = TableFunction::new(NAME, vec![LogicalType::VARCHAR, LogicalType::ANY]).with_bind(bind);
    function.named_parameters = vec![("ordered".into(), LogicalType::BOOLEAN)];
    function.parallel_scan = Some(ParallelTableScan {
        init_global: Arc::new(|data, _, _, _| Ok(Arc::new(scan_data(data)?.clone()))),
        init_local: Arc::new(|_| Ok(Box::new(ThreadScan::default()))),
        scan: Arc::new(|_, _, global, local, output| {
            let thread = local.downcast_mut::<ThreadScan>().ok_or_else(state_error)?;
            thread.next(&shared(global)?.stream, output)
        }),
        max_threads: Arc::new(|global| shared(global).map_or(1, |scan| scan.threads)),
        batch_index: Arc::new(|_, local| {
            local
                .downcast_ref::<ThreadScan>()
                .map_or(0, ThreadScan::batch_index)
        }),
        partition_data: None,
        dynamic_to_string: None,
        metrics: None,
    });
    function.scan_wait = Some(Arc::new(|global, local, wake| {
        let (Ok(scan), Some(claim)) = (
            shared(global),
            local.downcast_ref::<ThreadScan>().and_then(|thread| thread.claim),
        ) else {
            return false;
        };
        scan.stream.buffer.wake_when_ready(claim, || wake)
    }));
    function.is_unordered = Some(|data| scan_data(data).is_ok_and(|data| !data.stream.ordered));
    function
}
