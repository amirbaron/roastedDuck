//! `read_avro` and `read_single_avro_file`: a scan of any number of files, whose blocks several
//! threads decode at once.

use std::any::Any;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use roastedduck_common::{ByteString, Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use roastedduck_csv::multi_file::column_mapper::{
    ColumnCast, ColumnMapper, FileColumn, MappedColumn, ReaderKind, column_not_found,
};
use roastedduck_csv::multi_file::{
    COLUMN_IDENTIFIER_FILE_INDEX, COLUMN_IDENTIFIER_FILENAME, FileEntry, FileList, MultiFileBindData,
    MultiFileOptions, bind_options, combine_union_types, dynamic_to_string, estimate_rows,
    file_argument_types, file_entries, hive_parse, known_column_value, multi_file_parameters,
    multi_file_virtual_columns,
};
use roastedduck_csv::read_csv::{client_context, transform_string_to_logical_type};
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_function::file_system::verify_can_access_file;
use roastedduck_function::{
    FileFilterPushdown, FunctionClient, FunctionData, ParallelScanGlobal, ParallelScanLocal,
    ParallelTableScan, ScanMetrics, TableFunction, TableFunctionBindInput, TableFunctionBindOutput,
    TableFunctionSet, TableScanState,
};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

use super::decode::{Input, prefixed};
use super::file::{AvroFile, Block, BlockCursor};
use super::layout::{Layout, Rows};

const SINGLE_FILE: &str = "read_single_avro_file";
/// A further thread is worth its while for about this many bytes of a file.
const BYTES_PER_THREAD: u64 = 64 << 10;

/// What the caller or a directory listing says of a file.
#[derive(Clone, Debug, Default)]
struct FileHints {
    size: Option<u64>,
    /// Whether to check that cached data of the file is current.
    validate_cache: Option<bool>,
}

impl FileHints {
    fn from_entry(entry: &FileEntry) -> Result<Self> {
        let size = entry.option("file_size", &LogicalType::UBIGINT)?;
        let validate_cache = entry.option("validate_external_file_cache", &LogicalType::BOOLEAN)?;
        Ok(Self {
            size: size.and_then(|value| value.as_u64()),
            validate_cache: validate_cache.and_then(|value| value.as_bool()),
        })
    }
}

/// A file whose header is read, and its columns.
#[derive(Debug)]
struct OpenFile {
    file: AvroFile,
    layout: Layout,
}

impl OpenFile {
    fn new(path: &[u8], hints: &FileHints) -> Result<Self> {
        let file = AvroFile::open(path, hints.validate_cache)?;
        let layout = Layout::new(&file.schema)?;
        Ok(Self { file, layout })
    }

    fn names_and_types(&self) -> (Vec<ByteString>, Vec<LogicalType>) {
        self.layout
            .columns
            .iter()
            .map(|column| (column.name.clone(), column.logical_type.clone()))
            .unzip()
    }
}

/// The bind data of a scan.
#[derive(Debug)]
struct AvroScan {
    files: FileList,
    hints: Vec<FileHints>,
    /// What `EXPLAIN ANALYZE` shows of the files.
    display: Vec<ByteString>,
    options: MultiFileOptions,
    columns: MultiFileBindData,
    names: Vec<ByteString>,
    types: Vec<LogicalType>,
    /// The files that the bind opened, until a scan reads them.
    opened: Mutex<Vec<Option<Arc<OpenFile>>>>,
    casts: Arc<CastFunctionSet>,
    client: Arc<FunctionClient>,
}

impl FunctionData for AvroScan {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn supports_statement_cache(&self) -> bool {
        false
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn scan_data(bind_data: Option<&dyn FunctionData>) -> Result<&AvroScan> {
    bind_data
        .and_then(|data| data.as_any().downcast_ref::<AvroScan>())
        .ok_or_else(|| Error::internal("Avro scan without bind data"))
}

impl AvroScan {
    /// The scan of only the files at the positions `keep`.
    fn with_files(&self, keep: &[usize]) -> Self {
        let files: Vec<_> = keep
            .iter()
            .map(|&index| self.files.files[index].clone())
            .collect();
        let opened = lock(&self.opened);
        Self {
            display: files.clone(),
            files: FileList { files },
            hints: keep.iter().map(|&index| self.hints[index].clone()).collect(),
            options: self.options.clone(),
            columns: self.columns.clone(),
            names: self.names.clone(),
            types: self.types.clone(),
            opened: Mutex::new(keep.iter().map(|&index| opened[index].clone()).collect()),
            casts: Arc::clone(&self.casts),
            client: Arc::clone(&self.client),
        }
    }

    fn column_type(&self, id: u64) -> LogicalType {
        match id {
            COLUMN_IDENTIFIER_FILENAME => LogicalType::VARCHAR,
            COLUMN_IDENTIFIER_FILE_INDEX => LogicalType::UBIGINT,
            _ => usize::try_from(id)
                .ok()
                .and_then(|index| self.types.get(index).cloned())
                .unwrap_or(LogicalType::BOOLEAN),
        }
    }

    fn open(&self, index: usize) -> Result<Arc<OpenFile>> {
        if let Some(file) = lock(&self.opened)[index].take() {
            return Ok(file);
        }
        OpenFile::new(&self.files.files[index], &self.hints[index]).map(Arc::new)
    }
}

/// The files of the argument `value`, their hints, and the paths as given.
fn expand(
    name: &str,
    value: &Value,
    allow_empty: bool,
) -> Result<(FileList, Vec<FileHints>, Vec<ByteString>)> {
    if name == SINGLE_FILE {
        if value.is_null() {
            return Err(Error::invalid_input("A file cannot be NULL"));
        }
        let ty = value.logical_type();
        if !matches!(
            ty.id(),
            LogicalTypeId::Varchar | LogicalTypeId::Struct | LogicalTypeId::Variant
        ) {
            return Err(Error::invalid_input(format!(
                "A file must be a VARCHAR path or a STRUCT with a \"filename\" field, not {ty}"
            )));
        }
        let entry = FileEntry::single(name, value)?;
        let hints = FileHints::from_entry(&entry)?;
        verify_can_access_file(&entry.path)?;
        let files = FileList {
            files: vec![entry.path.clone()],
        };
        return Ok((files, vec![hints], vec![entry.path]));
    }
    let mut files = Vec::new();
    let mut hints = Vec::new();
    let mut paths = Vec::new();
    for entry in file_entries(name, value)? {
        let options = FileHints::from_entry(&entry)?;
        for file in entry.expand(None, allow_empty)? {
            hints.push(FileHints {
                size: options
                    .size
                    .map_or_else(|| entry.listed_size(&file), |size| Ok(Some(size)))?,
                ..options.clone()
            });
            files.push(file);
        }
        paths.push(entry.path);
    }
    if files.is_empty() && !allow_empty {
        return Err(Error::new(
            ErrorKind::Io,
            format!("\"{name}\" needs at least one file to read"),
        ));
    }
    Ok((FileList { files }, hints, paths))
}

fn bind(function: &str, input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let context = client_context(input)?;
    let casts = &context.casts;
    let mut options = MultiFileOptions::default();
    for (name, value) in input.named_parameters {
        if name.eq_ignore_ascii_case(b"file_row_number") {
            if value.as_bool() == Some(true) {
                return Err(Error::binder(
                    "The file_row_number option is not supported by this reader",
                ));
            }
        } else if !options.parse_mapping(name, value, context)? {
            options.parse_option(name, value, &|name| {
                transform_string_to_logical_type(context, name)
            })?;
        }
    }
    options.check_mapping()?;
    let file = input
        .inputs
        .first()
        .ok_or_else(|| Error::internal("read_avro without a file"))?;
    let (files, hints, display) = expand(function, file, options.allow_empty)?;
    if function == SINGLE_FILE || files.files.is_empty() {
        options.auto_detect_hive_partitioning = false;
        options.hive_partitioning = false;
    }
    options.auto_detect_hive_partitioning(&files, casts)?;

    let mut opened = vec![None; files.files.len()];
    let (mut names, mut types) = if files.files.is_empty() {
        (vec!["empty".into()], vec![LogicalType::BOOLEAN])
    } else if !options.schema.is_empty() {
        options
            .schema
            .iter()
            .map(|column| (column.name.clone(), column.logical_type.clone()))
            .unzip()
    } else if options.union_by_name {
        let (mut names, mut types, mut positions) = (Vec::new(), Vec::new(), HashMap::new());
        for ((slot, path), hints) in opened.iter_mut().zip(&files.files).zip(&hints) {
            let file = slot.insert(Arc::new(OpenFile::new(path, hints)?));
            let (file_names, file_types) = file.names_and_types();
            combine_union_types(&file_names, &file_types, &mut types, &mut names, &mut positions);
        }
        (names, types)
    } else {
        opened[0]
            .insert(Arc::new(OpenFile::new(&files.files[0], &hints[0])?))
            .names_and_types()
    };
    let columns = bind_options(&options, &files, &mut types, &mut names)?;
    options.verify_column_statistics(&names, &types, casts)?;
    Ok(TableFunctionBindOutput {
        names: names.clone(),
        return_types: types.clone(),
        bind_data: Some(Arc::new(AvroScan {
            files,
            hints,
            display,
            options,
            columns,
            names,
            types,
            opened: Mutex::new(opened),
            casts: Arc::clone(casts),
            client: Arc::clone(&context.function_client),
        })),
    })
}

/// Where a scanned column comes from in one file.
#[derive(Debug)]
enum Source {
    /// The column at a position of the columns read of the file.
    Column {
        position: usize,
        cast: Option<Box<ColumnCast>>,
    },
    Constant(Value),
}

/// A file that threads take blocks of.
#[derive(Debug)]
struct FileScan {
    index: usize,
    file: Arc<OpenFile>,
    sources: Vec<Source>,
    /// The columns of the file that are read.
    columns: Vec<usize>,
    blocks: Mutex<(BlockCursor, u64)>,
}

/// The value of the hive partition `key` for the file at `path`.
fn hive_value(data: &AvroScan, path: &[u8], key: &ByteString) -> Result<Value> {
    let value = hive_parse(path).remove(key).unwrap_or_default();
    data.options.hive_partition_value(&value, key, &data.casts)
}

impl FileScan {
    fn open(data: &AvroScan, index: usize, column_ids: &[u64]) -> Result<Self> {
        let path = &data.files.files[index];
        let file = data.open(index)?;
        let mapper = ColumnMapper {
            casts: &data.casts,
            client: &data.client,
            union_by_name: data.options.union_by_name,
        };
        let file_columns: &[FileColumn] = &file.layout.columns;
        let mut columns = Vec::new();
        let mut sources = Vec::with_capacity(column_ids.len());
        for &id in column_ids {
            sources.push(match (id, usize::try_from(id)) {
                (COLUMN_IDENTIFIER_FILENAME, _) => Source::Constant(Value::try_varchar(path)?),
                (COLUMN_IDENTIFIER_FILE_INDEX, _) => Source::Constant(Value::ubigint(index as u64)),
                (_, Ok(column)) if data.columns.filename_idx == Some(column) => {
                    Source::Constant(Value::try_varchar(path)?)
                }
                (_, Ok(column)) if column < data.names.len() => {
                    let partitions = &data.columns.hive_partitioning_indexes;
                    if let Some((key, _)) = partitions.iter().find(|(_, index)| *index == column) {
                        Source::Constant(hive_value(data, path, key)?)
                    } else {
                        let (name, target) = (&data.names[column], &data.types[column]);
                        let definition = data.options.schema.get(column);
                        match mapper
                            .map(file_columns, name, target, definition, &[])?
                            .ok_or_else(|| {
                                let first = data.files.first_file().unwrap_or_default();
                                column_not_found(file_columns, name, path, first)
                            })? {
                            MappedColumn::Constant(value) => Source::Constant(value),
                            MappedColumn::Column { index, cast } => {
                                let position = columns.iter().position(|column| *column == index);
                                Source::Column {
                                    position: position.unwrap_or_else(|| {
                                        columns.push(index);
                                        columns.len() - 1
                                    }),
                                    cast,
                                }
                            }
                        }
                    }
                }
                _ => Source::Constant(Value::null(LogicalType::BOOLEAN)),
            });
        }
        let blocks = Mutex::new((file.file.blocks(columns.is_empty()), 0));
        Ok(Self {
            index,
            file,
            sources,
            columns,
            blocks,
        })
    }

    /// The next block and its number.
    fn next_block(&self) -> Result<Option<(Block, u64)>> {
        let (cursor, next) = &mut *lock(&self.blocks);
        let Some(block) = self.file.file.next_block(cursor)? else {
            return Ok(None);
        };
        *next += 1;
        Ok(Some((block, *next - 1)))
    }
}

/// The files between the first with blocks left and the last one opened.
#[derive(Debug, Default)]
struct Queue {
    next_file: usize,
    /// The files in their order, `None` while a thread opens one.
    open: VecDeque<(usize, Option<Arc<FileScan>>)>,
    failed: bool,
}

/// The state that the threads of a scan share.
#[derive(Debug)]
struct Global {
    column_ids: Vec<u64>,
    queue: Mutex<Queue>,
    /// Notified when a file is opened, or failed to.
    opened: Condvar,
    max_threads: usize,
}

impl Global {
    fn new(data: &AvroScan, column_ids: &[u64]) -> Self {
        let opened = lock(&data.opened);
        let threads = data
            .hints
            .iter()
            .zip(&*opened)
            .fold(0, |threads: u64, (hints, file)| {
                let size = file.as_ref().map(|file| file.file.size).or(hints.size);
                threads.saturating_add(size.unwrap_or(0) / BYTES_PER_THREAD + 1)
            });
        Self {
            column_ids: column_ids.to_vec(),
            queue: Mutex::default(),
            opened: Condvar::new(),
            max_threads: usize::try_from(threads.max(1)).unwrap_or(usize::MAX),
        }
    }

    /// A block for a thread that last read of the file `current`. The blocks a thread gets
    /// follow each other in the order of the rows.
    fn next_block(&self, data: &AvroScan, current: usize) -> Result<Option<(Arc<FileScan>, Block, u64)>> {
        let mut queue = lock(&self.queue);
        loop {
            if queue.failed {
                return Ok(None);
            }
            let later = queue.open.iter().filter(|(index, _)| *index >= current);
            if let Some(scan) = later.clone().find_map(|(_, scan)| scan.clone()) {
                drop(queue);
                if let Some((block, number)) = scan.next_block()? {
                    return Ok(Some((scan, block, number)));
                }
                queue = lock(&self.queue);
                queue.open.retain(|(index, _)| *index != scan.index);
            } else if queue.next_file < data.files.files.len() {
                let index = queue.next_file;
                queue.next_file += 1;
                queue.open.push_back((index, None));
                drop(queue);
                let scan = FileScan::open(data, index, &self.column_ids)?;
                queue = lock(&self.queue);
                if let Some((_, slot)) = queue.open.iter_mut().find(|(other, _)| *other == index) {
                    *slot = Some(Arc::new(scan));
                }
                self.opened.notify_all();
            } else if later.count() > 0 {
                // Another thread is opening the last file.
                queue = self.opened.wait(queue).unwrap_or_else(PoisonError::into_inner);
            } else {
                return Ok(None);
            }
        }
    }

    fn fail(&self) {
        lock(&self.queue).failed = true;
        self.opened.notify_all();
    }
}

/// The block a thread reads.
#[derive(Debug)]
struct BlockScan {
    scan: Arc<FileScan>,
    block: Block,
    /// The bytes of the rows if the block is compressed.
    decompressed: Option<Vec<u8>>,
    position: usize,
    rows_left: u64,
    batch: u64,
}

/// The state of a thread of a scan.
#[derive(Debug, Default)]
struct Local {
    block: Option<BlockScan>,
    /// The file last read of, and the vectors for its columns.
    rows: Option<(usize, Rows)>,
    batch: u64,
    rows_scanned: u64,
}

impl Local {
    fn scan(&mut self, data: &AvroScan, global: &Global, chunk: &mut DataChunk) -> Result<bool> {
        let block = match &mut self.block {
            Some(block) if block.rows_left > 0 => block,
            block => {
                *block = None;
                let current = self.rows.as_ref().map_or(0, |(file, _)| *file);
                let Some((scan, next, number)) = global.next_block(data, current)? else {
                    return Ok(false);
                };
                if self.rows.as_ref().is_none_or(|(file, _)| *file != scan.index) {
                    self.rows = Some((scan.index, scan.file.layout.rows(&scan.columns)));
                }
                let decompressed = if scan.columns.is_empty() {
                    None
                } else {
                    match scan.file.file.codec().decompress(next.bytes())? {
                        Cow::Owned(bytes) => Some(bytes),
                        Cow::Borrowed(_) => None,
                    }
                };
                block.insert(BlockScan {
                    batch: (scan.index as u64) << 32 | number,
                    rows_left: next.rows,
                    scan,
                    block: next,
                    decompressed,
                    position: 0,
                })
            }
        };
        let rows = &mut self
            .rows
            .as_mut()
            .ok_or_else(|| Error::internal("Avro scan without columns"))?
            .1;
        let (count, vectors) = block.read(rows)?;
        self.batch = block.batch;
        self.rows_scanned += count as u64;
        *chunk = block.scan.chunk(data, &global.column_ids, &vectors, count)?;
        Ok(true)
    }
}

impl BlockScan {
    /// Reads the next rows.
    fn read(&mut self, rows: &mut Rows) -> Result<(usize, Vec<Vector>)> {
        let count = self.rows_left.min(STANDARD_VECTOR_SIZE as u64) as usize;
        self.rows_left -= count as u64;
        if self.scan.columns.is_empty() {
            return Ok((count, Vec::new()));
        }
        let bytes = self.decompressed.as_deref().unwrap_or_else(|| self.block.bytes());
        let mut input = Input::at(bytes, self.position);
        for _ in 0..count {
            rows.read(&self.scan.file.layout, &mut input)
                .map_err(|error| *prefixed("Cannot decode Avro file block: ", error))?;
        }
        if self.rows_left == 0 && !input.is_finished() {
            return Err(Error::invalid_input("Avro file block contains trailing data"));
        }
        self.position = input.position();
        Ok((count, rows.finish()?))
    }
}

impl FileScan {
    /// The scanned columns of rows, given the `vectors` read.
    fn chunk(
        &self,
        data: &AvroScan,
        column_ids: &[u64],
        vectors: &[Vector],
        count: usize,
    ) -> Result<DataChunk> {
        let reader = ReaderKind {
            name: "Avro",
            table_columns: &[],
        };
        let path = &data.files.files[self.index];
        let columns = self
            .sources
            .iter()
            .enumerate()
            .map(|(index, source)| match source {
                Source::Constant(value) => Vector::constant(value),
                Source::Column { position, cast: None } => Ok(vectors[*position].clone()),
                Source::Column {
                    position,
                    cast: Some(cast),
                } => {
                    let target = data.column_type(column_ids[index]);
                    cast.execute(&reader, path, index, &vectors[*position], &target, count)
                }
            })
            .collect::<Result<_>>()?;
        Ok(DataChunk::new(columns, count))
    }
}

fn global_state(global: &ParallelScanGlobal) -> Result<&Global> {
    global
        .downcast_ref::<Global>()
        .ok_or_else(|| Error::internal("Avro scan without its global state"))
}

fn scan_chunk(data: &AvroScan, global: &Global, local: &mut Local, chunk: &mut DataChunk) -> Result<bool> {
    let result = local.scan(data, global, chunk);
    if result.is_err() {
        global.fail();
    }
    result
}

fn parallel_scan() -> ParallelTableScan {
    ParallelTableScan {
        init_global: Arc::new(|data, column_ids, _, _| {
            Ok(Arc::new(Global::new(scan_data(data)?, column_ids)) as ParallelScanGlobal)
        }),
        init_local: Arc::new(|_| Ok(Box::new(Local::default()) as ParallelScanLocal)),
        scan: Arc::new(|data, _, global, local, chunk| {
            let local = local
                .downcast_mut::<Local>()
                .ok_or_else(|| Error::internal("Avro scan without its local state"))?;
            scan_chunk(scan_data(data)?, global_state(global)?, local, chunk)
        }),
        max_threads: Arc::new(|global| global_state(global).map_or(1, |global| global.max_threads)),
        batch_index: Arc::new(|_, local| local.downcast_ref::<Local>().map_or(0, |local| local.batch)),
        partition_data: None,
        dynamic_to_string: Some(Arc::new(|data, global| {
            let (Ok(data), Ok(global)) = (scan_data(data), global_state(global)) else {
                return Vec::new();
            };
            dynamic_to_string(lock(&global.queue).next_file, &data.display)
        })),
        metrics: Some(Arc::new(|_, local| ScanMetrics {
            rows_scanned: local
                .downcast_ref::<Local>()
                .map_or(0, |local| local.rows_scanned),
            ..ScanMetrics::default()
        })),
    }
}

/// The scan of a single thread, which has both states.
fn scan(
    data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = scan_data(data)?;
    let state = state
        .local
        .get_or_insert_with(|| Box::new((Global::new(data, column_ids), Local::default())));
    let (global, local) = state
        .downcast_mut::<(Global, Local)>()
        .ok_or_else(|| Error::internal("Avro scan without its state"))?;
    let more = scan_chunk(data, global, local, chunk)?;
    if !more {
        let columns = column_ids
            .iter()
            .map(|&id| Vector::constant_null(data.column_type(id)))
            .collect();
        *chunk = DataChunk::new(columns, 0);
    }
    Ok(more)
}

/// Filters on the names of the files and their hive partitions leave files out.
fn file_filter_pushdown() -> FileFilterPushdown {
    FileFilterPushdown {
        files: Arc::new(|data| {
            let data = data.as_any().downcast_ref::<AvroScan>()?;
            (data.options.hive_partitioning || data.options.filename).then(|| data.files.files.clone())
        }),
        known_value: Arc::new(|data, path, index, ty| {
            let data = scan_data(Some(data))?;
            known_column_value(&data.columns, &data.casts, path, index, ty)
        }),
        with_files: Arc::new(|data, keep| {
            Ok(Arc::new(scan_data(Some(data))?.with_files(keep)) as Arc<dyn FunctionData>)
        }),
    }
}

fn function(name: &'static str, argument: LogicalType) -> TableFunction {
    let mut function = TableFunction::new(name, vec![argument])
        .with_bind(move |input| bind(name, input))
        .with_scan(scan)
        .with_cardinality(|data| estimate_rows(scan_data(data).ok()?.hints.iter().map(|hints| hints.size)));
    function.projection_pushdown = true;
    function.projected_output = true;
    function.empty_column = true;
    function.parallel_scan = Some(parallel_scan());
    if name != SINGLE_FILE {
        function.named_parameters = multi_file_parameters();
        function.get_virtual_columns = Some(Arc::new(|data| {
            let filename = scan_data(data).is_ok_and(|data| data.columns.filename_idx.is_some());
            multi_file_virtual_columns(filename)
        }));
        function.file_filter_pushdown = Some(file_filter_pushdown());
    }
    function
}

pub(super) fn functions() -> [TableFunctionSet; 2] {
    let mut files = TableFunctionSet::new("read_avro");
    for argument in file_argument_types() {
        files.add(function("read_avro", argument));
    }
    let mut single = TableFunctionSet::new(SINGLE_FILE);
    single.add(function(SINGLE_FILE, LogicalType::ANY));
    [files, single]
}
