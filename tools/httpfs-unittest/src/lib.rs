//! The engine behind `shim.hpp`: C functions through which the C++ unit tests of
//! duckdb-httpfs open a database, run queries and use its file systems.
//!
//! Handles are owned by the caller, which frees each with the `*_free` function of its
//! type. A function that takes `error` stores a handle there when it fails.
#![allow(
    clippy::missing_safety_doc,
    reason = "the contract above holds for all of them"
)]

use std::any::Any;
use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck::{Connection, Database, MaterializedResult};
use roastedduck_ast::{
    ExpressionType, ExternalDependency, FunctionArgument, FunctionExpression, OrdinalityType,
    ParsedExpression, ParsedExpressionKind, QualifiedName, TableFunctionRef, TableRef, TableRefKind,
};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_function::file_system::{OpenerGuard, activate_opener, opener};
use roastedduck_function::registered_files::{FileHandle, FileSystem, OpenFlags, lookup};
use roastedduck_httpfs::s3::{ResolveS3Secret, SECRET_RESOLVER_KEY, SecretResolver};
use roastedduck_types::{LogicalTypeId, Value};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `FROM range(1)`.
fn any_table() -> TableRef {
    let argument = FunctionArgument::new(ParsedExpression::constant(Value::bigint(1)));
    let function = FunctionExpression::new(QualifiedName::new("range"), vec![argument]);
    let kind = ParsedExpressionKind::Function(Box::new(function));
    TableRef {
        external_dependency: ExternalDependency::default(),
        alias: ByteString::new(),
        sample: None,
        query_location: None,
        query_location_length: 0,
        kind: TableRefKind::TableFunction(TableFunctionRef {
            function: Box::new(ParsedExpression::new(ExpressionType::Function, kind)),
            column_name_alias: Vec::new(),
            with_ordinality: OrdinalityType::WithoutOrdinality,
        }),
    }
}

/// A table name that does not exist, to be told the client of a connection when it is bound.
const CLIENT_OF: &str = "httpfs_unittest_client";

const READ: u32 = 1;
const WRITE: u32 = 2;
const DIRECT: u32 = 4;

/// Bytes that belong to the handle they were asked of.
#[repr(C)]
#[derive(Debug)]
pub struct Bytes {
    data: *const u8,
    length: usize,
}

impl Bytes {
    fn of(bytes: &[u8]) -> Self {
        Self {
            data: bytes.as_ptr(),
            length: bytes.len(),
        }
    }

    unsafe fn get(&self) -> &[u8] {
        if self.length == 0 {
            return &[];
        }
        // SAFETY: the caller passes bytes it keeps for the duration of the call.
        unsafe { std::slice::from_raw_parts(self.data, self.length) }
    }
}

/// Called with the pointer given to [`rd_open`] when a secret is about to be refreshed.
type RefreshHook = extern "C" fn(*mut c_void);

#[derive(Clone, Copy, Debug)]
struct Hook {
    function: RefreshHook,
    argument: *mut c_void,
}

// SAFETY: the tests synchronize what the hook uses.
unsafe impl Send for Hook {}
// SAFETY: as above.
unsafe impl Sync for Hook {}

#[derive(Debug)]
struct ObservedResolver {
    secrets: Arc<SecretResolver>,
    hook: Hook,
}

impl ResolveS3Secret for ObservedResolver {
    fn resolve(&self, path: &str) -> Result<Option<BTreeMap<String, Value>>> {
        self.secrets.0.resolve(path)
    }

    fn refresh(&self, path: &str) -> Result<bool> {
        if self.secrets.0.refreshes(path)? {
            (self.hook.function)(self.hook.argument);
        }
        self.secrets.0.refresh(path)
    }

    fn refreshes(&self, path: &str) -> Result<bool> {
        self.secrets.0.refreshes(path)
    }

    fn batch_identity(&self, path: &str) -> Result<Vec<Vec<u8>>> {
        self.secrets.0.batch_identity(path)
    }
}

/// A client as it is while a statement runs. The transaction of a statement only lives as
/// long as something holds it, and a secret is refreshed in that transaction.
#[derive(Clone)]
pub struct Client {
    client: Arc<FunctionClient>,
    transaction: Option<Arc<dyn Any + Send + Sync>>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_tuple("Client").field(&self.client).finish()
    }
}

impl Client {
    fn current() -> Option<Self> {
        let client = opener()?;
        Some(Self {
            transaction: client.transaction_context(),
            client,
        })
    }

    fn activate(&self) -> OpenerGuard {
        self.client
            .set_transaction_context(self.transaction.as_ref().map(Arc::downgrade));
        activate_opener(Arc::clone(&self.client))
    }
}

#[derive(Debug)]
pub struct Session {
    connection: Mutex<Connection>,
    client: Arc<Mutex<Option<Client>>>,
}

impl Session {
    /// The client of the connection, as its next statement would see it.
    fn client(&self) -> Result<Client> {
        let mut connection = lock(&self.connection);
        connection.query(format!("FROM {CLIENT_OF}"))?;
        let client = lock(&self.client).take();
        client.ok_or_else(|| Error::internal("No client"))
    }
}

#[derive(Debug)]
pub struct Instance {
    database: Database,
    client: Arc<Mutex<Option<Client>>>,
}

impl Instance {
    fn open(hook: Hook) -> Result<Self> {
        let database = Database::open_in_memory()?;
        let client = Arc::new(Mutex::new(None));
        let seen = Arc::clone(&client);
        database.add_replacement_scan(roastedduck_planner::ReplacementScan(Arc::new(move |input| {
            if input.table_name != CLIENT_OF.as_bytes() {
                return Ok(None);
            }
            *lock(&seen) = Client::current();
            Ok(Some(any_table()))
        })));
        let instance = Self { database, client };
        let session = instance.connect()?;
        lock(&session.connection).query("LOAD httpfs")?;
        let cache = session.client()?.client.object_cache();
        let cache = cache.ok_or_else(|| Error::internal("No object cache"))?;
        let secrets = cache.get::<SecretResolver>(SECRET_RESOLVER_KEY);
        let secrets = secrets.ok_or_else(|| Error::internal("httpfs is not loaded"))?;
        let resolver = ObservedResolver { secrets, hook };
        cache.put(SECRET_RESOLVER_KEY, Arc::new(SecretResolver(Arc::new(resolver))));
        Ok(instance)
    }

    fn connect(&self) -> Result<Session> {
        Ok(Session {
            connection: Mutex::new(self.database.connect()?),
            client: Arc::clone(&self.client),
        })
    }
}

#[derive(Debug)]
pub struct Rows {
    columns: usize,
    cells: Vec<(u32, Vec<u8>)>,
}

impl Rows {
    fn new(result: &MaterializedResult) -> Result<Self> {
        let columns = result.column_count();
        let mut cells = Vec::new();
        for row in 0..result.row_count() {
            for column in 0..columns {
                let value = result.value(column, row);
                cells.push(if value.is_null() {
                    (0, Vec::new())
                } else if value.logical_type().id() == LogicalTypeId::Blob {
                    (2, value.as_bytes().unwrap_or_default().to_vec())
                } else {
                    (1, value.to_varchar_bytes()?.to_vec())
                });
            }
        }
        Ok(Self { columns, cells })
    }
}

#[derive(Debug)]
pub struct File {
    client: Client,
    handle: Option<Arc<dyn FileHandle>>,
    version: String,
}

impl File {
    fn run<T>(&self, operation: impl FnOnce(&dyn FileHandle) -> Result<T>) -> Result<T> {
        let _opener = self.client.activate();
        let handle = self.handle.as_deref();
        operation(handle.ok_or_else(|| Error::internal("The file is gone"))?)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _opener = self.client.activate();
        self.handle = None;
    }
}

fn file_system(path: &[u8]) -> Result<Arc<dyn FileSystem>> {
    lookup(path).ok_or_else(|| Error::internal("No file system for this path"))
}

fn open(client: &Client, path: &[u8], flags: u32) -> Result<File> {
    let _opener = client.activate();
    let system = file_system(path)?;
    let handle = if flags == READ | DIRECT {
        system.open_read_direct(path)?
    } else {
        let write = flags & WRITE != 0;
        system.open_with_flags(
            path,
            OpenFlags {
                read: flags & READ != 0,
                write,
                create: write,
                truncate: write,
            },
        )?
    };
    Ok(File {
        client: client.clone(),
        handle: Some(handle),
        version: String::new(),
    })
}

unsafe fn outcome<T>(result: Result<T>, error: *mut *mut Error) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(failure) => {
            // SAFETY: `error` can be written, see the top of the file.
            unsafe { *error = Box::into_raw(Box::new(failure)) };
            None
        }
    }
}

fn handle<T>(value: Option<T>) -> *mut T {
    value.map_or(std::ptr::null_mut(), |value| Box::into_raw(Box::new(value)))
}

macro_rules! free {
    ($($name:ident: $type:ty),*) => {$(
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(value: *mut $type) {
            // SAFETY: the caller gives the handle back.
            drop(unsafe { Box::from_raw(value) });
        }
    )*};
}

free!(rd_close: Instance, rd_disconnect: Session, rd_client_free: Client, rd_rows_free: Rows, rd_file_free: File, rd_error_free: Error);

#[unsafe(no_mangle)]
pub extern "C" fn rd_error_kind(error: &Error) -> u32 {
    error.kind() as u32
}

#[unsafe(no_mangle)]
pub extern "C" fn rd_error_message(error: &Error) -> Bytes {
    Bytes::of(error.raw_message_bytes())
}

/// The key and the value of the extra information at `index`; `false` behind the last.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_error_info(
    error: &Error,
    index: usize,
    key: *mut Bytes,
    value: *mut Bytes,
) -> bool {
    let info = error.extra_info();
    let Some((name, text)) = info.get(index) else {
        return false;
    };
    // SAFETY: both can be written.
    unsafe {
        *key = Bytes::of(name.as_bytes());
        *value = Bytes::of(text);
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_open(
    function: RefreshHook,
    argument: *mut c_void,
    error: *mut *mut Error,
) -> *mut Instance {
    // SAFETY: see the top of the file.
    handle(unsafe { outcome(Instance::open(Hook { function, argument }), error) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_connect(instance: &Instance, error: *mut *mut Error) -> *mut Session {
    // SAFETY: see the top of the file.
    handle(unsafe { outcome(instance.connect(), error) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_query(session: &Session, sql: Bytes, error: *mut *mut Error) -> *mut Rows {
    let mut connection = lock(&session.connection);
    // SAFETY: see the top of the file.
    unsafe {
        let result = connection.query(sql.get());
        handle(outcome(result.and_then(|result| Rows::new(&result)), error))
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rd_columns(rows: &Rows) -> usize {
    rows.columns
}

#[unsafe(no_mangle)]
pub extern "C" fn rd_cells(rows: &Rows) -> usize {
    rows.cells.len()
}

/// Stores the cell and tells what it is: 0 for NULL, 1 for text, 2 for a blob.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_cell(rows: &Rows, index: usize, bytes: *mut Bytes) -> u32 {
    let (kind, cell) = &rows.cells[index];
    // SAFETY: `bytes` can be written.
    unsafe { *bytes = Bytes::of(cell) };
    *kind
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_client(session: &Session, error: *mut *mut Error) -> *mut Client {
    // SAFETY: see the top of the file.
    handle(unsafe { outcome(session.client(), error) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_open(
    client: &Client,
    path: Bytes,
    flags: u32,
    error: *mut *mut Error,
) -> *mut File {
    // SAFETY: see the top of the file.
    unsafe { handle(outcome(open(client, path.get(), flags), error)) }
}

/// Reads until `length` bytes are there or the file ends.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_read(
    file: &File,
    offset: u64,
    data: *mut u8,
    length: usize,
    error: *mut *mut Error,
) -> usize {
    // SAFETY: the caller owns `length` bytes at `data`.
    let buffer = unsafe { std::slice::from_raw_parts_mut(data, length) };
    let result = file.run(|handle| {
        let mut done = 0;
        while done < buffer.len() {
            match handle.read_at(offset + done as u64, &mut buffer[done..])? {
                0 => break,
                count => done += count,
            }
        }
        Ok(done)
    });
    // SAFETY: see the top of the file.
    unsafe { outcome(result, error) }.unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_write(
    file: &File,
    offset: u64,
    bytes: Bytes,
    error: *mut *mut Error,
) -> usize {
    // SAFETY: see the top of the file.
    unsafe { outcome(file.run(|handle| handle.write_at(offset, bytes.get())), error).unwrap_or(0) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_sync(file: &File, error: *mut *mut Error) {
    // SAFETY: see the top of the file.
    unsafe { outcome(file.run(|handle| handle.sync()), error) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_close(file: &File, error: *mut *mut Error) {
    // SAFETY: see the top of the file.
    unsafe { outcome(file.run(|handle| handle.close()), error) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_abort(file: &File, error: *mut *mut Error) {
    // SAFETY: see the top of the file.
    unsafe { outcome(file.run(|handle| handle.abort_write()), error) };
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_size(file: &File, error: *mut *mut Error) -> u64 {
    // SAFETY: see the top of the file.
    unsafe { outcome(file.run(|handle| handle.size()), error) }.unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_version(file: &mut File, error: *mut *mut Error) -> Bytes {
    // SAFETY: see the top of the file.
    let version = unsafe { outcome(file.run(|handle| handle.version_tag()), error) };
    file.version = version.unwrap_or_default();
    Bytes::of(file.version.as_bytes())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_file_throughput(file: &File, latency: *mut f64, bandwidth: *mut f64) -> bool {
    let Some((seconds, rate)) = file
        .handle
        .as_ref()
        .and_then(|handle| handle.network_throughput())
    else {
        return false;
    };
    // SAFETY: both can be written.
    unsafe {
        *latency = seconds;
        *bandwidth = rate;
    }
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_glob(client: &Client, pattern: Bytes, error: *mut *mut Error) -> *mut Rows {
    let _opener = client.activate();
    // SAFETY: see the top of the file.
    let pattern = unsafe { pattern.get() };
    let files = file_system(pattern).and_then(|system| system.glob(pattern));
    let rows = files.map(|files| Rows {
        columns: 1,
        cells: files.into_iter().map(|file| (1, file.to_vec())).collect(),
    });
    // SAFETY: see the top of the file.
    handle(unsafe { outcome(rows, error) })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn rd_remove(
    client: &Client,
    paths: *const Bytes,
    count: usize,
    together: bool,
    error: *mut *mut Error,
) {
    let _opener = client.activate();
    if count == 0 {
        return;
    }
    // SAFETY: the caller passes `count` paths.
    let paths = unsafe { std::slice::from_raw_parts(paths, count) };
    // SAFETY: as above.
    let paths: Vec<ByteString> = paths.iter().map(|path| unsafe { path.get() }.into()).collect();
    let result = file_system(&paths[0]).and_then(|system| {
        if together {
            system.remove_files(&paths)
        } else {
            system.remove(&paths[0])
        }
    });
    // SAFETY: see the top of the file.
    unsafe { outcome(result, error) };
}
