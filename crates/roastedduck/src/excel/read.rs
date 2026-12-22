//! `read_xlsx` and `COPY ... FROM` for workbooks.

use std::io::BufReader;
use std::sync::Arc;

use roastedduck_ast::keyword::KeywordCategory;
use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format};
use roastedduck_csv::read_csv::client_context;
use roastedduck_function::cast::{BoundCastInfo, CastFunctionSet, CastParameters, ValueCast};
use roastedduck_function::copy::CopyFromBindInput;
use roastedduck_function::{
    FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet,
    TableScanState,
};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Timestamp, Value, Vector};

use super::package::{self, Entry, Package, leading_number};
use super::sheet::{
    CellPosition, CellRange, CellType, Rows, SharedStrings, SheetParser, SheetScan, for_each_shared_string,
    shared_string_error,
};
use super::xml::Xml;
use super::{EXCEL_EPOCH, SECONDS_PER_DAY};

const PARAMETERS: [(&str, LogicalType); 8] = [
    ("header", LogicalType::BOOLEAN),
    ("all_varchar", LogicalType::BOOLEAN),
    ("ignore_errors", LogicalType::BOOLEAN),
    ("range", LogicalType::VARCHAR),
    ("sheet", LogicalType::VARCHAR),
    ("stop_at_empty", LogicalType::BOOLEAN),
    ("empty_as_varchar", LogicalType::BOOLEAN),
    ("normalize_names", LogicalType::BOOLEAN),
];

/// How a sheet is read (DuckDB's `XLSXReadOptions`).
#[derive(Debug)]
struct ReadOptions {
    sheet: String,
    /// Whether the first row holds the names; found out by looking at it if not given.
    header: Option<bool>,
    all_varchar: bool,
    ignore_errors: bool,
    normalize_names: bool,
    range: Option<CellRange>,
    stop_at_empty: bool,
    /// What empty cells count as when types are determined.
    default_type: CellType,
}

impl ReadOptions {
    fn new(option: impl Fn(&str) -> Option<Value>) -> Result<Self> {
        let flag = |name| option(name).map(|value| value.as_bool().unwrap_or_default());
        let text = |name| option(name).map(|value| value.to_varchar()).transpose();
        let range = text("range")?.map(|range| CellRange::parse(&range)).transpose()?;
        Ok(Self {
            sheet: text("sheet")?.unwrap_or_default(),
            header: flag("header"),
            all_varchar: flag("all_varchar").unwrap_or_default(),
            ignore_errors: flag("ignore_errors").unwrap_or_default(),
            normalize_names: flag("normalize_names").unwrap_or_default(),
            // Empty rows within an explicit range are rows.
            stop_at_empty: flag("stop_at_empty").unwrap_or(range.is_none()),
            range,
            default_type: if flag("empty_as_varchar") == Some(true) {
                CellType::InlineString
            } else {
                CellType::Number
            },
        })
    }
}

/// How the text of the cells of a column becomes its values.
#[derive(Clone)]
enum Conversion {
    /// A `VARCHAR` column.
    Text,
    Cast(BoundCastInfo),
    /// A date, time or timestamp stored as a number of days, which the text is cast to.
    Serial(BoundCastInfo),
}

impl std::fmt::Debug for Conversion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Text => "Text",
            Self::Cast(_) => "Cast",
            Self::Serial(_) => "Serial",
        })
    }
}

impl Conversion {
    fn new(casts: &CastFunctionSet, source: CellType, target: &LogicalType) -> Result<Self> {
        let is_serial = source == CellType::Number
            && matches!(
                target.id(),
                LogicalTypeId::Date | LogicalTypeId::Time | LogicalTypeId::Timestamp
            );
        if is_serial {
            let cast = casts.get_cast_function(&LogicalType::VARCHAR, &LogicalType::DOUBLE)?;
            return Ok(Self::Serial(cast));
        }
        if target.id() == LogicalTypeId::Varchar {
            return Ok(Self::Text);
        }
        Ok(Self::Cast(
            casts.get_cast_function(&LogicalType::VARCHAR, target)?,
        ))
    }
}

/// A sheet to read (DuckDB's `XLSXReadData`).
#[derive(Debug)]
struct ReadData {
    path: ByteString,
    /// The entry of the sheet in the package.
    sheet: String,
    options: ReadOptions,
    /// The rows and columns with values.
    range: CellRange,
    names: Vec<ByteString>,
    types: Vec<LogicalType>,
    source_types: Vec<CellType>,
    conversions: Vec<Conversion>,
    /// The day that dates count from, before 1970.
    epoch: i64,
}

impl FunctionData for ReadData {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// Replaces the entities that a sheet name still has after XML parsing: workbooks may
/// escape them twice.
fn unescape(name: &str) -> String {
    name.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

impl ReadData {
    /// Finds the sheet, its columns and their types (`ReadXLSX::ResolveSheet`).
    fn new(path: &[u8], options: ReadOptions) -> Result<Self> {
        let mut package = Package::open(path)?;
        package.required_xml("[Content_Types].xml")?;
        let workbook = package::workbook(&mut package.required_xml("xl/workbook.xml")?)?;
        let relations = package::relations(&mut package.required_xml("xl/_rels/workbook.xml.rels")?)?;
        let sheets: Vec<(String, String)> = workbook
            .sheets
            .iter()
            .filter_map(|sheet| {
                let relation = relations
                    .iter()
                    .find(|relation| relation.is_worksheet() && relation.id == sheet.relation)?;
                Some((unescape(&sheet.name), relation.path()))
            })
            .collect();
        let first = sheets
            .first()
            .ok_or_else(|| Error::binder("No sheets found in xlsx file (is the file corrupt?)"))?;
        let (_, sheet) = if options.sheet.is_empty() {
            first
        } else {
            sheets
                .iter()
                .find(|(name, _)| *name == options.sheet)
                .ok_or_else(|| {
                    let name = super::write::escape(&options.sheet);
                    let names: Vec<String> = sheets.iter().map(|(name, _)| name.clone()).collect();
                    let suggestions = roastedduck_common::string_util::candidates_error_message_bytes(
                        &names,
                        name.as_bytes(),
                        b"Did you mean",
                    );
                    Error::binder(byte_format!(
                        "Sheet \"{name}\" not found in xlsx file \"{path}\"{suggestions}"
                    ))
                })?
        };
        let formats = match package.xml("xl/styles.xml")? {
            Some(mut xml) => cell_types(&package::styles(&mut xml)?),
            None => Vec::new(),
        };
        if package.index(sheet).is_none() {
            return Err(Error::binder(format!("Sheet '{sheet}' not found in xlsx file")));
        }
        let range = match options.range {
            Some(range) => range,
            None => SheetParser::new(package.required_xml(sheet)?).sniff_range()?,
        };
        let mut header = SheetParser::new(package.required_xml(sheet)?).sniff_header(
            range,
            options.header,
            options.range.is_some(),
            options.default_type,
        )?;
        resolve_shared_strings(&mut header.names, &mut package)?;
        Ok(Self {
            path: path.into(),
            sheet: sheet.clone(),
            range: header.range,
            names: header
                .names
                .iter()
                .map(|cell| cell.data.as_str().into())
                .collect(),
            types: header
                .samples
                .iter()
                .map(|cell| cell.logical_type(options.all_varchar, &formats))
                .collect::<Result<_>>()?,
            source_types: header.samples.iter().map(|cell| cell.kind).collect(),
            conversions: Vec::new(),
            epoch: if workbook.date_1904 {
                EXCEL_EPOCH - 1462
            } else {
                EXCEL_EPOCH
            },
            options,
        })
    }

    fn bind_conversions(&mut self, casts: &CastFunctionSet) -> Result<()> {
        self.conversions = self
            .source_types
            .iter()
            .zip(&self.types)
            .map(|(source, target)| Conversion::new(casts, *source, target))
            .collect::<Result<_>>()?;
        Ok(())
    }
}

/// The type that each cell style gives numbers.
fn cell_types(styles: &package::Styles) -> Vec<LogicalType> {
    let is_any_in = |code: &str, parts: &[&str]| parts.iter().any(|part| code.contains(part));
    styles
        .cell_formats
        .iter()
        .map(|&format| match format {
            14..=17 => LogicalType::DATE,
            18..=21 => LogicalType::TIME,
            22 => LogicalType::TIMESTAMP,
            // The other formats that every workbook has.
            0..=163 => LogicalType::DOUBLE,
            _ => {
                let code = styles
                    .number_formats
                    .iter()
                    .find(|(id, _)| *id == format)
                    .map_or("", |(_, code)| code);
                let has_date = is_any_in(code, &["DD", "dd", "YY", "yy"]);
                let has_time = is_any_in(code, &["h", "H"]);
                match (has_date, has_time) {
                    (true, true) => LogicalType::TIMESTAMP,
                    (true, false) => LogicalType::DATE,
                    (false, true) => LogicalType::TIME,
                    (false, false) => LogicalType::DOUBLE,
                }
            }
        })
        .collect()
}

/// Replaces the shared strings among `cells`, reading no more of the strings than needed.
fn resolve_shared_strings(cells: &mut [super::sheet::Cell], package: &mut Package) -> Result<()> {
    let mut references: Vec<(u64, usize)> = cells
        .iter()
        .enumerate()
        .filter(|(_, cell)| cell.kind == CellType::SharedString)
        .map(|(position, cell)| (leading_number(&cell.data), position))
        .collect();
    if references.is_empty() {
        return Ok(());
    }
    references.sort_unstable();
    let mut references = references.into_iter().peekable();
    let mut xml = package
        .xml("xl/sharedStrings.xml")?
        .ok_or_else(|| Error::binder("No shared strings found in xlsx file"))?;
    let mut index = 0;
    for_each_shared_string(&mut xml, |string| {
        while let Some((_, position)) = references.next_if(|(reference, _)| *reference == index) {
            string.clone_into(&mut cells[position].data);
        }
        index += 1;
        references.peek().is_some()
    })?;
    match references.next() {
        Some((index, _)) => Err(shared_string_error(&index.to_string())),
        None => Ok(()),
    }
}

fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput> {
    let path = input.inputs[0].to_varchar_bytes()?;
    let files = roastedduck_csv::multi_file::local_glob(&path)?;
    let path = files.first().ok_or_else(|| {
        Error::new_bytes(
            ErrorKind::Io,
            byte_format!("Cannot open file \"{path}\": No such file or directory"),
        )
    })?;
    let options = ReadOptions::new(|name| {
        input
            .named_parameters
            .iter()
            .find(|(parameter, _)| parameter.eq_ignore_ascii_case(name.as_bytes()))
            .map(|(_, value)| value.clone())
    })?;
    let mut data = ReadData::new(path, options)?;
    data.bind_conversions(&client_context(input)?.casts)?;
    let mut names: Vec<ByteString> = data
        .names
        .iter()
        .map(|name| {
            let name = String::from_utf8_lossy(name);
            if data.options.normalize_names {
                let keywords = [KeywordCategory::TypeFunc, KeywordCategory::Reserved];
                roastedduck_csv::sniffer::normalize_column_name(&name, &keywords).into()
            } else {
                roastedduck_csv::sniffer::trim_whitespace(&name).into()
            }
        })
        .collect();
    roastedduck_planner::deduplicate_columns(&mut names);
    Ok(TableFunctionBindOutput {
        names,
        return_types: data.types.clone(),
        bind_data: Some(Arc::new(data)),
    })
}

/// `SetBooleanValue`: an option that is on without a value.
fn boolean_option(name: &str, values: &[Value]) -> Result<Value> {
    let error = || {
        Error::binder(format!(
            "'\"{name}\"' option must be standalone or a BOOLEAN value"
        ))
    };
    match values {
        [] => Ok(Value::boolean(true)),
        [value] if value.is_null() => Err(error()),
        [value] => match value.logical_type().id() {
            LogicalTypeId::Float | LogicalTypeId::Double | LogicalTypeId::Decimal => Err(Error::binder(
                format!("'\"{name}\"' options expects a boolean value (e.g. TRUE or 1)"),
            )),
            _ => value.default_cast_as(&LogicalType::BOOLEAN),
        },
        _ => Err(error()),
    }
}

/// `SetVarcharValue`.
fn varchar_option(name: &str, values: &[Value]) -> Result<Value> {
    match values {
        [value] if *value.logical_type() == LogicalType::VARCHAR && !value.is_null() => Ok(value.clone()),
        _ => Err(Error::binder(format!(
            "'\"{name}\"' option must be a single VARCHAR value"
        ))),
    }
}

/// The bind data of `COPY ... FROM` for the columns of a table (`CopyFromBind`).
pub(super) fn bind_copy_from(
    input: &CopyFromBindInput<'_>,
    expected_names: &[ByteString],
    expected_types: &[LogicalType],
) -> Result<Arc<dyn FunctionData>> {
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("XLSX COPY requires a client context"))?;
    let mut parameters = Vec::new();
    for (name, ty) in PARAMETERS {
        // Names are those of the table.
        if name == "normalize_names" {
            continue;
        }
        if let Some(values) = input.options.get(name) {
            let value = if ty == LogicalType::BOOLEAN {
                boolean_option(name, values)?
            } else {
                varchar_option(name, values)?
            };
            parameters.push((name, value));
        }
    }
    let options = ReadOptions::new(|name| {
        parameters
            .iter()
            .find(|(parameter, _)| *parameter == name)
            .map(|(_, value)| value.clone())
    })?;
    let mut data = ReadData::new(input.file_path, options)?;
    if expected_types.len() != data.types.len() {
        let schema = |names: &[ByteString], types: &[LogicalType]| {
            let mut schema = ByteString::new();
            for (index, (name, ty)) in names.iter().zip(types).enumerate() {
                let separator = if index == 0 { "" } else { ", " };
                schema = byte_format!("{schema}{separator}{name} {ty}");
            }
            schema
        };
        let table = schema(expected_names, expected_types);
        let file = schema(&data.names, &data.types);
        return Err(Error::new_bytes(
            ErrorKind::Conversion,
            byte_format!(
                "Failed to read file(s) \"{}\" - column count mismatch: expected {} columns but found {}\n\
                 Table schema: {table}\nXLSX schema: {file}\n\nPossible solutions:\
                 \n* Manually specify which columns to insert using \"INSERT INTO tbl SELECT ... FROM read_xlsx(...)\"\
                 \n* Provide an explicit range option with the same width as the table schema using e.g.\
                 \"COPY tbl FROM ... (FORMAT 'xlsx', range 'A1:Z10')\"",
                data.path,
                expected_types.len(),
                data.types.len()
            ),
        ));
    }
    data.types = expected_types.to_vec();
    data.names = expected_names.to_vec();
    data.bind_conversions(&context.casts)?;
    Ok(Arc::new(data))
}

type Scan = SheetScan<BufReader<Entry>>;

fn open(data: &ReadData) -> Result<(Scan, u64)> {
    let mut package = Package::open(&data.path)?;
    let strings = match package.xml("xl/sharedStrings.xml")? {
        Some(mut xml) => SharedStrings::read(&mut xml)?,
        None => SharedStrings::default(),
    };
    let (entry, size) = package
        .into_entry(&data.sheet)?
        .ok_or_else(|| Error::invalid_input(format!("Sheet '{}' not found in xlsx file", data.sheet)))?;
    let parser = SheetParser::new(Xml::new(BufReader::with_capacity(package::BUFFER_SIZE, entry)));
    let scan = SheetScan::new(
        parser,
        strings,
        data.range,
        data.options.stop_at_empty,
        data.options.range.is_some(),
    );
    Ok((scan, size))
}

/// Casts column `index` of `rows` to `target`; cells that are not valid become NULL if
/// errors are ignored.
fn cast(
    data: &ReadData,
    rows: &Rows,
    index: usize,
    cast: &BoundCastInfo,
    target: LogicalType,
) -> Result<Vector> {
    let count = rows.numbers.len();
    let source = &rows.columns[index];
    let mut result = Vector::flat(target, count);
    let mut parameters = CastParameters::try_cast();
    if cast.execute(source, &mut result, count, &mut parameters)? || data.options.ignore_errors {
        return Ok(result);
    }
    // An empty string becomes NULL as well.
    let failed = (0..count)
        .find(|&row| !source.is_null(row) && result.is_null(row) && !source.string_bytes(row).is_empty());
    if let Some(row) = failed {
        let position = CellPosition {
            row: rows.numbers[row],
            column: data.range.begin.column + index,
        };
        let cell = Vector::constant(&source.get_value(row))?;
        let mut parameters = CastParameters::try_cast();
        cast.execute(
            &cell,
            &mut Vector::flat(result.logical_type().clone(), 1),
            1,
            &mut parameters,
        )?;
        return Err(Error::invalid_input(byte_format!(
            "read_xlsx: Failed to parse cell '{position}': {}",
            parameters.error_message().unwrap_or_default()
        )));
    }
    Ok(result)
}

/// The timestamp that a number of days since `epoch` days before 1970 stands for
/// (`ExcelToEpochUS`). Numbers have about microseconds of precision, so seconds that are
/// nearly whole are.
fn serial_timestamp(days: f64, epoch: i64) -> Timestamp {
    let mut seconds = days * SECONDS_PER_DAY as f64;
    if (seconds - seconds.round()).abs() < 1e-3 {
        seconds = seconds.round();
    }
    Timestamp(((seconds - (epoch * SECONDS_PER_DAY) as f64) * 1e6) as i64)
}

fn convert_serials(days: &Vector, count: usize, epoch: i64, target: &LogicalType) -> Result<Vector> {
    let mut result = Vector::flat(target.clone(), count);
    for row in 0..count {
        if days.is_null(row) {
            result.set_null(row);
            continue;
        }
        let timestamp = serial_timestamp(days.values::<f64>()[days.sel().slot(row)], epoch);
        match target.id() {
            LogicalTypeId::Date => result.values_mut::<i32>()[row] = timestamp.to_date().0,
            LogicalTypeId::Time => result.values_mut::<i64>()[row] = timestamp.try_to_time()?.0,
            _ => result.values_mut::<i64>()[row] = timestamp.0,
        }
    }
    Ok(result)
}

fn scan(
    data: Option<&dyn FunctionData>,
    _: &[u64],
    state: &mut TableScanState,
    output: &mut DataChunk,
) -> Result<bool> {
    let data = data
        .and_then(|data| data.as_any().downcast_ref::<ReadData>())
        .ok_or_else(|| Error::internal("Missing XLSX read data"))?;
    if state.local.is_none() {
        let (scan, size) = open(data)?;
        state.progress = Some((0, size));
        state.local = Some(Box::new(scan));
    }
    let scan = state
        .local
        .as_mut()
        .and_then(|scan| scan.downcast_mut::<Scan>())
        .ok_or_else(|| Error::internal("Invalid XLSX scan state"))?;
    let mut rows = scan.read()?;
    if let Some((read, _)) = &mut state.progress {
        *read = scan.position();
    }
    let count = rows.numbers.len();
    let columns = data
        .conversions
        .iter()
        .zip(&data.types)
        .enumerate()
        .map(|(index, (conversion, ty))| match conversion {
            Conversion::Text => Ok(std::mem::replace(
                &mut rows.columns[index],
                Vector::constant_null(LogicalType::VARCHAR),
            )),
            Conversion::Cast(info) => cast(data, &rows, index, info, ty.clone()),
            Conversion::Serial(info) => {
                let days = cast(data, &rows, index, info, LogicalType::DOUBLE)?;
                convert_serials(&days, count, data.epoch, ty)
            }
        })
        .collect::<Result<_>>()?;
    output.set_columns(columns, count);
    Ok(count > 0)
}

pub(super) fn function() -> TableFunction {
    let mut function = TableFunction::new("read_xlsx", vec![LogicalType::VARCHAR])
        .with_bind(bind)
        .with_scan(scan);
    function.named_parameters = PARAMETERS
        .into_iter()
        .map(|(name, ty)| (name.into(), ty))
        .collect();
    function
}

pub(super) fn table_function() -> TableFunctionSet {
    let mut functions = TableFunctionSet::new("read_xlsx");
    functions.add(function());
    functions
}
