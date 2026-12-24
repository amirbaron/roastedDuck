//! Logging (DuckDB's `src/logging`): the database's `LogManager` with its configuration,
//! registered log types and storage, and the loggers of connections.
//!
//! Loggers capture the configuration when they are created (at the start and end of
//! every query, like DuckDB's `ThreadSafeLogger`); the global (database) logger follows
//! the configuration as it changes (`MutableLogger`). Entries are buffered and only
//! become visible to `duckdb_logs()` once flushed: when the buffer fills, or at the next
//! query boundary.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use roastedduck_common::{ByteString, Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope, LogTypeInfo, enum_error};
use roastedduck_storage::file_system::StorageFile;
use roastedduck_types::{LogicalType, Value};

use crate::database::DatabaseInstance;

/// `LogConfig::IN_MEMORY_STORAGE_NAME` and friends.
pub(crate) const MEMORY_STORAGE: &str = "memory";
pub(crate) const STDOUT_STORAGE: &str = "stdout";
pub(crate) const FILE_STORAGE: &str = "file";

/// Which log types are written besides the level check (DuckDB's `LogMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogMode {
    LevelOnly,
    DisableSelected,
    EnableSelected,
}

impl LogMode {
    const ALL: [Self; 3] = [Self::LevelOnly, Self::DisableSelected, Self::EnableSelected];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::LevelOnly => "LEVEL_ONLY",
            Self::DisableSelected => "DISABLE_SELECTED",
            Self::EnableSelected => "ENABLE_SELECTED",
        }
    }

    pub(crate) fn parse(text: &str) -> Result<Self> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.name().eq_ignore_ascii_case(text))
            .ok_or_else(|| enum_error(text, "LogMode", &Self::ALL.map(Self::name)))
    }
}

/// The logging configuration (DuckDB's `LogConfig`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LogConfig {
    pub enabled: bool,
    pub mode: LogMode,
    pub level: LogLevel,
    pub storage: String,
    pub enabled_log_types: Vec<String>,
    pub disabled_log_types: Vec<String>,
}

impl Default for LogConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: LogMode::LevelOnly,
            level: LogLevel::Info,
            storage: MEMORY_STORAGE.to_owned(),
            enabled_log_types: Vec::new(),
            disabled_log_types: Vec::new(),
        }
    }
}

impl LogConfig {
    /// `ThreadSafeLogger::ShouldLog` (the caller checks `enabled`).
    fn should_log(&self, log_type: &str, level: LogLevel) -> bool {
        if self.level > level {
            return false;
        }
        match self.mode {
            LogMode::EnableSelected => self.enabled_log_types.iter().any(|enabled| enabled == log_type),
            LogMode::DisableSelected => !self
                .disabled_log_types
                .iter()
                .any(|disabled| disabled == log_type),
            LogMode::LevelOnly => true,
        }
    }
}

/// The scope of a logging context (DuckDB's `LogContextScope`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContextScope {
    Database,
    Connection,
}

impl ContextScope {
    const fn name(self) -> &'static str {
        match self {
            Self::Database => "DATABASE",
            Self::Connection => "CONNECTION",
        }
    }
}

/// Where log entries come from (DuckDB's `LoggingContext`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct LoggingContext {
    pub scope: ContextScope,
    pub connection_id: Option<u64>,
    pub transaction_id: Option<u64>,
    pub query_id: Option<u64>,
}

impl LoggingContext {
    pub(crate) fn new(scope: ContextScope) -> Self {
        Self {
            scope,
            connection_id: None,
            transaction_id: None,
            query_id: None,
        }
    }
}

/// A context with its id (DuckDB's `RegisteredLoggingContext`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct RegisteredContext {
    pub id: u64,
    pub context: LoggingContext,
}

impl RegisteredContext {
    /// The row of `duckdb_log_contexts()`.
    pub(crate) fn row(&self) -> Vec<Value> {
        let id = |value: Option<u64>| value.map_or_else(|| Value::null(LogicalType::UBIGINT), Value::ubigint);
        vec![
            Value::ubigint(self.id),
            Value::varchar(self.context.scope.name()),
            id(self.context.connection_id),
            id(self.context.transaction_id),
            id(self.context.query_id),
            Value::null(LogicalType::UBIGINT),
        ]
    }
}

/// One log entry.
#[derive(Clone, Debug)]
pub(crate) struct LogEntry {
    pub context_id: u64,
    /// Microseconds since the epoch.
    pub timestamp: i64,
    pub log_type: String,
    pub level: LogLevel,
    pub message: ByteString,
}

impl LogEntry {
    /// The row of `duckdb_logs()`.
    pub(crate) fn row(&self) -> Vec<Value> {
        vec![
            Value::ubigint(self.context_id),
            Value::timestamp_tz(roastedduck_types::Timestamp(self.timestamp)),
            Value::varchar(&self.log_type),
            Value::varchar(self.level.name()),
            Value::bytes(LogicalType::VARCHAR, &self.message),
        ]
    }
}

/// A log storage a client adds (DuckDB's `LogStorage` registered with
/// `LogManager::RegisterLogStorage`, such as the C API's `CallbackLogStorage`): it receives
/// every entry as it is written, unbuffered.
pub trait LogStorage: Send + Sync + std::fmt::Debug {
    /// `LogStorage::WriteLogEntry`: the time in microseconds since the epoch, the level,
    /// the log type and the message.
    fn write_log_entry(&self, timestamp: i64, level: LogLevel, log_type: &str, message: &[u8]);
}

/// Which storage implementation backs the log (DuckDB's `LogStorage` subclasses).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StorageKind {
    /// `InMemoryLogStorage`: entries and contexts kept in memory, normalized.
    Memory,
    /// `StdOutLogStorage`: denormalized entries printed as they are flushed.
    Stdout,
    /// `FileLogStorage`: CSV files, normalized into a directory or denormalized into one
    /// `.csv` file.
    File,
}

/// A log table (DuckDB's `LoggingTargetTable`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LogTable {
    AllLogs,
    LogEntries,
    LogContexts,
}

impl LogTable {
    /// `LogStorage::GetColumnNames`.
    fn column_names(self) -> &'static [&'static str] {
        match self {
            Self::AllLogs => &[
                "context_id",
                "scope",
                "connection_id",
                "transaction_id",
                "query_id",
                "thread_id",
                "timestamp",
                "type",
                "log_level",
                "message",
            ],
            Self::LogEntries => &["context_id", "timestamp", "type", "log_level", "message"],
            Self::LogContexts => &[
                "context_id",
                "scope",
                "connection_id",
                "transaction_id",
                "query_id",
                "thread_id",
            ],
        }
    }

    /// The `columns` of the `read_csv_auto` reading a log file (`FileLogStorage::BindReplace`).
    fn csv_columns(self) -> &'static str {
        match self {
            Self::LogEntries => {
                "'context_id': 'UBIGINT', 'timestamp': 'TIMESTAMP WITH TIME ZONE', 'type': 'VARCHAR', 'log_level': \
                 'VARCHAR' , 'message': 'VARCHAR'"
            }
            Self::LogContexts => {
                "'context_id': 'UBIGINT', 'scope': 'VARCHAR', 'connection_id': 'UBIGINT', 'transaction_id': \
                 'UBIGINT', 'query_id': 'UBIGINT', 'thread_id': 'UBIGINT'"
            }
            Self::AllLogs => {
                "'context_id': 'UBIGINT', 'scope': 'VARCHAR', 'connection_id': 'UBIGINT', 'transaction_id': \
                 'UBIGINT', 'query_id': 'UBIGINT', 'thread_id': 'UBIGINT', 'timestamp': 'TIMESTAMP WITH TIME \
                 ZONE', 'type': 'VARCHAR', 'log_level': 'VARCHAR' , 'message': 'VARCHAR'"
            }
        }
    }
}

/// A CSV field as DuckDB's `CSVWriter` writes it: NULL is empty, the empty string and
/// values with a comma, quote, `#` or line break are quoted. The log storages keep the
/// writer options of the default dialect when the delimiter changes, so the comma
/// decides quoting whatever the delimiter (`CSVLogStorage::SetWriterConfigs`).
fn csv_field(value: &Value, out: &mut ByteString) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    let text = value.to_varchar_bytes()?;
    if text.is_empty() || text.iter().any(|byte| b",\"#\n\r".contains(byte)) {
        out.push(b'"');
        for &byte in text.as_bytes() {
            if byte == b'"' {
                out.push(byte);
            }
            out.push(byte);
        }
        out.push(b'"');
    } else {
        out.push_bytes(text);
    }
    Ok(())
}

/// Whether a log path names a single CSV file (`StringUtil::EndsWith(path, ".csv")`).
#[allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "DuckDB compares the extension case-sensitively"
)]
fn ends_with_csv(path: &str) -> bool {
    path.ends_with(".csv")
}

/// `FileLogSink::Initialize` of a table without a path.
fn missing_path_error() -> Error {
    Error::new(
        ErrorKind::InvalidConfiguration,
        "Failed to initialize file log sink table, path wasn't set",
    )
}

/// The CSV file of a log table (`FileLogSink::TableWriter`), opened by the first flush.
#[derive(Debug)]
struct LogFile {
    table: LogTable,
    path: String,
    file: Option<StorageFile>,
}

impl LogFile {
    fn new(table: LogTable, path: String) -> Self {
        Self {
            table,
            path,
            file: None,
        }
    }

    /// `FileLogSink::InitializeFile`: opens the file and writes the header if it is empty.
    fn open(&self, delimiter: &str) -> Result<StorageFile> {
        use roastedduck_function::registered_files::{ExistingFile, Output};
        let path = self.path.as_bytes();
        if let Some(separator) = path.iter().rposition(|byte| b"/\\".contains(byte)) {
            roastedduck_function::file_system::create_directories(&path[..separator])?;
        }
        let mut file = match Output::open(path, ExistingFile::Append)? {
            Output::Local(file) => StorageFile::Local(file.into()),
            Output::Registered(cursor) => StorageFile::Registered(cursor),
        };
        if file.size().map_err(|error| self.write_error(&error))? == 0 {
            self.append(&mut file, self.table.column_names().join(delimiter).as_bytes())?;
        }
        Ok(file)
    }

    /// Appends `rows`, each on a new line, in one write.
    fn write(&self, file: &mut StorageFile, rows: &[Vec<Value>], delimiter: &str) -> Result<()> {
        let mut out = ByteString::new();
        for row in rows {
            out.push(b'\n');
            for (index, value) in row.iter().enumerate() {
                if index > 0 {
                    out.push_bytes(delimiter);
                }
                csv_field(value, &mut out)?;
            }
        }
        if out.is_empty() {
            return Ok(());
        }
        self.append(file, &out)
    }

    fn append(&self, file: &mut StorageFile, bytes: &[u8]) -> Result<()> {
        use std::io::Write as _;
        file.write_all(bytes)
            .and_then(|()| file.sync_data())
            .map_err(|error| self.write_error(&error))
    }

    fn write_error(&self, error: &std::io::Error) -> Error {
        roastedduck_storage::file_system::callback_error(error).unwrap_or_else(|| {
            Error::new(
                ErrorKind::Io,
                format!(
                    "Could not write file \"{}\": {}",
                    self.path,
                    roastedduck_common::os_error_text(error)
                ),
            )
        })
    }
}

/// The files of a `FileLogSink`.
#[derive(Debug, Default)]
struct LogFiles {
    /// The database, whose file system opens the files (`DatabaseInstance::GetFileSystem`).
    database: Weak<DatabaseInstance>,
    base_path: String,
    /// The tables that are written (`SetPaths`).
    files: Vec<LogFile>,
}

impl LogFiles {
    fn path(&self, table: LogTable) -> Option<&str> {
        self.files
            .iter()
            .find(|file| file.table == table)
            .map(|file| file.path.as_str())
    }

    /// `FileLogSink::SetPaths`.
    fn set_paths(&mut self, base_path: &str, normalized: bool) {
        let join = |name: &str| {
            if base_path.ends_with('/') {
                format!("{base_path}{name}")
            } else {
                format!("{base_path}/{name}")
            }
        };
        base_path.clone_into(&mut self.base_path);
        self.files = if normalized {
            vec![
                LogFile::new(LogTable::LogContexts, join("duckdb_log_contexts.csv")),
                LogFile::new(LogTable::LogEntries, join("duckdb_log_entries.csv")),
            ]
        } else if ends_with_csv(base_path) {
            vec![LogFile::new(LogTable::AllLogs, base_path.to_owned())]
        } else {
            vec![LogFile::new(LogTable::LogEntries, join("duckdb_log_entries.csv"))]
        };
    }

    /// Whether a file was opened (`TableWriter::initialized`).
    fn is_initialized(&self) -> bool {
        self.files.iter().any(|file| file.file.is_some())
    }

    /// The next flush opens the files again.
    fn reinitialize(&mut self) {
        for file in &mut self.files {
            file.file = None;
        }
    }

    /// `CSVLogSink::FlushChunk`: opens the table's file if needed, also without rows, and
    /// appends `rows`.
    fn append(&mut self, table: LogTable, rows: &[Vec<Value>], delimiter: &str) -> Result<()> {
        let Some(target) = self.files.iter_mut().find(|file| file.table == table) else {
            return Err(missing_path_error());
        };
        let mut file = match target.file.take() {
            Some(file) => file,
            None => {
                let database = self
                    .database
                    .upgrade()
                    .ok_or_else(|| Error::internal("the log file is opened after the database closed"))?;
                let _opener = roastedduck_function::file_system::activate_opener(database.file_opener()?);
                target.open(delimiter)?
            }
        };
        let written = target.write(&mut file, rows, delimiter);
        target.file = Some(file);
        written
    }

    /// `FileLogSink::Truncate`: only the headers remain in the opened files.
    fn truncate(&mut self, delimiter: &str) -> Result<()> {
        use std::io::Seek as _;
        for target in &mut self.files {
            let Some(mut file) = target.file.take() else {
                continue;
            };
            file.set_len(0)
                .and_then(|()| file.rewind())
                .map_err(|error| target.write_error(&error))?;
            let header = target.table.column_names().join(delimiter);
            target.append(&mut file, header.as_bytes())?;
            target.file = Some(file);
        }
        Ok(())
    }
}

/// A `BufferingLogStorage`: entries collect in a buffer that is flushed into the storage
/// when it fills or at query boundaries.
#[derive(Debug)]
struct BufferingStorage {
    kind: StorageKind,
    /// Whether contexts are kept apart from the entries (`normalize_contexts`).
    normalize: bool,
    buffer_limit: usize,
    /// `only_flush_on_full_buffer`: a test option that disables the query-boundary flushes.
    only_flush_on_full_buffer: bool,
    buffer_entries: Vec<(LogEntry, RegisteredContext)>,
    buffer_contexts: Vec<RegisteredContext>,
    registered: HashSet<u64>,
    flush_contexts_on_next_entry_flush: bool,
    entries: Vec<LogEntry>,
    contexts: Vec<RegisteredContext>,
    files: LogFiles,
    /// The CSV delimiter of the stdout and file storages (`delim`).
    delimiter: String,
}

impl BufferingStorage {
    fn new(kind: StorageKind, database: Weak<DatabaseInstance>) -> Self {
        Self {
            kind,
            normalize: kind != StorageKind::Stdout,
            buffer_limit: if kind == StorageKind::Stdout {
                1
            } else {
                STANDARD_VECTOR_SIZE
            },
            only_flush_on_full_buffer: false,
            buffer_entries: Vec::new(),
            buffer_contexts: Vec::new(),
            registered: HashSet::new(),
            flush_contexts_on_next_entry_flush: false,
            entries: Vec::new(),
            contexts: Vec::new(),
            files: LogFiles {
                database,
                ..LogFiles::default()
            },
            delimiter: if kind == StorageKind::Stdout { "\t" } else { "," }.to_owned(),
        }
    }

    /// `LogStorage::GetStorageName`.
    const fn name(&self) -> &'static str {
        match self.kind {
            StorageKind::Memory => "InMemoryLogSink",
            StorageKind::Stdout => "StdOutLogSink",
            StorageKind::File => "FileLogSink",
        }
    }

    /// `BufferingLogStorage::WriteLogEntry`.
    fn write_entry(&mut self, entry: LogEntry, context: RegisteredContext) -> Result<()> {
        if self.registered.insert(context.id) && self.normalize {
            // `WriteLoggingContext`.
            if self.buffer_contexts.len() + 1 > self.buffer_limit.max(1) {
                self.flush_contexts()?;
            }
            self.buffer_contexts.push(context);
            self.flush_contexts_on_next_entry_flush = true;
        }
        self.buffer_entries.push((entry, context));
        if self.buffer_entries.len() >= self.buffer_limit {
            self.flush_entries()?;
            if self.normalize && self.flush_contexts_on_next_entry_flush {
                self.flush_contexts()?;
                self.flush_contexts_on_next_entry_flush = false;
            }
        }
        Ok(())
    }

    /// `FlushInternal` of the entries: they stay buffered if they cannot be written.
    fn flush_entries(&mut self) -> Result<()> {
        let denormalized = |(entry, context): &(LogEntry, RegisteredContext)| {
            let mut row = context.row();
            row.extend(entry.row().into_iter().skip(1));
            row
        };
        match self.kind {
            StorageKind::Memory => self
                .entries
                .extend(self.buffer_entries.drain(..).map(|(entry, _)| entry)),
            StorageKind::Stdout => {
                let mut out = ByteString::new();
                for row in self.buffer_entries.iter().map(denormalized) {
                    for (index, value) in row.iter().enumerate() {
                        if index > 0 {
                            out.push_bytes(&self.delimiter);
                        }
                        csv_field(value, &mut out)?;
                    }
                    out.push(b'\n');
                }
                if !out.is_empty() {
                    use std::io::Write as _;
                    std::io::stdout()
                        .lock()
                        .write_all(&out)
                        .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
                }
            }
            StorageKind::File => {
                let (table, rows): (_, Vec<Vec<Value>>) = if self.normalize {
                    let rows = self.buffer_entries.iter().map(|(entry, _)| entry.row());
                    (LogTable::LogEntries, rows.collect())
                } else {
                    let rows = self.buffer_entries.iter().map(denormalized);
                    (LogTable::AllLogs, rows.collect())
                };
                self.files.append(table, &rows, &self.delimiter)?;
            }
        }
        self.buffer_entries.clear();
        Ok(())
    }

    fn flush_contexts(&mut self) -> Result<()> {
        match self.kind {
            StorageKind::Memory => self.contexts.append(&mut self.buffer_contexts),
            StorageKind::File => {
                let rows: Vec<Vec<Value>> = self.buffer_contexts.iter().map(RegisteredContext::row).collect();
                self.files.append(LogTable::LogContexts, &rows, &self.delimiter)?;
            }
            StorageKind::Stdout => {}
        }
        self.buffer_contexts.clear();
        Ok(())
    }

    /// `FlushAll`: skipped with `only_flush_on_full_buffer`.
    fn flush_all(&mut self) -> Result<()> {
        if self.only_flush_on_full_buffer {
            return Ok(());
        }
        self.flush_all_internal()
    }

    fn flush_all_internal(&mut self) -> Result<()> {
        self.flush_entries()?;
        if self.normalize {
            self.flush_contexts()?;
        }
        Ok(())
    }

    /// `ResetAllBuffers` (also clears the in-memory log).
    fn reset(&mut self) {
        self.buffer_entries.clear();
        self.buffer_contexts.clear();
        self.entries.clear();
        self.contexts.clear();
        // `ResetLogBuffers`: a context is written again with the next entry that uses it, or
        // a truncated storage would keep entries whose context it no longer has.
        self.registered.clear();
    }

    /// `Truncate`.
    fn truncate(&mut self) -> Result<()> {
        self.reset();
        if self.kind == StorageKind::File {
            self.files.truncate(&self.delimiter)?;
        }
        Ok(())
    }

    /// `FileLogStorage::UpdateConfigInternal` and `BufferingLogStorage::UpdateConfig`.
    fn update_config(&mut self, config: &[(roastedduck_common::ByteString, Value)]) -> Result<()> {
        // Validate and cast the entire change before flushing, resetting
        // buffers or changing paths. An invalid later option leaves the
        // active sink, including its buffered entries, intact.
        let mut path = String::new();
        let mut normalize = None;
        let mut limit = None;
        let mut only_full = self.only_flush_on_full_buffer;
        let mut delimiter = None;
        for (key, value) in config {
            match key.to_ascii_lowercase().as_bytes() {
                b"path" if self.kind == StorageKind::File => path = value.to_varchar()?,
                b"normalize" if self.kind == StorageKind::File => normalize = value.as_bool(),
                b"buffer_size" => limit = Some(usize::try_from(value.default_cast_as_ubigint()?).unwrap_or(usize::MAX)),
                b"only_flush_on_full_buffer" => only_full = value.as_bool().unwrap_or(false),
                b"delim" if self.kind != StorageKind::Memory => delimiter = Some(value.to_varchar()?),
                _ => {
                    return Err(Error::invalid_input(roastedduck_common::byte_format!(
                        "Unrecognized log sink config option for sink: '{}': '{key}'",
                        self.name()
                    )));
                }
            }
        }
        let normalize = normalize.unwrap_or(self.normalize && !ends_with_csv(&path));
        if ends_with_csv(&path) && normalize {
            return Err(Error::new(
                ErrorKind::InvalidConfiguration,
                format!(
                    "Can not set path to '{path}' while normalize is true. Normalize will make DuckDB write \
                     multiple log files to more efficiently store log entries. Please specify a directory path \
                     instead of a csv file path, or set normalize to false."
                ),
            ));
        }
        if self.files.is_initialized() {
            // Entries with their contexts have no file in a directory. DuckDB ignores the new
            // path here, because it keeps writing to the open file.
            if !normalize && !path.is_empty() && !ends_with_csv(&path) {
                return Err(missing_path_error());
            }
            self.flush_all_internal()?;
        }
        let schema_changed = normalize != self.normalize;
        if schema_changed || limit.is_some() {
            self.reset();
        }
        if schema_changed || delimiter.is_some() {
            self.files.reinitialize();
        }
        self.normalize = normalize;
        if !path.is_empty() && (schema_changed || path != self.files.base_path) {
            self.files.set_paths(&path, normalize);
        }
        if let Some(limit) = limit {
            self.buffer_limit = limit;
        }
        if let Some(delimiter) = delimiter {
            self.delimiter = delimiter;
        }
        self.only_flush_on_full_buffer = only_full;
        Ok(())
    }

    /// `LogStorage::BindReplace` of `table`: for file storage the query reading it, after a
    /// flush; `None` reads the in-memory log.
    fn bind_replace(&mut self, table: LogTable) -> Result<Option<String>> {
        if self.kind != StorageKind::File {
            return Ok(None);
        }
        let enabled = if self.normalize {
            matches!(table, LogTable::LogEntries | LogTable::LogContexts)
        } else {
            table == LogTable::AllLogs
        };
        if !enabled {
            return Ok(None);
        }
        match table {
            LogTable::LogContexts => self.flush_contexts()?,
            _ => self.flush_entries()?,
        }
        let Some(path) = self.files.path(table) else {
            return Ok(None);
        };
        let select = if table == LogTable::AllLogs {
            "SELECT context_id, scope, connection_id, transaction_id, query_id, thread_id, timestamp, type, \
             log_level, message "
        } else {
            "SELECT *"
        };
        Ok(Some(format!(
            "{select} FROM read_csv_auto({}, columns={{{}}}, delim={})",
            roastedduck_types::identifier::sql_identifier(path),
            table.csv_columns(),
            roastedduck_types::identifier::write_quoted(&self.delimiter, '\'')
        )))
    }
}

/// `Value::GetValue<uint64_t>` for the storage options.
trait UbigintValue {
    fn default_cast_as_ubigint(&self) -> Result<u64>;
}

impl UbigintValue for Value {
    fn default_cast_as_ubigint(&self) -> Result<u64> {
        use roastedduck_function::cast::ValueCast;
        let value = self.default_cast_as(&LogicalType::UBIGINT)?;
        value
            .as_u64()
            .ok_or_else(|| Error::invalid_input("Failed to cast value: buffer_size"))
    }
}

/// The default log types (`LogManager::RegisterDefaultLogTypes`).
fn default_log_types() -> Vec<LogTypeInfo> {
    let simple = |name: &str, level| LogTypeInfo {
        name: name.to_owned(),
        level,
        structured_type: None,
    };
    let structured = |name: &str, level, fields: Vec<(&str, LogicalType)>| LogTypeInfo {
        name: name.to_owned(),
        level,
        structured_type: Some(LogicalType::struct_type(
            fields.into_iter().map(|(field, ty)| (field.into(), ty)).collect(),
        )),
    };
    let headers = || LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR);
    vec![
        simple("", LogLevel::Info),
        structured(
            "FileSystem",
            LogLevel::Trace,
            vec![
                ("fs", LogicalType::VARCHAR),
                ("path", LogicalType::VARCHAR),
                ("op", LogicalType::VARCHAR),
                ("bytes", LogicalType::BIGINT),
                ("pos", LogicalType::BIGINT),
            ],
        ),
        structured(
            "HTTP",
            LogLevel::Debug,
            vec![
                (
                    "request",
                    LogicalType::struct_type(vec![
                        ("type".to_owned().into(), LogicalType::VARCHAR),
                        ("url".to_owned().into(), LogicalType::VARCHAR),
                        ("start_time".to_owned().into(), LogicalType::TIMESTAMP_TZ),
                        ("duration_ms".to_owned().into(), LogicalType::BIGINT),
                        ("duration_us".to_owned().into(), LogicalType::BIGINT),
                        ("request_body_length".to_owned().into(), LogicalType::UBIGINT),
                        ("headers".to_owned().into(), headers()),
                    ]),
                ),
                (
                    "response",
                    LogicalType::struct_type(vec![
                        ("status".to_owned().into(), LogicalType::VARCHAR),
                        ("reason".to_owned().into(), LogicalType::VARCHAR),
                        ("headers".to_owned().into(), headers()),
                    ]),
                ),
            ],
        ),
        simple("QueryLog", LogLevel::Info),
        structured(
            "ProgressVerification",
            LogLevel::Info,
            vec![
                ("invariant", LogicalType::VARCHAR),
                ("operator", LogicalType::VARCHAR),
                ("pipeline", LogicalType::VARCHAR),
                ("detail", LogicalType::VARCHAR),
            ],
        ),
        structured(
            "AdaptiveFilter",
            LogLevel::Debug,
            vec![
                ("event", LogicalType::VARCHAR),
                ("file_path", LogicalType::VARCHAR),
                ("permutation", LogicalType::VARCHAR),
                ("info", headers()),
            ],
        ),
        structured(
            "ReadAheadBudget",
            LogLevel::Debug,
            vec![
                ("pending_bytes", LogicalType::UBIGINT),
                ("budget_bytes", LogicalType::UBIGINT),
                ("active_jobs", LogicalType::UBIGINT),
            ],
        ),
        structured(
            "AsyncTaskSchedule",
            LogLevel::Debug,
            vec![("pool", LogicalType::VARCHAR), ("task_count", LogicalType::BIGINT)],
        ),
        structured(
            "ParquetPrefetch",
            LogLevel::Debug,
            vec![
                ("file_path", LogicalType::VARCHAR),
                ("row_group_id", LogicalType::BIGINT),
                ("fully_filtered", LogicalType::BOOLEAN),
                ("strategy", LogicalType::VARCHAR),
                (
                    "prefetch_groups",
                    LogicalType::list(LogicalType::list(LogicalType::VARCHAR)),
                ),
                ("minimal_filters", LogicalType::list(LogicalType::VARCHAR)),
                ("accepted_column_gap", LogicalType::UBIGINT),
            ],
        ),
        structured(
            "PhysicalOperator",
            LogLevel::Debug,
            vec![
                ("operator_type", LogicalType::VARCHAR),
                ("parameters", headers()),
                ("class", LogicalType::VARCHAR),
                ("event", LogicalType::VARCHAR),
                ("info", headers()),
            ],
        ),
        structured(
            "Metrics",
            LogLevel::Info,
            vec![
                ("metric", LogicalType::VARCHAR),
                ("value", LogicalType::VARCHAR),
                ("start_time", LogicalType::TIMESTAMP_TZ),
                ("end_time", LogicalType::TIMESTAMP_TZ),
            ],
        ),
        // `ExternalResourceLogType` (DuckDB 2.0.1): one external resource callback.
        structured(
            crate::external_resources::LOG_TYPE,
            LogLevel::Info,
            vec![
                ("resource_type", LogicalType::VARCHAR),
                ("resource_name", LogicalType::VARCHAR),
                ("operation", LogicalType::VARCHAR),
                ("outcome", LogicalType::VARCHAR),
                ("error", LogicalType::VARCHAR),
                ("extra_info", headers()),
            ],
        ),
    ]
}

#[derive(Debug)]
struct ManagerState {
    config: LogConfig,
    next_context_id: u64,
    storage: BufferingStorage,
    /// The storages clients registered, by name (`registered_log_storages`).
    client_storages: Vec<(String, Arc<dyn LogStorage>)>,
    /// The client storage in use, if `config.storage` names one; it then receives the
    /// entries instead of `storage`.
    client_storage: Option<Arc<dyn LogStorage>>,
    /// The context of the database's global logger.
    global: RegisteredContext,
}

impl ManagerState {
    fn register(&mut self, context: LoggingContext) -> RegisteredContext {
        let registered = RegisteredContext {
            id: self.next_context_id,
            context,
        };
        self.next_context_id += 1;
        registered
    }

    /// Check at bind and again under the manager lock on execution. A
    /// prepared call may no longer have the file sink it was bound with.
    fn verify_path(&self, name: &str, options: &[(roastedduck_common::ByteString, Value)]) -> Result<()> {
        if name.eq_ignore_ascii_case(FILE_STORAGE)
            && self.config.storage != FILE_STORAGE
            && !options.iter().any(|(key, value)| {
                key.eq_ignore_ascii_case("path")
                    && !value.is_null()
                    && value.to_varchar().is_ok_and(|path| !path.is_empty())
            })
        {
            return Err(Error::invalid_input(
                "Cannot enable 'file' log storage without a valid path. Provide one via storage_path, e.g. CALL \
                 enable_logging(storage='file', storage_path='mylog.csv');",
            ));
        }
        Ok(())
    }

    fn set_storage(&mut self, name: &str, options: &[(roastedduck_common::ByteString, Value)]) -> Result<()> {
        use roastedduck_function::file_system::{DISABLED_FILE_SYSTEMS_KEY, DisabledFileSystems, opener};

        let lower = name.to_lowercase();
        if !options.is_empty()
            && self
                .client_storages
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case(&lower))
        {
            return Err(Error::invalid_input(format!(
                "Log sink '{name}' does not support passing configuration"
            )));
        }
        if self.config.storage == lower {
            return if options.is_empty() {
                Ok(())
            } else {
                self.storage.update_config(options)
            };
        }
        if lower == FILE_STORAGE
            && opener()
                .and_then(|client| client.object_cache())
                .and_then(|cache| cache.get::<DisabledFileSystems>(DISABLED_FILE_SYSTEMS_KEY))
                .is_some_and(|disabled| disabled.verify_enabled("LocalFileSystem").is_err())
        {
            return Err(Error::new(
                ErrorKind::InvalidConfiguration,
                "Can not enable file logging with the LocalFileSystem disabled",
            ));
        }
        let kind = match lower.as_str() {
            MEMORY_STORAGE => Some(StorageKind::Memory),
            STDOUT_STORAGE => Some(StorageKind::Stdout),
            FILE_STORAGE => Some(StorageKind::File),
            _ => None,
        };
        let client_storage = match kind {
            Some(_) => None,
            None => Some(
                self.client_storages
                    .iter()
                    .find(|(registered, _)| registered.eq_ignore_ascii_case(&lower))
                    .map(|(_, storage)| Arc::clone(storage))
                    .ok_or_else(|| {
                        Error::invalid_input(format!("Log sink '{name}' is not yet registered"))
                    })?,
            ),
        };
        // Prepare the new sink before releasing the existing one. No
        // cloning of the potentially large memory log is necessary.
        let mut replacement = BufferingStorage::new(
            kind.unwrap_or(StorageKind::Memory),
            self.storage.files.database.clone(),
        );
        if !options.is_empty() {
            replacement.update_config(options)?;
        }
        self.storage.flush_all()?;
        self.storage = replacement;
        self.client_storage = client_storage;
        self.config.storage = lower;
        Ok(())
    }
}

/// Whether `name` is one of the logging options, which configure the log manager.
pub(crate) fn is_logging_setting(name: &str) -> bool {
    matches!(
        name.to_lowercase().as_str(),
        "enable_logging"
            | "logging_level"
            | "logging_mode"
            | "logging_sink"
            | "logging_storage"
            | "enabled_log_types"
            | "disabled_log_types"
            | "warnings_as_errors"
    )
}

/// `StringUtil::Split(value, ",")`: empty parts dropped.
fn split_types(value: &Value) -> Result<Vec<String>> {
    let text = value.to_varchar()?;
    let mut types: Vec<String> = Vec::new();
    for part in text.split(',').filter(|part| !part.is_empty()) {
        if !types.iter().any(|existing| existing == part) {
            types.push(part.to_owned());
        }
    }
    Ok(types)
}

/// `SET`/`RESET` of a logging option (the `SetGlobal`/`ResetGlobal` of DuckDB's
/// `EnableLogging`, `LoggingLevel`, `LoggingMode`, `LoggingStorage`, `EnabledLogTypes`
/// and `DisabledLogTypes`).
pub(crate) fn apply_setting(manager: &LogManager, name: &str, value: Option<&Value>) -> Result<()> {
    use roastedduck_function::cast::ValueCast;
    match (name.to_lowercase().as_str(), value) {
        ("enable_logging", Some(value)) => {
            let enabled = value
                .default_cast_as(&LogicalType::BOOLEAN)?
                .as_bool()
                .unwrap_or(false);
            manager.set_enabled(enabled);
        }
        ("enable_logging", None) => manager.set_enabled(false),
        ("logging_level", Some(value)) => manager.set_level(LogLevel::parse(&value.to_varchar()?)?),
        ("logging_level", None) => manager.set_level(LogLevel::Info),
        ("logging_mode", Some(value)) => manager.set_mode(LogMode::parse(&value.to_varchar()?)?),
        ("logging_mode", None) => manager.set_mode(LogMode::LevelOnly),
        ("logging_sink" | "logging_storage", Some(value)) => manager.set_storage(&value.to_varchar()?)?,
        ("logging_sink" | "logging_storage", None) => manager.set_storage(MEMORY_STORAGE)?,
        ("enabled_log_types", Some(value)) => manager.set_enabled_log_types(split_types(value)?),
        ("enabled_log_types", None) => manager.set_enabled_log_types(Vec::new()),
        ("disabled_log_types", Some(value)) => manager.set_disabled_log_types(split_types(value)?),
        ("disabled_log_types", None) => manager.set_disabled_log_types(Vec::new()),
        ("warnings_as_errors", Some(value)) => {
            let enabled = value
                .default_cast_as(&LogicalType::BOOLEAN)?
                .as_bool()
                .unwrap_or(false);
            // `WarningsAsErrorsSetting::OnSet`.
            if enabled && !manager.config().enabled {
                return Err(Error::new(
                    roastedduck_common::ErrorKind::InvalidInput,
                    "Cannot set 'warnings_as_errors=true'; no logger is available. To solve, run: 'SET \
                     enable_logging=true;'",
                ));
            }
            manager
                .warnings_as_errors
                .store(enabled, std::sync::atomic::Ordering::Relaxed);
        }
        ("warnings_as_errors", None) => manager
            .warnings_as_errors
            .store(false, std::sync::atomic::Ordering::Relaxed),
        _ => {}
    }
    Ok(())
}

/// The current value of a logging option (their `GetSetting`); `enable_logging` reads as
/// an INTEGER, as DuckDB's `bool` converts to `Value(int32_t)`.
pub(crate) fn setting_value(config: &LogConfig, name: &str) -> Option<Value> {
    Some(match name {
        "enable_logging" => Value::integer(i32::from(config.enabled)),
        "logging_level" => Value::varchar(config.level.name()),
        "logging_mode" => Value::varchar(config.mode.name()),
        "logging_sink" | "logging_storage" => Value::varchar(&config.storage),
        "enabled_log_types" => Value::varchar(config.enabled_log_types.join(",")),
        "disabled_log_types" => Value::varchar(config.disabled_log_types.join(",")),
        _ => return None,
    })
}

/// The database's log manager (DuckDB's `LogManager`).
#[derive(Debug)]
pub(crate) struct LogManager {
    state: Mutex<ManagerState>,
    /// The registered log types. They have a lock of their own: opening a log file under
    /// `state` can load an extension, which registers its types.
    log_types: Mutex<Vec<LogTypeInfo>>,
    /// `warnings_as_errors`: warnings are raised as errors instead of logged.
    warnings_as_errors: std::sync::atomic::AtomicBool,
}

/// The microseconds since 1970.
pub(crate) fn now_micros() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
    })
}

impl Default for LogManager {
    /// `LogManager::Initialize`: the global logger gets the first context.
    fn default() -> Self {
        let mut state = ManagerState {
            config: LogConfig::default(),
            next_context_id: 0,
            storage: BufferingStorage::new(StorageKind::Memory, Weak::new()),
            client_storages: Vec::new(),
            client_storage: None,
            global: RegisteredContext {
                id: 0,
                context: LoggingContext::new(ContextScope::Database),
            },
        };
        state.global = state.register(LoggingContext::new(ContextScope::Database));
        Self {
            state: Mutex::new(state),
            log_types: Mutex::new(default_log_types()),
            warnings_as_errors: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

impl LogManager {
    /// Sets the database whose file system opens the log files.
    pub(crate) fn set_database(&self, database: Weak<DatabaseInstance>) {
        self.lock().storage.files.database = database;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ManagerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `LogManager::CreateLogger`: a context is registered whether or not logging is on.
    pub(crate) fn create_logger(&self, context: LoggingContext) -> Logger {
        let mut state = self.lock();
        let context = state.register(context);
        Logger {
            context,
            config: state.config.enabled.then(|| state.config.clone()),
        }
    }

    /// `LogManager::GetConfig`.
    pub(crate) fn config(&self) -> LogConfig {
        self.lock().config.clone()
    }

    /// `LogManager::WriteLogEntry`.
    fn write_entry(
        &self,
        context: RegisteredContext,
        log_type: &str,
        level: LogLevel,
        message: &[u8],
    ) -> Result<()> {
        if level == LogLevel::Warning && self.warnings_as_errors.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(Error::invalid_input(ByteString::from(message)));
        }
        let timestamp = now_micros();
        let mut state = self.lock();
        if let Some(storage) = &state.client_storage {
            storage.write_log_entry(timestamp, level, log_type, message);
            return Ok(());
        }
        let entry = LogEntry {
            context_id: context.id,
            timestamp,
            log_type: log_type.to_owned(),
            level,
            message: message.into(),
        };
        state.storage.write_entry(entry, context)
    }

    /// `LogManager::RegisterLogStorage`: returns `false`, registering nothing, if a
    /// storage of that name was registered before.
    pub(crate) fn register_storage(&self, name: &str, storage: Arc<dyn LogStorage>) -> bool {
        let mut state = self.lock();
        if state
            .client_storages
            .iter()
            .any(|(registered, _)| registered.eq_ignore_ascii_case(name))
        {
            return false;
        }
        state.client_storages.push((name.to_owned(), storage));
        true
    }

    /// `TransactionLogType::ConstructLogMessage` at `WALStartCheckpoint`, including
    /// the final checkpoint when there is no longer a connection logger.
    pub(crate) fn log_checkpoint_start(&self, database: &[u8], id: u64) {
        if !self.global_should_log("Transaction", LogLevel::Debug) {
            return;
        }
        let message = Value::struct_value(vec![
            ("database".into(), Value::bytes(LogicalType::VARCHAR, database)),
            ("type".into(), Value::varchar("Start Checkpoint")),
            ("transaction_id".into(), if id == u64::MAX { Value::default() } else { Value::ubigint(id) }),
        ]);
        if let Ok(text) = message.to_varchar_bytes() {
            self.log_global("Transaction", LogLevel::Debug, text);
        }
    }

    /// Logs `message` with the database's global logger if it logs the type at that
    /// level (DuckDB's `DUCKDB_LOG_INTERNAL` on the database); a failure to log is
    /// ignored, as the `catch (...)` around such calls does.
    pub(crate) fn log_global(&self, log_type: &str, level: LogLevel, message: impl AsRef<[u8]>) {
        if self.global_should_log(log_type, level) {
            let _ = self.write_entry(self.global_context(), log_type, level, message.as_ref());
        }
    }

    /// Unlike background logging, a statement warning can be promoted
    /// to an error by `warnings_as_errors`.
    pub(crate) fn warn_global(&self, message: impl AsRef<[u8]>) -> Result<()> {
        if self.global_should_log("", LogLevel::Warning) {
            self.write_entry(self.global_context(), "", LogLevel::Warning, message.as_ref())?;
        }
        Ok(())
    }

    /// `LogManager::Flush`.
    pub(crate) fn flush(&self) -> Result<()> {
        self.lock().storage.flush_all()
    }

    /// `LogManager::TruncateLogStorage`.
    pub(crate) fn truncate(&self) -> Result<()> {
        self.lock().storage.truncate()
    }

    /// The query reading `table` from the storage, if it is not in memory.
    pub(crate) fn bind_replace(&self, table: LogTable) -> Result<Option<String>> {
        let mut state = self.lock();
        if state.client_storage.is_some() {
            return Ok(None);
        }
        state.storage.bind_replace(table)
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.lock().config.enabled = enabled;
    }

    pub(crate) fn set_mode(&self, mode: LogMode) {
        self.lock().config.mode = mode;
    }

    pub(crate) fn set_level(&self, level: LogLevel) {
        self.lock().config.level = level;
    }

    pub(crate) fn set_enabled_log_types(&self, types: Vec<String>) {
        self.lock().config.enabled_log_types = types;
    }

    pub(crate) fn set_disabled_log_types(&self, types: Vec<String>) {
        self.lock().config.disabled_log_types = types;
    }

    // Log before acquiring the manager lock: the global logger takes that lock too.
    fn resolve_sink_name<'a>(&self, name: &'a str) -> &'a str {
        if name.eq_ignore_ascii_case("shell_log_storage") {
            self.log_global(
                "",
                LogLevel::Warning,
                "The log sink 'shell_log_storage' has been renamed to 'shell_log_sink', the old name is deprecated",
            );
            "shell_log_sink"
        } else {
            name
        }
    }

    /// `LogManager::SetLogStorage` (`SET logging_storage`).
    pub(crate) fn set_storage(&self, name: &str) -> Result<()> {
        let name = self.resolve_sink_name(name);
        let mut state = self.lock();
        if name.eq_ignore_ascii_case(FILE_STORAGE) && state.config.storage != FILE_STORAGE {
            return Err(Error::new(
                ErrorKind::InvalidConfiguration,
                "Cannot select 'file' log sink via 'SET logging_sink' because it requires a path. Use CALL \
                 enable_logging(storage='file', storage_path='...') instead.",
            ));
        }
        state.set_storage(name, &[])
    }

    pub(crate) fn verify_path(
        &self,
        name: &str,
        options: &[(roastedduck_common::ByteString, Value)],
    ) -> Result<()> {
        self.lock().verify_path(name, options)
    }

    /// Commit the sink and logger settings together, with all fallible
    /// work performed before exposing either change to other threads.
    pub(crate) fn enable(
        &self,
        mut config: LogConfig,
        types: &[String],
        options: &[(roastedduck_common::ByteString, Value)],
    ) -> Result<()> {
        config.storage = self.resolve_sink_name(&config.storage).to_lowercase();
        let mut state = self.lock();
        state.verify_path(&config.storage, options)?;
        config.enabled = true;
        if types.is_empty() {
            config.mode = LogMode::LevelOnly;
        } else {
            config.mode = LogMode::EnableSelected;
            config.level = LogLevel::Fatal;
            for name in types {
                let found = self
                    .lookup_log_type(name)
                    .ok_or_else(|| Error::invalid_input(format!("Unknown log type: '{name}'")))?;
                if !config.enabled_log_types.contains(&found.name) {
                    config.enabled_log_types.push(found.name);
                }
                config.level = config.level.min(found.level);
            }
        }
        state.set_storage(&config.storage, options)?;
        state.config = config;
        Ok(())
    }

    pub(crate) fn register_type(&self, info: LogTypeInfo) {
        let mut log_types = self.log_types.lock().unwrap_or_else(PoisonError::into_inner);
        if !log_types
            .iter()
            .any(|log_type| log_type.name.eq_ignore_ascii_case(&info.name))
        {
            log_types.push(info);
        }
    }

    /// `LogManager::LookupLogType`.
    pub(crate) fn lookup_log_type(&self, name: &str) -> Option<LogTypeInfo> {
        self.log_types
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|log_type| log_type.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    /// The flushed rows of `table` (`InMemoryLogSink::Scan`), which only the memory sink has
    /// (`CanScan`).
    pub(crate) fn scan(&self, table: LogTable) -> Result<Vec<Vec<Value>>> {
        let state = self.lock();
        if state.storage.kind != StorageKind::Memory || state.client_storage.is_some() {
            return Err(Error::new(
                ErrorKind::InvalidConfiguration,
                format!(
                    "Log sink '{}' does not support this query. Select a queryable sink, such as 'memory' or \
                     'file', before generating logs.",
                    state.config.storage
                ),
            ));
        }
        Ok(if table == LogTable::LogContexts {
            state.storage.contexts.iter().map(RegisteredContext::row).collect()
        } else {
            state.storage.entries.iter().map(LogEntry::row).collect()
        })
    }

    /// The global logger's `ShouldLog` (it follows the live configuration).
    pub(crate) fn global_should_log(&self, log_type: &str, level: LogLevel) -> bool {
        let state = self.lock();
        state.config.enabled && state.config.should_log(log_type, level)
    }

    fn global_context(&self) -> RegisteredContext {
        self.lock().global
    }
}

/// A logger with the configuration of when it was made (`ThreadSafeLogger`; `None` is a
/// `NopLogger`).
#[derive(Clone, Debug)]
pub(crate) struct Logger {
    context: RegisteredContext,
    config: Option<LogConfig>,
}

/// The loggers of a connection: its current per-query logger and the database's global
/// logger.
#[derive(Debug)]
pub(crate) struct ConnectionLogger {
    pub manager: Arc<LogManager>,
    current: Mutex<Logger>,
}

impl ConnectionLogger {
    pub(crate) fn new(manager: Arc<LogManager>, context: LoggingContext) -> Self {
        let logger = manager.create_logger(context);
        Self {
            manager,
            current: Mutex::new(logger),
        }
    }

    /// Replaces the connection's logger (at query boundaries).
    pub(crate) fn refresh(&self, context: LoggingContext) {
        let logger = self.manager.create_logger(context);
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = logger;
    }

    fn current(&self) -> Logger {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ClientLogger for ConnectionLogger {
    fn should_log(&self, scope: LogScope, log_type: &str, level: LogLevel) -> bool {
        match scope {
            LogScope::Database => self.manager.global_should_log(log_type, level),
            LogScope::Connection => self
                .current()
                .config
                .is_some_and(|config| config.should_log(log_type, level)),
        }
    }

    fn write_log_bytes(
        &self,
        scope: LogScope,
        log_type: &str,
        level: LogLevel,
        message: &[u8],
    ) -> Result<()> {
        let context = match scope {
            LogScope::Database => self.manager.global_context(),
            LogScope::Connection => self.current().context,
        };
        self.manager.write_entry(context, log_type, level, message)
    }

    fn lookup_log_type(&self, name: &str) -> Option<LogTypeInfo> {
        self.manager.lookup_log_type(name)
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
