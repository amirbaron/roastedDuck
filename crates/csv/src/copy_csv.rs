//! The `csv` COPY format (DuckDB's `copy_csv.cpp` and `csv_writer.cpp`): the CSV writer
//! of `COPY ... TO` and the `read_csv` reader of `COPY ... FROM`.

use std::any::Any;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{CaseInsensitiveMap, Error, ErrorKind, Result};
use roastedduck_function::cast::{CastFunctionSet, CastParameters};
use roastedduck_function::copy::{
    CopyFromBindInput, CopyFunctionBindInput, CopyFunctionExecutionMode, CopyGlobalState,
    PreparedBatch,
};
use roastedduck_function::{CopyFunction, CopyOption, CopyOptionMode, FunctionData};
use roastedduck_functions::strtime::StrpTimeFormat;
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, Date, LogicalType, LogicalTypeId, StringT, Timestamp, Value, Vector};

use crate::multi_file::{FileList, MultiFileOptions, create_file_list};
use crate::options::{CsvReaderOptions, FileCompressionType};
use crate::read_csv::{bind_csv_files, read_csv_functions};

/// `ConvertVectorToValue`: the values of an option as one LIST value.
fn convert_vector_to_value(values: &[Value]) -> Value {
    match values.first() {
        None => Value::list(LogicalType::BOOLEAN, Vec::new()),
        Some(first) => Value::list(first.logical_type().clone(), values.to_vec()),
    }
}

fn client_context(binder: Option<&dyn Any>) -> Result<&ClientContext> {
    binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("csv copy bound without a client context"))
}

/// How the writer quotes and separates lines (DuckDB's `CSVWriterOptions`).
#[derive(Clone, Debug)]
struct CsvWriterOptions {
    newline: String,
    requires_quotes: [bool; 256],
}

impl CsvWriterOptions {
    fn new(delimiter: &str, quote: u8, write_newline: &str, comment: u8) -> Self {
        let mut requires_quotes = [false; 256];
        requires_quotes[usize::from(b'\n')] = true;
        requires_quotes[usize::from(b'\r')] = true;
        // Values holding the comment character are quoted so they are not read back as
        // comments (#17744).
        if comment != 0 {
            requires_quotes[usize::from(comment)] = true;
        }
        // Values holding the (first byte of the) delimiter are quoted.
        requires_quotes[usize::from(delimiter.as_bytes().first().copied().unwrap_or(0))] = true;
        requires_quotes[usize::from(quote)] = true;
        let newline = if write_newline.is_empty() {
            "\n".to_owned()
        } else {
            write_newline.replace("\\r", "\r").replace("\\n", "\n")
        };
        Self {
            newline,
            requires_quotes,
        }
    }
}

/// How one column is turned into text.
#[derive(Clone, Debug)]
enum ColumnFormat {
    /// `CAST(column AS VARCHAR)`.
    Cast,
    /// `strftime(column, format)` of a DATE.
    Date(StrpTimeFormat),
    /// `strftime(column, format)` of a TIMESTAMP (WITH TIME ZONE).
    Timestamp(StrpTimeFormat),
    /// `strftime(column, format)` bound from the catalog: TIMESTAMP WITH TIME ZONE with an
    /// extension's `strftime` (ICU's, which formats in the session's time zone).
    Function(BoundStrftime),
}

/// A bound `strftime(column, format)` call.
#[derive(Clone)]
struct BoundStrftime {
    kernel: roastedduck_function::ScalarKernel,
    bind_info: Option<Arc<dyn FunctionData>>,
    format: Value,
}

impl std::fmt::Debug for BoundStrftime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoundStrftime")
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

/// Binds `strftime(<TIMESTAMPTZ column>, format)` against the catalog (the expression
/// `CreateCastExpression` builds), when an extension provides TIMESTAMPTZ casts.
fn bind_strftime(context: &ClientContext, format: &Value) -> Result<Option<BoundStrftime>> {
    if !context
        .casts
        .has_registered_cast(&LogicalType::VARCHAR, &LogicalType::TIMESTAMP_TZ)
    {
        return Ok(None);
    }
    let Some(entry) = context.get_entry(
        "system",
        &roastedduck_ast::SchemaKey::main(),
        roastedduck_catalog::CatalogType::ScalarFunction,
        "strftime",
        true,
    )?
    else {
        return Ok(None);
    };
    let roastedduck_catalog::EntryKind::ScalarFunction(functions) = &entry.entry.kind else {
        return Ok(None);
    };
    let children = vec![
        roastedduck_planner::Expression::reference("", LogicalType::TIMESTAMP_TZ, 0),
        roastedduck_planner::Expression::constant(format.clone()),
    ];
    let bound = roastedduck_planner::function_binder::FunctionBinder::new(context)
        .bind_scalar_function(functions, children, false)?
        .map_err(|error| error.error)?;
    let roastedduck_planner::ExpressionKind::Function(function) = bound.kind else {
        return Ok(None);
    };
    Ok(Some(BoundStrftime {
        kernel: function.function.kernel.clone(),
        bind_info: function.bind_info.clone(),
        format: format.clone(),
    }))
}

/// The bind data of a CSV write (DuckDB's `WriteCSVData`).
#[derive(Debug)]
pub struct WriteCsvData {
    options: CsvReaderOptions,
    writer_options: CsvWriterOptions,
    formats: Vec<ColumnFormat>,
    casts: Arc<CastFunctionSet>,
    /// The connection writing, whose loggers see the file operations.
    client: Option<Arc<roastedduck_function::FunctionClient>>,
}

impl FunctionData for WriteCsvData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Parses a `strftime` format as its binder does.
fn write_format(format: &Value) -> Result<StrpTimeFormat> {
    let text = format.to_varchar()?;
    StrpTimeFormat::parse(&text)
        .map_err(|error| Error::invalid_input(format!("Failed to parse format specifier {text}: {error}")))
}

/// `WriteCSVBind`.
fn write_csv_bind(
    input: &mut CopyFunctionBindInput<'_>,
    names: &[roastedduck_common::ByteString],
    types: &[LogicalType],
) -> Result<Arc<dyn FunctionData>> {
    let context = client_context(input.binder)?;
    let mut options = CsvReaderOptions {
        name_list: names.to_vec(),
        ..CsvReaderOptions::default()
    };
    if options.dialect_options.state_machine_options.escape.value() == 0 {
        let quote = options.dialect_options.state_machine_options.quote.clone();
        options.dialect_options.state_machine_options.escape = crate::options::CsvOption::new(quote.value());
    }
    for (name, values) in input.options.iter() {
        options.set_write_option(&name.to_ascii_lowercase(), &convert_vector_to_value(values))?;
    }
    if options.force_quote.is_empty() {
        options.force_quote = vec![false; names.len()];
    }
    options.finalize()?;
    // `IsFileCompressed` compares the extension as written.
    let extension = std::path::Path::new(&input.file_extension).extension();
    match options.compression {
        FileCompressionType::Gzip if extension.is_none_or(|extension| extension != "gz") => {
            input.file_extension += ".gz";
        }
        FileCompressionType::Zstd if extension.is_none_or(|extension| extension != "zst") => {
            input.file_extension += ".zst";
        }
        _ => {}
    }
    let date_format = options
        .write_date_format
        .get(&LogicalTypeId::Date)
        .filter(|value| !value.is_null())
        .map(write_format)
        .transpose()?;
    let timestamp_format = options
        .write_date_format
        .get(&LogicalTypeId::Timestamp)
        .filter(|value| !value.is_null())
        .map(write_format)
        .transpose()?;
    let tz_strftime = match options
        .write_date_format
        .get(&LogicalTypeId::Timestamp)
        .filter(|value| !value.is_null())
    {
        Some(format) if types.iter().any(|ty| ty.id() == LogicalTypeId::TimestampTz) => {
            bind_strftime(context, format)?
        }
        _ => None,
    };
    let formats = types
        .iter()
        .map(|ty| match ty.id() {
            LogicalTypeId::Date if date_format.is_some() => {
                ColumnFormat::Date(date_format.clone().unwrap_or_default())
            }
            LogicalTypeId::TimestampTz if tz_strftime.is_some() => {
                ColumnFormat::Function(tz_strftime.clone().unwrap_or_else(|| unreachable!()))
            }
            LogicalTypeId::Timestamp | LogicalTypeId::TimestampTz if timestamp_format.is_some() => {
                ColumnFormat::Timestamp(timestamp_format.clone().unwrap_or_default())
            }
            _ => ColumnFormat::Cast,
        })
        .collect();
    let sm = &options.dialect_options.state_machine_options;
    // `GetWriteCommentChar`: '#' unless the comment was set (an empty comment protects nothing).
    let comment = if sm.comment.is_set_by_user() {
        sm.comment.value()
    } else {
        b'#'
    };
    let writer_options =
        CsvWriterOptions::new(sm.delimiter.get(), sm.quote.value(), &options.write_newline, comment);
    Ok(Arc::new(WriteCsvData {
        options,
        writer_options,
        formats,
        casts: Arc::clone(&context.casts),
        client: Some(Arc::clone(&context.function_client)),
    }))
}

/// A created file whose writes are logged to the connection's `FileSystem` log
/// (the `DUCKDB_LOG_FILE_SYSTEM_*` calls of a local file handle).
pub(crate) struct LoggedFile {
    file: roastedduck_function::registered_files::Output,
    logger: Option<roastedduck_function::logging::FileSystemLogger>,
    position: u64,
}

impl Write for LoggedFile {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let written = self.file.write(data)?;
        if let Some(logger) = &self.logger {
            logger.write(written as u64, self.position);
        }
        self.position += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl Drop for LoggedFile {
    fn drop(&mut self) {
        if let Some(logger) = &self.logger {
            logger.close();
        }
    }
}

/// Feed the frame incrementally so file rotation sees physical output
/// and an open writer need not retain a copy of every uncompressed row.
pub(crate) struct ZstdWriter {
    encoder: roastedduck_zstd::Compressor,
    output: Vec<u8>,
    filled: usize,
    file: BufWriter<LoggedFile>,
}

impl ZstdWriter {
    fn new(file: BufWriter<LoggedFile>) -> Self {
        Self {
            encoder: roastedduck_zstd::Compressor::new(roastedduck_zstd::DEFAULT_LEVEL),
            // ZSTD_DStreamOutSize: only complete output blocks are visible
            // to FILE_SIZE_BYTES before the frame ends.
            output: vec![0; 128 * 1024],
            filled: 0,
            file,
        }
    }

    fn encode(&mut self, data: &[u8], finish: bool) -> std::io::Result<()> {
        use roastedduck_zstd::EndDirective;
        let mut pos = 0;
        loop {
            let mode = if finish {
                EndDirective::End
            } else {
                EndDirective::Continue
            };
            let remaining =
                self.encoder
                    .compress_stream(&mut self.output, &mut self.filled, data, &mut pos, mode);
            if self.filled == self.output.len() || (finish && remaining == 0) {
                self.file.write_all(&self.output[..self.filled])?;
                self.filled = 0;
            }
            if pos == data.len() && (!finish || remaining == 0) {
                return Ok(());
            }
        }
    }
}

/// Where the writer's bytes go: a plain or compressed file.
pub(crate) enum CsvSink {
    Plain(BufWriter<LoggedFile>),
    Gzip(flate2::write::GzEncoder<BufWriter<LoggedFile>>),
    Zstd(Box<ZstdWriter>),
    Closed,
}

impl CsvSink {
    /// Creates `path` (replacing an existing file), compressed as `compression` says
    /// (`FileSystem::OpenFile` with `FILE_FLAGS_FILE_CREATE_NEW` and the compression).
    pub(crate) fn create(
        path: &[u8],
        compression: &FileCompressionType,
        client: Option<&roastedduck_function::FunctionClient>,
    ) -> Result<Self> {
        let compression = compression.for_open(path, true)?;
        roastedduck_function::file_system::verify_can_write(path)?;
        let file = if roastedduck_function::registered_files::lookup(path).is_some() {
            roastedduck_function::registered_files::Output::create(path)?
        } else {
            roastedduck_function::debug_fs::delay()?;
            roastedduck_function::registered_files::Output::Local(
                File::create(roastedduck_function::file_system::native_path(path)?)
                    .map_err(|error| crate::buffer::open_error(path, &error))?,
            )
        };
        let file = LoggedFile {
            file,
            logger: roastedduck_function::logging::FileSystemLogger::open_for(client, path),
            position: 0,
        };
        let file = BufWriter::with_capacity(1 << 15, file);
        Ok(match compression {
            FileCompressionType::Gzip => Self::Gzip(flate2::write::GzEncoder::new(
                file,
                flate2::Compression::default(),
            )),
            FileCompressionType::Zstd => Self::Zstd(Box::new(ZstdWriter::new(file))),
            _ => Self::Plain(file),
        })
    }

    pub(crate) fn write(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Plain(file) => file.write_all(data),
            Self::Gzip(encoder) => {
                encoder.write_all(data)?;
                // The adapter hands compressed bytes to the underlying
                // writer at the start of its next write. Drain those bytes
                // now, without forcing a deflate sync marker into the frame.
                encoder.write(&[]).map(|_| ())
            }
            Self::Zstd(writer) => writer.encode(data, false),
            Self::Closed => Ok(()),
        }
    }

    pub(crate) fn close(&mut self) -> std::io::Result<()> {
        match std::mem::replace(self, Self::Closed) {
            Self::Plain(file) => Self::close_file(file),
            Self::Gzip(encoder) => Self::close_file(encoder.finish()?),
            Self::Zstd(mut writer) => {
                writer.encode(&[], true)?;
                Self::close_file(writer.file)
            }
            Self::Closed => Ok(()),
        }
    }

    fn close_file(mut file: BufWriter<LoggedFile>) -> std::io::Result<()> {
        file.flush()?;
        file.get_mut().file.close()
    }
}

/// The writer of one file (DuckDB's `CSVWriter` with `GlobalWriteCSVData`).
struct CsvWriter {
    sink: CsvSink,
    path: roastedduck_common::ByteString,
    written_anything: bool,
    bytes_written: u64,
    /// Rows not written to the file yet (the `MemoryStream` of `CSVWriterState`); they
    /// are flushed once `FLUSH_SIZE` bytes accumulate, so `FILE_SIZE_BYTES` sees whole
    /// flushes as DuckDB's writer does.
    pending: Vec<u8>,
    /// Whether `pending` holds rows (`CSVWriterState::written_anything`).
    pending_written: bool,
}

/// `CSVWriterOptions::flush_size`.
const FLUSH_SIZE: usize = 4096 * 8;

fn write_error(path: &[u8], error: &std::io::Error) -> Error {
    if let Some(error) = roastedduck_function::registered_files::callback_error(error) {
        return error;
    }
    Error::new_bytes(
        ErrorKind::Io,
        roastedduck_common::byte_format!("Could not write file \"{path}\": {error}"),
    )
}

impl CsvWriter {
    fn write_raw(&mut self, data: &[u8]) -> Result<()> {
        self.bytes_written += data.len() as u64;
        self.sink
            .write(data)
            .map_err(|error| write_error(&self.path, &error))
    }

    /// `FlushInternal`: appends a block of rows, separated from earlier ones.
    fn flush_block(&mut self, block: &[u8], newline: &str) -> Result<()> {
        if self.written_anything {
            self.write_raw(newline.as_bytes())?;
        }
        self.written_anything = true;
        self.write_raw(block)
    }

    /// `CSVWriter::WriteChunk` with a writer state: buffers a block of rows, flushing the
    /// buffer once it reaches `FLUSH_SIZE`.
    fn write_rows(&mut self, block: &[u8], newline: &str) -> Result<()> {
        // A complete block already at the flush threshold would be copied into
        // `pending` and immediately written. Write it directly when no earlier
        // rows are pending, preserving the same flush and newline boundaries.
        if !self.pending_written && block.len() >= FLUSH_SIZE {
            return self.flush_block(block, newline);
        }
        if self.pending_written {
            self.pending.extend_from_slice(newline.as_bytes());
        }
        self.pending_written = true;
        self.pending.extend_from_slice(block);
        if self.pending.len() >= FLUSH_SIZE {
            self.flush_pending(newline)?;
        }
        Ok(())
    }

    /// `CSVWriter::Flush` of the buffered rows.
    fn flush_pending(&mut self, newline: &str) -> Result<()> {
        if !self.pending_written {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_written = false;
        let result = self.flush_block(&pending, newline);
        // Keep the allocation for the next rows.
        self.pending = pending;
        self.pending.clear();
        result
    }
}

/// The open file of a CSV write.
struct GlobalWriteCsvData {
    writer: Mutex<CsvWriter>,
}

/// `WriteQuotedString`.
fn write_quoted_string(out: &mut Vec<u8>, value: &[u8], force_quote: bool, data: &WriteCsvData) {
    let options = &data.options;
    let quote = options.dialect_options.state_machine_options.quote.value();
    let escape = options.dialect_options.state_machine_options.escape.value();
    let null_str = options.null_str.first().map_or(&b""[..], |null| null.as_bytes());
    let force_quote = force_quote
        || value == null_str
        || value
            .iter()
            .any(|&byte| data.writer_options.requires_quotes[usize::from(byte)]);
    if !force_quote || quote == 0 {
        out.extend_from_slice(value);
        return;
    }
    out.push(quote);
    if !value.iter().any(|&byte| byte == quote || byte == escape) {
        out.extend_from_slice(value);
        out.push(quote);
        return;
    }
    // `AddEscapes` for the escape and then for the quote.
    let add_escapes = |to_be_escaped: u8, value: &[u8]| -> Vec<u8> {
        if escape == 0 {
            return value.to_vec();
        }
        let mut result = Vec::with_capacity(value.len() + 4);
        for &byte in value {
            if byte == to_be_escaped {
                result.push(escape);
            }
            result.push(byte);
        }
        result
    };
    let mut escaped = add_escapes(escape, value);
    if escape != quote {
        escaped = add_escapes(quote, &escaped);
    }
    out.extend_from_slice(&escaped);
    out.push(quote);
}

/// `WriteHeader`.
fn header_bytes(data: &WriteCsvData) -> Vec<u8> {
    let mut out = Vec::new();
    // The delimiter can consist of multiple bytes.
    let delimiter = data.options.dialect_options.state_machine_options.delimiter.get().as_bytes();
    for (i, name) in data.options.name_list.iter().enumerate() {
        if i != 0 {
            out.extend_from_slice(delimiter);
        }
        write_quoted_string(
            &mut out,
            name.as_bytes(),
            data.options.force_quote.get(i).copied().unwrap_or(false),
            data,
        );
    }
    out
}

/// `WriteCSVInitializeGlobal`: opens the file and writes the prefix and header.
fn write_csv_initialize_global(bind_data: &dyn FunctionData, path: &[u8]) -> Result<CopyGlobalState> {
    let data = bind_data
        .as_any()
        .downcast_ref::<WriteCsvData>()
        .ok_or_else(|| Error::internal("csv write without bind data"))?;
    let sink = CsvSink::create(path, &data.options.compression, data.client.as_deref())?;
    let mut writer = CsvWriter {
        sink,
        path: path.into(),
        written_anything: false,
        bytes_written: 0,
        pending: Vec::new(),
        pending_written: false,
    };
    if !data.options.prefix.is_empty() {
        writer.write_raw(data.options.prefix.as_bytes())?;
    }
    let header = &data.options.dialect_options.header;
    if !header.is_set_by_user() || header.value() {
        writer.flush_block(&header_bytes(data), &data.writer_options.newline)?;
    }
    Ok(Box::new(GlobalWriteCsvData {
        writer: Mutex::new(writer),
    }))
}

/// The text of every value of a column (the cast expressions of `WriteCSVData`).
fn column_text(data: &WriteCsvData, column: usize, vector: &Vector, count: usize) -> Result<Vector> {
    match &data.formats[column] {
        ColumnFormat::Cast => {
            if vector.logical_type().id() == LogicalTypeId::Varchar {
                return Ok(vector.flattened(count));
            }
            let cast = data
                .casts
                .get_cast_function(vector.logical_type(), &LogicalType::VARCHAR)?;
            let mut result = Vector::flat(LogicalType::VARCHAR, count.max(1));
            cast.execute(vector, &mut result, count, &mut CastParameters::new())?;
            Ok(result)
        }
        ColumnFormat::Date(format) => {
            let flat = vector.flattened(count);
            let mut result = Vector::flat(LogicalType::VARCHAR, count.max(1));
            let mut buffer = Vec::new();
            for row in 0..count {
                if flat.is_null(row) {
                    result.validity_mut().set_invalid(row, count);
                    continue;
                }
                buffer.clear();
                format.format_date(flat.values::<Date>()[row], &mut buffer);
                let text = result.add_string(&buffer);
                result.values_mut::<StringT>()[row] = text;
            }
            Ok(result)
        }
        ColumnFormat::Function(strftime) => {
            let format = Vector::constant(&strftime.format)?;
            let args = DataChunk::new(vec![vector.clone(), format], count);
            let mut state = roastedduck_function::FunctionState {
                bind_data: strftime.bind_info.clone(),
                ..roastedduck_function::FunctionState::default()
            };
            let mut result = Vector::flat(LogicalType::VARCHAR, count.max(1));
            (strftime.kernel)(&args, &mut state, &mut result)?;
            Ok(result)
        }
        ColumnFormat::Timestamp(format) => {
            let flat = vector.flattened(count);
            let mut result = Vector::flat(LogicalType::VARCHAR, count.max(1));
            let mut buffer = Vec::new();
            for row in 0..count {
                if flat.is_null(row) {
                    result.validity_mut().set_invalid(row, count);
                    continue;
                }
                buffer.clear();
                format.format_timestamp(flat.values::<Timestamp>()[row], &mut buffer);
                let text = result.add_string(&buffer);
                result.values_mut::<StringT>()[row] = text;
            }
            Ok(result)
        }
    }
}

/// The bind data of a CSV write.
fn write_data(bind_data: &dyn FunctionData) -> Result<&WriteCsvData> {
    bind_data
        .as_any()
        .downcast_ref::<WriteCsvData>()
        .ok_or_else(|| Error::internal("csv write without bind data"))
}

/// The open file of a CSV write.
fn write_global(state: &CopyGlobalState) -> Result<&GlobalWriteCsvData> {
    state
        .downcast_ref::<GlobalWriteCsvData>()
        .ok_or_else(|| Error::internal("csv write without its file"))
}

/// `WriteCSVSink`: writes the rows of a chunk. The rows are encoded before the file is
/// locked, so concurrent sinks (parallel writes) only serialize the write itself.
fn write_csv_sink(bind_data: &dyn FunctionData, state: &CopyGlobalState, chunk: &DataChunk) -> Result<()> {
    let data = write_data(bind_data)?;
    let global = write_global(state)?;
    let Some(block) = encode_chunk(data, chunk)? else {
        return Ok(());
    };
    let mut writer = global.writer.lock().unwrap_or_else(PoisonError::into_inner);
    writer.write_rows(&block, &data.writer_options.newline)
}

/// The rows of a chunk as CSV lines (without a final newline); `None` for no rows.
fn encode_chunk(data: &WriteCsvData, chunk: &DataChunk) -> Result<Option<Vec<u8>>> {
    let count = chunk.len();
    if count == 0 {
        return Ok(None);
    }
    let texts = chunk
        .columns()
        .iter()
        .enumerate()
        .map(|(column, vector)| column_text(data, column, vector, count))
        .collect::<Result<Vec<_>>>()?;
    let options = &data.options;
    // The delimiter can consist of multiple bytes.
    let delimiter = options.dialect_options.state_machine_options.delimiter.get().as_bytes();
    let null_str = options.null_str.first().map_or("", String::as_str);
    let newline = data.writer_options.newline.as_bytes();
    let mut out = Vec::with_capacity(count * 16);
    for row in 0..count {
        if row > 0 {
            out.extend_from_slice(newline);
        }
        for (column, text) in texts.iter().enumerate() {
            if column != 0 {
                out.extend_from_slice(delimiter);
            }
            if text.is_null(row) {
                out.extend_from_slice(null_str.as_bytes());
                continue;
            }
            write_quoted_string(
                &mut out,
                text.string_bytes(row),
                options.force_quote.get(column).copied().unwrap_or(false),
                data,
            );
        }
    }
    Ok(Some(out))
}

/// `WriteCSVExecutionMode`.
fn write_csv_execution_mode(
    _: &dyn FunctionData,
    preserve_insertion_order: bool,
    supports_batch_index: bool,
) -> CopyFunctionExecutionMode {
    if !preserve_insertion_order {
        return CopyFunctionExecutionMode::ParallelCopyToFile;
    }
    if supports_batch_index {
        return CopyFunctionExecutionMode::BatchCopyToFile;
    }
    CopyFunctionExecutionMode::RegularCopyToFile
}

/// `WriteCSVPrepareBatch`: encodes the chunks of a batch (any thread).
fn write_csv_prepare_batch(
    bind_data: &dyn FunctionData,
    _: &CopyGlobalState,
    batch: &dyn roastedduck_function::copy::CopyBatch,
) -> Result<PreparedBatch> {
    let data = write_data(bind_data)?;
    let mut blocks = Vec::new();
    batch.scan(None, &mut |chunk| {
        if let Some(block) = encode_chunk(data, chunk)? {
            blocks.push(block);
        }
        Ok(())
    })?;
    Ok(Box::new(blocks))
}

/// `WriteCSVFlushBatch`: writes an encoded batch (in batch order).
fn write_csv_flush_batch(
    bind_data: &dyn FunctionData,
    state: &CopyGlobalState,
    batch: PreparedBatch,
) -> Result<()> {
    let data = write_data(bind_data)?;
    let global = write_global(state)?;
    let blocks = batch
        .downcast::<Vec<Vec<u8>>>()
        .map_err(|_| Error::internal("csv batch of another format"))?;
    let mut writer = global.writer.lock().unwrap_or_else(PoisonError::into_inner);
    writer.flush_pending(&data.writer_options.newline)?;
    for block in blocks.iter() {
        writer.flush_block(block, &data.writer_options.newline)?;
    }
    Ok(())
}

/// `WriteCSVFinalize`: writes the suffix (or the final newline) and closes the file.
fn write_csv_finalize(bind_data: &dyn FunctionData, state: &CopyGlobalState) -> Result<()> {
    let data = bind_data
        .as_any()
        .downcast_ref::<WriteCsvData>()
        .ok_or_else(|| Error::internal("csv write without bind data"))?;
    let global = state
        .downcast_ref::<GlobalWriteCsvData>()
        .ok_or_else(|| Error::internal("csv write without its file"))?;
    let mut writer = global.writer.lock().unwrap_or_else(PoisonError::into_inner);
    writer.flush_pending(&data.writer_options.newline)?;
    if !data.options.suffix.is_empty() {
        writer.write_raw(data.options.suffix.as_bytes())?;
    } else if writer.written_anything {
        writer.write_raw(data.writer_options.newline.as_bytes())?;
    }
    let path = writer.path.clone();
    writer.sink.close().map_err(|error| write_error(&path, &error))
}

/// The bytes written to a file so far (`WriteCSVRotateNextFile`).
fn write_csv_file_size(state: &CopyGlobalState) -> u64 {
    state.downcast_ref::<GlobalWriteCsvData>().map_or(0, |global| {
        let writer = global.writer.lock().unwrap_or_else(PoisonError::into_inner);
        match &writer.sink {
            CsvSink::Gzip(encoder) => encoder.get_ref().get_ref().position,
            CsvSink::Zstd(stream) => stream.file.get_ref().position,
            CsvSink::Plain(_) | CsvSink::Closed => writer.bytes_written,
        }
    })
}

/// `MultiFileBindCopy` with `CSVMultiFileInfo`: binds `read_csv` for the target columns.
fn read_csv_copy_bind(
    input: &CopyFromBindInput<'_>,
    expected_names: &[roastedduck_common::ByteString],
    expected_types: &[LogicalType],
) -> Result<Arc<dyn FunctionData>> {
    let context = client_context(input.binder)?;
    let files: FileList = create_file_list(
        "COPY",
        std::slice::from_ref(&roastedduck_common::ByteString::from(input.file_path)),
        "csv",
    )?;
    let mut options = CsvReaderOptions::default();
    for (name, values) in input.options.iter() {
        let loption = name.to_ascii_lowercase();
        options.set_read_option(&loption, &convert_vector_to_value(values), expected_names)?;
    }
    // FinalizeCopyBind
    options.name_list = expected_names.to_vec();
    options.sql_type_list = expected_types.to_vec();
    options.columns_set = true;
    let mut per_column = CaseInsensitiveMap::default();
    for (i, name) in expected_names.iter().enumerate() {
        per_column.insert(name.clone(), i);
    }
    options.sql_types_per_column = per_column;
    let file_options = MultiFileOptions {
        auto_detect_hive_partitioning: false,
        ..MultiFileOptions::default()
    };
    let data = bind_csv_files(
        &context.casts,
        files,
        file_options,
        options,
        Some((expected_names, expected_types)),
    )?;
    Ok(Arc::new(data))
}

/// `CSVListCopyOptions`.
fn csv_copy_options() -> Vec<(String, CopyOption)> {
    use CopyOptionMode::{ReadOnly, ReadWrite, WriteOnly};
    let option =
        |name: &str, ty: LogicalType, mode: CopyOptionMode| (name.to_owned(), CopyOption::new(ty, mode));
    vec![
        option("auto_detect", LogicalType::BOOLEAN, ReadOnly),
        option("sample_size", LogicalType::BIGINT, ReadOnly),
        option("skip", LogicalType::BIGINT, ReadOnly),
        option("max_line_size", LogicalType::BIGINT, ReadOnly),
        option("maximum_line_size", LogicalType::BIGINT, ReadOnly),
        option("ignore_errors", LogicalType::BOOLEAN, ReadOnly),
        option("buffer_size", LogicalType::BIGINT, ReadOnly),
        option("decimal_separator", LogicalType::VARCHAR, ReadOnly),
        option("null_padding", LogicalType::BOOLEAN, ReadOnly),
        option("parallel", LogicalType::BOOLEAN, ReadOnly),
        option("allow_quoted_nulls", LogicalType::BOOLEAN, ReadOnly),
        option("store_rejects", LogicalType::BOOLEAN, ReadOnly),
        option("force_not_null", LogicalType::list(LogicalType::VARCHAR), ReadOnly),
        option("rejects_table", LogicalType::VARCHAR, ReadOnly),
        option("rejects_scan", LogicalType::VARCHAR, ReadOnly),
        option("rejects_limit", LogicalType::BIGINT, ReadOnly),
        option("encoding", LogicalType::VARCHAR, ReadOnly),
        option("thousands", LogicalType::VARCHAR, ReadOnly),
        option("force_quote", LogicalType::list(LogicalType::VARCHAR), WriteOnly),
        option("prefix", LogicalType::VARCHAR, WriteOnly),
        option("suffix", LogicalType::VARCHAR, WriteOnly),
        option("new_line", LogicalType::VARCHAR, ReadWrite),
        option("date_format", LogicalType::VARCHAR, ReadWrite),
        option("dateformat", LogicalType::VARCHAR, ReadWrite),
        option("timestamp_format", LogicalType::VARCHAR, ReadWrite),
        option("timestampformat", LogicalType::VARCHAR, ReadWrite),
        option("quote", LogicalType::VARCHAR, ReadWrite),
        option("comment", LogicalType::VARCHAR, ReadWrite),
        option("delim", LogicalType::VARCHAR, ReadWrite),
        option("delimiter", LogicalType::VARCHAR, ReadWrite),
        option("sep", LogicalType::VARCHAR, ReadWrite),
        option("separator", LogicalType::VARCHAR, ReadWrite),
        option("escape", LogicalType::VARCHAR, ReadWrite),
        option("header", LogicalType::BOOLEAN, ReadWrite),
        option("nullstr", LogicalType::ANY, ReadWrite),
        option("null", LogicalType::ANY, ReadWrite),
        option("compression", LogicalType::VARCHAR, ReadWrite),
        option("strict_mode", LogicalType::BOOLEAN, ReadWrite),
    ]
}

/// The `csv` COPY format (`CSVCopyFunction::RegisterFunction`).
pub fn csv_copy_function() -> CopyFunction {
    let mut function = CopyFunction::new("csv");
    "csv".clone_into(&mut function.extension);
    function.options = csv_copy_options();
    function.copy_to_bind = Some(Arc::new(write_csv_bind));
    function.copy_to_initialize_global = Some(Arc::new(write_csv_initialize_global));
    function.copy_to_sink = Some(Arc::new(write_csv_sink));
    function.copy_to_finalize = Some(Arc::new(write_csv_finalize));
    function.execution_mode = Some(Arc::new(write_csv_execution_mode));
    function.prepare_batch = Some(Arc::new(write_csv_prepare_batch));
    function.flush_batch = Some(Arc::new(write_csv_flush_batch));
    function.copy_to_file_size = Some(Arc::new(write_csv_file_size));
    function.copy_from_bind = Some(Arc::new(read_csv_copy_bind));
    function.copy_from_function = read_csv_functions()
        .into_iter()
        .next()
        .and_then(|set| set.functions.into_iter().next());
    function
}
