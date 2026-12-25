//! `read_text` and `read_blob` (DuckDB's `function/table/read_file.cpp` and
//! `direct_file_reader.cpp`): one row per file with its name, content, size and
//! modification time, plus any hive partition columns.

use std::any::Any;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use roastedduck_common::{ByteString, Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use roastedduck_csv::multi_file::{
    MultiFileBindData, MultiFileOptions, bind_options, dynamic_to_string, expand_input, file_argument_types,
    hive_parse,
};
use roastedduck_csv::read_csv::transform_string_to_logical_type;
use roastedduck_function::caching_file_system::CachingFileHandle;
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_function::external_file_cache::CacheValidationMode;
use roastedduck_function::registered_files::{FileHandle, FileSystem};
use roastedduck_function::{
    FunctionData, ParallelScanGlobal, ParallelScanLocal, ParallelTableScan, ScanMetrics, TableFunction,
    TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet,
};
use roastedduck_types::{DataChunk, LogicalType, Timestamp, Value, Vector};

/// `ReadFileBindData::FILE_NAME_COLUMN` and the following file columns.
const FILE_NAME_COLUMN: usize = 0;
const FILE_CONTENT_COLUMN: usize = 1;
const FILE_SIZE_COLUMN: usize = 2;
const FILE_LAST_MODIFIED_COLUMN: usize = 3;

/// The bind data of a `read_text` / `read_blob` call (`ReadFileBindData` with the
/// multi-file bind data).
#[derive(Debug)]
struct ReadFileData {
    name: &'static str,
    content_type: LogicalType,
    files: Vec<roastedduck_common::ByteString>,
    types: Vec<LogicalType>,
    file_options: MultiFileOptions,
    reader_bind: MultiFileBindData,
    casts: Arc<CastFunctionSet>,
}

impl FunctionData for ReadFileData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn supports_statement_cache(&self) -> bool {
        false
    }
}

/// `MultiFileFunction::MultiFileBind` with `DirectMultiFileInfo`: the files of the
/// paths (globs matching nothing are allowed, `FileGlobOptions::ALLOW_EMPTY`) and the
/// file columns, then the auto-detected hive partition columns.
fn read_file_bind(
    name: &'static str,
    content_type: &LogicalType,
    input: &TableFunctionBindInput<'_>,
) -> Result<TableFunctionBindOutput> {
    let context = roastedduck_csv::read_csv::client_context(input)?;
    let first = input
        .inputs
        .first()
        .ok_or_else(|| Error::internal("read_file without a file argument"))?;
    let mut file_options = MultiFileOptions::default();
    for (key, value) in input.named_parameters {
        file_options.parse_option(key, value, &|text| {
            transform_string_to_logical_type(context, text)
        })?;
    }
    let file_list = expand_input(name, first, None, true)?;
    let mut names: Vec<roastedduck_common::ByteString>;
    let mut types;
    let mut reader_bind = MultiFileBindData::default();
    if file_options.allow_empty && file_list.files.is_empty() {
        // `MultiFileFunction::IsEmptyResult`: one BOOLEAN column named "empty", no rows.
        names = vec!["empty".into()];
        types = vec![LogicalType::BOOLEAN];
    } else {
        file_options.auto_detect_hive_partitioning(&file_list, &context.casts)?;
        names = ["filename", "content", "size", "last_modified"]
            .into_iter()
            .map(Into::into)
            .collect();
        types = vec![
            LogicalType::VARCHAR,
            content_type.clone(),
            LogicalType::BIGINT,
            LogicalType::TIMESTAMP_TZ,
        ];
        reader_bind = bind_options(&file_options, &file_list, &mut types, &mut names)?;
    }
    Ok(TableFunctionBindOutput {
        return_types: types.clone(),
        names,
        bind_data: Some(Arc::new(ReadFileData {
            name,
            content_type: content_type.clone(),
            files: file_list.files,
            types,
            file_options,
            reader_bind,
            casts: Arc::clone(&context.casts),
        })),
    })
}

fn io_error(message: roastedduck_common::ByteString) -> Error {
    Error::new_bytes(ErrorKind::Io, message)
}

/// `AssertMaxFileSize`.
fn assert_max_file_size(path: &[u8], size: u64) -> Result<()> {
    let max = u64::from(u32::MAX);
    if size > max {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "File '{path}' size ({}) exceeds maximum allowed file ({})",
            roastedduck_buffer::format_bytes(size),
            roastedduck_buffer::format_bytes(max)
        )));
    }
    Ok(())
}

/// A registered file a row reads its columns from. `DirectFileReader::Scan` opens the
/// file once, before its column loop.
enum OpenedFile {
    /// A remote file: direct I/O through the external file cache
    /// (`FILE_FLAGS_DIRECT_IO` with `CachingMode::CACHE_REMOTE_ONLY`).
    Remote(CachingFileHandle),
    Registered(Arc<dyn FileHandle>),
}

impl OpenedFile {
    fn open(filesystem: &dyn FileSystem, path: &[u8]) -> Result<Self> {
        if filesystem.is_remote() {
            let client = roastedduck_function::file_system::opener();
            return CachingFileHandle::open_direct(
                client.as_ref().and_then(|client| client.external_file_cache()),
                path,
                CacheValidationMode::of_client(client.as_deref()),
            )
            .map(Self::Remote);
        }
        roastedduck_function::file_system::verify_can_access_file(path)?;
        filesystem.open(path, false).map(Self::Registered)
    }

    fn size(&self) -> Result<u64> {
        match self {
            Self::Remote(handle) => handle.file_size(),
            Self::Registered(handle) => handle.size(),
        }
    }

    fn modified(&self) -> Result<i64> {
        match self {
            Self::Remote(handle) => handle.last_modified(),
            Self::Registered(handle) => handle.modified(),
        }
    }

    /// The `size` bytes of the file.
    fn content(&self, path: &[u8], size: u64) -> Result<Vec<u8>> {
        let capacity = usize::try_from(size).map_err(|_| Error::internal("file larger than memory"))?;
        let mut bytes = Vec::with_capacity(capacity);
        match self {
            Self::Remote(handle) => {
                // Read in batches of 128mb, each a range of the cache.
                const MAX_READ_SIZE: u64 = 128 << 20;
                while (bytes.len() as u64) < size {
                    let position = bytes.len() as u64;
                    let read = handle.read((size - position).min(MAX_READ_SIZE), position)?;
                    bytes.extend_from_slice(read.bytes());
                }
            }
            Self::Registered(handle) => {
                let cursor = roastedduck_function::registered_files::Cursor::new(Arc::clone(handle));
                roastedduck_common::profiling::TrackedReader(cursor)
                    .take(size)
                    .read_to_end(&mut bytes)
                    .map_err(|error| {
                        roastedduck_storage::file_system::callback_error(&error).unwrap_or_else(|| {
                            io_error(roastedduck_common::byte_format!(
                                "Could not read file \"{path}\": {error}"
                            ))
                        })
                    })?;
                if bytes.len() as u64 != size {
                    return Err(io_error(roastedduck_common::byte_format!(
                        "Could not read file \"{path}\": short read"
                    )));
                }
            }
        }
        Ok(bytes)
    }
}

/// The value of file column `column` of `path` (`DirectFileReader::Scan`); `opened`
/// keeps the file open for the row's other columns.
fn file_column(
    data: &ReadFileData,
    path: &[u8],
    column: usize,
    opened: &mut Option<OpenedFile>,
) -> Result<Value> {
    if column == FILE_NAME_COLUMN {
        return Value::try_varchar(path);
    }
    if let Some(filesystem) = roastedduck_function::registered_files::lookup(path) {
        let file = match opened {
            Some(file) => file,
            None => opened.insert(OpenedFile::open(&*filesystem, path)?),
        };
        return match column {
            FILE_CONTENT_COLUMN => {
                let size = file.size()?;
                assert_max_file_size(path, size)?;
                file_content(data, path, &file.content(path, size)?)
            }
            FILE_SIZE_COLUMN => Ok(Value::bigint(i64::try_from(file.size()?).unwrap_or(i64::MAX))),
            FILE_LAST_MODIFIED_COLUMN => Ok(Value::timestamp_tz(Timestamp(file.modified()?))),
            _ => Ok(Value::null(
                data.types.get(column).cloned().unwrap_or(LogicalType::SQLNULL),
            )),
        };
    }
    let metadata =
        std::fs::metadata(roastedduck_function::file_system::native_path(path)?).map_err(|error| {
            io_error(roastedduck_common::byte_format!(
                "Cannot open file \"{path}\": {}",
                roastedduck_common::os_error_text(&error)
            ))
        })?;
    Ok(match column {
        FILE_CONTENT_COLUMN => {
            assert_max_file_size(path, metadata.len())?;
            let started = std::time::Instant::now();
            let bytes =
                std::fs::read(roastedduck_function::file_system::native_path(path)?).map_err(|error| {
                    io_error(roastedduck_common::byte_format!(
                        "Could not read file \"{path}\": {error}"
                    ))
                })?;
            roastedduck_common::profiling::track_read(bytes.len() as u64, started.elapsed());
            assert_max_file_size(path, bytes.len() as u64)?;
            file_content(data, path, &bytes)?
        }
        FILE_SIZE_COLUMN => Value::bigint(i64::try_from(metadata.len()).unwrap_or(i64::MAX)),
        FILE_LAST_MODIFIED_COLUMN => {
            let (last_modified, _) = roastedduck_function::caching_file_system::file_version(&metadata);
            Value::timestamp_tz(Timestamp(last_modified))
        }
        _ => Value::null(data.types.get(column).cloned().unwrap_or(LogicalType::SQLNULL)),
    })
}

fn file_content(data: &ReadFileData, path: &[u8], bytes: &[u8]) -> Result<Value> {
    if data.content_type == LogicalType::VARCHAR {
        let text = std::str::from_utf8(bytes).map_err(|_| {
            Error::invalid_input(roastedduck_common::byte_format!(
                "{}: could not read content of file '{path}' as valid UTF-8 encoded text. You may want to \
                 use read_blob instead.",
                data.name
            ))
        })?;
        Ok(Value::varchar(text))
    } else {
        Ok(Value::blob(bytes))
    }
}

/// The value of column `column` for `path`: a file column or a hive partition value.
fn column_value(
    data: &ReadFileData,
    path: &[u8],
    column: usize,
    opened: &mut Option<OpenedFile>,
) -> Result<Value> {
    if let Some((key, _)) = data
        .reader_bind
        .hive_partitioning_indexes
        .iter()
        .find(|(_, index)| *index == column)
    {
        let partitions = hive_parse(path);
        let value = partitions
            .get(key)
            .map_or(b"".as_slice(), roastedduck_common::ByteString::as_bytes);
        return data.file_options.hive_partition_value(value, key, &data.casts);
    }
    file_column(data, path, column, opened)
}

/// The files of a scan, which its threads take in order.
struct ReadFileGlobal {
    next_file: AtomicUsize,
    file_count: usize,
}

/// The state of one thread.
#[derive(Default)]
struct ReadFileLocal {
    /// The first file of the current chunk.
    batch_index: u64,
    rows_scanned: u64,
}

fn read_file_data(bind_data: Option<&dyn FunctionData>) -> Result<&ReadFileData> {
    bind_data
        .and_then(|data| data.as_any().downcast_ref::<ReadFileData>())
        .ok_or_else(|| Error::internal("read_file scan without bind data"))
}

/// Whether a column is NULL because its file system does not know the value or gives no valid time.
fn is_unknown(column: usize, error: &Error) -> bool {
    match error.kind() {
        ErrorKind::NotImplemented => true,
        ErrorKind::Conversion => column == FILE_LAST_MODIFIED_COLUMN,
        _ => false,
    }
}

/// `DirectFileReader::Scan`: only the requested columns are read (projection pushdown).
/// Files are read one at a time, so that a thread holds the content of a single file.
fn read_file_scan(
    bind_data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    global: &ParallelScanGlobal,
    local: &mut ParallelScanLocal,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = read_file_data(bind_data)?;
    let (Some(global), Some(local)) = (
        global.downcast_ref::<ReadFileGlobal>(),
        local.downcast_mut::<ReadFileLocal>(),
    ) else {
        return Err(Error::internal("read_file scan state"));
    };
    let requires_open = column_ids.iter().any(|column| matches!(*column, 1..=3));
    // Without the content a row takes the file's metadata as a whole, which fails as a whole.
    let with_content = column_ids.contains(&(FILE_CONTENT_COLUMN as u64));
    let batch_size = if requires_open { 1 } else { STANDARD_VECTOR_SIZE };
    let mut paths = Vec::new();
    while paths.is_empty() {
        let start = global.next_file.fetch_add(batch_size, Ordering::Relaxed);
        if start >= data.files.len() {
            return Ok(false);
        }
        let end = (start + batch_size).min(data.files.len());
        local.batch_index = start as u64;
        for path in &data.files[start..end] {
            // DirectFileReader verifies remote existence even for a filename-only scan.
            // Content/metadata projections still open normally and propagate open errors.
            if !requires_open
                && let Some(filesystem) = roastedduck_function::registered_files::lookup(path)
                && filesystem.is_remote()
            {
                roastedduck_function::file_system::verify_can_access_file(path)?;
                if !filesystem.is_file(path).unwrap_or(false) {
                    continue;
                }
            }
            paths.push(path);
        }
    }
    let rows = paths.len();
    let mut columns: Vec<Vector> = data
        .types
        .iter()
        .map(|ty| Vector::constant_null(ty.clone()))
        .collect();
    let mut filled = vec![false; columns.len()];
    let mut opened: Vec<Option<OpenedFile>> = paths.iter().map(|_| None).collect();
    for &column_id in column_ids {
        let Ok(column) = usize::try_from(column_id) else {
            continue;
        };
        if column >= columns.len() || filled[column] {
            continue;
        }
        let mut vector = Vector::flat(data.types[column].clone(), rows);
        for (row, path) in paths.iter().enumerate() {
            let value = match column_value(data, path, column, &mut opened[row]) {
                Err(error) if with_content && is_unknown(column, &error) => Value::default(),
                value => value?,
            };
            if value.is_null() {
                vector.set_null(row);
            } else {
                vector.set_value(row, &value)?;
            }
        }
        columns[column] = vector;
        filled[column] = true;
    }
    local.rows_scanned += rows as u64;
    *chunk = DataChunk::new(columns, rows);
    Ok(true)
}

/// `MultiFileGetMetrics`: the number of files opened and the first file names.
fn read_file_dynamic_to_string(
    bind_data: Option<&dyn FunctionData>,
    global: &ParallelScanGlobal,
) -> Vec<(ByteString, ByteString)> {
    let (Ok(data), Some(global)) = (read_file_data(bind_data), global.downcast_ref::<ReadFileGlobal>())
    else {
        return Vec::new();
    };
    let files_loaded = global.next_file.load(Ordering::Relaxed).min(global.file_count);
    dynamic_to_string(files_loaded, &data.files)
}

/// The scan of `read_text` and `read_blob`, a file per thread.
fn read_file_parallel_scan() -> ParallelTableScan {
    ParallelTableScan {
        init_global: Arc::new(|bind_data, _, _, _| {
            Ok(Arc::new(ReadFileGlobal {
                next_file: AtomicUsize::new(0),
                file_count: read_file_data(bind_data)?.files.len(),
            }) as ParallelScanGlobal)
        }),
        init_local: Arc::new(|_| Ok(Box::new(ReadFileLocal::default()) as ParallelScanLocal)),
        scan: Arc::new(read_file_scan),
        max_threads: Arc::new(|global| {
            global
                .downcast_ref::<ReadFileGlobal>()
                .map_or(1, |global| global.file_count.max(1))
        }),
        batch_index: Arc::new(|_, local| {
            local
                .downcast_ref::<ReadFileLocal>()
                .map_or(0, |local| local.batch_index)
        }),
        partition_data: None,
        dynamic_to_string: Some(Arc::new(read_file_dynamic_to_string)),
        metrics: Some(Arc::new(|_, local| ScanMetrics {
            rows_scanned: local
                .downcast_ref::<ReadFileLocal>()
                .map_or(0, |local| local.rows_scanned),
            ..ScanMetrics::default()
        })),
    }
}

/// One overload of `read_text` / `read_blob` (`MultiFileReader::CreateFunctionSet`). A call
/// returns one row per file, so of the multi-file options it only takes `allow_empty`.
fn read_file_function(
    name: &'static str,
    content_type: &LogicalType,
    argument: LogicalType,
) -> TableFunction {
    let content_type = content_type.clone();
    let mut function = TableFunction::new(name, vec![argument])
        .with_bind(move |input| read_file_bind(name, &content_type, input));
    function.parallel_scan = Some(read_file_parallel_scan());
    function.named_parameters = vec![("allow_empty".to_owned(), LogicalType::BOOLEAN)];
    function.projection_pushdown = true;
    function
}

/// `read_text` and `read_blob`.
pub fn read_file_functions() -> Vec<TableFunctionSet> {
    [
        ("read_text", LogicalType::VARCHAR),
        ("read_blob", LogicalType::BLOB),
    ]
    .into_iter()
    .map(|(name, content_type)| {
        let mut set = TableFunctionSet::new(name);
        for argument in file_argument_types() {
            set.add(read_file_function(name, &content_type, argument));
        }
        set
    })
    .collect()
}
