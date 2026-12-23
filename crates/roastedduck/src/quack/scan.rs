//! Scans of what a server returns: the functions `quack_query` and `quack_query_by_name`, and
//! the tables of an attached server (`QuackScanFunction`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format};
use roastedduck_function::logging::{LogLevel, LogScope};
use roastedduck_function::{
    BindReuse, FunctionData, ParallelScanGlobal, ParallelTableScan, TableFunction, TableFunctionBindInput,
    TableFunctionBindOutput,
};
use roastedduck_planner::operator::{COLUMN_IDENTIFIER_EMPTY, COLUMN_IDENTIFIER_ROW_ID};
use roastedduck_quack::message::PrepareRequest;
use roastedduck_quack::stream_buffer::{Claim, Pop};
use roastedduck_quack::uri::QuackUri;
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use super::catalog::QuackCatalog;
use super::client::{self, Caller, ClientConnection, Target};
use super::fetch::Fetcher;
use super::transaction::RemoteTransaction;
use super::{client_context, named_parameter, settings};

const QUERY: &str = "quack_query";
const QUERY_BY_NAME: &str = "quack_query_by_name";

/// A query that runs at the server, and the first rows of its result.
#[derive(Debug)]
struct RunningQuery {
    connection: Arc<ClientConnection>,
    query_uuid: i128,
    rows: Vec<DataChunk>,
    needs_more_fetch: bool,
}

impl RunningQuery {
    /// Ends a query whose rows nobody wants.
    fn cancel(&self) {
        if self.needs_more_fetch {
            self.connection.cancel(&Caller::current(), self.query_uuid);
        }
    }
}

/// How a statement for `quack_query_by_name` runs besides being sent.
#[derive(Clone, Debug)]
struct ByName {
    catalog: Arc<QuackCatalog>,
    /// Whether it belongs to the transaction of the client.
    use_transaction: bool,
    /// Whether it may change the catalog of the server.
    refresh_catalog: bool,
}

/// What a scan reads.
#[derive(Debug)]
enum Source {
    /// A query. Its columns are only known once it runs, so it already did when the scan was
    /// bound; the first scan takes that result.
    Query {
        sql: ByteString,
        by_name: Option<ByName>,
        bound: Mutex<Option<RunningQuery>>,
    },
    /// A table, by its name at the server. The scan asks for the columns it needs.
    Table(ByteString),
}

#[derive(Debug)]
struct ScanData {
    connection: Arc<ClientConnection>,
    source: Source,
    types: Vec<LogicalType>,
}

impl FunctionData for ScanData {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

impl Drop for ScanData {
    fn drop(&mut self) {
        if let Source::Query { bound, .. } = &mut self.source
            && let Some(query) = bound.get_mut().unwrap_or_else(PoisonError::into_inner)
        {
            query.cancel();
        }
    }
}

/// The connection a bound scan reads from, if it is one of this file.
pub(super) fn connection_of(data: Option<&dyn FunctionData>) -> Option<&Arc<ClientConnection>> {
    data.and_then(|data| data.as_any().downcast_ref::<ScanData>())
        .map(|data| &data.connection)
}

/// Runs `sql` up to its first rows, and returns its columns as well.
fn run_query(
    connection: &Arc<ClientConnection>,
    by_name: Option<&ByName>,
    sql: &ByteString,
) -> Result<(Vec<ByteString>, Vec<LogicalType>, RunningQuery)> {
    if let Some(by_name) = by_name.filter(|by_name| by_name.use_transaction) {
        let client = roastedduck_function::file_system::opener()
            .ok_or_else(|| Error::internal("a Quack query without a client"))?;
        RemoteTransaction::current(Arc::clone(&by_name.catalog), &client)?.begin()?;
    }
    let response = connection.prepare(
        &Caller::current(),
        PrepareRequest {
            sql: sql.clone(),
            query_uuid: random_uuid()?,
            inline_rows: None,
        },
    )?;
    if let Some(by_name) = by_name.filter(|by_name| by_name.refresh_catalog) {
        by_name.catalog.invalidate();
    }
    let query = RunningQuery {
        connection: Arc::clone(connection),
        query_uuid: response.query_uuid,
        rows: response.rows,
        needs_more_fetch: response.needs_more_fetch,
    };
    Ok((response.names, response.types, query))
}

pub(super) fn random_uuid() -> Result<i128> {
    let mut bytes = [0; 16];
    roastedduck_crypto::generate_random_data(&mut bytes)?;
    Ok(i128::from_le_bytes(bytes))
}

fn bind_query(
    connection: Arc<ClientConnection>,
    by_name: Option<ByName>,
    sql: ByteString,
) -> Result<TableFunctionBindOutput> {
    let (mut names, types, query) = run_query(&connection, by_name.as_ref(), &sql)?;
    // A query may return two columns of the same name, a table function may not.
    roastedduck_planner::deduplicate_columns(&mut names);
    let data = ScanData {
        connection,
        source: Source::Query {
            sql,
            by_name,
            bound: Mutex::new(Some(query)),
        },
        types: types.clone(),
    };
    Ok(TableFunctionBindOutput {
        return_types: types,
        names,
        bind_data: Some(Arc::new(data)),
    })
}

/// `QuackScanBind`.
fn bind_uri(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let context = client_context(input, QUERY)?;
    let [uri, sql] = input.inputs else {
        return Err(Error::internal("quack_query takes an address and a query"));
    };
    if uri.is_null() || sql.is_null() {
        return Err(Error::binder(
            "quack_query URI and query parameters cannot be NULL",
        ));
    }
    let uri = QuackUri::parse(&uri.to_varchar()?, false)?;
    let uri = secure(
        uri,
        named_parameter(input, "disable_ssl").and_then(Value::as_bool),
        named_parameter(input, "ssl_fingerprint"),
    )?;
    let client = &context.function_client;
    let target = Target {
        uri,
        token: named_parameter(input, "token")
            .map(Value::to_varchar)
            .transpose()?,
        client_id: client::client_id(client, named_parameter(input, "client_id"))?,
        heartbeat_timeout: client::heartbeat_timeout(client, named_parameter(input, "heartbeat_timeout"))?,
    };
    bind_query(
        ClientConnection::connect(context, target)?,
        None,
        sql.to_varchar_bytes()?,
    )
}

/// The address with TLS as the options say: plain HTTP on this machine, HTTPS elsewhere, and
/// with a pinned certificate always.
pub(super) fn secure(
    mut uri: QuackUri,
    disable_ssl: Option<bool>,
    ssl_fingerprint: Option<&Value>,
) -> Result<QuackUri> {
    uri.set_ssl(disable_ssl.map_or(!uri.is_local(), |disable| !disable));
    if let Some(fingerprint) = ssl_fingerprint.filter(|value| !value.is_null()) {
        if disable_ssl == Some(true) {
            return Err(Error::invalid_input(
                "ssl_fingerprint pins the server's TLS certificate and cannot be combined with disable_ssl",
            ));
        }
        let fingerprint = fingerprint.to_varchar()?;
        if !fingerprint.is_empty() {
            uri.set_fingerprint(&fingerprint)?;
        }
        uri.set_ssl(true);
    }
    Ok(uri)
}

/// `QuackScanBindCatalogName`.
fn bind_by_name(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let context = client_context(input, QUERY_BY_NAME)?;
    let [name, sql] = input.inputs else {
        return Err(Error::internal("quack_query_by_name takes a name and a query"));
    };
    if name.is_null() || sql.is_null() {
        return Err(Error::binder("catalog_name and query parameters cannot be NULL"));
    }
    let flag = |name: &str| match named_parameter(input, name) {
        Some(value) => value
            .as_bool()
            .ok_or_else(|| Error::invalid_input(format!("{name} cannot be null"))),
        None => Ok(false),
    };
    let (use_transaction, refresh_catalog) = (flag("use_transaction")?, flag("refresh_catalog")?);
    let catalog = QuackCatalog::find(context, &name.to_varchar_bytes()?)?;
    let connection = Arc::clone(catalog.connection());
    connection.check_usable(&context.function_client)?;
    let by_name = ByName {
        catalog,
        use_transaction,
        refresh_catalog,
    };
    bind_query(connection, Some(by_name), sql.to_varchar_bytes()?)
}

/// What the threads of a scan share.
#[derive(Debug)]
struct SharedScan {
    connection: Arc<ClientConnection>,
    query_uuid: i128,
    /// The rows that came with the answer to the query, until the first thread takes them.
    first_rows: Mutex<Vec<DataChunk>>,
    /// The types of the chunks that come.
    types: Vec<LogicalType>,
    /// Where each scanned column is in them; `None` for the column that only counts rows.
    columns: Vec<Option<usize>>,
    fetcher: Option<Fetcher>,
    threads: usize,
    /// Whether the server keeps the result until the client says that it has it.
    must_acknowledge: AtomicBool,
}

/// What one thread of a scan keeps.
#[derive(Default)]
struct ThreadScan {
    /// The batch the thread takes next.
    claim: Option<Claim>,
    chunks: std::vec::IntoIter<DataChunk>,
    batch_index: u64,
}

/// The query for the scanned columns of a table (`BuildPushdownQuery`).
fn table_query(name: &ByteString, column_ids: &[u64]) -> ByteString {
    let columns: Vec<_> = column_ids
        .iter()
        .map(|&column| match column {
            // Counts rows; nobody looks at its value.
            COLUMN_IDENTIFIER_EMPTY => "NULL::BOOLEAN".to_owned(),
            column => format!("#{}", column + 1),
        })
        .collect();
    if columns.is_empty() {
        byte_format!("FROM {name}")
    } else {
        byte_format!("SELECT {} FROM {name}", columns.join(", "))
    }
}

/// `QuackScanInitGlobal`.
fn start_scan(data: &ScanData, column_ids: &[u64]) -> Result<SharedScan> {
    if column_ids.contains(&COLUMN_IDENTIFIER_ROW_ID) {
        return Err(Error::not_implemented(
            "quack does not support rowid on remote tables",
        ));
    }
    let index = |column: u64| {
        usize::try_from(column)
            .ok()
            .filter(|&column| column < data.types.len())
    };
    let caller = Caller::current();
    let (query, types, columns) = match &data.source {
        Source::Query { sql, by_name, bound } => {
            let bound = bound.lock().unwrap_or_else(PoisonError::into_inner).take();
            let query = match bound {
                Some(query) => query,
                // The scan of a prepared statement that runs again.
                None => {
                    let (_, types, query) = run_query(&data.connection, by_name.as_ref(), sql)?;
                    if types != data.types {
                        query.cancel();
                        return Err(changed_types(&data.connection));
                    }
                    query
                }
            };
            (
                query,
                data.types.clone(),
                column_ids.iter().map(|&column| index(column)).collect(),
            )
        }
        Source::Table(name) => {
            if let Some(client) = roastedduck_function::file_system::opener() {
                data.connection.check_usable(&client)?;
            }
            let (_, _, query) = run_query(&data.connection, None, &table_query(name, column_ids))?;
            let types = column_ids.iter().map(|&column| {
                index(column).map_or(LogicalType::BOOLEAN, |column| data.types[column].clone())
            });
            let types: Vec<_> = types.collect();
            let types = if types.is_empty() {
                data.types.clone()
            } else {
                types
            };
            (query, types, (0..column_ids.len()).map(Some).collect())
        }
    };
    let fetcher = query
        .needs_more_fetch
        .then(|| {
            Fetcher::start(
                Arc::clone(&query.connection),
                caller,
                query.query_uuid,
                &query.rows,
            )
        })
        .transpose();
    let fetcher = fetcher.inspect_err(|_| query.cancel())?;
    let client = roastedduck_function::file_system::opener();
    let reconnects = client
        .as_ref()
        .and_then(|client| settings::client_setting(client, settings::ENABLE_RECONNECTS))
        .and_then(|value| value.as_bool());
    Ok(SharedScan {
        connection: query.connection,
        query_uuid: query.query_uuid,
        first_rows: Mutex::new(query.rows),
        types,
        columns,
        // One thread is enough for the rows that are there already.
        threads: if fetcher.is_some() { usize::MAX } else { 1 },
        fetcher,
        must_acknowledge: AtomicBool::new(reconnects == Some(true)),
    })
}

fn changed_types(connection: &ClientConnection) -> Error {
    Error::new(
        ErrorKind::Io,
        format!(
            "The columns the Quack server at {} returned are not of the types the query was planned for",
            connection.uri().uri()
        ),
    )
}

impl SharedScan {
    /// The scanned columns of a chunk that came.
    fn project(&self, chunk: &DataChunk) -> Result<DataChunk> {
        // A server that sends something else must not be able to harm the query.
        if !chunk.columns().iter().map(Vector::logical_type).eq(&self.types) {
            return Err(changed_types(&self.connection));
        }
        let columns = self.columns.iter().map(|column| match column {
            Some(column) => Ok(chunk.column(*column).clone()),
            None => Vector::constant(&Value::null(LogicalType::BOOLEAN)),
        });
        Ok(DataChunk::new(columns.collect::<Result<_>>()?, chunk.len()))
    }

    /// Produces the next chunk of a thread, an empty one if the thread has to wait. Returns
    /// `false` at the end (`QuackScan`).
    fn next(&self, thread: &mut ThreadScan, output: &mut DataChunk) -> Result<bool> {
        loop {
            if let Some(chunk) = thread.chunks.find(|chunk| !chunk.is_empty()) {
                *output = self.project(&chunk)?;
                return Ok(true);
            }
            *output = DataChunk::default();
            let first = std::mem::take(&mut *self.first_rows.lock().unwrap_or_else(PoisonError::into_inner));
            if !first.is_empty() {
                thread.chunks = first.into_iter();
                continue;
            }
            let Some(fetcher) = &self.fetcher else {
                self.acknowledge();
                return Ok(false);
            };
            let claim = *thread.claim.get_or_insert_with(|| fetcher.claim());
            match fetcher.pop(claim) {
                Pop::Batch(index, chunks) => {
                    thread.claim = None;
                    thread.batch_index = index;
                    thread.chunks = chunks.into_iter();
                }
                Pop::Empty => return Ok(true),
                Pop::Finished => {
                    self.acknowledge();
                    return Ok(false);
                }
                Pop::Failed(error) => return Err(error),
            }
        }
    }

    /// Lets the server forget the result, once every batch arrived. The query has its rows, so
    /// it does not fail with this message (`SendAcknowledgement`).
    fn acknowledge(&self) {
        if !self.must_acknowledge.swap(false, Ordering::AcqRel) {
            return;
        }
        let Err(error) = self.connection.acknowledge(&Caller::current(), self.query_uuid) else {
            return;
        };
        let logger = roastedduck_function::file_system::opener().and_then(|client| client.logger());
        if let Some(logger) = logger
            && logger.should_log(LogScope::Connection, "", LogLevel::Warning)
        {
            let message = byte_format!(
                "Quack: acknowledgement failed and was ignored (query already completed): {}",
                error.to_bytes()
            );
            let _ = logger.write_log_bytes(LogScope::Connection, "", LogLevel::Warning, &message);
        }
    }
}

fn state_error() -> Error {
    Error::internal("a Quack scan with the state of another scan")
}

fn shared(global: &ParallelScanGlobal) -> Result<&SharedScan> {
    global.downcast_ref().ok_or_else(state_error)
}

fn scan_function(name: &'static str, arguments: Vec<LogicalType>) -> TableFunction {
    let mut function = TableFunction::new(name, arguments);
    function.projection_pushdown = true;
    function.projected_output = true;
    function.empty_column = true;
    function.get_virtual_columns = Some(Arc::new(|_| virtual_columns()));
    function.static_explain = Some(Arc::new(|data| {
        connection_of(data)
            .map(|connection| ("Server".into(), connection.uri().uri().into()))
            .into_iter()
            .collect()
    }));
    function.verify_serialization = false;
    function.bind_reuse = BindReuse::Once;
    function.serialize = Some(Arc::new(|_, _, _| {
        Err(Error::not_implemented("Quack scans cannot be serialized (yet?)"))
    }));
    function.parallel_scan = Some(ParallelTableScan {
        init_global: Arc::new(|data, column_ids, _, _| {
            let data = data
                .and_then(|data| data.as_any().downcast_ref::<ScanData>())
                .ok_or_else(state_error)?;
            Ok(Arc::new(start_scan(data, column_ids)?))
        }),
        init_local: Arc::new(|_| Ok(Box::new(ThreadScan::default()))),
        scan: Arc::new(|_, _, global, local, output| {
            let thread = local.downcast_mut::<ThreadScan>().ok_or_else(state_error)?;
            shared(global)?.next(thread, output)
        }),
        max_threads: Arc::new(|global| shared(global).map_or(1, |scan| scan.threads)),
        batch_index: Arc::new(|_, local| {
            local
                .downcast_ref::<ThreadScan>()
                .map_or(0, |thread| thread.batch_index)
        }),
        partition_data: None,
        dynamic_to_string: None,
        metrics: None,
    });
    function.scan_wait = Some(Arc::new(|global, local, wake| {
        let fetcher = shared(global).ok().and_then(|scan| scan.fetcher.as_ref());
        let claim = local.downcast_ref::<ThreadScan>().and_then(|thread| thread.claim);
        match (fetcher, claim) {
            (Some(fetcher), Some(claim)) => fetcher.wake_when_ready(claim, wake),
            _ => false,
        }
    }));
    function
}

/// One that `count(*)` reads, and the row id, so that a query for it fails with a good message.
pub(super) fn virtual_columns() -> Vec<(u64, ByteString, LogicalType)> {
    vec![
        (COLUMN_IDENTIFIER_EMPTY, ByteString::new(), LogicalType::BOOLEAN),
        (COLUMN_IDENTIFIER_ROW_ID, "rowid".into(), LogicalType::BIGINT),
    ]
}

/// `quack_query(uri, query)`.
pub(super) fn query_function() -> TableFunction {
    let mut function = scan_function(QUERY, vec![LogicalType::VARCHAR; 2]).with_bind(bind_uri);
    function.named_parameters = vec![
        ("disable_ssl".into(), LogicalType::BOOLEAN),
        ("ssl_fingerprint".into(), LogicalType::VARCHAR),
        ("token".into(), LogicalType::VARCHAR),
        ("client_id".into(), LogicalType::VARCHAR),
        ("heartbeat_timeout".into(), LogicalType::UBIGINT),
    ];
    function
}

/// `quack_query_by_name(catalog, query)`.
pub(super) fn query_by_name_function() -> TableFunction {
    let mut function = scan_function(QUERY_BY_NAME, vec![LogicalType::VARCHAR; 2]).with_bind(bind_by_name);
    function.named_parameters = vec![
        ("use_transaction".into(), LogicalType::BOOLEAN),
        ("refresh_catalog".into(), LogicalType::BOOLEAN),
    ];
    function
}

/// The scan of the table `name` of an attached server
/// (`QuackTableCatalogEntry::GetScanFunction`).
pub(super) fn table_scan(
    connection: Arc<ClientConnection>,
    name: ByteString,
    types: Vec<LogicalType>,
) -> (TableFunction, Arc<dyn FunctionData>) {
    let data = ScanData {
        connection,
        source: Source::Table(name),
        types,
    };
    (
        scan_function(QUERY, vec![LogicalType::VARCHAR; 2]),
        Arc::new(data),
    )
}
