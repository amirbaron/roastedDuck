//! `COPY ... (FORMAT json)` (DuckDB's `copy_json.cpp`): writing is a rewrite to the CSV
//! writer of one column `to_json(struct_pack(...))` per row; reading is `read_json` with
//! the table's columns.

use std::sync::Arc;

use roastedduck_ast::ParsedExpression as Expr;

use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use roastedduck_function::copy::{CopyFromBindInput, CopyPlanInput, CopyPlanRewrite};
use roastedduck_function::{CopyFunction, FunctionData};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use crate::json_enums::{JsonFormat, JsonRecordType, JsonScanType};
use crate::json_functions::read_json::json_reader_function;
use crate::json_multi_file_info::{JsonScanInfo, json_copy_from_bind};

/// The generic COPY options the rewrite passes on (`SUPPORTED_BASE_OPTIONS`).
const SUPPORTED_BASE_OPTIONS: [&str; 18] = [
    "compression",
    "encoding",
    "use_tmp_file",
    "overwrite_or_ignore",
    "overwrite",
    "append",
    "filename_pattern",
    "file_extension",
    "per_thread_output",
    "file_size_bytes",
    "partition_by",
    "return_files",
    "preserve_order",
    "return_stats",
    "write_partition_columns",
    "write_empty_file",
    "hive_file_pattern",
    "return_column_types",
];

#[derive(Clone, Copy)]
enum Format {
    Json,
    GeoJson,
    GeoJsonLines,
}

impl Format {
    fn name(self) -> &'static str {
        match self {
            Self::Json => "JSON",
            Self::GeoJson | Self::GeoJsonLines => "GEOJSON",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::GeoJson => "geojson",
            Self::GeoJsonLines => "geojsonl",
        }
    }
}

/// `ThrowJSONCopyParameterException`.
fn parameter_error(format: Format, option: &[u8]) -> Error {
    Error::binder(roastedduck_common::byte_format!(
        "COPY (FORMAT {}) parameter {} expects a single argument.",
        format.name(),
        roastedduck_types::identifier::write_quoted_bytes(option, b'"')
    ))
}

/// `ThrowJSONCopyNullException`.
fn null_error(format: Format, option: &[u8]) -> Error {
    Error::binder(roastedduck_common::byte_format!(
        "COPY (FORMAT {}) parameter {} cannot be NULL.",
        format.name(),
        roastedduck_types::identifier::write_quoted_bytes(option, b'"')
    ))
}

/// `GetSingleJSONCopyString`.
fn single_string(format: Format, option: &[u8], values: &[Value]) -> Result<String> {
    let [value] = values else {
        return Err(parameter_error(format, option));
    };
    if value.is_null() {
        return Err(null_error(format, option));
    }
    if value.logical_type().id() != LogicalTypeId::Varchar {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "COPY (FORMAT {}) parameter {} expects a VARCHAR argument, but got {}.",
            format.name(),
            roastedduck_types::identifier::write_quoted_bytes(option, b'"'),
            value.logical_type()
        )));
    }
    value.to_varchar()
}

/// `GetJSONCopyBoolean`.
fn copy_boolean(format: Format, option: &[u8], values: &[Value]) -> Result<bool> {
    use roastedduck_function::cast::ValueCast;
    if values.len() > 1 {
        return Err(Error::invalid_input(roastedduck_common::byte_format!(
            "Copy option {} did not expect a list as argument",
            roastedduck_types::identifier::write_quoted_bytes(option, b'"')
        )));
    }
    let Some(value) = values.last() else {
        return Ok(true);
    };
    if value.is_null() {
        return Err(null_error(format, option));
    }
    Ok(value.default_cast_as(&LogicalType::BOOLEAN)?.as_bool().unwrap_or(false))
}

/// The columns of a `PARTITION_BY` list in the query's order (`ParseColumnsOrdered`).
fn partition_columns(values: &[Value], names: &[roastedduck_common::ByteString]) -> Result<Vec<usize>> {
    let flattened: Vec<Value>;
    let values = if let [value] = values
        && value.logical_type().id() == LogicalTypeId::List
    {
        flattened = value.children().unwrap_or_default().to_vec();
        flattened.as_slice()
    } else {
        values
    };
    if values.len() == 1 && values[0].as_str() == Some("*") {
        return Ok((0..names.len()).collect());
    }
    if values.is_empty() {
        return Err(Error::binder(
            "\"partition_by\" expects a column list or * as parameter",
        ));
    }
    let mut result = Vec::with_capacity(values.len());
    for value in values {
        let text = value.to_varchar_bytes()?;
        let Some(index) = names.iter().position(|name| name.eq_ignore_ascii_case(&text)) else {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "\"partition_by\" expected to find {text}, but it was not found in the table"
            )));
        };
        if result.contains(&index) {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "\"partition_by\" does now allow duplicate columns (found: {text})"
            )));
        }
        result.push(index);
    }
    Ok(result)
}

/// A column formatted with `format` if it is of a date or timestamp type.
fn formatted_column(
    mut column: roastedduck_ast::ParsedExpression,
    ty: &LogicalType,
    date_format: &str,
    timestamp_format: &str,
) -> roastedduck_ast::ParsedExpression {
    let format = if !date_format.is_empty() && ty.id() == LogicalTypeId::Date {
        Some(date_format)
    } else if !timestamp_format.is_empty()
        && matches!(
            ty.id(),
            LogicalTypeId::Timestamp
                | LogicalTypeId::TimestampNs
                | LogicalTypeId::TimestampMs
                | LogicalTypeId::TimestampSec
                | LogicalTypeId::TimestampTz
                | LogicalTypeId::TimestampTzNs
        )
    {
        Some(timestamp_format)
    } else {
        None
    };
    if let Some(format) = format {
        column = roastedduck_ast::ParsedExpression::function(
            "strftime",
            vec![
                column,
                roastedduck_ast::ParsedExpression::constant(Value::varchar(format)),
            ],
        );
    }
    column
}

/// `CopyToJSONPlan` (2.0.1's `CopyToJSONPlanInternal`).
fn copy_to_json_plan(format: Format, input: &CopyPlanInput<'_>) -> Result<CopyPlanRewrite> {
    use roastedduck_function::cast::ValueCast;
    let mut date_format = String::new();
    let mut timestamp_format = String::new();
    let geojson = !matches!(format, Format::Json);
    let mut array_output = matches!(format, Format::GeoJson);
    let mut geometry = Value::null(LogicalType::VARCHAR);
    let mut id = Value::null(LogicalType::VARCHAR);
    let mut bbox = false;
    let mut partition: Vec<usize> = Vec::new();
    let mut write_partition_columns = false;
    let mut csv_options: CaseInsensitiveMap<Vec<Value>, roastedduck_common::ByteString> =
        CaseInsensitiveMap::default();
    csv_options.insert(
        "file_extension".to_owned(),
        vec![Value::varchar(format.extension())],
    );
    for (key, values) in input.options.iter() {
        let option = key.to_ascii_lowercase();
        match option.as_bytes() {
            b"dateformat" | b"date_format" => date_format = single_string(format, option.as_bytes(), values)?,
            b"timestampformat" | b"timestamp_format" => {
                timestamp_format = single_string(format, option.as_bytes(), values)?;
            }
            b"geometry_column" | b"id_column" if geojson => {
                let [value] = values.as_slice() else {
                    return Err(parameter_error(format, &option));
                };
                // An explicit NULL disables automatic selection. The internal
                // writer uses the empty string to distinguish it from omission.
                let selected = if value.is_null() {
                    Value::varchar("")
                } else {
                    Value::varchar(single_string(format, &option, values)?)
                };
                if option == "geometry_column" {
                    geometry = selected;
                } else {
                    id = selected;
                }
            }
            b"bbox" if geojson => bbox = copy_boolean(format, &option, values)?,
            b"array" => {
                if values.len() > 1 {
                    return Err(parameter_error(format, option.as_bytes()));
                }
                if values.last().is_some_and(Value::is_null) {
                    return Err(null_error(format, option.as_bytes()));
                }
                array_output = match values.last() {
                    None => true,
                    Some(value) => value
                        .default_cast_as(&LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(false),
                };
            }
            b"file_extension" => {
                let extension = single_string(format, option.as_bytes(), values)?;
                csv_options.insert("file_extension".to_owned(), vec![Value::varchar(extension)]);
            }
            b"partition_by" => {
                if values.iter().any(Value::is_null) {
                    return Err(null_error(format, option.as_bytes()));
                }
                partition = partition_columns(values, input.names)?;
                let names = partition
                    .iter()
                    .map(|&index| Value::try_varchar(&input.names[index]))
                    .collect::<Result<Vec<_>>>()?;
                csv_options.insert("partition_by".to_owned(), names);
            }
            b"write_partition_columns" => {
                write_partition_columns = copy_boolean(format, option.as_bytes(), values)?;
            }
            _ if SUPPORTED_BASE_OPTIONS
                .iter()
                .any(|key| key.as_bytes() == option.as_bytes()) =>
            {
                if values.last().is_some_and(Value::is_null) {
                    return Err(null_error(format, option.as_bytes()));
                }
                csv_options.insert(key.to_owned(), values.clone());
            }
            _ => {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Unknown option for COPY ... TO ... (FORMAT {}): {option}.",
                    format.name()
                )));
            }
        }
    }
    if array_output {
        let (prefix, suffix) = if geojson {
            ("{\"type\":\"FeatureCollection\",\"features\":[\n\t", "\n]}\n")
        } else {
            ("[\n\t", "\n]\n")
        };
        csv_options.insert("prefix".to_owned(), vec![Value::varchar(prefix)]);
        csv_options.insert("suffix".to_owned(), vec![Value::varchar(suffix)]);
        csv_options.insert("new_line".to_owned(), vec![Value::varchar(",\n\t")]);
    }
    if !write_partition_columns && !partition.is_empty() && partition.len() == input.names.len() {
        return Err(Error::not_implemented(
            "No column to write as all columns are specified as partition columns. WRITE_PARTITION_COLUMNS option can be used to write partition columns.",
        ));
    }
    // The same positional/strftime/struct_pack/to_json tree as C++'s generated SQL; the
    // partition columns stay columns of their own for the CSV writer to partition on.
    let mut fields = Vec::with_capacity(input.types.len());
    for (index, (ty, name)) in input.types.iter().zip(input.names).enumerate() {
        if !write_partition_columns && partition.contains(&index) {
            continue;
        }
        let column = roastedduck_parser::build::positional_reference((index + 1) as u64);
        let mut column = formatted_column(column, ty, &date_format, &timestamp_format);
        column.alias.clone_from(name);
        fields.push(column);
    }
    let payload = Expr::function("struct_pack", fields);
    let mut select_list = vec![if geojson {
        Expr::function(
            super::json_create::feature::NAME,
            vec![
                payload,
                Expr::constant(Value::varchar(date_format.as_str())),
                Expr::constant(Value::varchar(timestamp_format.as_str())),
                Expr::constant(geometry),
                Expr::constant(id),
                Expr::constant(Value::boolean(bbox)),
            ],
        )
    } else {
        Expr::function("to_json", vec![payload])
    }];
    for &index in &partition {
        let column = roastedduck_parser::build::positional_reference((index + 1) as u64);
        let mut column = formatted_column(column, &input.types[index], &date_format, &timestamp_format);
        column.alias.clone_from(&input.names[index]);
        select_list.push(column);
    }
    csv_options.insert("quote".to_owned(), vec![Value::varchar("")]);
    csv_options.insert("escape".to_owned(), vec![Value::varchar("")]);
    csv_options.insert("delimiter".to_owned(), vec![Value::varchar("\n")]);
    csv_options.insert("header".to_owned(), vec![Value::integer(0)]);
    Ok(CopyPlanRewrite {
        format: "csv".into(),
        options: csv_options,
        select_list,
        payload_writer: (!geojson && (!date_format.is_empty() || !timestamp_format.is_empty())).then(|| (
            super::json_create::formats::writer(),
            vec![Value::varchar(date_format),Value::varchar(timestamp_format)]
        )),
    })
}

/// `MultiFileBindCopy` for `COPY ... FROM ... (FORMAT json)`.
fn copy_from_json_bind(
    format: Format,
    input: &CopyFromBindInput<'_>,
    names: &[roastedduck_common::ByteString],
    types: &[LogicalType],
) -> Result<Arc<dyn FunctionData>> {
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<roastedduck_planner::ClientContext>())
        .ok_or_else(|| Error::internal("COPY FROM json without a client context"))?;
    Ok(Arc::new(json_copy_from_bind(
        !matches!(format, Format::Json),
        context,
        input.file_path,
        input.options,
        names,
        types,
    )?))
}

/// The `json`, `ndjson` and `jsonl` copy functions (`JSONFunctions::GetJSONCopyFunction`).
pub(crate) fn json_copy_functions() -> Vec<CopyFunction> {
    let info = JsonScanInfo {
        scan_type: JsonScanType::ReadJson,
        format: JsonFormat::AutoDetect,
        record_type: JsonRecordType::Records,
        auto_detect: false,
    };
    ["json", "ndjson", "jsonl", "geojson", "geojsonl"]
        .into_iter()
        .map(|name| {
            let mut function = CopyFunction::new(name);
            name.clone_into(&mut function.extension);
            let format = match name {
                "geojson" => Format::GeoJson,
                "geojsonl" => Format::GeoJsonLines,
                _ => Format::Json,
            };
            function.plan = Some(Arc::new(move |input| copy_to_json_plan(format, input)));
            function.copy_from_bind = Some(Arc::new(move |input,names,types| copy_from_json_bind(format,input,names,types)));
            function.copy_from_function = Some(json_reader_function("read_json", info, LogicalType::VARCHAR));
            function
        })
        .collect()
}
