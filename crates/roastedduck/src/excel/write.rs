//! `COPY ... TO` for workbooks.

use std::io::{BufWriter, Write};
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_function::cast::{BoundCastInfo, CastFunctionSet, CastParameters, ValueCast};
use roastedduck_function::copy::{CopyFunctionBindInput, CopyFunctionExecutionMode, CopyGlobalState};
use roastedduck_function::file_system;
use roastedduck_function::registered_files::{self, ExistingFile, Output};
use roastedduck_function::{CopyFunction, FunctionData};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, NativeType, Value, Vector};
use zip::write::{SimpleFileOptions, StreamWriter};
use zip::{CompressionMethod, ZipWriter};

use super::append::ExistingWorkbook;
use super::package::{Package, zip_error};
use super::{EXCEL_EPOCH, MAX_ROWS, SECONDS_PER_DAY, column_name, io_error};

const XML_DECLARATION: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n";

/// The parts of a new workbook besides its sheet and `xl/workbook.xml`.
const PARTS: [(&str, &str); 6] = [
    (
        "[Content_Types].xml",
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/><Override PartName="/docProps/app.xml" ContentType="application/vnd.openxmlformats-officedocument.extended-properties+xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/styles.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"/><Override PartName="/xl/sharedStrings.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
    ),
    (
        "_rels/.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties" Target="docProps/core.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties" Target="docProps/app.xml"/></Relationships>"#,
    ),
    (
        "xl/_rels/workbook.xml.rels",
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings" Target="sharedStrings.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
    ),
    // Strings are written into their cells, not shared.
    (
        "xl/sharedStrings.xml",
        r#"<sst xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" count="0" uniqueCount="0"/>"#,
    ),
    (
        "docProps/app.xml",
        r#"<Properties xmlns="http://schemas.openxmlformats.org/officeDocument/2006/extended-properties" xmlns:vt="http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes"><Application>DuckDB</Application><TotalTime>0</TotalTime></Properties>"#,
    ),
    (
        "docProps/core.xml",
        r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/" xmlns:dcmitype="http://purl.org/dc/dcmitype/" xmlns:dcterms="http://purl.org/dc/terms/" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><dcterms:created xsi:type="dcterms:W3CDTF">2024-11-15T13:37:00.00Z</dcterms:created><dc:creator>DuckDB</dc:creator><cp:lastModifiedBy>DuckDB</cp:lastModifiedBy><dcterms:modified xsi:type="dcterms:W3CDTF">2024-11-15T13:37:00.00Z</dcterms:modified><cp:revision>1</cp:revision></cp:coreProperties>"#,
    ),
];

const WORKSHEET_START: &str = r#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheetData>"#;
const WORKSHEET_END: &str = "</sheetData></worksheet>";

/// The styles of the cells that need one, as positions in `cellXfs` of `xl/styles.xml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub(super) enum Style {
    Date,
    /// A timestamp of a type without fractions of seconds.
    TimestampSeconds,
    Time,
    /// Excel shows no more than milliseconds.
    Timestamp,
    Boolean,
}

/// The number format of each [`Style`].
pub(super) const NUMBER_FORMATS: [&str; 5] = [
    "dd/mm/yy",
    r"dd/mm/yyyy\ hh:mm:ss",
    "hh:mm:ss",
    r"dd/mm/yyyy\ hh:mm:ss.000",
    r#""TRUE";"TRUE";"FALSE""#,
];

/// Escapes `text` for XML, which has no way to represent a NUL (`EscapeXMLString`). The
/// other control characters that it lacks are written the way Excel does, `_x0001_`.
fn escape_into(text: &[u8], out: &mut Vec<u8>) {
    let mut written = 0;
    for (position, &byte) in text.iter().enumerate() {
        let escaped: &[u8] = match byte {
            0 => b"",
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'"' => b"&quot;",
            b'\'' => b"&apos;",
            1..=8 | 0x0b | 0x0c | 0x0e..=0x1f => &[],
            _ => continue,
        };
        out.extend_from_slice(&text[written..position]);
        out.extend_from_slice(escaped);
        if byte != 0 && escaped.is_empty() {
            out.extend_from_slice(format!("_x{byte:04X}_").as_bytes());
        }
        written = position + 1;
    }
    out.extend_from_slice(&text[written..]);
}

fn push(out: &mut Vec<u8>, parts: &[&[u8]]) {
    for part in parts {
        out.extend_from_slice(part);
    }
}

pub(super) fn escape(text: &str) -> String {
    let mut escaped = Vec::new();
    escape_into(text.as_bytes(), &mut escaped);
    String::from_utf8_lossy(&escaped).into_owned()
}

/// `xl/styles.xml` of a new workbook: the default style, then one for each [`Style`].
fn styles_xml() -> String {
    use std::fmt::Write as _;
    let mut formats = String::new();
    let mut cells = String::new();
    for (id, code) in (164..).zip(std::iter::once("General").chain(NUMBER_FORMATS)) {
        let _ = write!(
            formats,
            r#"<numFmt formatCode="{}" numFmtId="{id}"/>"#,
            escape(code)
        );
        let _ = write!(cells, r#"<xf numFmtId="{id}" xfId="0"/>"#);
    }
    format!(
        r#"<styleSheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><numFmts count="6">{formats}</numFmts><fonts count="1"><font><name val="Arial"/><family val="2"/><sz val="12"/></font></fonts><fills count="1"><fill><patternFill patternType="none"/></fill></fills><borders count="1"><border diagonalDown="false" diagonalUp="false"><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count="1"><xf numFmtId="164"></xf></cellStyleXfs><cellXfs count="6">{cells}</cellXfs><cellStyles count="1"><cellStyle builtinId="0" customBuiltin="false" name="Normal" xfId="0"/></cellStyles></styleSheet>"#
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// Write a new workbook.
    Create,
    /// Add a sheet to the workbook, if there is one.
    Append,
    /// Write a sheet of the workbook anew, if there is one.
    Replace,
}

/// How the values of a column are written into cells.
#[derive(Clone)]
struct Column {
    kind: CellKind,
    /// The casts that take a value to the text of the cell; a [`CellKind::Serial`] is
    /// converted to a number of days between them.
    base: BoundCastInfo,
    base_type: LogicalType,
    text: BoundCastInfo,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellKind {
    Text,
    Number,
    Boolean,
    /// A number of days shown as a date or time.
    Serial(Style),
}

impl std::fmt::Debug for Column {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.kind.fmt(f)
    }
}

impl Column {
    fn new(casts: &CastFunctionSet, ty: &LogicalType) -> Result<Self> {
        use LogicalTypeId as Id;
        let (kind, base_type) = match ty.id() {
            Id::Timestamp | Id::TimestampTz | Id::TimestampMs | Id::TimestampNs => {
                (CellKind::Serial(Style::Timestamp), LogicalType::TIMESTAMP)
            }
            Id::TimestampSec => (CellKind::Serial(Style::TimestampSeconds), LogicalType::TIMESTAMP),
            Id::Time | Id::TimeTz => (CellKind::Serial(Style::Time), LogicalType::TIME),
            Id::Date => (CellKind::Serial(Style::Date), LogicalType::DATE),
            Id::Boolean => (CellKind::Boolean, LogicalType::INTEGER),
            _ if ty.is_numeric() => (CellKind::Number, ty.clone()),
            _ => (CellKind::Text, ty.clone()),
        };
        let text_source = match kind {
            CellKind::Serial(_) => &LogicalType::DOUBLE,
            _ => &base_type,
        };
        Ok(Self {
            kind,
            base: casts.get_cast_function(ty, &base_type)?,
            text: casts.get_cast_function(text_source, &LogicalType::VARCHAR)?,
            base_type,
        })
    }

    /// The text of the cells of `values`.
    fn cell_text(&self, values: &Vector, count: usize) -> Result<Vector> {
        let mut base = Vector::flat(self.base_type.clone(), count);
        self.base
            .execute(values, &mut base, count, &mut CastParameters::new())?;
        if let CellKind::Serial(_) = self.kind {
            let day = (SECONDS_PER_DAY * 1_000_000) as f64;
            base = match self.base_type.id() {
                LogicalTypeId::Date => days(&base, count, |date: i32| (i64::from(date) + EXCEL_EPOCH) as f64),
                LogicalTypeId::Time => days(&base, count, |time: i64| time as f64 / day),
                _ => days(&base, count, |timestamp: i64| {
                    timestamp as f64 / 1e6 / SECONDS_PER_DAY as f64 + EXCEL_EPOCH as f64
                }),
            };
        }
        let mut text = Vector::flat(LogicalType::VARCHAR, count);
        self.text
            .execute(&base, &mut text, count, &mut CastParameters::new())?;
        Ok(text)
    }
}

/// Converts dates or times to the numbers of days that cells hold.
fn days<T: NativeType>(values: &Vector, count: usize, convert: impl Fn(T) -> f64) -> Vector {
    let mut result = Vector::flat(LogicalType::DOUBLE, count);
    let source = values.values::<T>();
    for row in 0..count {
        if values.is_null(row) {
            result.set_null(row);
        } else {
            result.values_mut::<f64>()[row] = convert(source[values.sel().slot(row)]);
        }
    }
    result
}

/// A sheet to write (DuckDB's `WriteXLSXData`).
#[derive(Debug)]
struct WriteData {
    /// The path of the statement; the file being written can have another one.
    path: ByteString,
    names: Vec<ByteString>,
    columns: Vec<Column>,
    sheet: String,
    /// How many rows may be written; any number if it is negative.
    row_limit: i32,
    header: bool,
    mode: Mode,
}

impl FunctionData for WriteData {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// DuckDB uses zlib at level 6. miniz compresses worksheets as well at level 5, in half the time
/// of its level 6.
const COMPRESSION_LEVEL: i64 = 5;

pub(super) type Archive = ZipWriter<StreamWriter<BufWriter<Output>>>;

/// Starts the entry `name`. Excel does not read entries of the ZIP64 format.
pub(super) fn start_entry(archive: &mut Archive, name: &str) -> Result<()> {
    let options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .compression_level(Some(COMPRESSION_LEVEL));
    archive.start_file(name, options).map_err(zip_error)
}

pub(super) fn write_entry(archive: &mut Archive, name: &str, contents: &str) -> Result<()> {
    start_entry(archive, name)?;
    archive
        .write_all(contents.as_bytes())
        .map_err(|error| io_error(&error))
}

/// A file that takes the place of another one once it is complete, and is removed if it
/// never is.
struct TemporaryFile {
    path: ByteString,
    target: ByteString,
}

impl TemporaryFile {
    fn new(target: &[u8]) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        let number = COUNTER.fetch_add(1, Ordering::Relaxed);
        Self {
            path: byte_format!("{target}.xlsxapp.tmp.{time}.{number}"),
            target: target.into(),
        }
    }

    fn finish(self) -> Result<()> {
        if let Some(fs) = registered_files::lookup(&self.path) {
            return fs.rename(&self.path, &self.target);
        }
        std::fs::rename(
            file_system::native_path(&self.path)?,
            file_system::native_path(&self.target)?,
        )
        .map_err(|error| io_error(&error))
    }
}

impl Drop for TemporaryFile {
    /// Without a file there is nothing to remove.
    fn drop(&mut self) {
        if let Some(fs) = registered_files::lookup(&self.path) {
            let _ = fs.remove(&self.path);
        } else if let Ok(path) = file_system::native_path(&self.path) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Writes one sheet of a workbook, new or existing.
struct Writer {
    archive: Archive,
    /// The letters of the columns.
    columns: Vec<String>,
    styles: [usize; NUMBER_FORMATS.len()],
    row: usize,
    row_limit: i32,
    buffer: Vec<u8>,
    temporary: Option<TemporaryFile>,
}

fn file_exists(path: &[u8]) -> Result<bool> {
    file_system::verify_can_access_file(path)?;
    if let Some(fs) = registered_files::lookup(path) {
        return fs.is_file(path);
    }
    Ok(file_system::native_path(path)?.is_file())
}

impl Writer {
    fn new(data: &WriteData, path: &[u8]) -> Result<Self> {
        if data.mode != Mode::Create && file_system::is_remote_file(&data.path) {
            // The rename that puts a complete workbook in place needs a local file system.
            return Err(Error::not_implemented(byte_format!(
                "XLSX MODE '{}' is only supported for local files; '{}' is on a remote filesystem. Write \
                 the workbook to a local path and upload it instead.",
                if data.mode == Mode::Replace {
                    "replace"
                } else {
                    "append"
                },
                data.path
            )));
        }
        let target = file_system::expand_path_bytes(&data.path);
        let create = |path: &[u8]| -> Result<Archive> {
            let output = Output::open(path, ExistingFile::Truncate)?;
            Ok(ZipWriter::new_stream(BufWriter::new(output)))
        };
        let writer = |archive, styles, temporary| Self {
            archive,
            columns: (1..=data.columns.len()).map(column_name).collect(),
            styles,
            row: 0,
            row_limit: data.row_limit,
            buffer: Vec::new(),
            temporary,
        };
        let mut writer = if data.mode != Mode::Create && file_exists(&target)? {
            let mut package = Package::open(&target)?;
            let workbook =
                ExistingWorkbook::new(&mut package, &target, &data.sheet, data.mode == Mode::Replace)?;
            let temporary =
                (*target == *file_system::expand_path_bytes(path)).then(|| TemporaryFile::new(&target));
            let mut archive = create(temporary.as_ref().map_or(path, |file| &file.path))?;
            workbook.copy(&mut package, &mut archive)?;
            start_entry(&mut archive, &workbook.sheet_entry)?;
            writer(archive, workbook.styles, temporary)
        } else {
            let mut archive = create(path)?;
            for (name, contents) in PARTS {
                write_entry(&mut archive, name, &format!("{XML_DECLARATION}{contents}"))?;
            }
            let workbook = format!(
                r#"{XML_DECLARATION}<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><workbookPr/><sheets><sheet name="{}" state="visible" sheetId="1" r:id="rId3"/></sheets><definedNames/><calcPr/></workbook>"#,
                escape(&data.sheet)
            );
            write_entry(&mut archive, "xl/workbook.xml", &workbook)?;
            let styles = format!("{XML_DECLARATION}{}", styles_xml());
            write_entry(&mut archive, "xl/styles.xml", &styles)?;
            start_entry(&mut archive, "xl/worksheets/sheet1.xml")?;
            writer(archive, std::array::from_fn(|style| style + 1), None)
        };
        writer.buffer.extend_from_slice(XML_DECLARATION.as_bytes());
        writer.buffer.extend_from_slice(WORKSHEET_START.as_bytes());
        if data.header {
            writer.write_row(
                data.names
                    .iter()
                    .map(|name| (CellKind::Text, Some(name.as_bytes()))),
            )?;
        }
        Ok(writer)
    }

    /// Writes a row of cells given by their text; NULL makes no cell.
    fn write_row<'a>(&mut self, cells: impl Iterator<Item = (CellKind, Option<&'a [u8]>)>) -> Result<()> {
        self.row += 1;
        let row = self.row.to_string();
        let out = &mut self.buffer;
        push(out, &[b"<row r=\"", row.as_bytes(), b"\">"]);
        for (column, (kind, text)) in self.columns.iter().zip(cells) {
            let Some(text) = text else { continue };
            push(out, &[b"<c r=\"", column.as_bytes(), row.as_bytes(), b"\""]);
            let style = match kind {
                CellKind::Text => {
                    push(out, &[b" t=\"inlineStr\"><is><t"]);
                    if text.trim_ascii().len() < text.len() {
                        push(out, &[b" xml:space=\"preserve\""]);
                    }
                    push(out, &[b">"]);
                    escape_into(text, out);
                    push(out, &[b"</t></is></c>"]);
                    continue;
                }
                CellKind::Number => None,
                CellKind::Boolean => {
                    push(out, &[b" t=\"b\""]);
                    Some(Style::Boolean)
                }
                CellKind::Serial(style) => Some(style),
            };
            if let Some(style) = style {
                let style = self.styles[style as usize].to_string();
                push(out, &[b" s=\"", style.as_bytes(), b"\""]);
            }
            push(out, &[b"><v>", text, b"</v></c>"]);
        }
        push(out, &[b"</row>"]);
        if usize::try_from(self.row_limit).is_ok_and(|limit| self.row > limit) {
            let limit = self.row_limit;
            let note = if limit as usize >= MAX_ROWS {
                format!(
                    "\n * XLSX files and compatible applications generally have a limit of '{MAX_ROWS}' rows\
                     \n * You can export larger sheets at your own risk by setting the 'sheet_row_limit' \
                     parameter to a higher value"
                )
            } else {
                String::new()
            };
            return Err(Error::invalid_input(format!(
                "XLSX: Sheet row limit of '{limit}' rows exceeded!{note}"
            )));
        }
        Ok(())
    }

    fn write_chunk(&mut self, columns: &[Column], chunk: &DataChunk) -> Result<()> {
        let texts = columns
            .iter()
            .zip(chunk.columns())
            .map(|(column, values)| column.cell_text(values, chunk.len()))
            .collect::<Result<Vec<_>>>()?;
        for row in 0..chunk.len() {
            self.write_row(
                columns.iter().zip(&texts).map(|(column, text)| {
                    (column.kind, (!text.is_null(row)).then(|| text.string_bytes(row)))
                }),
            )?;
        }
        self.flush()
    }

    fn flush(&mut self) -> Result<()> {
        self.archive
            .write_all(&self.buffer)
            .map_err(|error| io_error(&error))?;
        self.buffer.clear();
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        self.buffer.extend_from_slice(WORKSHEET_END.as_bytes());
        self.flush()?;
        let mut output = self.archive.finish().map_err(zip_error)?.into_inner();
        output
            .flush()
            .and_then(|()| output.get_mut().close())
            .map_err(|error| io_error(&error))?;
        self.temporary.map_or(Ok(()), TemporaryFile::finish)
    }
}

/// The value of an option that must have one of type `ty` (`ParseCopyToOptions`).
fn option_value(
    input: &CopyFunctionBindInput<'_>,
    name: &str,
    description: &str,
    ty: &LogicalType,
) -> Result<Option<Value>> {
    let Some(values) = input.options.get(name) else {
        return Ok(None);
    };
    let value = match values.as_slice() {
        // The text options take no other values, the others any that can be cast.
        [value] if *ty == LogicalType::VARCHAR && value.logical_type() != ty => None,
        [value] => value.default_cast_as(ty).ok().filter(|value| !value.is_null()),
        _ => None,
    };
    value.map_or_else(|| Err(Error::binder(description)), |value| Ok(Some(value)))
}

fn bind(
    input: &mut CopyFunctionBindInput<'_>,
    names: &[ByteString],
    types: &[LogicalType],
) -> Result<Arc<dyn FunctionData>> {
    let header = option_value(
        input,
        "header",
        "Header option must be a single boolean value",
        &LogicalType::BOOLEAN,
    )?;
    let sheet = option_value(
        input,
        "sheet",
        "Sheet name option must be a single string value",
        &LogicalType::VARCHAR,
    )?;
    let row_limit = option_value(
        input,
        "sheet_row_limit",
        "Sheet row limit option must be a single integer value",
        &LogicalType::INTEGER,
    )?;
    let mode = option_value(
        input,
        "mode",
        "MODE option must be a string ('create', 'append', or 'replace')",
        &LogicalType::VARCHAR,
    )?;
    let mode = match mode.map(|mode| mode.to_varchar()).transpose()? {
        None => Mode::Create,
        Some(mode) => match mode.to_ascii_lowercase().as_str() {
            "create" => Mode::Create,
            "append" => Mode::Append,
            "replace" => Mode::Replace,
            mode => {
                return Err(Error::binder(format!(
                    "Invalid MODE '{mode}' (expected 'create', 'append', or 'replace')"
                )));
            }
        },
    };
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("XLSX COPY requires a client context"))?;
    Ok(Arc::new(WriteData {
        path: input.file_path.into(),
        names: names.to_vec(),
        columns: types
            .iter()
            .map(|ty| Column::new(&context.casts, ty))
            .collect::<Result<_>>()?,
        sheet: sheet.map_or_else(|| Ok("Sheet1".to_owned()), |sheet| sheet.to_varchar())?,
        row_limit: row_limit
            .and_then(|limit| limit.as_i128())
            .and_then(|limit| i32::try_from(limit).ok())
            .unwrap_or(MAX_ROWS as i32),
        header: header.and_then(|header| header.as_bool()) == Some(true),
        mode,
    }))
}

fn write_data(data: &dyn FunctionData) -> Result<&WriteData> {
    data.as_any()
        .downcast_ref::<WriteData>()
        .ok_or_else(|| Error::internal("Missing XLSX write data"))
}

/// Calls `write` with the writer of a file, unless it is finished.
fn with_writer(state: &CopyGlobalState, write: impl FnOnce(&mut Option<Writer>) -> Result<()>) -> Result<()> {
    let writer = state
        .downcast_ref::<Mutex<Option<Writer>>>()
        .ok_or_else(|| Error::internal("Missing XLSX writer"))?;
    write(&mut writer.lock().unwrap_or_else(PoisonError::into_inner))
}

pub(super) fn copy_function() -> CopyFunction {
    let mut function = CopyFunction::new("xlsx");
    "xlsx".clone_into(&mut function.extension);
    function.copy_to_bind = Some(Arc::new(bind));
    function.copy_to_initialize_global = Some(Arc::new(|data, path| {
        Ok(Box::new(Mutex::new(Some(Writer::new(write_data(data)?, path)?))))
    }));
    function.copy_to_sink = Some(Arc::new(|data, state, chunk| {
        let data = write_data(data)?;
        with_writer(state, |writer| {
            writer
                .as_mut()
                .ok_or_else(|| Error::internal("XLSX output is closed"))?
                .write_chunk(&data.columns, chunk)
        })
    }));
    function.copy_to_finalize = Some(Arc::new(|_, state| {
        with_writer(state, |writer| writer.take().map_or(Ok(()), Writer::finish))
    }));
    function.execution_mode = Some(Arc::new(|_, _, _| CopyFunctionExecutionMode::RegularCopyToFile));
    function.copy_from_bind = Some(Arc::new(super::read::bind_copy_from));
    function.copy_from_function = Some(super::read::function());
    function
}
