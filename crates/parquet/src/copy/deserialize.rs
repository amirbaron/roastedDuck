//! Counterpart of `ParquetCopyDeserialize`. The writer's bound column layout,
//! field IDs and statistics may have changed since the COPY was bound.
use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result};
use roastedduck_function::FunctionData;
use roastedduck_serde::{Deserializer, OptionalIdx};
use roastedduck_types::{LogicalType, LogicalTypeId};

use super::{CompressionCodec, FieldId, ParquetVersion, ParquetWriteBindData, WriterOptions, client_context};
use crate::geo::GeoParquetVersion;
use crate::writer::TimestampIsAdjustedToUtc;

type Input<'a> = &'a mut (dyn Deserializer + 'a);

fn map<T>(
    d: Input<'_>,
    tag: &'static str,
    mut read: impl FnMut(Input<'_>) -> Result<T>,
) -> Result<Vec<(ByteString, T)>> {
    let mut result = Vec::new();
    let present = d.on_optional_property_begin(100, tag)?;
    if present {
        d.read_list(|d, _| {
            d.on_object_begin()?;
            let key = d.read_property(0, "key")?;
            let value = d.read_object_property(1, "value", &mut read)?;
            d.on_object_end()?;
            result.push((key, value));
            Ok(())
        })?;
    }
    d.on_optional_property_end(present)?;
    Ok(result)
}

fn field_ids(d: Input<'_>) -> Result<CaseInsensitiveMap<FieldId, ByteString>> {
    let mut ids = CaseInsensitiveMap::default();
    for (name, value) in map(d, "ids", |d| {
        let set: bool = d.read_property_with_default(100, "set")?;
        let id = d.read_property_with_default(101, "field_id")?;
        let children = d.read_object_property(102, "child_field_ids", field_ids)?;
        Ok(FieldId {
            field_id: set.then_some(id),
            children,
        })
    })? {
        if ids.insert(name, value).is_some() {
            return Err(Error::serialization("Duplicate Parquet field ID name"));
        }
    }
    Ok(ids)
}

fn shredding_type(d: Input<'_>) -> Result<(LogicalType, Vec<(ByteString, LogicalType)>)> {
    let set: bool = d.read_property_with_default(100, "set")?;
    let ty: LogicalType = d.read_property(101, "type")?;
    let children = d.read_object_property(102, "children", |d| {
        map(d, "types", |d| {
            let (child, _) = shredding_type(d)?;
            Ok(child)
        })
    })?;
    if set != (ty.id() != LogicalTypeId::Invalid) {
        return Err(Error::serialization("Inconsistent Parquet shredding type"));
    }
    let ty = if ty.id() == LogicalTypeId::Any {
        LogicalType::variant()
    } else {
        ty
    };
    Ok((ty, children))
}

pub(super) fn parquet_copy(d: Input<'_>, binder: &dyn Any) -> Result<Arc<dyn FunctionData>> {
    let context = client_context(Some(binder))?;
    let mut options = WriterOptions {
        geoparquet_conversion: crate::scan::setting_bool(context, "enable_geoparquet_conversion"),
        ..WriterOptions::default()
    };
    let types: Vec<LogicalType> = d.read_property(100, "sql_types")?;
    let names: Vec<ByteString> = d.read_property(101, "column_names")?;
    if types.len() != names.len() {
        return Err(Error::serialization("Mismatched Parquet writer columns"));
    }
    let codec: String = d.read_property(102, "codec")?;
    options.codec = [
        CompressionCodec::UNCOMPRESSED,
        CompressionCodec::SNAPPY,
        CompressionCodec::GZIP,
        CompressionCodec::ZSTD,
        CompressionCodec::BROTLI,
        CompressionCodec::LZ4_RAW,
    ]
    .into_iter()
    .find(|c| c.name() == Some(codec.as_str()))
    .ok_or_else(|| Error::serialization("Unknown Parquet compression codec"))?;
    d.read_deleted_property::<u64>(103, "row_group_size")?;
    d.read_deleted_property::<u64>(104, "row_group_size_bytes")?;
    d.read_list_property(105, "kv_metadata", |d, _| {
        d.on_object_begin()?;
        let key = d.read_property(0, "first")?;
        let bytes: ByteString = d.read_property(1, "second")?;
        d.on_object_end()?;
        options.kv_metadata.push((key, bytes.as_bytes().to_vec()));
        Ok(())
    })?;
    options.field_ids = d.read_object_property(106, "field_ids", field_ids)?;
    if d.can_deserialize_property(107, "encryption_config")? {
        options.encryption = Some(d.read_object_property(
            107,
            "encryption_config",
            crate::crypto::deserialize_encryption_config,
        )?);
    }
    d.read_deleted_property::<f64>(108, "dictionary_compression_ratio_threshold")?;
    if let Some(level) = d
        .read_property_with_explicit_default(109, "compression_level", OptionalIdx(None))?
        .0
    {
        options.compression_level = if level > i64::MAX as u64 {
            -((u64::MAX - level) as i64)
        } else {
            level as i64
        };
    }
    d.read_deleted_property::<u64>(110, "row_groups_per_file")?;
    options.dictionary_size_limit = d
        .read_property_with_explicit_default(112, "dictionary_size_limit", OptionalIdx(None))?
        .0
        .map(|v| v as usize);
    options.bloom_filter_false_positive_ratio = d.read_property_with_explicit_default(
        113,
        "bloom_filter_false_positive_ratio",
        options.bloom_filter_false_positive_ratio,
    )?;
    if let Some(v) = d.read_optional::<String>(114, "parquet_version")? {
        options.version = match v.as_str() {
            "V1" => ParquetVersion::V1,
            "V2" => ParquetVersion::V2,
            _ => return Err(Error::serialization("Unknown Parquet version")),
        };
    }
    options.string_dictionary_page_size_limit = d.read_property_with_explicit_default(
        115,
        "string_dictionary_page_size_limit",
        options.string_dictionary_page_size_limit as u64,
    )? as usize;
    if let Some(v) = d.read_optional::<String>(116, "geoparquet_version")? {
        options.geoparquet_version = match v.as_str() {
            "V1" => GeoParquetVersion::V1,
            "V2" => GeoParquetVersion::V2,
            "BOTH" => GeoParquetVersion::Both,
            "NONE" => GeoParquetVersion::None,
            _ => return Err(Error::serialization("Unknown GeoParquet version")),
        };
    }
    if d.can_deserialize_property(117, "shredding_types")? {
        options.shredding = d.read_object_property(117, "shredding_types", shredding_type)?.1;
    }
    if let Some(v) = d.read_optional::<String>(118, "timestamp_is_adjusted_to_utc")? {
        options.timestamp_is_adjusted_to_utc = match v.as_str() {
            "AUTO" => TimestampIsAdjustedToUtc::Auto,
            "TRUE" => TimestampIsAdjustedToUtc::AlwaysTrue,
            "FALSE" => TimestampIsAdjustedToUtc::AlwaysFalse,
            _ => return Err(Error::serialization("Unknown Parquet timestamp UTC setting")),
        };
    }
    options.write_timestamp_as_int96 = d.read_property_with_default(119, "write_timestamp_as_int96")?;
    options.not_null_columns = d.read_property_with_default(120, "not_null_columns")?;
    let data_page_size_limit: u64 = d.read_property_with_default(121, "data_page_size_limit")?;
    options.write_page_index = d.read_property_with_default(122, "write_page_index")?;
    options.data_page_size_limit = match data_page_size_limit {
        0 if options.write_page_index => crate::writer::DEFAULT_DATA_PAGE_SIZE_LIMIT,
        0 => crate::writer::MAX_UNCOMPRESSED_PAGE_SIZE,
        value => value as usize,
    };
    Ok(Arc::new(ParquetWriteBindData {
        names,
        types,
        options,
        data_page_size_limit,
    }))
}
