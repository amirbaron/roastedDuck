//! COPY ... TO. Format-specific state belongs to the registered copy function.
use roastedduck_ast::{ParseInfo, SchemaKey};
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_function::copy::CopyFunctionBindInput;

use super::{
    ByteString, Error, Input, LogicalKind, LogicalType, OptionalIdx, PlanReader, Result, items, object,
    optional, pointer,
};
use crate::operator::{
    CopyFunctionReturnType as Return, CopyOverwriteMode, FileNameSegment, FilenamePattern, LogicalCopyToFile,
};
use crate::{CopyFunctionReturnType as Encoded, FileNameSegmentType, PreserveOrderType};

fn pattern(d: Input<'_>) -> Result<FilenamePattern> {
    let base: ByteString = d.read_property_with_default(200, "base")?;
    let pos = d.read_property_with_default::<u64>(201, "pos")? as usize;
    let uuid = d.read_property_with_default(202, "uuid")?;
    let mut segments = items(d, 203, "segments", |d| {
        object(d, |d| {
            let kind = d.read_property(200, "type")?;
            let data = d.read_property_with_default(201, "data")?;
            Ok(match kind {
                FileNameSegmentType::Literal => FileNameSegment::Literal(data),
                FileNameSegmentType::Offset => FileNameSegment::Offset,
                FileNameSegmentType::UuidV4 => FileNameSegment::UuidV4,
                FileNameSegmentType::UuidV7 => FileNameSegment::UuidV7,
            })
        })
    })?;
    if segments.is_empty() {
        // One offset or UUIDv4 is stored as a byte position in a literal.
        if pos > base.len() {
            return Err(Error::serialization("Invalid filename pattern position"));
        }
        let (before, after) = base.as_bytes().split_at(pos);
        if !before.is_empty() {
            segments.push(FileNameSegment::Literal(before.into()));
        }
        segments.push(if uuid {
            FileNameSegment::UuidV4
        } else {
            FileNameSegment::Offset
        });
        if !after.is_empty() {
            segments.push(FileNameSegment::Literal(after.into()));
        }
    }
    Ok(FilenamePattern { segments })
}

impl PlanReader<'_> {
    pub(super) fn export(&self, d: Input<'_>) -> Result<LogicalKind> {
        let ctx = self
            .context
            .ok_or_else(|| Error::not_implemented("A catalog is required for EXPORT"))?;
        let ParseInfo::Copy(info) = d.read_property(200, "copy_info")? else {
            return Err(Error::serialization("Expected EXPORT copy information"));
        };
        let ParseInfo::BoundExportData(export) = d.read_property(201, "exported_tables")? else {
            return Err(Error::serialization("Expected exported table data"));
        };
        let found = ctx
            .get_entry(
                "system",
                &SchemaKey::main(),
                CatalogType::CopyFunction,
                &info.format,
                true,
            )?
            .ok_or_else(|| Error::serialization("Missing EXPORT function"))?;
        let EntryKind::CopyFunction(function) = &found.entry.kind else {
            return Err(Error::serialization("Expected an EXPORT copy function"));
        };
        let tables: Vec<_> = export.data.into_iter().map(|t| t.table_data).collect();
        let catalog = tables
            .first()
            .map(|table| table.database_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| ctx.default_catalog());
        Ok(LogicalKind::Export(Box::new(crate::operator::LogicalExport {
            function: (**function).clone(),
            file_path: info.file_path.clone(),
            format: info.format.clone(),
            options: info
                .options
                .iter()
                .map(|(key, values)| (key.to_owned(), values.clone()))
                .collect(),
            copy_info: *info,
            catalog,
            tables,
        })))
    }

    pub(super) fn copy_to_file(&self, d: Input<'_>) -> Result<LogicalKind> {
        let context = self
            .context
            .ok_or_else(|| Error::not_implemented("A catalog is required for COPY"))?;
        let file_path = d.read_property(200, "file_path")?;
        let use_tmp_file = d.read_property(201, "use_tmp_file")?;
        let filename_pattern = d.read_object_property(202, "filename_pattern", pattern)?;
        let overwrite_mode = match d.read_property(203, "overwrite_or_ignore")? {
            crate::CopyOverwriteMode::CopyErrorOnConflict => CopyOverwriteMode::ErrorOnConflict,
            crate::CopyOverwriteMode::CopyOverwrite => CopyOverwriteMode::Overwrite,
            crate::CopyOverwriteMode::CopyOverwriteOrIgnore => CopyOverwriteMode::OverwriteOrIgnore,
            crate::CopyOverwriteMode::CopyAppend => CopyOverwriteMode::Append,
        };
        let per_thread_output = d.read_property(204, "per_thread_output")?;
        let partition_output = d.read_property(205, "partition_output")?;
        let partition_columns: Vec<usize> = d
            .read_property::<Vec<u64>>(206, "partition_columns")?
            .into_iter()
            .map(|n| n as usize)
            .collect();
        let names: Vec<ByteString> = d.read_property(207, "names")?;
        let expected_types: Vec<LogicalType> = d.read_property(208, "expected_types")?;
        if names.len() != expected_types.len() || partition_columns.iter().any(|&i| i >= names.len()) {
            return Err(Error::serialization("Invalid COPY column layout"));
        }
        let ParseInfo::Copy(copy_info) = d.read_property(209, "copy_info")? else {
            return Err(Error::serialization("Expected COPY metadata"));
        };
        let name: ByteString = d.read_property(210, "function_name")?;
        let entry = context
            .get_entry(
                "system",
                &SchemaKey::main(),
                CatalogType::CopyFunction,
                &name,
                true,
            )?
            .ok_or_else(|| Error::serialization("Missing COPY function"))?;
        let EntryKind::CopyFunction(function) = &entry.entry.kind else {
            return Err(Error::serialization("Expected COPY function"));
        };
        let data = if d.read_property(211, "function_has_serialize")? {
            let decode = function.deserialize.ok_or_else(|| {
                Error::not_implemented(roastedduck_common::byte_format!(
                    "Binary COPY bind data for {name}"
                ))
            })?;
            Some(d.read_object_property(212, "function_data", |d| decode(d, context))?)
        } else {
            None
        };
        let file_extension: String = d.read_property(213, "file_extension")?;
        let rotate = d.read_property(214, "rotate")?;
        let return_type = match d.read_property(215, "return_type")? {
            Encoded::ChangedRows => Return::ChangedRows,
            Encoded::ChangedRowsAndFileList => Return::ChangedRowsAndFileList,
            Encoded::WrittenFileStatistics => Return::WrittenFileStatistics,
            Encoded::ChangedRowsAndColumnTypes => Return::ChangedRowsAndColumnTypes,
            Encoded::ChangedRowsAndFileListAndColumnTypes => Return::ChangedRowsAndFileListAndColumnTypes,
            Encoded::WrittenFileStatisticsAndColumnTypes => Return::WrittenFileStatisticsAndColumnTypes,
        };
        let write_partition_columns =
            d.read_property_with_explicit_default(216, "write_partition_columns", true)?;
        let write_empty_file = d.read_property_with_explicit_default(217, "write_empty_file", true)?;
        let preserve_order = match d.read_property_with_explicit_default(
            218,
            "preserve_order",
            PreserveOrderType::Automatic,
        )? {
            PreserveOrderType::Automatic => None,
            PreserveOrderType::PreserveOrder => Some(true),
            PreserveOrderType::DontPreserveOrder => Some(false),
        };
        let hive_file_pattern = d.read_property_with_explicit_default(219, "hive_file_pattern", true)?;
        let file_size_bytes = d
            .read_property_with_explicit_default(220, "file_size_bytes", OptionalIdx(None))?
            .0;
        let batch_size = d
            .read_property_with_explicit_default(221, "batch_size", OptionalIdx(None))?
            .0;
        let batch_size_bytes = d
            .read_property_with_explicit_default(222, "batch_size_bytes", OptionalIdx(None))?
            .0;
        let batches_per_file = d
            .read_property_with_explicit_default(223, "batches_per_file", OptionalIdx(None))?
            .0;
        let order_columns = self.orders(d, 224)?;
        let table_index = d.read_property_with_default(225, "table_index")?;
        let partition_path_expression = optional(d, 226, "partition_path_expression", |d| {
            pointer(d, |d| self.expression(d))
        })?;
        let query_names = d.read_property_with_default(227, "query_names")?;
        let query_types = d.read_property_with_default(228, "query_types")?;
        let bind_data = if let Some(data) = data {
            data
        } else {
            let bind = function
                .copy_to_bind
                .as_ref()
                .ok_or_else(|| Error::serialization("Missing COPY TO bind callback"))?;
            let mut input = CopyFunctionBindInput {
                options: &copy_info.options,
                file_path: &copy_info.file_path,
                format: &copy_info.format,
                file_extension: file_extension.clone(),
                binder: Some(context),
            };
            bind(
                &mut input,
                &LogicalCopyToFile::without_partitions(&names, &partition_columns, write_partition_columns),
                &LogicalCopyToFile::without_partitions(
                    &expected_types,
                    &partition_columns,
                    write_partition_columns,
                ),
            )?
        };
        Ok(LogicalKind::CopyToFile(Box::new(LogicalCopyToFile {
            table_index,
            function: (**function).clone(),
            bind_data,
            file_path,
            use_tmp_file,
            overwrite_mode,
            filename_pattern,
            file_extension,
            per_thread_output,
            file_size_bytes,
            batch_size,
            batch_size_bytes,
            batches_per_file,
            rotate,
            partition_output,
            write_partition_columns,
            partition_columns,
            order_columns,
            partition_path_expression,
            write_empty_file,
            hive_file_pattern,
            preserve_order,
            return_type,
            query_names,
            query_types,
            names,
            expected_types,
            copy_info,
        })))
    }
}
