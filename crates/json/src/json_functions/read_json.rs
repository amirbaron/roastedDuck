//! `read_json`, `read_ndjson`, `read_json_auto`, `read_ndjson_auto` and the
//! `read_json_objects` family (DuckDB's `read_json.cpp` and `read_json_objects.cpp`).

use std::sync::Arc;

use roastedduck_common::Error;
use roastedduck_csv::multi_file::{known_column_value, multi_file_parameters};
use roastedduck_function::{FileFilterPushdown, FunctionData, TableFunction, TableFunctionSet};
use roastedduck_types::LogicalType;

use crate::json_enums::{JsonFormat, JsonRecordType, JsonScanType};
use crate::json_multi_file_info::{JsonScanInfo, json_bind};
use crate::json_scan::{JsonScanData, json_parallel_scan, json_scan, json_virtual_columns};

/// `JSONScan::TableFunctionDefaults`: the parameters of every JSON reader.
fn default_parameters() -> Vec<(String, LogicalType)> {
    // The multi-file parameters come first (`MultiFileFunction`).
    let mut parameters = multi_file_parameters();
    parameters.extend(
        [
            ("file_row_number", LogicalType::BOOLEAN),
            ("maximum_object_size", LogicalType::UINTEGER),
            ("ignore_errors", LogicalType::BOOLEAN),
            ("format", LogicalType::VARCHAR),
            ("compression", LogicalType::VARCHAR),
        ]
        .into_iter()
        .map(|(name, ty)| (name.to_owned(), ty)),
    );
    parameters
}

/// The parameters of `read_json` (`GetReadJSONTableFunction` + `CreateJSONFunctionInfo`).
pub(crate) fn read_json_parameters() -> Vec<(String, LogicalType)> {
    let mut parameters = default_parameters();
    parameters.extend(
        [
            ("schema", LogicalType::ANY),
            ("geojson", LogicalType::BOOLEAN),
            ("case_insensitive_keys", LogicalType::BOOLEAN),
            ("columns", LogicalType::ANY),
            ("auto_detect", LogicalType::BOOLEAN),
            ("sample_size", LogicalType::BIGINT),
            ("dateformat", LogicalType::VARCHAR),
            ("date_format", LogicalType::VARCHAR),
            ("timestampformat", LogicalType::VARCHAR),
            ("timestamp_format", LogicalType::VARCHAR),
            ("records", LogicalType::ANY),
            ("array", LogicalType::BOOLEAN),
            ("maximum_sample_files", LogicalType::BIGINT),
            ("maximum_depth", LogicalType::BIGINT),
            ("field_appearance_threshold", LogicalType::DOUBLE),
            ("convert_strings_to_integers", LogicalType::BOOLEAN),
            ("map_inference_threshold", LogicalType::BIGINT),
        ]
        .into_iter()
        .map(|(name, ty)| (name.to_owned(), ty)),
    );
    parameters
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
    function.named_parameters = if info.scan_type == JsonScanType::ReadJsonObjects {
        default_parameters()
    } else {
        read_json_parameters()
    };
    function.projection_pushdown = true;
    function.projected_output = true;
    function.empty_column = true;
    function.parallel_scan = Some(json_parallel_scan());
    if name == "read_single_json_file" {
        function.positional_only_names = &["file"];
        let multi = multi_file_parameters();
        function.named_parameters.retain(|(key,_)| !matches!(key.as_str(),"maximum_sample_files"|"schema"|"file_row_number")
            && !multi.iter().any(|(name,_)| name==key));
    } else {
        function.positional_only_names =
            if function.arguments[0].id() == roastedduck_types::LogicalTypeId::List {
                &["paths"]
            } else {
                &["path"]
            };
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
    set.add(json_reader_function(name, info, LogicalType::VARCHAR));
    set.add(json_reader_function(
        name,
        info,
        LogicalType::list(LogicalType::ANY),
    ));
    set.add(json_reader_function(name, info, LogicalType::variant()));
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
