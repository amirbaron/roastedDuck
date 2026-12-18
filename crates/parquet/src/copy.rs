//! `COPY ... TO/FROM ... (FORMAT parquet)` (the copy function of DuckDB's
//! `parquet_extension.cpp`: `ParquetWriteBind`, `ParquetWriteSink`, ... and
//! `MultiFileBindCopy`).

mod deserialize;

use std::any::Any;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use roastedduck_function::copy::{
    CopyFromBindInput, CopyFunctionBindInput, CopyGlobalState, CopyOption, CopyOptionMode, CopyToSelectInput,
    CopyToType,
};
use roastedduck_function::{CopyFunction, FunctionData};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value};

use crate::scan::{ParquetBindData, bind_files_with_client};
use crate::schema::ParquetOptions;
use crate::thrift::CompressionCodec;
use crate::writer::{FieldId, ParquetVersion, ParquetWriter, WriterOptions};

/// An identifier as DuckDB 2.0.1 formats one into a message: always in double quotes.
pub fn quoted_identifier(name: &[u8]) -> roastedduck_common::ByteString {
    let mut out = roastedduck_common::ByteString::from("\"");
    for &byte in name {
        if byte == b'"' {
            out.push(b'"');
        }
        out.push(byte);
    }
    out.push(b'"');
    out
}

/// The name of the field id entry of a nested `FIELD_IDS` struct (`FieldID::DUCKDB_FIELD_ID`).
const DUCKDB_FIELD_ID: &str = "__duckdb_field_id";

/// The bind data of a Parquet write (`ParquetWriteBindData`).
#[derive(Clone, Debug)]
pub struct ParquetWriteBindData {
    pub names: Vec<roastedduck_common::ByteString>,
    pub types: Vec<LogicalType>,
    pub options: WriterOptions,
    /// `DATA_PAGE_SIZE_LIMIT` as given (0 when not set: the default then depends on
    /// whether the page index is written).
    pub data_page_size_limit: u64,
}

impl FunctionData for ParquetWriteBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The rows buffered for the next row group (`ParquetWriteLocalState`).
#[derive(Debug, Default)]
struct RowBuffer {
    chunks: Vec<DataChunk>,
    rows: usize,
    bytes: usize,
}

/// The state of one written file (`ParquetWriteGlobalState`).
#[derive(Debug)]
pub struct ParquetWriteGlobal {
    inner: Mutex<(ParquetWriter, RowBuffer)>,
    /// The rows threads left behind in parallel writes (`combine_buffer`).
    combine_buffer: Mutex<Option<RowBuffer>>,
    /// Prepares batches without the writer's lock (`prepare_batch`).
    preparer: crate::writer::RowGroupPreparer,
    /// The path of the file.
    file_name: roastedduck_common::ByteString,
    /// The COPY operator's logger, if the query logs it (`op`).
    logger: std::sync::OnceLock<roastedduck_function::logging::OperatorLogger>,
}

impl ParquetWriteGlobal {
    /// `LogFlushingRowGroup`: the row group about to be written and why.
    fn log_flushing_row_group(&self, buffer: &RowBuffer, reason: &str) -> Result<()> {
        let Some(logger) = self.logger.get() else {
            return Ok(());
        };
        logger.log_bytes(
            "ParquetWriter",
            "FlushRowGroup",
            &[
                ("file", self.file_name.clone()),
                ("rows", buffer.rows.to_string().into()),
                ("size", buffer.collection_size_in_bytes().to_string().into()),
                ("reason", reason.into()),
            ],
        )
    }
}

impl RowBuffer {
    /// The size of the rows as DuckDB's buffer (a `ColumnDataCollection`) holds them
    /// (`SizeInBytes`): every column takes a vector of `STANDARD_VECTOR_SIZE` values and
    /// its validity mask per 2048 rows, strings longer than 12 bytes their bytes besides.
    fn collection_size_in_bytes(&self) -> usize {
        const VALIDITY_MASK_SIZE: usize = roastedduck_common::STANDARD_VECTOR_SIZE / 8;
        let Some(first) = self.chunks.first() else {
            return 0;
        };
        let vectors = self.rows.div_ceil(roastedduck_common::STANDARD_VECTOR_SIZE);
        let mut size = 0;
        for (index, column) in first.columns().iter().enumerate() {
            let physical = column.logical_type().physical_type();
            let width = physical.size().max(1);
            size += vectors * (width * roastedduck_common::STANDARD_VECTOR_SIZE + VALIDITY_MASK_SIZE);
            if physical == roastedduck_types::PhysicalType::Varchar {
                for chunk in &self.chunks {
                    let column = chunk.column(index);
                    if column.kind() != roastedduck_types::VectorKind::Flat {
                        continue;
                    }
                    size += (0..chunk.len())
                        .filter(|&row| !column.is_null(row))
                        .map(|row| column.string_bytes(row).len())
                        .filter(|&len| len > 12)
                        .sum::<usize>();
                }
            }
        }
        size
    }
}

fn client_context(binder: Option<&dyn Any>) -> Result<&ClientContext> {
    binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("parquet copy bound without a client context"))
}

/// `ParquetListCopyOptions` (2.0.1).
fn parquet_copy_options() -> Vec<(String, CopyOption)> {
    use CopyOptionMode::{ReadOnly, ReadWrite, WriteOnly};
    let option =
        |name: &str, ty: LogicalType, mode: CopyOptionMode| (name.to_owned(), CopyOption::new(ty, mode));
    vec![
        option("compression", LogicalType::VARCHAR, ReadWrite),
        option("codec", LogicalType::VARCHAR, ReadWrite),
        option("field_ids", LogicalType::ANY, WriteOnly),
        option("kv_metadata", LogicalType::ANY, WriteOnly),
        option("encryption_config", LogicalType::ANY, ReadWrite),
        option("dictionary_size_limit", LogicalType::BIGINT, WriteOnly),
        option(
            "string_dictionary_page_size_limit",
            LogicalType::UBIGINT,
            WriteOnly,
        ),
        option("data_page_size_limit", LogicalType::UBIGINT, WriteOnly),
        option(
            "bloom_filter_false_positive_ratio",
            LogicalType::DOUBLE,
            WriteOnly,
        ),
        option("debug_use_openssl", LogicalType::BOOLEAN, ReadWrite),
        option("write_bloom_filter", LogicalType::BOOLEAN, WriteOnly),
        option("write_page_index", LogicalType::BOOLEAN, WriteOnly),
        option("compression_level", LogicalType::BIGINT, WriteOnly),
        option("parquet_version", LogicalType::VARCHAR, WriteOnly),
        option("binary_as_string", LogicalType::BOOLEAN, ReadOnly),
        option("file_row_number", LogicalType::BOOLEAN, ReadOnly),
        option("can_have_nan", LogicalType::BOOLEAN, ReadOnly),
        option("int96_as", LogicalType::VARCHAR, ReadOnly),
        option("geoparquet_version", LogicalType::VARCHAR, WriteOnly),
        option("shredding", LogicalType::ANY, WriteOnly),
        option("write_timestamp_as_int96", LogicalType::BOOLEAN, WriteOnly),
        option("timestamp_is_adjusted_to_utc", LogicalType::ANY, WriteOnly),
        // Deprecated: the generic COPY options take these.
        option("row_group_size", LogicalType::UBIGINT, WriteOnly),
        option("chunk_size", LogicalType::UBIGINT, WriteOnly),
        option("row_group_size_bytes", LogicalType::ANY, WriteOnly),
        option("row_groups_per_file", LogicalType::UBIGINT, WriteOnly),
        option(
            "dictionary_compression_ratio_threshold",
            LogicalType::ANY,
            WriteOnly,
        ),
    ]
}

/// The value of an option as a `u64` (`Value::GetValue<uint64_t>`).
fn u64_value(context: &ClientContext, value: &Value) -> Result<u64> {
    use roastedduck_function::cast::ValueCast as _;
    let value = value.try_cast_as(&context.casts, &LogicalType::UBIGINT, false)?;
    Ok(value.as_u64().unwrap_or(0))
}

fn i64_value(context: &ClientContext, value: &Value) -> Result<i64> {
    use roastedduck_function::cast::ValueCast as _;
    let value = value.try_cast_as(&context.casts, &LogicalType::BIGINT, false)?;
    Ok(value.as_i64().unwrap_or(0))
}

fn f64_value(context: &ClientContext, value: &Value) -> Result<f64> {
    use roastedduck_function::cast::ValueCast as _;
    let value = value.try_cast_as(&context.casts, &LogicalType::DOUBLE, false)?;
    Ok(value.as_f64().unwrap_or(0.0))
}

/// `LogicalTypeIdToString` of a type.
pub(crate) fn type_id_name(ty: &LogicalType) -> String {
    match ty.id() {
        LogicalTypeId::List => "LIST".to_owned(),
        LogicalTypeId::Map => "MAP".to_owned(),
        LogicalTypeId::Struct => "STRUCT".to_owned(),
        LogicalTypeId::Array => "ARRAY".to_owned(),
        LogicalTypeId::Decimal => "DECIMAL".to_owned(),
        LogicalTypeId::Enum => "ENUM".to_owned(),
        _ => ty.to_string(),
    }
}

/// The children of a nested type as `FIELD_IDS` sees them (`GetChildNameToTypeMap`).
fn child_name_to_type(
    ty: &LogicalType,
) -> Result<CaseInsensitiveMap<LogicalType, roastedduck_common::ByteString>> {
    let mut map = CaseInsensitiveMap::default();
    match ty.id() {
        LogicalTypeId::List => {
            map.insert(
                "element",
                ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL),
            );
        }
        LogicalTypeId::Map => {
            if let Some((key, value)) = ty.map_key_value() {
                map.insert("key", key.clone());
                map.insert("value", value.clone());
            }
        }
        // `GetNamedChildTypes`: a TUPLE's members are named `element1`, ...
        LogicalTypeId::Struct | LogicalTypeId::Tuple => {
            for (name, child) in &ty.named_struct_children() {
                if name == DUCKDB_FIELD_ID {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "Cannot have column named \"{DUCKDB_FIELD_ID}\" with FIELD_IDS"
                    )));
                }
                map.insert(name.clone(), child.clone());
            }
        }
        _ => return Err(Error::internal("Unexpected type in GetChildNameToTypeMap")),
    }
    Ok(map)
}

/// The names and types below a nested type (`GetChildNamesAndTypes`).
fn child_names_and_types(ty: &LogicalType) -> Vec<(roastedduck_common::ByteString, LogicalType)> {
    match ty.id() {
        LogicalTypeId::List => vec![(
            "element".into(),
            ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL),
        )],
        LogicalTypeId::Map => ty
            .map_key_value()
            .map(|(key, value)| vec![("key".into(), key.clone()), ("value".into(), value.clone())])
            .unwrap_or_default(),
        // `GetNamedChildTypes`: a TUPLE's members are named `element1`, ...
        LogicalTypeId::Struct | LogicalTypeId::Tuple => ty.named_struct_children(),
        _ => Vec::new(),
    }
}

/// `FieldID::GenerateFieldIDs`: sequential ids in depth-first order.
fn generate_field_ids(
    ids: &mut CaseInsensitiveMap<FieldId, roastedduck_common::ByteString>,
    next: &mut i32,
    columns: &[(roastedduck_common::ByteString, LogicalType)],
) {
    for (name, ty) in columns {
        let mut field = FieldId {
            field_id: Some(*next),
            children: CaseInsensitiveMap::default(),
        };
        *next += 1;
        if matches!(
            ty.id(),
            LogicalTypeId::List | LogicalTypeId::Map | LogicalTypeId::Struct | LogicalTypeId::Tuple
        ) {
            generate_field_ids(&mut field.children, next, &child_names_and_types(ty));
        }
        ids.insert(name.clone(), field);
    }
}

/// `FieldID::GetFieldIDs`.
fn parse_field_ids(
    context: &ClientContext,
    value: &Value,
    ids: &mut CaseInsensitiveMap<FieldId, roastedduck_common::ByteString>,
    unique: &mut std::collections::HashSet<i32>,
    name_to_type: &CaseInsensitiveMap<LogicalType, roastedduck_common::ByteString>,
) -> Result<()> {
    let ty = value.logical_type();
    if ty.id() != LogicalTypeId::Struct {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "Expected FIELD_IDS to be a STRUCT, e.g., {{col1: 42, col2: {{{DUCKDB_FIELD_ID}: 43, nested_col: 44}}, col3: 44}}"
        )));
    }
    let names: Vec<roastedduck_common::ByteString> = ty
        .struct_children()
        .unwrap_or_default()
        .iter()
        .map(|(name, _)| name.clone())
        .collect();
    let children = value.children().unwrap_or_default();
    for (name, child) in names.iter().zip(children) {
        let column = name.to_ascii_lowercase();
        if column == DUCKDB_FIELD_ID {
            continue;
        }
        let Some(column_type) = name_to_type.get(&column) else {
            let available: Vec<&roastedduck_common::ByteString> =
                name_to_type.iter().map(|(name, _)| name).collect();
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Column name \"{column}\" specified in FIELD_IDS not found. Consider using WRITE_PARTITION_COLUMNS if this column is a partition column. Available column names: [{}]",
                roastedduck_common::ByteString::join(&available, b", ")
            )));
        };
        let mut field_id_value = None;
        let mut nested = None;
        if child.logical_type().id() == LogicalTypeId::Struct {
            let nested_names = child.logical_type().struct_children().unwrap_or_default();
            for ((nested_name, _), nested_value) in
                nested_names.iter().zip(child.children().unwrap_or_default())
            {
                if nested_name == DUCKDB_FIELD_ID {
                    field_id_value = Some(nested_value.clone());
                } else {
                    nested = Some(child.clone());
                }
            }
        } else {
            field_id_value = Some(child.clone());
        }
        let mut field = FieldId::default();
        if let Some(id_value) = field_id_value {
            use roastedduck_function::cast::ValueCast as _;
            let field_id_value_text = id_value.to_varchar()?;
            // `Value::DefaultCastAs`.
            let id_value = id_value
                .try_cast_as(&context.casts, &LogicalType::INTEGER, false)
                .map_err(|error| {
                    Error::invalid_input(roastedduck_common::byte_format!(
                        "Failed to cast value: {}",
                        error.raw_message()
                    ))
                })?;
            let id = match id_value.as_i32() {
                Some(id) if id >= 0 => id,
                _ => {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "Invalid field_id {field_id_value_text} found in FIELD_IDS: field ids must be non-negative integers"
                    )));
                }
            };
            if !unique.insert(id) {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Duplicate field_id {id} found in FIELD_IDS"
                )));
            }
            field.field_id = Some(id);
        }
        if let Some(nested) = nested {
            if !matches!(
                column_type.id(),
                LogicalTypeId::List | LogicalTypeId::Map | LogicalTypeId::Struct | LogicalTypeId::Tuple
            ) {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Column \"{column}\" with type \"{}\" cannot have a nested FIELD_IDS specification",
                    type_id_name(column_type)
                )));
            }
            let child_types = child_name_to_type(column_type)?;
            parse_field_ids(context, &nested, &mut field.children, unique, &child_types)?;
        }
        ids.insert(column, field);
    }
    Ok(())
}

/// `ParquetWriteBind`.
fn parquet_write_bind(
    input: &mut CopyFunctionBindInput<'_>,
    names: &[roastedduck_common::ByteString],
    types: &[LogicalType],
) -> Result<Arc<dyn FunctionData>> {
    let context = client_context(input.binder)?;
    let mut options = WriterOptions {
        geoparquet_conversion: crate::scan::setting_bool(context, "enable_geoparquet_conversion"),
        ..WriterOptions::default()
    };
    let mut compression_level_set = false;
    let mut data_page_size_limit = None;
    for (name, values) in input.options.iter() {
        let option = name.to_ascii_lowercase();
        let [value] = values.as_slice() else {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "{} requires exactly one argument",
                option.to_ascii_uppercase()
            )));
        };
        match option.as_bytes() {
            b"compression" | b"codec" => {
                options.codec = match value.to_varchar()?.to_lowercase().as_str() {
                    "uncompressed" => CompressionCodec::UNCOMPRESSED,
                    "snappy" => CompressionCodec::SNAPPY,
                    "gzip" => CompressionCodec::GZIP,
                    "zstd" => CompressionCodec::ZSTD,
                    "brotli" => CompressionCodec::BROTLI,
                    "lz4" | "lz4_raw" => CompressionCodec::LZ4_RAW,
                    _ => {
                        return Err(Error::binder(roastedduck_common::byte_format!(
                            "Expected {} argument to be any of [uncompressed, brotli, gzip, snappy, lz4, lz4_raw or zstd]",
                            roastedduck_types::identifier::write_quoted_bytes(option.as_ref(), b'"')
                        )));
                    }
                };
            }
            b"field_ids" => {
                if value.logical_type().id() == LogicalTypeId::Varchar
                    && value.to_varchar()?.eq_ignore_ascii_case("auto")
                {
                    let columns: Vec<(roastedduck_common::ByteString, LogicalType)> =
                        names.iter().cloned().zip(types.iter().cloned()).collect();
                    let mut next = 0;
                    generate_field_ids(&mut options.field_ids, &mut next, &columns);
                } else {
                    let mut name_to_type = CaseInsensitiveMap::default();
                    for (column, ty) in names.iter().zip(types) {
                        if column == DUCKDB_FIELD_ID {
                            return Err(Error::binder(roastedduck_common::byte_format!(
                                "Cannot have a column named \"{DUCKDB_FIELD_ID}\" when writing FIELD_IDS"
                            )));
                        }
                        name_to_type.insert(column.clone(), ty.clone());
                    }
                    let mut unique = std::collections::HashSet::new();
                    parse_field_ids(context, value, &mut options.field_ids, &mut unique, &name_to_type)?;
                }
            }
            b"shredding" => {
                if value.logical_type().id() == LogicalTypeId::Varchar
                    && value.to_varchar()?.eq_ignore_ascii_case("auto")
                {
                    return Err(Error::not_implemented(
                        "The 'auto' option is not yet implemented for 'shredding'",
                    ));
                }
                if value.logical_type().id() != LogicalTypeId::Struct {
                    return Err(Error::binder(
                        "SHREDDING value should be a STRUCT of column names to types, i.e: {col1: 'INTEGER[]', col2: 'BOOLEAN'}",
                    ));
                }
                let variant_names: Vec<roastedduck_common::ByteString> = names
                    .iter()
                    .zip(types)
                    .filter(|(_, ty)| ty.id() == LogicalTypeId::Variant)
                    .map(|(name, _)| name.clone())
                    .collect();
                let fields = value
                    .logical_type()
                    .struct_children()
                    .unwrap_or_default()
                    .to_vec();
                let children = value.children().unwrap_or_default().to_vec();
                for ((column, _), child) in fields.iter().zip(children) {
                    let column = column.to_ascii_lowercase();
                    if !variant_names
                        .iter()
                        .any(|name| name.eq_ignore_ascii_case(&column))
                    {
                        if variant_names.is_empty() {
                            return Err(Error::binder(roastedduck_common::byte_format!(
                                "VARIANT by name \"{column}\" specified in SHREDDING not found. There are no VARIANT columns present."
                            )));
                        }
                        return Err(Error::binder(roastedduck_common::byte_format!(
                            "VARIANT by name \"{column}\" specified in SHREDDING not found. Consider using WRITE_PARTITION_COLUMNS if this column is a partition column. Available names of VARIANT columns: [{}]",
                            roastedduck_common::ByteString::join(&variant_names, b", ")
                        )));
                    }
                    if child.logical_type().id() != LogicalTypeId::Varchar {
                        return Err(Error::binder(
                            "SHREDDING value should be of type VARCHAR, a stringified type to use for the column",
                        ));
                    }
                    let ty = roastedduck_csv::read_csv::transform_string_to_logical_type(
                        context,
                        &child.to_varchar()?,
                    )?;
                    crate::variant::write::check_shredding_type(&ty)?;
                    if ty.id() != LogicalTypeId::Variant {
                        crate::variant::write::transform_typed_value(&ty)?;
                    }
                    options.shredding.push((column, ty));
                }
            }
            b"kv_metadata" => {
                let ty = value.logical_type();
                if ty.id() != LogicalTypeId::Struct {
                    return Err(Error::binder("Expected kv_metadata argument to be a STRUCT"));
                }
                let keys = ty.struct_children().unwrap_or_default();
                for ((key, _), child) in keys.iter().zip(value.children().unwrap_or_default()) {
                    if child.is_null() {
                        return Err(Error::binder(roastedduck_common::byte_format!(
                            "kv_metadata value for key {} cannot be NULL",
                            quoted_identifier(key)
                        )));
                    }
                    let bytes = if child.logical_type().id() == LogicalTypeId::Blob {
                        child.as_bytes().map(<[u8]>::to_vec).unwrap_or_default()
                    } else {
                        child.to_varchar()?.into_bytes()
                    };
                    options.kv_metadata.push((key.clone(), bytes));
                }
            }
            b"encryption_config" => {
                let cache = context.function_client.object_cache();
                options.encryption = Some(crate::crypto::parse_encryption_config(value, cache.as_deref())?);
            }
            // Deprecated, the setting is ignored (the generic COPY options take the row group sizes).
            b"dictionary_compression_ratio_threshold"
            | b"debug_use_openssl"
            | b"row_group_size"
            | b"chunk_size"
            | b"row_group_size_bytes"
            | b"row_groups_per_file" => {}
            b"dictionary_size_limit" => {
                let limit = i64_value(context, value)?;
                if limit < 0 {
                    return Err(Error::binder(
                        "dictionary_size_limit must be greater than 0 or 0 to disable",
                    ));
                }
                options.dictionary_size_limit = Some(limit as usize);
            }
            b"string_dictionary_page_size_limit" => {
                let limit = u64_value(context, value)?;
                if limit > crate::writer::MAX_UNCOMPRESSED_DICT_PAGE_SIZE as u64 || limit == 0 {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "string_dictionary_page_size_limit cannot be 0 and must be less than or equal to {}",
                        crate::writer::MAX_UNCOMPRESSED_DICT_PAGE_SIZE
                    )));
                }
                options.string_dictionary_page_size_limit = limit as usize;
            }
            b"write_bloom_filter" => {
                use roastedduck_function::cast::ValueCast as _;
                options.enable_bloom_filters = value
                    .try_cast_as(&context.casts, &LogicalType::BOOLEAN, false)?
                    .as_bool()
                    .unwrap_or(false);
            }
            b"bloom_filter_false_positive_ratio" => {
                let ratio = f64_value(context, value)?;
                if !(ratio > 0.0 && ratio <= 1.0) {
                    return Err(Error::binder(
                        "bloom_filter_false_positive_ratio must be greater than 0 and at most 1",
                    ));
                }
                options.bloom_filter_false_positive_ratio = ratio;
            }
            b"data_page_size_limit" => {
                let limit = u64_value(context, value)?;
                if limit > crate::writer::MAX_UNCOMPRESSED_PAGE_SIZE as u64 || limit == 0 {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "data_page_size_limit cannot be 0 and must be less than or equal to {}",
                        crate::writer::MAX_UNCOMPRESSED_PAGE_SIZE
                    )));
                }
                data_page_size_limit = Some(limit as usize);
            }
            b"write_page_index" => {
                use roastedduck_function::cast::ValueCast as _;
                options.write_page_index = value
                    .default_cast_as(&LogicalType::BOOLEAN)?
                    .as_bool()
                    .unwrap_or(false);
            }
            b"write_timestamp_as_int96" => {
                use roastedduck_function::cast::ValueCast as _;
                options.write_timestamp_as_int96 = value
                    .default_cast_as(&LogicalType::BOOLEAN)?
                    .as_bool()
                    .unwrap_or(false);
            }
            b"timestamp_is_adjusted_to_utc" => {
                use crate::writer::TimestampIsAdjustedToUtc as Utc;
                // `EnumUtil::FromString<TimeStampIsAdjustedToUTC>` over the upper-cased text.
                options.timestamp_is_adjusted_to_utc = match value.to_varchar()?.to_uppercase().as_str() {
                    "AUTO" => Utc::Auto,
                    "TRUE" => Utc::AlwaysTrue,
                    "FALSE" => Utc::AlwaysFalse,
                    other => {
                        return Err(Error::not_implemented(format!(
                            "Enum value: '{other}' not implemented"
                        )));
                    }
                };
            }
            b"compression_level" => {
                let level = i64_value(context, value)?;
                if !(-131_072..=22).contains(&level) {
                    return Err(Error::binder("Compression level must be between -131072 and 22"));
                }
                options.compression_level = level;
                compression_level_set = true;
            }
            b"parquet_version" => {
                options.version = match value.to_varchar()?.to_uppercase().as_str() {
                    "V1" => ParquetVersion::V1,
                    "V2" => ParquetVersion::V2,
                    _ => return Err(Error::binder("Expected parquet_version 'V1' or 'V2'")),
                };
            }
            b"geoparquet_version" => {
                use crate::geo::GeoParquetVersion;
                options.geoparquet_version = match value.to_varchar()?.to_uppercase().as_str() {
                    "NONE" => GeoParquetVersion::None,
                    "V1" => GeoParquetVersion::V1,
                    "V2" => GeoParquetVersion::V2,
                    "BOTH" => GeoParquetVersion::Both,
                    _ => {
                        return Err(Error::binder(
                            "Expected geoparquet_version 'NONE', 'V1' or 'BOTH'",
                        ));
                    }
                };
            }
            _ => {
                return Err(Error::internal(roastedduck_common::byte_format!(
                    "Unrecognized option for PARQUET: {name}"
                )));
            }
        }
    }
    if compression_level_set && options.codec != CompressionCodec::ZSTD {
        return Err(Error::binder(
            "Compression level is only supported for the ZSTD compression codec",
        ));
    }
    // Pages are what the page index lets readers skip: with the index, pages follow the 1 MiB
    // default of the other writers; without it the whole column chunk stays one page.
    options.data_page_size_limit = data_page_size_limit.unwrap_or(if options.write_page_index {
        crate::writer::DEFAULT_DATA_PAGE_SIZE_LIMIT
    } else {
        crate::writer::MAX_UNCOMPRESSED_PAGE_SIZE
    });
    Ok(Arc::new(ParquetWriteBindData {
        names: names.to_vec(),
        types: types.to_vec(),
        options,
        data_page_size_limit: data_page_size_limit.map_or(0, |limit| limit as u64),
    }))
}

fn bind_data(data: &dyn FunctionData) -> Result<&ParquetWriteBindData> {
    data.as_any()
        .downcast_ref::<ParquetWriteBindData>()
        .ok_or_else(|| Error::internal("parquet write without its bind data"))
}

fn global_state(state: &CopyGlobalState) -> Result<&ParquetWriteGlobal> {
    state
        .downcast_ref::<ParquetWriteGlobal>()
        .ok_or_else(|| Error::internal("parquet write without its global state"))
}

/// `ParquetWriteInitializeGlobal`.
fn parquet_write_initialize_global(data: &dyn FunctionData, path: &[u8]) -> Result<CopyGlobalState> {
    let data = bind_data(data)?;
    let writer = ParquetWriter::new(path, &data.names, &data.types, data.options.clone())?;
    let preparer = writer.preparer();
    Ok(Box::new(ParquetWriteGlobal {
        inner: Mutex::new((writer, RowBuffer::default())),
        combine_buffer: Mutex::new(None),
        preparer,
        file_name: path.into(),
        logger: std::sync::OnceLock::new(),
    }))
}

/// `ParquetWriteInitializeOperator`: the writer logs for the COPY operator.
fn parquet_write_initialize_operator(
    state: &CopyGlobalState,
    logger: &roastedduck_function::logging::OperatorLogger,
) {
    if let Ok(global) = global_state(state) {
        let _ = global.logger.set(logger.clone());
    }
}

/// Why a buffer that reached the row group size is written (`ParquetWriteSink`).
fn row_group_size_reason(data: &ParquetWriteBindData, buffer: &RowBuffer) -> &'static str {
    if buffer.rows >= data.options.row_group_size {
        "ROW_GROUP_SIZE"
    } else {
        "ROW_GROUP_SIZE_BYTES"
    }
}

/// `ParquetWriter::Flush` from any thread: prepares the row group without the file's
/// lock, then writes it under the lock.
fn flush_rows(global: &ParquetWriteGlobal, buffer: &RowBuffer) -> Result<()> {
    if buffer.rows == 0 {
        return Ok(());
    }
    let prepared = global.preparer.prepare(&buffer.chunks)?;
    let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
    inner.0.flush_prepared(prepared)
}

/// `ParquetWriteExecutionMode` (regular for VARIANT columns, whose shredding the first
/// row group decides).
fn parquet_write_execution_mode(
    data: &dyn FunctionData,
    preserve_insertion_order: bool,
    supports_batch_index: bool,
) -> roastedduck_function::copy::CopyFunctionExecutionMode {
    use roastedduck_function::copy::CopyFunctionExecutionMode as Mode;
    let _ = data;
    if !preserve_insertion_order {
        return Mode::ParallelCopyToFile;
    }
    if supports_batch_index {
        return Mode::BatchCopyToFile;
    }
    Mode::RegularCopyToFile
}

/// A row group of VARIANT columns, whose shredding the writer decides from the first row group
/// it writes: its rows, encoded when they are written.
#[derive(Debug)]
struct UnpreparedRowGroup(Vec<DataChunk>);

/// `ParquetWritePrepareBatch`: encodes a row group (`PrepareRowGroup`).
fn parquet_write_prepare_batch(
    data: &dyn FunctionData,
    state: &CopyGlobalState,
    batch: &dyn roastedduck_function::copy::CopyBatch,
) -> Result<roastedduck_function::copy::PreparedBatch> {
    let global = global_state(state)?;
    if !ParquetWriter::supports_batches(&bind_data(data)?.types) {
        let mut chunks = Vec::new();
        batch.scan(None, &mut |chunk| {
            chunks.push(chunk.clone());
            Ok(())
        })?;
        return Ok(Box::new(UnpreparedRowGroup(chunks)));
    }
    Ok(Box::new(global.preparer.prepare_batch(batch)?))
}

/// `ParquetWriteFlushBatch`: writes a prepared row group (`FlushRowGroup`).
fn parquet_write_flush_batch(
    _: &dyn FunctionData,
    state: &CopyGlobalState,
    batch: roastedduck_function::copy::PreparedBatch,
) -> Result<()> {
    let global = global_state(state)?;
    let batch = match batch.downcast::<UnpreparedRowGroup>() {
        Ok(rows) => {
            let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
            return inner.0.flush(&rows.0);
        }
        Err(batch) => batch,
    };
    let prepared = batch
        .downcast::<crate::writer::PreparedRowGroup>()
        .map_err(|_| Error::internal("parquet flush of a batch it did not prepare"))?;
    let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
    inner.0.flush_prepared(*prepared)
}

/// The approximate in-memory size of a chunk (`ColumnDataCollection::SizeInBytes`).
fn chunk_size_in_bytes(chunk: &DataChunk) -> usize {
    chunk
        .columns()
        .iter()
        .map(|column| {
            let width = column.logical_type().physical_type().size().max(1);
            let mut size = width * chunk.len();
            if column.logical_type().physical_type() == roastedduck_types::PhysicalType::Varchar
                && column.kind() == roastedduck_types::VectorKind::Flat
            {
                size += (0..chunk.len())
                    .filter(|&row| !column.is_null(row))
                    .map(|row| column.string_bytes(row).len())
                    .filter(|&len| len > 12)
                    .sum::<usize>();
            }
            size
        })
        .sum()
}

/// `ParquetWriteSink`: buffers rows, writing a row group once it is full.
fn parquet_write_sink(data: &dyn FunctionData, state: &CopyGlobalState, chunk: &DataChunk) -> Result<()> {
    let data = bind_data(data)?;
    let global = global_state(state)?;
    let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
    let (writer, buffer) = &mut *inner;
    if chunk.is_empty() {
        return Ok(());
    }
    buffer.rows += chunk.len();
    buffer.bytes += chunk_size_in_bytes(chunk);
    buffer.chunks.push(chunk.clone());
    if buffer.rows >= data.options.row_group_size || buffer.bytes >= data.options.row_group_size_bytes {
        global.log_flushing_row_group(buffer, row_group_size_reason(data, buffer))?;
        writer.flush(&buffer.chunks)?;
        *buffer = RowBuffer::default();
    }
    Ok(())
}

/// `ParquetWriteCombine` + `ParquetWriteFinalize`.
fn parquet_write_finalize(data: &dyn FunctionData, state: &CopyGlobalState) -> Result<()> {
    let data = bind_data(data)?;
    let global = global_state(state)?;
    // The rows threads combined in parallel writes.
    let combined = global
        .combine_buffer
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some(combined) = combined {
        global.log_flushing_row_group(&combined, "Finalize")?;
        flush_rows(global, &combined)?;
    }
    let mut inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
    let (writer, buffer) = &mut *inner;
    if buffer.rows > 0 {
        // DuckDB's regular write combines this buffer first: written then if it holds at
        // least half a row group, else at finalize.
        let reason = if buffer.rows >= data.options.row_group_size / 2
            || buffer.bytes >= data.options.row_group_size_bytes / 2
        {
            "Combine"
        } else {
            "Finalize"
        };
        global.log_flushing_row_group(buffer, reason)?;
        writer.flush(&buffer.chunks)?;
        *buffer = RowBuffer::default();
    }
    writer.finalize()
}

/// `ParquetWriteGetWrittenStatistics`.
fn parquet_write_get_written_statistics(
    _: &dyn FunctionData,
    state: &CopyGlobalState,
) -> Result<roastedduck_function::copy::CopyFunctionFileStatistics> {
    let global = global_state(state)?;
    let inner = global.inner.lock().unwrap_or_else(PoisonError::into_inner);
    Ok(inner.0.written_statistics())
}

/// The bytes written to the file so far (for `FILE_SIZE_BYTES`).
fn parquet_write_file_size(state: &CopyGlobalState) -> u64 {
    global_state(state).map_or(0, |global| {
        global
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .file_size()
    })
}

/// `MultiFileBindCopy` for Parquet.
fn parquet_copy_from_bind(
    input: &CopyFromBindInput<'_>,
    expected_names: &[roastedduck_common::ByteString],
    expected_types: &[LogicalType],
) -> Result<Arc<dyn FunctionData>> {
    let context = client_context(input.binder)?;
    let files = roastedduck_csv::multi_file::create_file_list(
        "COPY",
        &[roastedduck_common::ByteString::from(input.file_path)],
        "parquet",
    )?;
    let mut options = ParquetOptions {
        geoparquet_conversion: crate::scan::setting_bool_checked(context, "enable_geoparquet_conversion")?,
        ..ParquetOptions::default()
    };
    crate::scan::set_file_cache_options(context, &mut options)?;
    for (name, values) in input.options.iter() {
        let option = name.to_ascii_lowercase();
        let boolean = || -> Result<bool> {
            use roastedduck_function::cast::ValueCast as _;
            let Some(value) = values.first() else {
                return Ok(true);
            };
            value
                .try_cast_as(&context.casts, &LogicalType::BOOLEAN, false)
                .map(|value| value.as_bool().unwrap_or(false))
                .map_err(|_| {
                    Error::invalid_input(roastedduck_common::byte_format!(
                        "Unable to cast \"{}\" to BOOLEAN for Parquet option \"{option}\"",
                        value.to_varchar().unwrap_or_default()
                    ))
                })
        };
        match option.as_bytes() {
            b"compression" | b"codec" | b"row_group_size" | b"debug_use_openssl" => {}
            b"binary_as_string" => options.binary_as_string = boolean()?,
            b"file_row_number" => options.file_row_number = boolean()?,
            b"can_have_nan" => {
                if values.len() != 1 {
                    return Err(Error::binder("Parquet can_have_nan cannot be empty!"));
                }
                options.can_have_nan = boolean()?;
            }
            b"encryption_config" => {
                let value = values
                    .first()
                    .ok_or_else(|| Error::binder("Parquet encryption_config cannot be empty"))?;
                let cache = context.function_client.object_cache();
                options.encryption = Some(crate::crypto::parse_encryption_config(value, cache.as_deref())?);
            }
            b"prefetch_strategy" | b"utf8_validation" | b"int96_as" => {
                let [value] = values.as_slice() else {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "Parquet {option} cannot be empty!"
                    )));
                };
                let text = value.to_varchar()?;
                match option.as_bytes() {
                    b"prefetch_strategy" => {
                        options.prefetch_strategy = crate::schema::PrefetchStrategy::parse(&text)?;
                    }
                    b"utf8_validation" => options.utf8_validation = crate::schema::Utf8Validation::parse(&text)?,
                    _ => options.int96_as = crate::schema::Int96As::parse(&text)?,
                }
            }
            _ => {
                return Err(Error::not_implemented(roastedduck_common::byte_format!(
                    "Unsupported option for COPY FROM: {name}"
                )));
            }
        }
    }
    let file_options = roastedduck_csv::multi_file::MultiFileOptions {
        auto_detect_hive_partitioning: false,
        ..roastedduck_csv::multi_file::MultiFileOptions::default()
    };
    let mut data: ParquetBindData = bind_files_with_client(
        &context.casts,
        &context.function_client,
        files,
        file_options,
        &options,
    )?;
    if expected_types.len() != data.types.len() {
        let table: Vec<roastedduck_common::ByteString> = expected_names
            .iter()
            .zip(expected_types)
            .map(|(name, ty)| roastedduck_common::byte_format!("{name} {ty}"))
            .collect();
        let parquet: Vec<roastedduck_common::ByteString> = data
            .names
            .iter()
            .zip(&data.types)
            .map(|(name, ty)| roastedduck_common::byte_format!("{name} {ty}"))
            .collect();
        return Err(Error::conversion(roastedduck_common::byte_format!(
            "Failed to read file(s) \"{}\" - column count mismatch: expected {} columns but found {}\nTable schema: {}\nParquet schema: {}\n\nPossible solutions:\n* Manually specify which columns to insert using \"INSERT INTO tbl SELECT ... FROM read_parquet(...)\"",
            data.files.first_file().unwrap_or_default(),
            expected_types.len(),
            data.types.len(),
            roastedduck_common::ByteString::join(&table, b", "),
            roastedduck_common::ByteString::join(&parquet, b", ")
        )));
    }
    data.types = expected_types.to_vec();
    data.table_columns = expected_names.to_vec();
    Ok(Arc::new(data))
}

/// `TypeVisitor::Contains`: whether `ty` or a type nested in it satisfies `predicate`.
pub(crate) fn type_contains(ty: &LogicalType, predicate: &impl Fn(&LogicalType) -> bool) -> bool {
    if predicate(ty) {
        return true;
    }
    match ty.id() {
        LogicalTypeId::Struct => ty
            .struct_children()
            .is_some_and(|children| children.iter().any(|(_, child)| type_contains(child, predicate))),
        LogicalTypeId::Union => ty
            .union_members()
            .is_some_and(|members| members.iter().any(|(_, member)| type_contains(member, predicate))),
        LogicalTypeId::List | LogicalTypeId::Array => ty
            .child_type()
            .is_some_and(|child| type_contains(child, predicate)),
        LogicalTypeId::Map => ty
            .map_key_value()
            .is_some_and(|(key, value)| type_contains(key, predicate) || type_contains(value, predicate)),
        _ => false,
    }
}

/// `TypeVisitor::VisitReplace`: `ty` with `replace` applied bottom-up to every type in it
/// (rebuilt nested types lose their alias, like DuckDB's).
fn type_replace(ty: &LogicalType, replace: &impl Fn(&LogicalType) -> LogicalType) -> LogicalType {
    let rebuilt = match ty.id() {
        LogicalTypeId::Struct => ty.struct_children().map(|children| {
            LogicalType::struct_type(
                children
                    .iter()
                    .map(|(name, child)| (name.clone(), type_replace(child, replace)))
                    .collect(),
            )
        }),
        LogicalTypeId::Union => ty.union_members().map(|members| {
            LogicalType::union_type(
                members
                    .iter()
                    .map(|(name, member)| (name.clone(), type_replace(member, replace)))
                    .collect(),
            )
        }),
        LogicalTypeId::List => ty
            .child_type()
            .map(|child| LogicalType::list(type_replace(child, replace))),
        LogicalTypeId::Array => ty
            .array_child()
            .map(|(child, size)| LogicalType::array(type_replace(child, replace), size)),
        LogicalTypeId::Map => ty
            .map_key_value()
            .map(|(key, value)| LogicalType::map(type_replace(key, replace), type_replace(value, replace))),
        _ => None,
    };
    replace(rebuilt.as_ref().unwrap_or(ty))
}

/// `ParquetWriteSelect`: EXPORT DATABASE writes HUGEINT/UHUGEINT (which Parquet stores as
/// lossy doubles) as VARCHAR, and types Parquet has no representation for are written
/// as VARCHAR.
fn parquet_write_select(input: &CopyToSelectInput<'_>) -> Option<Vec<LogicalType>> {
    let is_lossy = |ty: &LogicalType| matches!(ty.id(), LogicalTypeId::HugeInt | LogicalTypeId::UHugeInt);
    let is_not_supported =
        |ty: &LogicalType| !ty.is_nested() && crate::writer::column::try_parquet_type(ty).is_none();
    let mut any_change = false;
    let mut result = Vec::with_capacity(input.types.len());
    for ty in input.types {
        let replace_with_varchar = |predicate: &dyn Fn(&LogicalType) -> bool| {
            type_replace(ty, &|ty: &LogicalType| {
                if predicate(ty) {
                    LogicalType::VARCHAR
                } else {
                    ty.clone()
                }
            })
        };
        if input.copy_to_type == CopyToType::ExportDatabase && type_contains(ty, &is_lossy) {
            result.push(replace_with_varchar(&is_lossy));
            any_change = true;
        } else if type_contains(ty, &is_not_supported) {
            result.push(replace_with_varchar(&is_not_supported));
            any_change = true;
        } else {
            result.push(ty.clone());
        }
    }
    any_change.then_some(result)
}

/// The `parquet` copy function.
/// The entries of a `case_insensitive_map_t` filled in `entries`' order, in libc++'s
/// iteration order.
fn case_insensitive_map_order<'a, V>(
    entries: Vec<(&'a roastedduck_common::ByteString, V)>,
) -> Vec<(&'a roastedduck_common::ByteString, V)> {
    let mut map = roastedduck_common::libcxx::UnorderedOrder::default();
    for (index, (name, _)) in entries.iter().enumerate() {
        map.insert(
            roastedduck_common::libcxx::ci_hash(name),
            index,
            |a: &usize, b: &usize| entries[*a].0.eq_ignore_ascii_case(entries[*b].0),
        );
    }
    let order: Vec<usize> = map.order().into_iter().map(|node| map.keys()[node]).collect();
    let mut entries: Vec<Option<(&'a roastedduck_common::ByteString, V)>> =
        entries.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|index| entries[index].take())
        .collect()
}

/// `ChildFieldIDs::Serialize`.
fn serialize_child_field_ids(
    serializer: &mut dyn roastedduck_serde::Serializer,
    field_ids: &CaseInsensitiveMap<FieldId, roastedduck_common::ByteString>,
) -> Result<()> {
    let entries = case_insensitive_map_order(field_ids.iter().collect());
    serializer.write_optional_with(100, "ids", entries.is_empty(), |serializer| {
        serializer.on_list_begin(entries.len());
        for (name, field_id) in &entries {
            serializer.on_object_begin();
            serializer.write_property(0, "key", *name)?;
            serializer.write_object_property(1, "value", |serializer| {
                // `FieldID::Serialize`; an unset id is left uninitialized by DuckDB.
                serializer.write_property_with_default(100, "set", &field_id.field_id.is_some())?;
                serializer.write_property_with_default(101, "field_id", &field_id.field_id.unwrap_or(0))?;
                serializer.write_object_property(102, "child_field_ids", |serializer| {
                    serialize_child_field_ids(serializer, &field_id.children)
                })
            })?;
            serializer.on_object_end();
        }
        serializer.on_list_end();
        Ok(())
    })
}

/// `ShreddingType::Serialize` of the shredding of `ty` (`ConvertShreddingTypeRecursive`),
/// or of the root (`None`) over the shredded columns `children`.
fn serialize_shredding_type(
    serializer: &mut dyn roastedduck_serde::Serializer,
    ty: Option<&LogicalType>,
    children: &[(roastedduck_common::ByteString, LogicalType)],
) -> Result<()> {
    let ty = match ty {
        None => LogicalType::INVALID,
        Some(ty) if ty.id() == LogicalTypeId::Variant => LogicalType::ANY,
        Some(ty) => ty.clone(),
    };
    serializer.write_property_with_default(100, "set", &(ty.id() != LogicalTypeId::Invalid))?;
    serializer.write_property(101, "type", &ty)?;
    let children = case_insensitive_map_order(children.iter().map(|(name, ty)| (name, ty.clone())).collect());
    serializer.write_object_property(102, "children", |serializer| {
        // `ChildShreddingTypes::Serialize`.
        serializer.write_optional_with(100, "types", children.is_empty(), |serializer| {
            serializer.on_list_begin(children.len());
            for (name, child) in &children {
                serializer.on_object_begin();
                serializer.write_property(0, "key", *name)?;
                let grandchildren: Vec<(roastedduck_common::ByteString, LogicalType)> = match child.id() {
                    LogicalTypeId::Struct => child
                        .struct_children()
                        .unwrap_or_default()
                        .iter()
                        .map(|(name, ty)| (name.clone(), ty.clone()))
                        .collect(),
                    LogicalTypeId::List => child
                        .child_type()
                        .map(|element| vec![("element".into(), element.clone())])
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                serializer.write_object_property(1, "value", |serializer| {
                    serialize_shredding_type(serializer, Some(child), &grandchildren)
                })?;
                serializer.on_object_end();
            }
            serializer.on_list_end();
            Ok(())
        })
    })
}

/// `ParquetCopySerialize`: the columns and options of the write.
fn serialize_parquet_copy(
    serializer: &mut dyn roastedduck_serde::Serializer,
    bind_data: &dyn FunctionData,
    _: &CopyFunction,
) -> Result<()> {
    use roastedduck_serde::OptionalIdx;
    let data = bind_data
        .as_any()
        .downcast_ref::<ParquetWriteBindData>()
        .ok_or_else(|| Error::internal("parquet COPY without its bind data"))?;
    let options = &data.options;
    let defaults = WriterOptions::default();
    serializer.write_property(100, "sql_types", &data.types)?;
    serializer.write_property(101, "column_names", &data.names)?;
    serializer.write_property(102, "codec", options.codec.name().unwrap_or_default())?;
    // 103 was row_group_size and 104 row_group_size_bytes: both deleted.
    serializer.on_property_begin(105, "kv_metadata");
    serializer.on_list_begin(options.kv_metadata.len());
    for (key, value) in &options.kv_metadata {
        serializer.on_object_begin();
        serializer.write_property(0, "first", key)?;
        serializer.on_property_begin(1, "second");
        serializer.write_string_bytes(value);
        serializer.on_property_end();
        serializer.on_object_end();
    }
    serializer.on_list_end();
    serializer.on_property_end();
    serializer.write_object_property(106, "field_ids", |serializer| {
        serialize_child_field_ids(serializer, &options.field_ids)
    })?;
    serializer.write_optional_with(
        107,
        "encryption_config",
        options.encryption.is_none(),
        |serializer| crate::crypto::serialize_encryption_config(serializer, options.encryption.as_ref()),
    )?;
    // `SerializeCompressionLevel`: a negative level counts down from the largest index.
    let compression_level = if options.compression_level < 0 {
        u64::MAX - options.compression_level.unsigned_abs()
    } else {
        options.compression_level.unsigned_abs()
    };
    serializer.write_property_with_explicit_default(
        109,
        "compression_level",
        &OptionalIdx(Some(compression_level)),
        &OptionalIdx(None),
    )?;
    // 110 was row_groups_per_file: deleted.
    serializer.write_property_with_explicit_default(
        112,
        "dictionary_size_limit",
        &OptionalIdx(options.dictionary_size_limit.map(|limit| limit as u64)),
        &OptionalIdx(None),
    )?;
    serializer.write_optional(
        113,
        "bloom_filter_false_positive_ratio",
        options.bloom_filter_false_positive_ratio.to_bits()
            == defaults.bloom_filter_false_positive_ratio.to_bits(),
        &options.bloom_filter_false_positive_ratio,
    )?;
    let parquet_version = match options.version {
        ParquetVersion::V1 => "V1",
        ParquetVersion::V2 => "V2",
    };
    serializer.write_optional(
        114,
        "parquet_version",
        options.version == defaults.version,
        parquet_version,
    )?;
    serializer.write_optional(
        115,
        "string_dictionary_page_size_limit",
        options.string_dictionary_page_size_limit == defaults.string_dictionary_page_size_limit,
        &(options.string_dictionary_page_size_limit as u64),
    )?;
    let geoparquet_version = match options.geoparquet_version {
        crate::geo::GeoParquetVersion::V1 => "V1",
        crate::geo::GeoParquetVersion::V2 => "V2",
        crate::geo::GeoParquetVersion::Both => "BOTH",
        crate::geo::GeoParquetVersion::None => "NONE",
    };
    serializer.write_optional(
        116,
        "geoparquet_version",
        options.geoparquet_version == defaults.geoparquet_version,
        geoparquet_version,
    )?;
    let shredded: Vec<(roastedduck_common::ByteString, LogicalType)> = options
        .shredding
        .iter()
        .map(|(column, ty)| (column.clone(), ty.clone()))
        .collect();
    serializer.write_optional_with(117, "shredding_types", shredded.is_empty(), |serializer| {
        serializer.write_object_with(|serializer| serialize_shredding_type(serializer, None, &shredded))
    })?;
    let adjusted_to_utc = match options.timestamp_is_adjusted_to_utc {
        crate::writer::TimestampIsAdjustedToUtc::Auto => "AUTO",
        crate::writer::TimestampIsAdjustedToUtc::AlwaysTrue => "TRUE",
        crate::writer::TimestampIsAdjustedToUtc::AlwaysFalse => "FALSE",
    };
    serializer.write_optional(
        118,
        "timestamp_is_adjusted_to_utc",
        options.timestamp_is_adjusted_to_utc == defaults.timestamp_is_adjusted_to_utc,
        adjusted_to_utc,
    )?;
    serializer.write_optional(
        119,
        "write_timestamp_as_int96",
        !options.write_timestamp_as_int96,
        &options.write_timestamp_as_int96,
    )?;
    serializer.write_optional(
        120,
        "not_null_columns",
        options.not_null_columns.is_empty(),
        &options.not_null_columns,
    )?;
    serializer.write_optional(
        121,
        "data_page_size_limit",
        data.data_page_size_limit == 0,
        &data.data_page_size_limit,
    )?;
    serializer.write_optional(122, "write_page_index", !options.write_page_index, &options.write_page_index)
}

/// `ParquetCopyToPropagateStatistics`: columns whose statistics rule out NULLs are
/// written REQUIRED (`not_null_columns`).
fn parquet_copy_to_propagate_statistics(
    bind_data: &dyn FunctionData,
    column_can_have_null: &[Option<bool>],
) -> Option<Arc<dyn FunctionData>> {
    let data = bind_data.as_any().downcast_ref::<ParquetWriteBindData>()?;
    if column_can_have_null.len() != data.types.len() {
        return None;
    }
    let mut data = data.clone();
    data.options.not_null_columns = column_can_have_null
        .iter()
        .map(|can_have_null| *can_have_null == Some(false))
        .collect();
    Some(Arc::new(data))
}

pub fn parquet_copy_function() -> CopyFunction {
    let mut function = CopyFunction::new("parquet");
    "parquet".clone_into(&mut function.extension);
    function.serialize = Some(Arc::new(serialize_parquet_copy));
    function.deserialize = Some(deserialize::parquet_copy);
    function.options = parquet_copy_options();
    function.copy_to_select = Some(Arc::new(|input| Ok(parquet_write_select(input))));
    function.copy_to_bind = Some(Arc::new(parquet_write_bind));
    function.copy_to_initialize_global = Some(Arc::new(parquet_write_initialize_global));
    function.copy_to_initialize_operator = Some(Arc::new(parquet_write_initialize_operator));
    function.copy_to_sink = Some(Arc::new(parquet_write_sink));
    function.execution_mode = Some(Arc::new(parquet_write_execution_mode));
    function.prepare_batch = Some(Arc::new(parquet_write_prepare_batch));
    function.flush_batch = Some(Arc::new(parquet_write_flush_batch));
    // `ParquetWriteDesiredBatchSize`: `DEFAULT_ROW_GROUP_SIZE`.
    function.desired_batch_size = Some(Arc::new(|data| {
        bind_data(data).map_or(0, |data| data.options.row_group_size as u64)
    }));
    function.copy_to_finalize = Some(Arc::new(parquet_write_finalize));
    function.copy_to_get_written_statistics = Some(Arc::new(parquet_write_get_written_statistics));
    function.copy_to_file_size = Some(Arc::new(parquet_write_file_size));
    function.copy_to_propagate_statistics = Some(Arc::new(parquet_copy_to_propagate_statistics));
    function.copy_from_bind = Some(Arc::new(parquet_copy_from_bind));
    function.copy_from_function = crate::scan::read_parquet_functions()
        .into_iter()
        .next()
        .and_then(|set| set.functions.into_iter().next());
    function
}
