//! Connection state reachable from function callbacks (the parts of DuckDB's
//! `ClientContext` that functions use).

use std::any::Any;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use roastedduck_common::{Error, Result};
use roastedduck_common::profiling::{LiveMetrics, QueryMetrics};
use roastedduck_types::{LogicalType, Value};

use crate::random::RandomEngine;

thread_local! {
    // None outside an index key, otherwise whether binding captured
    // session state. Cast binders can run without a planner or binder.
    static INDEX_KEY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Bind a key and keep dependencies even when a bind callback consumes
/// the expression. Nested calls share the outer key's scope.
pub fn bind_index_key<T>(bind: impl FnOnce() -> Result<T>) -> Result<(T, bool)> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            INDEX_KEY.set(None);
        }
    }
    if binding_index_key() {
        return Ok((bind()?, INDEX_KEY.get() == Some(true)));
    }
    let _reset = Reset;
    INDEX_KEY.set(Some(false));
    Ok((bind()?, INDEX_KEY.get() == Some(true)))
}

/// Whether explicit collations alone should determine the key.
pub fn binding_index_key() -> bool {
    INDEX_KEY.get().is_some()
}

/// Record a binding that may change between queries. This includes
/// casts nested inside a container conversion or a folded argument.
pub fn note_session_dependency() {
    if binding_index_key() {
        INDEX_KEY.set(Some(true));
    }
}

/// One configuration option as `duckdb_settings()` lists it.
#[derive(Clone, Debug)]
pub struct SettingInfo {
    pub name: String,
    /// The current value, typed (`duckdb_settings()` shows it as VARCHAR and as VARIANT).
    pub value: Value,
    pub description: String,
    pub input_type: String,
    /// `GLOBAL` (else `LOCAL`) scope.
    pub global: bool,
    pub aliases: Vec<String>,
    /// A debug option (`duckdb_settings(debug := true)` lists it).
    pub debug: bool,
    /// A deprecated option (`duckdb_settings(deprecated := true)` lists it).
    pub deprecated: bool,
}

/// Checks a new value of an extension option and may normalise it (DuckDB's
/// `set_option_callback_t`). The scope is the one `SET` was given, or the one `RESET` applies
/// to.
pub type ExtensionOptionSet = std::sync::Arc<dyn Fn(&mut Value, roastedduck_ast::SetScope) -> Result<()> + Send + Sync>;

/// A configuration option an extension adds (DuckDB's `ExtensionOption`, registered with
/// `DBConfig::AddExtensionOption`).
#[derive(Clone)]
pub struct ExtensionOption {
    pub name: String,
    pub description: String,
    pub input_type: roastedduck_types::LogicalType,
    pub default_value: Value,
    pub set_function: Option<ExtensionOptionSet>,
    /// Whether `SET` without a scope sets the option globally (a `default_scope` of
    /// `GLOBAL`) rather than for the session.
    pub global_by_default: bool,
    /// Whether the option can be set for a session at all.
    pub session: bool,
    /// Listed by `duckdb_settings(debug := true)` only.
    pub debug: bool,
    /// Listed by `duckdb_settings(deprecated := true)` only; `SET` logs a warning.
    pub deprecated: bool,
}

impl ExtensionOption {
    /// An option that `SET` sets for the session and whose values need no check.
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_type: roastedduck_types::LogicalType,
        default_value: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            input_type,
            default_value,
            set_function: None,
            global_by_default: false,
            session: true,
            debug: false,
            deprecated: false,
        }
    }

    /// Checks every value with `set` before it is stored.
    #[must_use]
    pub fn on_set(mut self, set: impl Fn(&mut Value, roastedduck_ast::SetScope) -> Result<()> + Send + Sync + 'static) -> Self {
        self.set_function = Some(std::sync::Arc::new(set));
        self
    }

    /// Makes `SET` without a scope set the option globally.
    #[must_use]
    pub fn global_by_default(mut self) -> Self {
        self.global_by_default = true;
        self
    }

    /// Refuses to set the option for a session.
    #[must_use]
    pub fn global_only(mut self) -> Self {
        self.session = false;
        self.global_by_default()
    }

    /// The scope that `scope` means for this option (`ExtensionOption::ResolveScope`).
    pub fn resolve_scope(&self, scope: roastedduck_ast::SetScope) -> Result<roastedduck_ast::SetScope> {
        use roastedduck_ast::SetScope;
        let scope = match scope {
            SetScope::Automatic if self.global_by_default => SetScope::Global,
            SetScope::Automatic => SetScope::Session,
            scope => scope,
        };
        if scope == SetScope::Session && !self.session {
            return Err(Error::invalid_input(format!(
                "Setting \"{}\" cannot be set as a session variable - it can only be set globally",
                self.name
            )));
        }
        Ok(scope)
    }

    /// An option for debugging.
    #[must_use]
    pub fn debug(mut self) -> Self {
        self.debug = true;
        self
    }

    /// An option that a later release removes.
    #[must_use]
    pub fn deprecated(mut self) -> Self {
        self.deprecated = true;
        self
    }
}

impl std::fmt::Debug for ExtensionOption {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionOption")
            .field("name", &self.name)
            .field("default_value", &self.default_value)
            .finish_non_exhaustive()
    }
}

/// Where the current value of an option comes from (DuckDB's `SettingScope`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingScope {
    /// The connection's own value.
    Local,
    /// The database's value.
    Global,
}

/// The connection's configuration as functions see it (DuckDB's
/// `ClientContext::TryGetCurrentSetting` and `DBConfig::GetOptions`).
pub trait SettingsSource: Send + Sync + std::fmt::Debug {
    /// The current value of option `name` (case-insensitive), or DuckDB's unrecognized
    /// option error.
    fn current_setting(&self, name: &str) -> Result<Value>;
    /// The current value of option `name` and where it comes from (the
    /// `SettingLookupResult` of `TryGetCurrentSetting`); `None` for an unknown option.
    fn current_setting_scope(&self, name: &str) -> Option<(Value, SettingScope)>;
    /// The value the user gave built-in option `name`, for the session or globally (DuckDB's
    /// `TryGetCurrentUserSetting`); `None` while its default applies.
    fn user_setting(&self, _name: &str) -> Option<Value> {
        None
    }
    /// Check a configuration-changing call before performing any side effects.
    /// Lightweight sources without a database configuration have no lock.
    fn check_lock(&self, _name: &str) -> Result<()> {
        Ok(())
    }
    /// Whether `PRAGMA verify_parallelism` is on: scans hand out one vector at a time.
    fn verify_parallelism(&self) -> bool {
        false
    }
    /// Every option with its current value.
    fn settings(&self) -> Vec<SettingInfo>;
    /// What shows plans in the client's own formats, if it has any.
    fn plan_presenter(&self) -> Option<Arc<dyn roastedduck_common::tree_renderer::PlanPresenter>> {
        None
    }
}

/// Applies one `profiling_renderer_settings` entry to the text renderer's options
/// (DuckDB's `TextTreeRenderer::Configure`); options of other renderers are ignored.
pub fn configure_text_renderer(
    config: &mut roastedduck_common::tree_renderer::TextTreeRendererConfig,
    key: &str,
    value: &Value,
) {
    use crate::cast::ValueCast;
    let Ok(text) = value.to_varchar() else {
        return;
    };
    match key.to_lowercase().as_str() {
        "max_extra_lines" => {
            if let Some(lines) = value
                .default_cast_as(&LogicalType::UBIGINT)
                .ok()
                .and_then(|value| value.as_u64())
            {
                config.max_extra_lines = usize::try_from(lines).unwrap_or(usize::MAX);
            }
        }
        "thousand_separator" => config.thousand_separator = text.bytes().next(),
        "decimal_separator" => {
            if let Some(separator) = text.bytes().next() {
                config.decimal_separator = separator;
            }
        }
        "expand_all" => {
            if let Some(expand) = value
                .default_cast_as(&LogicalType::BOOLEAN)
                .ok()
                .and_then(|value| value.as_bool())
            {
                config.expand_all = expand;
            }
        }
        "operator_casing" => config.upper_case_operators = text.eq_ignore_ascii_case("upper"),
        _ => {}
    }
}

/// The text renderer's options from the `profiling_renderer_settings` setting.
pub fn text_renderer_config(
    settings: Option<&dyn SettingsSource>,
) -> roastedduck_common::tree_renderer::TextTreeRendererConfig {
    let mut config = roastedduck_common::tree_renderer::TextTreeRendererConfig::default();
    let Some(settings) = settings else {
        return config;
    };
    config.presenter = settings.plan_presenter();
    let Ok(map) = settings.current_setting("profiling_renderer_settings") else {
        return config;
    };
    for entry in map.children().unwrap_or_default() {
        let pair = entry.children().unwrap_or_default();
        if let (Some(key), Some(value)) = (pair.first(), pair.get(1))
            && let Ok(key) = key.to_varchar()
        {
            configure_text_renderer(&mut config, &key, value);
        }
    }
    config
}

/// Objects a database keeps for its lifetime, by key (DuckDB's `ObjectCache`), such as
/// the parsed footers of Parquet files.
#[derive(Default)]
pub struct ObjectCache {
    entries: Mutex<
        std::collections::HashMap<roastedduck_common::ByteString, Arc<dyn std::any::Any + Send + Sync>>,
    >,
}

impl std::fmt::Debug for ObjectCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ObjectCache").finish_non_exhaustive()
    }
}

impl ObjectCache {
    /// Atomically obtains a database-local registry, constructing it only once.
    pub fn get_or_insert_with<T: Send + Sync + 'static>(
        &self,
        key: impl Into<roastedduck_common::ByteString>,
        create: impl FnOnce() -> T,
    ) -> Arc<T> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let key = key.into();
        if let Some(value) = entries.get(&key).and_then(|v| Arc::clone(v).downcast::<T>().ok()) {
            return value;
        }
        let value = Arc::new(create());
        entries.insert(key, value.clone());
        value
    }

    /// The object stored under `key`, if it has type `T`.
    pub fn get<T: Send + Sync + 'static>(&self, key: impl AsRef<[u8]>) -> Option<Arc<T>> {
        let entry = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key.as_ref())
            .cloned()?;
        entry.downcast::<T>().ok()
    }

    /// Stores `value` under `key`, replacing what was there.
    pub fn put<T: Send + Sync + 'static>(
        &self,
        key: impl Into<roastedduck_common::ByteString>,
        value: Arc<T>,
    ) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.into(), value);
    }
}

/// A change of the connection's own configuration that a function makes when it runs
/// (DuckDB's functions change the `ClientConfig` directly; ours hand the change to the
/// connection, which applies it once the function has run).
#[derive(Clone, Debug, PartialEq)]
pub enum ClientRequest {
    /// `enable_profiling(...)` (`EnableProfiling`): the options given.
    EnableProfiling {
        format: Option<String>,
        coverage: Option<String>,
        save_location: Option<String>,
        mode: Option<String>,
        metrics: Option<Value>,
    },
    /// `disable_profiling()` (`DisableProfiling`).
    DisableProfiling,
    /// Sets a database-wide option (`DBConfig::SetOptionByName`), e.g. the
    /// `allow_parser_override_extension` of `enable_peg_parser()`.
    SetGlobalOption { name: String, value: Value },
    /// A grammar extension call updates the parsing connection after execution.
    SetShellGrammar { active: bool },
    /// Performs a checkpoint requested by the executing table function, before
    /// statement/profile finalization, including prepared/pending execution.
    Checkpoint {
        database: Option<roastedduck_common::ByteString>,
        force: bool,
    },
}

/// Connection ids handed out so far (DuckDB's `ConnectionManager` counter).
static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(0);

/// The open connections of a database by id, with the metrics of their queries (DuckDB's
/// `ConnectionManager`).
#[derive(Debug, Default)]
pub struct ConnectionRegistry(Mutex<BTreeMap<u64, Arc<QueryMetrics>>>);

impl ConnectionRegistry {
    fn connections(&self) -> MutexGuard<'_, BTreeMap<u64, Arc<QueryMetrics>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds a connection that opened.
    pub fn add(&self, id: u64, metrics: Arc<QueryMetrics>) {
        self.connections().insert(id, metrics);
    }

    /// Removes a connection that closed.
    pub fn remove(&self, id: u64) {
        self.connections().remove(&id);
    }

    /// The number of open connections (`ConnectionManager::GetConnectionCount`).
    pub fn count(&self) -> u64 {
        self.connections().len() as u64
    }

    /// The live metrics of every connection's current query, or of its most recent one if it
    /// is idle (`ClientContext::GetLiveQueryMetrics`).
    pub fn live_metrics(&self) -> Vec<(u64, LiveMetrics)> {
        self.connections()
            .iter()
            .map(|(&id, metrics)| (id, metrics.live()))
            .collect()
    }
}

/// HTTP requests issued by one connection's current query, including binding I/O.
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpStats {
    /// The connection has created its HTTP state, retained across query resets.
    pub active: bool,
    pub received: u64,
    pub sent: u64,
    pub head: u64,
    pub get: u64,
    pub put: u64,
    pub post: u64,
    pub delete: u64,
    pub azure: Option<AzureHttpStats>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AzureHttpStats {
    pub received: u64,
    pub sent: u64,
    pub head: u64,
    pub get: u64,
    pub put: u64,
    pub post: u64,
}

impl HttpStats {
    pub fn is_empty(self) -> bool {
        self.received == 0
            && self.sent == 0
            && self.head == 0
            && self.get == 0
            && self.put == 0
            && self.post == 0
            && self.delete == 0
            && self.azure.is_none_or(|stats| {
                stats.received == 0
                    && stats.sent == 0
                    && stats.head == 0
                    && stats.get == 0
                    && stats.put == 0
                    && stats.post == 0
            })
    }

    /// `HTTPState::WriteProfilingInformation`, shared by EXPLAIN and query profiles.
    pub fn render(self) -> roastedduck_common::ByteString {
        let mut out = self.render_named("HTTPFS HTTP Stats", true);
        if let Some(azure) = self.azure {
            let stats = Self {
                active: true,
                received: azure.received,
                sent: azure.sent,
                head: azure.head,
                get: azure.get,
                put: azure.put,
                post: azure.post,
                ..Self::default()
            };
            out.push_bytes(stats.render_named("Azure HTTP Stats", false));
        }
        out
    }

    fn render_named(self, title: &str, all_methods: bool) -> roastedduck_common::ByteString {
        let mut out = roastedduck_common::ByteString::new();
        if !self.active {
            return out;
        }
        out.push_bytes("┌─────────────────────────────────────┐\n│┌───────────────────────────────────┐│\n");
        let mut lines = vec![
            title.to_owned(),
            String::new(),
            format!("in: {}", roastedduck_buffer::format_bytes(self.received)),
            format!("out: {}", roastedduck_buffer::format_bytes(self.sent)),
            format!("#HEAD: {}", self.head),
            format!("#GET: {}", self.get),
            format!("#PUT: {}", self.put),
            format!("#POST: {}", self.post),
        ];
        if all_methods {
            lines.push(format!("#DELETE: {}", self.delete));
            // No client sends one, but DuckDB counts them.
            lines.push("#OPTIONS: 0".into());
        }
        for line in lines {
            let padding = 35_usize.saturating_sub(line.chars().count());
            let left = padding / 2 + padding % 2;
            let _ = roastedduck_common::byte_write!(
                out,
                "││{}{}{}││\n",
                " ".repeat(left),
                line,
                " ".repeat(padding - left)
            );
        }
        out.push_bytes("│└───────────────────────────────────┘│\n└─────────────────────────────────────┘\n");
        out
    }
}

/// Per-connection state shared by the functions a connection runs.
#[derive(Debug)]
pub struct FunctionClient {
    interrupt_flag: Mutex<Option<Arc<AtomicBool>>>,
    /// When the running query runs out of time (`max_execution_time`).
    query_deadline: Mutex<Option<std::time::Instant>>,
    random: Mutex<RandomEngine>,
    /// The id of the current transaction and its start time in microseconds since the
    /// epoch (DuckDB's `MetaTransaction::start_timestamp`).
    transaction: Mutex<Option<(u64, i64)>>,
    /// The text of the query being run (DuckDB's `ClientContext::GetCurrentQuery`).
    query: Mutex<roastedduck_common::ByteString>,
    /// The number of statements run so far (DuckDB's query id).
    query_id: AtomicU64,
    /// Extension state scoped to the current statement, never shared across connections.
    query_cache: Mutex<Arc<ObjectCache>>,
    /// Connection-owned extension state retained between transactions.
    connection_cache: ObjectCache,
    http_stats: Mutex<HttpStats>,
    /// The default database (DuckDB's `DatabaseManager::GetDefaultDatabase`).
    database: Mutex<roastedduck_common::ByteString>,
    connection_id: u64,
    /// The configuration of the statement being run.
    settings: Mutex<Option<Arc<dyn SettingsSource>>>,
    /// The open connections of the database, shared by them.
    connections: Mutex<Option<Arc<ConnectionRegistry>>>,
    /// The connection's loggers (DuckDB's `ClientContext::GetLogger`).
    logger: Mutex<Option<Arc<dyn crate::logging::ClientLogger>>>,
    /// The database's object cache (`ObjectCache::GetObjectCache`).
    object_cache: Mutex<Option<Arc<ObjectCache>>>,
    /// The database's external file cache (`ExternalFileCache::Get(context)`).
    external_file_cache: Mutex<Option<Arc<crate::external_file_cache::ExternalFileCache>>>,
    /// Configuration changes functions made, not yet applied by the connection.
    client_requests: Mutex<Vec<ClientRequest>>,
    /// The connection's temporary catalog in the running statement's transaction.
    temp_catalog: Mutex<Option<Arc<dyn TempCatalog>>>,
    /// The binder's view of the connection in its open transaction (the planner's
    /// `ClientContext`), held weakly and cleared when the transaction ends: what DuckDB's
    /// C API reaches through `ClientContext` while `HasActiveTransaction()` (catalog
    /// lookups, constant folding).
    transaction_context: Mutex<Option<Weak<dyn Any + Send + Sync>>>,
    active_transaction: Mutex<Option<Weak<dyn Any + Send + Sync>>>,
    /// Whether the active transaction goes on after the statement (`BEGIN`).
    is_transaction_explicit: AtomicBool,
    /// The database's task scheduler (`TaskScheduler::GetScheduler(context)`).
    scheduler: Mutex<Option<Arc<dyn FunctionScheduler>>>,
    /// How many internal connections deep this connection runs (DuckDB 2.0.1's
    /// `ClientContext::internal_depth`): 0 for a client's own connection, one more for each
    /// internal connection a callback runs on (external resource callbacks).
    internal_depth: AtomicU64,
}

/// A task a function hands to the database's scheduler ([`TaskGroup::schedule`]).
pub type ScheduledTask = Box<dyn FnOnce() -> Result<()> + Send>;

/// The database's task scheduler as functions see it (DuckDB's
/// `TaskScheduler::GetScheduler(context)`). A function that works in parallel runs tasks on
/// it rather than starting threads of its own, so the `threads` setting and the scheduler's
/// cap on its workers bound the function too.
pub trait FunctionScheduler: Send + Sync + std::fmt::Debug {
    /// How many threads can work on a function's tasks at once: the `threads` setting, at
    /// most the scheduler's workers and the calling thread.
    fn parallelism(&self) -> usize;

    /// A group of tasks that the calling thread helps run and waits for (DuckDB's
    /// `TaskExecutor(context)`).
    fn task_group(&self) -> Box<dyn TaskGroup>;
}

/// Tasks scheduled together (DuckDB's `TaskExecutor`): the scheduler's workers run them, and
/// so does the thread that waits for them. Dropping the group makes its queued tasks skip
/// their work and waits until none is running.
pub trait TaskGroup: Send {
    /// Queues `task` (`ScheduleTask`).
    fn schedule(&mut self, task: ScheduledTask);

    /// The tasks scheduled and not finished yet.
    fn unfinished(&self) -> usize;

    /// Runs the group's queued tasks on the calling thread, and waits for the ones other
    /// threads run, until `done()` holds or every task finished. Once a task fails, the
    /// others skip their work, and its error is returned when none is running any more
    /// (`WorkOnTasks`).
    fn work_until(&self, done: &dyn Fn() -> bool) -> Result<()>;

    /// Waits until every task finished (`WorkOnTasks`).
    fn work_on_tasks(&self) -> Result<()> {
        self.work_until(&|| false)
    }
}

/// The connection's temporary catalog, for functions that keep tables of their own
/// (DuckDB's functions use the `ClientContext` catalog API, e.g. the CSV reader's
/// rejects tables). Everything happens in the running statement's transaction.
pub trait TempCatalog: Send + Sync + std::fmt::Debug {
    /// Whether the temporary table `name` exists.
    fn table_exists(&self, name: &str) -> Result<bool>;
    /// `CREATE TEMP TYPE IF NOT EXISTS name AS ty`.
    fn create_type(&self, name: &str, ty: LogicalType) -> Result<()>;
    /// `CREATE TEMP TABLE IF NOT EXISTS name (columns)`.
    fn create_table(&self, name: &str, columns: &[(String, LogicalType)]) -> Result<()>;
    /// Appends `rows` to the temporary table `name` (DuckDB's `InternalAppender`).
    fn append(&self, name: &str, rows: &[Vec<Value>]) -> Result<()>;
}

impl Default for FunctionClient {
    fn default() -> Self {
        Self::with_connection_id(NEXT_CONNECTION_ID.fetch_add(1, Ordering::Relaxed))
    }
}

impl FunctionClient {
    /// The state with which a database opens files of its own, outside any connection
    /// (DuckDB's `DatabaseFileOpener`).
    pub fn database_opener() -> Self {
        Self::with_connection_id(u64::MAX)
    }

    fn with_connection_id(connection_id: u64) -> Self {
        Self {
            interrupt_flag: Mutex::default(),
            query_deadline: Mutex::default(),
            random: Mutex::default(),
            transaction: Mutex::default(),
            query: Mutex::default(),
            query_id: AtomicU64::new(0),
            query_cache: Mutex::default(),
            connection_cache: ObjectCache::default(),
            http_stats: Mutex::default(),
            database: Mutex::new("memory".into()),
            connection_id,
            settings: Mutex::default(),
            connections: Mutex::default(),
            logger: Mutex::default(),
            object_cache: Mutex::default(),
            external_file_cache: Mutex::default(),
            client_requests: Mutex::default(),
            temp_catalog: Mutex::default(),
            transaction_context: Mutex::default(),
            active_transaction: Mutex::default(),
            is_transaction_explicit: AtomicBool::new(false),
            scheduler: Mutex::default(),
            internal_depth: AtomicU64::new(0),
        }
    }

    /// Query cancellation shared with extension I/O.
    pub fn set_interrupt_flag(&self, flag: Arc<AtomicBool>) {
        *self.interrupt_flag.lock().unwrap_or_else(PoisonError::into_inner) = Some(flag);
    }

    /// Sets when the running query runs out of time (`ClientContext::query_deadline`).
    pub fn set_query_deadline(&self, deadline: Option<std::time::Instant>) {
        *self.query_deadline.lock().unwrap_or_else(PoisonError::into_inner) = deadline;
    }

    /// When the running query runs out of time, if it has a deadline.
    pub fn query_deadline(&self) -> Option<std::time::Instant> {
        *self.query_deadline.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// See [`FunctionClient::set_internal_depth`].
    pub fn internal_depth(&self) -> u64 {
        self.internal_depth.load(Ordering::Relaxed)
    }

    /// Sets how many internal connections deep the connection runs (DuckDB 2.0.1's
    /// `ClientContext::internal_depth`).
    pub fn set_internal_depth(&self, depth: u64) {
        self.internal_depth.store(depth, Ordering::Relaxed);
    }

    /// `ClientContext::InterruptCheck`: fails once the query was interrupted or ran past
    /// its deadline.
    pub fn interrupt_check(&self) -> Result<()> {
        if self
            .interrupt_flag()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Err(roastedduck_common::Error::new(
                roastedduck_common::ErrorKind::Interrupt,
                "Interrupted!",
            ));
        }
        if self
            .query_deadline
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some_and(|deadline| std::time::Instant::now() >= deadline)
        {
            return Err(roastedduck_common::Error::new(
                roastedduck_common::ErrorKind::Interrupt,
                "Query exceeded maximum execution time",
            ));
        }
        Ok(())
    }

    pub fn interrupt_flag(&self) -> Option<Arc<AtomicBool>> {
        self.interrupt_flag
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
    /// The connection's random engine (DuckDB's `RandomEngine::Get(context)` with its
    /// lock held).
    pub fn random_engine(&self) -> MutexGuard<'_, RandomEngine> {
        // A poisoned lock only means another thread panicked mid-draw; the engine state
        // is still a valid generator state.
        self.random.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records that statements now run in transaction `id`; a new transaction starts its
    /// clock now.
    pub fn observe_transaction(&self, id: u64) {
        let mut transaction = self.transaction.lock().unwrap_or_else(PoisonError::into_inner);
        if transaction.is_none_or(|(current, _)| current != id) {
            *transaction = Some((id, now_micros()));
        }
    }

    /// The id of the current transaction (0 if none was observed).
    pub fn transaction_id(&self) -> u64 {
        self.transaction
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or(0, |(id, _)| id)
    }

    /// Records the text of the statement about to run.
    pub fn set_query(&self, query: impl AsRef<[u8]>) {
        *self.query_cache.lock().unwrap_or_else(PoisonError::into_inner) = Arc::default();
        {
            let mut stats = self.http_stats.lock().unwrap_or_else(PoisonError::into_inner);
            self.query_id.fetch_add(1, Ordering::Relaxed);
            *stats = HttpStats {
                active: stats.active,
                azure: stats.azure.map(|_| AzureHttpStats::default()),
                ..HttpStats::default()
            };
        }
        *self.query.lock().unwrap_or_else(PoisonError::into_inner) = query.as_ref().into();
    }

    /// The text of the running query (`current_query()`).
    pub fn query(&self) -> roastedduck_common::ByteString {
        self.query.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The id of the running query (`current_query_id()`).
    pub fn query_id(&self) -> u64 {
        self.query_id.load(Ordering::Relaxed)
    }

    /// Resources scoped to this client, independent of the database cache
    /// and the per-query cache. Dropped with the connection.
    pub fn connection_cache(&self) -> &ObjectCache {
        &self.connection_cache
    }

    pub fn query_cache(&self) -> Arc<ObjectCache> {
        self.query_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn record_http_request(&self, method: &str, body_length: u64) {
        let mut stats = self.http_stats.lock().unwrap_or_else(PoisonError::into_inner);
        stats.active = true;
        if matches!(method, "PUT" | "POST") {
            stats.sent += body_length;
        }
        let count = match method {
            "HEAD" => &mut stats.head,
            "GET" => &mut stats.get,
            "PUT" => &mut stats.put,
            "POST" => &mut stats.post,
            "DELETE" => &mut stats.delete,
            _ => return,
        };
        *count += 1;
    }

    pub fn http_stats(&self) -> HttpStats {
        *self.http_stats.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn record_azure_http_request(&self, method: &str, body_length: u64) {
        let mut stats = self.http_stats.lock().unwrap_or_else(PoisonError::into_inner);
        let stats = stats.azure.get_or_insert_default();
        stats.sent += body_length;
        match method {
            "HEAD" => stats.head += 1,
            "GET" => stats.get += 1,
            "PUT" => stats.put += 1,
            "POST" => stats.post += 1,
            _ => {}
        }
    }

    pub fn record_azure_http_received(&self, bytes: u64) {
        let mut stats = self.http_stats.lock().unwrap_or_else(PoisonError::into_inner);
        stats.azure.get_or_insert_default().received += bytes;
    }

    pub fn record_http_received(&self, query_id: u64, bytes: u64) {
        let mut stats = self.http_stats.lock().unwrap_or_else(PoisonError::into_inner);
        if query_id == self.query_id() {
            stats.received += bytes;
        }
    }

    /// Sets the default database name.
    pub fn set_database(&self, name: impl AsRef<[u8]>) {
        *self.database.lock().unwrap_or_else(PoisonError::into_inner) = name.as_ref().into();
    }

    /// The default database (`current_database()`).
    pub fn database(&self) -> roastedduck_common::ByteString {
        self.database
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Sets the configuration seen by the next statements.
    pub fn set_settings(&self, settings: Arc<dyn SettingsSource>) {
        *self.settings.lock().unwrap_or_else(PoisonError::into_inner) = Some(settings);
    }

    /// Sets the temporary catalog functions see during the running statement.
    pub fn set_temp_catalog(&self, catalog: Arc<dyn TempCatalog>) {
        *self.temp_catalog.lock().unwrap_or_else(PoisonError::into_inner) = Some(catalog);
    }

    /// The temporary catalog of the running statement, if the connection set one.
    pub fn temp_catalog(&self) -> Option<Arc<dyn TempCatalog>> {
        self.temp_catalog
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Records the binder's context of the open transaction, or that none is open.
    pub fn set_transaction_context(&self, context: Option<Weak<dyn Any + Send + Sync>>) {
        *self
            .transaction_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = context;
    }

    /// The binder's context of the open transaction (the planner's `ClientContext`), if a
    /// transaction is open and a statement still uses it.
    pub fn transaction_context(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.transaction_context
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
    }

    /// The engine transaction, independent of short-lived planner contexts.
    pub fn set_active_transaction(
        &self,
        transaction: Option<Weak<dyn Any + Send + Sync>>,
        is_explicit: bool,
    ) {
        self.is_transaction_explicit.store(is_explicit, Ordering::Release);
        *self
            .active_transaction
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = transaction;
    }

    /// Whether the active transaction does not end with the running statement
    /// (`!TransactionContext::IsAutoCommit()`).
    pub fn is_transaction_explicit(&self) -> bool {
        self.is_transaction_explicit.load(Ordering::Acquire)
    }

    pub fn active_transaction(&self) -> Option<Arc<dyn Any + Send + Sync>> {
        self.active_transaction
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(Weak::upgrade)
    }

    /// Sets the connection's loggers.
    pub fn set_logger(&self, logger: Arc<dyn crate::logging::ClientLogger>) {
        *self.logger.lock().unwrap_or_else(PoisonError::into_inner) = Some(logger);
    }

    /// The connection's loggers, if the database logs.
    pub fn logger(&self) -> Option<Arc<dyn crate::logging::ClientLogger>> {
        self.logger.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Hands a configuration change to the connection.
    pub fn push_client_request(&self, request: ClientRequest) {
        self.client_requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
    }

    /// The configuration changes functions made since the last call, in order.
    pub fn take_client_requests(&self) -> Vec<ClientRequest> {
        std::mem::take(
            &mut *self
                .client_requests
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    /// Shares the database's object cache with this connection.
    pub fn set_object_cache(&self, cache: Arc<ObjectCache>) {
        *self.object_cache.lock().unwrap_or_else(PoisonError::into_inner) = Some(cache);
    }

    /// Shares the database's task scheduler with this connection.
    pub fn set_scheduler(&self, scheduler: Arc<dyn FunctionScheduler>) {
        *self.scheduler.lock().unwrap_or_else(PoisonError::into_inner) = Some(scheduler);
    }

    /// The database's task scheduler, if the connection belongs to a database.
    pub fn scheduler(&self) -> Option<Arc<dyn FunctionScheduler>> {
        self.scheduler.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Calls `work` with every index below `count` on the threads of the database, and returns
    /// the results in order (DuckDB's `TaskExecutor` with one task per index). When several
    /// calls fail, the error is that of the lowest index, as if they ran one after another.
    pub fn map_in_parallel<T: Send + 'static>(
        self: &Arc<Self>,
        count: usize,
        work: impl Fn(usize) -> Result<T> + Send + Sync + 'static,
    ) -> Result<Vec<T>> {
        let Some(scheduler) = self
            .scheduler()
            .filter(|scheduler| count > 1 && scheduler.parallelism() > 1)
        else {
            return (0..count).map(work).collect();
        };
        let results = Arc::new(Mutex::new(BTreeMap::new()));
        let first_failure = Arc::new(AtomicUsize::new(usize::MAX));
        let work = Arc::new(work);
        let mut tasks = scheduler.task_group();
        for index in 0..count {
            let (client, work) = (Arc::clone(self), Arc::clone(&work));
            let (results, first_failure) = (Arc::clone(&results), Arc::clone(&first_failure));
            tasks.schedule(Box::new(move || {
                // The results after a failure are not wanted; the ones before it can fail too.
                if index > first_failure.load(Ordering::Acquire) {
                    return Ok(());
                }
                let _opener = crate::file_system::activate_opener(client);
                let result = work(index);
                if result.is_err() {
                    first_failure.fetch_min(index, Ordering::AcqRel);
                }
                results
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(index, result);
                Ok(())
            }));
        }
        tasks.work_on_tasks()?;
        let results = std::mem::take(&mut *results.lock().unwrap_or_else(PoisonError::into_inner));
        results.into_values().collect()
    }

    /// Shares the database's external file cache with this connection.
    pub fn set_external_file_cache(&self, cache: Arc<crate::external_file_cache::ExternalFileCache>) {
        *self
            .external_file_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(cache);
    }

    /// The database's external file cache, if the connection belongs to a database.
    pub fn external_file_cache(&self) -> Option<Arc<crate::external_file_cache::ExternalFileCache>> {
        self.external_file_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The database's object cache, if the connection belongs to a database.
    pub fn object_cache(&self) -> Option<Arc<ObjectCache>> {
        self.object_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Shares the database's open connections with this connection.
    pub fn set_connections(&self, connections: Arc<ConnectionRegistry>) {
        *self.connections.lock().unwrap_or_else(PoisonError::into_inner) = Some(connections);
    }

    /// The open connections of the database, if the connection belongs to one.
    pub fn connections(&self) -> Option<Arc<ConnectionRegistry>> {
        self.connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The configuration of the current statement, if the connection provided one.
    pub fn settings(&self) -> Option<Arc<dyn SettingsSource>> {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The connection id (`current_connection_id()`).
    pub fn connection_id(&self) -> u64 {
        self.connection_id
    }

    /// The start time of the current transaction in microseconds since the epoch
    /// (now, if no transaction was observed).
    pub fn transaction_start_micros(&self) -> i64 {
        self.transaction
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or_else(now_micros, |(_, start)| start)
    }
}

/// The wall clock in microseconds since the epoch (DuckDB's
/// `Timestamp::GetCurrentTimestamp`).
fn now_micros() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        i64::try_from(elapsed.as_micros()).unwrap_or(i64::MAX)
    })
}
