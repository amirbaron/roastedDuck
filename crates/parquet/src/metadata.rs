//! The metadata table functions (DuckDB's `parquet_metadata.cpp`): `parquet_metadata`,
//! `parquet_schema`, `parquet_kv_metadata`, `parquet_file_metadata`,
//! `parquet_bloom_probe`, `parquet_page_index` and `parquet_full_metadata`.

use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use roastedduck_csv::multi_file::{FileList, glob_file_list, parse_paths};
use roastedduck_function::cast::{CastFunctionSet, ValueCast as _};
use roastedduck_function::{
    FunctionData, TableFunction, TableFunctionBindOutput, TableFunctionSet, TableScanState,
};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use crate::reader::ParquetReader;
use crate::schema::{ColumnSchema, ParquetOptions, derive_logical_type};
use crate::statistics::convert_value;
use crate::thrift::{
    ColumnOrder, EncryptionAlgorithm, FileMetaData, LogicalType as ParquetLogicalType, TimeUnit,
};
use crate::writer::bloom::BloomFilter;

/// Which metadata a function returns (`ParquetMetadataOperatorType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetadataKind {
    RowGroups,
    Schema,
    KeyValue,
    File,
    BloomProbe,
    PageIndex,
    Full,
}

/// The bind data of a metadata function (`ParquetMetaDataBindData`).
#[derive(Debug)]
struct MetadataBindData {
    kind: MetadataKind,
    files: FileList,
    options: ParquetOptions,
    casts: Arc<CastFunctionSet>,
    /// `parquet_bloom_probe`'s column and value.
    probe: Option<(String, Value)>,
}

impl FunctionData for MetadataBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn names_types(columns: &[(&str, LogicalType)]) -> (Vec<roastedduck_common::ByteString>, Vec<LogicalType>) {
    columns
        .iter()
        .map(|(name, ty)| ((*name).into(), ty.clone()))
        .unzip()
}

fn geo_bbox_type() -> LogicalType {
    LogicalType::struct_type(
        ["xmin", "xmax", "ymin", "ymax", "zmin", "zmax", "mmin", "mmax"]
            .into_iter()
            .map(|name| (name.into(), LogicalType::DOUBLE))
            .collect(),
    )
}

/// The element type of `parquet_metadata`'s `encoding_stats`.
fn encoding_stats_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("page_type".into(), LogicalType::VARCHAR),
        ("encoding".into(), LogicalType::VARCHAR),
        ("count".into(), LogicalType::INTEGER),
    ])
}

/// `ConvertParquetEncodingStats`.
fn encoding_stats_value(meta: &crate::thrift::ColumnMetaData) -> Value {
    let Some(stats) = &meta.encoding_stats else {
        return Value::null(LogicalType::list(encoding_stats_type()));
    };
    Value::list(
        encoding_stats_type(),
        stats
            .iter()
            .map(|entry| {
                Value::struct_value(vec![
                    (
                        "page_type".into(),
                        Value::varchar(enum_text(entry.page_type.name(), entry.page_type.0)),
                    ),
                    (
                        "encoding".into(),
                        Value::varchar(enum_text(entry.encoding.name(), entry.encoding.0)),
                    ),
                    ("count".into(), Value::integer(entry.count)),
                ])
            })
            .collect(),
    )
}

/// The columns of each function (`BindSchema`).
fn schema_of(kind: MetadataKind) -> Vec<(&'static str, LogicalType)> {
    use LogicalType as T;
    match kind {
        MetadataKind::RowGroups => vec![
            ("file_name", T::VARCHAR),
            ("row_group_id", T::BIGINT),
            ("row_group_num_rows", T::BIGINT),
            ("row_group_num_columns", T::BIGINT),
            ("row_group_bytes", T::BIGINT),
            ("column_id", T::BIGINT),
            ("file_offset", T::BIGINT),
            ("num_values", T::BIGINT),
            ("path_in_schema", T::VARCHAR),
            ("type", T::VARCHAR),
            ("stats_min", T::VARCHAR),
            ("stats_max", T::VARCHAR),
            ("stats_null_count", T::BIGINT),
            ("stats_distinct_count", T::BIGINT),
            ("stats_min_value", T::VARCHAR),
            ("stats_max_value", T::VARCHAR),
            ("compression", T::VARCHAR),
            ("encodings", T::VARCHAR),
            ("index_page_offset", T::BIGINT),
            ("dictionary_page_offset", T::BIGINT),
            ("data_page_offset", T::BIGINT),
            ("total_compressed_size", T::BIGINT),
            ("total_uncompressed_size", T::BIGINT),
            ("key_value_metadata", T::map(T::BLOB, T::BLOB)),
            ("bloom_filter_offset", T::BIGINT),
            ("bloom_filter_length", T::BIGINT),
            ("min_is_exact", T::BOOLEAN),
            ("max_is_exact", T::BOOLEAN),
            ("row_group_compressed_bytes", T::BIGINT),
            ("geo_bbox", geo_bbox_type()),
            ("geo_types", T::list(T::VARCHAR)),
            ("encoding_stats", T::list(encoding_stats_type())),
            ("stats_nan_count", T::BIGINT),
            ("column_index_offset", T::BIGINT),
            ("column_index_length", T::BIGINT),
            ("offset_index_offset", T::BIGINT),
            ("offset_index_length", T::BIGINT),
        ],
        MetadataKind::Schema => vec![
            ("file_name", T::VARCHAR),
            ("name", T::VARCHAR),
            ("type", T::VARCHAR),
            ("type_length", T::VARCHAR),
            ("repetition_type", T::VARCHAR),
            ("num_children", T::BIGINT),
            ("converted_type", T::VARCHAR),
            ("scale", T::BIGINT),
            ("precision", T::BIGINT),
            ("field_id", T::BIGINT),
            ("logical_type", T::VARCHAR),
            ("duckdb_type", T::VARCHAR),
            ("column_id", T::BIGINT),
        ],
        MetadataKind::KeyValue => vec![("file_name", T::VARCHAR), ("key", T::BLOB), ("value", T::BLOB)],
        MetadataKind::File => vec![
            ("file_name", T::VARCHAR),
            ("created_by", T::VARCHAR),
            ("num_rows", T::BIGINT),
            ("num_row_groups", T::BIGINT),
            ("format_version", T::BIGINT),
            ("encryption_algorithm", T::VARCHAR),
            ("footer_signing_key_metadata", T::VARCHAR),
            ("file_size_bytes", T::UBIGINT),
            ("footer_size", T::UBIGINT),
            ("column_orders", T::list(T::VARCHAR)),
        ],
        MetadataKind::BloomProbe => vec![
            ("file_name", T::VARCHAR),
            ("row_group_id", T::BIGINT),
            ("bloom_filter_excludes", T::BOOLEAN),
        ],
        MetadataKind::PageIndex => vec![
            ("file_name", T::VARCHAR),
            ("row_group_id", T::BIGINT),
            ("column_id", T::BIGINT),
            ("path_in_schema", T::VARCHAR),
            ("page_id", T::BIGINT),
            ("page_offset", T::BIGINT),
            ("compressed_page_size", T::BIGINT),
            ("first_row_index", T::BIGINT),
            ("num_rows", T::BIGINT),
            ("null_page", T::BOOLEAN),
            ("min_value", T::VARCHAR),
            ("max_value", T::VARCHAR),
            ("null_count", T::BIGINT),
            ("boundary_order", T::VARCHAR),
        ],
        MetadataKind::Full => {
            let nested = |kind| {
                T::list(T::struct_type(
                    schema_of(kind)
                        .into_iter()
                        .map(|(name, ty)| (name.into(), ty))
                        .collect(),
                ))
            };
            vec![
                ("parquet_file_metadata", nested(MetadataKind::File)),
                ("parquet_metadata", nested(MetadataKind::RowGroups)),
                ("parquet_schema", nested(MetadataKind::Schema)),
                ("parquet_kv_metadata", nested(MetadataKind::KeyValue)),
            ]
        }
    }
}

/// Thrift's `operator<<` of an enum: its name, or its number.
fn enum_text(name: Option<&'static str>, value: i32) -> String {
    name.map_or_else(|| value.to_string(), str::to_owned)
}

fn optional<T>(value: Option<T>, convert: impl FnOnce(T) -> Value, ty: &LogicalType) -> Value {
    value.map_or_else(|| Value::null(ty.clone()), convert)
}

/// Thrift's `printTo` of a `TimeUnit`.
fn time_unit_text(unit: &TimeUnit) -> String {
    let part = |set: bool, name: &str| {
        if set {
            format!("{name}()")
        } else {
            "<null>".to_owned()
        }
    };
    format!(
        "TimeUnit(MILLIS={}, MICROS={}, NANOS={})",
        part(unit.millis.is_some(), "MilliSeconds"),
        part(unit.micros.is_some(), "MicroSeconds"),
        part(unit.nanos.is_some(), "NanoSeconds")
    )
}

/// Thrift's `to_string(bool)` (an `ostream` without `boolalpha`).
fn bool_text(value: bool) -> &'static str {
    if value { "1" } else { "0" }
}

/// `ParquetLogicalTypeToString`: Thrift's `printTo` of the set member.
fn logical_type_text(logical: &ParquetLogicalType) -> Option<String> {
    Some(if logical.string.is_some() {
        "StringType()".to_owned()
    } else if logical.map.is_some() {
        "MapType()".to_owned()
    } else if logical.list.is_some() {
        "ListType()".to_owned()
    } else if logical.enum_.is_some() {
        "EnumType()".to_owned()
    } else if let Some(decimal) = &logical.decimal {
        format!(
            "DecimalType(scale={}, precision={})",
            decimal.scale, decimal.precision
        )
    } else if logical.date.is_some() {
        "DateType()".to_owned()
    } else if let Some(time) = &logical.time {
        format!(
            "TimeType(isAdjustedToUTC={}, unit={})",
            bool_text(time.is_adjusted_to_utc),
            time_unit_text(&time.unit)
        )
    } else if let Some(timestamp) = &logical.timestamp {
        format!(
            "TimestampType(isAdjustedToUTC={}, unit={})",
            bool_text(timestamp.is_adjusted_to_utc),
            time_unit_text(&timestamp.unit)
        )
    } else if let Some(integer) = &logical.integer {
        // `to_string(int8_t)` streams the byte as a character.
        format!(
            "IntType(bitWidth={}, isSigned={})",
            char::from(integer.bit_width as u8),
            bool_text(integer.is_signed)
        )
    } else if logical.unknown.is_some() {
        "NullType()".to_owned()
    } else if logical.json.is_some() {
        "JsonType()".to_owned()
    } else if logical.bson.is_some() {
        "BsonType()".to_owned()
    } else if logical.uuid.is_some() {
        "UUIDType()".to_owned()
    } else if logical.float16.is_some() {
        "Float16Type()".to_owned()
    } else if let Some(geometry) = &logical.geometry {
        format!(
            "GeometryType(crs={})",
            geometry.crs.as_deref().unwrap_or("<null>")
        )
    } else if let Some(geography) = &logical.geography {
        format!(
            "GeographyType(crs={}, algorithm={})",
            geography.crs.as_deref().unwrap_or("<null>"),
            geography.algorithm.map_or_else(
                || "<null>".to_owned(),
                |algorithm| enum_text(algorithm.name(), algorithm.0)
            )
        )
    } else {
        return None;
    })
}

/// Thrift's `printTo` of a `ColumnOrder`.
fn column_order_text(order: &ColumnOrder) -> String {
    format!(
        "ColumnOrder(TYPE_ORDER={})",
        if order.type_order.is_some() {
            "TypeDefinedOrder()"
        } else {
            "<null>"
        }
    )
}

/// Thrift's `printTo` of an `EncryptionAlgorithm`.
fn encryption_text(algorithm: &EncryptionAlgorithm) -> String {
    let aes = |prefix: &Option<crate::thrift::Binary>,
               unique: &Option<crate::thrift::Binary>,
               supply: Option<bool>| {
        let binary = |value: &Option<crate::thrift::Binary>| {
            value.as_ref().map_or_else(
                || "<null>".to_owned(),
                |value| String::from_utf8_lossy(value).into_owned(),
            )
        };
        format!(
            "(aad_prefix={}, aad_file_unique={}, supply_aad_prefix={})",
            binary(prefix),
            binary(unique),
            supply.map_or("<null>", bool_text)
        )
    };
    format!(
        "EncryptionAlgorithm(AES_GCM_V1={}, AES_GCM_CTR_V1={})",
        algorithm.aes_gcm_v1.as_ref().map_or_else(
            || "<null>".to_owned(),
            |aes_gcm| format!(
                "AesGcmV1{}",
                aes(
                    &aes_gcm.aad_prefix,
                    &aes_gcm.aad_file_unique,
                    aes_gcm.supply_aad_prefix
                )
            )
        ),
        algorithm.aes_gcm_ctr_v1.as_ref().map_or_else(
            || "<null>".to_owned(),
            |aes_gcm| format!(
                "AesGcmCtrV1{}",
                aes(
                    &aes_gcm.aad_prefix,
                    &aes_gcm.aad_file_unique,
                    aes_gcm.supply_aad_prefix
                )
            )
        )
    )
}

/// The leaves of a file's schema with their DuckDB types
/// (`ParquetRowGroupMetadataProcessor::InitializeInternal`).
fn leaf_schemas(metadata: &FileMetaData, options: &ParquetOptions) -> Result<Vec<ColumnSchema>> {
    let mut result = Vec::new();
    for element in &metadata.schema {
        if element.num_children.unwrap_or(0) > 0 {
            continue;
        }
        let mut schema = ColumnSchema::file_row_number();
        schema.logical_type = derive_logical_type(element, options, &mut schema)?;
        result.push(schema);
    }
    Ok(result)
}

/// `ConvertParquetStats`: a statistics value as text.
fn stats_text(
    schema: &ColumnSchema,
    bytes: Option<&crate::thrift::Binary>,
    casts: &CastFunctionSet,
) -> Result<Value> {
    let Some(bytes) = bytes else {
        return Ok(Value::null(LogicalType::VARCHAR));
    };
    let value = convert_value(&schema.logical_type, schema, bytes, casts)?;
    value.try_cast_as(casts, &LogicalType::VARCHAR, false)
}

/// The error of a row group whose column chunks do not match the schema's leaves.
fn column_count_mismatch(group_index: usize, expected: usize, found: usize) -> Error {
    Error::new(
        ErrorKind::DataCorruption,
        format!("Parquet row group {group_index} column count mismatch (expected {expected}, found {found})"),
    )
}

/// The rows of `parquet_metadata` for one file.
fn row_group_rows(reader: &ParquetReader, data: &MetadataBindData) -> Result<Vec<Vec<Value>>> {
    let metadata = reader.metadata();
    let schemas = leaf_schemas(metadata, &data.options)?;
    let mut rows = Vec::new();
    let bigint = |value: Option<i64>| optional(value, Value::bigint, &LogicalType::BIGINT);
    for (group_index, group) in metadata.row_groups.iter().enumerate() {
        if group.columns.len() != schemas.len() {
            return Err(column_count_mismatch(group_index, schemas.len(), group.columns.len()));
        }
        for (column_index, (schema, column)) in schemas.iter().zip(&group.columns).enumerate() {
            let meta = column.meta_data.clone().unwrap_or_default();
            let stats = meta.statistics.clone().unwrap_or_default();
            let encodings: Vec<String> = meta
                .encodings
                .iter()
                .map(|encoding| enum_text(encoding.name(), encoding.0))
                .collect();
            let kv: Vec<(Value, Value)> = meta
                .key_value_metadata
                .iter()
                .flatten()
                .map(|entry| {
                    (
                        Value::blob(&entry.key),
                        entry
                            .value
                            .as_ref()
                            .map_or_else(|| Value::blob(b""), |value| Value::blob(value)),
                    )
                })
                .collect();
            let geo = meta.geospatial_statistics.clone();
            let bbox = match geo.as_ref().and_then(|geo| geo.bbox.as_ref()) {
                None => Value::null(geo_bbox_type()),
                Some(bbox) => {
                    let double = |value: Option<f64>| optional(value, Value::double, &LogicalType::DOUBLE);
                    Value::struct_value(vec![
                        ("xmin".to_owned().into(), Value::double(bbox.xmin)),
                        ("xmax".to_owned().into(), Value::double(bbox.xmax)),
                        ("ymin".to_owned().into(), Value::double(bbox.ymin)),
                        ("ymax".to_owned().into(), Value::double(bbox.ymax)),
                        ("zmin".to_owned().into(), double(bbox.zmin)),
                        ("zmax".to_owned().into(), double(bbox.zmax)),
                        ("mmin".to_owned().into(), double(bbox.mmin)),
                        ("mmax".to_owned().into(), double(bbox.mmax)),
                    ])
                }
            };
            let geo_types = match geo.as_ref().and_then(|geo| geo.geospatial_types.as_ref()) {
                None => Value::null(LogicalType::list(LogicalType::VARCHAR)),
                Some(types) => {
                    let mut set = crate::geo::GeometryTypeSet::default();
                    for &code in types {
                        let (geometry_type, vertex_type) = (code % 1000, code / 1000);
                        if !(1..=7).contains(&geometry_type) {
                            return Err(Error::invalid_input(
                                "Unsupported geometry type in Parquet geo metadata",
                            ));
                        }
                        if !(0..=3).contains(&vertex_type) {
                            return Err(Error::invalid_input(
                                "Unsupported geometry vertex type in Parquet geo metadata",
                            ));
                        }
                        set.add(geometry_type as u32, vertex_type as u32);
                    }
                    Value::list(
                        LogicalType::VARCHAR,
                        set.to_strings(true).into_iter().map(Value::varchar).collect(),
                    )
                }
            };
            rows.push(vec![
                Value::try_varchar(reader.file_name())?,
                Value::bigint(group_index as i64),
                Value::bigint(group.num_rows),
                Value::bigint(group.columns.len() as i64),
                Value::bigint(group.total_byte_size),
                Value::bigint(column_index as i64),
                bigint(group.file_offset.map(|_| column.file_offset)),
                Value::bigint(meta.num_values),
                Value::try_varchar(&roastedduck_common::ByteString::join(&meta.path_in_schema, b", "))?,
                Value::varchar(enum_text(meta.type_.name(), meta.type_.0)),
                stats_text(schema, stats.min.as_ref(), &data.casts)?,
                stats_text(schema, stats.max.as_ref(), &data.casts)?,
                bigint(stats.null_count),
                bigint(stats.distinct_count),
                stats_text(schema, stats.min_value.as_ref(), &data.casts)?,
                stats_text(schema, stats.max_value.as_ref(), &data.casts)?,
                Value::varchar(enum_text(meta.codec.name(), meta.codec.0)),
                Value::varchar(encodings.join(", ")),
                bigint(meta.index_page_offset),
                bigint(meta.dictionary_page_offset),
                Value::bigint(meta.data_page_offset),
                Value::bigint(meta.total_compressed_size),
                Value::bigint(meta.total_uncompressed_size),
                Value::map(LogicalType::BLOB, LogicalType::BLOB, kv),
                bigint(meta.bloom_filter_offset),
                bigint(meta.bloom_filter_length.map(i64::from)),
                optional(stats.is_min_value_exact, Value::boolean, &LogicalType::BOOLEAN),
                optional(stats.is_max_value_exact, Value::boolean, &LogicalType::BOOLEAN),
                bigint(group.total_compressed_size),
                bbox,
                geo_types,
                encoding_stats_value(&meta),
                bigint(stats.nan_count),
                bigint(column.column_index_offset),
                bigint(column.column_index_length.map(i64::from)),
                bigint(column.offset_index_offset),
                bigint(column.offset_index_length.map(i64::from)),
            ]);
        }
    }
    Ok(rows)
}

/// The rows of `parquet_schema` for one file.
fn schema_rows(reader: &ParquetReader) -> Result<Vec<Vec<Value>>> {
    let metadata = reader.metadata();
    let mut rows = Vec::new();
    let varchar = |value: Option<String>| optional(value, Value::varchar, &LogicalType::VARCHAR);
    let bigint = |value: Option<i32>| {
        optional(
            value,
            |value| Value::bigint(i64::from(value)),
            &LogicalType::BIGINT,
        )
    };
    // `ParquetSchemaProcessor::InitializeInternal`: the DuckDB type of every element.
    let mut element_types = vec![None; metadata.schema.len()];
    for column in &reader.root_schema.children {
        collect_element_types(column, &mut element_types);
    }
    for (index, element) in metadata.schema.iter().enumerate() {
        let duckdb_type = optional(element_types[index].clone(), Value::varchar, &LogicalType::VARCHAR);
        rows.push(vec![
            Value::try_varchar(reader.file_name())?,
            Value::try_varchar(&element.name)?,
            varchar(element.type_.map(|ty| enum_text(ty.name(), ty.0))),
            varchar(element.type_length.map(|length| length.to_string())),
            varchar(element.repetition_type.map(|ty| enum_text(ty.name(), ty.0))),
            bigint(element.num_children),
            varchar(element.converted_type.map(|ty| enum_text(ty.name(), ty.0))),
            bigint(element.scale),
            bigint(element.precision),
            bigint(element.field_id),
            varchar(element.logical_type.as_ref().and_then(logical_type_text)),
            duckdb_type,
            Value::bigint(index as i64),
        ]);
    }
    Ok(rows)
}

/// `CollectElementTypes`: a group collapsed into its only child has the type of that
/// child.
fn collect_element_types(schema: &ColumnSchema, element_types: &mut [Option<String>]) {
    for index in [schema.parent_schema_index, schema.schema_index].into_iter().flatten() {
        if let Some(slot) = element_types.get_mut(index)
            && slot.is_none()
        {
            *slot = Some(schema.logical_type.to_string());
        }
    }
    for child in &schema.children {
        collect_element_types(child, element_types);
    }
}

/// The rows of `parquet_kv_metadata` for one file.
fn key_value_rows(reader: &ParquetReader) -> Result<Vec<Vec<Value>>> {
    reader
        .metadata()
        .key_value_metadata
        .iter()
        .flatten()
        .map(|entry| {
            Ok(vec![
                Value::try_varchar(reader.file_name())?,
                Value::blob(&entry.key),
                entry
                    .value
                    .as_ref()
                    .map_or_else(|| Value::blob(b""), |value| Value::blob(value)),
            ])
        })
        .collect()
}

/// The row of `parquet_file_metadata` for one file.
fn file_rows(reader: &ParquetReader) -> Result<Vec<Vec<Value>>> {
    let metadata = reader.metadata();
    let column_orders = match &metadata.column_orders {
        None => Value::null(LogicalType::list(LogicalType::VARCHAR)),
        Some(orders) => Value::list(
            LogicalType::VARCHAR,
            orders
                .iter()
                .map(|order| Value::varchar(column_order_text(order)))
                .collect(),
        ),
    };
    Ok(vec![vec![
        Value::try_varchar(reader.file_name())?,
        optional(metadata.created_by.clone(), Value::varchar, &LogicalType::VARCHAR),
        Value::bigint(metadata.num_rows),
        Value::bigint(metadata.row_groups.len() as i64),
        Value::bigint(i64::from(metadata.version)),
        optional(
            metadata.encryption_algorithm.as_ref().map(encryption_text),
            Value::varchar,
            &LogicalType::VARCHAR,
        ),
        optional(
            metadata
                .footer_signing_key_metadata
                .as_ref()
                .map(|key| String::from_utf8_lossy(key).into_owned()),
            Value::varchar,
            &LogicalType::VARCHAR,
        ),
        Value::ubigint(reader.context.file.size()),
        Value::ubigint(u64::from(reader.footer_len)),
        column_orders,
    ]])
}

/// The rows of `parquet_bloom_probe` for one file.
fn bloom_probe_rows(reader: &ParquetReader, data: &MetadataBindData) -> Result<Vec<Vec<Value>>> {
    let (column, constant) = data
        .probe
        .as_ref()
        .ok_or_else(|| Error::internal("parquet_bloom_probe without a probe"))?;
    let Some(column_index) = reader
        .columns
        .iter()
        .position(|definition| &definition.name == column)
    else {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "Column {column} not found in {}",
            reader.file_name()
        )));
    };
    let column_type = reader.columns[column_index].logical_type.clone();
    // `Value::DefaultCastAs`.
    let constant = constant
        .try_cast_as(&data.casts, &column_type, false)
        .map_err(|error| {
            Error::invalid_input(roastedduck_common::byte_format!(
                "Failed to cast value: {}",
                error.raw_message()
            ))
        })?;
    let mut rows = Vec::new();
    for (group_index, group) in reader.metadata().row_groups.iter().enumerate() {
        let meta = group
            .columns
            .get(column_index)
            .and_then(|chunk| chunk.meta_data.as_ref());
        let excludes = match meta {
            Some(meta) => bloom_filter_excludes(reader, meta, &constant)?,
            None => false,
        };
        rows.push(vec![
            Value::try_varchar(reader.file_name())?,
            Value::bigint(group_index as i64),
            Value::boolean(excludes),
        ]);
    }
    Ok(rows)
}

/// The rows of `parquet_page_index` for one file: one per data page, from the
/// `OffsetIndex` (location, first row) and `ColumnIndex` (bounds, NULL count) entries
/// (`ParquetPageIndexProcessor`).
fn page_index_rows(reader: &ParquetReader, data: &MetadataBindData) -> Result<Vec<Vec<Value>>> {
    use crate::page_index::{
        IndexBuffer, has_column_index, has_offset_index, index_range, read_column_index, read_offset_index,
    };
    let mut rows = Vec::new();
    if reader.options.encryption.is_some() {
        // The page index of an encrypted file is encrypted as well: not supported (yet).
        return Ok(rows);
    }
    let metadata = reader.metadata();
    let schemas = leaf_schemas(metadata, &data.options)?;
    let file = &reader.context.file;
    let bigint = |value: Option<i64>| optional(value, Value::bigint, &LogicalType::BIGINT);
    for (group_index, group) in metadata.row_groups.iter().enumerate() {
        // The indexes of a row group are stored next to each other: fetch them in one go.
        let (index_begin, index_end) = index_range(&group.columns);
        if index_end == 0 {
            continue;
        }
        if index_end > file.size() {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Failed to read file \"{}\": metadata is corrupt. Page index lies outside the file",
                reader.file_name()
            )));
        }
        let buffer = IndexBuffer::read(file, index_begin, index_end)?;
        for (column_index, column) in group.columns.iter().enumerate() {
            let offset_index = if has_offset_index(column) {
                Some(read_offset_index(file, &buffer, column)?)
            } else {
                None
            };
            let column_index_entry = if has_column_index(column) {
                Some(read_column_index(file, &buffer, column)?)
            } else {
                None
            };
            let page_count = offset_index
                .as_ref()
                .map_or(0, |index| index.page_locations.len())
                .max(column_index_entry.as_ref().map_or(0, |index| index.null_pages.len()));
            if page_count == 0 {
                continue;
            }
            let schema = schemas
                .get(column_index)
                .ok_or_else(|| column_count_mismatch(group_index, schemas.len(), group.columns.len()))?;
            let path = match &column.meta_data {
                Some(meta) => roastedduck_common::ByteString::join(&meta.path_in_schema, b", "),
                None => roastedduck_common::ByteString::new(),
            };
            for page in 0..page_count {
                let location = offset_index
                    .as_ref()
                    .and_then(|index| index.page_locations.get(page).map(|location| (index, location)));
                let (offset, size, first_row, num_rows) = match location {
                    Some((index, location)) => {
                        let next_row = index
                            .page_locations
                            .get(page + 1)
                            .map_or(group.num_rows, |next| next.first_row_index);
                        (
                            Some(location.offset),
                            Some(i64::from(location.compressed_page_size)),
                            Some(location.first_row_index),
                            Some(next_row - location.first_row_index),
                        )
                    }
                    None => (None, None, None, None),
                };
                let bounds = column_index_entry.as_ref().filter(|index| {
                    page < index.null_pages.len() && page < index.min_values.len() && page < index.max_values.len()
                });
                let (null_page, min_value, max_value, null_count, boundary_order) = match bounds {
                    Some(index) => {
                        let is_null_page = index.null_pages[page];
                        let bound = |value: &crate::thrift::Binary| {
                            stats_text(schema, (!is_null_page).then_some(value), &data.casts)
                        };
                        (
                            Value::boolean(is_null_page),
                            bound(&index.min_values[page])?,
                            bound(&index.max_values[page])?,
                            bigint(index.null_counts.as_ref().and_then(|counts| counts.get(page).copied())),
                            Value::varchar(enum_text(index.boundary_order.name(), index.boundary_order.0)),
                        )
                    }
                    None => (
                        Value::null(LogicalType::BOOLEAN),
                        Value::null(LogicalType::VARCHAR),
                        Value::null(LogicalType::VARCHAR),
                        Value::null(LogicalType::BIGINT),
                        Value::null(LogicalType::VARCHAR),
                    ),
                };
                rows.push(vec![
                    Value::try_varchar(reader.file_name())?,
                    Value::bigint(group_index as i64),
                    Value::bigint(column_index as i64),
                    Value::try_varchar(&path)?,
                    Value::bigint(page as i64),
                    bigint(offset),
                    bigint(size),
                    bigint(first_row),
                    bigint(num_rows),
                    null_page,
                    min_value,
                    max_value,
                    null_count,
                    boundary_order,
                ]);
            }
        }
    }
    Ok(rows)
}

/// `ValueXXH64`: the hash of a constant as its Parquet plain encoding (0 when unsupported).
pub fn value_hash(constant: &Value) -> u64 {
    use crate::writer::types::xxhash64;
    use roastedduck_types::PhysicalType as P;
    let ty = constant.logical_type();
    let integer = || constant.as_i128().unwrap_or(0);
    match ty.physical_type() {
        P::UInt8 | P::Int8 | P::UInt16 | P::Int16 | P::Int32 => xxhash64(&(integer() as i32).to_le_bytes()),
        P::UInt32 => xxhash64(&(integer() as u32).to_le_bytes()),
        P::UInt64 => xxhash64(&(integer() as u64).to_le_bytes()),
        P::Int64 => xxhash64(&(integer() as i64).to_le_bytes()),
        P::Float => xxhash64(&(constant.as_f64().unwrap_or(0.0) as f32).to_le_bytes()),
        P::Double => xxhash64(&constant.as_f64().unwrap_or(0.0).to_le_bytes()),
        P::Varchar => {
            let bytes = constant
                .as_bytes()
                .map(<[u8]>::to_vec)
                .or_else(|| constant.to_varchar().ok().map(String::into_bytes))
                .unwrap_or_default();
            xxhash64(&bytes)
        }
        _ => 0,
    }
}

/// Reads the bloom filter of a column chunk, if it has a usable one: offsets, lengths and
/// the header are validated as in `ParquetStatisticsUtils::BloomFilterExcludes`, and a
/// filter that fails a check is not used.
pub fn read_bloom_filter(
    reader: &ParquetReader,
    meta: &crate::thrift::ColumnMetaData,
) -> Result<Option<BloomFilter>> {
    let Some(offset) = meta.bloom_filter_offset.filter(|&offset| offset > 0) else {
        return Ok(None);
    };
    let file = &reader.context.file;
    let file_size = file.size();
    let start = offset as u64;
    if start >= file_size {
        return Ok(None);
    }
    let mut length = 0u64;
    if let Some(declared) = meta.bloom_filter_length {
        if declared <= 0 {
            return Ok(None);
        }
        length = declared as u64;
        if length > file_size || start > file_size - length {
            return Ok(None);
        }
    }
    // The header is read from the declared range, or from what follows the offset.
    let available = if length > 0 { length } else { file_size - start };
    let bytes = file.read_range(start, usize::try_from(available).unwrap_or(usize::MAX))?;
    let mut thrift = crate::thrift::CompactReader::new(&bytes);
    let header = <crate::thrift::BloomFilterHeader as crate::thrift::ThriftValue>::read(&mut thrift)?;
    if header.algorithm.block.is_none()
        || header.compression.uncompressed.is_none()
        || header.hash.xxhash.is_none()
    {
        return Ok(None);
    }
    if header.num_bytes <= 0 {
        return Ok(None);
    }
    let header_size = thrift.position() as u64;
    let data_start = start + header_size;
    let data_size = header.num_bytes as u64;
    if data_size % 32 != 0 {
        // Not a whole number of blocks (`sizeof(ParquetBloomBlock)`).
        return Ok(None);
    }
    if data_size > file_size || data_start > file_size - data_size {
        return Ok(None);
    }
    if length > 0 && (header_size > length || data_size != length - header_size) {
        return Ok(None);
    }
    let data_size = data_size as usize;
    let header_size = header_size as usize;
    let filter_bytes = if header_size + data_size <= bytes.len() {
        bytes[header_size..header_size + data_size].to_vec()
    } else {
        file.read_range(data_start, data_size)?
    };
    Ok(Some(BloomFilter::from_bytes(&filter_bytes)))
}

/// `BloomFilterExcludes` for an equality with `constant`.
fn bloom_filter_excludes(
    reader: &ParquetReader,
    meta: &crate::thrift::ColumnMetaData,
    constant: &Value,
) -> Result<bool> {
    if constant.is_null() {
        return Ok(false);
    }
    let Some(filter) = read_bloom_filter(reader, meta)? else {
        return Ok(false);
    };
    let hash = value_hash(constant);
    Ok(hash > 0 && !filter.check(hash))
}

/// Packs `rows` as a LIST of STRUCTs (`PopulateMetadata`).
fn nested_rows(kind: MetadataKind, rows: Vec<Vec<Value>>) -> Value {
    let fields = schema_of(kind);
    let struct_type = LogicalType::struct_type(
        fields
            .iter()
            .map(|(name, ty)| ((*name).into(), ty.clone()))
            .collect(),
    );
    Value::list(
        struct_type,
        rows.into_iter()
            .map(|row| {
                Value::struct_value(
                    fields
                        .iter()
                        .map(|(name, _)| roastedduck_common::ByteString::from(*name))
                        .zip(row)
                        .collect(),
                )
            })
            .collect(),
    )
}

/// The rows a function returns for one file.
fn file_metadata_rows(data: &MetadataBindData, path: &[u8]) -> Result<Vec<Vec<Value>>> {
    let reader = ParquetReader::open(path, data.options.clone())?;
    match data.kind {
        MetadataKind::RowGroups => row_group_rows(&reader, data),
        MetadataKind::Schema => schema_rows(&reader),
        MetadataKind::KeyValue => key_value_rows(&reader),
        MetadataKind::File => file_rows(&reader),
        MetadataKind::BloomProbe => bloom_probe_rows(&reader, data),
        MetadataKind::PageIndex => page_index_rows(&reader, data),
        MetadataKind::Full => Ok(vec![vec![
            nested_rows(MetadataKind::File, file_rows(&reader)?),
            nested_rows(MetadataKind::RowGroups, row_group_rows(&reader, data)?),
            nested_rows(MetadataKind::Schema, schema_rows(&reader)?),
            nested_rows(MetadataKind::KeyValue, key_value_rows(&reader)?),
        ]]),
    }
}

/// The scan state: the rows of the current file and the next file.
#[derive(Debug, Default)]
struct MetadataScan {
    next_file: usize,
    rows: Vec<Vec<Value>>,
    next_row: usize,
}

fn metadata_scan(
    bind_data: Option<&dyn FunctionData>,
    _: &[u64],
    state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<MetadataBindData>())
        .ok_or_else(|| Error::internal("parquet metadata scan without bind data"))?;
    if state.local.is_none() {
        state.local = Some(Box::new(MetadataScan::default()));
    }
    let scan = state
        .local
        .as_mut()
        .and_then(|local| local.downcast_mut::<MetadataScan>())
        .ok_or_else(|| Error::internal("parquet metadata scan state"))?;
    let types: Vec<LogicalType> = schema_of(data.kind).into_iter().map(|(_, ty)| ty).collect();
    let mut output: Vec<Vec<Value>> = Vec::new();
    while output.len() < STANDARD_VECTOR_SIZE {
        if scan.next_row >= scan.rows.len() {
            if !output.is_empty() {
                break;
            }
            let Some(path) = data.files.files.get(scan.next_file) else {
                break;
            };
            scan.rows = file_metadata_rows(data, path)?;
            scan.next_row = 0;
            scan.next_file += 1;
            continue;
        }
        let take = (STANDARD_VECTOR_SIZE - output.len()).min(scan.rows.len() - scan.next_row);
        output.extend(scan.rows[scan.next_row..scan.next_row + take].iter().cloned());
        scan.next_row += take;
        if data.kind == MetadataKind::Full {
            break;
        }
    }
    let count = output.len();
    let mut columns: Vec<Vector> = types
        .iter()
        .map(|ty| Vector::flat(ty.clone(), count.max(1)))
        .collect();
    for (row, values) in output.iter().enumerate() {
        for (column, value) in columns.iter_mut().zip(values) {
            column.set_value(row, value)?;
        }
    }
    *chunk = DataChunk::new(columns, count);
    Ok(count > 0)
}

/// The options of the metadata functions (`ParquetOptions(context)`).
fn context_options(
    input: &roastedduck_function::TableFunctionBindInput<'_>,
) -> Result<(ParquetOptions, Arc<CastFunctionSet>)> {
    let context = crate::scan::client_context(input)?;
    let mut options = ParquetOptions {
        binary_as_string: crate::scan::setting_bool_checked(context, "binary_as_string")?,
        geoparquet_conversion: crate::scan::setting_bool_checked(context, "enable_geoparquet_conversion")?,
        metadata_cache: if crate::scan::setting_bool_checked(context, "parquet_metadata_cache")? {
            context.function_client.object_cache()
        } else {
            None
        },
        ..ParquetOptions::default()
    };
    crate::scan::set_file_cache_options(context, &mut options)?;
    Ok((options, Arc::clone(&context.casts)))
}

fn metadata_function(name: &'static str, kind: MetadataKind, argument: LogicalType) -> TableFunction {
    let mut arguments = vec![argument];
    if kind == MetadataKind::BloomProbe {
        arguments.extend([LogicalType::VARCHAR, LogicalType::ANY]);
    }
    TableFunction::new(name, arguments)
        .with_bind(move |input| {
            let (options, casts) = context_options(input)?;
            let first = input
                .inputs
                .first()
                .ok_or_else(|| Error::internal("parquet metadata function without a file"))?;
            let mut probe = None;
            if kind == MetadataKind::BloomProbe {
                let (Some(column), Some(constant)) = (input.inputs.get(1), input.inputs.get(2)) else {
                    return Err(Error::internal("parquet_bloom_probe expects three arguments"));
                };
                if column.is_null() || constant.is_null() {
                    return Err(Error::invalid_input(
                        "Can't have NULL parameters for parquet_bloom_probe",
                    ));
                }
                probe = Some((column.to_varchar()?, constant.clone()));
            }
            let mut files = Vec::new();
            for path in parse_paths("ParquetMetadata", first)? {
                let mut expanded = glob_file_list(&path, Some("parquet"))?;
                expanded.sort();
                files.extend(expanded);
            }
            let (names, return_types) = names_types(&schema_of(kind));
            Ok(TableFunctionBindOutput {
                return_types,
                names,
                bind_data: Some(Arc::new(MetadataBindData {
                    kind,
                    files: FileList { files },
                    options,
                    casts,
                    probe,
                })),
            })
        })
        .with_scan(metadata_scan)
}

/// The metadata functions (each over a VARCHAR or a LIST(VARCHAR) of files).
pub fn metadata_functions() -> Vec<TableFunctionSet> {
    [
        ("parquet_metadata", MetadataKind::RowGroups),
        ("parquet_schema", MetadataKind::Schema),
        ("parquet_kv_metadata", MetadataKind::KeyValue),
        ("parquet_file_metadata", MetadataKind::File),
        ("parquet_bloom_probe", MetadataKind::BloomProbe),
        ("parquet_page_index", MetadataKind::PageIndex),
        ("parquet_full_metadata", MetadataKind::Full),
    ]
    .into_iter()
    .map(|(name, kind)| {
        let mut set = TableFunctionSet::new(name);
        set.add(metadata_function(name, kind, LogicalType::VARCHAR));
        set.add(metadata_function(
            name,
            kind,
            LogicalType::list(LogicalType::VARCHAR),
        ));
        set
    })
    .collect()
}
