//! `read_json`, `read_ndjson`, `read_json_auto`, `read_ndjson_auto` and the
//! `read_json_objects` family (DuckDB's `read_json.cpp` and `read_json_objects.cpp`).

use std::sync::Arc;

use roastedduck_common::Error;
use roastedduck_csv::multi_file::{file_argument_types, known_column_value, multi_file_parameters};
use roastedduck_function::{FileFilterPushdown, FunctionData, TableFunction, TableFunctionSet};
use roastedduck_types::LogicalType;

use crate::json_enums::{JsonFormat, JsonRecordType, JsonScanType};
use crate::json_multi_file_info::{JsonScanInfo, json_bind};
use crate::json_scan::{JsonScanData, json_parallel_scan, json_scan, json_virtual_columns};

fn parameters<const N: usize>(parameters: [(&str, LogicalType); N]) -> Vec<(String, LogicalType)> {
    parameters.map(|(name, ty)| (name.to_owned(), ty)).to_vec()
}

/// `JSONScan::TableFunctionDefaults`: the options of every JSON reader.
fn default_parameters() -> Vec<(String, LogicalType)> {
    parameters([
        ("maximum_object_size", LogicalType::UINTEGER),
        ("ignore_errors", LogicalType::BOOLEAN),
        ("format", LogicalType::VARCHAR),
        ("compression", LogicalType::VARCHAR),
    ])
}

/// The options of `read_json` (`GetReadJSONTableFunction`) besides the multi-file ones.
pub(crate) fn read_json_parameters() -> Vec<(String, LogicalType)> {
    let mut options = default_parameters();
    options.extend(parameters([
        ("columns", LogicalType::ANY),
        ("auto_detect", LogicalType::BOOLEAN),
        ("geojson", LogicalType::BOOLEAN),
        ("sample_size", LogicalType::BIGINT),
        ("dateformat", LogicalType::VARCHAR),
        ("date_format", LogicalType::VARCHAR),
        ("timestampformat", LogicalType::VARCHAR),
        ("timestamp_format", LogicalType::VARCHAR),
        ("records", LogicalType::ANY),
        ("array", LogicalType::BOOLEAN),
        ("maximum_sample_files", LogicalType::BIGINT),
        ("case_insensitive_keys", LogicalType::BOOLEAN),
        ("maximum_depth", LogicalType::BIGINT),
        ("field_appearance_threshold", LogicalType::DOUBLE),
        ("convert_strings_to_integers", LogicalType::BOOLEAN),
        ("map_inference_threshold", LogicalType::BIGINT),
    ]));
    options
}

/// The file filter pushdown of the JSON readers (`MultiFileComplexFilterPushdown`).
fn json_file_filter_pushdown() -> FileFilterPushdown {
    FileFilterPushdown {
        files: Arc::new(|bind_data| {
            let data = bind_data.as_any().downcast_ref::<JsonScanData>()?;
            (data.file_options.hive_partitioning || data.file_options.filename)
                .then(|| data.files.files.clone())
        }),
        known_value: Arc::new(|bind_data, path, index, ty| {
            let Some(data) = bind_data.as_any().downcast_ref::<JsonScanData>() else {
                return Ok(None);
            };
            known_column_value(&data.reader_bind, &data.casts, path, index, ty)
        }),
        with_files: Arc::new(|bind_data, keep| {
            let data = bind_data
                .as_any()
                .downcast_ref::<JsonScanData>()
                .ok_or_else(|| Error::internal("read_json file pruning without bind data"))?;
            Ok(Arc::new(data.with_files(keep)) as Arc<dyn FunctionData>)
        }),
    }
}

/// One overload of a JSON reader (`MultiFileFunction<JSONMultiFileInfo>`).
pub(crate) fn json_reader_function(
    name: &'static str,
    info: JsonScanInfo,
    argument: LogicalType,
) -> TableFunction {
    let mut function = TableFunction::new(name, vec![argument])
        .with_bind(move |input| json_bind(name, info, input))
        .with_scan(json_scan)
        .with_cardinality(|bind_data| {
            let data = bind_data?.as_any().downcast_ref::<JsonScanData>()?;
            Some(data.cardinality())
        });
    let options = if info.scan_type == JsonScanType::ReadJsonObjects {
        default_parameters()
    } else {
        read_json_parameters()
    };
    function.projection_pushdown = true;
    function.projected_output = true;
    function.empty_column = true;
    function.parallel_scan = Some(json_parallel_scan());
    if name == "read_single_json_file" {
        function.named_parameters = options;
    } else {
        function.named_parameters = multi_file_parameters();
        function.named_parameters.extend(options);
        function.get_virtual_columns = Some(Arc::new(json_virtual_columns));
        function.file_filter_pushdown = Some(json_file_filter_pushdown());
    }
    // `JSONScan::Serialize`: DuckDB cannot serialize JSON scans.
    function.serialize = Some(Arc::new(|_, _, _| {
        Err(roastedduck_common::Error::not_implemented(
            "JSONScan Serialize not implemented",
        ))
    }));
    function
}

/// `MultiFileReader::CreateFunctionSet`: the string, list and variant overloads.
fn function_set(name: &'static str, info: JsonScanInfo) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(name);
    for argument in file_argument_types() {
        set.add(json_reader_function(name, info, argument));
    }
    set
}

/// The JSON reader table functions.
pub(crate) fn read_json_functions() -> Vec<TableFunctionSet> {
    let objects = |format| JsonScanInfo {
        scan_type: JsonScanType::ReadJsonObjects,
        format,
        record_type: JsonRecordType::Records,
        auto_detect: false,
    };
    let columns = |format| JsonScanInfo {
        scan_type: JsonScanType::ReadJson,
        format,
        record_type: JsonRecordType::AutoDetect,
        auto_detect: true,
    };
    let mut single = TableFunctionSet::new("read_single_json_file");
    single.add(json_reader_function(
        "read_single_json_file",
        columns(JsonFormat::AutoDetect),
        LogicalType::ANY,
    ));
    vec![
        single,
        function_set("read_json_objects", objects(JsonFormat::AutoDetect)),
        function_set("read_ndjson_objects", objects(JsonFormat::NewlineDelimited)),
        function_set("read_json_objects_auto", objects(JsonFormat::AutoDetect)),
        function_set("read_json", columns(JsonFormat::AutoDetect)),
        function_set("read_ndjson", columns(JsonFormat::NewlineDelimited)),
        function_set("read_json_auto", columns(JsonFormat::AutoDetect)),
        function_set("read_ndjson_auto", columns(JsonFormat::NewlineDelimited)),
    ]
}
