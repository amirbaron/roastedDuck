//! The Rust engine (`roastedduck`).
//!
//! Where `roastedduck` does not expose an equivalent of a DuckDB runner hook yet, this backend does the
//! closest thing it can and the gap is noted on the method.

use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use roastedduck::{
    AccessMode, ClientSessionSnapshot, Config, ConfigurationSnapshot, Connection, Database, ErrorKind,
    LogicalType, LogicalTypeId, MaterializedResult, QueryResultMemoryType, Streaming, Value,
};

use super::{ColumnClass, Engine, ExtensionLoad, QueryResult, RequireSetting, UserVariable};
use crate::compare::numeric;

/// Default `default_block_size` (DuckDB's `DEFAULT_BLOCK_ALLOC_SIZE`).
const DEFAULT_BLOCK_SIZE: u64 = 262_144;

/// The `roastedduck` engine.
#[derive(Debug)]
pub struct RustEngine {
    build_directory: String,
}

impl RustEngine {
    /// `build_directory` is what `{BUILD_DIRECTORY}` expands to in test files.
    pub fn new(build_directory: impl Into<String>) -> Self {
        roastedduck_capi::register_extension_loader();
        Self {
            build_directory: build_directory.into(),
        }
    }

    /// Runs `sql` on `connection` and returns the first column of every row as text.
    fn query_column(connection: &mut Connection, sql: &str) -> Result<Vec<Value>, String> {
        let result = connection.query(sql).map_err(|error| error.to_string())?;
        let mut values = Vec::new();
        for chunk in result.chunks() {
            let chunk = chunk.map_err(|error| error.to_string())?;
            for row in 0..chunk.len() {
                values.push(chunk.column(0).get_value(row));
            }
        }
        Ok(values)
    }
}

/// Quotes `text` as a SQL string literal.
fn sql_string(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `ExtensionHelper::IsFullPath`.
fn is_full_path(extension: &str) -> bool {
    extension.contains(['.', '/', '\\'])
}

/// The state shared with the `QueryWatchdog` thread: whether the query finished.
#[derive(Debug, Default)]
struct WatchdogState {
    done: Mutex<bool>,
    wake: Condvar,
}

impl WatchdogState {
    /// Waits up to `timeout` for the query to finish; `true` if it did.
    fn wait_done(&self, timeout: Duration) -> bool {
        let done = self.done.lock().unwrap_or_else(PoisonError::into_inner);
        let (done, _) = self
            .wake
            .wait_timeout_while(done, timeout, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
        *done
    }

    fn finish(&self) {
        *self.done.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.wake.notify_all();
    }
}

/// A `roastedduck` query outcome.
#[derive(Debug)]
pub struct RustResult {
    outcome: Result<MaterializedResult, String>,
}

impl RustResult {
    fn result(&self) -> Option<&MaterializedResult> {
        self.outcome.as_ref().ok()
    }

    fn logical_type(&self, column: usize) -> Option<&LogicalType> {
        self.result().and_then(|result| result.types().get(column))
    }
}

impl QueryResult for RustResult {
    fn error(&self) -> Option<&str> {
        self.outcome.as_ref().err().map(String::as_str)
    }

    fn column_count(&self) -> usize {
        self.result().map_or(0, MaterializedResult::column_count)
    }

    fn row_count(&self) -> usize {
        self.result().map_or(0, MaterializedResult::row_count)
    }

    fn column_name(&self, column: usize) -> &[u8] {
        self.result()
            .and_then(|result| result.names().get(column))
            .map_or(b"".as_slice(), |name| name.as_bytes())
    }

    fn column_type(&self, column: usize) -> String {
        self.logical_type(column)
            .map(ToString::to_string)
            .unwrap_or_default()
    }

    fn column_class(&self, column: usize) -> ColumnClass {
        self.logical_type(column)
            .map_or(ColumnClass::Other, |ty| match ty.id() {
                LogicalTypeId::Boolean => ColumnClass::Boolean,
                _ if is_numeric(ty.id()) => ColumnClass::Numeric,
                _ => ColumnClass::Other,
            })
    }
}

/// `LogicalType::IsNumeric`.
fn is_numeric(id: LogicalTypeId) -> bool {
    use LogicalTypeId as L;
    matches!(
        id,
        L::TinyInt
            | L::SmallInt
            | L::Integer
            | L::BigInt
            | L::HugeInt
            | L::Float
            | L::Double
            | L::Decimal
            | L::UTinyInt
            | L::USmallInt
            | L::UInteger
            | L::UBigInt
            | L::UHugeInt
    )
}

/// Whether `ty` is or contains the JSON type (the only type with extension casts).
fn contains_json(ty: &LogicalType) -> bool {
    match ty.id() {
        LogicalTypeId::Varchar => ty.alias().is_some_and(|alias| alias == "JSON"),
        LogicalTypeId::List => ty.child_type().is_some_and(contains_json),
        LogicalTypeId::Array => ty.array_child().is_some_and(|(child, _)| contains_json(child)),
        LogicalTypeId::Map => ty
            .map_key_value()
            .is_some_and(|(key, value)| contains_json(key) || contains_json(value)),
        LogicalTypeId::Struct => ty
            .struct_children()
            .is_some_and(|children| children.iter().any(|(_, child)| contains_json(child))),
        LogicalTypeId::Union => ty
            .union_members()
            .is_some_and(|members| members.iter().any(|(_, member)| contains_json(member))),
        _ => false,
    }
}

/// `TestResultHelper::SQLLogicTestConvertValue`.
fn convert_value(value: &Value, original_sqlite_test: bool) -> Result<String, String> {
    if value.is_null() {
        return Ok("NULL".to_owned());
    }
    let ty = value.logical_type();
    if original_sqlite_test {
        match ty.id() {
            LogicalTypeId::Float | LogicalTypeId::Double => {
                let float = value.as_f64().ok_or("FLOAT value without payload")?;
                return numeric::float_to_bigint(float).map(|v| v.to_string());
            }
            LogicalTypeId::Decimal => {
                let (_, scale) = ty.decimal_properties().ok_or("DECIMAL type without properties")?;
                let unscaled = value.as_i128().ok_or("DECIMAL value without payload")?;
                return numeric::decimal_to_bigint(unscaled, scale).map(|v| v.to_string());
            }
            _ => {}
        }
    }
    if ty.id() == LogicalTypeId::Boolean {
        return Ok(if value.as_bool() == Some(true) { "1" } else { "0" }.to_owned());
    }
    let text = value.to_varchar().map_err(|error| error.to_string())?;
    Ok(if text.is_empty() {
        "(empty)".to_owned()
    } else {
        text.replace('\0', "\\0")
    })
}

fn option<'a>(config: &'a Config, name: &str) -> Option<&'a Value> {
    config
        .options
        .iter()
        .rev()
        .find(|(option, _)| option.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

fn option_u64(config: &Config, name: &str) -> Option<u64> {
    let value = option(config, name)?;
    if let Some(flag) = value.as_bool() {
        return Some(u64::from(flag));
    }
    if let Some(number) = value.as_i128() {
        return u64::try_from(number).ok();
    }
    let text = value.to_varchar().ok()?;
    match text.to_ascii_lowercase().as_str() {
        "true" => Some(1),
        "false" => Some(0),
        other => other.parse().ok(),
    }
}

impl Engine for RustEngine {
    type Config = ConfigurationSnapshot;
    type Database = Database;
    type Connection = Connection;
    type Result = RustResult;
    type Session = ClientSessionSnapshot;

    fn name(&self) -> &'static str {
        "rust"
    }

    fn build_directory(&self) -> &str {
        &self.build_directory
    }

    /// `GetTestConfig()` expressed as settings (`abort_on_wal_failure` is the
    /// `debug_abort_on_wal_failure` setting in 2.0.1). Gap: `roastedduck::Config` has no fields
    /// yet for the non-setting options `checkpoint_on_shutdown` and `debug_initialize`.
    ///
    /// `SLT_THREADS=<n>` runs every database with `threads = n` (to check that results do
    /// not depend on the number of threads).
    fn test_config(&self) -> Result<ConfigurationSnapshot, String> {
        let mut config = Config {
            load_extensions: false,
            ..Config::default()
        }
        .with_option("checkpoint_threshold", Value::varchar("0b"))
        .with_option("allow_unsigned_extensions", Value::boolean(true))
        .with_option("default_block_size", Value::ubigint(DEFAULT_BLOCK_SIZE))
        .with_option("debug_abort_on_wal_failure", Value::boolean(true))
        .with_option("debug_verify_vector", Value::varchar("NONE"));
        if let Ok(threads) = std::env::var("SLT_THREADS") {
            let threads: u64 = threads
                .parse()
                .map_err(|_| format!("SLT_THREADS must be a number, got {threads:?}"))?;
            config = config.with_option("threads", Value::ubigint(threads));
        }
        Ok(config.into())
    }

    fn set_option(&self, config: &mut ConfigurationSnapshot, name: &str, value: &str) -> Result<(), String> {
        config
            .config_mut()
            .options
            .push((name.to_owned(), Value::varchar(value)));
        Ok(())
    }

    /// Whether `Config::set_option_by_name` recognizes `name` (an unknown option makes every
    /// database fail to open).
    fn knows_option(&self, name: &str) -> bool {
        let mut probe = Config::default();
        probe.set_option_by_name(name, Value::varchar("")).is_err() || probe.unrecognized_options.is_empty()
    }

    /// Gap: `use_temporary_directory` has no `roastedduck::Config` equivalent yet.
    fn set_read_only(&self, config: &mut ConfigurationSnapshot, read_only: bool) {
        config.config_mut().access_mode = if read_only {
            AccessMode::ReadOnly
        } else {
            AccessMode::Automatic
        };
    }

    fn set_storage_version(&self, config: &mut ConfigurationSnapshot, version: &str) -> Result<(), String> {
        config.config_mut().options.push((
            "storage_compatibility_version".to_owned(),
            Value::varchar(version),
        ));
        Ok(())
    }

    /// The storage version the database uses now, set at open or by a global `SET`
    /// (`runner.db->instance->config.options.serialization_compatibility`).
    fn inherit_storage_version(&self, config: &mut ConfigurationSnapshot, database: &Database) {
        let snapshot = database.configuration_snapshot();
        let current = option(snapshot.config(), "storage_compatibility_version").cloned();
        if let Some(version) = current {
            config
                .config_mut()
                .options
                .push(("storage_compatibility_version".to_owned(), version));
        }
    }

    fn setting(&self, config: &ConfigurationSnapshot, setting: RequireSetting) -> u64 {
        let (name, default) = match setting {
            RequireSetting::DefaultBlockSize => ("default_block_size", DEFAULT_BLOCK_SIZE),
            RequireSetting::AutoloadKnownExtensions => ("autoload_known_extensions", 0),
            RequireSetting::AllowUnsignedExtensions => ("allow_unsigned_extensions", 0),
            RequireSetting::VacuumRebuildIndexes => ("vacuum_rebuild_indexes", 0),
        };
        option_u64(config.config(), name).unwrap_or(default)
    }

    /// Gap: the driver's static `debug_fs` test extension has no `roastedduck` equivalent, so
    /// `require debug_fs` skips.
    fn open(&self, path: &str, config: &mut ConfigurationSnapshot) -> Result<Database, String> {
        Database::open_from_snapshot(path, config).map_err(|error| error.to_string())
    }

    /// Runs the C++ check (`use_temporary_directory`, the `.tmp` default, external access) on a
    /// short-lived connection and changes the global `temp_directory` with `SET`.
    fn configure_default_temp_directory(
        &self,
        database: &Database,
        config: &ConfigurationSnapshot,
        path: &str,
        temp_directory: &str,
    ) -> Result<(), String> {
        // `load ... readonly` is the only thing that clears use_temporary_directory.
        if !path.is_empty() || config.config().access_mode == AccessMode::ReadOnly {
            return Ok(());
        }
        let mut connection = database.connect().map_err(|error| error.to_string())?;
        let current = Self::query_column(&mut connection, "SELECT current_setting('temp_directory')")?;
        let external = Self::query_column(&mut connection, "SELECT current_setting('enable_external_access')")?;
        let is_default = current
            .first()
            .is_some_and(|value| value.to_varchar().is_ok_and(|text| text == ".tmp"));
        if !is_default || external.first().and_then(Value::as_bool) != Some(true) {
            return Ok(());
        }
        connection
            .query(format!("SET temp_directory={}", sql_string(temp_directory)))
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// The linked (built-in) extensions, then, like the C++ runner, the build's local repository
    /// (`<build>/repository/<version>/<platform>/<name>.duckdb_extension`).
    fn load_extension(&self, database: &Database, name: &str) -> Result<ExtensionLoad, String> {
        match database.load_extension(name).map_err(|error| error.to_string())? {
            roastedduck::ExtensionLoad::Loaded => return Ok(ExtensionLoad::Loaded),
            // The C++ ExtensionHelper::LoadExtension returns NOT_LOADED for every name absent
            // from its linked extensions, including unknown names. Preserve that harness behavior
            // without changing the public Rust Database API's Unknown distinction.
            roastedduck::ExtensionLoad::NotAvailable | roastedduck::ExtensionLoad::Unknown => {}
        }
        let path = if is_full_path(name) {
            name.to_owned()
        } else {
            format!(
                "{}/repository/{}/{}/{}.duckdb_extension",
                self.build_directory,
                Database::library_version(),
                roastedduck::external_extensions::platform(),
                name.to_ascii_lowercase()
            )
        };
        let loaded = database
            .connect()
            .and_then(|mut connection| connection.load_extension(path.as_bytes()));
        Ok(if loaded.is_ok() {
            ExtensionLoad::Loaded
        } else {
            ExtensionLoad::NotLoaded
        })
    }

    fn connect(&self, database: &Database) -> Result<Connection, String> {
        database.connect().map_err(|error| error.to_string())
    }

    /// Gap: `roastedduck` has no client configuration (progress bar) yet.
    fn configure_test_client(&self, _connection: &mut Connection) {}

    /// Gap: `roastedduck` has no public `RefreshSearchPath`; its connections resolve extension
    /// schemas when they bind.
    fn refresh_search_path(&self, _connection: &mut Connection) {}

    /// Reads the variable through SQL on `connection` (`duckdb_variables()`, `getvariable`).
    fn user_variable(
        &self,
        connection: &mut Connection,
        name: &str,
        as_list: bool,
    ) -> Result<UserVariable, String> {
        let quoted = sql_string(name);
        let defined = Self::query_column(
            connection,
            &format!("SELECT count(*) FROM duckdb_variables() WHERE lower(name) = lower({quoted})"),
        )?;
        if defined.first().and_then(Value::as_i128).unwrap_or(0) == 0 {
            return Ok(UserVariable::Undefined);
        }
        if !as_list {
            let value = Self::query_column(connection, &format!("SELECT getvariable({quoted})"))?;
            let text = value
                .first()
                .map_or(Ok("NULL".to_owned()), Value::to_varchar)
                .map_err(|error| error.to_string())?;
            return Ok(UserVariable::Values(vec![text]));
        }
        let value = Self::query_column(connection, &format!("SELECT CAST(getvariable({quoted}) AS VARCHAR[])"))?;
        let Some(list) = value.first().filter(|value| !value.is_null()) else {
            return Ok(UserVariable::Null);
        };
        let children = list.children().unwrap_or_default();
        children
            .iter()
            .map(|child| {
                if child.is_null() {
                    Ok(String::new())
                } else {
                    child.to_varchar().map_err(|error| error.to_string())
                }
            })
            .collect::<Result<_, _>>()
            .map(UserVariable::Values)
    }

    fn query(&self, connection: &mut Connection, sql: &str) -> RustResult {
        self.query_with_timeout(connection, sql, 0.0).0
    }

    /// The `QueryWatchdog` interrupts through the connection's `ClientHandle` every 100 ms once
    /// the timeout passed. A query clears the interrupt flag when it starts, so a late interrupt
    /// cannot leak into the next statement.
    fn query_with_timeout(&self, connection: &mut Connection, sql: &str, timeout_seconds: f64) -> (RustResult, bool) {
        // Like DuckDB's runner (`Command::ExecuteQuery`): materialized, buffer-managed. SQL with
        // invalid UTF-8 from the test file goes in as its raw bytes (`Connection::query`, the
        // only byte entry point, keeps the result in memory).
        let run = |connection: &mut Connection| match crate::text::encode_lossless(sql) {
            std::borrow::Cow::Owned(bytes) => connection.query(bytes),
            std::borrow::Cow::Borrowed(_) => connection.query_with(sql, QueryResultMemoryType::BufferManaged),
        };
        if timeout_seconds.is_nan() || timeout_seconds <= 0.0 {
            let outcome = run(connection);
            return (
                RustResult {
                    outcome: outcome.map_err(|error| error.to_string()),
                },
                false,
            );
        }
        let client = connection.client_handle();
        let state = Arc::new(WatchdogState::default());
        let (outcome, fired) = std::thread::scope(|scope| {
            let watchdog = scope.spawn(|| {
                if state.wait_done(Duration::from_secs_f64(timeout_seconds)) {
                    return false;
                }
                loop {
                    client.interrupt();
                    if state.wait_done(Duration::from_millis(100)) {
                        return true;
                    }
                }
            });
            let outcome = run(connection);
            state.finish();
            (outcome, watchdog.join().unwrap_or(false))
        });
        let timed_out = fired && outcome.as_ref().is_err_and(|error| error.kind() == ErrorKind::Interrupt);
        (
            RustResult {
                outcome: outcome.map_err(|error| error.to_string()),
            },
            timed_out,
        )
    }

    fn query_closing_early(&self, connection: &mut Connection, sql: &str, chunks: u64) -> RustResult {
        let run = |connection: &mut Connection| -> roastedduck::Result<MaterializedResult> {
            let prepared = connection.prepare(crate::text::encode_lossless(sql))?;
            let values = roastedduck_common::CaseInsensitiveMap::<Value>::new();
            let pending = connection.pending_prepared(&prepared, &values, Streaming::ToTheEnd)?;
            if let roastedduck::QueryResult::Stream(stream) = connection.execute_pending(&pending)? {
                for _ in 0..chunks {
                    if connection.fetch(&stream)?.is_none() {
                        break;
                    }
                }
                // `duckdb_destroy_result` before the end of the stream.
                connection.close_query(stream.id());
            }
            Ok(MaterializedResult::new(Vec::new(), Vec::new(), Vec::new()))
        };
        RustResult {
            outcome: run(connection).map_err(|error| error.to_string()),
        }
    }

    fn render(
        &self,
        context: &Connection,
        result: &mut RustResult,
        original_sqlite_test: bool,
    ) -> Result<Vec<String>, String> {
        let Some(result) = result.result() else {
            return Ok(Vec::new());
        };
        let mut values = Vec::with_capacity(result.row_count() * result.column_count());
        for chunk in result.chunks() {
            let chunk = chunk.map_err(|error| error.to_string())?;
            for row in 0..chunk.len() {
                for column in 0..result.column_count() {
                    let value = chunk.column(column).get_value(row);
                    // Like DuckDB's runner (`Value::CastAs(context, VARCHAR)`): types with
                    // extension casts (JSON, and TIMESTAMPTZ with ICU) are rendered through
                    // the connection's casts.
                    let value = if (contains_json(value.logical_type())
                        || context.has_extension_cast(value.logical_type()))
                        && !value.is_null()
                    {
                        context
                            .cast_value(&value, &LogicalType::VARCHAR)
                            .map_err(|error| error.to_string())?
                    } else {
                        value
                    };
                    values.push(convert_value(&value, original_sqlite_test)?);
                }
            }
        }
        Ok(values)
    }

    fn values_equal(
        &self,
        _context: &Connection,
        result: &RustResult,
        column: usize,
        actual: &str,
        expected: &str,
    ) -> bool {
        result
            .logical_type(column)
            .is_some_and(|ty| numeric::values_equal(ty, actual, expected))
    }

    fn load_result_file(
        &self,
        _context: &Connection,
        path: &str,
        names: &[String],
    ) -> Result<(Vec<String>, usize), String> {
        crate::result_file::load(path, names.len()).map(|values| (values, names.len()))
    }

    /// Database globals/registered options and client configuration have separate
    /// lifetimes in DuckDB's `RestartCommand`.
    fn save_session(&self, main: &Connection, config: &mut ConfigurationSnapshot) -> ClientSessionSnapshot {
        *config = main.configuration_snapshot();
        main.session_snapshot()
    }

    fn restore_session(&self, main: &mut Connection, session: ClientSessionSnapshot) -> Result<(), String> {
        main.restore_session(session).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_values_like_the_runner() {
        assert_eq!(convert_value(&Value::boolean(true), false).unwrap(), "1");
        assert_eq!(convert_value(&Value::varchar(""), false).unwrap(), "(empty)");
        assert_eq!(convert_value(&Value::varchar("a\0b"), false).unwrap(), "a\\0b");
        assert_eq!(
            convert_value(&Value::null(LogicalType::INTEGER), false).unwrap(),
            "NULL"
        );
        assert_eq!(convert_value(&Value::double(2.5), true).unwrap(), "2");
        assert_eq!(convert_value(&Value::decimal(250, 18, 2), true).unwrap(), "3");
        assert_eq!(convert_value(&Value::integer(7), true).unwrap(), "7");
    }

    #[test]
    fn absent_extension_requirements_match_generated_reference_loader() {
        let engine = RustEngine::new("build");
        let mut config = engine.test_config().unwrap();
        let db = engine.open("", &mut config).unwrap();
        for name in ["noalternativeverify", "not_a_real_extension"] {
            assert!(matches!(
                engine.load_extension(&db, name).unwrap(),
                ExtensionLoad::NotLoaded
            ));
            assert!(matches!(
                db.load_extension(name).unwrap(),
                roastedduck::ExtensionLoad::Unknown
            ));
        }
    }

    #[test]
    fn query_errors_are_reported_in_the_result() {
        let engine = RustEngine::new("build");
        let mut config = engine.test_config().unwrap();
        let db = engine.open("", &mut config).unwrap();
        let mut con = engine.connect(&db).unwrap();
        assert!(engine.query(&mut con, "SELECT 42").error().is_none());
        let result = engine.query(&mut con, "SELEC 42");
        assert!(
            result
                .error()
                .is_some_and(|error| error.starts_with("Parser Error: syntax error at or near \"SELEC\""))
        );
        assert_eq!(
            engine.setting(&config, RequireSetting::DefaultBlockSize),
            DEFAULT_BLOCK_SIZE
        );
        assert_eq!(
            engine.setting(&config, RequireSetting::AllowUnsignedExtensions),
            1
        );
    }

    fn connection(engine: &RustEngine) -> (Database, Connection) {
        let mut config = engine.test_config().unwrap();
        let db = engine.open("", &mut config).unwrap();
        let con = engine.connect(&db).unwrap();
        (db, con)
    }

    #[test]
    fn user_variables_as_scalars_and_lists() {
        let engine = RustEngine::new("build");
        let (_db, mut con) = connection(&engine);
        assert_eq!(engine.user_variable(&mut con, "x", false).unwrap(), UserVariable::Undefined);
        assert!(engine.query(&mut con, "SET VARIABLE x = 42").error().is_none());
        assert!(engine.query(&mut con, "SET VARIABLE files = ['a.csv', 'b.csv']").error().is_none());
        assert!(engine.query(&mut con, "SET VARIABLE nothing = NULL").error().is_none());
        assert_eq!(
            engine.user_variable(&mut con, "X", false).unwrap(),
            UserVariable::Values(vec!["42".to_owned()])
        );
        assert_eq!(
            engine.user_variable(&mut con, "files", true).unwrap(),
            UserVariable::Values(vec!["a.csv".to_owned(), "b.csv".to_owned()])
        );
        assert_eq!(engine.user_variable(&mut con, "nothing", true).unwrap(), UserVariable::Null);
        assert_eq!(
            engine.user_variable(&mut con, "nothing", false).unwrap(),
            UserVariable::Values(vec!["NULL".to_owned()])
        );
    }

    #[test]
    fn query_timeout_only_reports_interrupted_queries() {
        let engine = RustEngine::new("build");
        let (_db, mut con) = connection(&engine);
        let (result, timed_out) = engine.query_with_timeout(&mut con, "SELECT 42", 10.0);
        assert!(result.error().is_none() && !timed_out);
        let (result, timed_out) =
            engine.query_with_timeout(&mut con, "SELECT count(*) FROM range(100000000000) t(i) WHERE i % 7 = 3", 0.2);
        assert!(timed_out, "{:?}", result.error());
        // a fired watchdog does not leak into the next statement
        assert!(engine.query(&mut con, "SELECT 1").error().is_none());
    }

    #[test]
    fn default_in_memory_temp_directory() {
        let engine = RustEngine::new("build");
        let mut config = engine.test_config().unwrap();
        let db = engine.open("", &mut config).unwrap();
        engine
            .configure_default_temp_directory(&db, &config, "", "/tmp/sqllogic_temp_x")
            .unwrap();
        let mut con = engine.connect(&db).unwrap();
        let value = RustEngine::query_column(&mut con, "SELECT current_setting('temp_directory')").unwrap();
        assert_eq!(value[0].to_varchar().unwrap(), "/tmp/sqllogic_temp_x");
        // a file database keeps its own default
        let db = engine.open("", &mut config).unwrap();
        engine
            .configure_default_temp_directory(&db, &config, "file.db", "/tmp/other")
            .unwrap();
        let mut con = engine.connect(&db).unwrap();
        let value = RustEngine::query_column(&mut con, "SELECT current_setting('temp_directory')").unwrap();
        assert_eq!(value[0].to_varchar().unwrap(), ".tmp");
    }

    #[test]
    fn option_probe() {
        let engine = RustEngine::new("build");
        assert!(engine.knows_option("allow_unsigned_extensions"));
        assert!(!engine.knows_option("not_a_real_option_name"));
    }
}
