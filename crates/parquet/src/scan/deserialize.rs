//! Bound Parquet scans. Retain the optimizer's file list, including when it
//! pruned every file. Re-expanding the original glob could bring back files.
use std::any::Any;
use std::sync::{Arc, Mutex};

use roastedduck_common::{ByteString, Error, Result};
use roastedduck_csv::multi_file::bind_column_statistics;
use roastedduck_function::TableFunctionBindOutput;
use roastedduck_planner::ClientContext;
use roastedduck_serde::{Deserializer, Serializer};
use roastedduck_types::{LogicalType, Value};

use super::{
    FileList, MultiFileBindData, MultiFileOptions, ParquetBindData, ParquetColumnDefinition, ParquetOptions,
    bind_files_with_client, set_file_cache_options, setting_bool_checked,
};
use crate::schema::{Int96As, PrefetchStrategy, Utf8Validation};

/// The three options have stable u8 discriminants. JSON carries their names.
struct OptionValue(&'static str, u8);
impl roastedduck_serde::Serialize for OptionValue {
    fn serialize(&self, s: &mut dyn Serializer) -> Result<()> {
        roastedduck_serde::write_enum(s, self.0, |s| s.write_u8(self.1));
        Ok(())
    }
}

pub(super) fn write_reader_options(s: &mut dyn Serializer, options: &ParquetOptions) -> Result<()> {
    let prefetch = match options.prefetch_strategy {
        PrefetchStrategy::Auto => OptionValue("AUTO", 0),
        PrefetchStrategy::WholeGroup => OptionValue("WHOLE_GROUP", 1),
    };
    let validation = match options.utf8_validation {
        Utf8Validation::Strict => OptionValue("STRICT_UTF8", 1),
        Utf8Validation::Replace => OptionValue("REPLACE_UTF8", 2),
        Utf8Validation::Ignore => OptionValue("IGNORE_UTF8", 3),
    };
    let int96 = match options.int96_as {
        Int96As::Timestamp => OptionValue("TIMESTAMP", 0),
        Int96As::TimestampNs => OptionValue("TIMESTAMP_NS", 1),
        Int96As::Struct => OptionValue("STRUCT", 2),
    };
    s.write_optional(108, "prefetch_strategy", prefetch.1 == 0, &prefetch)?;
    s.write_optional(109, "utf8_validation", validation.1 == 1, &validation)?;
    s.write_optional(110, "int96_as", int96.1 == 0, &int96)
}

fn files(d: &mut dyn Deserializer) -> Result<MultiFileOptions> {
    let filename = d.read_property_with_default(100, "filename")?;
    let hive_partitioning = d.read_property_with_default(101, "hive_partitioning")?;
    let auto_detect_hive_partitioning = d.read_property_with_default(102, "auto_detect_hive_partitioning")?;
    let union_by_name = d.read_property_with_default(103, "union_by_name")?;
    let hive_types_autocast = d.read_property_with_default(104, "hive_types_autocast")?;
    let mut hive_types_schema = Vec::new();
    if d.can_deserialize_property(105, "hive_types_schema")? {
        d.read_list_property(105, "hive_types_schema", |d, _| {
            d.on_object_begin()?;
            hive_types_schema.push((d.read_property(0, "key")?, d.read_property(1, "value")?));
            d.on_object_end()
        })?;
    }
    Ok(MultiFileOptions {
        schema: Vec::new(),
        filename,
        hive_partitioning,
        auto_detect_hive_partitioning,
        union_by_name,
        hive_types_autocast,
        hive_types_schema,
        filename_column: d.read_property_with_explicit_default(106, "filename_column", "filename".into())?,
        allow_empty: d.read_property_with_default(107, "allow_empty")?,
        column_statistics: d.read_property_with_explicit_default(
            112,
            "column_statistics",
            Value::default(),
        )?,
    })
}

fn read_options(d: &mut dyn Deserializer, ctx: &ClientContext) -> Result<(MultiFileOptions, ParquetOptions)> {
    let mut options = ParquetOptions {
        binary_as_string: d.read_property_with_default(100, "binary_as_string")?,
        file_row_number: d.read_property_with_default(101, "file_row_number")?,
        geoparquet_conversion: setting_bool_checked(ctx, "enable_geoparquet_conversion")?,
        metadata_cache: if setting_bool_checked(ctx, "parquet_metadata_cache")? {
            ctx.function_client.object_cache()
        } else {
            None
        },
        ..ParquetOptions::default()
    };
    set_file_cache_options(ctx, &mut options)?;
    let file_options = d.read_object_property(102, "file_options", files)?;
    if d.can_deserialize_property(103, "schema")? {
        d.read_list_property(103, "schema", |d, _| {
            d.on_object_begin()?;
            let field_id = d.read_optional::<i32>(100, "field_id")?;
            options.schema.push(ParquetColumnDefinition {
                children: Vec::new(),
                name: d.read_property_with_default(101, "name")?,
                logical_type: d.read_property(103, "type")?,
                default_value: d.read_property(104, "default_value")?,
                identifier: d.read_property_with_explicit_default(
                    105,
                    "identifier",
                    field_id.map_or_else(|| Value::null(LogicalType::SQLNULL), Value::integer),
                )?,
            });
            d.on_object_end()
        })?;
    }
    if d.can_deserialize_property(104, "encryption_config")? {
        options.encryption = Some(d.read_object_property(
            104,
            "encryption_config",
            crate::crypto::deserialize_encryption_config,
        )?);
    }
    d.read_deleted_property::<bool>(105, "debug_use_openssl")?;
    options.explicit_cardinality = d.read_property_with_default(106, "explicit_cardinality")?;
    options.can_have_nan = d.read_property_with_default(107, "can_have_nan")?;
    options.prefetch_strategy = match d.read_property_with_default::<u8>(108, "prefetch_strategy")? {
        0 => PrefetchStrategy::Auto,
        1 => PrefetchStrategy::WholeGroup,
        _ => return Err(Error::serialization("Invalid prefetch strategy")),
    };
    options.utf8_validation = match d.read_property_with_explicit_default(109, "utf8_validation", 1_u8)? {
        1 => Utf8Validation::Strict,
        2 => Utf8Validation::Replace,
        3 => Utf8Validation::Ignore,
        _ => return Err(Error::serialization("Invalid UTF-8 validation option")),
    };
    options.int96_as = match d.read_property_with_default::<u8>(110, "int96_as")? {
        0 => Int96As::Timestamp,
        1 => Int96As::TimestampNs,
        2 => Int96As::Struct,
        _ => return Err(Error::serialization("Invalid INT96 interpretation")),
    };
    Ok((file_options, options))
}

pub(super) fn scan(d: &mut dyn Deserializer, binder: &dyn Any) -> Result<TableFunctionBindOutput> {
    let context = binder
        .downcast_ref::<ClientContext>()
        .ok_or_else(|| Error::serialization("Missing Parquet scan context"))?;
    let files = FileList {
        files: d.read_property(100, "files")?,
    };
    let types: Vec<LogicalType> = d.read_property(101, "types")?;
    let names: Vec<ByteString> = d.read_property(102, "names")?;
    let (file_options, options) =
        d.read_object_property(103, "parquet_options", |d| read_options(d, context))?;
    let table_columns = d.read_property_with_default(104, "table_columns")?;
    if types.len() != names.len() {
        return Err(Error::serialization("Invalid serialized Parquet schema"));
    }
    let mut data = if files.files.is_empty() {
        ParquetBindData {
            files,
            hints: Vec::new(),
            byte_lengths: Vec::new(),
            supplied_stats: Arc::new(bind_column_statistics(
                &names,
                &types,
                &file_options.column_statistics,
                &context.casts,
            )?),
            file_options,
            options,
            names: names.clone(),
            types: types.clone(),
            display_paths: None,
            reader_bind: MultiFileBindData::default(),
            file_row_number_idx: None,
            initial_reader: Mutex::new(None),
            union_readers: Vec::new(),
            casts: context.casts.clone(),
            client: context.function_client.clone(),
            table_columns: Vec::new(),
            filters: None,
            initial_file_cardinality: 0,
        }
    } else {
        bind_files_with_client(
            &context.casts,
            &context.function_client,
            files,
            file_options,
            &options,
        )?
    };
    if data.types != types || data.names != names {
        return Err(Error::serialization(
            "Schema changed during Parquet deserialization",
        ));
    }
    data.table_columns = table_columns;
    Ok(TableFunctionBindOutput {
        return_types: types,
        names,
        bind_data: Some(Arc::new(data)),
    })
}
