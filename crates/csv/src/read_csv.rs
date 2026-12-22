//! The `read_csv` / `read_csv_auto` table functions (DuckDB's `read_csv.cpp`,
//! `csv_multi_file_info.cpp`, `global_csv_state.cpp` and the CSV parts of
//! `MultiFileFunction`).

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_function::{
    FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet,
    TableScanState,
};
use roastedduck_parser::{ParserOptions, parse_column_definition_bytes};
use roastedduck_planner::{ClientContext, bind_logical_type};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

use crate::buffer::CsvBufferManager;
use crate::error::CsvError;
use crate::file_scan::{CsvFileScan, ValidatorLine};
use crate::multi_file::{
    FileExpandResult, FileList, MultiFileBindData, MultiFileOptions, bind_options, combine_union_types,
    dynamic_to_string, hive_parse, multi_file_parameters,
};
use crate::options::{CsvReaderOptions, MultiFileOptionsView, SNIFF_SIZE};
use crate::scanner::boundary::CsvIterator;
use crate::scanner::string_value::{CsvBufferUsage, StringValueScanner};
use crate::schema::CsvSchema;
use crate::sniffer::CsvSniffer;

/// The binder's client context of a table function call.
pub fn client_context<'a>(input: &TableFunctionBindInput<'a>) -> Result<&'a ClientContext> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("read_csv bound without a client context"))
}

/// `TransformStringToLogicalType`: a type name as written in SQL.
pub fn transform_string_to_logical_type(context: &ClientContext, text: &str) -> Result<LogicalType> {
    transform_bytes_to_logical_type(context, text.as_bytes())
}

/// The same type-name boundary without requiring SQL identifiers to be Unicode.
pub fn transform_bytes_to_logical_type(context: &ClientContext, text: &[u8]) -> Result<LogicalType> {
    if text.eq_ignore_ascii_case(b"null") {
        return Ok(LogicalType::SQLNULL);
    }
    // `TypeManager::ParseLogicalType`: text that does not parse as a type is reported
    // with similar type names.
    let definition = roastedduck_common::byte_format!("dummy {text}");
    let column = parse_column_definition_bytes(&definition, &ParserOptions::default()).map_err(|_| {
        const SUGGESTED_TYPES: [&str; 47] = [
            "BIGINT",
            "INT8",
            "LONG",
            "BIT",
            "BITSTRING",
            "BLOB",
            "BYTEA",
            "BINARY,",
            "VARBINARY",
            "BOOLEAN",
            "BOOL",
            "LOGICAL",
            "DATE",
            "DECIMAL(prec, scale)",
            "DOUBLE",
            "FLOAT8",
            "FLOAT",
            "FLOAT4",
            "REAL",
            "HUGEINT",
            "INTEGER",
            "INT4",
            "INT",
            "SIGNED",
            "INTERVAL",
            "SMALLINT",
            "INT2",
            "SHORT",
            "TIME",
            "TIMESTAMPTZ",
            "TIMESTAMP",
            "DATETIME",
            "TINYINT",
            "INT1",
            "UBIGINT",
            "UHUGEINT",
            "UINTEGER",
            "USMALLINT",
            "UTINYINT",
            "UUID",
            "VARCHAR",
            "CHAR",
            "BPCHAR",
            "TEXT",
            "STRING",
            "MAP(INTEGER, VARCHAR)",
            "UNION(num INTEGER, text VARCHAR)",
        ];
        let candidates: Vec<String> = SUGGESTED_TYPES.iter().map(|&name| name.to_owned()).collect();
        let mut message = roastedduck_common::byte_format!(
            "Value \"{text}\" can not be converted to a DuckDB Type.\nPossible examples as suggestions: \n"
        );
        for suggestion in roastedduck_common::string_util::top_n_jaro_winkler(&candidates, text) {
            message.push_bytes("* ");
            message.push_bytes(&suggestion);
            message.push(b'\n');
        }
        Error::invalid_input(message)
    })?;
    bind_logical_type(context, &column.logical_type)
}

/// The cached physical schema of one file in a union or an explicit mapping (DuckDB's `CSVUnionData`).
#[derive(Clone, Debug)]
pub struct CsvUnionData {
    pub file: roastedduck_common::ByteString,
    pub names: Vec<roastedduck_common::ByteString>,
    pub types: Vec<LogicalType>,
    pub options: CsvReaderOptions,
}

/// The bind data of `read_csv` (DuckDB's `MultiFileBindData` with `ReadCSVData`).
#[derive(Debug)]
pub struct ReadCsvData {
    pub files: FileList,
    pub options: CsvReaderOptions,
    pub file_options: MultiFileOptions,
    /// The output columns, including the generated filename and hive columns.
    pub names: Vec<roastedduck_common::ByteString>,
    pub types: Vec<LogicalType>,
    pub reader_bind: MultiFileBindData,
    pub csv_schema: CsvSchema,
    pub union_readers: Vec<CsvUnionData>,
    /// Retain the first reader's estimate across pruning and scan initialization.
    rows_per_file: u64,
    /// The buffers of the first file, read while sniffing.
    buffer_manager: Mutex<Option<Arc<CsvBufferManager>>>,
    pub casts: Arc<CastFunctionSet>,
    /// The number of threads (`threads` setting) deciding single-threaded reads.
    pub threads: u64,
    /// The connection reading, whose temporary catalog keeps the rejects tables.
    pub client: Option<Arc<roastedduck_function::FunctionClient>>,
}

impl FunctionData for ReadCsvData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn supports_statement_cache(&self) -> bool {
        false
    }
}

impl ReadCsvData {
    /// The type of scanned column `id`, virtual columns included.
    fn column_type(&self, id: u64) -> LogicalType {
        match id {
            crate::multi_file::COLUMN_IDENTIFIER_FILENAME => LogicalType::VARCHAR,
            crate::multi_file::COLUMN_IDENTIFIER_FILE_INDEX => LogicalType::UBIGINT,
            _ => usize::try_from(id)
                .ok()
                .and_then(|index| self.types.get(index).cloned())
                .unwrap_or(LogicalType::BOOLEAN),
        }
    }

    fn view(&self) -> MultiFileOptionsView {
        options_view(&self.file_options)
    }

    /// A copy reading `types` (sharing the first file's buffers).
    fn with_types(&self, types: Vec<LogicalType>) -> Self {
        Self {
            files: self.files.clone(),
            options: self.options.clone(),
            file_options: self.file_options.clone(),
            names: self.names.clone(),
            types,
            reader_bind: self.reader_bind.clone(),
            csv_schema: self.csv_schema.clone(),
            union_readers: self.union_readers.clone(),
            rows_per_file: self.rows_per_file,
            buffer_manager: Mutex::new(
                self.buffer_manager
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
            ),
            casts: Arc::clone(&self.casts),
            threads: self.threads,
            client: self.client.clone(),
        }
    }
}

impl ReadCsvData {
    /// A copy that reads only the files at positions `keep` (`PruneReaders`).
    fn with_files(&self, keep: &[usize]) -> Self {
        let mut result = self.with_types(self.types.clone());
        let files: Vec<roastedduck_common::ByteString> = keep
            .iter()
            .filter_map(|&index| self.files.files.get(index).cloned())
            .collect();
        if result.union_readers.len() == self.files.files.len() {
            result.union_readers = keep
                .iter()
                .filter_map(|&index| self.union_readers.get(index).cloned())
                .collect();
        } else {
            result.union_readers.retain(|reader| files.contains(&reader.file));
        }
        result.files = FileList { files };
        result
    }
}

/// The file filter pushdown of `read_csv` (`MultiFileComplexFilterPushdown`).
fn read_csv_file_filter_pushdown() -> roastedduck_function::FileFilterPushdown {
    roastedduck_function::FileFilterPushdown {
        files: Arc::new(|bind_data| {
            let data = bind_data.as_any().downcast_ref::<ReadCsvData>()?;
            (data.file_options.hive_partitioning || data.file_options.filename)
                .then(|| data.files.files.clone())
        }),
        known_value: Arc::new(|bind_data, path, index, ty| {
            let Some(data) = bind_data.as_any().downcast_ref::<ReadCsvData>() else {
                return Ok(None);
            };
            crate::multi_file::known_column_value(&data.reader_bind, &data.casts, path, index, ty)
        }),
        with_files: Arc::new(|bind_data, keep| {
            let data = bind_data
                .as_any()
                .downcast_ref::<ReadCsvData>()
                .ok_or_else(|| Error::internal("read_csv file pruning without bind data"))?;
            Ok(Arc::new(data.with_files(keep)) as Arc<dyn FunctionData>)
        }),
    }
}

/// CSV converts the physical field directly. Path-derived columns are
/// produced separately and cannot be retyped by the scanner.
fn project_cast(
    bind_data: &dyn FunctionData,
    index: usize,
    expression: roastedduck_function::ProjectionExpression<'_>,
    ty: &LogicalType,
) -> Option<Arc<dyn FunctionData>> {
    let roastedduck_function::ProjectionExpression::Cast { .. } = expression else {
        return None;
    };
    let data = bind_data.as_any().downcast_ref::<ReadCsvData>()?;
    if !data.file_options.schema.is_empty()
        || data.reader_bind.filename_idx == Some(index)
        || data
            .reader_bind
            .hive_partitioning_indexes
            .iter()
            .any(|(_, i)| *i == index)
    {
        return None;
    }
    let mut types = data.types.clone();
    *types.get_mut(index)? = ty.clone();
    Some(Arc::new(data.with_types(types)))
}

fn options_view(file_options: &MultiFileOptions) -> MultiFileOptionsView {
    MultiFileOptionsView {
        union_by_name: file_options.union_by_name,
        hive_partitioning: file_options.hive_partitioning,
        filename: file_options.filename,
    }
}

/// `CSVSchemaDiscovery::SchemaDiscovery`: sniffs the first file(s) for the schema.
fn schema_discovery(
    casts: &Arc<CastFunctionSet>,
    options: &mut CsvReaderOptions,
    file_options: &MultiFileOptionsView,
    return_types: &mut Vec<LogicalType>,
    names: &mut Vec<roastedduck_common::ByteString>,
    files: &FileList,
) -> Result<(CsvSchema, Arc<CsvBufferManager>)> {
    let mut schemas = Vec::new();
    let option_og = options.clone();
    let required_number_of_lines = SNIFF_SIZE.wrapping_mul(options.sample_size_chunks);
    let mut total_number_of_rows: u64 = 0;
    let mut current_file = 0;
    let first = files.files[0].clone();
    options.file_path.clone_from(&first);
    let buffer_manager = Arc::new(CsvBufferManager::new(options, &first)?);
    let mut only_header_or_empty_files = 0;
    {
        let mut sniffer = CsvSniffer::new(
            options,
            file_options,
            Arc::clone(&buffer_manager),
            Arc::clone(casts),
            true,
        );
        let result = sniffer.sniff_csv(false)?;
        let lines_sniffed = sniffer.lines_sniffed();
        let empty_or_only_header = sniffer.empty_or_only_header();
        drop(sniffer);
        let rows_read = lines_sniffed.wrapping_sub(
            options.dialect_options.skip_rows.value() + u64::from(options.dialect_options.header.value()),
        );
        let empty = buffer_manager
            .get_buffer(0)?
            .is_none_or(|buffer| buffer.actual_size() == 0);
        schemas.push(CsvSchema::new(
            &result.names,
            &result.return_types,
            &first,
            rows_read,
            empty,
        ));
        total_number_of_rows += lines_sniffed;
        current_file += 1;
        if empty_or_only_header {
            only_header_or_empty_files += 1;
        }
    }
    let max_files_to_sniff = if options.files_to_sniff == -1 {
        usize::MAX
    } else {
        usize::try_from(options.files_to_sniff).unwrap_or(0)
    };
    let files_to_sniff = files.files.len().min(max_files_to_sniff);
    while total_number_of_rows < required_number_of_lines && current_file < files_to_sniff {
        let mut option_copy = option_og.clone();
        option_copy.file_path.clone_from(&files.files[current_file]);
        let file_buffer_manager = Arc::new(CsvBufferManager::new(&option_copy, &files.files[current_file])?);
        let path = option_copy.file_path.clone();
        let mut sniffer = CsvSniffer::new(
            &mut option_copy,
            file_options,
            Arc::clone(&file_buffer_manager),
            Arc::clone(casts),
            true,
        );
        let result = sniffer.sniff_csv(false)?;
        let lines_sniffed = sniffer.lines_sniffed();
        let empty_or_only_header = sniffer.empty_or_only_header();
        drop(sniffer);
        let rows_read = lines_sniffed.wrapping_sub(
            option_copy.dialect_options.skip_rows.value()
                + u64::from(option_copy.dialect_options.header.value()),
        );
        if file_buffer_manager
            .get_buffer(0)?
            .is_none_or(|buffer| buffer.actual_size() == 0)
        {
            schemas.push(CsvSchema::new(&[], &[], b"", 0, true));
        } else {
            schemas.push(CsvSchema::new(
                &result.names,
                &result.return_types,
                &path,
                rows_read,
                false,
            ));
        }
        total_number_of_rows += lines_sniffed;
        if empty_or_only_header {
            only_header_or_empty_files += 1;
        }
        current_file += 1;
    }
    let mut best_schema = CsvSchema::default();
    for schema in &schemas {
        if best_schema.is_empty() || best_schema.rows_read() == 0 {
            best_schema = schema.clone();
        } else if schema.rows_read() != 0 {
            best_schema.merge_schemas(schema, options.null_padding);
        }
    }
    best_schema.replace_null_with_varchar();
    if names.is_empty() {
        *names = best_schema.names();
        *return_types = best_schema.types();
    }
    if names.is_empty() && return_types.is_empty() {
        return Err(Error::invalid_input(
            "No columns found in CSV files. Provide the columns option or ensure at least one file contains a header or data row.",
        ));
    }
    if only_header_or_empty_files == current_file && !options.columns_set {
        for i in 0..return_types.len() {
            if options.sql_types_per_column.is_empty() {
                if i < options.sql_type_list.len() {
                    continue;
                }
            } else if options.sql_types_per_column.contains_key(&names[i]) {
                continue;
            }
            return_types[i] = LogicalType::VARCHAR;
        }
    }
    Ok((best_schema, buffer_manager))
}

/// `MultiFileBindInternal` with `CSVMultiFileInfo`: binds a read of `files`; for
/// `COPY FROM`, `expected` holds the names and types of the target table.
pub fn bind_csv_files(
    casts: &Arc<CastFunctionSet>,
    files: FileList,
    mut file_options: MultiFileOptions,
    mut options: CsvReaderOptions,
    expected: Option<(&[roastedduck_common::ByteString], &[LogicalType])>,
) -> Result<ReadCsvData> {
    // InitializeBindData
    if files.expand_result() == FileExpandResult::MultipleFiles {
        options.multi_file_reader = true;
    }
    options.verify(&options_view(&file_options))?;
    file_options.check_mapping()?;
    if !file_options.union_by_name && !options.auto_detect && !options.columns_set {
        return Err(Error::binder(
            "read_csv requires columns to be specified through the 'columns' option. Use read_csv_auto or set read_csv(..., AUTO_DETECT=TRUE) to automatically guess columns.",
        ));
    }
    file_options.auto_detect_hive_partitioning(&files, casts)?;
    let view = options_view(&file_options);
    let mut names = Vec::new();
    let mut types = Vec::new();
    let mut csv_schema = CsvSchema::default();
    let mut union_readers = Vec::new();
    let mut first_buffer_manager = None;
    let mut rows_per_file = 42; // ReadSingleCSVFileCardinality without a sniffer
    let reader_bind;
    if file_options.union_by_name || !file_options.schema.is_empty() {
        // A schema, like union_by_name, can read files with different physical layouts.
        for field in &file_options.schema {
            names.push(field.name.clone());
            types.push(field.logical_type.clone());
        }
        let mut union_names_map = HashMap::new();
        for (file_idx, file) in files.files.iter().enumerate() {
            if !file_options.schema.is_empty() && !options.auto_detect {
                let mut reader_options = options.clone();
                reader_options.dialect_options.num_cols = options.name_list.len() as u64;
                union_readers.push(CsvUnionData {
                    file: file.clone(),
                    names: options.name_list.clone(),
                    types: options.sql_type_list.clone(),
                    options: reader_options,
                });
                continue;
            }
            let scan =
                CsvFileScan::sniffed(Arc::clone(casts), file, file_idx as u64, options.clone(), &view)?;
            if file_idx == 0 && !scan.types.is_empty() {
                rows_per_file = scan.buffer_manager.estimated_file_size() / (5 * scan.types.len() as u64);
            }
            if file_options.union_by_name {
                combine_union_types(
                    &scan.names,
                    &scan.types,
                    &mut types,
                    &mut names,
                    &mut union_names_map,
                );
            }
            let mut reader_options = scan.options.clone();
            reader_options.auto_detect = false;
            union_readers.push(CsvUnionData {
                file: file.clone(),
                names: scan.names.clone(),
                types: scan.types.clone(),
                options: reader_options,
            });
        }
        reader_bind = bind_options(&file_options, &files, &mut types, &mut names)?;
        if file_options.union_by_name && !options.sql_types_per_column.is_empty() {
            let names_in_types: Vec<roastedduck_common::ByteString> = options
                .sql_types_per_column
                .iter()
                .map(|(name, _)| name.to_owned())
                .collect();
            let error = CsvError::column_types_error(names_in_types, &names);
            if !error.error_message.is_empty() {
                return Err(Error::binder(error.error_message));
            }
            for (i, name) in names.iter().enumerate() {
                if let Some(&index) = options.sql_types_per_column.get(name) {
                    types[i] = options.sql_type_list[index].clone();
                }
            }
        }
    } else {
        if options.auto_detect {
            let (schema, buffer_manager) =
                schema_discovery(casts, &mut options, &view, &mut types, &mut names, &files)?;
            csv_schema = schema;
            if !types.is_empty() {
                rows_per_file = buffer_manager.estimated_file_size() / (5 * types.len() as u64);
            }
            first_buffer_manager = Some(buffer_manager);
        } else {
            names.clone_from(&options.name_list);
            types.clone_from(&options.sql_type_list);
        }
        options.dialect_options.num_cols = names.len() as u64;
        reader_bind = bind_options(&file_options, &files, &mut types, &mut names)?;
    }
    // FinalizeBindData
    if !options.force_not_null_names.is_empty() {
        for force_name in &options.force_not_null_names {
            if !names.iter().any(|name| name.eq_ignore_ascii_case(force_name)) {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "\"force_not_null\" expected to find {force_name}, but it was not found in the table"
                )));
            }
        }
        // Resolve names against the union first, then map each file to
        // the positions it actually contains. Absent fields stay NULL.
        let flags = |columns: &[roastedduck_common::ByteString]| {
            columns
                .iter()
                .map(|name| {
                    options
                        .force_not_null_names
                        .iter()
                        .any(|force| force.eq_ignore_ascii_case(name))
                })
                .collect()
        };
        options.force_not_null = flags(&names);
        for reader in &mut union_readers {
            reader.options.force_not_null = flags(&reader.names);
        }
    }
    for ty in &mut types {
        if ty.id() == LogicalTypeId::SqlNull {
            *ty = LogicalType::VARCHAR;
        }
    }
    options.finalize()?;
    if let Some((expected_names, expected_types)) = expected {
        if expected_types.len() != types.len() {
            return Err(Error::conversion(roastedduck_common::byte_format!(
                "Failed to read file(s) \"{}\" - column count mismatch: expected {} columns but found {}",
                files.first_file().unwrap_or_default(),
                expected_types.len(),
                types.len()
            )));
        }
        types = expected_types.to_vec();
        let _ = expected_names;
    }
    file_options.verify_column_statistics(&names, &types, casts)?;
    Ok(ReadCsvData {
        files,
        options,
        file_options,
        names,
        types,
        reader_bind,
        csv_schema,
        union_readers,
        rows_per_file,
        buffer_manager: Mutex::new(first_buffer_manager),
        casts: Arc::clone(casts),
        threads: std::thread::available_parallelism().map_or(1, |threads| threads.get() as u64),
        client: roastedduck_function::file_system::opener(),
    })
}

/// `MultiFileFunction::MultiFileBind` for `read_csv`.
fn read_csv_bind(function_name: &str, input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let context = client_context(input)?;
    let parse_type = |text: &str| transform_string_to_logical_type(context, text);
    let first = input
        .inputs
        .first()
        .ok_or_else(|| Error::internal("read_csv without a file argument"))?;
    let single = function_name == "read_single_csv_file";
    // `allow_empty` decides how the file list is expanded, so it is parsed first.
    let mut file_options = MultiFileOptions::default();
    if let Some((key, value)) = input
        .named_parameters
        .iter()
        .find(|(key, _)| key.as_bytes().eq_ignore_ascii_case(b"allow_empty"))
    {
        file_options.parse_option(key, value, &parse_type)?;
    }
    let files = if single {
        file_options.auto_detect_hive_partitioning = false;
        let entry = crate::multi_file::FileEntry::single(function_name, first)?;
        if entry.path.is_empty() {
            return Err(Error::binder(format!("{function_name} requires a non-empty file name")));
        }
        FileList { files: vec![entry.path] }
    } else {
        crate::multi_file::expand_input(function_name, first, Some("csv"), file_options.allow_empty)?
    };
    let mut options = CsvReaderOptions::default();
    for (key, value) in input.named_parameters {
        if file_options.parse_mapping(key, value, context)? {
            continue;
        }
        if file_options.parse_option(key, value, &parse_type)? {
            continue;
        }
        options.parse_option(key, value, &parse_type)?;
    }
    if file_options.allow_empty && files.files.is_empty() {
        // `MultiFileFunction::IsEmptyResult`: one BOOLEAN column named "empty", no rows.
        let data = ReadCsvData {
            files,
            options,
            file_options,
            names: vec!["empty".into()],
            types: vec![LogicalType::BOOLEAN],
            reader_bind: MultiFileBindData::default(),
            csv_schema: CsvSchema::default(),
            union_readers: Vec::new(),
            rows_per_file: 0,
            buffer_manager: Mutex::new(None),
            casts: Arc::clone(&context.casts),
            threads: 1,
            client: None,
        };
        return Ok(TableFunctionBindOutput {
            return_types: data.types.clone(),
            names: data.names.clone(),
            bind_data: Some(Arc::new(data)),
        });
    }
    let data = bind_csv_files(&context.casts, files, file_options, options, None)?;
    Ok(TableFunctionBindOutput {
        return_types: data.types.clone(),
        names: data.names.clone(),
        bind_data: Some(Arc::new(data)),
    })
}

/// The frozen file relation exposes physical CSV columns as metadata; virtual
/// filename/hive columns remain available to the executing table function.
#[derive(Debug)]
pub struct CsvRelationOptions {
    pub names: Vec<roastedduck_common::ByteString>,
    pub types: Vec<LogicalType>,
    pub parameters: Vec<(roastedduck_common::ByteString, Value)>,
}

/// Captures a relation's sniffed dialect and schema before it is executed
/// (`ReadCSVRelationBind` followed by `CSVReaderOptions::ToNamedParameters`).
pub fn relation_options(
    context: &ClientContext,
    paths: &[roastedduck_common::ByteString],
    parameters: &[(roastedduck_common::ByteString, Value)],
) -> Result<CsvRelationOptions> {
    let inputs = [Value::list(
        LogicalType::VARCHAR,
        paths
            .iter()
            .map(|p| Value::try_varchar(p))
            .collect::<Result<Vec<_>>>()?,
    )];
    let input = TableFunctionBindInput {
        inputs: &inputs,
        named_parameters: parameters,
        input_table_types: &[],
        input_table_names: &[],
        binder: Some(context),
    };
    let bound = read_csv_bind("ReadCSVRelation", &input)?;
    let data = bound
        .bind_data
        .as_ref()
        .and_then(|d| d.as_any().downcast_ref::<ReadCsvData>())
        .ok_or_else(|| Error::internal("Missing CSV relation bind data"))?;
    let (names, types) = if data.file_options.union_by_name {
        (data.names.clone(), data.types.clone())
    } else if data.csv_schema.columns.is_empty() {
        (data.options.name_list.clone(), data.options.sql_type_list.clone())
    } else {
        (
            data.csv_schema.columns.iter().map(|c| c.name.clone()).collect(),
            data.csv_schema.columns.iter().map(|c| c.ty.clone()).collect(),
        )
    };
    let mut options = data.options.clone();
    if !data.file_options.union_by_name {
        let state = &mut options.dialect_options.state_machine_options;
        state.escape.change_set_by_user_true();
        state.delimiter.change_set_by_user_true();
        state.quote.change_set_by_user_true();
        state.comment.change_set_by_user_true();
        options.dialect_options.header.change_set_by_user_true();
        options.dialect_options.skip_rows.change_set_by_user_true();
    }
    let mut result =
        roastedduck_common::CaseInsensitiveMap::<Value, roastedduck_common::ByteString>::default();
    for (key, value) in parameters {
        result.insert(key, value.clone());
    }
    for (key, value) in options.to_named_parameters()? {
        result.insert(key, value);
    }
    result.insert("auto_detect", Value::boolean(false));
    if !data.file_options.union_by_name {
        let columns = if data.csv_schema.columns.is_empty() {
            options
                .name_list
                .iter()
                .zip(&options.sql_type_list)
                .map(|(n, t)| Value::try_varchar(&t.to_bytes()).map(|value| (n.clone(), value)))
                .collect::<Result<Vec<_>>>()?
        } else {
            data.csv_schema
                .columns
                .iter()
                .map(|c| Value::try_varchar(&c.ty.to_bytes()).map(|value| (c.name.clone(), value)))
                .collect::<Result<Vec<_>>>()?
        };
        let fields = columns
            .iter()
            .map(|(name, _)| (name.clone(), LogicalType::VARCHAR))
            .collect();
        result.insert(
            "columns",
            Value::from_children(
                LogicalType::struct_type(fields),
                columns.into_iter().map(|(_, v)| v).collect(),
            ),
        );
    }
    for key in ["names", "column_names", "types", "dtypes"] {
        result.remove(key);
    }
    Ok(CsvRelationOptions {
        names,
        types,
        parameters: result.into_iter().collect(),
    })
}

/// Where a projected output column comes from.
#[derive(Clone, Debug)]
enum ColumnSource {
    /// The reader's output column at this index.
    Reader(usize),
    Constant(Value),
}

/// The scan of the current file (a `CSVFileScan` with its column mapping and the
/// boundary state of `CSVGlobalState`).
struct FileState {
    file_scan: Arc<CsvFileScan>,
    sources: Vec<ColumnSource>,
    reader_types: Vec<LogicalType>,
    boundary: CsvIterator,
    initialized: bool,
    buffer_in_use: Option<Arc<CsvBufferUsage>>,
    scanner: Option<StringValueScanner>,
}

/// The state of a `read_csv` scan (DuckDB's `CSVGlobalState` with the multi-file
/// global state, scanned by one thread).
struct CsvScanState {
    file_idx: usize,
    current: Option<FileState>,
    scanner_idx: u64,
    single_threaded: bool,
    /// The rejects tables with `store_rejects`.
    rejects: Option<Arc<crate::rejects::CsvRejectsTable>>,
    /// The rejects file index of each file read so far (`rejects_file_indexes`).
    rejects_file_indexes: Vec<u64>,
}

/// `MultiFileColumnMapper::ThrowColumnNotFoundError`.
fn column_not_found(data: &ReadCsvData, file: &CsvFileScan, name: &[u8]) -> Error {
    Error::invalid_input(roastedduck_common::byte_format!(
        "Failed to read file \"{}\": schema mismatch in glob: column \"{name}\" was read from the original file \"{}\", but could not be found in file \"{}\".\nCandidate names: {}\nIf you are trying to read files with different schemas, try setting union_by_name=True",
        file.file_path,
        data.files.first_file().unwrap_or_default(),
        file.file_path,
        roastedduck_common::ByteString::join(&file.names, b", ")
    ))
}

/// `CreateReader` + `CreateMapping` + `PrepareReader` for one file.
fn open_file(data: &ReadCsvData, file_idx: usize, column_ids: &[u64]) -> Result<FileState> {
    let file = &data.files.files[file_idx];
    let view = data.view();
    let mut file_scan = if let Some(union_data) = data.union_readers.get(file_idx) {
        CsvFileScan::new(
            Arc::clone(&data.casts),
            &union_data.file,
            file_idx as u64,
            union_data.options.clone(),
            &view,
            &union_data.names,
            &union_data.types,
            &data.csv_schema,
            None,
            false,
        )?
    } else {
        let mut options = data.options.clone();
        if data.files.expand_result() == FileExpandResult::SingleFile {
            options.auto_detect = false;
        }
        let mut buffer_manager = None;
        if file_idx == 0 {
            buffer_manager = data
                .buffer_manager
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .filter(|manager| manager.file_path() == file.as_bytes());
        }
        let csv_count = usize::try_from(data.options.dialect_options.num_cols).unwrap_or(usize::MAX);
        CsvFileScan::new(
            Arc::clone(&data.casts),
            file,
            file_idx as u64,
            options,
            &view,
            &data.names[..csv_count.min(data.names.len())],
            &data.types[..csv_count.min(data.types.len())],
            &data.csv_schema,
            buffer_manager,
            false,
        )?
    };
    // CreateMapping: by name, the reader converting types itself (`UseCastMap`).
    let mut sources = Vec::with_capacity(column_ids.len());
    let mut reader_types = Vec::new();
    let hive_partitions = if data.reader_bind.hive_partitioning_indexes.is_empty() {
        std::collections::BTreeMap::default()
    } else {
        hive_parse(file)
    };
    for &global_id in column_ids {
        match global_id {
            crate::multi_file::COLUMN_IDENTIFIER_FILENAME => {
                sources.push(ColumnSource::Constant(Value::try_varchar(file)?));
                continue;
            }
            crate::multi_file::COLUMN_IDENTIFIER_FILE_INDEX => {
                sources.push(ColumnSource::Constant(Value::ubigint(file_idx as u64)));
                continue;
            }
            _ => {}
        }
        let global = global_id as usize;
        if global >= data.names.len() {
            // The empty column of a scan reading no column.
            sources.push(ColumnSource::Constant(Value::null(LogicalType::BOOLEAN)));
            continue;
        }
        if data.reader_bind.filename_idx == Some(global) {
            sources.push(ColumnSource::Constant(Value::try_varchar(file)?));
            continue;
        }
        if let Some((key, _)) = data
            .reader_bind
            .hive_partitioning_indexes
            .iter()
            .find(|(_, index)| *index == global)
        {
            let value = hive_partitions.get(key).cloned().unwrap_or_default();
            let constant = data.file_options.hive_partition_value(&value, key, &data.casts)?;
            sources.push(ColumnSource::Constant(constant));
            continue;
        }
        let name = if let Some(field) = data.file_options.schema.get(global) {
            let Some(source) = field.source_name(&file_scan.names) else {
                sources.push(ColumnSource::Constant(field.default_value.clone()));
                continue;
            };
            source
        } else {
            &data.names[global]
        };
        let global_type = &data.types[global];
        let Some(local) = file_scan
            .names
            .iter()
            .position(|local| local.eq_ignore_ascii_case(name))
        else {
            if data.file_options.union_by_name {
                sources.push(ColumnSource::Constant(Value::null(global_type.clone())));
                continue;
            }
            return Err(column_not_found(data, &file_scan, name));
        };
        let local_type = file_scan
            .types
            .get(local)
            .cloned()
            .unwrap_or(LogicalType::VARCHAR);
        if *global_type != local_type {
            file_scan.cast_map.insert(local as u64, global_type.clone());
        }
        sources.push(ColumnSource::Reader(reader_types.len()));
        reader_types.push(global_type.clone());
        file_scan.column_ids.push(local as u64);
    }
    // PrepareReader
    file_scan.initialize_file_names_types();
    file_scan.set_start()?;
    Ok(FileState {
        file_scan: Arc::new(file_scan),
        sources,
        reader_types,
        boundary: CsvIterator::default(),
        initialized: false,
        buffer_in_use: None,
        scanner: None,
    })
}

/// `CSVGlobalState::Next`: the scanner of the next boundary of the file.
fn next_scanner(state: &mut CsvScanState, file: &mut FileState) -> Result<Option<StringValueScanner>> {
    let file_scan = &file.file_scan;
    if file.initialized {
        if file.boundary.done
            || !file
                .boundary
                .next(&file_scan.buffer_manager, &file_scan.options)?
        {
            return Ok(None);
        }
    } else {
        file.boundary = file_scan.start_iterator;
        file.boundary
            .set_current_boundary_to_position(state.single_threaded, &file_scan.options);
        file.buffer_in_use = Some(Arc::new(CsvBufferUsage {
            buffer_manager: Arc::clone(&file_scan.buffer_manager),
            buffer_idx: file.boundary.buffer_idx(),
        }));
        file.initialized = true;
    }
    if file
        .buffer_in_use
        .as_ref()
        .is_none_or(|usage| usage.buffer_idx != file.boundary.buffer_idx())
    {
        file.buffer_in_use = Some(Arc::new(CsvBufferUsage {
            buffer_manager: Arc::clone(&file_scan.buffer_manager),
            buffer_idx: file.boundary.buffer_idx(),
        }));
    }
    let scanner_idx = state.scanner_idx;
    state.scanner_idx += 1;
    let mut scanner = StringValueScanner::new(
        scanner_idx,
        Arc::clone(&file_scan.buffer_manager),
        Arc::clone(&file_scan.state_machine),
        Arc::clone(&file_scan.error_handler),
        Some(Arc::clone(file_scan)),
        false,
        file.boundary,
        roastedduck_common::STANDARD_VECTOR_SIZE as u64,
    )?;
    scanner.buffer_tracker.clone_from(&file.buffer_in_use);
    Ok(Some(scanner))
}

/// `CSVGlobalState::FinishScan`.
fn finish_scan(scanner: StringValueScanner) {
    if let Some(file_scan) = &scanner.csv_file_scan {
        let (start_pos, end_pos) = scanner.validation_line();
        file_scan
            .validator
            .insert(scanner.scanner_idx, ValidatorLine { start_pos, end_pos });
    }
    drop(scanner);
}

/// `CSVGlobalState::FinishFile`.
fn finish_file(data: &ReadCsvData, state: &mut CsvScanState, file: &FileState) -> Result<()> {
    let ignore_or_store_errors = data.options.ignore_errors.value() || data.options.store_rejects.value();
    if !state.single_threaded && !ignore_or_store_errors {
        file.file_scan.validator.verify()?;
    }
    file.file_scan.error_handler.error_if_any()?;
    fill_rejects_table(data, state, &file.file_scan)
}

/// `CSVGlobalState::FillRejectsTable`.
fn fill_rejects_table(data: &ReadCsvData, state: &mut CsvScanState, file: &CsvFileScan) -> Result<()> {
    let (Some(rejects), Some(client)) = (&state.rejects, &data.client) else {
        return Ok(());
    };
    let scan_idx = client.query_id();
    // File indexes are assigned in file order, whatever order the files finish in.
    let file_idx = file.file_idx as usize;
    while state.rejects_file_indexes.len() <= file_idx {
        state
            .rejects_file_indexes
            .push(rejects.current_file_index(scan_idx));
    }
    rejects.fill(
        client,
        file,
        (scan_idx, state.rejects_file_indexes[file_idx]),
        &data.names,
        data.options.rejects_limit,
    )
}

/// The `read_csv` scan: the next chunk of every output column.
fn read_csv_scan(
    bind_data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    scan_state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<ReadCsvData>())
        .ok_or_else(|| Error::internal("read_csv scan without bind data"))?;
    if scan_state.local.is_none() {
        let file_count = data.files.files.len() as u64;
        let many_csv_files = file_count > 1 && file_count > data.threads * 2;
        // `CSVMultiFileInfo::InitializeGlobalState`: the rejects tables are created.
        let rejects = match (&data.client, data.options.store_rejects.value()) {
            (Some(client), true) => {
                let rejects = crate::rejects::CsvRejectsTable::get_or_create(
                    client,
                    data.options.rejects_scan_name.get(),
                    data.options.rejects_table_name.get(),
                )?;
                rejects.initialize_table(client)?;
                Some(rejects)
            }
            _ => None,
        };
        scan_state.local = Some(Box::new(CsvScanState {
            file_idx: 0,
            current: None,
            scanner_idx: 0,
            single_threaded: many_csv_files || !data.options.parallel,
            rejects,
            rejects_file_indexes: Vec::new(),
        }));
    }
    let state = scan_state
        .local
        .as_mut()
        .and_then(|local| local.downcast_mut::<CsvScanState>())
        .ok_or_else(|| Error::internal("read_csv scan state"))?;
    loop {
        let mut file = if let Some(file) = state.current.take() {
            file
        } else {
            if state.file_idx >= data.files.files.len() {
                *chunk = DataChunk::new(
                    column_ids
                        .iter()
                        .map(|&id| Vector::constant_null(data.column_type(id)))
                        .collect(),
                    0,
                );
                return Ok(false);
            }
            open_file(data, state.file_idx, column_ids)?
        };
        if file.scanner.is_none() {
            if let Some(scanner) = next_scanner(state, &mut file)? {
                file.scanner = Some(scanner);
            } else {
                file.buffer_in_use = None;
                finish_file(data, state, &file)?;
                state.file_idx += 1;
                continue;
            }
        }
        let Some(scanner) = file.scanner.as_mut() else {
            continue;
        };
        if scanner.finished_iterator() {
            if let Some(scanner) = file.scanner.take() {
                finish_scan(scanner);
            }
            state.current = Some(file);
            continue;
        }
        let result = scanner.flush(&file.reader_types)?;
        let Some(reader_chunk) = result.filter(|chunk| !chunk.is_empty()) else {
            if let Some(scanner) = file.scanner.take() {
                finish_scan(scanner);
            }
            state.current = Some(file);
            continue;
        };
        let rows = reader_chunk.len();
        let reader_columns = reader_chunk.into_columns();
        // One output column per scanned column id (`projected_output`).
        let columns = file
            .sources
            .iter()
            .map(|source| match source {
                ColumnSource::Reader(index) => Ok(reader_columns[*index].clone()),
                ColumnSource::Constant(value) => Vector::constant(value),
            })
            .collect::<Result<Vec<_>>>()?;
        *chunk = DataChunk::new(columns, rows);
        state.current = Some(file);
        return Ok(true);
    }
}

/// The output columns of a file, shared by the threads scanning its boundaries.
#[derive(Debug)]
struct FileOutput {
    sources: Vec<ColumnSource>,
    reader_types: Vec<LogicalType>,
    buffer_manager: Arc<CsvBufferManager>,
}

/// A file whose boundaries are handed out or still scanned (`CSVFileScan` with its
/// `started_tasks` / `finished_tasks`).
struct ActiveFile {
    file: FileState,
    output: Arc<FileOutput>,
    /// The scanners handed out and not finished yet.
    active_scanners: usize,
    /// Whether every boundary was handed out (`FinishLaunchingTasks`).
    exhausted: bool,
}

/// The shared state of a parallel `read_csv` scan (`CSVGlobalState`).
struct ParallelCsvInner {
    scan: CsvScanState,
    /// The files with boundaries left or scanners running, by file index.
    files: std::collections::BTreeMap<usize, ActiveFile>,
    /// The file handing out boundaries.
    current: Option<usize>,
    failed: bool,
}

struct ParallelCsvGlobal {
    column_ids: Vec<u64>,
    inner: Mutex<ParallelCsvInner>,
    max_threads: usize,
}

/// The state of one thread: the scanner of the boundary it reads.
#[derive(Default)]
struct ParallelCsvLocal {
    scanner: Option<StringValueScanner>,
    output: Option<Arc<FileOutput>>,
    file_idx: usize,
    batch_index: u64,
    rows_scanned: u64,
    /// The bytes of the stored files this thread counted (`CountBytesScanned`).
    bytes_scanned: u64,
}

/// `CSVMultiFileInfo::InitializeGlobalState` + `MaxThreads`.
fn csv_init_global(
    bind_data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    _: &[roastedduck_types::ColumnIndex],
    _: Option<&roastedduck_function::logging::OperatorLogger>,
) -> Result<roastedduck_function::ParallelScanGlobal> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<ReadCsvData>())
        .ok_or_else(|| Error::internal("read_csv scan without bind data"))?;
    let file_count = data.files.files.len() as u64;
    let many_csv_files = file_count > 1 && file_count > data.threads * 2;
    let single_threaded = many_csv_files || !data.options.parallel;
    let rejects = match (&data.client, data.options.store_rejects.value()) {
        (Some(client), true) => {
            let rejects = crate::rejects::CsvRejectsTable::get_or_create(
                client,
                data.options.rejects_scan_name.get(),
                data.options.rejects_table_name.get(),
            )?;
            rejects.initialize_table(client)?;
            Some(rejects)
        }
        _ => None,
    };
    // `MaxThreads`: one file is split in boundaries of `BytesPerThread`; several files use
    // every thread.
    let max_threads = if single_threaded {
        1
    } else if data.files.expand_result() == FileExpandResult::MultipleFiles {
        usize::try_from(data.threads).unwrap_or(1).max(1)
    } else {
        let file_size = data
            .buffer_manager
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|manager| manager.file_size());
        match file_size {
            Some(size) => {
                let bytes_per_thread = CsvIterator::bytes_per_thread(&data.options).max(1);
                usize::try_from(size / bytes_per_thread + 1).unwrap_or(usize::MAX)
            }
            None => usize::try_from(data.threads).unwrap_or(1).max(1),
        }
    };
    Ok(Arc::new(ParallelCsvGlobal {
        column_ids: column_ids.to_vec(),
        inner: Mutex::new(ParallelCsvInner {
            scan: CsvScanState {
                file_idx: 0,
                current: None,
                scanner_idx: 0,
                single_threaded,
                rejects,
                rejects_file_indexes: Vec::new(),
            },
            files: std::collections::BTreeMap::new(),
            current: None,
            failed: false,
        }),
        max_threads,
    }))
}

/// `CSVGlobalState::Next` for one thread: the scanner of the next boundary, opening the
/// next file when the current one has handed out all of its boundaries; `false` when the
/// scan is done. Files whose last scanner finished are finished here.
fn claim_scanner(data: &ReadCsvData, global: &ParallelCsvGlobal, local: &mut ParallelCsvLocal) -> Result<bool> {
    let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
    let ParallelCsvInner {
        scan,
        files,
        current,
        failed,
    } = &mut *inner;
    if *failed {
        return Ok(false);
    }
    loop {
        let file_idx = if let Some(file_idx) = *current {
            file_idx
        } else {
            if scan.file_idx >= data.files.files.len() {
                return Ok(false);
            }
            let file_idx = scan.file_idx;
            scan.file_idx += 1;
            let file = open_file(data, file_idx, &global.column_ids)?;
            let output = Arc::new(FileOutput {
                sources: file.sources.clone(),
                reader_types: file.reader_types.clone(),
                buffer_manager: Arc::clone(&file.file_scan.buffer_manager),
            });
            files.insert(
                file_idx,
                ActiveFile {
                    file,
                    output,
                    active_scanners: 0,
                    exhausted: false,
                },
            );
            *current = Some(file_idx);
            file_idx
        };
        let Some(active) = files.get_mut(&file_idx) else {
            return Err(Error::internal("read_csv: the current file is not active"));
        };
        if let Some(scanner) = next_scanner(scan, &mut active.file)? {
            active.active_scanners += 1;
            local.scanner = Some(scanner);
            local.output = Some(Arc::clone(&active.output));
            local.file_idx = file_idx;
            return Ok(true);
        }
        // `FinishLaunchingTasks`.
        active.exhausted = true;
        local.bytes_scanned += active.output.buffer_manager.take_stored_bytes();
        active.file.buffer_in_use = None;
        *current = None;
        if active.active_scanners == 0
            && let Some(finished) = files.remove(&file_idx)
        {
            finish_file(data, scan, &finished.file)?;
        }
    }
}

/// `CSVGlobalState::FinishScan` + `FinishTask`: the file is finished with its last scanner.
fn release_scanner(data: &ReadCsvData, global: &ParallelCsvGlobal, local: &mut ParallelCsvLocal) -> Result<()> {
    let Some(scanner) = local.scanner.take() else {
        return Ok(());
    };
    finish_scan(scanner);
    if let Some(output) = local.output.take() {
        local.bytes_scanned += output.buffer_manager.take_stored_bytes();
    }
    let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
    let ParallelCsvInner { scan, files, .. } = &mut *inner;
    let Some(active) = files.get_mut(&local.file_idx) else {
        return Err(Error::internal("read_csv: a scanner finished on an inactive file"));
    };
    active.active_scanners -= 1;
    if active.exhausted
        && active.active_scanners == 0
        && let Some(finished) = files.remove(&local.file_idx)
    {
        finish_file(data, scan, &finished.file)?;
    }
    Ok(())
}

/// The next chunk of one thread of a parallel `read_csv` scan.
fn csv_scan_next(
    data: &ReadCsvData,
    global: &ParallelCsvGlobal,
    local: &mut ParallelCsvLocal,
    chunk: &mut DataChunk,
) -> Result<bool> {
    loop {
        if let (Some(scanner), Some(output)) = (local.scanner.as_mut(), local.output.as_ref()) {
            if !scanner.finished_iterator() {
                let result = scanner.flush(&output.reader_types)?;
                local.bytes_scanned += output.buffer_manager.take_stored_bytes();
                if let Some(reader_chunk) = result.filter(|chunk| !chunk.is_empty()) {
                    let rows = reader_chunk.len();
                    local.rows_scanned += rows as u64;
                    let reader_columns = reader_chunk.into_columns();
                    let columns = output
                        .sources
                        .iter()
                        .map(|source| match source {
                            ColumnSource::Reader(index) => Ok(reader_columns[*index].clone()),
                            ColumnSource::Constant(value) => Vector::constant(value),
                        })
                        .collect::<Result<Vec<_>>>()?;
                    *chunk = DataChunk::new(columns, rows);
                    local.batch_index = scanner.scanner_idx;
                    return Ok(true);
                }
            }
            release_scanner(data, global, local)?;
            continue;
        }
        if !claim_scanner(data, global, local)? {
            return Ok(false);
        }
    }
}

fn csv_parallel_scan_chunk(
    bind_data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    global: &roastedduck_function::ParallelScanGlobal,
    local: &mut roastedduck_function::ParallelScanLocal,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<ReadCsvData>())
        .ok_or_else(|| Error::internal("read_csv scan without bind data"))?;
    let global = global
        .downcast_ref::<ParallelCsvGlobal>()
        .ok_or_else(|| Error::internal("read_csv scan global state"))?;
    let local = local
        .downcast_mut::<ParallelCsvLocal>()
        .ok_or_else(|| Error::internal("read_csv scan local state"))?;
    let result = csv_scan_next(data, global, local, chunk);
    if result.is_err() {
        global.inner.lock().unwrap_or_else(PoisonError::into_inner).failed = true;
    } else if matches!(result, Ok(false)) {
        *chunk = DataChunk::new(
            column_ids
                .iter()
                .map(|&id| Vector::constant_null(data.column_type(id)))
                .collect(),
            0,
        );
    }
    result
}

/// `MultiFileGetMetrics`: the number of files opened and the first file names.
fn csv_dynamic_to_string(
    bind_data: Option<&dyn FunctionData>,
    global: &roastedduck_function::ParallelScanGlobal,
) -> Vec<(ByteString, ByteString)> {
    let (Some(data), Some(global)) = (
        bind_data.and_then(|data| data.as_any().downcast_ref::<ReadCsvData>()),
        global.downcast_ref::<ParallelCsvGlobal>(),
    ) else {
        return Vec::new();
    };
    let files_loaded = global
        .inner
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .scan
        .file_idx;
    dynamic_to_string(files_loaded, &data.files.files)
}

/// The parallel scan of `read_csv`: the threads take the boundaries of the files in order
/// (`CSVGlobalState`), and a chunk's batch index is its scanner's index.
fn csv_parallel_scan() -> roastedduck_function::ParallelTableScan {
    roastedduck_function::ParallelTableScan {
        init_global: Arc::new(csv_init_global),
        init_local: Arc::new(|_| Ok(Box::new(ParallelCsvLocal::default()) as roastedduck_function::ParallelScanLocal)),
        scan: Arc::new(csv_parallel_scan_chunk),
        max_threads: Arc::new(|global| {
            global
                .downcast_ref::<ParallelCsvGlobal>()
                .map_or(1, |global| global.max_threads)
        }),
        batch_index: Arc::new(|_, local| {
            local
                .downcast_ref::<ParallelCsvLocal>()
                .map_or(0, |local| local.batch_index)
        }),
        partition_data: None,
        dynamic_to_string: Some(Arc::new(csv_dynamic_to_string)),
        metrics: Some(Arc::new(|_, local| {
            let (rows_scanned, bytes_scanned) = local
                .downcast_ref::<ParallelCsvLocal>()
                .map_or((0, 0), |local| (local.rows_scanned, local.bytes_scanned));
            roastedduck_function::ScanMetrics {
                rows_scanned,
                bytes_scanned: Some(bytes_scanned),
                ..Default::default()
            }
        })),
    }
}

/// The named parameters of `read_csv` (`ReadCSVAddNamedParameters`).
pub fn read_csv_parameters() -> Vec<(String, LogicalType)> {
    let mut parameters = multi_file_parameters();
    parameters.extend(single_csv_parameters());
    parameters
}

/// The options of the CSV reader itself.
pub(crate) fn single_csv_parameters() -> Vec<(String, LogicalType)> {
    let varchar = LogicalType::VARCHAR;
    let any = LogicalType::ANY;
    let boolean = LogicalType::BOOLEAN;
    let bigint = LogicalType::BIGINT;
    let varchar_list = LogicalType::list(LogicalType::VARCHAR);
    [
        ("sep", varchar.clone()),
        ("delim", varchar.clone()),
        ("separator", varchar.clone()),
        ("delimiter", varchar.clone()),
        ("null", any.clone()),
        ("date_format", varchar.clone()),
        ("timestamp_format", varchar.clone()),
        ("quote", varchar.clone()),
        ("new_line", varchar.clone()),
        ("escape", varchar.clone()),
        ("nullstr", any.clone()),
        ("columns", any.clone()),
        ("auto_type_candidates", any.clone()),
        ("header", boolean.clone()),
        ("auto_detect", boolean.clone()),
        ("sample_size", bigint.clone()),
        ("all_varchar", boolean.clone()),
        ("dateformat", varchar.clone()),
        ("timestampformat", varchar.clone()),
        ("normalize_names", boolean.clone()),
        ("compression", varchar.clone()),
        ("skip", bigint.clone()),
        ("max_line_size", bigint.clone()),
        ("maximum_line_size", bigint.clone()),
        ("ignore_errors", boolean.clone()),
        ("store_rejects", boolean.clone()),
        ("rejects_table", varchar.clone()),
        ("rejects_scan", varchar.clone()),
        ("rejects_limit", bigint.clone()),
        ("rejects_line_size_limit", bigint.clone()),
        ("force_not_null", varchar_list.clone()),
        ("buffer_size", bigint.clone()),
        ("decimal_separator", varchar.clone()),
        ("parallel", boolean.clone()),
        ("null_padding", boolean.clone()),
        ("allow_quoted_nulls", boolean.clone()),
        ("column_types", any.clone()),
        ("dtypes", any.clone()),
        ("types", any),
        ("names", varchar_list.clone()),
        ("column_names", varchar_list),
        ("comment", varchar.clone()),
        ("encoding", varchar.clone()),
        ("strict_mode", boolean),
        ("thousands", varchar),
        ("files_to_sniff", bigint),
    ]
    .into_iter()
    .map(|(name, ty)| (name.to_owned(), ty))
    .collect()
}

/// One overload of `read_csv` / `read_csv_auto` (`MultiFileReader::CreateFunctionSet`
/// adds the VARCHAR and LIST(VARCHAR) overloads).
fn read_csv_function(name: &'static str, argument: LogicalType) -> TableFunction {
    let mut function = TableFunction::new(name, vec![argument])
        .with_bind(move |input| read_csv_bind(name, input))
        .with_cardinality(|data| {
            let data = data?.as_any().downcast_ref::<ReadCsvData>()?;
            let estimate = (!data.file_options.schema.is_empty())
                .then(|| data.files.estimate_rows())
                .flatten();
            Some(estimate.unwrap_or_else(|| {
                data.rows_per_file.saturating_mul(data.files.files.len() as u64)
            }))
        })
        .with_scan(read_csv_scan);
    function.parallel_scan = Some(csv_parallel_scan());
    let single = name == "read_single_csv_file";
    if single {
        function.named_parameters = single_csv_parameters();
    } else {
        function.named_parameters = read_csv_parameters();
    }
    function.projection_pushdown = true;
    function.projected_output = true;
    function.empty_column = true;
    if !single {
        function.get_virtual_columns = Some(Arc::new(|bind_data: Option<&dyn FunctionData>| {
            let filename_option = bind_data
                .and_then(|data| data.as_any().downcast_ref::<ReadCsvData>())
                .is_some_and(|data| data.reader_bind.filename_idx.is_some());
            crate::multi_file::multi_file_virtual_columns(filename_option)
        }));
        function.projection_expression_pushdown = Some(Arc::new(project_cast));
        function.file_filter_pushdown = Some(read_csv_file_filter_pushdown());
    }
    // `CSVReaderSerialize`: DuckDB cannot serialize CSV scans.
    function.serialize = Some(Arc::new(|_, _, _| {
        Err(roastedduck_common::Error::not_implemented(
            "CSVReaderSerialize not implemented",
        ))
    }));
    function
}

/// The multi-file functions and the underlying single-file reader.
pub fn read_csv_functions() -> Vec<TableFunctionSet> {
    let mut sets = Vec::new();
    for name in ["read_csv", "read_csv_auto"] {
        let mut set = TableFunctionSet::new(name);
        set.add(read_csv_function(name, LogicalType::VARCHAR));
        set.add(read_csv_function(name, LogicalType::list(LogicalType::ANY)));
        set.add(read_csv_function(name, LogicalType::variant()));
        sets.push(set);
    }
    let mut single = TableFunctionSet::new("read_single_csv_file");
    single.add(read_csv_function("read_single_csv_file", LogicalType::ANY));
    sets.push(single);
    sets
}
