//! The `read_parquet` / `parquet_scan` table function (DuckDB's `ParquetScanFunction`,
//! `ParquetMultiFileInfo` and the parts of `MultiFileFunction` / `MultiFileColumnMapper`
//! it relies on): binding the files' schema, mapping each file's columns onto it and
//! scanning row groups.

mod bound_schema;
mod deserialize;
mod given_statistics;
mod input;
mod projection;
mod read_ahead;
use projection::{OutputMapping, ReadProjection};
use input::FileHints;

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_csv::multi_file::{
    FileExpandResult, FileList, MultiFileBindData, MultiFileOptions, bind_options, combine_union_types,
    hive_parse, multi_file_parameters,
};
use roastedduck_function::cast::{CastFunctionSet, CastParameters};
use roastedduck_function::{
    BindInput, FunctionClient, FunctionData, FunctionState, ParallelScanGlobal, ParallelScanLocal,
    ParallelTableScan, ScalarFunction, TableFunction, TableFunctionBindInput, TableFunctionBindOutput,
    TableFunctionSet, TablePartitionInfo, TableScanState,
};
use roastedduck_planner::ClientContext;
use roastedduck_storage::{TableFilter, TableFilterSet};
use roastedduck_types::{ColumnIndex, DataChunk, LogicalType, LogicalTypeId, Value, Vector};

use crate::column_reader::ChildProjection;
use crate::reader::{ColumnDefinition, ParquetReader, ReaderScanState, ScanColumn};
use crate::schema::{ParquetColumnDefinition, ParquetOptions};

/// The binder's client context of a table function call.
pub(crate) fn client_context<'a>(input: &TableFunctionBindInput<'a>) -> Result<&'a ClientContext> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("parquet function bound without a client context"))
}

/// Configure the file cache and the seekable-file prefetch policy.
/// `prefetch_all_parquet_files` is retained for compatibility in 2.0.
pub(crate) fn set_file_cache_options(context: &ClientContext, options: &mut ParquetOptions) -> Result<()> {
    // A scan-local can_have_nan option is applied after the session default.
    options.can_have_nan = setting_bool_checked(context, "parquet_can_have_nan")?;
    options.disable_prefetch = setting_bool_checked(context, "disable_parquet_prefetching")?;
    options.prefetch = !options.disable_prefetch;
    options.prefetch_column_gap = context
        .function_client
        .settings()
        .and_then(|settings| settings.current_setting("parquet_prefetch_column_gap").ok())
        .filter(|value| !value.is_null())
        .map(|value| value.to_varchar()?.parse::<u64>().map_err(|_| Error::invalid_input(
            "parquet_prefetch_column_gap must be a nonnegative byte count",
        )))
        .transpose()?
        .map(|gap| gap.min(32 << 20));
    options.use_page_index = setting_bool_checked(context, "parquet_use_page_index")?;
    options.file_cache = context.function_client.external_file_cache();
    options.cache_validation = roastedduck_function::external_file_cache::CacheValidationMode::of_client(
        Some(&context.function_client),
    );
    Ok(())
}

/// The current value of a boolean setting (`ClientContext::TryGetCurrentSetting`).
pub(crate) fn setting_bool(context: &ClientContext, name: &str) -> bool {
    context
        .function_client
        .settings()
        .and_then(|settings| settings.current_setting(name).ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// Parquet's option consumers use `Value::GetValue<bool>`, rejecting configured
/// NULL rather than silently interpreting it as false.
pub(crate) fn setting_bool_checked(context: &ClientContext, name: &str) -> Result<bool> {
    let Some(settings) = context.function_client.settings() else {
        return Ok(false);
    };
    let value = settings.current_setting(name)?;
    if value.is_null() {
        return Err(Error::internal_with_stack_trace(
            "Calling GetValueInternal on a value that is NULL",
        ));
    }
    Ok(value.as_bool().unwrap_or(false))
}

pub use roastedduck_csv::multi_file::{
    COLUMN_IDENTIFIER_FILE_INDEX, COLUMN_IDENTIFIER_FILE_ROW_NUMBER, COLUMN_IDENTIFIER_FILENAME,
};

/// DuckDB's Parquet-specific virtual column identifier.
pub const COLUMN_IDENTIFIER_FILE_ROW_GROUP_NUMBER: u64 = (1 << 63) + 12;

/// `MultiFileScanStats`: the statistics of a column from the metadata already read
/// while binding: of the single file, or merged over all files with `union_by_name`.
fn read_parquet_statistics(bind_data: Option<&dyn FunctionData>, column: u64) -> Result<Option<Box<dyn Any + Send>>> {
    let Some(data) = bind_data.and_then(|data| data.as_any().downcast_ref::<ParquetBindData>()) else {
        return Ok(None);
    };
    let Some(index) = usize::try_from(column)
        .ok()
        .filter(|&index| index < data.names.len())
    else {
        return Ok(None);
    };
    if let Some(stats) = data.supplied_stats.get(&index) {
        return Ok(Some(Box::new(stats.clone())));
    }
    let name = &data.names[index];
    // Statistics apply only to columns mapped directly from an
    // equivalent file type. A coincidental output name is insufficient
    // when a supplied schema renamed or converted the input.
    if data.reader_bind.filename_idx == Some(index)
        || data
            .reader_bind
            .hive_partitioning_indexes
            .iter()
            .any(|(_, i)| *i == index)
        || data.options.schema.get(index).is_some_and(|field| {
            field
                .identifier
                .as_bytes()
                .is_none_or(|source| !name.eq_ignore_ascii_case(source))
        })
    {
        return Ok(None);
    }
    let mut merged: Option<roastedduck_storage::statistics::BaseStatistics> = None;
    let initial = data
        .initial_reader
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let readers = if !data.union_readers.is_empty() {
        data.union_readers.as_slice()
    } else if data.files.expand_result() == FileExpandResult::SingleFile {
        initial.as_slice()
    } else {
        return Ok(None);
    };
    for reader in readers {
        if reader.num_rows() == 0 {
            continue;
        }
        let stats = if data.file_row_number_idx == Some(index) {
            reader.row_number_statistics()
        } else {
            let Some(local) = reader
                .columns
                .iter()
                .find(|field| field.name.eq_ignore_ascii_case(name))
            else {
                return Ok(None);
            };
            if !local.logical_type.equals_including_collation(&data.types[index]) {
                return Ok(None);
            }
            reader.read_statistics(&local.name, &data.casts)?
        };
        let Some(stats) = stats else { return Ok(None) };
        if let Some(result) = &mut merged {
            result.merge(&stats);
        } else {
            merged = Some(stats);
        }
    }
    Ok(merged.map(|stats| Box::new(stats) as Box<dyn Any + Send>))
}

/// A row group of the file of a single-file scan (`ParquetPartitionRowGroup`).
#[derive(Debug)]
struct ParquetPartitionRowGroup {
    reader: Arc<ParquetReader>,
    row_group: usize,
    /// A partition accessor addresses physical columns by position.
    compatible: Arc<Vec<bool>>,
    /// The `file_row_number` column of the scan, if requested.
    file_row_number_idx: Option<usize>,
    casts: Arc<CastFunctionSet>,
}

impl roastedduck_function::PartitionRowGroup for ParquetPartitionRowGroup {
    fn column_statistics(&self, column: u64) -> Option<Box<dyn Any + Send>> {
        let column = usize::try_from(column).ok()?;
        if self.file_row_number_idx == Some(column) {
            return self
                .reader
                .row_number_statistics_of(self.row_group)
                .map(|stats| Box::new(stats) as Box<dyn Any + Send>);
        }
        if !self.compatible.get(column).copied().unwrap_or(false) {
            return None;
        }
        let schema = self.reader.root_schema.children.get(column)?;
        let group = self.reader.context.metadata.row_groups.get(self.row_group)?;
        crate::statistics::row_group_statistics(
            schema,
            group,
            self.reader.options.can_have_nan,
            self.reader.options.utf8_validation != crate::schema::Utf8Validation::Strict,
            &self.casts,
        )
        .ok()
        .flatten()
        .map(|stats| Box::new(stats) as Box<dyn Any + Send>)
    }

    fn min_max_is_exact(&self, column: u64) -> bool {
        let Ok(column) = usize::try_from(column) else {
            return false;
        };
        if self.file_row_number_idx == Some(column) {
            return true;
        }
        if !self.compatible.get(column).copied().unwrap_or(false) {
            return false;
        }
        // Like DuckDB, the column chunk at the column's (top-level) index.
        self.reader
            .context
            .metadata
            .row_groups
            .get(self.row_group)
            .and_then(|group| group.columns.get(column))
            .and_then(|chunk| chunk.meta_data.as_ref())
            .and_then(|meta| meta.statistics.as_ref())
            .is_some_and(|stats| {
                stats.is_min_value_exact == Some(true) && stats.is_max_value_exact == Some(true)
            })
    }
}

/// `ParquetGetPartitionStats`: the row groups of a single file whose metadata was read
/// while binding.
fn read_parquet_partition_stats(
    bind_data: Option<&dyn FunctionData>,
) -> Vec<roastedduck_function::PartitionStatistics> {
    let Some(data) = bind_data.and_then(|data| data.as_any().downcast_ref::<ParquetBindData>()) else {
        return Vec::new();
    };
    if data.files.expand_result() != FileExpandResult::SingleFile
        || data
            .initial_reader
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
    {
        // `TryLoadCaches`: the row counts of every file from the metadata cache.
        let Some(cache) = &data.options.metadata_cache else {
            return Vec::new();
        };
        let mut result = Vec::new();
        for path in &data.files.files {
            let Some(entry) = crate::reader::CachedMetadata::lookup(cache, path) else {
                return Vec::new();
            };
            result.extend(entry.metadata.row_groups.iter().map(|group| {
                roastedduck_function::PartitionStatistics {
                    count: group.num_rows.max(0) as u64,
                    exact: true,
                    row_group: None,
                }
            }));
        }
        return result;
    }
    let Some(reader) = data
        .initial_reader
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
    else {
        return Vec::new();
    };
    let compatible=Arc::new(data.names.iter().enumerate().map(|(i,name)| {
        data.reader_bind.filename_idx != Some(i)
            && !data.reader_bind.hive_partitioning_indexes.iter().any(|(_,idx)|*idx==i)
            && !data.supplied_stats.contains_key(&i)
            && reader.columns.get(i).is_some_and(|c|c.name.eq_ignore_ascii_case(name) && c.logical_type.equals_including_collation(&data.types[i]))
    }).collect::<Vec<_>>());
    let row_groups = reader.context.metadata.row_groups.len();
    (0..row_groups)
        .map(|row_group| roastedduck_function::PartitionStatistics {
            count: reader.context.metadata.row_groups[row_group].num_rows.max(0) as u64,
            exact: true,
            row_group: Some(Arc::new(ParquetPartitionRowGroup {
                reader: Arc::clone(&reader),
                compatible: Arc::clone(&compatible),
                row_group,
                file_row_number_idx: data.file_row_number_idx,
                casts: Arc::clone(&data.casts),
            })),
        })
        .collect()
}

/// `MultiFileGetVirtualColumns`: `filename` (unless the `filename` option names a real
/// column), `file_index` and Parquet's file-relative row and row group numbers.
fn read_parquet_virtual_columns(
    bind_data: Option<&dyn FunctionData>,
) -> Vec<(u64, roastedduck_common::ByteString, LogicalType)> {
    let filename_option = bind_data
        .and_then(|data| data.as_any().downcast_ref::<ParquetBindData>())
        .is_some_and(|data| data.reader_bind.filename_idx.is_some());
    let mut result = roastedduck_csv::multi_file::multi_file_virtual_columns(filename_option);
    result.push((
        COLUMN_IDENTIFIER_FILE_ROW_NUMBER,
        "file_row_number".into(),
        LogicalType::BIGINT,
    ));
    result.push((
        COLUMN_IDENTIFIER_FILE_ROW_GROUP_NUMBER,
        "file_row_group_number".into(),
        LogicalType::UBIGINT,
    ));
    result
}

/// The bind data of `read_parquet` (`MultiFileBindData` with `ParquetReadBindData`).
#[derive(Debug)]
pub struct ParquetBindData {
    byte_lengths: Vec<usize>,
    pub files: FileList,
    hints: Vec<FileHints>,
    supplied_stats: Arc<HashMap<usize, roastedduck_storage::statistics::BaseStatistics>>,
    /// The file list `EXPLAIN ANALYZE` shows: the patterns given, until filters prune
    /// the expanded files (`GetDisplayFileList`).
    display_paths: Option<Vec<roastedduck_common::ByteString>>,
    pub names: Vec<roastedduck_common::ByteString>,
    pub types: Vec<LogicalType>,
    pub file_options: MultiFileOptions,
    reader_bind: MultiFileBindData,
    pub options: ParquetOptions,
    /// The index of the `file_row_number` column when the option is set.
    file_row_number_idx: Option<usize>,
    /// The reader of the first file, opened while binding (`initial_reader`).
    initial_reader: Mutex<Option<Arc<ParquetReader>>>,
    /// With `union_by_name`, the readers of all files, opened while binding
    /// (`union_readers`).
    union_readers: Vec<Arc<ParquetReader>>,
    casts: Arc<CastFunctionSet>,
    client: Arc<FunctionClient>,
    /// The columns of the table a `COPY ... FROM` loads (`table_columns`).
    pub(crate) table_columns: Vec<roastedduck_common::ByteString>,
    /// The filters pushed into the scan, keyed by position in the scanned column ids.
    filters: Option<Arc<TableFilterSet>>,
    /// The number of rows of the first file (`initial_file_cardinality`).
    pub initial_file_cardinality: u64,
}

impl FunctionData for ParquetBindData {
    fn has_pushed_projection(&self) -> bool {
        !self.byte_lengths.is_empty()
    }


    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl ParquetBindData {
    /// A copy that scans only the files at positions `keep` (`PruneReaders`).
    fn with_files(&self, keep: &[usize]) -> Self {
        let files: Vec<roastedduck_common::ByteString> = keep
            .iter()
            .filter_map(|&index| self.files.files.get(index).cloned())
            .collect();
        let mut result = self.with_filters_opt(self.filters.clone());
        result.union_readers = keep
            .iter()
            .filter_map(|&i| self.union_readers.get(i).cloned())
            .collect();
        result.hints = keep.iter().filter_map(|&i| self.hints.get(i).cloned()).collect();
        let initial = result
            .initial_reader
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        // Repeated paths can have different open options. Match by
        // input position, not just by file name.
        if keep.first() != Some(&0) {
            *initial = result.union_readers.first().cloned();
        }
        result.files = FileList { files };
        result.display_paths = None;
        result
    }

    /// A copy that applies `filters` (`MultiFileFunction` with pushed-down table filters).
    fn with_filters(&self, filters: TableFilterSet) -> Self {
        self.with_filters_opt(Some(Arc::new(filters)))
    }

    /// A copy with the pushed-down table filters `filters`.
    fn with_filters_opt(&self, filters: Option<Arc<TableFilterSet>>) -> Self {
        Self {
            files: self.files.clone(),
            hints: self.hints.clone(),
            byte_lengths: self.byte_lengths.clone(),
            supplied_stats: Arc::clone(&self.supplied_stats),
            display_paths: self.display_paths.clone(),
            names: self.names.clone(),
            types: self.types.clone(),
            file_options: self.file_options.clone(),
            reader_bind: self.reader_bind.clone(),
            options: self.options.clone(),
            file_row_number_idx: self.file_row_number_idx,
            initial_reader: Mutex::new(
                self.initial_reader
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
            ),
            union_readers: self.union_readers.clone(),
            table_columns: self.table_columns.clone(),
            casts: Arc::clone(&self.casts),
            client: Arc::clone(&self.client),
            filters,
            initial_file_cardinality: self.initial_file_cardinality,
        }
    }

    /// The type of scanned column `id`, virtual columns included.
    fn column_type(&self, id: u64) -> LogicalType {
        match id {
            COLUMN_IDENTIFIER_FILENAME => LogicalType::VARCHAR,
            COLUMN_IDENTIFIER_FILE_INDEX | COLUMN_IDENTIFIER_FILE_ROW_GROUP_NUMBER => LogicalType::UBIGINT,
            COLUMN_IDENTIFIER_FILE_ROW_NUMBER => LogicalType::BIGINT,
            _ => usize::try_from(id)
                .ok()
                .and_then(|index| self.types.get(index).cloned())
                .unwrap_or(LogicalType::BOOLEAN),
        }
    }

    /// The reader of file `index`, reusing the one opened while binding.
    fn open_reader(&self, index: usize) -> Result<Arc<ParquetReader>> {
        let path = &self.files.files[index];
        if index == 0
            && let Some(reader) = self
                .initial_reader
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            && reader.file_name() == path.as_bytes()
        {
            return Ok(Arc::clone(reader));
        }
        if let Some(reader) = self.union_readers.get(index) {
            return Ok(Arc::clone(reader));
        }
        Ok(Arc::new(
            self.hints
                .get(index)
                .cloned()
                .unwrap_or_default()
                .open(path, self.options.clone())?,
        ))
    }
}

/// `ParquetMultiFileInfo::ParseOption` and `MultiFileReader::ParseOption`.
fn parse_options(
    input: &TableFunctionBindInput<'_>,
    file_options: &mut MultiFileOptions,
    options: &mut ParquetOptions,
    context: &ClientContext,
) -> Result<()> {
    let parse_type = |text: &str| roastedduck_csv::read_csv::transform_string_to_logical_type(context, text);
    for (key, value) in input.named_parameters {
        if file_options.parse_option(key, value, &parse_type)? {
            continue;
        }
        let lower = key.to_ascii_lowercase();
        if lower == "bound_schema" {
            options.bound_schema = bound_schema::parse(value, context)?;
            continue;
        }
        if lower == "column_statistics" {
            options.column_statistics = given_statistics::parse(value)?;
            continue;
        }
        if value.is_null() {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Cannot use NULL as argument to {key}"
            )));
        }
        match lower.as_bytes() {
            b"binary_as_string" => options.binary_as_string = value.as_bool().unwrap_or(false),
            b"file_row_number" => options.file_row_number = value.as_bool().unwrap_or(false),
            b"can_have_nan" => options.can_have_nan = value.as_bool().unwrap_or(false),
            b"explicit_cardinality" => {
                options.explicit_cardinality = value.as_u64().unwrap_or(0);
            }
            b"schema" => {
                options.schema = parse_schema_parameter(value, context)?;
            }
            b"encryption_config" => {
                let cache = context.function_client.object_cache();
                options.encryption = Some(crate::crypto::parse_encryption_config(value, cache.as_deref())?);
            }
            b"prefetch_strategy" => {
                options.prefetch_strategy = crate::schema::PrefetchStrategy::parse(&value.to_varchar()?)?;
            }
            b"utf8_validation" => {
                options.utf8_validation = crate::schema::Utf8Validation::parse(&value.to_varchar()?)?;
            }
            b"int96_as" => options.int96_as = crate::schema::Int96As::parse(&value.to_varchar()?)?,
            // `compression` and `debug_use_openssl` are accepted and ignored.
            _ => {}
        }
    }
    Ok(())
}

/// `VerifyParquetSchemaParameter` and `ParquetColumnDefinition::FromSchemaValue`: the
/// columns of the `schema` parameter, a MAP from field id (or name) to
/// `{name, type, default_value}`.
fn parse_schema_parameter(value: &Value, context: &ClientContext) -> Result<Vec<ParquetColumnDefinition>> {
    parse_schema_map(value, context, None)
}

fn parse_schema_map(
    value: &Value,
    context: &ClientContext,
    root_key: Option<&LogicalType>,
) -> Result<Vec<ParquetColumnDefinition>> {
    use roastedduck_function::cast::ValueCast as _;
    let map_type = value.logical_type();
    if map_type.id() != LogicalTypeId::Map {
        if root_key.is_some() {
            return Err(Error::binder(format!(
                "'schema' 'children' expects a value of type MAP, not {map_type}"
            )));
        }
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "'schema' expects a value of type MAP, not {}",
            crate::copy::type_id_name(map_type)
        )));
    }
    let (key_type, value_type) = map_type
        .map_key_value()
        .ok_or_else(|| Error::internal("MAP type without key/value"))?;
    if value_type.id() != LogicalTypeId::Struct {
        if root_key.is_some() {
            return Err(Error::binder(format!(
                "'schema' 'children' expects a STRUCT as the value type of the map, not {value_type}"
            )));
        }
        return Err(Error::invalid_input(
            "'schema' expects a STRUCT as the value type of the map",
        ));
    }
    let children = value_type.struct_children().unwrap_or_default();
    if !(3..=4).contains(&children.len()) {
        return Err(Error::invalid_input(format!(
            "'schema' expects the STRUCT to have 3 or 4 fields, 'name', 'type', 'default_value' and optionally 'children', not {}",
            children.len()
        )));
    }
    if children
        .get(3)
        .is_some_and(|(name, _)| !name.eq_ignore_ascii_case("children"))
    {
        return Err(Error::invalid_input(
            "'schema' expects the fourth field of the struct to be called 'children'",
        ));
    }
    if let Some(root) = root_key
        && key_type != root
    {
        return Err(Error::binder(format!(
            "'schema' 'children' key type must match the root schema key type {root}, not {key_type}"
        )));
    }
    if !children[0].0.eq_ignore_ascii_case("name") {
        return Err(Error::invalid_input(
            "'schema' expects the first field of the struct to be called 'name'",
        ));
    }
    if children[0].1.id() != LogicalTypeId::Varchar {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "'schema' expects the 'name' field to be of type VARCHAR, not {}",
            crate::copy::type_id_name(&children[0].1)
        )));
    }
    if !children[1].0.eq_ignore_ascii_case("type") {
        return Err(Error::invalid_input(
            "'schema' expects the second field of the struct to be called 'type'",
        ));
    }
    if children[1].1.id() != LogicalTypeId::Varchar {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "'schema' expects the 'type' field to be of type VARCHAR, not {}",
            crate::copy::type_id_name(&children[1].1)
        )));
    }
    if !children[2].0.eq_ignore_ascii_case("default_value") {
        return Err(Error::invalid_input(
            "'schema' expects the third field of the struct to be called 'default_value'",
        ));
    }
    if !matches!(key_type.id(), LogicalTypeId::Integer | LogicalTypeId::Varchar) {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "'schema' expects the value type of the map to be either INTEGER or VARCHAR, not {}",
            crate::copy::type_id_name(key_type)
        )));
    }
    let entries = value.children().unwrap_or_default();
    if entries.is_empty() && root_key.is_none() {
        return Err(Error::binder("Parquet schema cannot be empty"));
    }
    let mut columns = Vec::with_capacity(entries.len());
    for entry in entries {
        let parts = entry.children().unwrap_or_default();
        let (Some(identifier), Some(definition)) = (parts.first(), parts.get(1)) else {
            return Err(Error::internal("malformed MAP entry in the Parquet schema"));
        };
        if definition.is_null() {
            return Err(Error::binder("'schema' definition cannot be NULL"));
        }
        let fields = definition.children().unwrap_or_default();
        let text = |index: usize| {
            fields
                .get(index)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_default()
        };
        let name = fields
            .first()
            .map(Value::to_varchar_bytes)
            .transpose()?
            .unwrap_or_default();
        let logical_type = roastedduck_csv::read_csv::transform_string_to_logical_type(context, &text(1))?;
        let default = fields.get(2).cloned().unwrap_or_default();
        let default_value = default
            .try_cast_as(&context.casts, &logical_type, false)
            .map_err(|_| {
                Error::binder(roastedduck_common::byte_format!(
                    "Unable to cast 'schema' default_value \"{}\" to {logical_type}",
                    default.to_varchar().unwrap_or_else(|_| "NULL".to_owned())
                ))
            })?;
        let mut children = Vec::new();
        if let Some(nested) = fields.get(3).filter(|v| !v.is_null()) {
            children = parse_schema_map(nested, context, Some(key_type))?;
            if !remappable(&logical_type) {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "'schema' column \"{name}\" of type {logical_type} cannot define nested children"
                )));
            }
            let expected = mapping_fields(&logical_type);
            if expected.len() != children.len() {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "'schema' column \"{name}\" of type {logical_type} expects {} child definitions, not {}",
                    expected.len(),
                    children.len()
                )));
            }
            for ((field, ty), child) in expected.iter().zip(&children) {
                let field = if logical_type.id() == LogicalTypeId::List {
                    b"element".as_slice()
                } else {
                    field.as_bytes()
                };
                if field != child.name.as_bytes() {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "'schema' column \"{name}\" expects a child with name \"{field}\" (got \"{}\")",
                        child.name
                    )));
                }
                if ty != &child.logical_type {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "'schema' column \"{name}\" expects a child with name \"{field}\" to have type \"{ty}\" (got \"{}\")",
                        child.logical_type
                    )));
                }
            }
        }
        columns.push(ParquetColumnDefinition {
            children,
            identifier: identifier.clone(),
            name,
            logical_type,
            default_value,
        });
    }
    Ok(columns)
}

/// `MultiFileFunction::MultiFileBind` with `ParquetMultiFileInfo`.
fn read_parquet_bind(
    function_name: &str,
    input: &TableFunctionBindInput<'_>,
) -> Result<TableFunctionBindOutput> {
    let context = client_context(input)?;
    let first = input
        .inputs
        .first()
        .ok_or_else(|| Error::internal("read_parquet without a file argument"))?;
    let single = function_name == "read_single_parquet_file";
    let mut file_options = MultiFileOptions::default();
    let mut options = ParquetOptions {
        binary_as_string: setting_bool_checked(context, "binary_as_string")?,
        geoparquet_conversion: setting_bool_checked(context, "enable_geoparquet_conversion")?,
        // `ParquetReader::MetadataCacheEnabled`.
        metadata_cache: if setting_bool_checked(context, "parquet_metadata_cache")? {
            context.function_client.object_cache()
        } else {
            None
        },
        ..ParquetOptions::default()
    };
    set_file_cache_options(context, &mut options)?;
    parse_options(input, &mut file_options, &mut options, context)?;
    bound_schema::validate(&options, &file_options)?;
    let input::Inputs { paths, files, hints } =
        input::expand(function_name, first, single, file_options.allow_empty)?;
    if single || (!options.schema.is_empty() && file_options.hive_types_schema.is_empty()) {
        file_options.auto_detect_hive_partitioning = false;
    }
    let mut data = bind_inputs(
        &context.casts,
        &context.function_client,
        files,
        hints,
        file_options,
        &options,
    )?;
    // Read every footer or use no merged statistics. A missing file is
    // reported by the scan, not by optional metadata collection.
    let limit = input
        .named_parameters
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("maximum_files_for_stats"))
        .and_then(|(_, v)| v.as_u64())
        .unwrap_or_default();
    if limit > 0
        && !single
        && data.union_readers.is_empty()
        && data.files.files.len() as u64 <= limit
        && let Ok(readers) = (0..data.files.files.len())
            .map(|i| data.open_reader(i))
            .collect::<Result<Vec<_>>>()
    {
        data.union_readers = readers;
    }
    data.display_paths = Some(paths);
    Ok(TableFunctionBindOutput {
        return_types: data.types.clone(),
        names: data.names.clone(),
        bind_data: Some(Arc::new(data)),
    })
}

/// `MultiFileBindInternal` / `BindReader` for a list of Parquet files.
pub fn bind_files(
    casts: &Arc<CastFunctionSet>,
    files: FileList,
    file_options: MultiFileOptions,
    options: &ParquetOptions,
) -> Result<ParquetBindData> {
    // Standalone readers have their own function client. Database scans below use
    // the real connection client, including its registered functions and settings.
    let client = Arc::new(FunctionClient::default());
    bind_files_with_client(casts, &client, files, file_options, options)
}

pub(crate) fn bind_files_with_client(
    casts: &Arc<CastFunctionSet>,
    client: &Arc<FunctionClient>,
    files: FileList,
    file_options: MultiFileOptions,
    options: &ParquetOptions,
) -> Result<ParquetBindData> {
    let hints = vec![FileHints::default(); files.files.len()];
    bind_inputs(casts, client, files, hints, file_options, options)
}

fn bind_inputs(
    casts: &Arc<CastFunctionSet>,
    client: &Arc<FunctionClient>,
    files: FileList,
    hints: Vec<FileHints>,
    mut file_options: MultiFileOptions,
    options: &ParquetOptions,
) -> Result<ParquetBindData> {
    if files.files.is_empty() && file_options.allow_empty {
        file_options.hive_partitioning = false;
        file_options.auto_detect_hive_partitioning = false;
    }
    file_options.auto_detect_hive_partitioning(&files, casts)?;
    let mut names = Vec::new();
    let mut types = Vec::new();
    let mut initial_reader = None;
    let mut union_readers = Vec::new();
    let mut initial_file_cardinality = 0;
    // The file_row_number column is added by the bind, not by the file schemas.
    let mut file_options_reader = options.clone();
    file_options_reader.file_row_number = false;
    if files.files.is_empty() && file_options.allow_empty && options.schema.is_empty() {
        names.push("empty".into());
        types.push(LogicalType::BOOLEAN);
    } else if !options.schema.is_empty() {
        // `BindSchema`: the columns come from the parameter, not from the files.
        if file_options.union_by_name {
            return Err(Error::binder(
                "'schema' cannot be combined with union_by_name=true",
            ));
        }
        for column in &options.schema {
            names.push(column.name.clone());
            types.push(column.logical_type.clone());
        }
    } else if file_options.union_by_name {
        let mut union_names_map = HashMap::new();
        for (index, path) in files.files.iter().enumerate() {
            let reader = Arc::new(hints[index].open(path, file_options_reader.clone())?);
            let file_names: Vec<roastedduck_common::ByteString> =
                reader.columns.iter().map(|column| column.name.clone()).collect();
            let file_types: Vec<LogicalType> = reader
                .columns
                .iter()
                .map(|column| column.logical_type.clone())
                .collect();
            combine_union_types(
                &file_names,
                &file_types,
                &mut types,
                &mut names,
                &mut union_names_map,
            );
            if index == 0 {
                initial_file_cardinality = reader.num_rows();
                initial_reader = Some(Arc::clone(&reader));
            }
            union_readers.push(reader);
        }
    } else {
        let first = files
            .first_file()
            .ok_or_else(|| Error::internal("read_parquet without files"))?;
        let reader = hints[0].open(first, file_options_reader.clone())?;
        for column in &reader.columns {
            names.push(column.name.clone());
            types.push(column.logical_type.clone());
        }
        initial_file_cardinality = reader.num_rows();
        initial_reader = Some(Arc::new(reader));
    }
    let mut file_row_number_idx = None;
    if options.file_row_number && options.bound_schema.is_empty() {
        if names
            .iter()
            .any(|name| name.eq_ignore_ascii_case("file_row_number"))
        {
            return Err(Error::binder(
                "Using file_row_number option on file with column named file_row_number is not supported",
            ));
        }
        file_row_number_idx = Some(names.len());
        names.push("file_row_number".to_owned().into());
        types.push(LogicalType::BIGINT);
    }
    let reader_bind = if options.bound_schema.is_empty() {
        bind_options(&file_options, &files, &mut types, &mut names)?
    } else {
        let (bind, number) = bound_schema::bind(options, &file_options, &files, &mut names, &mut types)?;
        file_row_number_idx = number;
        bind
    };
    for (key, index) in &reader_bind.hive_partitioning_indexes {
        if let Some(field) = options.schema.get(*index)
            && !field.logical_type.equals_including_collation(&types[*index])
        {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "'schema' declares column \"{key}\" as {}, but its hive partition type is {} - set the partition type with hive_types",
                field.logical_type,
                types[*index]
            )));
        }
    }
    let supplied_stats = Arc::new(given_statistics::bind(
        &names,
        &types,
        &options.column_statistics,
        casts,
    )?);
    Ok(ParquetBindData {
        byte_lengths: Vec::new(),
        supplied_stats,
        files,
        hints,
        display_paths: None,
        names,
        types,
        file_options,
        reader_bind,
        options: file_options_reader,
        file_row_number_idx,
        initial_reader: Mutex::new(initial_reader),
        union_readers,
        table_columns: Vec::new(),
        casts: Arc::clone(casts),
        client: Arc::clone(client),
        filters: None,
        initial_file_cardinality,
    })
}

/// Where an output column of a file's scan comes from (the result of
/// `MultiFileColumnMapper::CreateMapping`).
#[derive(Debug)]
enum ColumnSource {
    /// Constant within a row group, including every page of that group.
    RowGroupNumber,
    /// Output `index` of the reader scan, cast to the global type if needed.
    Reader {
        index: usize,
        cast: Option<Box<ColumnCast>>,
        target: LogicalType,
    },
    /// The same value for every row (filename, hive partitions, missing columns).
    Constant(Value),
}

/// The cast of a file column to the type the scan produces (an expression of the
/// `MultiFileColumnMapper`); casts that do not exist fail when they would run.
#[derive(Debug)]
struct ColumnCast {
    cast: Result<roastedduck_function::cast::BoundCastInfo>,
    remap: Option<ColumnRemap>,
    /// The column's name and type in the file.
    local_name: roastedduck_common::ByteString,
    local_type: LogicalType,
}

/// C++'s non-trivial nested mapping uses `remap_struct`, not a whole-STRUCT cast.
#[derive(Debug)]
struct ColumnRemap {
    function: ScalarFunction,
    bind_data: Option<Arc<dyn FunctionData>>,
    constants: [Value; 3],
}

fn remappable(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        LogicalTypeId::Struct | LogicalTypeId::List | LogicalTypeId::Map
    )
}

fn mapping_fields(ty: &LogicalType) -> Vec<(roastedduck_common::ByteString, LogicalType)> {
    match ty.id() {
        LogicalTypeId::Struct => ty.struct_children().unwrap_or_default().to_vec(),
        LogicalTypeId::List => ty
            .child_type()
            .map(|child| vec![("list".into(), child.clone())])
            .unwrap_or_default(),
        LogicalTypeId::Map => ty
            .map_key_value()
            .map(|(key, value)| vec![("key".into(), key.clone()), ("value".into(), value.clone())])
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// `MapColumnStruct/List/Map`: constants describe only requested fields. Missing
/// members and unrequested siblings become typed NULL defaults. A nested mapping
/// is an unnamed `(local_name, child_mapping)` row for `remap_struct`.
fn nested_mapping(
    local: &LogicalType,
    local_columns: &[ColumnDefinition],
    target: &LogicalType,
    definitions: &[ParquetColumnDefinition],
    requested: &[ChildProjection],
) -> Result<(Value, Value)> {
    if local.id() != target.id() {
        return Err(Error::binder(format!(
            "Failed to map file-column of type '{local}' to result-column of type '{target}'"
        )));
    }
    // Parquet stores a map as a repeated key/value struct, while the
    // schema option describes the two fields directly.
    let local_columns = match (local.id(), local_columns) {
        (LogicalTypeId::Map, [entries]) => entries.children.as_slice(),
        _ => local_columns,
    };
    let local_fields = mapping_fields(local);
    let mut mapping = Vec::new();
    let mut defaults = Vec::new();
    for (index, (name, ty)) in mapping_fields(target).into_iter().enumerate() {
        let selected = requested.iter().find(|child| child.index == index);
        if !requested.is_empty() && selected.is_none() {
            defaults.push((name, Value::null(ty)));
            continue;
        }
        let definition = definitions.get(index);
        let source_index = if local.id() != LogicalTypeId::Struct {
            Some(index)
        } else if let Some(column) = definition {
            column_index(local_columns, &column.identifier)
        } else {
            local_fields
                .iter()
                .position(|(field, _)| field.eq_ignore_ascii_case(&name))
        };
        let Some((source_index, (local_name, local_type))) =
            source_index.and_then(|i| local_fields.get(i).map(|field| (i, field)))
        else {
            let value = definition.map_or_else(|| Value::null(ty), |column| column.default_value.clone());
            defaults.push((name, value));
            continue;
        };
        if local_type.id() == LogicalTypeId::SqlNull {
            // An explicit NULL stands for the entire target value. Recursing
            // into a struct would manufacture a valid parent with NULL fields.
            defaults.push((name, Value::null(ty)));
        } else if remappable(&ty) {
            // Without child definitions a list or map member must be
            // castable as a whole. A struct at the root can instead be
            // reconstructed from defaults and its own validity.
            if definition.is_none()
                && matches!(local.id(), LogicalTypeId::Map | LogicalTypeId::List)
                && let (Some(source), Some(target)) = (local_type.struct_children(), ty.struct_children())
                && !target
                    .iter()
                    .any(|(field, _)| source.iter().any(|(other, _)| other.eq_ignore_ascii_case(field)))
            {
                return Err(Error::binder(format!(
                    "STRUCT to STRUCT cast must have at least one matching member, inputs are ({local_type}) and ({ty})"
                )));
            }
            let (child_mapping, child_defaults) = nested_mapping(
                local_type,
                local_columns
                    .get(source_index)
                    .map_or(&[], |column| column.children.as_slice()),
                &ty,
                definition.map_or(&[], |column| column.children.as_slice()),
                selected.map_or(&[], |child| child.children.as_slice()),
            )?;
            // A struct with no surviving fields still supplies the
            // parent validity. Keep its empty mapping in the tuple.
            if !child_mapping.is_null() || local_type.id() == LogicalTypeId::Struct {
                let child_mapping = if child_mapping.is_null() {
                    Value::struct_value(Vec::new())
                } else {
                    child_mapping
                };
                mapping.push((
                    name.clone(),
                    Value::struct_value(vec![
                        ("".into(), Value::try_varchar(local_name)?),
                        ("".into(), child_mapping),
                    ]),
                ));
            }
            if !child_defaults.is_null() {
                defaults.push((name, child_defaults));
            }
        } else {
            mapping.push((name, Value::try_varchar(local_name)?));
        }
    }
    Ok((
        if mapping.is_empty() {
            Value::default()
        } else {
            Value::struct_value(mapping)
        },
        if defaults.is_empty() {
            Value::default()
        } else {
            Value::struct_value(defaults)
        },
    ))
}

impl ColumnRemap {
    fn bind(
        data: &ParquetBindData,
        source: &ColumnDefinition,
        target: &LogicalType,
        definitions: &[ParquetColumnDefinition],
        requested: &[ChildProjection],
    ) -> Result<Self> {
        let local = &source.logical_type;
        let (mapping, defaults) = nested_mapping(local, &source.children, target, definitions, requested)?;
        let constants = [Value::null(target.clone()), mapping, defaults];
        let argument_types = [
            local.clone(),
            target.clone(),
            constants[1].logical_type().clone(),
            constants[2].logical_type().clone(),
        ];
        let values = [
            None,
            Some(constants[0].clone()),
            Some(constants[1].clone()),
            Some(constants[2].clone()),
        ];
        let mut function = roastedduck_functions::scalar::structs::remap_struct::remap_struct_functions()
            .functions
            .into_iter()
            .next()
            .ok_or_else(|| Error::internal("missing builtin remap_struct"))?;
        let bind = function
            .bind
            .clone()
            .ok_or_else(|| Error::internal("remap_struct without bind"))?;
        let bind_data = bind(
            &mut function,
            &BindInput {
                argument_types: &argument_types,
                constants: &values,
                constant_errors: &[],
                aliases: &[],
                names: &[],
                client: &data.client,
                binder: None,
                arguments: None,
                aggregates: None,
                lambda: None,
            },
        )?;
        Ok(Self {
            function,
            bind_data,
            constants,
        })
    }

    fn execute(&self, input: Vector, count: usize) -> Result<Vector> {
        let mut columns = vec![input];
        for value in &self.constants {
            columns.push(Vector::constant(value)?);
        }
        let arguments = DataChunk::new(columns, count);
        let mut state = FunctionState {
            bind_data: self.bind_data.clone(),
            ..FunctionState::default()
        };
        let mut result = Vector::flat(self.function.return_type.clone(), count);
        (self.function.kernel)(&arguments, &mut state, &mut result)?;
        Ok(result)
    }
}

impl ColumnCast {
    /// Casts a chunk of the column (`MultiFileReader::FinalizeChunk`), explaining a
    /// failure like `GetExtendedMultiFileError`.
    fn execute(
        &self,
        data: &ParquetBindData,
        file_name: &[u8],
        position: usize,
        vector: &Vector,
        target: &LogicalType,
        count: usize,
    ) -> Result<Vector> {
        // File text is already UTF-8. A VARCHAR-to-BLOB SQL cast would
        // instead parse backslash escapes and reject non-ASCII text.
        if self.local_type.id() == LogicalTypeId::Varchar && target.id() == LogicalTypeId::Blob {
            return vector.reinterpret(target.clone());
        }
        // Binding a cast can itself fail (for example, disjoint STRUCT members).
        // C++ preserves that error; only failures while converting values receive
        // the extended multi-file Conversion error.
        let cast = self.cast.as_ref().map_err(Clone::clone)?;
        let result: Result<Vector> = (|| {
            let cast_target = self
                .remap
                .as_ref()
                .map_or(target, |remap| &remap.function.arguments[0]);
            let mut result = Vector::flat(cast_target.clone(), count);
            cast.execute(vector, &mut result, count, &mut CastParameters::new())?;
            match &self.remap {
                Some(remap) => remap.execute(result, count),
                None => Ok(result),
            }
        })();
        result.map_err(|error| {
            if error.kind() == roastedduck_common::ErrorKind::Internal {
                return error;
            }
            let (local_name, local_type) = (&self.local_name, &self.local_type);
            let extended = if data.table_columns.is_empty() {
                roastedduck_common::byte_format!(
                    "In file \"{file_name}\" the column \"{local_name}\" has type {local_type}, but we are trying to read it as type {target}.\nThis can happen when reading multiple Parquet files. The schema information is taken from the first Parquet file by default. Possible solutions:\n* Enable the union_by_name=True option to combine the schema of all Parquet files (https://duckdb.org/docs/current/data/multiple_files/combining_schemas)\n* Use a COPY statement to automatically derive types from an existing table."
                )
            } else {
                let target_column = data
                    .table_columns
                    .get(position)
                    .map(|name| roastedduck_common::byte_format!("\"{name}\" "))
                    .unwrap_or_default();
                roastedduck_common::byte_format!(
                    "In file \"{file_name}\" the column \"{local_name}\" has type {local_type}, but we are trying to load it into column {target_column}with type {target}.\nThis means the Parquet schema does not match the schema of the table.\nPossible solutions:\n* Insert by name instead of by position using \"INSERT INTO tbl BY NAME SELECT * FROM read_parquet(...)\"\n* Manually specify which columns to insert using \"INSERT INTO tbl SELECT ... FROM read_parquet(...)\""
                )
            };
            Error::conversion(roastedduck_common::byte_format!(
                "Error while reading file \"{file_name}\": failed to cast column \"{local_name}\" from type {local_type} to {target}: : {}\n\n{extended}",
                error.raw_message_bytes()
            ))
        })
    }
}

/// The scan of one file.
#[derive(Debug)]
struct FileScan {
    state: ReaderScanState,
    mapping: OutputMapping,
    /// Whether no column is read from the file (only its row count matters).
    rows_only: Option<RowsOnly>,
}

/// Emitting the row count of a file without reading any column.
#[derive(Debug)]
struct RowsOnly {
    remaining: u64,
}

/// The state of a `read_parquet` scan.
#[derive(Debug, Default)]
struct ScanState {
    file_index: usize,
    current: Option<FileScan>,
    scan_output: Vec<Vector>,
}

/// `MultiFileColumnMapper::ThrowColumnNotFoundError`.
fn column_not_found(data: &ParquetBindData, reader: &ParquetReader, name: &[u8]) -> Error {
    let candidates: Vec<&roastedduck_common::ByteString> =
        reader.columns.iter().map(|column| &column.name).collect();
    Error::invalid_input(roastedduck_common::byte_format!(
        "Failed to read file \"{}\": schema mismatch in glob: column \"{name}\" was read from the original file \"{}\", but could not be found in file \"{}\".\nCandidate names: {}\nIf you are trying to read files with different schemas, try setting union_by_name=True",
        reader.file_name(),
        data.files.first_file().unwrap_or_default(),
        reader.file_name(),
        roastedduck_common::ByteString::join(&candidates, b", ")
    ))
}

/// A file ready to be scanned: its reader, how its columns map onto the output and the
/// row groups left after pruning.
#[derive(Debug)]
struct PreparedFile {
    reader: Arc<ParquetReader>,
    scan_columns: Vec<ScanColumn>,
    mapping: OutputMapping,
    /// The filters the reader applies, by scan column.
    reader_filters: Vec<(usize, TableFilter)>,
    /// Global scan positions of reader filters in local scan order.
    filter_ids: Vec<usize>,
    /// File columns whose filters depend on a live Top-N boundary.
    dynamic_filters: Vec<(usize, TableFilter)>,
    row_groups: Vec<usize>,
    /// The row count to emit when no column is read from the file.
    rows_only: Option<u64>,
    /// Whether a filter on a constant column (such as a hive partition) skips the whole
    /// file, which is then not read at all.
    skipped: bool,
}

impl PreparedFile {
    fn excluded_by_boundary(&self, group: usize, casts: &CastFunctionSet) -> Result<bool> {
        use roastedduck_storage::statistics::FilterPropagateResult;
        for (index, filter) in &self.dynamic_filters {
            let Some(schema) = self.reader.root_schema.children.get(*index) else {
                continue;
            };
            let result = crate::filter::check_column_stats(
                &self.reader,
                schema,
                &self.reader.metadata().row_groups[group],
                filter,
                self.reader.options.can_have_nan,
                casts,
            )?;
            if matches!(
                result,
                FilterPropagateResult::FilterAlwaysFalse | FilterPropagateResult::FilterFalseOrNull
            ) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Map global struct-field indexes to a file's schema before creating its readers.
/// The cast still reconstructs the requested type, including unread NULL fields.
fn mapped_children(
    local_type: &LogicalType,
    target_type: &LogicalType,
    children: &[ChildProjection],
) -> Vec<ChildProjection> {
    if local_type == target_type {
        return children.to_vec();
    }
    let (Some(local_fields), Some(target_fields)) =
        (local_type.struct_children(), target_type.struct_children())
    else {
        // A non-struct conversion needs its original input layout.
        return Vec::new();
    };
    children
        .iter()
        .filter_map(|child| {
            let (name, target_child) = target_fields.get(child.index)?;
            let (index, (_, local_child)) = local_fields
                .iter()
                .enumerate()
                .find(|(_, (local_name, _))| local_name.eq_ignore_ascii_case(name))?;
            Some(ChildProjection {
                index,
                children: mapped_children(local_child, target_child, &child.children),
            })
        })
        .collect()
}

/// File column `local`, with requested fields mapped through schema evolution.
fn scan_column(
    local: usize,
    local_type: &LogicalType,
    target_type: &LogicalType,
    children: Option<&Vec<ChildProjection>>,
) -> ScanColumn {
    let mut column = ScanColumn::column(local);
    if let Some(children) = children {
        column.children = mapped_children(local_type, target_type, children);
    }
    column
}

/// The struct fields a column index reads, for the Parquet reader
/// (`CreateReaderRecursive`'s indexes); empty when it reads the whole column or a
/// VARIANT field.
pub(crate) fn child_projections(column: &ColumnIndex) -> Vec<ChildProjection> {
    if column
        .child_indexes
        .iter()
        .any(|child| !child.has_primary_index())
    {
        return Vec::new();
    }
    column
        .child_indexes
        .iter()
        .map(|child| ChildProjection {
            index: usize::try_from(child.index).unwrap_or(usize::MAX),
            children: child_projections(child),
        })
        .collect()
}

/// What a scan of `data` needs to skip pages with the page index.
fn page_index_scan(data: &ParquetBindData) -> crate::reader::PageIndexScan {
    crate::reader::PageIndexScan {
        casts: Arc::clone(&data.casts),
        can_have_nan: data.options.can_have_nan,
    }
}

/// Opens file `file_index` and maps its columns onto the requested global columns
/// (`CreateReader` + `CreateMapping` + `PrepareReader` + `InitializeScan`).
fn open_file(data: &ParquetBindData, file_index: usize, column_ids: &[u64]) -> Result<FileScan> {
    let file = prepare_file(data, file_index, column_ids, &[])?;
    let mut state = file
        .reader
        .initialize_scan(file.row_groups, &file.scan_columns, file.reader_filters)?;
    state.order.identities = file.filter_ids;
    if data.options.use_page_index {
        state.use_page_index(page_index_scan(data));
    }
    Ok(FileScan {
        state,
        mapping: file.mapping,
        rows_only: file.rows_only.map(|remaining| RowsOnly { remaining }),
    })
}

/// Opens file `file_index`, maps its columns onto the requested global columns and
/// prunes its row groups (`CreateReader` + `CreateMapping` + `PrepareReader`).
/// `children` has the struct fields to read of each requested column (empty: all of them,
/// like a missing entry).
fn column_index(columns: &[ColumnDefinition], identifier: &Value) -> Option<usize> {
    if identifier.logical_type().id() == LogicalTypeId::Integer {
        columns
            .iter()
            .position(|local| local.identifier.as_ref() == Some(identifier))
    } else {
        let name = identifier.as_bytes()?;
        columns
            .iter()
            .position(|local| local.name.eq_ignore_ascii_case(name))
    }
}

fn prepare_file(
    data: &ParquetBindData,
    file_index: usize,
    column_ids: &[u64],
    columns: &[ColumnIndex],
) -> Result<PreparedFile> {
    let ReadProjection { roots, children, fields } = ReadProjection::new(column_ids, columns)?;
    let column_ids = roots.as_slice();
    let reader = data.open_reader(file_index)?;
    let path = data.files.files[file_index].clone();
    let hive_partitions = if data.reader_bind.hive_partitioning_indexes.is_empty() {
        std::collections::BTreeMap::default()
    } else {
        hive_parse(&path)
    };
    let mut scan_columns: Vec<ScanColumn> = Vec::new();
    let mut sources = Vec::with_capacity(column_ids.len());
    let mut row_number_column = None;
    for (position, &global_id) in column_ids.iter().enumerate() {
        let is_row_number = match global_id {
            COLUMN_IDENTIFIER_FILENAME => {
                sources.push(ColumnSource::Constant(Value::try_varchar(&path)?));
                continue;
            }
            COLUMN_IDENTIFIER_FILE_INDEX => {
                sources.push(ColumnSource::Constant(Value::ubigint(file_index as u64)));
                continue;
            }
            COLUMN_IDENTIFIER_FILE_ROW_GROUP_NUMBER => {
                sources.push(ColumnSource::RowGroupNumber);
                continue;
            }
            COLUMN_IDENTIFIER_FILE_ROW_NUMBER => true,
            _ => usize::try_from(global_id).is_ok_and(|global| data.file_row_number_idx == Some(global)),
        };
        if is_row_number {
            let index = if let Some(index) = row_number_column {
                index
            } else {
                scan_columns.push(ScanColumn::file_row_number());
                row_number_column = Some(scan_columns.len() - 1);
                scan_columns.len() - 1
            };
            sources.push(ColumnSource::Reader {
                index,
                cast: None,
                target: LogicalType::BIGINT,
            });
            continue;
        }
        let Some(global) = usize::try_from(global_id)
            .ok()
            .filter(|&global| global < data.names.len())
        else {
            sources.push(ColumnSource::Constant(Value::null(LogicalType::BOOLEAN)));
            continue;
        };
        if data.reader_bind.filename_idx == Some(global) {
            sources.push(ColumnSource::Constant(Value::try_varchar(&path)?));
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
        let global_type = &data.types[global];
        if data.byte_lengths.contains(&global) {
            let mut column = ScanColumn::column(global);
            column.byte_length = true;
            scan_columns.push(column);
            sources.push(ColumnSource::Reader {
                index: scan_columns.len() - 1,
                cast: None,
                target: LogicalType::BIGINT,
            });
            continue;
        }
        if let Some(column) = data.options.schema.get(global) {
            // `MultiFileColumnMapper` with the `schema` parameter: by field id or name.
            let local = column_index(&reader.columns, &column.identifier);
            let Some(local) = local else {
                sources.push(ColumnSource::Constant(column.default_value.clone()));
                continue;
            };
            let local_type = reader.columns[local].logical_type.clone();
            if local_type.id() == LogicalTypeId::SqlNull {
                sources.push(ColumnSource::Constant(Value::null(global_type.clone())));
                continue;
            }
            let remap = if !column.children.is_empty() && remappable(&local_type) {
                Some(ColumnRemap::bind(
                    data,
                    &reader.columns[local],
                    global_type,
                    &column.children,
                    children.get(position).map_or(&[], Vec::as_slice),
                )?)
            } else {
                None
            };
            // Without child definitions an explicit schema uses one whole-column cast.
            let cast = (remap.is_some() || &local_type != global_type).then(|| {
                let target = remap.as_ref().map_or(global_type, |r| &r.function.arguments[0]);
                Box::new(ColumnCast {
                    cast: data.casts.get_cast_function(&local_type, target),
                    remap,
                    local_name: reader.columns[local].name.clone(),
                    local_type: local_type.clone(),
                })
            });
            scan_columns.push(ScanColumn::column(local));
            sources.push(ColumnSource::Reader {
                index: scan_columns.len() - 1,
                cast,
                target: global_type.clone(),
            });
            continue;
        }
        let name = &data.names[global];
        let Some(local) = reader
            .columns
            .iter()
            .position(|column| column.name.eq_ignore_ascii_case(name))
        else {
            if data.file_options.union_by_name {
                sources.push(ColumnSource::Constant(Value::null(global_type.clone())));
                continue;
            }
            return Err(column_not_found(data, &reader, name));
        };
        let local_type = reader.columns[local].logical_type.clone();
        if local_type.id() == LogicalTypeId::SqlNull {
            sources.push(ColumnSource::Constant(Value::null(global_type.clone())));
            continue;
        }
        let cast = if &local_type == global_type {
            None
        } else {
            let remap = if remappable(&local_type) && remappable(global_type) {
                Some(ColumnRemap::bind(
                    data,
                    &reader.columns[local],
                    global_type,
                    &[],
                    children.get(position).map_or(&[], Vec::as_slice),
                )?)
            } else {
                None
            };
            let cast_target = remap
                .as_ref()
                .map_or(global_type, |remap| &remap.function.arguments[0]);
            Some(Box::new(ColumnCast {
                cast: data.casts.get_cast_function(&local_type, cast_target),
                remap,
                local_name: reader.columns[local].name.clone(),
                local_type: local_type.clone(),
            }))
        };
        scan_columns.push(scan_column(
            local,
            &local_type,
            global_type,
            children.get(position),
        ));
        sources.push(ColumnSource::Reader {
            index: scan_columns.len() - 1,
            cast,
            target: global_type.clone(),
        });
    }
    // Filters on constant columns decide for the whole file; filters on columns read
    // as stored prune row groups by their statistics.
    // Filters on columns read as stored are evaluated by the reader, the others (on cast
    // columns) on the chunks it returns.
    let mut skip_file = false;
    let mut group_filters = Vec::new();
    let mut reader_filters = TableFilterSet::default();
    let mut global_positions = HashMap::new();
    let mut mapping = OutputMapping { sources, fields, filters: Vec::new() };
    mapping.project_typed_variants(&reader, &mut scan_columns, &data.casts)?;
    if let Some(filters) = &data.filters {
        for (&position, filter) in &filters.filters {
            match mapping.direct_source(position) {
                Some(ColumnSource::RowGroupNumber) => group_filters.push(filter),
                Some(ColumnSource::Constant(value)) => {
                    if !crate::filter::constant_passes(filter, value)? {
                        skip_file = true;
                    }
                }
                Some(ColumnSource::Reader {
                    index, cast: None, ..
                }) => {
                    global_positions.entry(*index).or_insert(position);
                    reader_filters.push_filter(*index, filter.clone());
                }
                _ => mapping.filters.push((position, filter.clone())),
            }
        }
    }
    // Pruning also needs a filter order. A group excluded here will never
    // get a decoder, so its initialization belongs to this metadata pass.
    let reader_filters: Vec<_> = reader_filters.filters.into_iter().collect();
    let mut order = crate::reader::adaptive::Order::new(&reader_filters);
    order.identities = reader_filters.iter().map(|(i, _)| global_positions[i]).collect();
    let prune_filters: Vec<_> = order
        .filter
        .permutation
        .iter()
        .filter_map(|&i| {
            let (position, filter) = &reader_filters[i];
            Some((scan_columns.get(*position)?.file_index?, filter))
        })
        .collect();
    let mut row_groups = Vec::new();
    if !skip_file {
        'groups: for group in 0..reader.num_row_groups() {
            for filter in &group_filters {
                // Optional IN filters only participate in statistics pruning.
                // The value is exact, even for a partial final row group.
                use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult};
                let value = Value::ubigint(group as u64);
                if matches!(
                    filter.check_statistics(&BaseStatistics::from_constant(&value)),
                    FilterPropagateResult::FilterAlwaysFalse | FilterPropagateResult::FilterFalseOrNull
                ) || !crate::filter::constant_passes(filter, &value)? {
                    continue 'groups;
                }
            }
            if !crate::filter::prune_row_group(
                &reader,
                group,
                &prune_filters,
                data.options.can_have_nan,
                &data.casts,
            )? {
                row_groups.push(group);
            } else {
                order.start(reader.file_name())?;
            }
        }
    }
    // A row-group-only projection still needs the boundaries of each group.
    let rows_only = (scan_columns.is_empty() && !mapping.sources.iter().any(|source| matches!(source,ColumnSource::RowGroupNumber)))
        .then(|| if skip_file { 0 } else { reader.num_rows() });
    Ok(PreparedFile {
        reader,
        scan_columns,
        mapping,
        filter_ids: order.identities,
        dynamic_filters: prune_filters
            .into_iter()
            .filter(|(_, filter)| filter.has_dynamic_filter())
            .map(|(index, filter)| (index, filter.clone()))
            .collect(),
        reader_filters,
        row_groups,
        rows_only,
        skipped: skip_file,
    })
}

/// The output chunk of `count` scanned rows of file `file_index` (`scan_output`, one
/// vector per scan column): one column per source, cast where needed, with the chunk
/// filters applied. `None` when no row passes them.
fn assemble_chunk(
    data: &ParquetBindData,
    file_index: usize,
    row_group: Option<usize>,
    mapping: &OutputMapping,
    scan_output: &[Vector],
    count: usize,
) -> Result<Option<DataChunk>> {
    // One output column per scanned column id (`projected_output`).
    let sources = &mapping.sources;
    let mut output = Vec::with_capacity(sources.len());
    for (position, source) in sources.iter().enumerate() {
        output.push(match source {
            ColumnSource::Reader { index, cast, target } => {
                let vector = scan_output[*index].clone();
                match cast {
                    None => vector,
                    Some(cast) => cast.execute(
                        data,
                        &data.files.files[file_index],
                        position,
                        &vector,
                        target,
                        count,
                    )?,
                }
            }
            ColumnSource::RowGroupNumber => Vector::constant(&Value::ubigint(
                row_group.ok_or_else(|| Error::internal("Missing current Parquet row group"))? as u64,
            ))?,
            ColumnSource::Constant(value) => Vector::constant(value)?,
        });
    }
    let mut output = mapping.project(data, output, count)?;
    let mut count = count;
    match apply_filters(&mapping.filters, &mut output, count)? {
        Some(0) => return Ok(None),
        Some(passed) => count = passed,
        None => {}
    }
    Ok(Some(DataChunk::new(output, count)))
}

/// The shared state of a parallel `read_parquet` scan: a cursor handing out the files'
/// row groups (DuckDB's `MultiFileGlobalState` with `TryInitializeNextBatch`).
#[derive(Debug)]
struct ParallelGlobal {
    read_ahead: Option<read_ahead::ReadAhead>,
    logger: Option<roastedduck_function::logging::OperatorLogger>,
    cursor: Mutex<Cursor>,
    max_threads: usize,
}

/// The position of a parallel scan.
#[derive(Debug, Default)]
struct Cursor {
    /// Logical paths requested by the optimizer, before file-specific mapping.
    columns: Vec<ColumnIndex>,
    file_index: usize,
    file: Option<Arc<PreparedFile>>,
    /// The position in the current file's row groups of the next morsel.
    next_group: usize,
    /// The batch index of the next morsel.
    batch_index: u64,
    /// Whether a thread failed, so the others stop.
    failed: bool,
    /// The current file's row groups handed out so far, pruned ones included
    /// (`TryInitializeScan` hands out every row group; the reader skips pruned ones).
    claimed_groups: usize,
    /// `total_row_groups_to_scan`: the row groups of all files handed out so far.
    total_row_groups: u64,
    /// Logs the row groups read and skipped, for the scan's operator (`op`), if the
    /// query logs them.
    logger: Option<roastedduck_function::logging::OperatorLogger>,
}

/// A unit of a parallel scan: a file (with its index) and one of its row groups, or
/// (`None`) all the rows of a file no column is read from; with its batch index.
type Morsel = (Arc<PreparedFile>, usize, Option<usize>, u64);

impl Cursor {
    /// Logs the row groups of `file` handed out up to `end` that were not logged yet, as
    /// `ParquetReader::Scan` does when it starts each: the ones before `read` are skipped
    /// by their statistics; `read` itself is logged by its reader once its page index has
    /// been consulted; with `all_read` (no column is read) all of them are read.
    fn log_row_groups(
        &self,
        file: &PreparedFile,
        end: usize,
        read: Option<usize>,
        all_read: bool,
    ) -> Result<()> {
        let Some(logger) = &self.logger else {
            return Ok(());
        };
        if file.skipped {
            return Ok(());
        }
        for group in self.claimed_groups..end {
            if !all_read && read == Some(group) {
                continue;
            }
            let event = if all_read { "ReadRowGroup" } else { "SkipRowGroup" };
            logger.log_bytes(
                "ParquetReader",
                event,
                &[
                    ("file", file.reader.file_name().into()),
                    ("row_group_id", group.to_string().into()),
                ],
            )?;
        }
        Ok(())
    }

    /// The next morsel, opening files as needed; `None` once all are handed out.
    fn next(&mut self, data: &ParquetBindData, column_ids: &[u64]) -> Result<Option<Morsel>> {
        loop {
            if let Some(file) = &self.file {
                let group = match file.rows_only {
                    Some(rows) => (self.next_group == 0 && rows > 0).then_some(None),
                    None => file.row_groups.get(self.next_group).map(|&group| Some(group)),
                };
                if let Some(group) = group {
                    self.next_group += 1;
                    // The pruned row groups before this one were handed out too.
                    let claimed = match (group, file.rows_only) {
                        (Some(group), _) => group + 1,
                        (None, _) => file.reader.num_row_groups(),
                    };
                    let excluded = match group {
                        Some(index) => file.excluded_by_boundary(index, &data.casts)?,
                        None => false,
                    };
                    self.log_row_groups(file, claimed, group.filter(|_| !excluded), group.is_none())?;
                    self.total_row_groups += claimed.saturating_sub(self.claimed_groups) as u64;
                    self.claimed_groups = self.claimed_groups.max(claimed);
                    if excluded {
                        continue;
                    }
                    let batch = self.batch_index;
                    self.batch_index += 1;
                    return Ok(Some((Arc::clone(file), self.file_index, group, batch)));
                }
                let groups = file.reader.num_row_groups();
                self.log_row_groups(file, groups, None, false)?;
                self.total_row_groups += groups.saturating_sub(self.claimed_groups) as u64;
                self.claimed_groups = 0;
                self.file = None;
                self.file_index += 1;
                self.next_group = 0;
            }
            if self.file_index >= data.files.files.len() {
                return Ok(None);
            }
            self.file = Some(Arc::new(prepare_file(
                data,
                self.file_index,
                column_ids,
                &self.columns,
            )?));
        }
    }
}

/// The state of one thread of a parallel `read_parquet` scan.
#[derive(Debug, Default)]
struct ParallelLocal {
    file: Option<Arc<PreparedFile>>,
    file_index: usize,
    /// The reader of the current row group; `None` for a rows-only morsel.
    state: Option<ReaderScanState>,
    /// The rows left of a rows-only morsel.
    rows_remaining: u64,
    scan_output: Vec<Vector>,
    batch_index: u64,
    /// Whether a morsel is being read.
    active: bool,
    /// `row_groups_scanned`: the row groups this thread read.
    row_groups_scanned: u64,
}

impl ParallelGlobal {
    fn next_morsel(&self, data: &ParquetBindData, column_ids: &[u64]) -> Result<Option<Morsel>> {
        let mut cursor = self.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        if cursor.failed {
            return Ok(None);
        }
        cursor
            .next(data, column_ids)
            .inspect_err(|_| cursor.failed = true)
    }
}

impl ParallelLocal {
    /// Reuse a completed decoder once, when scheduling the next group. Other
    /// jobs in the initial window need independent readers and histories.
    fn take_reader(
        &mut self,
        data: &ParquetBindData,
        (file, _, group, _): &Morsel,
        logger: Option<roastedduck_function::logging::OperatorLogger>,
    ) -> Result<Option<ReaderScanState>> {
        let Some(group) = *group else {
            self.state = None;
            return Ok(None);
        };
        let previous = self.state.take();
        if self
            .file
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, file))
            && let Some(mut state) = previous
        {
            state.restart(vec![group]);
            return Ok(Some(state));
        }
        let mut state =
            file.reader
                .initialize_scan(vec![group], &file.scan_columns, file.reader_filters.clone())?;
        if data.options.use_page_index {
            state.use_page_index(page_index_scan(data));
        }
        state.set_logger(logger);
        state.order.identities.clone_from(&file.filter_ids);
        if let Some(previous) = previous {
            state.inherit_prefetch(previous);
        }
        Ok(Some(state))
    }
}

/// The bind data of a `read_parquet` scan.
fn parquet_bind_data(bind_data: Option<&dyn FunctionData>) -> Result<&ParquetBindData> {
    bind_data
        .and_then(|data| data.as_any().downcast_ref::<ParquetBindData>())
        .ok_or_else(|| Error::internal("read_parquet scan without bind data"))
}

/// `MultiFileFunction::InitGlobal` + `MaxThreads`: one thread per row group of a single
/// file, any number for several files.
fn read_parquet_init_global(
    bind_data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    column_indexes: &[ColumnIndex],
    op: Option<&roastedduck_function::logging::OperatorLogger>,
) -> Result<ParallelScanGlobal> {
    let data = parquet_bind_data(bind_data)?;
    let mut cursor = Cursor {
        columns: column_indexes.to_vec(),
        logger: op.cloned(),
        ..Cursor::default()
    };
    let max_threads = match data.files.files.len() {
        0 => 1,
        1 => {
            let file = prepare_file(data, 0, column_ids, &cursor.columns)?;
            let threads = file.row_groups.len().max(1);
            cursor.file = Some(Arc::new(file));
            threads
        }
        _ => usize::MAX,
    };
    Ok(Arc::new(ParallelGlobal {
        read_ahead: read_ahead::ReadAhead::new(data, max_threads),
        logger: op.cloned(),
        cursor: Mutex::new(cursor),
        max_threads,
    }))
}

/// The global state of a parallel `read_parquet` scan.
fn parallel_global(global: &ParallelScanGlobal) -> Result<&ParallelGlobal> {
    global
        .downcast_ref::<ParallelGlobal>()
        .ok_or_else(|| Error::internal("read_parquet parallel scan state"))
}

/// `MultiFileFunction::MultiFileScan` on one thread: the next chunk of this thread's
/// row group, taking the next row group when it is done.
fn read_parquet_parallel_scan(
    bind_data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    global: &ParallelScanGlobal,
    local: &mut ParallelScanLocal,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = parquet_bind_data(bind_data)?;
    let global = parallel_global(global)?;
    let local = local
        .downcast_mut::<ParallelLocal>()
        .ok_or_else(|| Error::internal("read_parquet parallel scan local state"))?;
    loop {
        if local.active
            && let Some(file) = &local.file
        {
            let count = if let Some(state) = &mut local.state {
                state.scan(&mut local.scan_output)?
            } else {
                let count = local.rows_remaining.min(STANDARD_VECTOR_SIZE as u64) as usize;
                local.rows_remaining -= count as u64;
                count
            };
            if count > 0 {
                if let Some(output) = assemble_chunk(
                    data,
                    local.file_index,
                    local.state.as_ref().and_then(ReaderScanState::file_row_group),
                    &file.mapping,
                    &local.scan_output,
                    count,
                )? {
                    *chunk = output;
                    return Ok(true);
                }
                continue;
            }
            local.active = false;
        }
        let next = if let Some(ahead) = &global.read_ahead {
            ahead.acquire(global, local, data, column_ids)?
        } else {
            let next = global.next_morsel(data, column_ids)?;
            if let Some(morsel) = &next {
                local.state = local.take_reader(data, morsel, global.logger.clone())?;
            }
            next
        };
        let Some((file, file_index, group, batch_index)) = next else {
            return Ok(false);
        };
        if let Some(group) = group {
            // A boundary may have been published while the job was queued.
            // Discard its ranges before preparing another group, without
            // recording a selectivity outcome for a group we never decoded.
            if global.read_ahead.is_some() && file.excluded_by_boundary(group, &data.casts)? {
                local.state = None;
                continue;
            }
            local.row_groups_scanned += 1;
        } else {
            local.rows_remaining = file.rows_only.unwrap_or(0);
        }
        local.batch_index = batch_index;
        local.file_index = file_index;
        local.file = Some(file);
        local.active = true;
    }
}

/// `ParquetGetMetrics`: the row groups the thread read, and the row groups of all files
/// handed out so far.
fn read_parquet_row_group_metrics(global: &ParallelScanGlobal, local: &ParallelScanLocal) -> (u64, u64) {
    let scanned = local
        .downcast_ref::<ParallelLocal>()
        .map_or(0, |local| local.row_groups_scanned);
    let total = parallel_global(global).map_or(0, |global| {
        global
            .cursor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .total_row_groups
    });
    (scanned, total)
}

/// The file filter pushdown of `read_parquet` (`MultiFileComplexFilterPushdown`).
pub(crate) fn read_parquet_file_filter_pushdown() -> roastedduck_function::FileFilterPushdown {
    roastedduck_function::FileFilterPushdown {
        files: Arc::new(|bind_data| {
            let data = bind_data.as_any().downcast_ref::<ParquetBindData>()?;
            (data.file_options.hive_partitioning || data.file_options.filename)
                .then(|| data.files.files.clone())
        }),
        known_value: Arc::new(|bind_data, path, index, ty| {
            let Some(data) = bind_data.as_any().downcast_ref::<ParquetBindData>() else {
                return Ok(None);
            };
            roastedduck_csv::multi_file::known_column_value(&data.reader_bind, &data.casts, path, index, ty)
        }),
        with_files: Arc::new(|bind_data, keep| {
            let data = bind_data
                .as_any()
                .downcast_ref::<ParquetBindData>()
                .ok_or_else(|| Error::internal("read_parquet file pruning without bind data"))?;
            Ok(Arc::new(data.with_files(keep)) as Arc<dyn FunctionData>)
        }),
    }
}

/// `MultiFileDynamicToString`: the number of files opened and the first file names.
fn read_parquet_dynamic_to_string(
    bind_data: Option<&dyn FunctionData>,
    global: &ParallelScanGlobal,
) -> Vec<(roastedduck_common::ByteString, roastedduck_common::ByteString)> {
    let (Ok(data), Ok(global)) = (parquet_bind_data(bind_data), parallel_global(global)) else {
        return Vec::new();
    };
    let files_loaded = {
        let cursor = global.cursor.lock().unwrap_or_else(PoisonError::into_inner);
        cursor.file_index + usize::from(cursor.file.is_some())
    };
    let display = data.display_paths.as_ref().unwrap_or(&data.files.files);
    roastedduck_csv::multi_file::dynamic_to_string(files_loaded, display)
}

/// The values of the scanned columns at `partition_columns` in the thread's current
/// file (the partition data of `MultiFileGetPartitionData`,
/// `MultiFileReader::GetPartitionData`): they are constants of the file.
fn read_parquet_partition_data(
    _: &ParallelScanGlobal,
    local: &ParallelScanLocal,
    partition_columns: &[u64],
) -> Result<Vec<Value>> {
    let file = local
        .downcast_ref::<ParallelLocal>()
        .and_then(|local| local.file.as_ref())
        .ok_or_else(|| Error::internal("read_parquet partition data requested before any output"))?;
    partition_columns
        .iter()
        .map(|&column| match file.mapping.direct_source(column as usize) {
            Some(ColumnSource::Constant(value)) => Ok(value.clone()),
            _ => Err(Error::internal(
                "MultiFileReader::GetPartitionData - did not find constant for the given partition",
            )),
        })
        .collect()
}

/// The `read_parquet` scan by several threads (`MultiFileFunction` with
/// `ParquetScanMaxThreads` / `ParquetScanGetBatchIndex`).
fn read_parquet_parallel() -> ParallelTableScan {
    ParallelTableScan {
        init_global: Arc::new(read_parquet_init_global),
        init_local: Arc::new(|_| Ok(Box::new(ParallelLocal::default()) as ParallelScanLocal)),
        scan: Arc::new(read_parquet_parallel_scan),
        max_threads: Arc::new(|global| parallel_global(global).map_or(1, |global| global.max_threads)),
        batch_index: Arc::new(|_, local| {
            local
                .downcast_ref::<ParallelLocal>()
                .map_or(0, |local| local.batch_index)
        }),
        partition_data: Some(Arc::new(read_parquet_partition_data)),
        dynamic_to_string: Some(Arc::new(read_parquet_dynamic_to_string)),
        row_group_metrics: Some(Arc::new(read_parquet_row_group_metrics)),
    }
}

/// The `read_parquet` scan: the next chunk of the requested columns.
fn read_parquet_scan(
    bind_data: Option<&dyn FunctionData>,
    column_ids: &[u64],
    scan_state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<ParquetBindData>())
        .ok_or_else(|| Error::internal("read_parquet scan without bind data"))?;
    if scan_state.local.is_none() {
        scan_state.local = Some(Box::new(ScanState::default()));
    }
    let state = scan_state
        .local
        .as_mut()
        .and_then(|local| local.downcast_mut::<ScanState>())
        .ok_or_else(|| Error::internal("read_parquet scan state"))?;
    loop {
        let Some(file) = state.current.as_mut() else {
            if state.file_index >= data.files.files.len() {
                *chunk = DataChunk::new(
                    column_ids
                        .iter()
                        .map(|&id| Vector::constant_null(data.column_type(id)))
                        .collect(),
                    0,
                );
                return Ok(false);
            }
            state.current = Some(open_file(data, state.file_index, column_ids)?);
            continue;
        };
        let count = if let Some(rows) = &mut file.rows_only {
            let count = rows.remaining.min(STANDARD_VECTOR_SIZE as u64) as usize;
            rows.remaining -= count as u64;
            count
        } else {
            file.state.scan(&mut state.scan_output)?
        };
        if count == 0 {
            state.current = None;
            state.file_index += 1;
            continue;
        }
        if let Some(output) = assemble_chunk(
            data,
            state.file_index,
            file.state.file_row_group(),
            &file.mapping,
            &state.scan_output,
            count,
        )? {
            *chunk = output;
            return Ok(true);
        }
    }
}

/// Applies the pushed-down filters to a chunk; returns the number of rows left if any
/// row was removed (the vectors are then sliced to them).
fn apply_filters(
    filters: &[(usize, TableFilter)],
    output: &mut [Vector],
    count: usize,
) -> Result<Option<usize>> {
    if filters.is_empty() {
        return Ok(None);
    }
    let mut sel: Vec<u32> = (0..count as u32).collect();
    for &(position, ref filter) in filters {
        let Some(vector) = output.get(position) else {
            continue;
        };
        filter.select(vector, count, &mut sel)?;
        if sel.is_empty() {
            return Ok(Some(0));
        }
    }
    if sel.len() == count {
        return Ok(None);
    }
    let passed = sel.len();
    let selection = roastedduck_types::SelectionVector::new(sel);
    for vector in output.iter_mut() {
        *vector = vector.slice(&selection);
    }
    Ok(Some(passed))
}

/// `MultiFileFunction` with table filters: the bind data that applies them.
fn read_parquet_pushdown_filters(
    bind_data: &dyn FunctionData,
    _: &[u64],
    filters: &dyn Any,
) -> Result<Arc<dyn FunctionData>> {
    let data = bind_data
        .as_any()
        .downcast_ref::<ParquetBindData>()
        .ok_or_else(|| Error::internal("read_parquet filter pushdown without bind data"))?;
    let filters = filters
        .downcast_ref::<TableFilterSet>()
        .ok_or_else(|| Error::internal("read_parquet filter pushdown without a filter set"))?;
    Ok(Arc::new(data.with_filters(filters.clone())))
}

/// The named parameters of `read_parquet`.
fn read_parquet_parameters() -> Vec<(String, LogicalType)> {
    // The multi-file parameters come first (`MultiFileFunction`).
    let mut parameters = multi_file_parameters();
    parameters.extend(
        [
            ("binary_as_string", LogicalType::BOOLEAN),
            ("file_row_number", LogicalType::BOOLEAN),
            ("column_statistics", LogicalType::ANY),
            ("bound_schema", LogicalType::ANY),
            ("debug_use_openssl", LogicalType::BOOLEAN),
            ("compression", LogicalType::VARCHAR),
            ("explicit_cardinality", LogicalType::UBIGINT),
            ("schema", LogicalType::ANY),
            ("encryption_config", LogicalType::ANY),
            ("parquet_version", LogicalType::VARCHAR),
            ("can_have_nan", LogicalType::BOOLEAN),
            ("prefetch_strategy", LogicalType::VARCHAR),
            ("utf8_validation", LogicalType::VARCHAR),
            ("int96_as", LogicalType::VARCHAR),
            ("maximum_files_for_stats", LogicalType::UBIGINT),
        ]
        .into_iter()
        .map(|(name, ty)| (name.to_owned(), ty)),
    );
    parameters
}

/// `ParquetScanSerialize`: the files, columns and options of the scan.
fn serialize_parquet_scan(
    serializer: &mut dyn roastedduck_serde::Serializer,
    bind_data: Option<&dyn FunctionData>,
    _: &TableFunction,
) -> Result<()> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<ParquetBindData>())
        .ok_or_else(|| Error::internal("read_parquet without its bind data"))?;
    serializer.write_property(100, "files", &data.files.files)?;
    serializer.write_property(101, "types", &data.types)?;
    serializer.write_property(102, "names", &data.names)?;
    serializer.write_object_property(103, "parquet_options", |serializer| {
        // The readers' options leave out `file_row_number`, which the bind adds.
        serialize_parquet_options(
            serializer,
            &data.options,
            data.file_row_number_idx.is_some(),
            &data.file_options,
        )
    })?;
    if serializer.should_serialize(roastedduck_serde::StorageVersion::V1_1_0) {
        serializer.write_property(104, "table_columns", &data.table_columns)?;
    }
    Ok(())
}

/// `ParquetOptionsSerialization::Serialize`.
fn serialize_parquet_options(
    serializer: &mut dyn roastedduck_serde::Serializer,
    options: &ParquetOptions,
    file_row_number: bool,
    file_options: &MultiFileOptions,
) -> Result<()> {
    serializer.write_property_with_default(100, "binary_as_string", &options.binary_as_string)?;
    serializer.write_property_with_default(101, "file_row_number", &file_row_number)?;
    serializer.write_object_property(102, "file_options", |serializer| {
        serialize_multi_file_options(serializer, file_options, &options.column_statistics)
    })?;
    serializer.write_optional_with(103, "schema", options.schema.is_empty(), |serializer| {
        serializer.on_list_begin(options.schema.len());
        for column in &options.schema {
            serializer.on_object_begin();
            // `ParquetColumnDefinition::Serialize`; DuckDB leaves the deprecated
            // `field_id` uninitialized.
            serializer.write_property_with_default(100, "field_id", &0_i32)?;
            serializer.write_property_with_default(101, "name", &column.name)?;
            serializer.write_property(103, "type", &column.logical_type)?;
            serializer.write_property(104, "default_value", &column.default_value)?;
            serializer.write_optional(
                105,
                "identifier",
                column.identifier == Value::null(LogicalType::SQLNULL),
                &column.identifier,
            )?;
            serializer.on_object_end();
        }
        serializer.on_list_end();
        Ok(())
    })?;
    // The footer key's name is resolved to the key itself while binding.
    serializer.write_optional_with(
        104,
        "encryption_config",
        options.encryption.is_none(),
        |serializer| crate::crypto::serialize_encryption_config(serializer, options.encryption.as_ref()),
    )?;
    serializer.write_optional(
        106,
        "explicit_cardinality",
        options.explicit_cardinality == 0,
        &options.explicit_cardinality,
    )?;
    serializer.write_optional(107, "can_have_nan", !options.can_have_nan, &options.can_have_nan)?;
    deserialize::write_reader_options(serializer, options)
}

/// `MultiFileOptions::Serialize`.
fn serialize_multi_file_options(
    serializer: &mut dyn roastedduck_serde::Serializer,
    options: &MultiFileOptions,
    column_statistics: &Value,
) -> Result<()> {
    serializer.write_property_with_default(100, "filename", &options.filename)?;
    serializer.write_property_with_default(101, "hive_partitioning", &options.hive_partitioning)?;
    serializer.write_property_with_default(
        102,
        "auto_detect_hive_partitioning",
        &options.auto_detect_hive_partitioning,
    )?;
    serializer.write_property_with_default(103, "union_by_name", &options.union_by_name)?;
    serializer.write_property_with_default(104, "hive_types_autocast", &options.hive_types_autocast)?;
    serializer.write_optional_with(
        105,
        "hive_types_schema",
        options.hive_types_schema.is_empty(),
        |serializer| {
            let hive_types = options.hive_types_in_map_order();
            serializer.on_list_begin(hive_types.len());
            for (name, ty) in hive_types {
                serializer.on_object_begin();
                serializer.write_property(0, "key", name)?;
                serializer.write_property(1, "value", ty)?;
                serializer.on_object_end();
            }
            serializer.on_list_end();
            Ok(())
        },
    )?;
    serializer.write_optional(
        106,
        "filename_column",
        options.filename_column == "filename",
        &options.filename_column,
    )?;
    if serializer.should_serialize(roastedduck_serde::StorageVersion::V2_0_0) {
        serializer.write_property_with_default(107, "allow_empty", &options.allow_empty)?;
        serializer.write_property(112, "column_statistics", column_statistics)?;
    }
    Ok(())
}

/// The decoder reads physical columns by ordinal. A remapped,
/// generated, converted or collated input cannot use that shortcut.
fn project_byte_length(
    bind_data: &dyn FunctionData,
    index: usize,
    name: &[u8],
    ty: &LogicalType,
) -> Option<Arc<dyn FunctionData>> {
    use crate::thrift::{Encoding, Type};
    if !matches!(name, b"strlen" | b"octet_length") || ty != &LogicalType::BIGINT {
        return None;
    }
    let data = bind_data.as_any().downcast_ref::<ParquetBindData>()?;
    if !data.options.schema.is_empty()
        || !data.union_readers.is_empty()
        || data.files.expand_result() != FileExpandResult::SingleFile
        || data.reader_bind.filename_idx == Some(index)
        || data.file_row_number_idx == Some(index)
        || data
            .reader_bind
            .hive_partitioning_indexes
            .iter()
            .any(|(_, i)| *i == index)
    {
        return None;
    }
    let reader = data
        .initial_reader
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    let column = reader.root_schema.children.get(index)?;
    if !matches!(column.parquet_type, Type::BYTE_ARRAY | Type::FIXED_LEN_BYTE_ARRAY)
        || !matches!(
            column.logical_type.id(),
            LogicalTypeId::Varchar | LogicalTypeId::Blob
        )
        || !column.name.eq_ignore_ascii_case(&data.names[index])
        || !column.logical_type.equals_including_collation(&data.types[index])
    {
        return None;
    }
    for group in &reader.context.metadata.row_groups {
        let metadata = group
            .columns
            .get(column.column_index)
            .and_then(|c| c.meta_data.as_ref())?;
        if metadata.encodings.contains(&Encoding::DELTA_LENGTH_BYTE_ARRAY) {
            return None;
        }
    }
    let mut projected = data.with_filters_opt(data.filters.clone());
    projected.byte_lengths.push(index);
    projected.types[index] = LogicalType::BIGINT;
    Some(Arc::new(projected))
}

/// One overload of `read_parquet` / `parquet_scan`.
fn read_parquet_function(name: &'static str, argument: LogicalType) -> TableFunction {
    let single = name == "read_single_parquet_file";
    let mut function = TableFunction::new(name, vec![argument])
        .with_bind(move |input| read_parquet_bind(name, input))
        .with_scan(read_parquet_scan)
        .with_cardinality(|bind_data| {
            let data = bind_data?.as_any().downcast_ref::<ParquetBindData>()?;
            if data.options.explicit_cardinality > 0 {
                return Some(data.options.explicit_cardinality);
            }
            if !data.union_readers.is_empty() {
                return data
                    .union_readers
                    .iter()
                    .try_fold(0u64, |n, reader| n.checked_add(reader.num_rows()));
            }
            if !data.options.schema.is_empty()
                && let Some(bytes) = data
                    .hints
                    .iter()
                    .try_fold(0u64, |sum, hint| sum.checked_add(hint.size?))
            {
                return Some((bytes / 10).max(1));
            }
            match data.files.expand_result() {
                FileExpandResult::MultipleFiles => {
                    Some(data.initial_file_cardinality.max(1000) * data.files.files.len() as u64)
                }
                _ => Some(data.initial_file_cardinality),
            }
        });
    function.named_parameters = read_parquet_parameters();
    if single {
        let multi = multi_file_parameters();
        function.named_parameters.retain(|(name, _)| {
            !matches!(name.as_str(), "file_row_number" | "schema" | "column_statistics" | "bound_schema")
                && !multi.iter().any(|(key, _)| key == name)
        });
    }
    // DuckDB 2.0.1's MultiFileBindData does not support statement
    // caching, and its Parquet scan has no serialization callbacks.
    // Preserve the existing codec for explicitly serialized older plans.
    function.verify_serialization = false;
    function.serialize = Some(Arc::new(serialize_parquet_scan));
    function.deserialize = Some(deserialize::scan);
    function.projection_pushdown = true;
    function.supports_pushdown_extract = Some(|data, column| {
        data.as_any()
            .downcast_ref::<ParquetBindData>()
            .and_then(|data| data.types.get(column as usize))
            .is_some_and(|ty| matches!(ty.id(), LogicalTypeId::Struct | LogicalTypeId::Tuple | LogicalTypeId::Variant))
    });
    function.filter_pushdown = true;
    function.filter_prune = true;
    function.pushdown_filters = Some(Arc::new(read_parquet_pushdown_filters));
    function.empty_column = true;
    function.get_virtual_columns = Some(Arc::new(move |data| {
        let mut columns = read_parquet_virtual_columns(data);
        if single {
            columns.retain(|(id,_,_)| matches!(*id,COLUMN_IDENTIFIER_FILE_ROW_NUMBER|COLUMN_IDENTIFIER_FILE_ROW_GROUP_NUMBER));
        }
        columns
    }));
    function.statistics = Some(Arc::new(read_parquet_statistics));
    function.get_partition_stats = Some(Arc::new(read_parquet_partition_stats));
    // `MultiFileGetPartitionInfo`.
    function.get_partition_info = Some(Arc::new(|bind_data, partition_ids| {
        bind_data
            .and_then(|data| data.as_any().downcast_ref::<ParquetBindData>())
            .map_or(TablePartitionInfo::NotPartitioned, |data| {
                data.reader_bind.partition_info(partition_ids)
            })
    }));
    function.projected_output = true;
    function.parallel_scan = Some(read_parquet_parallel());
    if single {
        function.get_row_id_columns = Some(Arc::new(|_| vec![COLUMN_IDENTIFIER_FILE_ROW_NUMBER]));
        function.serialize = None;
        function.deserialize = None;
        function.get_partition_info = None;
        return function;
    }
    function.projection_expression_pushdown = Some(Arc::new(project_byte_length));
    function.file_filter_pushdown = Some(read_parquet_file_filter_pushdown());
    // `ParquetGetRowIdColumns`.
    function.get_row_id_columns = Some(Arc::new(|_| {
        vec![COLUMN_IDENTIFIER_FILE_INDEX, COLUMN_IDENTIFIER_FILE_ROW_NUMBER]
    }));
    function
}

/// A literal file path or file struct, without globbing or directory partitions.
pub fn single_file_function() -> TableFunctionSet {
    let name = "read_single_parquet_file";
    let mut set = TableFunctionSet::new(name);
    set.add(read_parquet_function(name, LogicalType::ANY));
    set
}

/// `read_parquet` and `parquet_scan` (`ParquetScanFunction::GetFunctionSet`).
pub fn read_parquet_functions() -> Vec<TableFunctionSet> {
    ["read_parquet", "parquet_scan"]
        .into_iter()
        .map(|name| {
            let mut set = TableFunctionSet::new(name);
            set.add(read_parquet_function(name, LogicalType::VARCHAR));
            set.add(read_parquet_function(
                name,
                LogicalType::list(LogicalType::ANY),
            ));
            set.add(read_parquet_function(name,LogicalType::variant()));
            set
        })
        .collect()
}

#[allow(dead_code, reason = "used by the schema mapping of nested columns")]
fn find_column<'a>(columns: &'a [ColumnDefinition], name: &str) -> Option<&'a ColumnDefinition> {
    columns
        .iter()
        .find(|column| column.name.eq_ignore_ascii_case(name))
}
