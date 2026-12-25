//! `read_duckdb` (DuckDB's `function/table/read_duckdb.cpp`: `DuckDBMultiFileInfo`,
//! `DuckDBReader` and the parts of `MultiFileFunction` they rely on): reads a table of
//! one or more DuckDB database files. Each file is attached read-only and hidden for as
//! long as it is read, and its table is scanned with the storage's table scan.

use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};

use roastedduck_catalog::{CatalogEntry, EntryKind, Transaction};
use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE, byte_format};
use roastedduck_csv::multi_file::{
    COLUMN_IDENTIFIER_FILE_INDEX, COLUMN_IDENTIFIER_FILENAME, FileList, MultiFileBindData, MultiFileOptions,
    bind_column_statistics, bind_options, combine_union_types, expand_input, file_argument_types, hive_parse,
    multi_file_parameters, parse_paths,
};
use roastedduck_function::cast::{BoundCastInfo, CastFunctionSet, CastParameters};
use roastedduck_function::{
    FunctionData, ParallelScanGlobal, ParallelScanLocal, ParallelTableScan, ScanMetrics, TableFunction,
    TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet,
};
use roastedduck_planner::ClientContext;
use roastedduck_planner::operator::{COLUMN_IDENTIFIER_EMPTY, COLUMN_IDENTIFIER_ROW_ID};
use roastedduck_storage::statistics::BaseStatistics;
use roastedduck_storage::{DataTable, ParallelTableScanState, StorageIndex, TableFilter, TableFilterSet};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use crate::AccessMode;
use crate::attached::{AttachOptions, AttachedDatabase};
use crate::database::{Database, DatabaseInstance};

const FUNCTION_NAME: &str = "read_duckdb";

/// The table selection of a `read_duckdb` call (`DuckDBFileReaderOptions`).
#[derive(Clone, Debug, Default)]
struct ReaderOptions {
    schema_name: ByteString,
    table_name: ByteString,
}

impl ReaderOptions {
    /// `DuckDBFileReaderOptions::Matches`.
    fn matches(&self, schema: &[u8], table: &[u8]) -> bool {
        (self.schema_name.is_empty() || schema.eq_ignore_ascii_case(&self.schema_name))
            && (self.table_name.is_empty() || table.eq_ignore_ascii_case(&self.table_name))
    }

    /// `DuckDBFileReaderOptions::HasSelection`.
    fn has_selection(&self) -> bool {
        !self.table_name.is_empty() || !self.schema_name.is_empty()
    }

    /// `DuckDBFileReaderOptions::PrintOptions` (a schema alone keeps its trailing `", "`).
    fn print_options(&self) -> ByteString {
        let mut options = ByteString::new();
        if !self.schema_name.is_empty() {
            options = byte_format!("schema_name=\"{}\"", self.schema_name);
        }
        if !options.is_empty() {
            options.push_bytes(", ");
        }
        if !self.table_name.is_empty() {
            options = byte_format!("{options}table_name=\"{}\"", self.table_name);
        }
        options
    }

    /// `DuckDBFileReaderOptions::GetCandidates`: the tables of the file, qualified by
    /// their schema when the name occurs in several schemas.
    fn candidates(&self, tables: &[(ByteString, ByteString)]) -> ByteString {
        if tables.is_empty() {
            return ByteString::new();
        }
        let mut counts: BTreeMap<ByteString, usize> = BTreeMap::new();
        for (_, table) in tables {
            *counts.entry(table.to_ascii_lowercase()).or_default() += 1;
        }
        let candidates: Vec<ByteString> = tables
            .iter()
            .map(|(schema, table)| {
                if counts.get(&table.to_ascii_lowercase()).copied().unwrap_or(0) > 1 {
                    byte_format!("{schema}.{table}")
                } else {
                    table.clone()
                }
            })
            .collect();
        let mut search_term = self.schema_name.clone();
        if !search_term.is_empty() {
            search_term.push(b'.');
        }
        search_term.push_bytes(&self.table_name);
        roastedduck_common::string_util::candidates_error_message_bytes(
            &candidates,
            &search_term,
            b"Candidates",
        )
    }
}

/// A file attached for reading (`AttachedDatabaseWrapper`): detached again once no reader
/// uses it.
#[derive(Debug)]
pub(crate) struct ReaderDatabase {
    database: Arc<AttachedDatabase>,
    instance: Weak<DatabaseInstance>,
}

impl Drop for ReaderDatabase {
    /// `AttachedDatabaseWrapper::~AttachedDatabaseWrapper`.
    fn drop(&mut self) {
        if let Some(instance) = self.instance.upgrade() {
            instance.databases.detach_if_current(&self.database, false);
        }
    }
}

/// The reader of one database file (`DuckDBReader`): the attached file and the table
/// it reads.
#[derive(Debug)]
struct DuckDbReader {
    path: ByteString,
    #[allow(dead_code, reason = "keeps the file attached while the reader lives")]
    database: Arc<ReaderDatabase>,
    /// The table's entry (`AttachedDatabaseWrapper::table_entry`).
    table: Arc<CatalogEntry>,
    /// The table's columns (generated ones included): name and type.
    columns: Vec<(ByteString, LogicalType)>,
}

impl DuckDbReader {
    /// `DuckDBReader::DuckDBReader`: attaches the file and selects its table.
    fn open(
        instance: &Weak<DatabaseInstance>,
        transaction: &Transaction,
        path: &[u8],
        options: &ReaderOptions,
    ) -> Result<Self> {
        let database = attach_reader_database(instance, path)?;
        let catalog = &database.database.catalog;
        let mut tables = Vec::new();
        let mut candidate_tables = Vec::new();
        // `Catalog::ScanSchemas` + `SchemaCatalogEntry::Scan(TABLE_ENTRY)`.
        for schema in catalog.schemas().scan(transaction) {
            let Some(contents) = schema.as_schema() else {
                continue;
            };
            for entry in contents.tables.scan(transaction) {
                if !matches!(entry.kind, EntryKind::Table(_)) {
                    continue;
                }
                if options.matches(schema.name(), entry.name()) {
                    tables.push(Arc::clone(&entry));
                }
                candidate_tables.push((schema.name().to_owned(), entry.name().to_owned()));
            }
        }
        if tables.len() != 1 {
            let error_msg = if tables.is_empty() {
                "does not have any tables"
            } else {
                "has multiple tables"
            };
            let extra_info = if options.has_selection() {
                byte_format!(" matching {}", options.print_options())
            } else {
                ByteString::from("\nSelect a table using `table_name='<name>'")
            };
            return Err(Error::binder(byte_format!(
                "Database \"{path}\" {error_msg}{extra_info}{}",
                options.candidates(&candidate_tables)
            )));
        }
        let table = tables.swap_remove(0);
        let EntryKind::Table(contents) = &table.kind else {
            return Err(Error::internal("read_duckdb selected a non-table"));
        };
        let columns = contents
            .columns
            .iter()
            .map(|column| (column.name.clone(), column.logical_type.clone()))
            .collect();
        Ok(Self {
            path: path.into(),
            database,
            table,
            columns,
        })
    }

    /// The table's definition.
    fn table(&self) -> Result<&roastedduck_catalog::TableEntry> {
        match &self.table.kind {
            EntryKind::Table(table) => Ok(table),
            _ => Err(Error::internal("read_duckdb reader without a table")),
        }
    }

    /// The table's storage (`TableCatalogEntry::GetStorage`).
    fn storage(&self) -> Result<Arc<DataTable>> {
        self.table()?
            .storage
            .clone()
            .ok_or_else(|| Error::internal("read_duckdb table without storage"))
    }

    /// `DuckDBReader::NumRows`.
    fn num_rows(&self) -> Result<u64> {
        Ok(self.storage()?.total_rows())
    }
}

/// The databases that are attached to be read, by path. Readers of the same file share one, where
/// DuckDB attaches the file for each of them.
pub(crate) type ReaderDatabases = Mutex<HashMap<ByteString, Weak<ReaderDatabase>>>;

/// `DuckDBReader::GetAttachedDatabase`: attaches the file read-only and hidden, unless it is
/// attached for another reader.
fn attach_reader_database(instance: &Weak<DatabaseInstance>, path: &[u8]) -> Result<Arc<ReaderDatabase>> {
    let database = Database::from_instance(instance)
        .ok_or_else(|| Error::internal("read_duckdb on a closed database"))?;
    let mut readers = database
        .instance()
        .reader_databases
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(reader) = readers.get(path).and_then(Weak::upgrade) {
        return Ok(reader);
    }
    let options = AttachOptions {
        access: AccessMode::ReadOnly,
        hidden: true,
        ..AttachOptions::default()
    };
    let name = byte_format!("__duckdb_reader_{}", roastedduck_parser::build::random_uuid());
    let attached = database
        .attach(
            &name,
            path,
            &options,
            roastedduck_ast::OnCreateConflict::ErrorOnConflict,
        )?
        .ok_or_else(|| Error::internal("read_duckdb without a database"))?;
    let reader = Arc::new(ReaderDatabase {
        database: attached,
        instance: instance.clone(),
    });
    readers.retain(|_, reader| reader.strong_count() > 0);
    readers.insert(path.into(), Arc::downgrade(&reader));
    Ok(reader)
}

/// The bind data of a `read_duckdb` call (`MultiFileBindData` with `DuckDBReadBindData`).
#[derive(Debug)]
struct ReadDuckDbData {
    instance: Weak<DatabaseInstance>,
    /// The transaction the call was bound in: the attached files are read-only, so
    /// every transaction sees the same rows.
    transaction: Arc<Transaction>,
    files: FileList,
    /// The file list `EXPLAIN ANALYZE` shows: the patterns given, until filters prune
    /// the expanded files (`GetDisplayFileList`).
    display_paths: Option<Vec<ByteString>>,
    names: Vec<ByteString>,
    types: Vec<LogicalType>,
    file_options: MultiFileOptions,
    reader_bind: MultiFileBindData,
    options: ReaderOptions,
    /// The reader of the first file, opened while binding and taken by the first scan
    /// (`initial_reader`).
    initial_reader: Mutex<Option<Arc<DuckDbReader>>>,
    /// With `union_by_name`, the readers of all files (`union_readers`).
    union_readers: Vec<Arc<DuckDbReader>>,
    /// `DuckDBReadBindData::initial_file_cardinality`.
    initial_file_cardinality: Option<u64>,
    /// The statistics the `column_statistics` option gives, by column index.
    given_statistics: Arc<HashMap<usize, BaseStatistics>>,
    casts: Arc<CastFunctionSet>,
    /// The filters pushed into the scan, keyed by position in the scanned column ids.
    filters: Option<Arc<TableFilterSet>>,
    /// `index_scan_max_count` and `index_scan_percentage`.
    index_scan: (u64, f64),
}

impl FunctionData for ReadDuckDbData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn supports_statement_cache(&self) -> bool {
        false
    }
}

impl ReadDuckDbData {
    /// A copy with the pushed-down table filters `filters`.
    fn with_filters(&self, filters: Option<Arc<TableFilterSet>>) -> Self {
        Self {
            instance: self.instance.clone(),
            transaction: Arc::clone(&self.transaction),
            files: self.files.clone(),
            display_paths: self.display_paths.clone(),
            names: self.names.clone(),
            types: self.types.clone(),
            file_options: self.file_options.clone(),
            reader_bind: self.reader_bind.clone(),
            options: self.options.clone(),
            initial_reader: Mutex::new(self.take_initial_reader()),
            union_readers: self.union_readers.clone(),
            initial_file_cardinality: self.initial_file_cardinality,
            given_statistics: Arc::clone(&self.given_statistics),
            casts: Arc::clone(&self.casts),
            filters,
            index_scan: self.index_scan,
        }
    }

    /// A copy that reads only the files at positions `keep` (`PruneReaders`).
    fn with_files(&self, keep: &[usize]) -> Self {
        let files: Vec<ByteString> = keep
            .iter()
            .filter_map(|&index| self.files.files.get(index).cloned())
            .collect();
        let mut result = self.with_filters(self.filters.clone());
        result
            .union_readers
            .retain(|reader| files.iter().any(|file| *file == reader.path));
        let initial = result
            .initial_reader
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if initial
            .as_ref()
            .is_some_and(|reader| !files.iter().any(|file| *file == reader.path))
        {
            *initial = None;
        }
        result.files = FileList { files };
        result.display_paths = None;
        result
    }

    /// The statistics of a column (`MultiFileScanStatsInternal`): the ones the caller gave, or
    /// the file's own if a single one is read and it was opened while binding.
    fn statistics(&self, column: usize) -> Option<BaseStatistics> {
        if let Some(stats) = self.given_statistics.get(&column) {
            return Some(stats.clone());
        }
        let added = self.reader_bind.filename_idx == Some(column)
            || self
                .reader_bind
                .hive_partitioning_indexes
                .iter()
                .any(|(_, index)| *index == column);
        if added || self.files.files.len() != 1 {
            return None;
        }
        let reader = self
            .initial_reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()?;
        let name = self.names.get(column)?;
        let local = reader
            .columns
            .iter()
            .position(|(candidate, _)| candidate.eq_ignore_ascii_case(name))?;
        let physical = reader.table().ok()?.logical_to_physical(local)?;
        let stats = reader.storage().ok()?.column_statistics(physical)?;
        (*stats.logical_type() == self.types[column]).then_some(stats)
    }

    /// Takes the reader opened while binding (`MultiFileFunction::MultiFileInitGlobal`
    /// moves it out of the bind data, so the file is detached once it was read).
    fn take_initial_reader(&self) -> Option<Arc<DuckDbReader>> {
        self.initial_reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    /// The type of scanned column `id`, virtual columns included.
    fn column_type(&self, id: u64) -> LogicalType {
        match id {
            COLUMN_IDENTIFIER_FILENAME => LogicalType::VARCHAR,
            COLUMN_IDENTIFIER_FILE_INDEX => LogicalType::UBIGINT,
            COLUMN_IDENTIFIER_ROW_ID => LogicalType::BIGINT,
            _ => usize::try_from(id)
                .ok()
                .and_then(|index| self.types.get(index).cloned())
                .unwrap_or(LogicalType::BOOLEAN),
        }
    }
}

/// The bind data of a `read_duckdb` scan.
fn bind_data(bind_data: Option<&dyn FunctionData>) -> Result<&ReadDuckDbData> {
    bind_data
        .and_then(|data| data.as_any().downcast_ref::<ReadDuckDbData>())
        .ok_or_else(|| Error::internal("read_duckdb scan without bind data"))
}

/// The value of a VARCHAR option (`StringValue::Get`).
fn string_option(key: &ByteString, value: &Value) -> Result<ByteString> {
    if value.is_null() {
        return Err(Error::binder(byte_format!(
            "read_duckdb parameter \"{key}\" cannot be NULL"
        )));
    }
    value.to_varchar_bytes()
}

/// The value of an option of the client, if set (`ClientContext::TryGetCurrentSetting`).
fn setting(context: &ClientContext, name: &str) -> Option<Value> {
    context
        .function_client
        .settings()
        .and_then(|settings| settings.current_setting(name).ok())
}

/// `MultiFileFunction::MultiFileBind` with `DuckDBMultiFileInfo`.
fn read_duckdb_bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("read_duckdb bound without a client context"))?;
    let instance = crate::database::instance_state(context)?.instance();
    let first = input
        .inputs
        .first()
        .ok_or_else(|| Error::internal("read_duckdb without a file argument"))?;
    let mut file_options = MultiFileOptions::default();
    let mut options = ReaderOptions::default();
    let parse_type = |text: &str| roastedduck_csv::read_csv::transform_string_to_logical_type(context, text);
    for (key, value) in input.named_parameters {
        if file_options.parse_mapping(key, value, context)?
            || file_options.parse_option(key, value, &parse_type)?
        {
            continue;
        }
        // `DuckDBMultiFileInfo::ParseOption`.
        match key.as_bytes() {
            b"schema_name" => options.schema_name = string_option(key, value)?,
            b"table_name" => options.table_name = string_option(key, value)?,
            _ => return Err(Error::not_implemented(byte_format!("Unimplemented option {key}"))),
        }
    }
    // `DuckDBMultiFileInfo::GetGlobInput`: a path without glob matching no file is read as
    // a directory of `*.db` files.
    let files = expand_input(FUNCTION_NAME, first, Some("db"), file_options.allow_empty)?;
    let is_empty = files.files.is_empty();
    if !is_empty {
        file_options.check_mapping()?;
        file_options.auto_detect_hive_partitioning(&files, &context.casts)?;
    }

    // `MultiFileReader::BindReader` / `BindUnionReader`.
    let transaction = Arc::clone(&context.transaction);
    let mut names = Vec::new();
    let mut types = Vec::new();
    let mut union_readers = Vec::new();
    let initial_reader = if is_empty {
        // `MultiFileFunction::IsEmptyResult`: one BOOLEAN column named "empty", no rows.
        names.push("empty".into());
        types.push(LogicalType::BOOLEAN);
        None
    } else if !file_options.schema.is_empty() {
        // The files are only opened by the scan.
        for field in &file_options.schema {
            names.push(field.name.clone());
            types.push(field.logical_type.clone());
        }
        None
    } else if file_options.union_by_name {
        let mut union_names_map = HashMap::new();
        for path in &files.files {
            let reader = Arc::new(DuckDbReader::open(&instance, &transaction, path, &options)?);
            let (file_names, file_types): (Vec<ByteString>, Vec<LogicalType>) =
                reader.columns.iter().cloned().unzip();
            combine_union_types(
                &file_names,
                &file_types,
                &mut types,
                &mut names,
                &mut union_names_map,
            );
            union_readers.push(reader);
        }
        union_readers.first().cloned()
    } else {
        let first = files
            .first_file()
            .ok_or_else(|| Error::internal("read_duckdb without files"))?;
        let reader = DuckDbReader::open(&instance, &transaction, first, &options)?;
        for (name, ty) in &reader.columns {
            names.push(name.clone());
            types.push(ty.clone());
        }
        Some(Arc::new(reader))
    };
    let reader_bind = if is_empty {
        MultiFileBindData::default()
    } else {
        bind_options(&file_options, &files, &mut types, &mut names)?
    };
    let given_statistics =
        bind_column_statistics(&names, &types, &file_options.column_statistics, &context.casts)?;
    // `DuckDBMultiFileInfo::FinalizeBindData`.
    let initial_file_cardinality = initial_reader
        .as_ref()
        .map(|reader| reader.num_rows())
        .transpose()?;
    let index_scan = (
        setting(context, "index_scan_max_count")
            .and_then(|value| value.as_u64())
            .unwrap_or(roastedduck_execution::operators::DEFAULT_INDEX_SCAN_MAX_COUNT),
        setting(context, "index_scan_percentage")
            .and_then(|value| value.as_f64())
            .unwrap_or(roastedduck_execution::operators::DEFAULT_INDEX_SCAN_PERCENTAGE),
    );
    let data = ReadDuckDbData {
        instance,
        transaction,
        files,
        display_paths: Some(parse_paths(FUNCTION_NAME, first)?),
        names: names.clone(),
        types: types.clone(),
        file_options,
        reader_bind,
        options,
        initial_reader: Mutex::new(initial_reader),
        union_readers,
        initial_file_cardinality,
        given_statistics: Arc::new(given_statistics),
        casts: Arc::clone(&context.casts),
        filters: None,
        index_scan,
    };
    Ok(TableFunctionBindOutput {
        return_types: types,
        names,
        bind_data: Some(Arc::new(data)),
    })
}

/// Where an output column of a file's scan comes from (the mapping
/// `MultiFileColumnMapper` creates).
#[derive(Debug)]
enum ColumnSource {
    /// Column `index` of the storage scan, as stored.
    Storage(usize),
    /// Column `index` of the storage scan, cast to the global type.
    Cast { index: usize, cast: Box<ColumnCast> },
    /// The same value for every row (filename, hive partitions, missing columns).
    Constant(Value, Vector),
}

/// The cast of a file's column to the type the scan produces (an expression of the
/// `MultiFileColumnMapper`); a cast that does not exist fails when it would run.
#[derive(Debug)]
struct ColumnCast {
    cast: Result<BoundCastInfo>,
    local_name: ByteString,
    local_type: LogicalType,
    target: LogicalType,
}

impl ColumnCast {
    /// Casts a chunk of the column, explaining a failure like `GetExtendedMultiFileError`.
    fn execute(&self, file_name: &[u8], vector: &Vector, count: usize) -> Result<Vector> {
        let result = self.cast.as_ref().map_err(Clone::clone).and_then(|cast| {
            let mut result = Vector::flat(self.target.clone(), count);
            cast.execute(vector, &mut result, count, &mut CastParameters::new())?;
            Ok(result)
        });
        result.map_err(|error| {
            if error.kind() == roastedduck_common::ErrorKind::Internal {
                return error;
            }
            let (local_name, local_type, target) = (&self.local_name, &self.local_type, &self.target);
            Error::conversion(byte_format!(
                "Error while reading file \"{file_name}\": failed to cast column \"{local_name}\" from type {local_type} to {target}: : {}\n\nIn file \"{file_name}\" the column \"{local_name}\" has type {local_type}, but we are trying to read it as type {target}.\nThis can happen when reading multiple duckdb files. The schema information is taken from the first duckdb file by default. Possible solutions:\n* Enable the union_by_name=True option to combine the schema of all duckdb files (https://duckdb.org/docs/current/data/multiple_files/combining_schemas)\n* Use a COPY statement to automatically derive types from an existing table.",
                error.raw_message_bytes()
            ))
        })
    }
}

/// The scan of one file, shared by the threads reading it: the storage scan of its table
/// and how its columns map onto the scanned columns.
#[derive(Debug)]
struct FileScan {
    reader: Arc<DuckDbReader>,
    storage: Arc<DataTable>,
    /// The storage columns scanned.
    column_ids: Vec<StorageIndex>,
    /// One per scanned column id of the call.
    sources: Vec<ColumnSource>,
    /// The filters the storage scan applies, keyed by position in `column_ids`.
    filters: Option<TableFilterSet>,
    /// The filters on cast columns, applied to the output, keyed by output position.
    chunk_filters: Vec<(usize, TableFilter)>,
    /// Whether every output column is the storage column at the same position.
    direct: bool,
    parallel: ParallelTableScanState,
    /// For an index scan, the matching row ids and the next one to fetch.
    index_rows: Option<Vec<i64>>,
    next_index_row: AtomicUsize,
    /// The batch index the file's batches start after.
    batch_offset: u64,
}

impl FileScan {
    /// The number of batch indexes the file uses.
    fn batch_count(&self) -> u64 {
        match &self.index_rows {
            Some(rows) => rows.len().div_ceil(STANDARD_VECTOR_SIZE) as u64,
            None => self.storage.row_group_count() as u64 + 1,
        }
    }
}

/// `MultiFileColumnMapper::ThrowColumnNotFoundError`.
fn column_not_found(data: &ReadDuckDbData, reader: &DuckDbReader, name: &[u8]) -> Error {
    let candidates: Vec<&[u8]> = reader.columns.iter().map(|(name, _)| name.as_bytes()).collect();
    Error::invalid_input(byte_format!(
        "Failed to read file \"{}\": schema mismatch in glob: column \"{name}\" was read from the original file \"{}\", but could not be found in file \"{}\".\nCandidate names: {}\nIf you are trying to read files with different schemas, try setting union_by_name=True",
        reader.path,
        data.files.first_file().unwrap_or_default(),
        reader.path,
        ByteString::join(&candidates, b", ")
    ))
}

/// Maps the scanned columns onto file `file_index` and prepares the scan of its table
/// (`InitializeReader` + `DuckDBReader::TryInitializeScan`). `None` when the filters
/// on constant columns exclude the whole file.
fn prepare_file(
    data: &ReadDuckDbData,
    file_index: usize,
    reader: Arc<DuckDbReader>,
    column_ids: &[u64],
    batch_offset: u64,
) -> Result<Option<FileScan>> {
    let storage = reader.storage()?;
    let table = reader.table()?;
    let path = reader.path.clone();
    let hive_partitions = if data.reader_bind.hive_partitioning_indexes.is_empty() {
        BTreeMap::default()
    } else {
        hive_parse(&path)
    };
    let constant = |value: Value| -> Result<ColumnSource> {
        let vector = Vector::constant(&value)?;
        Ok(ColumnSource::Constant(value, vector))
    };
    let mut storage_ids: Vec<StorageIndex> = Vec::new();
    let mut sources = Vec::with_capacity(column_ids.len());
    for &global_id in column_ids {
        match global_id {
            COLUMN_IDENTIFIER_FILENAME => {
                sources.push(constant(Value::try_varchar(&path)?)?);
                continue;
            }
            COLUMN_IDENTIFIER_FILE_INDEX => {
                sources.push(constant(Value::ubigint(file_index as u64))?);
                continue;
            }
            COLUMN_IDENTIFIER_ROW_ID => {
                storage_ids.push(StorageIndex::row_id());
                sources.push(ColumnSource::Storage(storage_ids.len() - 1));
                continue;
            }
            COLUMN_IDENTIFIER_EMPTY => {
                sources.push(constant(Value::null(LogicalType::BOOLEAN))?);
                continue;
            }
            _ => {}
        }
        let Some(global) = usize::try_from(global_id)
            .ok()
            .filter(|&global| global < data.names.len())
        else {
            return Err(Error::internal(format!(
                "read_duckdb scan of unknown column {global_id}"
            )));
        };
        if data.reader_bind.filename_idx == Some(global) {
            sources.push(constant(Value::try_varchar(&path)?)?);
            continue;
        }
        if let Some((key, _)) = data
            .reader_bind
            .hive_partitioning_indexes
            .iter()
            .find(|(_, index)| *index == global)
        {
            let value = hive_partitions.get(key).cloned().unwrap_or_default();
            sources.push(constant(data.file_options.hive_partition_value(
                &value,
                key,
                &data.casts,
            )?)?);
            continue;
        }
        let name = &data.names[global];
        let global_type = &data.types[global];
        let field = data.file_options.schema.get(global);
        let source = match field {
            // A file column is matched by name; the files have no field ids.
            Some(field) => field.identifier.as_bytes(),
            None => Some(name.as_bytes()),
        };
        let local = source.and_then(|source| {
            reader
                .columns
                .iter()
                .position(|(column, _)| column.eq_ignore_ascii_case(source))
        });
        let Some(local) = local else {
            if let Some(field) = field {
                sources.push(constant(field.default_value.clone())?);
                continue;
            }
            if data.file_options.union_by_name {
                sources.push(constant(Value::null(global_type.clone()))?);
                continue;
            }
            return Err(column_not_found(data, &reader, name));
        };
        // `DuckDBReader::TryInitializeScan`: generated columns cannot be read.
        let Some(physical) = table.logical_to_physical(local) else {
            return Err(Error::not_implemented(byte_format!(
                "Unsupported: read_duckdb cannot read generated column {}",
                reader.columns[local].0
            )));
        };
        storage_ids.push(StorageIndex::new(physical as u64));
        let index = storage_ids.len() - 1;
        let local_type = &reader.columns[local].1;
        if local_type == global_type {
            sources.push(ColumnSource::Storage(index));
        } else {
            sources.push(ColumnSource::Cast {
                index,
                cast: Box::new(ColumnCast {
                    cast: data.casts.get_cast_function(local_type, global_type),
                    local_name: reader.columns[local].0.clone(),
                    local_type: local_type.clone(),
                    target: global_type.clone(),
                }),
            });
        }
    }
    // Filters on constant columns decide for the whole file; filters on columns read as
    // stored go into the storage scan, the others apply to the cast output.
    let mut storage_filters = TableFilterSet::default();
    let mut chunk_filters = Vec::new();
    if let Some(filters) = &data.filters {
        for (&position, filter) in &filters.filters {
            match sources.get(position) {
                Some(ColumnSource::Constant(value, _)) => {
                    if !filter.passes_constant(value)? {
                        return Ok(None);
                    }
                }
                Some(ColumnSource::Storage(index)) => storage_filters.push_filter(*index, filter.clone()),
                _ => chunk_filters.push((position, filter.clone())),
            }
        }
    }
    let direct = storage_ids.len() == sources.len()
        && sources
            .iter()
            .enumerate()
            .all(|(position, source)| matches!(source, ColumnSource::Storage(index) if *index == position))
        && chunk_filters.is_empty();
    if storage_ids.is_empty() {
        // Nothing is read from the file: scan the row ids for the row count.
        storage_ids.push(StorageIndex::row_id());
    }
    let filters = (!storage_filters.is_empty()).then_some(storage_filters);
    // `TableScanInitGlobal`: a single filter on an indexed column fetches the matching
    // rows through the index when few match.
    let mut index_rows = None;
    if let Some(filters) = &filters
        && filters.filters.len() == 1
        && storage.has_indexes()
    {
        let (max_count, percentage) = data.index_scan;
        let from_percentage = (storage.total_rows() as f64 * percentage) as u64;
        let max_count = usize::try_from(max_count.max(from_percentage)).unwrap_or(usize::MAX);
        index_rows = storage.try_index_scan(&storage_ids, filters, max_count)?;
    }
    let parallel = if index_rows.is_some() {
        ParallelTableScanState::default()
    } else {
        storage.initialize_parallel_scan(&data.transaction, None)?
    };
    Ok(Some(FileScan {
        reader,
        storage,
        column_ids: storage_ids,
        sources,
        filters,
        chunk_filters,
        direct,
        parallel,
        index_rows,
        next_index_row: AtomicUsize::new(0),
        batch_offset,
    }))
}

/// The shared state of a `read_duckdb` scan: the files in turn, each scanned by every
/// thread (`MultiFileGlobalState` with `DuckDBReadGlobalState`).
#[derive(Debug)]
struct ScanGlobal {
    cursor: Mutex<Cursor>,
    max_threads: usize,
}

/// The file being scanned.
#[derive(Debug, Default)]
struct Cursor {
    /// The next file to open.
    next_file: usize,
    file: Option<Arc<FileScan>>,
    /// The batch index the next file's batches start after.
    batch_offset: u64,
    /// The reader opened while binding, for the first file.
    initial_reader: Option<Arc<DuckDbReader>>,
    /// The files opened so far (`file_index`).
    files_opened: usize,
    /// Whether opening a file failed, so the other threads stop.
    failed: bool,
}

impl Cursor {
    /// The reader of file `index` (`DuckDBMultiFileInfo::CreateReader`), reusing those
    /// opened while binding.
    fn reader(&mut self, data: &ReadDuckDbData, index: usize) -> Result<Arc<DuckDbReader>> {
        let path = &data.files.files[index];
        if let Some(reader) = self.initial_reader.take()
            && reader.path == *path
        {
            return Ok(reader);
        }
        if let Some(reader) = data.union_readers.iter().find(|reader| reader.path == *path) {
            return Ok(Arc::clone(reader));
        }
        Ok(Arc::new(DuckDbReader::open(
            &data.instance,
            &data.transaction,
            path,
            &data.options,
        )?))
    }

    /// Moves on to the next file that is not excluded by the filters (`TryOpenNextFile`);
    /// `file` is `None` once all files were read.
    fn advance(&mut self, data: &ReadDuckDbData, column_ids: &[u64]) -> Result<()> {
        self.file = None;
        while self.next_file < data.files.files.len() {
            let index = self.next_file;
            self.next_file += 1;
            let reader = self.reader(data, index)?;
            self.files_opened += 1;
            if let Some(file) = prepare_file(data, index, reader, column_ids, self.batch_offset)? {
                self.batch_offset += file.batch_count();
                self.file = Some(Arc::new(file));
                return Ok(());
            }
        }
        Ok(())
    }
}

/// The state of one thread of a `read_duckdb` scan (`DuckDBReadLocalState`).
#[derive(Debug, Default)]
struct ScanLocal {
    /// The file the thread scans; it holds the file attached
    /// (`DuckDBReadLocalState::attached_database`).
    file: Option<Arc<FileScan>>,
    state: roastedduck_storage::TableScanState,
    /// Whether `state` holds a morsel of `file`.
    has_morsel: bool,
    scan_chunk: DataChunk,
    batch_index: u64,
    rows_scanned: u64,
}

/// The global state of a `read_duckdb` scan.
fn scan_global(global: &ParallelScanGlobal) -> Result<&ScanGlobal> {
    global
        .downcast_ref::<ScanGlobal>()
        .ok_or_else(|| Error::internal("read_duckdb scan state"))
}

/// `MultiFileFunction::MultiFileInitGlobal`: takes the reader opened while binding and
/// prepares the first file; a single file is scanned by up to one thread per row group.
fn read_duckdb_init_global(
    bind: Option<&dyn FunctionData>,
    column_ids: &[u64],
    _: &[roastedduck_types::ColumnIndex],
    _: Option<&roastedduck_function::logging::OperatorLogger>,
) -> Result<ParallelScanGlobal> {
    let data = bind_data(bind)?;
    let mut cursor = Cursor {
        initial_reader: data.take_initial_reader(),
        ..Cursor::default()
    };
    cursor.advance(data, column_ids)?;
    let max_threads = if data.files.files.len() > 1 {
        usize::MAX
    } else {
        cursor.file.as_ref().map_or(1, |file| file.storage.max_threads())
    };
    Ok(Arc::new(ScanGlobal {
        cursor: Mutex::new(cursor),
        max_threads,
    }))
}

/// The output chunk of a storage chunk of `file`: one vector per scanned column id, with
/// the filters on cast columns applied (`MultiFileReader::FinalizeChunk`).
fn assemble_chunk(file: &FileScan, scanned: &DataChunk, chunk: &mut DataChunk) -> Result<()> {
    let mut count = scanned.len();
    let mut columns = Vec::with_capacity(file.sources.len());
    for source in &file.sources {
        columns.push(match source {
            ColumnSource::Storage(index) => scanned.column(*index).clone(),
            ColumnSource::Cast { index, cast } => {
                cast.execute(&file.reader.path, scanned.column(*index), count)?
            }
            ColumnSource::Constant(_, vector) => vector.clone(),
        });
    }
    if !file.chunk_filters.is_empty() {
        let mut sel: Vec<u32> = (0..count as u32).collect();
        for (position, filter) in &file.chunk_filters {
            if let Some(vector) = columns.get(*position) {
                filter.select(vector, count, &mut sel)?;
            }
        }
        if sel.len() != count {
            count = sel.len();
            let selection = roastedduck_types::SelectionVector::new(sel);
            for vector in &mut columns {
                *vector = vector.slice(&selection);
            }
        }
    }
    chunk.set_columns(columns, count);
    Ok(())
}

/// `MultiFileFunction::MultiFileScan` on one thread (`DuckDBReader::Scan`): the next
/// chunk of the thread's morsel, taking the next morsel or file when it is done.
fn read_duckdb_parallel_scan(
    bind: Option<&dyn FunctionData>,
    column_ids: &[u64],
    global: &ParallelScanGlobal,
    local: &mut ParallelScanLocal,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data(bind)?;
    let global = scan_global(global)?;
    let local = local
        .downcast_mut::<ScanLocal>()
        .ok_or_else(|| Error::internal("read_duckdb scan local state"))?;
    let transaction = &data.transaction;
    loop {
        if let Some(file) = &local.file {
            if let Some(rows) = &file.index_rows {
                let start = file
                    .next_index_row
                    .fetch_add(STANDARD_VECTOR_SIZE, Ordering::Relaxed);
                if start < rows.len() {
                    let end = (start + STANDARD_VECTOR_SIZE).min(rows.len());
                    local.batch_index = file.batch_offset + (start / STANDARD_VECTOR_SIZE) as u64;
                    let target = if file.direct {
                        &mut *chunk
                    } else {
                        &mut local.scan_chunk
                    };
                    file.storage
                        .fetch(transaction, target, &file.column_ids, &rows[start..end])?;
                    if target.is_empty() {
                        continue;
                    }
                    local.rows_scanned += target.len() as u64;
                    if !file.direct {
                        assemble_chunk(file, &local.scan_chunk, chunk)?;
                    }
                    return Ok(true);
                }
            } else {
                if local.has_morsel {
                    let target = if file.direct {
                        &mut *chunk
                    } else {
                        &mut local.scan_chunk
                    };
                    if file.storage.scan_morsel(transaction, target, &mut local.state)? {
                        local.rows_scanned += target.len() as u64;
                        if !file.direct {
                            assemble_chunk(file, &local.scan_chunk, chunk)?;
                        }
                        if chunk.is_empty() {
                            continue;
                        }
                        return Ok(true);
                    }
                }
                local.has_morsel =
                    file.storage
                        .next_parallel_scan(transaction, &file.parallel, &mut local.state)?;
                if local.has_morsel {
                    local.batch_index = file.batch_offset + local.state.batch_index();
                    continue;
                }
            }
        }
        // The thread's file has no more work: take the next one, opening it if this was
        // the file being handed out (`TryOpenNextFile`).
        let exhausted = local.file.take();
        let next = {
            let mut cursor = global.cursor.lock().unwrap_or_else(PoisonError::into_inner);
            if cursor.failed {
                return Ok(false);
            }
            let current_done = match (&cursor.file, &exhausted) {
                (Some(current), Some(exhausted)) => Arc::ptr_eq(current, exhausted),
                _ => false,
            };
            if current_done && let Err(error) = cursor.advance(data, column_ids) {
                cursor.failed = true;
                return Err(error);
            }
            cursor.file.clone()
        };
        // `DuckDBMultiFileInfo::FinishReading`: the finished file is released.
        drop(exhausted);
        let Some(file) = next else {
            return Ok(false);
        };
        local.state = roastedduck_storage::TableScanState::default();
        local
            .state
            .initialize(file.column_ids.clone(), file.filters.as_ref());
        local.has_morsel = false;
        local.file = Some(file);
    }
}

/// The single-threaded scan: the parallel scan on one thread.
fn read_duckdb_scan(
    bind: Option<&dyn FunctionData>,
    column_ids: &[u64],
    state: &mut roastedduck_function::TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    if state.local.is_none() {
        let global = read_duckdb_init_global(bind, column_ids, &[], None)?;
        let local: ParallelScanLocal = Box::<ScanLocal>::default();
        state.local = Some(Box::new((global, local)));
    }
    let (global, local) = state
        .local
        .as_mut()
        .and_then(|local| local.downcast_mut::<(ParallelScanGlobal, ParallelScanLocal)>())
        .ok_or_else(|| Error::internal("read_duckdb scan state"))?;
    if read_duckdb_parallel_scan(bind, column_ids, global, local, chunk)? {
        return Ok(true);
    }
    let data = bind_data(bind)?;
    *chunk = DataChunk::new(
        column_ids
            .iter()
            .map(|&id| Vector::constant_null(data.column_type(id)))
            .collect(),
        0,
    );
    Ok(false)
}

/// `MultiFileDynamicToString`.
fn read_duckdb_dynamic_to_string(
    bind: Option<&dyn FunctionData>,
    global: &ParallelScanGlobal,
) -> Vec<(ByteString, ByteString)> {
    let (Ok(data), Ok(global)) = (bind_data(bind), scan_global(global)) else {
        return Vec::new();
    };
    let files_loaded = global
        .cursor
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .files_opened;
    let display = data.display_paths.as_ref().unwrap_or(&data.files.files);
    roastedduck_csv::multi_file::dynamic_to_string(files_loaded, display)
}

/// The `read_duckdb` scan by several threads.
fn read_duckdb_parallel() -> ParallelTableScan {
    ParallelTableScan {
        init_global: Arc::new(read_duckdb_init_global),
        init_local: Arc::new(|_| Ok(Box::new(ScanLocal::default()) as ParallelScanLocal)),
        scan: Arc::new(read_duckdb_parallel_scan),
        max_threads: Arc::new(|global| scan_global(global).map_or(1, |global| global.max_threads)),
        batch_index: Arc::new(|_, local| {
            local
                .downcast_ref::<ScanLocal>()
                .map_or(0, |local| local.batch_index)
        }),
        partition_data: None,
        dynamic_to_string: Some(Arc::new(read_duckdb_dynamic_to_string)),
        metrics: Some(Arc::new(|_, local| ScanMetrics {
            rows_scanned: local
                .downcast_ref::<ScanLocal>()
                .map_or(0, |local| local.rows_scanned),
            ..ScanMetrics::default()
        })),
    }
}

/// `MultiFileGetVirtualColumns` with `DuckDBMultiFileInfo::GetVirtualColumns`:
/// `filename` (unless the `filename` option names a real column), `file_index` and the
/// table's `rowid`.
fn read_duckdb_virtual_columns(bind: Option<&dyn FunctionData>) -> Vec<(u64, ByteString, LogicalType)> {
    let filename_option = bind_data(bind).is_ok_and(|data| data.reader_bind.filename_idx.is_some());
    let mut result = Vec::with_capacity(3);
    if !filename_option {
        result.push((
            COLUMN_IDENTIFIER_FILENAME,
            "filename".into(),
            LogicalType::VARCHAR,
        ));
    }
    result.push((
        COLUMN_IDENTIFIER_FILE_INDEX,
        "file_index".into(),
        LogicalType::UBIGINT,
    ));
    result.push((COLUMN_IDENTIFIER_ROW_ID, "rowid".into(), LogicalType::BIGINT));
    result
}

/// The file filter pushdown of `read_duckdb` (`MultiFileComplexFilterPushdown`).
fn read_duckdb_file_filter_pushdown() -> roastedduck_function::FileFilterPushdown {
    roastedduck_function::FileFilterPushdown {
        files: Arc::new(|bind| {
            let data = bind.as_any().downcast_ref::<ReadDuckDbData>()?;
            (data.file_options.hive_partitioning || data.file_options.filename)
                .then(|| data.files.files.clone())
        }),
        known_value: Arc::new(|bind, path, index, ty| {
            let Some(data) = bind.as_any().downcast_ref::<ReadDuckDbData>() else {
                return Ok(None);
            };
            roastedduck_csv::multi_file::known_column_value(&data.reader_bind, &data.casts, path, index, ty)
        }),
        with_files: Arc::new(|bind, keep| {
            let data = bind
                .as_any()
                .downcast_ref::<ReadDuckDbData>()
                .ok_or_else(|| Error::internal("read_duckdb file pruning without bind data"))?;
            Ok(Arc::new(data.with_files(keep)) as Arc<dyn FunctionData>)
        }),
    }
}

/// One overload of `read_duckdb` (`ReadDuckDBTableFunction::GetFunction`).
fn read_duckdb_function(argument: LogicalType) -> TableFunction {
    let mut function = TableFunction::new(FUNCTION_NAME, vec![argument])
        .with_bind(read_duckdb_bind)
        .with_scan(read_duckdb_scan)
        // `DuckDBMultiFileInfo::GetCardinality`: the first file's rows per file.
        .with_cardinality(|bind| {
            let data = bind_data(bind).ok()?;
            let file_count = data.files.files.len() as u64;
            Some(
                data.initial_file_cardinality
                    .map_or(file_count, |rows| file_count * rows),
            )
        });
    // `ReadDuckDBAddNamedParameters`, after the multi-file parameters `MultiFileFunction`
    // adds first.
    function.named_parameters = multi_file_parameters();
    function.named_parameters.extend([
        ("schema_name".to_owned(), LogicalType::VARCHAR),
        ("table_name".to_owned(), LogicalType::VARCHAR),
    ]);
    function.projection_pushdown = true;
    function.filter_pushdown = true;
    function.filter_prune = true;
    function.pushdown_filters = Some(Arc::new(|bind, _, filters| {
        let data = bind
            .as_any()
            .downcast_ref::<ReadDuckDbData>()
            .ok_or_else(|| Error::internal("read_duckdb filter pushdown without bind data"))?;
        let filters = filters
            .downcast_ref::<TableFilterSet>()
            .ok_or_else(|| Error::internal("read_duckdb filter pushdown without a filter set"))?;
        Ok(Arc::new(data.with_filters(Some(Arc::new(filters.clone())))) as Arc<dyn FunctionData>)
    }));
    function.statistics = Some(Arc::new(|bind, column| {
        let stats = usize::try_from(column)
            .ok()
            .and_then(|column| bind_data(bind).ok()?.statistics(column));
        Ok(stats.map(|stats| Box::new(stats) as Box<dyn Any + Send>))
    }));
    function.empty_column = true;
    function.get_virtual_columns = Some(Arc::new(read_duckdb_virtual_columns));
    function.projected_output = true;
    function.parallel_scan = Some(read_duckdb_parallel());
    function.file_filter_pushdown = Some(read_duckdb_file_filter_pushdown());
    // `DuckDBGetRowIdColumns`: late materialization fetches rows by file and row id.
    function.get_row_id_columns = Some(Arc::new(|_| {
        vec![COLUMN_IDENTIFIER_FILE_INDEX, COLUMN_IDENTIFIER_ROW_ID]
    }));
    function
}

/// `read_duckdb`.
pub(crate) fn read_duckdb_functions() -> TableFunctionSet {
    let mut set = TableFunctionSet::new(FUNCTION_NAME);
    for argument in file_argument_types() {
        set.add(read_duckdb_function(argument));
    }
    set
}
