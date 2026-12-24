use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_ast::{SetScope, SqlStatement, TransactionType};
use roastedduck_catalog::{Catalog, Transaction, TransactionManager};
use roastedduck_common::profiling::{self, metric};
use roastedduck_common::{CaseInsensitiveMap, Error, ErrorKind, Result};
use roastedduck_execution::operators::{PhysicalResultCollector, QueryResultMemoryType, SinkOrder};
use roastedduck_execution::{
    PhysicalRef, PlanContext, QueryExecution, ScalarEvaluator, create_physical_plan_with,
};
use roastedduck_function::cast::{CastFunctionSet, ValueCast};
use roastedduck_optimizer::{Optimizer, OptimizerConfig};
use roastedduck_planner::{
    ClientContext, ColumnBindingResolver, LogicalKind, LogicalOperator, PlannedStatement, Planner,
    PreparedStatementData,
};
use roastedduck_types::{LogicalType, Value};

use crate::attached::{AttachOptions, AttachedDatabase, DatabaseManager};
use crate::settings::Settings;
use crate::transaction::TransactionContext;
use crate::{Config, MaterializedResult};

mod active_query;
mod appender;
mod attach_aws;
mod casts;
mod connect;
mod prepared_statement;
mod registration;
mod statement_preprocessor;
mod statement_signature;
pub(crate) mod verification;

pub use active_query::{
    ClientHandle, FetchStep, PendingExecutionResult, PendingQuery, QueryId, QueryProgress, QueryResult,
    StreamQueryResult, Streaming,
};
pub(crate) use active_query::{PlanExecution, ResultCollector, RunMode, StatementRun};
pub use appender::{Appender, ColumnDescription, TableDescription};
pub use casts::ConnectionCasts;
pub use prepared_statement::PreparedStatement;
pub use statement_signature::{StatementParameter, StatementSignature};

/// The values a client gives a statement's parameters, by identifier.
pub type ParameterValues = CaseInsensitiveMap<Value, roastedduck_common::ByteString>;

/// Outcome of loading an extension by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExtensionLoad {
    Loaded,
    /// A known DuckDB extension that this build does not provide.
    NotAvailable,
    /// Not a known extension name.
    Unknown,
}

/// Shared state of one database (DuckDB's `DatabaseInstance`).
#[derive(Debug)]
pub(crate) struct DatabaseInstance {
    path: roastedduck_common::ByteString,
    config: Config,
    pub(crate) transactions: Arc<TransactionManager>,
    /// Builtin functions and system objects (`system.main`); read by the binder.
    pub(crate) system_catalog: Arc<Catalog>,
    /// The database opened at start-up and every attached one.
    pub(crate) databases: DatabaseManager,
    /// The servers `quack_serve` started.
    pub(crate) quack_servers: crate::quack::Servers,
    /// The files `read_duckdb` reads.
    pub(crate) reader_databases: crate::read_duckdb::ReaderDatabases,
    /// The name of the database opened at start-up (the default database), which
    /// `ALTER DATABASE ... SET ALIAS TO` renames.
    default_database: std::sync::RwLock<Option<roastedduck_common::ByteString>>,
    /// The cast functions (DuckDB's `DBConfig::GetCastFunctions`); extensions replace
    /// the set when they register casts.
    casts: std::sync::RwLock<Arc<CastFunctionSet>>,
    /// Whether registered casts depend on the connection's settings (the ICU casts): the
    /// connections then bind casts for themselves.
    client_casts: std::sync::atomic::AtomicBool,
    /// The options extensions added (DuckDB's `DBConfig::extension_parameters`).
    extension_options: std::sync::RwLock<Vec<roastedduck_function::ExtensionOption>>,
    /// The global values of the extension options (DuckDB's global user settings),
    /// starting at their defaults.
    extension_globals: Mutex<CaseInsensitiveMap<Value>>,
    /// Options given at start-up that no option knows yet (DuckDB's
    /// `DBConfigOptions::unrecognized_options`); an extension option of that name takes
    /// the value when its extension loads.
    unrecognized_options: Mutex<Vec<(String, Value)>>,
    /// Buffer manager and thread count used by every query.
    pub(crate) env: Arc<roastedduck_execution::ClientEnv>,
    /// Set by `PRAGMA disable_checkpoint_on_shutdown`.
    pub(crate) shutdown_checkpoint_disabled: std::sync::atomic::AtomicBool,
    /// A commit that grows the WAL beyond this many bytes checkpoints
    /// (`checkpoint_threshold`, DuckDB's `checkpoint_wal_size`).
    pub(crate) checkpoint_wal_size: std::sync::atomic::AtomicU64,
    /// How checkpoints compress segments (`force_compression`, a global setting): applied
    /// to the storage of every attached database.
    compression: std::sync::Mutex<roastedduck_storage::compression::CompressionConfig>,
    /// Whether the instance can still be used (`DatabaseInstance::GetValidChecker`).
    pub(crate) validity: Arc<crate::attached::ValidChecker>,
    /// `wal_autocheckpoint_entries`: a commit that leaves this many WAL entries
    /// checkpoints (0: disabled).
    pub(crate) wal_autocheckpoint_entries: std::sync::atomic::AtomicU64,
    /// How checkpoints reuse metadata (`experimental_metadata_reuse`,
    /// `force_column_metadata_reuse`; global settings): applied to the storage of every
    /// attached database.
    checkpoint_config: std::sync::Mutex<roastedduck_storage::storage_manager::CheckpointConfig>,
    /// How large appends are written to database files before they commit
    /// (`enable_optimistic_write`, `write_buffer_row_group_count`,
    /// `write_buffer_row_group_memory_limit`; global settings): applied to the storage of
    /// every attached database.
    optimistic_write: std::sync::Mutex<roastedduck_storage::OptimisticWriteConfig>,
    /// How checkpoints shred VARIANT columns (`variant_minimum_shredding_size`,
    /// `force_variant_shredding`; global settings): applied to the storage of every
    /// attached database.
    variant_shredding: std::sync::Mutex<roastedduck_storage::table::VariantShreddingConfig>,
    /// The secrets (DuckDB's `DBConfig::secret_manager`).
    pub(crate) secrets: Arc<crate::secrets::SecretManager>,
    /// The open connections (DuckDB's `ConnectionManager`).
    connections: Arc<roastedduck_function::client::ConnectionRegistry>,
    /// The object cache (DuckDB's `DatabaseInstance::object_cache`).
    object_cache: Arc<roastedduck_function::ObjectCache>,
    /// The cache of external files' ranges (DuckDB's `DatabaseInstance::external_file_cache`).
    external_file_cache: Arc<roastedduck_function::external_file_cache::ExternalFileCache>,
    /// The log manager (DuckDB's `DatabaseInstance::GetLogManager`).
    pub(crate) log_manager: Arc<crate::logging::LogManager>,
    /// The options set globally (DuckDB's `DBConfig` user settings), with a version
    /// that changes on every global `SET` / `RESET`; connections apply them unless they
    /// set the option themselves.
    global_settings: Mutex<GlobalSettings>,
    /// The statically linked extensions whose catalog entries are registered.
    loaded_extensions: Arc<Mutex<Vec<StaticExtension>>>,
    /// Compiled-in optimizer callbacks, scoped to this database instance.
    optimizer_rules: Arc<roastedduck_optimizer::OptimizerRuleRegistry>,
    /// Compiled-in index type factories, never a binary plugin interface.
    index_types: Arc<roastedduck_storage::index::IndexTypeRegistry>,
    external_extensions: Arc<crate::external_extensions::ExternalExtensionState>,
    /// The replacement scans clients added (DuckDB's `DBConfig::replacement_scans` after
    /// the built-in ones).
    replacement_scans: std::sync::RwLock<Vec<roastedduck_planner::ReplacementScan>>,
    /// The external resource types (DuckDB 2.0.1's `ExternalResourceTypeRegistry`).
    pub(crate) external_resource_types: crate::external_resources::ExternalResourceTypeRegistry,
    /// The registered external resources (DuckDB 2.0.1's `ExternalResourcesManager`).
    pub(crate) external_resources: crate::external_resources::ExternalResourcesManager,
    /// Dropped last, which tells the instance cache that the database is closed.
    open_marker: Arc<()>,
}

/// What the database's own functions reach through the client context (DuckDB's
/// `ClientContext::db`): the secret manager, and the instance for functions that attach
/// databases (`read_duckdb`). The instance is held weakly, as bind data can outlive the
/// statement (prepared statements).
#[derive(Debug)]
pub(crate) struct InstanceState {
    pub(crate) secrets: Arc<crate::secrets::SecretManager>,
    instance: std::sync::Weak<DatabaseInstance>,
    /// The connection's transaction state its catalog lookups use (none for the
    /// instance's own extension loader).
    transaction: Option<TransactionDatabases>,
}

/// The databases of the connection's transaction a client context resolves names with.
#[derive(Debug)]
struct TransactionDatabases {
    /// The databases the transaction uses, which binding adds to.
    used: Arc<crate::attached::UsedDatabases>,
    /// The catalogs their names found when the context was made.
    referenced: Vec<Arc<Catalog>>,
    /// The catalogs of the databases attached when the context was made.
    attached: Vec<Arc<Catalog>>,
    /// Whether the connection replays a WAL, and so finds the database still loading.
    replaying: bool,
    /// The catalogs of databases attached under a listed catalog's name since the list
    /// was made, which names find instead (append-only, so lookups can lend them out).
    renamed: [std::sync::OnceLock<Arc<Catalog>>; 8],
}

impl InstanceState {
    /// The instance, held weakly.
    pub(crate) fn instance(&self) -> std::sync::Weak<DatabaseInstance> {
        self.instance.clone()
    }
}

impl roastedduck_planner::DatabaseState for InstanceState {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn autoload_extension(&self, name: &str) -> Result<bool> {
        let Some(extension) = StaticExtension::from_name(name) else {
            return Ok(false);
        };
        self.instance
            .upgrade()
            .ok_or_else(|| Error::internal("Extension autoload after database shutdown"))?
            .load_static_extension(extension)?;
        Ok(true)
    }

    fn referenced_catalogs(&self) -> &[Arc<Catalog>] {
        self.transaction
            .as_ref()
            .map_or(&[], |transaction| &transaction.referenced)
    }

    fn use_catalog<'a>(&'a self, catalog: &'a Arc<Catalog>) -> Option<&'a Arc<Catalog>> {
        // Names find the database the transaction uses first, so they meet no other
        // database of the name.
        if self.transaction_uses(catalog).unwrap_or(false) {
            return Some(catalog);
        }
        // The listed database was detached or replaced since: the name finds what is
        // attached under it now, as DuckDB looks it up when binding.
        let transaction = self.transaction.as_ref()?;
        let instance = self.instance.upgrade()?;
        let (used, replaying) = (&transaction.used, transaction.replaying);
        let current = instance.databases.get_used(catalog.name(), used, replaying)?;
        for slot in &transaction.renamed {
            let stored = slot.get_or_init(|| Arc::clone(&current.catalog));
            if Arc::ptr_eq(stored, &current.catalog) {
                return Some(stored);
            }
        }
        None
    }

    fn start_transaction(&self, catalog: &Arc<Catalog>) -> Result<bool> {
        self.transaction_uses(catalog)
    }
}

impl InstanceState {
    /// Makes the transaction use the attached database of `catalog`: `Ok(true)` if it does
    /// (or `catalog` is no attached database), `Ok(false)` if the database was detached since
    /// the context was made, an error if its name finds another database in the transaction.
    fn transaction_uses(&self, catalog: &Arc<Catalog>) -> Result<bool> {
        let Some(transaction) = &self.transaction else {
            return Ok(true);
        };
        // The system and temporary catalogs are no attached databases.
        if transaction.used.uses_catalog(catalog)
            || !transaction
                .attached
                .iter()
                .any(|attached| Arc::ptr_eq(attached, catalog))
        {
            return Ok(true);
        }
        let (used, replaying) = (&transaction.used, transaction.replaying);
        match self.instance.upgrade() {
            Some(instance) => instance.databases.use_catalog(catalog, used, replaying),
            None => Ok(false),
        }
    }
}

impl roastedduck_function::file_system::FileSystemExtensionLoader for InstanceState {
    fn load(&self, extension: &str) -> Result<bool> {
        <Self as roastedduck_planner::DatabaseState>::autoload_extension(self, extension)
    }
}

/// The instance state of the database a call is bound in.
pub(crate) fn instance_state(context: &ClientContext) -> Result<&InstanceState> {
    context
        .database_state
        .as_ref()
        .and_then(|state| state.as_any().downcast_ref::<InstanceState>())
        .ok_or_else(|| Error::internal("function bound without a database instance"))
}

/// `BindExtensionFunction`: load the provider, resolve using the declared placeholder
/// arguments, then delegate to the real overload's bind callback.
pub(crate) fn bind_extension_overload(
    function: &mut roastedduck_function::ScalarFunction,
    input: &roastedduck_function::BindInput<'_>,
    extension: &str,
) -> Result<Option<Arc<dyn roastedduck_function::FunctionData>>> {
    if !roastedduck_function::extension_entries::can_autoload_extension(extension) {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "Trying to call function \"{}\" which is present in extension \"{extension}\" - but the extension is not loaded and could not be auto-loaded",
            function.name
        )));
    }
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("Extension overload bound without a client context"))?;
    let instance = instance_state(context)?
        .instance()
        .upgrade()
        .ok_or_else(|| Error::internal("Extension overload bound after database shutdown"))?;
    if let Some(extension) = StaticExtension::from_name(extension) {
        instance.load_static_extension(extension)?;
    }
    let entry = instance
        .system_catalog
        .get_entry(
            &Transaction::system(),
            roastedduck_catalog::CatalogType::ScalarFunction,
            &roastedduck_ast::SchemaKey::main(),
            &function.name,
        )
        .ok_or_else(|| Error::internal("Extension scalar entry disappeared during loading"))?;
    let roastedduck_catalog::EntryKind::ScalarFunction(functions) = &entry.kind else {
        return Err(Error::internal("Extension entry is not a scalar function"));
    };
    let index = roastedduck_planner::function_binder::FunctionBinder::new(context)
        .bind_function(&function.name, &functions.functions, &function.arguments)?
        .map_err(|error| Error::internal(error.raw_message()))?;
    let resolved = functions.functions[index].clone();
    if resolved
        .bind
        .as_ref()
        .zip(function.bind.as_ref())
        .is_some_and(|(left, right)| Arc::ptr_eq(left, right))
    {
        return Err(Error::internal(
            "Extension loading did not replace its scalar placeholder",
        ));
    }
    *function = resolved;
    function
        .bind
        .clone()
        .map_or(Ok(None), |bind| bind(function, input))
}

/// The object cache key of the database's loaded extensions, read by `duckdb_extensions()`.
const LOADED_EXTENSIONS_KEY: &str = "roastedduck.loaded_extensions";

/// The object cache key of the extensions the client loaded itself, read by
/// `duckdb_extensions()`.
pub(crate) const CLIENT_EXTENSIONS_KEY: &str = "roastedduck.client_extensions";

/// The name and description of each extension the client loaded itself.
pub(crate) type ClientExtensions = Mutex<Vec<(String, String)>>;

/// The memory of a database's buffer manager, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryStatus {
    /// `memory_limit`.
    pub memory_limit: u64,
    /// The memory in use.
    pub memory_usage: u64,
    /// The bytes in the temporary directory.
    pub swap_usage: u64,
    /// The limit of the temporary directory, once it is in use; `None` for no limit.
    pub swap_max: Option<u64>,
}

/// Whether the statically linked extension `name` is loaded (`ExtensionManager`).
/// Extensions linked without functions of their own are always loaded.
pub(crate) fn static_extension_loaded(cache: &roastedduck_function::ObjectCache, name: &str) -> bool {
    let Some(extension) = StaticExtension::from_name(name) else {
        return true;
    };
    cache
        .get::<Mutex<Vec<StaticExtension>>>(LOADED_EXTENSIONS_KEY)
        .is_some_and(|loaded| {
            loaded
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .contains(&extension)
        })
}

/// An extension linked into the engine whose functions are registered on load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StaticExtension {
    Avro,
    Postgres,
    Azure,
    Aws,
    Httpfs,
    Fts,
    Excel,
    Vss,
    Quack,
    Parquet,
    Json,
    Tpch,
    Tpcds,
    Autocomplete,
    Icu,
    /// The `legacy_parser` extension: the 1.5 Postgres grammar and transformer as a parser
    /// override (`enable_legacy_parser`).
    LegacyParser,
}

impl StaticExtension {
    // Extensions preloaded by the reference default configuration. FTS is
    // compiled in, but loaded explicitly or through provider autoload.
    const ALL: [Self; 6] = [
        Self::Json,
        Self::Icu,
        Self::Tpch,
        Self::Tpcds,
        Self::Autocomplete,
        Self::Parquet,
    ];

    fn from_name(name: &str) -> Option<Self> {
        match name {
            "postgres_scanner" | "postgres" => Some(Self::Postgres),
            "azure" => Some(Self::Azure),
            "aws" => Some(Self::Aws),
            "httpfs" => Some(Self::Httpfs),
            "fts" => Some(Self::Fts),
            "avro" => Some(Self::Avro),
            "excel" => Some(Self::Excel),
            crate::vss::EXTENSION_NAME => Some(Self::Vss),
            crate::quack::EXTENSION_NAME => Some(Self::Quack),
            "parquet" => Some(Self::Parquet),
            "json" => Some(Self::Json),
            roastedduck_tpch::EXTENSION_NAME => Some(Self::Tpch),
            roastedduck_tpcds::EXTENSION_NAME => Some(Self::Tpcds),
            roastedduck_autocomplete::EXTENSION_NAME => Some(Self::Autocomplete),
            roastedduck_icu::EXTENSION_NAME => Some(Self::Icu),
            LEGACY_PARSER_EXTENSION => Some(Self::LegacyParser),
            _ => None,
        }
    }

    /// The name the catalog lists the extension's entries under.
    const fn name(self) -> &'static str {
        match self {
            Self::Postgres => "postgres_scanner",
            Self::Azure => "azure",
            Self::Aws => "aws",
            Self::Httpfs => "httpfs",
            Self::Fts => "fts",
            Self::Avro => "avro",
            Self::Excel => "excel",
            Self::Vss => crate::vss::EXTENSION_NAME,
            Self::Quack => crate::quack::EXTENSION_NAME,
            Self::Parquet => "parquet",
            Self::Json => "json",
            Self::Tpch => roastedduck_tpch::EXTENSION_NAME,
            Self::Tpcds => roastedduck_tpcds::EXTENSION_NAME,
            Self::Autocomplete => roastedduck_autocomplete::EXTENSION_NAME,
            Self::Icu => roastedduck_icu::EXTENSION_NAME,
            Self::LegacyParser => LEGACY_PARSER_EXTENSION,
        }
    }

    /// The pragmas the extension registers (`ExtensionLoader::RegisterFunction` of a
    /// `PragmaFunction`).
    fn pragma_functions(self) -> Vec<roastedduck_function::PragmaFunctionSet> {
        use roastedduck_function::{PragmaFunction, PragmaFunctionSet};
        let function = match self {
            Self::Fts => return crate::fts::pragma_functions(),
            Self::Vss => return vec![crate::vss::compact_pragma()],
            Self::Parquet => PragmaFunction::call(
                "add_parquet_key",
                vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
            ),
            Self::Json => {
                PragmaFunction::call("json_execute_serialized_sql", vec![LogicalType::VARCHAR]).with_query()
            }
            Self::Tpch => PragmaFunction::call("tpch", vec![LogicalType::BIGINT]).with_query(),
            Self::Tpcds => PragmaFunction::call("tpcds", vec![LogicalType::BIGINT]).with_query(),
            Self::Avro
            | Self::Postgres
            | Self::Azure
            | Self::Aws
            | Self::Httpfs
            | Self::Autocomplete
            | Self::Icu
            | Self::LegacyParser
            | Self::Excel
            | Self::Quack => {
                return Vec::new();
            }
        };
        vec![PragmaFunctionSet::single(function)]
    }

    /// Whether the extension has a pragma `name` that stands for a query.
    fn has_pragma(self, name: impl AsRef<[u8]>) -> bool {
        let name = name.as_ref();
        match self {
            Self::Tpch => name.eq_ignore_ascii_case(b"tpch"),
            Self::Tpcds => name.eq_ignore_ascii_case(b"tpcds"),
            Self::Avro
            | Self::Postgres
            | Self::Azure
            | Self::Aws
            | Self::Httpfs
            | Self::Fts
            | Self::Excel
            | Self::Vss
            | Self::Quack
            | Self::Parquet
            | Self::Json
            | Self::Autocomplete
            | Self::Icu
            | Self::LegacyParser => false,
        }
    }

    /// The SQL the extension's pragma `name` stands for.
    fn pragma_query(self, name: impl AsRef<[u8]>, parameters: &[Value]) -> Result<String> {
        let name = name.as_ref();
        match self {
            Self::Tpch => roastedduck_tpch::pragma_tpch_query(parameters),
            Self::Tpcds => roastedduck_tpcds::pragma_tpcds_query(parameters),
            Self::Avro
            | Self::Postgres
            | Self::Azure
            | Self::Aws
            | Self::Httpfs
            | Self::Fts
            | Self::Excel
            | Self::Vss
            | Self::Quack
            | Self::Parquet
            | Self::Json
            | Self::Autocomplete
            | Self::Icu
            | Self::LegacyParser => Err(Error::internal(roastedduck_common::byte_format!(
                "no pragma {name}"
            ))),
        }
    }

    /// Registers the extension's functions, types and macros (its `Load`); `loaded` are
    /// the extensions loaded so far.
    fn register(self, system: &Catalog, loaded: &Arc<Mutex<Vec<Self>>>) -> Result<()> {
        for set in self.pragma_functions() {
            system.register_pragma_functions(set)?;
        }
        match self {
            Self::Postgres => crate::postgres::register(system)?,
            Self::Aws => crate::aws::register(system)?,
            // legacy_parser: the parser override and its option are registered by the database
            Self::Httpfs | Self::Azure | Self::LegacyParser => {}
            Self::Avro => crate::avro::register(system)?,
            Self::Fts => {
                for set in crate::fts::scalar_functions() {
                    system.register_scalar_functions(set)?;
                }
            }
            Self::Vss => crate::vss::register_catalog(system)?,
            Self::Quack => crate::quack::register(system)?,
            Self::Excel => crate::excel::register(system)?,
            Self::Parquet => {
                system.register_logical_type(roastedduck_parquet::variant::parquet_variant_type())?;
                system.register_copy_function(roastedduck_parquet::copy::parquet_copy_function())?;
                for set in roastedduck_parquet::parquet_table_functions() {
                    system.register_table_functions(set)?;
                }
                for set in roastedduck_parquet::parquet_scalar_functions() {
                    system.register_scalar_functions(set)?;
                }
            }
            Self::Json => {
                for function in roastedduck_json::json_copy_functions() {
                    system.register_copy_function(function)?;
                }
                for set in roastedduck_json::json_scalar_functions() {
                    system.register_scalar_functions(set)?;
                }
                for set in roastedduck_json::json_table_functions() {
                    system.register_table_functions(set)?;
                }
                crate::system_functions::register_json_macros(system)?;
            }
            Self::Tpch => {
                for set in roastedduck_tpch::tpch_table_functions() {
                    system.register_table_functions(set)?;
                }
            }
            Self::Tpcds => {
                for set in roastedduck_tpcds::tpcds_table_functions() {
                    system.register_table_functions(set)?;
                }
            }
            Self::Autocomplete => {
                let loaded = Arc::clone(loaded);
                let pragma_names = Arc::new(move || pragma_function_names(&loaded));
                for set in roastedduck_autocomplete::autocomplete_table_functions(pragma_names) {
                    system.register_table_functions(set)?;
                }
                for set in roastedduck_autocomplete::autocomplete_scalar_functions() {
                    system.register_scalar_functions(set)?;
                }
            }
            Self::Icu => {
                use roastedduck_icu::IcuExtension;
                for set in IcuExtension::scalar_functions() {
                    system.register_scalar_functions_merged(set)?;
                }
                for set in IcuExtension::table_functions() {
                    system.register_table_functions_merged(set)?;
                }
                for name in roastedduck_icu::PATCHED_FUNCTIONS {
                    system.alter_builtin_scalar_functions(name, IcuExtension::patch_function)?;
                }
                for (name, collation) in IcuExtension::collations() {
                    system.register_collation(
                        &name,
                        roastedduck_catalog::CollationEntry {
                            function: collation,
                            combinable: false,
                            not_required_for_equality: false,
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// The name of the `legacy_parser` extension.
const LEGACY_PARSER_EXTENSION: &str = "legacy_parser";

/// The option of the `legacy_parser` extension that makes the 1.5 grammar the parser.
const LEGACY_PARSER_OPTION: &str = "enable_legacy_parser";

/// The `enable_legacy_parser` option (`config.AddExtensionOption` in the extension's
/// `LoadInternal`): a global boolean, off by default.
fn legacy_parser_option() -> roastedduck_function::ExtensionOption {
    roastedduck_function::ExtensionOption::new(
        LEGACY_PARSER_OPTION,
        "Makes the 1.5 grammar the parser; when unset every query goes to the built-in parser",
        LogicalType::BOOLEAN,
        Value::boolean(false),
    )
    .global_by_default()
}

/// The names of the pragma functions: the builtin ones and those of the `loaded`
/// extensions (DuckDB's `PRAGMA_FUNCTION_ENTRY` catalog entries).
fn pragma_function_names(loaded: &Mutex<Vec<StaticExtension>>) -> Vec<String> {
    let loaded = loaded.lock().unwrap_or_else(PoisonError::into_inner);
    crate::system_functions::builtin_pragma_functions()
        .into_iter()
        .chain(loaded.iter().flat_map(|extension| extension.pragma_functions()))
        .map(|set| set.name.to_string())
        .collect()
}

/// The globally set options and their version (see `DatabaseInstance::global_settings`).
#[derive(Debug, Default, Clone)]
struct GlobalSettings {
    version: u64,
    /// None records an explicit RESET, including a reset of constructor options.
    values: Vec<(&'static str, Option<Value>)>,
}

/// A connection's [`Connection::settings_snapshot`], with the inputs it was built from.
#[derive(Debug)]
struct CachedSnapshot {
    /// The connection's settings as they were: a change since gave them a new allocation.
    settings: Arc<Settings>,
    global_version: u64,
    synced_version: u64,
    local_overrides: std::collections::HashSet<&'static str>,
    search_path: Vec<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>,
    search_path_set: Vec<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>,
    extension_session: Vec<(String, Value)>,
    snapshot: Arc<crate::settings::SettingsSnapshot>,
}

impl CachedSnapshot {
    /// Whether `connection` would build the same snapshot now.
    fn is_current(&self, connection: &Connection, global_version: u64) -> bool {
        connection.settings.is(&self.settings)
            && self.global_version == global_version
            && self.synced_version == connection.synced_globals.version
            && self.local_overrides == connection.local_overrides
            && self.search_path == connection.search_path
            && self.search_path_set == connection.search_path_set
            && self.extension_session.len() == connection.extension_session.len()
            && self
                .extension_session
                .iter()
                .zip(connection.extension_session.iter())
                .all(|((name, value), (current_name, current_value))| {
                    name == current_name && value == current_value
                })
    }
}

/// The session values of extension options, in order.
fn extension_session_values(session: &CaseInsensitiveMap<Value>) -> Vec<(String, Value)> {
    session
        .iter()
        .map(|(name, value)| (name.to_owned(), value.clone()))
        .collect()
}

/// The default of `checkpoint_threshold` (16 MiB).
const DEFAULT_CHECKPOINT_WAL_SIZE: u64 = 16 * 1024 * 1024;

/// `ForceVariantShredding::SetGlobal`: the shredded type of a `force_variant_shredding`
/// value, a type name whose every level is wrapped in `STRUCT(typed_value,
/// untyped_value_index)`.
fn parse_force_variant_shredding(value: &Value) -> Result<LogicalType> {
    use roastedduck_types::LogicalTypeId as L;
    if value.logical_type().id() != L::Varchar {
        return Err(Error::invalid_input(format!(
            "The argument to 'force_variant_shredding' should be of type VARCHAR, not {}",
            value.logical_type()
        )));
    }
    let text = value.to_varchar()?;
    // `UnboundType::TryParseAndDefaultBind`.
    let not_a_type = |_: Error| Error::invalid_input(format!("Could not parse type string '{text}'"));
    let parsed = if text.is_empty() {
        None
    } else {
        let columns = roastedduck_parser::parse_column_list(
            &format!("dummy {text}"),
            &roastedduck_parser::ParserOptions::default(),
        )
        .map_err(not_a_type)?;
        columns
            .columns
            .into_iter()
            .next()
            .map(|column| column.logical_type)
    };
    let bound = match parsed {
        Some(ty) => match ty.info() {
            Some(roastedduck_types::TypeInfo::Unbound(unbound)) => unbound.default_bind().map_err(not_a_type)?,
            _ => ty,
        },
        None => LogicalType::INVALID,
    };
    if matches!(bound.id(), L::Invalid | L::Unbound) {
        return Err(Error::invalid_input(format!(
            "Could not parse the argument '{text}' to 'force_variant_shredding' as a built in type"
        )));
    }
    check_shredding_type(&bound)?;
    Ok(roastedduck_storage::statistics::wrap_shredded_levels(&bound))
}

/// The type checks of `ForceVariantShredding::SetGlobal`.
fn check_shredding_type(ty: &LogicalType) -> Result<()> {
    use roastedduck_types::LogicalTypeId as L;
    if ty.is_nested() {
        if !matches!(ty.id(), L::Struct | L::List) {
            return Err(Error::invalid_input(format!(
                "Shredding can consist of the nested types LIST (for ARRAY Variant values) or STRUCT (for OBJECT \
                 Variant values), not {ty}"
            )));
        }
        if let Some(child) = ty.child_type() {
            check_shredding_type(child)?;
        }
        for (_, field) in ty.struct_children().unwrap_or_default() {
            check_shredding_type(field)?;
        }
        return Ok(());
    }
    match ty.id() {
        L::Boolean
        | L::TinyInt
        | L::SmallInt
        | L::Integer
        | L::BigInt
        | L::HugeInt
        | L::UTinyInt
        | L::USmallInt
        | L::UInteger
        | L::UBigInt
        | L::UHugeInt
        | L::Float
        | L::Double
        | L::Decimal
        | L::Date
        | L::Time
        | L::TimeTz
        | L::TimestampTz
        | L::TimestampTzNs
        | L::Timestamp
        | L::TimestampSec
        | L::TimestampMs
        | L::TimestampNs
        | L::Blob
        | L::Varchar
        | L::Uuid
        | L::Bignum
        | L::TimeNs
        | L::Interval
        | L::Bit
        | L::Geometry => Ok(()),
        _ => Err(Error::invalid_input(format!(
            "Variants can not be shredded on type: {ty}"
        ))),
    }
}

/// Whether `name` is `force_compression`.
fn is_force_compression(name: impl AsRef<[u8]>) -> bool {
    let name = name.as_ref();
    name.eq_ignore_ascii_case(b"force_compression")
}

/// `ForceCompressionSetting::OnSet`: the codec named by `value` (`none` / `auto`: none).
fn parse_force_compression(
    value: &roastedduck_types::Value,
) -> Result<roastedduck_storage::compression::CompressionType> {
    use roastedduck_storage::compression::CompressionType;
    let name = value.to_varchar()?.to_lowercase();
    if name == "none" || name == "auto" {
        return Ok(CompressionType::Auto);
    }
    let compression = CompressionType::from_enum_name(&name).ok_or_else(|| {
        let candidates: Vec<String> = CompressionType::ALL
            .iter()
            .map(|compression| compression.enum_name().to_owned())
            .collect();
        Error::not_implemented(format!(
            "Enum value: unrecognized value \"{name}\" for enum \"CompressionType\"\n{}",
            roastedduck_common::string_util::candidates_error_message(&candidates, &name, "Candidates")
        ))
    })?;
    match compression {
        CompressionType::Constant | CompressionType::Empty => Err(Error::parser(
            "auto / constant cannot be used for force_compression",
        )),
        // `CompressionTypeIsAvailable`: deprecated codecs can no longer be written.
        CompressionType::Chimp | CompressionType::Patas => Err(Error::parser(format!(
            "Attempted to force a deprecated compression type ({compression})"
        ))),
        other => Ok(other),
    }
}

/// Whether `name` is a setting of the secret manager.
fn is_secret_setting(name: impl AsRef<[u8]>) -> bool {
    let name = name.as_ref();
    [
        "secret_directory",
        "allow_persistent_secrets",
        "default_secret_storage",
    ]
    .iter()
    .any(|setting| setting.as_bytes().eq_ignore_ascii_case(name))
}

/// The file `log_query_path` names (`LogQueryPathSetting::OnSet`): a file that exists is
/// written from its start, not emptied.
fn open_query_log(path: &str) -> Result<roastedduck_storage::file_system::StorageFile> {
    use roastedduck_function::registered_files::{ExistingFile, Output};
    use roastedduck_storage::file_system::StorageFile;
    Ok(match Output::open(path.as_bytes(), ExistingFile::Overwrite)? {
        Output::Local(file) => StorageFile::Local(file.into()),
        Output::Registered(cursor) => StorageFile::Registered(cursor),
    })
}

/// DuckDB's default `temp_directory`: `<database>.tmp`, or `.tmp` in memory.
fn default_temp_directory(path: impl AsRef<[u8]>) -> roastedduck_common::ByteString {
    let path = path.as_ref();
    if path.is_empty() {
        ".tmp".into()
    } else {
        roastedduck_common::path::with_suffix(path, ".tmp")
    }
}

/// Configure the explicitly opened main file and temporary directory as allowed
/// paths when external access starts disabled (`DatabaseInstance::Configure`).
fn add_startup_access_paths(config: &mut Config, path: &[u8]) -> Result<()> {
    use roastedduck_function::cast::ValueCast;
    let external = config
        .options
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case("enable_external_access"))
        .map(|(_, value)| value.default_cast_as(&LogicalType::BOOLEAN))
        .transpose()?
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    if external || path.is_empty() {
        return Ok(());
    }
    let paths = database_file_paths(path).collect();
    let temp = config
        .options
        .iter()
        .rev()
        .find(|(name, _)| name.eq_ignore_ascii_case("temp_directory"))
        .map_or_else(
            || Ok(default_temp_directory(path)),
            |(_, value)| {
                if value.is_null() {
                    Ok(roastedduck_common::ByteString::new())
                } else {
                    value.to_varchar_bytes()
                }
            },
        )?;
    add_allowed_config_paths(config, "allowed_paths", paths);
    if !temp.is_empty() {
        let mut temp = roastedduck_function::file_system::sanitize_allowed_path_bytes(&temp);
        if !temp.ends_with(b"/") {
            temp.push(b'/');
        }
        add_allowed_config_paths(config, "allowed_directories", vec![temp]);
    }
    Ok(())
}

/// The files of the database at `path` (`DBConfig::AddAllowedDatabasePath`).
fn database_file_paths(path: &[u8]) -> impl Iterator<Item = roastedduck_common::ByteString> {
    ["", ".wal", ".wal.checkpoint", ".wal.recovery"]
        .into_iter()
        .map(move |suffix| {
            roastedduck_function::file_system::sanitize_allowed_path_bytes(&roastedduck_common::byte_format!(
                "{path}{suffix}"
            ))
        })
}

fn add_allowed_config_paths(config: &mut Config, name: &str, paths: Vec<roastedduck_common::ByteString>) {
    let mut values = config
        .options
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .and_then(|(_, value)| value.children())
        .unwrap_or_default()
        .to_vec();
    for path in paths {
        let value = Value::bytes(LogicalType::VARCHAR, &path);
        if !values.contains(&value) {
            values.push(value);
        }
    }
    config.options.retain(|(key, _)| key != name);
    config
        .options
        .push((name.to_owned(), Value::list(LogicalType::VARCHAR, values)));
}

/// Whether `name` is an option an extension adds rather than a built-in option (DuckDB
/// keeps such start-up options as `unrecognized_options` until the extension loads).
fn is_extension_setting(name: impl AsRef<[u8]>) -> bool {
    let name = name.as_ref();
    crate::settings::canonical_option(name).is_none()
        && roastedduck_function::extension_entries::find_extension(
            name,
            roastedduck_function::extension_entries::EXTENSION_SETTINGS,
        )
        .is_some()
}

/// Whether `ty` is or contains a type of id `id`.
fn contains_type(ty: &LogicalType, id: roastedduck_types::LogicalTypeId) -> bool {
    use roastedduck_types::LogicalTypeId as L;
    if ty.id() == id {
        return true;
    }
    match ty.id() {
        L::List => ty.child_type().is_some_and(|child| contains_type(child, id)),
        L::Array => ty
            .array_child()
            .is_some_and(|(child, _)| contains_type(child, id)),
        L::Map => ty
            .map_key_value()
            .is_some_and(|(key, value)| contains_type(key, id) || contains_type(value, id)),
        L::Struct | L::Tuple => ty
            .struct_children()
            .is_some_and(|children| children.iter().any(|(_, child)| contains_type(child, id))),
        L::Union => ty
            .union_members()
            .is_some_and(|members| members.iter().any(|(_, member)| contains_type(member, id))),
        _ => false,
    }
}

/// Whether `name` is `threads` or its alias `worker_threads`.
fn is_threads_setting(name: impl AsRef<[u8]>) -> bool {
    let name = name.as_ref();
    name.eq_ignore_ascii_case(b"threads") || name.eq_ignore_ascii_case(b"worker_threads")
}

/// Whether `name` is `checkpoint_threshold` or its alias `wal_autocheckpoint`.
fn is_checkpoint_threshold(name: impl AsRef<[u8]>) -> bool {
    let name = name.as_ref();
    name.eq_ignore_ascii_case(b"checkpoint_threshold") || name.eq_ignore_ascii_case(b"wal_autocheckpoint")
}

impl Drop for DatabaseInstance {
    /// Writes a checkpoint of every database file when the last handle goes away
    /// (`checkpoint_on_shutdown`).
    fn drop(&mut self) {
        let checkpoint = self.checkpoint_on_shutdown();
        for database in self.databases.all() {
            let _ = database.close(checkpoint, crate::attached::CloseAction::TryCheckpoint);
        }
        // Detached databases whose close waited for a reference that is gone by now.
        self.databases.close_detached();
    }
}

impl DatabaseInstance {
    /// The opener of files the database opens for itself (`DatabaseFileOpener`): it sees the
    /// global settings.
    pub(crate) fn file_opener(self: &Arc<Self>) -> Result<Arc<roastedduck_function::FunctionClient>> {
        let mut settings = Settings::default();
        for (name, value) in &self.config.options {
            if !is_extension_setting(name) {
                settings.set(name, value)?;
            }
        }
        {
            let globals = self
                .global_settings
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (name, value) in &globals.values {
                match value {
                    Some(value) => settings.set(name, value)?,
                    None => settings.reset(name)?,
                }
            }
        }
        let client = roastedduck_function::FunctionClient::database_opener();
        client.set_object_cache(Arc::clone(&self.object_cache));
        client.set_external_file_cache(Arc::clone(&self.external_file_cache));
        client.set_settings(Arc::new(crate::settings::SettingsSnapshot {
            instance: Arc::downgrade(self),
            settings: Arc::new(settings),
            session_options: Vec::new(),
            search_path: roastedduck_common::ByteString::new(),
            schema: roastedduck_catalog::DEFAULT_SCHEMA.into(),
            extension_session: Vec::new(),
        }));
        Ok(Arc::new(client))
    }

    /// Registers a statically linked extension's catalog entries once.
    /// `DisabledFilesystemsSetting::SetGlobal` / `ResetGlobal`.
    fn set_disabled_file_systems(&self, names: &[&str]) -> Result<()> {
        self.object_cache
            .get::<roastedduck_function::file_system::DisabledFileSystems>(
                roastedduck_function::file_system::DISABLED_FILE_SYSTEMS_KEY,
            )
            .ok_or_else(|| Error::internal("database without a file system registry"))?
            .set(names)
    }

    fn load_static_extension(&self, extension: StaticExtension) -> Result<()> {
        let mut loaded = self
            .loaded_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !loaded.contains(&extension) {
            self.system_catalog.register_extension(extension.name(), || {
                extension.register(&self.system_catalog, &self.loaded_extensions)
            })?;
            if extension == StaticExtension::Azure {
                roastedduck_function::registered_files::Registry::initialize(&self.object_cache)
                    .register(Arc::new(roastedduck_httpfs::azure::AzureBlobFileSystem))?;
                roastedduck_function::registered_files::Registry::initialize(&self.object_cache)
                    .register(Arc::new(roastedduck_httpfs::azure::AzureDfsFileSystem))?;
                self.secrets.register_azure_type();
                self.object_cache.put(
                    roastedduck_httpfs::azure::SECRET_RESOLVER_KEY,
                    Arc::new(roastedduck_httpfs::azure::SecretResolver(Arc::new(
                        crate::secrets::AzureSecretLookup(self.secrets.clone()),
                    ))),
                );
                for option in roastedduck_httpfs::azure::options() {
                    self.add_extension_option(option)?;
                }
            }
            if extension == StaticExtension::Postgres {
                self.secrets.register_postgres_type();
                for option in crate::postgres::settings::options() {
                    self.add_extension_option(option)?;
                }
            }
            if extension == StaticExtension::Aws {
                self.secrets.register_aws_provider();
                for option in crate::aws::options() {
                    self.add_extension_option(option)?;
                }
                for resource in crate::aws::resource_types() {
                    self.external_resource_types.add(resource)?;
                }
            }
            if extension == StaticExtension::Httpfs {
                self.register_http_file_system()?;
            }
            if extension == StaticExtension::Icu {
                self.load_icu_config()?;
            }
            if extension == StaticExtension::Json {
                self.add_extension_option(roastedduck_json::geometry_format_option())?;
            }
            if extension == StaticExtension::LegacyParser {
                self.add_extension_option(legacy_parser_option())?;
            }
            if extension == StaticExtension::Parquet {
                self.load_parquet_config()?;
                // `ParquetExtension::Load` registers the ZSTD file system.
                self.object_cache.put(
                    roastedduck_function::file_system::ZSTD_FILE_SYSTEM_KEY.to_owned(),
                    Arc::new(()),
                );
            }
            if extension == StaticExtension::Postgres {
                self.log_manager
                    .register_type(crate::postgres::logging::log_type());
                self.optimizer_rules
                    .register(Arc::new(crate::postgres::optimizer::Rule))?;
            }
            if extension == StaticExtension::Quack {
                self.secrets.register_quack_type();
                self.log_manager.register_type(crate::quack::log_type());
                self.optimizer_rules
                    .register(Arc::new(crate::quack::optimizer::Rule))?;
                for option in crate::quack::settings::options()? {
                    self.add_extension_option(option)?;
                }
            }
            if extension == StaticExtension::Vss {
                self.index_types
                    .register(Arc::new(roastedduck_storage::index::hnsw::HnswIndexType))?;
                for rule in crate::vss::optimizer_rules() {
                    self.optimizer_rules.register(rule)?;
                }
                for option in crate::vss::options() {
                    self.add_extension_option(option)?;
                }
            }
            loaded.push(extension);
        }
        Ok(())
    }

    fn register_http_file_system(&self) -> Result<()> {
        use roastedduck_httpfs::{HttpFileSystem, HttpSecretResolver, huggingface, s3};

        self.log_manager.register_type(roastedduck_httpfs::log_type());
        let shared = Arc::new(s3::Shared::default());
        self.object_cache.put(s3::Shared::KEY, Arc::clone(&shared));
        let files = roastedduck_function::registered_files::Registry::initialize(&self.object_cache);
        files.register(Arc::new(HttpFileSystem))?;
        files.register(Arc::new(huggingface::HuggingFaceFileSystem))?;
        files.register(Arc::new(s3::S3FileSystem::new(
            self.env.buffer_manager.clone(),
            Arc::clone(&shared),
        )))?;
        self.secrets.register_s3_types();
        let secrets = || Arc::clone(&self.secrets);
        self.object_cache.put(
            roastedduck_httpfs::HTTP_SECRET_RESOLVER_KEY,
            Arc::new(HttpSecretResolver(Arc::new(crate::secrets::HttpSecretLookup(secrets())))),
        );
        self.object_cache.put(
            s3::SECRET_RESOLVER_KEY,
            Arc::new(s3::SecretResolver(Arc::new(crate::secrets::S3SecretLookup(secrets())))),
        );
        self.object_cache.put(
            huggingface::SECRET_RESOLVER_KEY,
            Arc::new(huggingface::SecretResolver(Arc::new(
                crate::secrets::HuggingFaceSecretLookup(secrets()),
            ))),
        );
        for option in roastedduck_httpfs::options().into_iter().chain(s3::options(&shared)) {
            self.add_extension_option(option)?;
        }
        for (name, variable) in s3::ENVIRONMENT {
            if let Ok(text) = std::env::var(variable)
                && let Some(option) = self.extension_option(name)
            {
                let value = Value::varchar(text).default_cast_as(&option.input_type)?;
                self.set_extension_global(&option, Some(value));
            }
        }
        Ok(())
    }

    /// `ParquetExtension::LoadInternal`: real boolean extension settings, with
    /// session defaults for SET and global initial/default values.
    fn load_parquet_config(&self) -> Result<()> {
        for (name, description, boolean, default) in crate::settings::PARQUET_OPTIONS {
            let (input_type, default_value) = if boolean {
                (LogicalType::BOOLEAN, Value::boolean(default.unwrap_or(false)))
            } else {
                (LogicalType::UBIGINT, Value::null(LogicalType::UBIGINT))
            };
            self.add_extension_option(roastedduck_function::ExtensionOption::new(
                name,
                description,
                input_type,
                default_value,
            ))?;
        }
        Ok(())
    }

    /// The configuration parts of `IcuExtension::Load`: the casts and the `TimeZone` and
    /// `Calendar` options.
    fn load_icu_config(&self) -> Result<()> {
        let mut casts = (*self.casts()).clone();
        roastedduck_icu::IcuExtension::register_casts(&mut casts);
        *self.casts.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(casts);
        self.client_casts
            .store(true, std::sync::atomic::Ordering::Release);
        for option in roastedduck_icu::IcuExtension::options() {
            self.add_extension_option(option)?;
        }
        Ok(())
    }

    /// The collations extensions registered in the system catalog, with whether they are
    /// combinable.
    pub(crate) fn extension_collations(&self) -> Vec<(roastedduck_common::ByteString, bool)> {
        let Some(schema) = self.system_catalog.schema(
            &roastedduck_catalog::Transaction::system(),
            &roastedduck_ast::SchemaKey::main(),
        ) else {
            return Vec::new();
        };
        let Some(schema) = schema.as_schema() else {
            return Vec::new();
        };
        schema
            .collations
            .scan(&roastedduck_catalog::Transaction::system())
            .iter()
            .filter_map(|entry| match &entry.kind {
                roastedduck_catalog::EntryKind::Collation(collation) => {
                    Some((entry.name().to_owned(), collation.combinable))
                }
                _ => None,
            })
            .collect()
    }

    /// The cast functions.
    pub(crate) fn casts(&self) -> Arc<CastFunctionSet> {
        Arc::clone(&self.casts.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// `DBConfig::AddExtensionOption`: a start-up value given under the option's name, or
    /// else its default, becomes its global value. DuckDB does not check start-up values; ours
    /// go through the option's callback, because some callbacks keep what they are told.
    fn add_extension_option(&self, option: roastedduck_function::ExtensionOption) -> Result<()> {
        let given = {
            let mut unrecognized = self
                .unrecognized_options
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let position = unrecognized
                .iter()
                .position(|(name, _)| name.eq_ignore_ascii_case(&option.name));
            position.map(|position| unrecognized.remove(position).1)
        };
        let mut globals = self
            .extension_globals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut value = given.or_else(|| globals.get(&option.name).cloned());
        if let (Some(value), Some(check)) = (&mut value, &option.set_function) {
            *value = value.default_cast_as(&option.input_type)?;
            check(value, SetScope::Global)?;
        }
        let value = value.unwrap_or_else(|| option.default_value.clone());
        if !value.is_null() {
            globals.insert(&option.name, value);
        }
        drop(globals);
        let mut options = self
            .extension_options
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        options.retain(|existing| !existing.name.eq_ignore_ascii_case(&option.name));
        options.push(option);
        Ok(())
    }

    /// The extension option called `name` (case-insensitive), if an extension added it
    /// (`DBConfig::TryGetExtensionOption`).
    pub(crate) fn extension_option(
        &self,
        name: impl AsRef<[u8]>,
    ) -> Option<roastedduck_function::ExtensionOption> {
        let name = name.as_ref();
        self.extension_options
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|option| option.name.as_bytes().eq_ignore_ascii_case(name))
            .cloned()
    }

    /// `access_mode`, fixed when the database opened.
    pub(crate) fn access_mode(&self) -> crate::config::AccessMode {
        self.config.access_mode
    }

    /// The current value of global boolean option `name` (`DBConfig::options`): as last
    /// set globally, else as configured at start-up, else `false`.
    pub(crate) fn global_flag(&self, name: &str) -> bool {
        self.global_flag_or(name, false)
    }

    /// [`Self::global_flag`] of an option with another default.
    fn global_flag_or(&self, name: &str, default: bool) -> bool {
        let flag = |value: &Value| {
            value
                .default_cast_as(&LogicalType::BOOLEAN)
                .ok()
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
        };
        let globals = self.global_settings.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, value)) = globals.values.iter().find(|(option, _)| *option == name) {
            return value.as_ref().map_or(default, flag);
        }
        drop(globals);
        self.config
            .options
            .iter()
            .find(|(option, _)| option.eq_ignore_ascii_case(name))
            .map_or(default, |(_, value)| flag(value))
    }

    /// `HTTPUtil::Request`'s check that the file access settings of the database allow a request to
    /// `url`. For requests that may belong to no query.
    pub(crate) fn verify_can_request(self: &Arc<Self>, url: &str) -> Result<()> {
        if self.global_flag_or("enable_external_access", true) {
            return Ok(());
        }
        let _opener = roastedduck_function::file_system::activate_opener(self.file_opener()?);
        roastedduck_function::file_system::verify_can_request(url)
    }

    /// The global value of the extension option `name`, if it is not NULL
    /// (`DBConfig::TryGetCurrentSetting`).
    pub(crate) fn extension_global(&self, name: &str) -> Option<Value> {
        self.extension_globals
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(name)
            .filter(|value| !value.is_null())
            .cloned()
    }

    /// Every extension option with its global value.
    pub(crate) fn extension_option_values(&self) -> Vec<(roastedduck_function::ExtensionOption, Value)> {
        let globals = self
            .extension_globals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.extension_options
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|option| {
                let value = globals
                    .get(&option.name)
                    .cloned()
                    .unwrap_or_else(|| option.default_value.clone());
                (option.clone(), value)
            })
            .collect()
    }

    /// The global value of extension option `name`, if an extension added it.
    pub(crate) fn extension_option_value(&self, name: &str) -> Option<Value> {
        let globals = self
            .extension_globals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let options = self
            .extension_options
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let option = options
            .iter()
            .find(|option| option.name.eq_ignore_ascii_case(name))?;
        let value = globals.get(&option.name).unwrap_or(&option.default_value);
        Some(value.clone())
    }

    /// Sets (`Some`) or resets (`None`, to the default) the global value of extension
    /// option `option` (`DBConfig::SetOption` / `ResetOption`).
    pub(crate) fn set_extension_global(
        &self,
        option: &roastedduck_function::ExtensionOption,
        value: Option<Value>,
    ) {
        let mut globals = self
            .extension_globals
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match value {
            Some(value) => {
                globals.insert(&option.name, value);
            }
            None if !option.default_value.is_null() => {
                globals.insert(&option.name, option.default_value.clone());
            }
            None => {
                globals.remove(&option.name);
            }
        }
    }

    /// Keeps a start-up option no option knows (yet) for the extension that adds it.
    pub(crate) fn add_unrecognized_option(&self, name: &str, value: Value) {
        if let Some(option) = self.extension_option(name) {
            self.set_extension_global(&option, Some(value));
            return;
        }
        let mut unrecognized = self
            .unrecognized_options
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        unrecognized.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        unrecognized.push((name.to_owned(), value));
    }

    fn is_loaded(&self, extension: StaticExtension) -> bool {
        self.loaded_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&extension)
    }

    /// Whether a loaded extension registers a parser override (DuckDB's
    /// `ParserExtension::Register`; the `legacy_parser` extension's 1.5 parser).
    fn has_parser_extension(&self) -> bool {
        self.is_loaded(StaticExtension::LegacyParser)
    }

    /// The extension providing pragma `name`, if one is loaded.
    fn extension_with_pragma(&self, name: impl AsRef<[u8]>) -> Option<StaticExtension> {
        let name = name.as_ref();
        self.loaded_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .find(|extension| extension.has_pragma(name))
    }

    /// Whether a loaded extension has a pragma `name`.
    fn has_extension_pragma(&self, name: impl AsRef<[u8]>) -> bool {
        let name = name.as_ref();
        self.extension_with_pragma(name).is_some()
    }

    /// The SQL the pragma `name` of a loaded extension stands for (a
    /// `PragmaFunction::PragmaCall` with a query).
    fn extension_pragma_query(&self, name: impl AsRef<[u8]>, parameters: &[Value]) -> Result<String> {
        let name = name.as_ref();
        self.extension_with_pragma(name)
            .ok_or_else(|| {
                Error::internal(roastedduck_common::byte_format!(
                    "no extension has the pragma {name}"
                ))
            })?
            .pragma_query(name, parameters)
    }

    /// `SET threads` (`ThreadsSetting::SetGlobal`), or the default thread count for
    /// `RESET threads` (`None`).
    fn set_threads(&self, value: Option<&roastedduck_types::Value>) -> Result<()> {
        let threads = match value {
            Some(value) => {
                let threads = ValueCast::default_cast_as(value, &LogicalType::BIGINT)?
                    .as_i128()
                    .unwrap_or(0);
                if threads < 1 {
                    return Err(Error::new(ErrorKind::Syntax, "Must have at least 1 thread!"));
                }
                usize::try_from(threads).unwrap_or(usize::MAX)
            }
            None => roastedduck_execution::default_threads(),
        };
        self.env.scheduler.set_threads(threads);
        Ok(())
    }

    /// `SET`/`RESET` (`None`) of the buffer manager's options: `memory_limit` (alias
    /// `max_memory`), `temp_directory`, `max_temp_directory_size`,
    /// `block_allocator_memory` and `enable_external_file_cache` (the buffer-managed file
    /// cache); other names are ignored.
    fn set_buffer_setting(&self, name: &str, value: Option<&roastedduck_types::Value>) -> Result<()> {
        let buffer_manager = &self.env.buffer_manager;
        let name = name.to_ascii_lowercase();
        match name.as_str() {
            "initial_column_segment_size" => {
                // Validated by `InitialColumnSegmentSizeSetting::OnSet`; read by every append
                // (`ColumnData::AppendTransientSegment`).
                let size = match value {
                    Some(value) => ValueCast::default_cast_as(value, &LogicalType::UBIGINT)?
                        .as_u64()
                        .unwrap_or(roastedduck_buffer::DEFAULT_INITIAL_COLUMN_SEGMENT_SIZE),
                    None => roastedduck_buffer::DEFAULT_INITIAL_COLUMN_SEGMENT_SIZE,
                };
                buffer_manager.set_initial_column_segment_size(size);
                Ok(())
            }
            "enable_fsst_vectors" => {
                // `EnableFSSTVectorsSetting`, read by FSST scans.
                let enable = match value {
                    Some(value) => ValueCast::default_cast_as(value, &LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(false),
                    None => false,
                };
                buffer_manager.set_enable_fsst_vectors(enable);
                Ok(())
            }
            "external_file_cache_local_max_block_size"
            | "external_file_cache_remote_max_block_size"
            | "external_file_cache_remote_min_block_size" => {
                let bytes = value
                    .map(|value| ValueCast::default_cast_as(value, &LogicalType::UBIGINT))
                    .transpose()?
                    .and_then(|value| value.as_u64());
                match name.as_str() {
                    "external_file_cache_local_max_block_size" => self
                        .external_file_cache
                        .set_max_block_size(false, bytes.unwrap_or(16 << 10)),
                    "external_file_cache_remote_max_block_size" => self
                        .external_file_cache
                        .set_max_block_size(true, bytes.unwrap_or(2 << 20)),
                    _ => self
                        .external_file_cache
                        .set_remote_min_block_size(bytes.unwrap_or(4096)),
                }
                Ok(())
            }
            "external_file_cache_request_sizing" => {
                self.external_file_cache
                    .set_request_sizing(value.and_then(Value::as_str).unwrap_or("AUTO"));
                Ok(())
            }
            "external_file_cache_spill" => {
                let enable = value
                    .map(|value| ValueCast::default_cast_as(value, &LogicalType::BOOLEAN))
                    .transpose()?
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                self.external_file_cache.set_spill(enable);
                Ok(())
            }
            "cache_local_files" => {
                let enable = value
                    .map(|value| ValueCast::default_cast_as(value, &LogicalType::BOOLEAN))
                    .transpose()?
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                self.external_file_cache.set_cache_local_files(enable);
                Ok(())
            }
            "enable_external_file_cache" => {
                // `EnableExternalFileCacheSetting::OnSet`.
                let enable = match value {
                    Some(value) => ValueCast::default_cast_as(value, &LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(true),
                    None => true,
                };
                self.external_file_cache.set_enabled(enable);
                Ok(())
            }
            "memory_limit" | "max_memory" => {
                // A percentage is of the system's memory (`MaxMemorySetting::SetGlobal`).
                let limit = match value {
                    Some(value) => roastedduck_buffer::parse_memory_limit_or_percentage(
                        &value.to_varchar()?,
                        roastedduck_buffer::system_available_memory,
                    )?,
                    None => roastedduck_buffer::default_memory_limit(),
                };
                buffer_manager.set_memory_limit(limit)
            }
            "temp_directory" => {
                if !roastedduck_function::file_system::external_access_enabled() {
                    return Err(Error::new(
                        roastedduck_common::ErrorKind::Permission,
                        "Modifying the temp_directory has been disabled by configuration",
                    ));
                }
                let directory = match value {
                    Some(value) if value.is_null() => roastedduck_common::ByteString::new(),
                    Some(value) => value.to_varchar_bytes()?,
                    None => default_temp_directory(&self.path),
                };
                buffer_manager.set_temporary_directory(&directory)
            }
            "max_temp_directory_size" => {
                let limit = value
                    .filter(|value| value.as_str() != Some(crate::settings::DEFAULT_MAX_TEMP_DIRECTORY_SIZE))
                    .map(|value| roastedduck_buffer::parse_memory_limit(&value.to_varchar()?))
                    .transpose()?;
                buffer_manager.set_swap_limit(limit)
            }
            "temp_file_encryption" => {
                // `TempFileEncryptionSetting::OnSet` (`RESET` has no check): temporary
                // files keep their format.
                if value.is_some() && buffer_manager.has_files_in_temporary_directory() {
                    return Err(Error::new(
                        roastedduck_common::ErrorKind::Permission,
                        "Existing temporary files found: Modifying the temp_file_encryption setting while there \
                         are existing temporary files is disabled.",
                    ));
                }
                let enabled = match value {
                    Some(value) => ValueCast::default_cast_as(value, &LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(false),
                    None => false,
                };
                buffer_manager.set_temp_file_encryption(enabled);
                Ok(())
            }
            "block_allocator_memory" => {
                let size = match value {
                    Some(value) => crate::settings::block_allocator_size(value, buffer_manager.max_memory())?,
                    None => 0,
                };
                buffer_manager.pool().allocator().resize(size as usize)
            }
            _ => Ok(()),
        }
    }

    /// `SET` / `RESET` (`None`) of `variant_minimum_shredding_size` and
    /// `force_variant_shredding`; other names are ignored.
    fn set_variant_shredding_setting(
        &self,
        name: &str,
        value: Option<&roastedduck_types::Value>,
    ) -> Result<()> {
        use roastedduck_storage::table::VariantShreddingConfig;
        let update: Box<dyn FnOnce(&mut VariantShreddingConfig)> =
            if name.eq_ignore_ascii_case("variant_minimum_shredding_size") {
                let rows = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::BIGINT)?
                        .as_i64()
                        .unwrap_or(0),
                    None => VariantShreddingConfig::default().minimum_size,
                };
                Box::new(move |config| config.minimum_size = rows)
            } else if name.eq_ignore_ascii_case("debug_force_variant_shredding")
                || name.eq_ignore_ascii_case("force_variant_shredding")
            {
                let forced = value.map(parse_force_variant_shredding).transpose()?;
                Box::new(move |config| config.forced_type = forced)
            } else {
                return Ok(());
            };
        let config = {
            let mut config = self
                .variant_shredding
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            update(&mut config);
            config.clone()
        };
        for database in self.databases.all() {
            database.storage.set_variant_shredding_config(config.clone());
        }
        Ok(())
    }

    /// How checkpoints shred VARIANT columns.
    fn variant_shredding_config(&self) -> roastedduck_storage::table::VariantShreddingConfig {
        self.variant_shredding
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// `SET` / `RESET` (`None`) of `wal_autocheckpoint_entries`; other names are ignored.
    fn set_wal_autocheckpoint_entries(
        &self,
        name: &str,
        value: Option<&roastedduck_types::Value>,
    ) -> Result<()> {
        if !name.eq_ignore_ascii_case("wal_autocheckpoint_entries") {
            return Ok(());
        }
        let entries = match value {
            Some(value) => {
                use roastedduck_function::cast::ValueCast;
                value
                    .default_cast_as(&roastedduck_types::LogicalType::UBIGINT)?
                    .as_u64()
                    .unwrap_or(0)
            }
            None => 0,
        };
        self.wal_autocheckpoint_entries
            .store(entries, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// `SET checkpoint_threshold` (`CheckpointThresholdSetting::SetGlobal`).
    fn set_checkpoint_threshold(&self, value: &roastedduck_types::Value) -> Result<()> {
        let limit = roastedduck_buffer::parse_memory_limit(&value.to_varchar()?)?;
        self.checkpoint_wal_size
            .store(limit, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// `SET force_compression` / `RESET force_compression` (`None`): stores the setting and
    /// hands it to the storage of every attached database.
    fn set_force_compression(&self, value: Option<&roastedduck_types::Value>) -> Result<()> {
        let forced = match value {
            Some(value) => parse_force_compression(value)?,
            None => roastedduck_storage::compression::CompressionType::Auto,
        };
        let config = {
            let mut config = self
                .compression
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            config.force_compression = forced;
            *config
        };
        for database in self.databases.all() {
            database.storage.set_compression_config(config);
        }
        Ok(())
    }

    /// `SET` / `RESET` (`None`) of `disabled_compression_methods`
    /// (`DisabledCompressionMethodsSetting::SetGlobal`) and `force_bitpacking_mode`
    /// (`ForceBitpackingModeSetting::OnSet`); other names are ignored.
    fn set_disabled_compression_methods(
        &self,
        name: &str,
        value: Option<&roastedduck_types::Value>,
    ) -> Result<()> {
        use roastedduck_storage::compression::{CompressionConfig, CompressionType};
        if name.eq_ignore_ascii_case("debug_verification_mode") {
            let verify = match value {
                Some(value) => value.to_varchar()?.eq_ignore_ascii_case("VERIFY_FUNCTIONS"),
                None => false,
            };
            roastedduck_function::verification::set_verify_functions(verify);
        } else if name.eq_ignore_ascii_case("debug_force_bitpacking_mode")
            || name.eq_ignore_ascii_case("force_bitpacking_mode")
        {
            let mode = match value {
                Some(value) => {
                    let text = value.to_varchar()?;
                    CompressionConfig::bitpacking_mode_from_name(&text).ok_or_else(|| {
                        roastedduck_function::logging::enum_error(
                            &text,
                            "BitpackingMode",
                            &[
                                "INVALID",
                                "AUTO",
                                "CONSTANT",
                                "CONSTANT_DELTA",
                                "DELTA_FOR",
                                "FOR",
                            ],
                        )
                    })?
                }
                None => CompressionConfig::default().force_bitpacking_mode,
            };
            let config = {
                let mut config = self
                    .compression
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                config.force_bitpacking_mode = mode;
                *config
            };
            for database in self.databases.all() {
                database.storage.set_compression_config(config);
            }
            return Ok(());
        }
        if !name.eq_ignore_ascii_case("disabled_compression_methods") {
            return Ok(());
        }
        let mut methods = Vec::new();
        if let Some(value) = value {
            for entry in value.to_varchar()?.split(',') {
                let param = entry.trim().to_lowercase();
                if param.is_empty() {
                    continue;
                }
                if param == "none" {
                    methods.clear();
                    break;
                }
                let compression = CompressionType::from_enum_name(&param).ok_or_else(|| {
                    let candidates: Vec<String> = CompressionType::ALL
                        .iter()
                        .map(|compression| compression.enum_name().to_owned())
                        .collect();
                    Error::not_implemented(format!(
                        "Enum value: unrecognized value \"{param}\" for enum \"CompressionType\"\n{}",
                        roastedduck_common::string_util::candidates_error_message(
                            &candidates,
                            &param,
                            "Candidates"
                        )
                    ))
                })?;
                if matches!(
                    compression,
                    CompressionType::Auto
                        | CompressionType::Constant
                        | CompressionType::Empty
                        | CompressionType::Uncompressed
                ) {
                    return Err(Error::invalid_input(format!(
                        "Compression method {param} cannot be disabled"
                    )));
                }
                methods.push(compression);
            }
        }
        let config = {
            let mut config = self
                .compression
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            config.set_disabled(&methods);
            *config
        };
        for database in self.databases.all() {
            database.storage.set_compression_config(config);
        }
        Ok(())
    }

    /// `SET` / `RESET` (`None`) of the settings checkpoints follow
    /// (`ExperimentalMetadataReuseSetting`, `ForceColumnMetadataReuseSetting`,
    /// `MaxVacuumTasksSetting`, `DebugCheckpointAbortSetting`); other names are ignored.
    fn set_checkpoint_setting(&self, name: &str, value: Option<&roastedduck_types::Value>) -> Result<()> {
        use roastedduck_function::cast::ValueCast;
        use roastedduck_storage::storage_manager::{CheckpointAbort, CheckpointConfig};
        let lower = name.to_ascii_lowercase();
        let update: Box<dyn Fn(&mut CheckpointConfig)> = match (lower.as_str(), value) {
            ("experimental_metadata_reuse" | "force_column_metadata_reuse", value) => {
                let enabled = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(false),
                    None => lower == "experimental_metadata_reuse",
                };
                if lower == "experimental_metadata_reuse" {
                    Box::new(move |config| config.metadata_reuse = enabled)
                } else {
                    Box::new(move |config| config.force_column_metadata_reuse = enabled)
                }
            }
            ("max_vacuum_tasks", value) => {
                let tasks = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::UBIGINT)?
                        .as_u64()
                        .unwrap_or(0),
                    None => CheckpointConfig::default().max_vacuum_tasks,
                };
                Box::new(move |config| config.max_vacuum_tasks = tasks)
            }
            // `DebugCheckpointSleepMsSetting`.
            ("debug_checkpoint_sleep_ms", value) => {
                let sleep_ms = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::UBIGINT)?
                        .as_u64()
                        .unwrap_or(0),
                    None => CheckpointConfig::default().sleep_ms,
                };
                Box::new(move |config| config.sleep_ms = sleep_ms)
            }
            // `GeometryMinimumShreddingSize`.
            ("geometry_minimum_shredding_size", value) => {
                let rows = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::BIGINT)?
                        .as_i64()
                        .unwrap_or(0),
                    None => CheckpointConfig::default().geometry_minimum_shredding_size,
                };
                Box::new(move |config| config.geometry_minimum_shredding_size = rows)
            }
            // `DebugForceCommitFailureSetting` / `DebugForceCommitRevertFailureSetting`.
            (
                "debug_force_commit_failure"
                | "debug_force_commit_revert_failure"
                | "debug_force_flush_append_failure",
                value,
            ) => {
                let enabled = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(false),
                    None => false,
                };
                if lower == "debug_force_flush_append_failure" {
                    self.transactions.set_flush_append_failure(enabled);
                    return Ok(());
                }
                let (commit, revert) = if lower == "debug_force_commit_failure" {
                    (Some(enabled), None)
                } else {
                    (None, Some(enabled))
                };
                self.transactions.set_commit_failure_injection(commit, revert);
                return Ok(());
            }
            // `DebugVerifyBlocksSetting`.
            ("debug_verify_blocks", value) => {
                let verify = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(false),
                    None => false,
                };
                Box::new(move |config| config.verify_blocks = verify)
            }
            // `PRAGMA force_checkpoint` (`DBConfigOptions::force_checkpoint`).
            ("force_checkpoint", value) => {
                let force = value.and_then(roastedduck_types::Value::as_bool).unwrap_or(false);
                Box::new(move |config| config.force = force)
            }
            // `DebugCheckpointAbortSetting::OnSet`.
            ("debug_checkpoint_abort", Some(value)) => {
                if value.is_null() {
                    return Err(Error::invalid_input(
                        "debug_checkpoint_abort setting cannot be NULL",
                    ));
                }
                let text = value.to_varchar()?;
                let abort = CheckpointAbort::from_name(&text).ok_or_else(|| {
                    let names: Vec<&str> = CheckpointAbort::ALL.iter().map(|(_, name)| *name).collect();
                    roastedduck_function::logging::enum_error(&text, "CheckpointAbort", &names)
                })?;
                Box::new(move |config| config.abort = abort)
            }
            ("debug_checkpoint_abort", None) => Box::new(|config| config.abort = CheckpointAbort::NoAbort),
            _ => return Ok(()),
        };
        let config = {
            let mut config = self
                .checkpoint_config
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            update(&mut config);
            *config
        };
        for database in self.databases.all() {
            database.storage.set_checkpoint_config(config);
        }
        Ok(())
    }

    /// `SET` / `RESET` (`None`) of the settings of optimistic writes
    /// (`EnableOptimisticWriteSetting`, `WriteBufferRowGroupCountSetting`,
    /// `WriteBufferRowGroupMemoryLimitSetting`) and of the `threads` and
    /// `geometry_minimum_shredding_size` they depend on; other names are ignored.
    fn set_optimistic_write_setting(
        &self,
        name: &str,
        value: Option<&roastedduck_types::Value>,
    ) -> Result<()> {
        use roastedduck_function::cast::ValueCast;
        let lower = name.to_ascii_lowercase();
        let defaults = roastedduck_storage::OptimisticWriteConfig::default();
        let update: Box<dyn Fn(&mut roastedduck_storage::OptimisticWriteConfig)> = match lower.as_str() {
            "enable_optimistic_write" => {
                let enabled = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(false),
                    None => defaults.enabled,
                };
                Box::new(move |config| config.enabled = enabled)
            }
            "write_buffer_row_group_count" => {
                let count = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::UBIGINT)?
                        .as_u64()
                        .unwrap_or(0),
                    None => defaults.row_group_count,
                };
                Box::new(move |config| config.row_group_count = count)
            }
            "write_buffer_row_group_memory_limit" => {
                let limit = value
                    .map(|value| roastedduck_buffer::parse_memory_limit(&value.to_varchar()?))
                    .transpose()?;
                Box::new(move |config| config.memory_limit = limit)
            }
            "geometry_minimum_shredding_size" => {
                let rows = match value {
                    Some(value) => value
                        .default_cast_as(&roastedduck_types::LogicalType::BIGINT)?
                        .as_i64()
                        .unwrap_or(0),
                    None => defaults.geometry_minimum_shredding_size,
                };
                Box::new(move |config| config.geometry_minimum_shredding_size = rows)
            }
            _ if is_threads_setting(name) => {
                let threads = self.env.threads() as u64;
                Box::new(move |config| config.threads = threads)
            }
            _ => return Ok(()),
        };
        let config = {
            let mut config = self
                .optimistic_write
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            update(&mut config);
            *config
        };
        for database in self.databases.all() {
            database.storage.set_optimistic_write_config(config);
        }
        Ok(())
    }

    /// How large appends are written to database files before they commit.
    fn optimistic_write_config(&self) -> roastedduck_storage::OptimisticWriteConfig {
        *self
            .optimistic_write
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// How checkpoints reuse metadata.
    fn checkpoint_config(&self) -> roastedduck_storage::storage_manager::CheckpointConfig {
        *self
            .checkpoint_config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The compression settings checkpoints use.
    pub(crate) fn compression_config(&self) -> roastedduck_storage::compression::CompressionConfig {
        *self
            .compression
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `ALTER DATABASE` (`DatabaseManager::Alter`): `SET ALIAS TO` renames an attached
    /// database (`RenameDatabase`), and the default database follows its name.
    fn alter_database(&self, info: &roastedduck_ast::AlterInfo) -> Result<()> {
        let roastedduck_ast::AlterInfoKind::AlterDatabase(
            roastedduck_ast::AlterDatabaseInfo::RenameDatabase(rename),
        ) = &info.kind
        else {
            return Err(Error::internal("Unsupported ALTER DATABASE operation"));
        };
        let (name, new_name) = (&info.catalog, &rename.new_name);
        if !self.databases.rename(name, new_name)? {
            if info.if_not_found == roastedduck_ast::OnEntryNotFound::ThrowException {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Failed to rename database \"{name}\": database not found"
                )));
            }
            return Ok(());
        }
        let mut default = self
            .default_database
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if default
            .as_deref()
            .is_some_and(|default| default.eq_ignore_ascii_case(name))
        {
            *default = Some(new_name.clone());
        }
        Ok(())
    }

    /// The name of the database opened at start-up.
    pub(crate) fn default_database_name(&self) -> roastedduck_common::ByteString {
        self.default_database
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .unwrap_or_else(|| "memory".into())
    }

    /// The attached database called `name` (not one still loading).
    pub(crate) fn database(&self, name: impl AsRef<[u8]>) -> Result<Arc<AttachedDatabase>> {
        let name = name.as_ref();
        self.databases
            .get(name)
            .filter(|database| !database.is_loading())
            .ok_or_else(|| {
                Error::binder(roastedduck_common::byte_format!(
                    "Catalog \"{name}\" does not exist!"
                ))
            })
    }

    /// The catalogs the binder sees: `default` first, the other attached databases,
    /// then `system`. Databases still loading are seen only with `loading` (the
    /// connection replaying a WAL).
    pub(crate) fn catalogs(&self, default: &[u8], loading: bool) -> Vec<Arc<Catalog>> {
        let mut catalogs = self.databases.catalogs(default, loading);
        catalogs.push(Arc::clone(&self.system_catalog));
        catalogs
    }

    /// Checkpoints the database `name` a commit wrote to when its WAL grew beyond
    /// `checkpoint_threshold`, unless other transactions are running
    /// (`DuckTransactionManager::CanCheckpoint`). Like DuckDB, the WAL size before the
    /// commit plus the commit's `estimated_size` is compared, which counts only the data
    /// pointers of optimistically written row groups (`AutomaticCheckpoint`).
    ///
    /// `blocks_concurrent` tells whether the committed transaction updated rows or
    /// dropped catalog entries: then it does not checkpoint while other transactions run
    /// (`GetCheckpointType`). A failing checkpoint reports that the commit succeeded
    /// (`BuildAutocheckpointError`).
    ///
    /// An in-memory database has no WAL: its WAL size grows by the `estimated_size` of
    /// each commit (with the index memory), and it checkpoints automatically only when no
    /// other transaction runs (DuckDB cannot vacuum then; roastedduck does not compress then
    /// either).
    fn auto_checkpoint(
        &self,
        database: &Arc<AttachedDatabase>,
        blocks_concurrent: bool,
        estimated_size: u64,
        skip_checkpoint: bool,
    ) -> Result<()> {
        let threshold = self
            .checkpoint_wal_size
            .load(std::sync::atomic::Ordering::Relaxed);
        let storage = match &database.storage {
            crate::attached::DatabaseStorage::Postgres(_) | crate::attached::DatabaseStorage::Quack(_) => {
                return Ok(());
            }
            crate::attached::DatabaseStorage::File(storage) => storage,
            crate::attached::DatabaseStorage::InMemory(storage) => {
                storage.add_wal_size(estimated_size);
                if storage.wal_size() <= threshold
                    || skip_checkpoint
                    || self.transactions.is_active_in(database.catalog.locks().database)
                {
                    return Ok(());
                }
                // Nothing was logged: the commit itself failed (`error.Merge`).
                return database
                    .create_checkpoint(
                        crate::storage::CheckpointMode::Automatic,
                        Some(&self.transactions),
                    )
                    .map_err(|error| {
                        Error::new(
                            ErrorKind::Transaction,
                            format!("Failed to commit: {}", error.raw_message()),
                        )
                    });
            }
        };
        let Some(wal) = storage.wal() else {
            return Ok(());
        };
        if skip_checkpoint {
            return Ok(());
        }
        // `SingleFileStorageManager::AutomaticCheckpoint`: the WAL size or entry count.
        let entry_limit = self
            .wal_autocheckpoint_entries
            .load(std::sync::atomic::Ordering::Relaxed);
        let (size, entries) = {
            let guard = wal.lock();
            (
                guard.size_before_last_commit(),
                guard.entries_before_last_commit(),
            )
        };
        if size + estimated_size <= threshold && !(entry_limit > 0 && entries >= entry_limit) {
            return Ok(());
        }
        let no_wal_writes = wal.lock().no_writes();
        if self.transactions.is_active_in(database.catalog.locks().database) {
            // Other transactions may need older data: a concurrent checkpoint, unless this
            // transaction made changes they must not see; the checkpoint lock must be free,
            // also of committed changes older transactions still need.
            if blocks_concurrent
                || self
                    .transactions
                    .retains_changes(u64::MAX, database.catalog.locks().database)
                || database.catalog.locks().checkpoint.try_exclusive().is_none()
            {
                return Ok(());
            }
        }
        database
            .create_checkpoint(crate::storage::CheckpointMode::Automatic, Some(&self.transactions))
            .map_err(|error| {
                if no_wal_writes {
                    // Nothing was logged: the commit itself failed (`error.Merge`).
                    return Error::new(
                        ErrorKind::Transaction,
                        format!("Failed to commit: {}", error.raw_message()),
                    );
                }
                let recovery = if database.is_initial() {
                    "Reopen the database instance to recover."
                } else {
                    "Detach and reattach the database to recover."
                };
                Error::new(
                    error.kind(),
                    format!(
                        "Transaction COMMIT succeeded and is durable, but the autocheckpoint failed. {recovery} {}",
                        error.raw_message()
                    ),
                )
            })
    }

    /// The checkpoint the commit of `transaction` runs instead of logging its `changes`
    /// (`DuckTransactionManager::CommitTransaction` with
    /// `skip_wal_write_due_to_checkpoint`): the commit checkpoints (`CanCheckpoint`: the
    /// WAL of the database it wrote to would grow beyond `checkpoint_threshold` or holds
    /// `wal_autocheckpoint_entries` entries, and the transaction gets the checkpoint lock
    /// exclusively) and its estimated size is at least `skip_wal_threshold`
    /// (`auto_checkpoint_skip_wal_threshold`). The commit then holds the WAL lock until
    /// the checkpoint ends, and a failing checkpoint fails the commit (`error.Merge`).
    /// Without, the commit is logged and [`DatabaseInstance::auto_checkpoint`] decides
    /// after it.
    fn skip_wal_checkpoint(
        &self,
        transaction: &Transaction,
        database: Arc<AttachedDatabase>,
        changes: &CommittedChanges,
        skip_checkpoint: bool,
        skip_wal_threshold: u64,
    ) -> Option<roastedduck_storage::transaction::CommitCheckpoint<'static>> {
        if skip_checkpoint || changes.properties.estimated_size < skip_wal_threshold {
            return None;
        }
        if roastedduck_catalog::checkpoint::has_pending_index_replays(&database.catalog) {
            return None;
        }
        let storage = database.storage.file()?;
        if storage.is_read_only() {
            return None;
        }
        let wal = storage.wal()?;
        {
            // `SingleFileStorageManager::AutomaticCheckpoint`; a database that does not
            // log commits (`NO_WAL_WRITES`) has nothing to skip.
            let guard = wal.lock();
            let threshold = self
                .checkpoint_wal_size
                .load(std::sync::atomic::Ordering::Relaxed);
            let entry_limit = self
                .wal_autocheckpoint_entries
                .load(std::sync::atomic::Ordering::Relaxed);
            if guard.no_writes()
                || (guard.size() + changes.properties.estimated_size <= threshold
                    && !(entry_limit > 0 && guard.entries() >= entry_limit))
            {
                return None;
            }
        }
        // Committed transactions that updated rows or changed the catalog hold the
        // checkpoint lock while older transactions need their changes
        // (`recently_committed_transactions`).
        if self
            .transactions
            .retains_changes(transaction.transaction_id, database.catalog.locks().database)
        {
            return None;
        }
        let checkpoint = transaction.try_checkpoint_lock(database.catalog.locks())?;
        let transactions = Arc::clone(&self.transactions);
        Some(Box::new(move |wal| {
            database.checkpoint_after_commit(&transactions, checkpoint, wal)
        }))
    }

    /// Whether `checkpoint_on_shutdown` is on (`PRAGMA disable_checkpoint_on_shutdown`).
    fn checkpoint_on_shutdown(&self) -> bool {
        !self.config.options.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("checkpoint_on_shutdown") && value.as_bool() == Some(false)
        }) && !self
            .shutdown_checkpoint_disabled
            .load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// The thread-local context of a running query (see [`Connection::query_scope`]).
pub(crate) struct QueryScope {
    _metrics: roastedduck_common::profiling::ActiveMetricsGuard,
    _opener: roastedduck_function::file_system::OpenerGuard,
}

/// A database instance (DuckDB's `DuckDB`). Cheap to clone; clones share the instance.
#[derive(Clone, Debug)]
pub struct Database {
    /// Dropped before the instance.
    open: Option<Arc<OpenHandle>>,
    instance: Arc<DatabaseInstance>,
}

/// What the handles of the user share, but not those the database makes for itself. The
/// sessions of a quack server keep the instance alive, so they have to end when the last
/// handle goes, not when the instance does.
#[derive(Debug)]
struct OpenHandle(std::sync::Weak<DatabaseInstance>);

/// A database as the instance cache remembers it, without keeping it open.
#[derive(Debug)]
pub(crate) struct OpenDatabase {
    open: std::sync::Weak<OpenHandle>,
    instance: std::sync::Weak<DatabaseInstance>,
    open_marker: std::sync::Weak<()>,
}

impl OpenDatabase {
    pub(crate) fn upgrade(&self) -> Option<Database> {
        let instance = self.instance.upgrade()?;
        // A connection can outlive the handles of the user.
        let open = self
            .open
            .upgrade()
            .unwrap_or_else(|| Arc::new(OpenHandle(Arc::downgrade(&instance))));
        Some(Database {
            open: Some(open),
            instance,
        })
    }

    /// Whether the database is gone with all it held, its files included.
    pub(crate) fn has_closed(&self) -> bool {
        self.open_marker.strong_count() == 0
    }
}

impl Drop for OpenHandle {
    fn drop(&mut self) {
        if let Some(instance) = self.0.upgrade() {
            instance.quack_servers.close();
        }
    }
}

/// DuckDB's default casts plus those of the statically loaded json extension.
fn json_casts() -> CastFunctionSet {
    let mut casts = CastFunctionSet::new();
    roastedduck_json::register_json_casts(&mut casts);
    casts
}

impl Database {
    /// Opens (or creates) the database at `path`; `""` or `":memory:"` is in-memory.
    pub fn open(path: impl AsRef<[u8]>, config: &Config) -> Result<Self> {
        Self::open_configured(path.as_ref(), config, &[], &[])
    }

    pub(crate) fn open_handle(&self) -> OpenDatabase {
        OpenDatabase {
            open: self.open.as_ref().map(Arc::downgrade).unwrap_or_default(),
            instance: Arc::downgrade(&self.instance),
            open_marker: Arc::downgrade(&self.instance.open_marker),
        }
    }

    /// Reopens using the configuration and registered extension options retained
    /// from a database, independently from any connection's session overrides.
    pub fn open_from_snapshot(
        path: impl AsRef<[u8]>,
        snapshot: &crate::ConfigurationSnapshot,
    ) -> Result<Self> {
        let snapshot = snapshot.prepare()?;
        Self::open_configured(
            path.as_ref(),
            &snapshot.config,
            &snapshot.extensions,
            &snapshot.database_options,
        )
    }

    fn open_configured(
        path: &[u8],
        config: &Config,
        extensions: &[(roastedduck_function::ExtensionOption, Value)],
        database_options: &[(String, Value)],
    ) -> Result<Self> {
        config.check_recognized()?;
        let mut config = config.clone();
        config.options.extend_from_slice(database_options);
        let path = if path == b":memory:" {
            roastedduck_common::ByteString::new()
        } else {
            roastedduck_common::ByteString::from(path)
        };
        add_startup_access_paths(&mut config, &path)?;
        let config = &config;
        let system_catalog = Catalog::new("system")?;
        let functions = crate::function_registration::StartupFunctions::new()?;
        for set in roastedduck_functions::builtin_table_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in crate::checkpoint::checkpoint_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in crate::query_profiler::profiling_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in crate::system_functions::catalog_table_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in crate::system_functions::pragma_table_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in crate::log_functions::log_table_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in crate::read_file::read_file_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in crate::external_resources::table_functions() {
            system_catalog.register_table_functions(set)?;
        }
        system_catalog.register_table_functions(crate::extension_repositories::table_function())?;
        for set in crate::system_functions::builtin_pragma_functions() {
            system_catalog.register_pragma_functions(set)?;
        }
        for set in roastedduck_arrow::arrow_table_functions() {
            system_catalog.register_table_functions(set)?;
        }
        system_catalog.register_copy_function(roastedduck_csv::copy_csv::csv_copy_function())?;
        system_catalog.register_copy_function(roastedduck_csv::copy_blob::blob_copy_function())?;
        for set in roastedduck_csv::multi_file::glob_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in roastedduck_csv::sniff_csv::sniff_csv_functions() {
            system_catalog.register_table_functions(set)?;
        }
        for set in roastedduck_csv::read_csv::read_csv_functions() {
            system_catalog.register_table_functions(set)?;
        }
        system_catalog.register_table_functions(crate::read_duckdb::read_duckdb_functions())?;
        crate::function_registration::register_builtin_collations(&system_catalog)?;
        crate::function_registration::register_extension_overloads(&system_catalog)?;
        for function in roastedduck_catalog::WINDOW_FUNCTIONS {
            system_catalog.register_window_function(function)?;
        }
        let core_functions = functions.register_builtin(&system_catalog)?;
        crate::system_functions::register_default_views(&system_catalog)?;
        crate::system_functions::register_default_macros(&system_catalog)?;
        let buffer_manager =
            roastedduck_buffer::BufferManager::new(roastedduck_buffer::BufferManagerConfig {
                temp_directory: Some(roastedduck_common::native_file_path(&default_temp_directory(
                    &path,
                ))?),
                ..roastedduck_buffer::BufferManagerConfig::default()
            })?;
        let env = Arc::new(roastedduck_execution::ClientEnv::new(buffer_manager));
        let threads = env.threads();
        let log_manager = Arc::new(crate::logging::LogManager::default());
        // `enable_external_file_cache` among the options turns it off below.
        let external_file_cache =
            Arc::new(roastedduck_function::external_file_cache::ExternalFileCache::new(
                env.buffer_manager.clone(),
                true,
            ));
        let oid_allocator = system_catalog.oid_allocator();
        let transactions = Arc::new(TransactionManager::default());
        let instance = DatabaseInstance {
            path: path.clone(),
            config: config.clone(),
            transactions: Arc::clone(&transactions),
            system_catalog: Arc::new(system_catalog),
            databases: DatabaseManager::new(Arc::clone(&log_manager), oid_allocator),
            quack_servers: crate::quack::Servers::default(),
            reader_databases: Mutex::default(),
            default_database: std::sync::RwLock::default(),
            casts: std::sync::RwLock::new(Arc::new(json_casts())),
            client_casts: std::sync::atomic::AtomicBool::new(false),
            extension_options: std::sync::RwLock::default(),
            extension_globals: Mutex::default(),
            unrecognized_options: Mutex::default(),
            env,
            shutdown_checkpoint_disabled: std::sync::atomic::AtomicBool::new(false),
            checkpoint_wal_size: std::sync::atomic::AtomicU64::new(DEFAULT_CHECKPOINT_WAL_SIZE),
            compression: std::sync::Mutex::default(),
            checkpoint_config: std::sync::Mutex::default(),
            optimistic_write: std::sync::Mutex::new(roastedduck_storage::OptimisticWriteConfig {
                threads: threads as u64,
                ..roastedduck_storage::OptimisticWriteConfig::default()
            }),
            variant_shredding: std::sync::Mutex::default(),
            validity: transactions.validity(),
            wal_autocheckpoint_entries: std::sync::atomic::AtomicU64::new(0),
            secrets: Arc::default(),
            connections: Arc::default(),
            object_cache: Arc::default(),
            external_file_cache,
            log_manager,
            global_settings: Mutex::default(),
            loaded_extensions: Arc::default(),
            optimizer_rules: Arc::default(),
            index_types: Arc::default(),
            external_extensions: Arc::default(),
            replacement_scans: std::sync::RwLock::default(),
            external_resource_types: crate::external_resources::ExternalResourceTypeRegistry::default(),
            external_resources: crate::external_resources::ExternalResourcesManager::default(),
            open_marker: Arc::default(),
        };
        for (option, value) in extensions {
            instance.add_extension_option(option.clone())?;
            instance.set_extension_global(option, Some(value.clone()));
        }
        instance.object_cache.put(
            crate::external_extensions::EXTERNAL_EXTENSIONS_KEY.to_owned(),
            Arc::clone(&instance.external_extensions),
        );
        instance.object_cache.put(
            LOADED_EXTENSIONS_KEY.to_owned(),
            Arc::clone(&instance.loaded_extensions),
        );
        let disabled = Arc::new(roastedduck_function::file_system::DisabledFileSystems::default());
        instance.object_cache.put(
            roastedduck_function::file_system::DISABLED_FILE_SYSTEMS_KEY.to_owned(),
            Arc::clone(&disabled),
        );
        instance
            .env
            .buffer_manager
            .set_temporary_file_access(Box::new(move || disabled.verify_enabled("LocalFileSystem")));
        for (name, value) in &config.options {
            if is_secret_setting(name) {
                instance.secrets.set_option(name, Some(value))?;
            }
            if is_threads_setting(name) {
                instance.set_threads(Some(value))?;
            }
            instance.set_buffer_setting(name, Some(value))?;
            if is_checkpoint_threshold(name) {
                instance.set_checkpoint_threshold(value)?;
            }
            if is_force_compression(name) {
                instance.set_force_compression(Some(value))?;
            }
            instance.set_checkpoint_setting(name, Some(value))?;
            instance.set_optimistic_write_setting(name, Some(value))?;
            instance.set_variant_shredding_setting(name, Some(value))?;
            instance.set_disabled_compression_methods(name, Some(value))?;
            instance.set_wal_autocheckpoint_entries(name, Some(value))?;
        }
        for (name, value) in &config.options {
            if is_extension_setting(name) {
                instance.add_unrecognized_option(name, value.clone());
            }
        }
        let instance = Arc::new(instance);
        let database = Self {
            open: Some(Arc::new(OpenHandle(Arc::downgrade(&instance)))),
            instance,
        };
        database
            .instance
            .log_manager
            .set_database(Arc::downgrade(&database.instance));
        database.instance.object_cache.put(
            roastedduck_function::file_system::EXTENSION_LOADER_KEY,
            Arc::new(roastedduck_function::file_system::ExtensionLoader(Arc::new(
                InstanceState {
                    secrets: Arc::clone(&database.instance.secrets),
                    instance: Arc::downgrade(&database.instance),
                    transaction: None,
                },
            ))),
        );
        database
            .instance
            .optimizer_rules
            .attach(&database.instance.object_cache)?;
        database
            .instance
            .index_types
            .attach(&database.instance.object_cache)?;
        database.load_extension_settings()?;
        {
            let mut connection = database.connect()?;
            connection.transactions.begin(false)?;
            let _scope = connection.query_scope();
            let options = crate::storage::startup_options(config, &path);
            // A data file opens as an in-memory database with views on it, as with `ATTACH`
            // (`DatabaseManager::GetDatabaseType` resolving to `__open_file__`).
            let main = if crate::attached::is_open_file(&path)? {
                database.attach_open_file(
                    "",
                    &path,
                    &options,
                    roastedduck_ast::OnCreateConflict::ErrorOnConflict,
                )?
            } else {
                database.attach(
                    "",
                    &path,
                    &options,
                    roastedduck_ast::OnCreateConflict::ErrorOnConflict,
                )?
            };
            if let Some(main) = main {
                main.is_initial.store(true, std::sync::atomic::Ordering::Release);
                *database
                    .instance
                    .default_database
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((&*main.name()).into());
            }
            connection.transactions.commit(None)?;
        }
        let mut core_functions = Some(core_functions);
        if config.load_extensions {
            for extension in StaticExtension::ALL {
                // The frozen generated loader registers core_functions after
                // autocomplete and before parquet, including ICU's overloads first.
                if extension == StaticExtension::Parquet
                    && let Some(functions) = core_functions.take()
                {
                    functions.register(&database.instance.system_catalog)?;
                }
                database.instance.load_static_extension(extension)?;
            }
        }
        // Retain the SDK's existing always-available core function contract when
        // ordinary extension loading is disabled.
        if let Some(functions) = core_functions {
            functions.register(&database.instance.system_catalog)?;
        }
        Ok(database)
    }

    /// Validate configured extension options through the real connection callbacks
    /// before creating main storage (`DatabaseInstance::LoadExtensionSettings`).
    fn load_extension_settings(&self) -> Result<()> {
        use roastedduck_function::cast::ValueCast;

        let options: Vec<_> = self
            .instance
            .config
            .options
            .iter()
            .filter(|(name, _)| is_extension_setting(name) && self.instance.extension_option(name).is_none())
            .collect();
        if options.is_empty() {
            return Ok(());
        }
        let mut order = roastedduck_common::libcxx::UnorderedOrder::default();
        for (index, (name, _)) in options.iter().enumerate() {
            order.insert(roastedduck_common::libcxx::ci_hash(name), index, |a, b| {
                options[*a].0.eq_ignore_ascii_case(&options[*b].0)
            });
        }
        // Configure copy-assigns DBConfigOptions into the empty instance config.
        let configured = order.copy_assigned_to_empty();
        let autoload = self
            .instance
            .config
            .options
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("autoload_known_extensions"))
            .map_or(Ok(true), |(_, value)| {
                Ok::<_, Error>(
                    value
                        .default_cast_as(&LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(false),
                )
            })?;
        if !autoload {
            let names: Vec<_> = configured
                .order()
                .into_iter()
                .map(|index| options[configured.keys()[index]].0.as_str())
                .collect();
            return Err(Error::invalid_input(format!(
                "The following options were not recognized: {}",
                names.join(", ")
            )));
        }
        // LoadExtensionSettings copy-constructs the map it traverses, protecting
        // iteration from extensions removing recognized options during loading.
        let snapshot = configured.copy_constructed(|a, b| options[*a].0.eq_ignore_ascii_case(&options[*b].0));
        let mut connection = self.connect()?;
        connection.transactions.begin(false)?;
        for index in snapshot.order() {
            let (name, value) = options[snapshot.keys()[index]];
            let extension = roastedduck_function::extension_entries::find_extension(
                name,
                roastedduck_function::extension_entries::EXTENSION_SETTINGS,
            )
            .ok_or_else(|| Error::internal(format!("Missing extension setting provider: {name}")))?;
            let extension = StaticExtension::from_name(extension).ok_or_else(|| {
                Error::invalid_input(format!(
                    "To set the \"{name}\" setting, the {extension} extension needs to be loaded. But it could not be autoloaded."
                ))
            })?;
            self.instance.load_static_extension(extension)?;
            connection.set_extension_variable(name, value, SetScope::Global)?;
        }
        connection.transactions.commit(None)?;
        Ok(())
    }

    /// Attaches the database at `path` as `name` and replays its WAL
    /// (`DatabaseManager::AttachDatabase`).
    pub(crate) fn attach(
        &self,
        name: impl AsRef<[u8]>,
        path: impl AsRef<[u8]>,
        options: &AttachOptions,
        on_conflict: roastedduck_ast::OnCreateConflict,
    ) -> Result<Option<Arc<AttachedDatabase>>> {
        let path = path.as_ref();
        let name = name.as_ref();
        // Remote files use filesystem URI canonicalization and automatic read-only
        // access, as DatabaseManager::AttachDatabase does before tracking paths.
        let mut options = options.clone();
        let remote = roastedduck_function::file_system::is_remote_file(path);
        if remote && options.access == crate::AccessMode::Automatic {
            options.access = crate::AccessMode::ReadOnly;
        }
        let canonical_path;
        let path = if path.is_empty() || path == b":memory:" {
            path
        } else {
            canonical_path = if remote {
                roastedduck_function::file_system::canonicalize_path_bytes(path)
            } else {
                roastedduck_function::file_system::canonicalize_local_path_bytes(path)
            };
            canonical_path.as_bytes()
        };
        if !path.is_empty() && path != b":memory:" {
            roastedduck_function::file_system::verify_can_access_file(path)?;
            if !options.read_only() {
                roastedduck_function::file_system::verify_can_write(path)?;
            }
        }
        // Existing files retain their storage version and block allocation size.
        if !path.is_empty()
            && path != b":memory:"
            && !roastedduck_storage::file_system::DatabaseFileSystem::for_path(path).exists(path)?
        {
            if options.default_storage_version.is_none() {
                options.default_storage_version = self.global_setting("storage_compatibility_version");
            }
            if options.block_size.is_none() {
                options.block_size = self.global_setting("default_block_size");
            }
        }
        let options = &options;
        let Some(attached) = self.instance.databases.attach(
            name,
            path,
            options,
            on_conflict,
            self,
        )?
        else {
            return Ok(None);
        };
        // `AttachedDatabase::Initialize`: other connections find the database once it is
        // loaded, or never if loading fails.
        match self.initialize_attached(&attached, options) {
            Ok(()) => {
                self.instance.databases.finish_attach(&attached);
                Ok(Some(attached))
            }
            Err(error) => {
                self.instance.databases.remove_loading(&attached);
                Err(error)
            }
        }
    }

    /// Configures a newly attached database's storage and replays its WAL.
    fn initialize_attached(&self, attached: &Arc<AttachedDatabase>, options: &AttachOptions) -> Result<()> {
        attached
            .storage
            .set_compression_config(self.instance.compression_config());
        attached.storage.set_scheduler(Arc::clone(&self.instance.env) as _);
        attached
            .storage
            .set_checkpoint_config(self.instance.checkpoint_config());
        // The `VACUUM_REBUILD_INDEXES` option, else the setting the database started with.
        let vacuum_rebuild_indexes = match options.vacuum_rebuild_indexes {
            Some(threshold) => threshold,
            None => self.startup_vacuum_rebuild_indexes()?,
        };
        attached
            .storage
            .set_vacuum_rebuild_index_threshold(vacuum_rebuild_indexes, &attached.catalog.locks().vacuum);
        attached
            .storage
            .set_optimistic_write_config(self.instance.optimistic_write_config());
        attached
            .storage
            .set_variant_shredding_config(self.instance.variant_shredding_config());
        crate::wal::replay(self, attached)?;
        // `RecoveryMode::NO_WAL_WRITES`: the WAL is replayed, but not written to again.
        if options.no_wal_writes
            && let Some(wal) = attached.storage.file().and_then(|storage| storage.wal())
        {
            wal.lock().set_no_writes();
        }
        Ok(())
    }

    /// Attaches the Parquet, CSV or JSON file at `path` as an in-memory database whose
    /// `main` schema has the views `file` and `<name>` reading it
    /// (`OpenFileStorageAttach` with `OpenFileDefaultGenerator`).
    pub(crate) fn attach_open_file(
        &self,
        name: impl AsRef<[u8]>,
        path: impl AsRef<[u8]>,
        options: &AttachOptions,
        on_conflict: roastedduck_ast::OnCreateConflict,
    ) -> Result<Option<Arc<AttachedDatabase>>> {
        let path = path.as_ref();
        let name = name.as_ref();
        // Its path is canonical, as the database type is only known after
        // `RequiresTrackingAttaches` canonicalized it.
        let remote = roastedduck_function::file_system::is_remote_file(path);
        let path = &if remote {
            roastedduck_function::file_system::canonicalize_path_bytes(path)
        } else {
            roastedduck_function::file_system::canonicalize_local_path_bytes(path)
        };
        roastedduck_function::file_system::verify_can_access_file(path)?;
        let mut options = options.clone();
        if remote && options.access == crate::AccessMode::Automatic {
            options.access = crate::AccessMode::ReadOnly;
        }
        let options = &options;
        let name = if name.is_empty() {
            crate::storage::database_name(path)
        } else {
            roastedduck_common::ByteString::from(name)
        };
        let Some(attached) = self.instance.databases.attach(
            &name,
            b"",
            options,
            on_conflict,
            self,
        )?
        else {
            return Ok(None);
        };
        let sql = roastedduck_common::byte_format!(
            "SELECT * FROM {}",
            roastedduck_ast::keyword::sql_string_bytes(path)
        );
        let mut view_names = vec![roastedduck_common::ByteString::from("file")];
        if !name.eq_ignore_ascii_case("file") {
            view_names.push(name);
        }
        for view_name in view_names {
            let Some(roastedduck_ast::SqlStatementKind::Select(query)) =
                roastedduck_parser::parse_bytes(&sql)?
                    .pop()
                    .map(|statement| statement.kind)
            else {
                return Err(Error::internal("open file view is not a SELECT"));
            };
            let view = roastedduck_catalog::ViewEntry {
                query,
                aliases: Vec::new(),
                columns: roastedduck_catalog::ViewColumns::default(),
                column_comments: roastedduck_common::OrderedMap::default(),
                sql: roastedduck_common::ByteString::new(),
                depth: roastedduck_ast::StatementDepth::default(),
                security_type: roastedduck_ast::ViewSecurityType::RegularView,
            }
            .measured();
            attached.catalog.create_entry_committed(
                &roastedduck_ast::SchemaKey::main(),
                attached
                    .catalog
                    .new_entry(view_name, roastedduck_catalog::EntryKind::View(view)),
            )?;
        }
        Ok(Some(attached))
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::open("", &Config::default())
    }

    /// The database file path, or `""` for in-memory databases.
    pub fn path(&self) -> &[u8] {
        &self.instance.path
    }

    /// The value a global `SET` gave option `name` (canonical name), if any (the
    /// instance's `DBConfig` options).
    /// `VacuumRebuildIndexesSetting`, which can only be set when the database starts.
    fn startup_vacuum_rebuild_indexes(&self) -> Result<u64> {
        use roastedduck_function::cast::ValueCast;
        let Some((_, value)) = self
            .instance
            .config
            .options
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("vacuum_rebuild_indexes"))
        else {
            return Ok(0);
        };
        Ok(value
            .default_cast_as(&LogicalType::UBIGINT)?
            .as_u64()
            .unwrap_or(0))
    }

    pub fn global_setting(&self, name: &str) -> Option<Value> {
        self.instance
            .global_settings
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values
            .iter()
            .find(|(option, _)| option.eq_ignore_ascii_case(name))
            .and_then(|(_, value)| value.clone())
    }

    pub fn config(&self) -> &Config {
        &self.instance.config
    }

    /// The live global configuration, including registered option definitions.
    pub fn configuration_snapshot(&self) -> crate::ConfigurationSnapshot {
        let mut config = self.instance.config.clone();
        let mut database_options = Vec::new();
        config.options.retain(|(name, value)| {
            let Some(option) = crate::settings::canonical_option(name) else {
                return true;
            };
            if crate::config::retained_database_option(option) {
                database_options.push((option.to_owned(), value.clone()));
            }
            !crate::config::requires_database(option)
        });
        for (name, value) in &self
            .instance
            .global_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values
        {
            if crate::config::requires_database(name) {
                database_options.retain(|(existing, _)| existing != name);
                if crate::config::retained_database_option(name)
                    && let Some(value) = value
                {
                    database_options.push(((*name).to_owned(), value.clone()));
                }
                continue;
            }
            config
                .options
                .retain(|(existing, _)| crate::settings::canonical_option(existing) != Some(*name));
            if let Some(value) = value {
                config.options.push(((*name).to_owned(), value.clone()));
            }
        }
        let extensions = self.instance.extension_option_values();
        config.options.retain(|(name, _)| {
            !extensions
                .iter()
                .any(|(option, _)| option.name.eq_ignore_ascii_case(name))
        });
        config.unrecognized_options.retain(|(name, _)| {
            !extensions
                .iter()
                .any(|(option, _)| option.name.eq_ignore_ascii_case(name))
        });
        crate::ConfigurationSnapshot {
            config,
            extensions,
            database_options,
        }
    }

    pub fn connect(&self) -> Result<Connection> {
        let mut settings = Settings::default();
        for (name, value) in &self.instance.config.options {
            if is_extension_setting(name) {
                continue;
            }
            settings.set(name, value)?;
        }
        let function_client = Arc::new(roastedduck_function::FunctionClient::default());
        let transactions = TransactionContext::new(
            Arc::clone(&self.instance.transactions),
            Arc::clone(&function_client),
        );
        function_client.set_database(self.instance.default_database_name());
        let profiler = crate::query_profiler::QueryProfiler::default();
        self.instance
            .connections
            .add(function_client.connection_id(), Arc::clone(profiler.metrics()));
        function_client.set_connections(Arc::clone(&self.instance.connections));
        function_client.set_object_cache(Arc::clone(&self.instance.object_cache));
        function_client.set_external_file_cache(Arc::clone(&self.instance.external_file_cache));
        function_client
            .set_scheduler(Arc::clone(&self.instance.env) as Arc<dyn roastedduck_function::FunctionScheduler>);
        // `ClientContext::ClientContext`: a connection-scoped logger.
        let logger = Arc::new(crate::logging::ConnectionLogger::new(
            Arc::clone(&self.instance.log_manager),
            crate::logging::LoggingContext::new(crate::logging::ContextScope::Connection),
        ));
        function_client
            .set_logger(Arc::clone(&logger) as Arc<dyn roastedduck_function::logging::ClientLogger>);
        if crate::platform::is_rosetta_translated() {
            use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
            if logger.should_log(LogScope::Connection, "", LogLevel::Warning) {
                logger.write_log(
                    LogScope::Connection,
                    "",
                    LogLevel::Warning,
                    "OSX binary translation ('Rosetta') detected. Running DuckDB through Rosetta will \
                     cause a significant performance degradation. DuckDB is available natively on Apple \
                     silicon, please download an appropriate binary here: https://duckdb.org/install/",
                )?;
            }
        }
        // `ClientData::temporary_objects`: the connection's in-memory `temp` database.
        let temp_catalog = Arc::new(Catalog::with_oid_allocator(
            roastedduck_catalog::TEMP_CATALOG,
            self.instance.system_catalog.oid_allocator(),
        )?);
        let temp_storage = roastedduck_storage::storage_manager::InMemoryStorageManager::temporary(
            self.instance.env.buffer_manager.clone(),
        );
        temp_catalog.set_io(Arc::clone(temp_storage.io()))?;
        let mut connection = Connection {
            query_deadline: None,
            planner_hook: None,
            base_deadline: None,
            shares_interrupt: false,
            progress_bar_displays: crate::progress_bar::ProgressBarDisplays::default(),
            synced_globals: GlobalSettings::default(),
            local_overrides: std::collections::HashSet::new(),
            temp_catalog,
            temp_storage,
            logger,
            database: self.clone(),
            transactions,
            settings: crate::settings::SharedSettings::new(settings),
            snapshot_cache: Mutex::default(),
            search_path: Vec::new(),
            search_path_set: Vec::new(),
            transaction_attaches: Vec::new(),
            used_databases: Arc::default(),
            prepared_statements: CaseInsensitiveMap::default(),
            casts: Arc::new(ConnectionCasts::new(self.clone(), Arc::clone(&function_client))),
            function_client,
            user_variables: CaseInsensitiveMap::default(),
            profiler,
            log_query_writer: None,
            extension_session: CaseInsensitiveMap::default(),
            explicit_commit: None,
            verification_running: false,
            expansion_wrote: false,
            remote: None,
            outside_local_transaction: false,
            active_query: None,
            result_collector: None,
            result_format: None,
            next_query_id: 0,
            statement_stack: 0,
            client: Arc::default(),
        };
        connection
            .function_client
            .set_interrupt_flag(connection.client.interrupt_flag());
        connection.sync_global_settings();
        Ok(connection)
    }

    /// An internal connection (DuckDB 2.0.1's `Connection::CreateInternal`): with a `caller`,
    /// one level deeper than it, interrupted with it and bound by its query's deadline
    /// (`CreateInternal(ClientContext &caller)`).
    pub(crate) fn connect_internal(
        &self,
        caller: Option<&roastedduck_function::FunctionClient>,
    ) -> Result<Connection> {
        let mut connection = self.connect()?;
        if let Some(caller) = caller {
            connection
                .function_client
                .set_internal_depth(caller.internal_depth() + 1);
            connection.base_deadline = caller.query_deadline();
            if let Some(flag) = caller.interrupt_flag() {
                connection.client = Arc::new(ClientHandle::sharing(flag));
                connection
                    .function_client
                    .set_interrupt_flag(connection.client.interrupt_flag());
                connection.shares_interrupt = true;
            }
        }
        Ok(connection)
    }

    /// Adds a configuration option (`DBConfig::AddExtensionOption`, as
    /// `duckdb_register_config_option` does): returns `false`, adding nothing, if an option
    /// of that name exists (`HasExtensionOption`).
    pub fn add_extension_option(&self, option: roastedduck_function::ExtensionOption) -> Result<bool> {
        if self.instance.extension_option(&option.name).is_some() {
            return Ok(false);
        }
        self.instance.add_extension_option(option)?;
        Ok(true)
    }

    /// Resolve the effective database-wide flag even while the initial
    /// database is being opened, when there is no connection yet.
    fn global_flag(&self, name: &str, default: bool) -> Result<bool> {
        let globals = self
            .instance
            .global_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let value = match globals.values.iter().find(|(option, _)| *option == name) {
            Some((_, value)) => value.as_ref(), // RESET overrides the startup option.
            None => self
                .instance
                .config
                .options
                .iter()
                .rev()
                .find(|(key, _)| crate::settings::canonical_option(key) == Some(name))
                .map(|(_, value)| value),
        };
        match value {
            Some(value) => Ok(value
                .default_cast_as(&LogicalType::BOOLEAN)?
                .as_bool()
                .unwrap_or(default)),
            None => Ok(default),
        }
    }

    /// HTTPFS is bundled, so this can load an available provider without
    /// installing anything, including for a read-only database.
    pub(crate) fn try_load_httpfs(&self) -> Result<bool> {
        Ok(self.httpfs_loaded()
            || (self.global_flag("autoload_known_extensions", true)?
                && self.register_http_file_system().is_ok()))
    }

    /// Mirror DuckDB's provider availability rules. Both compatibility
    /// modes keep the existing Rust encryption implementation.
    pub(crate) fn check_encrypted_attach(&self, read_only: bool) -> Result<()> {
        if self.global_flag("debug_force_mbedtls_unsafe", false)? || self.try_load_httpfs()? || read_only {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::InvalidConfiguration,
            " DuckDB currently has a read-only crypto module loaded. Please ensure httpfs is loaded using `LOAD httpfs`, \
             or for DuckDB database files consider READONLY mode.",
        ))
    }

    fn check_provider_switch(&self, name: &str, value: Option<&Value>) -> Result<()> {
        if name == "debug_force_mbedtls_unsafe"
            && !value.and_then(Value::as_bool).unwrap_or(false)
            && self.instance.databases.all().iter().any(|db| {
                !db.read_only
                    && db
                        .storage
                        .file()
                        .is_some_and(|file| file.block_manager().encryption().is_some())
            })
            && !self.try_load_httpfs()?
        {
            return Err(Error::new(
                ErrorKind::InvalidConfiguration,
                "Failed to autoload HTTPFS. Cannot disable MbedTLS, HTTPFS extension is required to write encrypted databases.",
            ));
        }
        Ok(())
    }

    pub(crate) fn httpfs_loaded(&self) -> bool {
        static_extension_loaded(&self.instance.object_cache, "httpfs")
            || self.external_extensions().contains(b"httpfs")
    }

    /// Register roastedDuck's compatible HTTPFS transports and secret providers: loads the
    /// bundled httpfs extension, as `LOAD httpfs` does, so that loading it again (autoloading
    /// a secret type or a URL scheme of it, for example) does nothing.
    pub fn register_http_file_system(&self) -> Result<()> {
        self.instance.load_static_extension(StaticExtension::Httpfs)
    }

    /// Runs queued tasks of the database's queries on the calling thread (DuckDB's
    /// `TaskScheduler::ExecuteTasks`): at most `max_tasks`, until none is queued or
    /// `marker` (if given) is cleared; returns how many ran.
    pub fn execute_tasks(&self, marker: Option<&std::sync::atomic::AtomicBool>, max_tasks: usize) -> usize {
        self.instance.env.scheduler.execute_tasks(marker, max_tasks)
    }

    /// Runs queued tasks of the database's queries on the calling thread until `marker`
    /// is cleared, waiting for tasks meanwhile (`TaskScheduler::ExecuteForever`).
    pub fn execute_tasks_forever(&self, marker: &std::sync::atomic::AtomicBool) {
        self.instance.env.scheduler.execute_forever(marker);
    }

    /// Wakes the threads in [`Database::execute_tasks_forever`] to see their cleared marker
    /// (`TaskScheduler::Signal`).
    pub fn signal_task_threads(&self) {
        self.instance.env.scheduler.signal();
    }

    /// Registers a log storage that `logging_storage` can then select by `name`
    /// (`LogManager::RegisterLogStorage`); returns `false`, registering nothing, if a
    /// storage of that name was registered before.
    pub fn register_log_storage(&self, name: &str, storage: Arc<dyn crate::logging::LogStorage>) -> bool {
        self.instance.log_manager.register_storage(name, storage)
    }

    /// Selects the log storage `name`, built in or registered (`LogManager::SetLogStorage`).
    pub fn set_log_storage(&self, name: &str) -> Result<()> {
        self.instance.log_manager.set_storage(name)
    }

    /// Turns logging on or off (`LogManager::SetEnableLogging`).
    pub fn set_enable_logging(&self, enabled: bool) {
        self.instance.log_manager.set_enabled(enabled);
    }

    /// Logs entries of `level` and above (`LogManager::SetLogLevel`).
    pub fn set_log_level(&self, level: roastedduck_function::logging::LogLevel) {
        self.instance.log_manager.set_level(level);
    }

    /// The version of the library (`DuckDB::LibraryVersion`).
    pub fn library_version() -> &'static str {
        roastedduck_common::LIBRARY_VERSION
    }

    /// The commit the library was built from (`DuckDB::SourceID`).
    pub fn source_id() -> &'static str {
        roastedduck_common::SOURCE_ID
    }

    /// The codename of the library's release (`DuckDB::ReleaseCodename`).
    pub fn release_codename() -> &'static str {
        roastedduck_common::release_codename()
    }

    /// Records an extension the client linked and loaded itself, such as the shell's
    /// (`DatabaseInstance::SetExtensionLoaded` after `DuckDB::LoadStaticExtension`):
    /// `duckdb_extensions()` lists it as loaded and statically linked.
    pub fn set_extension_loaded(&self, name: &str, description: &str) {
        let extensions = self.client_extensions();
        let mut extensions = extensions.lock().unwrap_or_else(PoisonError::into_inner);
        if !extensions.iter().any(|(existing, _)| existing == name) {
            extensions.push((name.to_owned(), description.to_owned()));
        }
    }

    /// Runs `register`, which registers the functions of the extension `name` the client
    /// linked: the catalog lists them as that extension's.
    pub fn register_extension<T>(&self, name: &str, register: impl FnOnce() -> Result<T>) -> Result<T> {
        self.instance.system_catalog.register_extension(name, register)
    }

    /// The extensions the client loaded, as [`Database::set_extension_loaded`] records them.
    fn client_extensions(&self) -> Arc<ClientExtensions> {
        self.instance
            .object_cache
            .get::<ClientExtensions>(CLIENT_EXTENSIONS_KEY)
            .unwrap_or_else(|| {
                let extensions = Arc::new(ClientExtensions::default());
                self.instance
                    .object_cache
                    .put(CLIENT_EXTENSIONS_KEY.to_owned(), Arc::clone(&extensions));
                extensions
            })
    }

    /// The memory the database's buffer manager uses and may use
    /// (`BufferManager::GetUsedMemory`, `GetUsedSwap`, `GetMaxSwap` and the memory limit).
    pub fn memory_status(&self) -> MemoryStatus {
        let buffer_manager = &self.instance.env.buffer_manager;
        MemoryStatus {
            memory_limit: buffer_manager.max_memory(),
            memory_usage: buffer_manager.used_memory(),
            swap_usage: buffer_manager.used_swap(),
            swap_max: buffer_manager.max_swap(),
        }
    }

    /// Adds a replacement scan, tried after the built-in ones and those added before
    /// (`DBConfig::replacement_scans.push_back`).
    pub fn add_replacement_scan(&self, scan: roastedduck_planner::ReplacementScan) {
        self.instance
            .replacement_scans
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(scan);
    }

    pub(crate) fn invalidate_external_extension(&self, message: &[u8]) {
        self.instance.validity.invalidate(message);
    }

    /// Metadata and initialization synchronization for external extensions.
    pub fn external_extensions(&self) -> &Arc<crate::external_extensions::ExternalExtensionState> {
        &self.instance.external_extensions
    }

    /// Loads a (statically linked) extension, like `LOAD name`.
    pub fn load_extension(&self, name: &str) -> Result<ExtensionLoad> {
        #[cfg(feature = "debug-fs")]
        if name.eq_ignore_ascii_case("debug_fs") {
            for option in roastedduck_function::debug_fs::options(&self.instance.object_cache) {
                self.add_extension_option(option)?;
            }
            self.set_extension_loaded("debug_fs", "Simulate latency for filesystem operations");
            return Ok(ExtensionLoad::Loaded);
        }
        if let Some(extension) = StaticExtension::from_name(name) {
            self.instance.load_static_extension(extension)?;
            return Ok(ExtensionLoad::Loaded);
        }
        Ok(match name {
            // The core function library is part of the system catalog, loaded at start-up
            // as the reference build's statically linked `core_functions` is.
            "core_functions" => ExtensionLoad::Loaded,
            "icu" | "httpfs" | "inet" | "sqlsmith" | "spatial" | "delta" | "iceberg" | "aws" | "azure"
            | "motherduck" | "postgres_scanner" | "mysql_scanner" | "sqlite_scanner" | "vss" | "ui"
            | "encodings" | "ducklake" | "demo_capi" => ExtensionLoad::NotAvailable,
            _ => ExtensionLoad::Unknown,
        })
    }

    pub(crate) fn instance(&self) -> &DatabaseInstance {
        &self.instance
    }

    /// A weak reference to the instance, which does not keep it open.
    pub(crate) fn downgrade(&self) -> std::sync::Weak<DatabaseInstance> {
        Arc::downgrade(&self.instance)
    }

    pub(crate) fn extension_is_loaded(&self, name: &str) -> bool {
        self.external_extensions().contains(name.as_bytes())
            || (StaticExtension::from_name(name).is_some()
                && static_extension_loaded(&self.instance.object_cache, name))
    }

    /// `ExtensionHelper::AutoLoadExtension` of a bundled extension: loads it, unless it is
    /// not compiled in.
    pub(crate) fn autoload_extension(&self, name: &str) -> Result<()> {
        if let Some(extension) = StaticExtension::from_name(name) {
            self.instance.load_static_extension(extension)?;
        }
        Ok(())
    }

    /// The database of an instance still open.
    pub(crate) fn from_instance(instance: &std::sync::Weak<DatabaseInstance>) -> Option<Self> {
        instance.upgrade().map(|instance| Self {
            open: None,
            instance,
        })
    }
}

/// What a database is attached for.
#[derive(Clone, Copy, Debug)]
enum AttachPurpose {
    /// `ATTACH`
    Statement,
    /// `CONNECT`, which makes up a name for the database.
    Connect,
}

/// The legacy parser can claim the entire input. Otherwise the PEG parser
/// consumes a single top-level statement at a time.
#[derive(Debug)]
enum ParseSource<'a> {
    Peg(roastedduck_parser::peg::StatementCursor<'a>),
    Override(std::vec::IntoIter<SqlStatement>),
}

impl ParseSource<'_> {
    fn next(&mut self, connection: &Connection) -> Result<Option<SqlStatement>> {
        match self {
            Self::Peg(cursor) => {
                let options = connection.settings.parser_options();
                if connection.is_connected() {
                    cursor.next_passthrough_statement(&options)
                } else {
                    cursor.next_statement(&options)
                }
            }
            Self::Override(statements) => Ok(statements.next()),
        }
    }

    fn has_more(&self) -> bool {
        match self {
            Self::Peg(cursor) => cursor.has_more_statements(),
            Self::Override(statements) => statements.len() > 0,
        }
    }
}

/// A batch whose next statement is parsed after the caller executes the previous
/// one. The cursor borrows only SQL text so the connection is free between calls.
#[derive(Debug)]
pub struct StatementIterator<'a> {
    source: ParseSource<'a>,
    /// Whether an error aborts the active transaction, as one of a statement that runs does.
    aborts_transaction: bool,
}

impl StatementIterator<'_> {
    /// The next statement as written; submitting it expands it. Pass the same connection
    /// that created the iterator.
    pub fn next_statement(&mut self, connection: &mut Connection) -> Result<Option<SqlStatement>> {
        self.source.next(connection).inspect_err(|error| {
            if self.aborts_transaction {
                connection.apply_invalidation_policy(error);
            }
        })
    }

    /// [`Self::next_statement`] for a caller that runs it at once: the time it took to parse
    /// is part of its profile (`StatementIterator::GetStatementForExecution`).
    pub fn next_statement_to_run(&mut self, connection: &mut Connection) -> Result<Option<SqlStatement>> {
        let started = (std::time::Instant::now(), profiling::current_timestamp());
        let statement = self.next_statement(connection)?;
        connection.profiler.statement_parsed(started);
        Ok(statement)
    }

    /// Whether another statement follows, without parsing it: a statement may change how the
    /// text after it parses (`StatementIterator::HasMore`).
    pub fn has_more(&self) -> bool {
        self.source.has_more()
    }

    /// The iterator with its own copy of the text.
    pub fn into_owned(self) -> StatementIterator<'static> {
        StatementIterator {
            source: match self.source {
                ParseSource::Peg(cursor) => ParseSource::Peg(cursor.into_owned()),
                ParseSource::Override(statements) => ParseSource::Override(statements),
            },
            aborts_transaction: self.aborts_transaction,
        }
    }
}

/// What a client does whenever its connection has bound a statement (DuckDB's
/// `post_bind_function` of a `PlannerExtension`).
#[derive(Clone)]
pub struct PlannerHook(pub Arc<dyn Fn() + Send + Sync>);

impl std::fmt::Debug for PlannerHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PlannerHook")
    }
}

/// A connection to a database (DuckDB's `Connection` and `ClientContext`). Each
/// connection is used by one thread at a time; open one connection per thread for
/// concurrency.
#[derive(Debug)]
pub struct Connection {
    verification_running: bool,
    /// Whether a step of the running query, a statement that expands into several, may have
    /// written (`ActiveQueryContext::ExpandsIntoSeveral` and `Wrote`).
    expansion_wrote: bool,
    /// The database that runs the statements, after `CONNECT` (`connected_to_database`).
    remote: Option<connect::ConnectedDatabase>,
    /// Whether the running statement runs there, and not in the transaction of this
    /// connection, which its failure then leaves alone.
    outside_local_transaction: bool,
    /// When the running query runs out of time (`max_execution_time`, DuckDB's
    /// `ClientContext::query_deadline`).
    query_deadline: Option<std::time::Instant>,
    /// Runs when a statement is bound, before it is optimized (`PlannerExtension`).
    planner_hook: Option<PlannerHook>,
    /// For an internal connection, the deadline of the query it runs for: its queries end
    /// there too (DuckDB 2.0.1's `QueryDeadlinePassed` through `base_context`).
    base_deadline: Option<std::time::Instant>,
    /// Whether the interrupt flag is the client's this internal connection runs for.
    shares_interrupt: bool,
    /// Where the progress of the connection's queries is printed (`ClientConfig::display_create_func`).
    progress_bar_displays: crate::progress_bar::ProgressBarDisplays,
    database: Database,
    /// The global options as last applied to `settings`.
    synced_globals: GlobalSettings,
    /// Options this connection set for itself (`SET SESSION`, or options of local scope):
    /// global values do not override them.
    local_overrides: std::collections::HashSet<&'static str>,
    /// The connection's temporary objects (DuckDB's `ClientData::temporary_objects`, the
    /// `temp` catalog).
    temp_catalog: Arc<Catalog>,
    temp_storage: roastedduck_storage::storage_manager::InMemoryStorageManager,
    transactions: TransactionContext,
    settings: crate::settings::SharedSettings,
    /// The latest [`Connection::settings_snapshot`], reused while its inputs are unchanged.
    snapshot_cache: Mutex<Option<CachedSnapshot>>,
    /// The `(catalog, schema)` entries set by `USE` / `SET search_path` (DuckDB's
    /// `ClientData::catalog_search_path`).
    search_path: Vec<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>,
    /// The entries as `CatalogSearchPath::GetSetPaths` keeps them for display: the
    /// catalog as given (or taken from the previous default), empty if none.
    search_path_set: Vec<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>,
    prepared_statements: CaseInsensitiveMap<Arc<PreparedStatementData>, roastedduck_common::ByteString>,
    /// Connection state functions use (DuckDB keeps it in the `ClientContext`).
    function_client: Arc<roastedduck_function::FunctionClient>,
    /// Databases attached by the open explicit transaction; rolling it back detaches
    /// them (the `ATTACHED_DATABASE` undo entries).
    transaction_attaches: Vec<Arc<AttachedDatabase>>,
    /// The databases the current transaction uses (`MetaTransaction::UseDatabase`): a
    /// database detached meanwhile is closed when the transaction ends. Binding adds the
    /// databases its names find (`DatabaseManager::GetDatabase(context, name)`).
    used_databases: Arc<crate::attached::UsedDatabases>,
    /// `SET VARIABLE` values (DuckDB's `ClientConfig::user_variables`).
    user_variables: CaseInsensitiveMap<roastedduck_types::Value, roastedduck_common::ByteString>,
    /// The connection's loggers.
    logger: Arc<crate::logging::ConnectionLogger>,
    /// The profiler of the connection's statements (DuckDB's `ClientData::profiler`).
    profiler: crate::query_profiler::QueryProfiler,
    /// The file `log_query_path` names, which every statement is written to (DuckDB's
    /// `ClientData::log_query_writer`).
    log_query_writer: Option<roastedduck_storage::file_system::StorageFile>,
    /// The session values of extension options (DuckDB's `ClientConfig::user_settings`
    /// for extension parameters).
    extension_session: CaseInsensitiveMap<Value>,
    casts: Arc<ConnectionCasts>,
    /// The query a pending or streaming result belongs to (DuckDB's `active_query`).
    active_query: Option<active_query::ActiveQuery>,
    /// Takes the rows of the next statement that returns any
    /// (`ClientConfig::get_result_collector`).
    result_collector: Option<Arc<dyn ResultCollector>>,
    /// See [`Connection::with_result_format`].
    result_format: Option<Arc<dyn roastedduck_execution::operators::result_unit::ResultFormat>>,
    /// The id of the last query made active.
    next_query_id: u64,
    /// The stack the statement being started needs, the most any of its steps measured
    /// ([`Connection::on_stack`]); its executor keeps it for every later step of the plan,
    /// on whichever thread runs it.
    statement_stack: usize,
    /// The interrupt flag and progress other threads may use (DuckDB's
    /// `ClientContext::interrupted` and `query_progress`).
    client: Arc<ClientHandle>,
    /// The database an explicit `COMMIT` of the statement committed changes to, what
    /// they were and the memory of the indexes over appended rows, for the automatic
    /// checkpoint at the end of the statement.
    explicit_commit: Option<CommittedChanges>,
}

/// Connection configuration retained across a database restart. Transaction,
/// prepared-statement and active-query state are deliberately not retained.
#[derive(Clone, Debug)]
pub struct ClientSessionSnapshot {
    settings: Settings,
    local_overrides: std::collections::HashSet<&'static str>,
    search_path: Vec<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>,
    extension_session: CaseInsensitiveMap<Value>,
    query_log_path: Option<String>,
}

/// What a transaction about to commit changed, for the automatic checkpoint after the
/// commit.
#[derive(Debug)]
struct CommittedChanges {
    /// A persistent or attached in-memory target. The same transaction
    /// can also have modified the connection's temporary tables.
    database: Option<roastedduck_common::ByteString>,
    properties: roastedduck_storage::transaction::UndoProperties,
}

impl CommittedChanges {
    fn of(transaction: &Transaction) -> Option<Self> {
        let database = transaction.modified_database();
        if database.is_none() && !transaction.changes_made() {
            return None;
        }
        Some(Self { database, properties: transaction.undo_properties() })
    }

    /// A commit checkpoint already covers the attached database. The
    /// private catalog still needs to account for its own changes.
    fn after_checkpoint(mut self, checkpoint: bool) -> Self {
        if checkpoint {
            self.database = None;
        }
        self
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        // `ClientContext::Destroy`: a query still running is ended first.
        self.cleanup_active_query();
        if self.is_connected() {
            // What `CONNECT` attached for itself, nobody else can detach.
            let _ = self.run_disconnect();
        }
        // Without an open transaction (which rolls back when its context drops), the
        // databases it used are let go of now (`MetaTransaction::Finalize`).
        if !self.transactions.has_current() {
            let _ = self.release_databases();
        }
        self.database
            .instance
            .connections
            .remove(self.function_client.connection_id());
    }
}

impl Connection {
    /// Casts `value` with the casts of this database, including those of loaded extensions
    /// (DuckDB's `Value::CastAs(ClientContext &, ...)`).
    pub fn cast_value(&self, value: &Value, target: &roastedduck_types::LogicalType) -> Result<Value> {
        use roastedduck_function::cast::ValueCast;
        self.function_client
            .set_settings(self.settings_snapshot());
        let mut params = roastedduck_function::cast::CastParameters::new();
        value.cast_with(&self.casts(), target, &mut params)
    }

    /// Casts the first `count` rows of `source` to `target` with the casts of this
    /// database, including those of loaded extensions (DuckDB's
    /// `VectorOperations::Cast(ClientContext &, ...)`).
    pub fn cast_vector(
        &self,
        source: &roastedduck_types::Vector,
        target: &roastedduck_types::LogicalType,
        count: usize,
    ) -> Result<roastedduck_types::Vector> {
        self.function_client
            .set_settings(self.settings_snapshot());
        let mut params = roastedduck_function::cast::CastParameters::new();
        // A nested value is cast level by level (a client renders results of any type): on
        // the stack its type takes, as in a plan.
        let stack = roastedduck_planner::PlanDepth::nested_types_stack([source.logical_type(), target]);
        roastedduck_common::stack::grow_to(stack, || {
            roastedduck_function::cast::cast_vector(&self.casts(), source, target, count, &mut params)
        })
    }

    /// Whether the connection commits every statement, being outside an explicit
    /// transaction (DuckDB's `Connection::IsAutoCommit`).
    pub fn is_auto_commit(&self) -> bool {
        self.transactions.is_auto_commit()
    }

    /// Whether this connection currently has a transaction, including an
    /// automatic one during a query (`Connection::HasActiveTransaction`).
    pub fn has_active_transaction(&self) -> bool {
        self.transactions.has_current()
    }

    /// The error that invalidated the open transaction, if one did: its `COMMIT` rolls back
    /// and reports success (`ValidChecker::InvalidatedMessage` of the active transaction).
    pub fn invalidated_transaction_message(&self) -> Option<roastedduck_common::ByteString> {
        self.transactions.invalidated_message().map(Into::into)
    }

    /// Tracks the progress of this connection's queries without printing it, as a client
    /// that reports the progress itself asks for (`ClientConfig::enable_progress_bar`).
    pub fn track_query_progress(&mut self) -> Result<()> {
        self.settings.set("enable_progress_bar", &Value::boolean(true))?;
        self.settings
            .set("enable_progress_bar_print", &Value::boolean(false))
    }

    /// Shows the progress of this connection's queries, as in an interactive session: on `displays`
    /// or, without them, on standard output.
    pub fn show_query_progress(&mut self, displays: Option<crate::progress_bar::ProgressBarDisplays>) -> Result<()> {
        self.progress_bar_displays = displays.unwrap_or_default();
        self.settings.set("enable_progress_bar", &Value::boolean(true))
    }

    /// Refuses to show progress, which `reason` rules out, also when an option asks for it.
    pub fn disable_query_progress(&mut self, reason: &'static str) {
        self.settings.disable_progress_bar(reason);
    }

    /// The current value of option `name` for this connection, or DuckDB's error for an
    /// unknown option (`ClientContext::TryGetCurrentSetting`).
    pub fn current_setting(&self, name: &str) -> Result<Value> {
        use roastedduck_function::SettingsSource;
        self.settings_snapshot().current_setting(name)
    }

    /// The default database and schema of the connection
    /// (`DatabaseManager::GetDefaultDatabase` and the schema of the default entry of its
    /// catalog search path, `CatalogSearchEntry::GetSchema`: a nested schema's own name).
    pub fn current_database_and_schema(
        &self,
    ) -> (roastedduck_common::ByteString, roastedduck_common::ByteString) {
        let schema = self.search_path.first().map_or_else(
            || roastedduck_catalog::DEFAULT_SCHEMA.into(),
            |(_, schema)| schema.leaf(),
        );
        (self.default_catalog(), schema)
    }

    /// The bytes the latest query read from files
    /// (`QueryProfiler::GetBytesRead`).
    pub fn bytes_read(&self) -> u64 {
        self.profiler.metrics().live().bytes_read
    }

    /// The bytes the latest query wrote to files
    /// (`QueryProfiler::GetBytesWritten`).
    pub fn bytes_written(&self) -> u64 {
        self.profiler.metrics().live().bytes_written
    }

    /// An empty collection of rows whose blocks count against the database's memory limit and spill
    /// (`ColumnDataCollection(ClientContext &, types)`).
    pub fn column_data_collection(&self, types: Vec<LogicalType>) -> Result<roastedduck_row::ColumnDataCollection> {
        roastedduck_row::ColumnDataCollection::new(
            self.database.instance().env.buffer_manager.clone(),
            types,
            roastedduck_buffer::MemoryTag::ColumnData,
        )
    }

    /// The database's casts as this connection binds them (DuckDB's
    /// `CastFunctionSet::Get(context)` with the context in `BindCastInput`): when
    /// extension casts read the connection's settings, they are bound for it.
    pub fn casts(&self) -> Arc<CastFunctionSet> {
        self.casts.get()
    }

    /// [`Self::casts`] for other threads.
    pub fn shared_casts(&self) -> Arc<ConnectionCasts> {
        Arc::clone(&self.casts)
    }

    /// Whether the cast of `ty` to VARCHAR depends on the connection (an extension
    /// registered casts for it): TIMESTAMP WITH TIME ZONE and `TIMESTAMPTZ_NS` with ICU loaded,
    /// and VARIANT, whose values of those types cast with the connection's casts.
    pub fn has_extension_cast(&self, ty: &roastedduck_types::LogicalType) -> bool {
        self.database
            .instance()
            .client_casts
            .load(std::sync::atomic::Ordering::Acquire)
            && (contains_type(ty, roastedduck_types::LogicalTypeId::TimestampTz)
                || contains_type(ty, roastedduck_types::LogicalTypeId::TimestampTzNs)
                || contains_type(ty, roastedduck_types::LogicalTypeId::Variant))
    }

    /// The options set on this connection (and not reset since), by canonical name,
    /// like the values DuckDB's `RestartCommand` carries over to the restarted database.
    pub fn assigned_settings(&self) -> Vec<(String, Value)> {
        let mut assigned: Vec<(String, Value)> = self
            .settings
            .assigned()
            .map(|(name, value)| (name.to_owned(), value.clone()))
            .collect();
        for (option, _) in self.database.instance().extension_option_values() {
            if let Some(value) = self.extension_session.get(&option.name) {
                assigned.push((option.name.clone(), value.clone()));
            }
        }
        assigned
    }

    pub fn configuration_snapshot(&self) -> crate::ConfigurationSnapshot {
        self.database.configuration_snapshot()
    }

    pub fn session_snapshot(&self) -> ClientSessionSnapshot {
        ClientSessionSnapshot {
            settings: (*self.settings).clone(),
            local_overrides: self.local_overrides.clone(),
            search_path: self.search_path_set.clone(),
            extension_session: self.extension_session.clone(),
            query_log_path: self
                .log_query_writer
                .as_ref()
                .and_then(|_| self.current_setting("log_query_path").ok()?.to_varchar().ok()),
        }
    }

    /// Restores only client configuration; registered options and global values
    /// come from the separately restored database configuration.
    pub fn restore_session(&mut self, snapshot: ClientSessionSnapshot) -> Result<()> {
        self.cleanup_active_query();
        let inherited = self.settings.clone();
        self.settings = crate::settings::SharedSettings::new(snapshot.settings);
        self.local_overrides = snapshot.local_overrides;
        self.extension_session = snapshot.extension_session;
        self.settings.extension_collations = self.database.instance.extension_collations();
        let mut names: Vec<_> = self.settings.assigned().map(|(name, _)| name).collect();
        names.extend(inherited.assigned().map(|(name, _)| name));
        names.sort_unstable();
        names.dedup();
        for name in names {
            if !self.local_overrides.contains(name) {
                if let Some((_, value)) = inherited.assigned().find(|(option, _)| *option == name) {
                    self.settings.set(name, value)?;
                } else {
                    self.settings.reset(name)?;
                }
            }
        }
        self.synced_globals = self
            .database
            .instance
            .global_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        self.transactions.begin(false)?;
        let paths = self.apply_search_path(snapshot.search_path, false, "SET search_path");
        if let Err(error) = paths {
            let _ = self.transactions.rollback();
            return Err(error);
        }
        self.transactions.commit(None)?;
        self.function_client.set_settings(self.settings_snapshot());
        let _opener = roastedduck_function::file_system::activate_opener(Arc::clone(&self.function_client));
        self.log_query_writer = snapshot
            .query_log_path
            .map(|path| open_query_log(&path))
            .transpose()?;
        Ok(())
    }

    /// Enable profiling of subsequent queries (`Connection::EnableProfiling`).
    pub fn enable_profiling(&mut self) {
        self.settings.profiler.enable();
    }
    /// Disable profiling without discarding the last profile (`Connection::DisableProfiling`).
    pub fn disable_profiling(&mut self) {
        self.settings.profiler.disable();
    }
    /// Render the native query profile in the requested format without running a query.
    pub fn profiling_information(&self, format: &str) -> Result<roastedduck_common::ByteString> {
        let format = crate::query_profiler::ProfilerPrintFormat::from_name(format)
            .ok_or_else(|| Error::invalid_input(format!("Invalid ProfilerPrintFormat string: {format}")))?;
        self.profiler.information(&self.settings.profiler, format)
    }

    /// The profile of the latest query in DuckDB's typed result format, shared by JSON and
    /// C: `None` if profiling is off or the query was not profiled.
    pub fn profiling_result(&self) -> Option<Arc<crate::ProfileResult>> {
        self.profiler.result(&self.settings.profiler)
    }

    pub fn set_planner_hook(&mut self, hook: PlannerHook) {
        self.planner_hook = Some(hook);
    }

    /// Lets the client show plans in formats of its own: `EXPLAIN (FORMAT WEB)`,
    /// `shell_explain_printer`, and colors in the profiles `enable_profiling` prints.
    pub fn set_plan_presenter(&mut self, presenter: Arc<dyn roastedduck_common::tree_renderer::PlanPresenter>) {
        self.settings.profiler.presenter = Some(presenter);
    }

    /// Has profiles leave out cheap operators (`expand_all` of `profiling_renderer_settings`).
    pub fn fold_plans(&mut self) {
        self.settings
            .profiler
            .renderer_settings
            .insert("expand_all".to_owned(), Value::boolean(false));
    }

    /// The format `enable_profiling` has profiles written in.
    pub fn profiler_print_format(&self) -> roastedduck_ast::ExplainFormat {
        self.settings.profiler.print_format
    }

    /// Whether the latest query was profiled, by `EXPLAIN ANALYZE` or by `enable_profiling`.
    pub fn profiled_latest_query(&self) -> bool {
        self.profiler.profiled_latest()
    }

    /// The latest profile as a tree with every operator in full, if there is one.
    pub fn last_profile_tree(&self) -> Option<roastedduck_common::tree_renderer::RenderedText> {
        let mut config = self.settings.profiler.text_renderer();
        config.expand_all = true;
        Some(self.profiler.last_profile()?.query_tree(&config))
    }

    /// Opens the page of the latest profile through the client's presenter; false if there
    /// is no profile.
    pub fn open_last_profile(&self) -> Result<bool> {
        let Some(profile) = self.profiler.last_profile() else {
            return Ok(false);
        };
        let format = roastedduck_ast::ExplainFormat::Web;
        format.check_presenter(self.settings.profiler.presenter.is_some())?;
        profile.to_string(format, &self.settings.profiler.profile_options())?;
        Ok(true)
    }

    /// The settings results are converted for clients with, such as their Arrow form
    /// (DuckDB's `ClientContext::GetClientProperties`).
    pub fn client_properties(&self) -> roastedduck_arrow::ClientProperties {
        roastedduck_arrow::ClientProperties::of(&*self.settings_snapshot())
    }

    /// The connection's id (DuckDB's `ClientContext::GetConnectionId`).
    pub fn connection_id(&self) -> u64 {
        self.function_client.connection_id()
    }

    pub fn database(&self) -> &Database {
        &self.database
    }

    /// Parses `sql` into its statements (DuckDB's `ClientContext::ExtractStatements` and
    /// `Parser::ParseQuery`): the built-in PEG parser, unless `allow_parser_override_extension`
    /// is set and the `legacy_parser` extension (enabled with `enable_legacy_parser`)
    /// parses the query with the 1.5 grammar first.
    ///
    /// A failure is processed (`ProcessError`: JSON under `errors_as_json`, else the
    /// location in the query) and thrown again, as `ClientContext::ParseStatementsInternal`
    /// does.
    pub fn extract_statements(&self, sql: &str) -> Result<Vec<SqlStatement>> {
        self.extract_statements_internal(sql)
            .map_err(|error| self.process_error(error, sql).rethrown())
    }

    fn extract_statements_internal(&self, sql: &str) -> Result<Vec<SqlStatement>> {
        self.parse_query(sql.as_bytes())
    }

    /// `Parser::ParseQuery` with the connection's parser options and extensions. An error does
    /// not show its place in the text, which a client may not have written.
    pub fn parse_query(&self, sql: &[u8]) -> Result<Vec<SqlStatement>> {
        let mut source = self.parse_source(sql)?;
        let mut statements = Vec::new();
        while let Some(statement) = source.next(self)? {
            statements.push(statement);
        }
        Ok(statements)
    }

    /// `ClientContext::IterateStatements` for callers that execute as they go.
    /// Errors retain raw source ranges so callers can choose JSON or text rendering.
    pub fn iterate_statements<'a>(&mut self, sql: &'a [u8]) -> Result<StatementIterator<'a>> {
        self.verify_no_open_result()?;
        self.parse_statements(sql, true)
    }

    /// [`Connection::iterate_statements`] for a client that parses while a result is open.
    /// Unless `aborts_transaction`, an error leaves the active transaction as it was: the
    /// client only looks at the statements.
    pub fn parse_statements<'a>(
        &mut self,
        sql: &'a [u8],
        aborts_transaction: bool,
    ) -> Result<StatementIterator<'a>> {
        let source = self.parse_source(sql).inspect_err(|error| {
            if aborts_transaction {
                self.apply_invalidation_policy(error);
            }
        })?;
        Ok(StatementIterator {
            source,
            aborts_transaction,
        })
    }

    /// `error`, which a client reports for a statement of `query` that did not run, as the
    /// connection reports its own (`ClientContext::ProcessError`). It aborts an explicit
    /// transaction as they do, if `aborts_transaction`.
    pub fn statement_error(&mut self, error: Error, query: &[u8], aborts_transaction: bool) -> Error {
        if aborts_transaction && !self.is_auto_commit() {
            self.apply_invalidation_policy(&error);
        }
        self.process_error(error, query)
    }

    fn parse_source<'a>(&self, sql: &'a [u8]) -> Result<ParseSource<'a>> {
        use crate::settings::ParserOverride;
        let query = roastedduck_parser::normalize_sql_string(sql)?;
        let mode = self.settings.parser_override();
        if !self.is_connected()
            && mode != ParserOverride::Default
            && self.database.instance().has_parser_extension()
            && self.legacy_parser_enabled()
        {
            // `LegacyParse`: the 1.5 grammar; its grammar errors are final in STRICT mode
            // and hand the query to the built-in parser in FALLBACK mode.
            let options = self.settings.parser_options();
            match roastedduck_parser::legacy::parse_bytes_with_options(query.as_bytes(), &options) {
                Ok(statements) => return Ok(ParseSource::Override(statements.into_iter())),
                Err(error)
                    if error.subtype() == Some(roastedduck_parser::SYNTAX_ERROR)
                        && mode == ParserOverride::Fallback => {}
                Err(error) => return Err(error),
            }
        }
        roastedduck_parser::peg::StatementCursor::new(query).map(ParseSource::Peg)
    }

    /// `LegacyParserEnabled`: the `enable_legacy_parser` option of the `legacy_parser`
    /// extension.
    fn legacy_parser_enabled(&self) -> bool {
        self.current_setting(LEGACY_PARSER_OPTION)
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    /// Native SQL ingress through the standard parser, with processed native errors.
    pub fn extract_statements_bytes(&self, sql: &[u8]) -> Result<Vec<SqlStatement>> {
        self.parse_query(sql)
            .map_err(|error| self.process_error(error, sql).rethrown())
    }

    /// Parse statements for preparation or C API extraction, retaining each
    /// statement as written. A parse error applies the invalidation policy.
    pub fn extract_statements_to_run(&mut self, sql: &[u8]) -> Result<Vec<SqlStatement>> {
        self.verify_no_open_result()?;
        // The policy sees the error without its place in the query (`ErrorResult`).
        self.parse_query(sql).map_err(|error| {
            self.apply_invalidation_policy(&error);
            self.process_error(error, sql).rethrown()
        })
    }

    /// `ClientContext::ApplyInvalidationPolicy`: an error the connection reports before a
    /// statement runs (parsing) invalidates the active transaction as the policy says.
    fn apply_invalidation_policy(&mut self, error: &Error) {
        if self.is_connected() {
            return;
        }
        self.transactions
            .apply_invalidation_policy(invalidates_transaction(error.kind()));
        self.transactions
            .set_invalidated_message(error.raw_message_bytes());
    }

    /// The policy a transaction gets (`TransactionContext::SetInvalidationPolicy`): the
    /// standard policy is the `default_transaction_invalidation_policy` setting.
    fn resolve_invalidation_policy(
        &self,
        policy: roastedduck_ast::TransactionInvalidationPolicy,
    ) -> roastedduck_ast::TransactionInvalidationPolicy {
        if policy != roastedduck_ast::TransactionInvalidationPolicy::StandardPolicy {
            return policy;
        }
        self.settings
            .assigned()
            .find(|(name, _)| *name == "default_transaction_invalidation_policy")
            .and_then(|(_, value)| value.to_varchar().ok())
            .and_then(|text| roastedduck_ast::TransactionInvalidationPolicy::from_name(&text))
            .unwrap_or(roastedduck_ast::TransactionInvalidationPolicy::AllErrorsInvalidateTransaction)
    }

    /// Runs every statement in `sql` and returns the first result with rows of a query, or
    /// that of the last statement if there is none (DuckDB's `ClientContext::Query`).
    pub fn query(&mut self, sql: impl AsRef<[u8]>) -> Result<MaterializedResult> {
        self.query_bytes_with(sql.as_ref(), QueryResultMemoryType::InMemory)
    }

    /// [`Connection::query`] with the results' rows kept as `memory_type` says
    /// (`ClientContext::Query` with `QueryParameters::memory_type`): a buffer-managed
    /// result counts against the memory limit and spills like other operator data.
    pub fn query_with(
        &mut self,
        sql: &str,
        memory_type: QueryResultMemoryType,
    ) -> Result<MaterializedResult> {
        self.query_bytes_with(sql.as_bytes(), memory_type)
    }

    /// Runs every statement in `sql` as [`Connection::query`] does, but hands the rows of the
    /// first one that returns any to `collector` as they are made; its result then has none.
    ///
    /// The collector takes only what runs in the executor. The result of a statement that the
    /// connection runs itself (`EXPLAIN`) is returned here, as are the changed rows of a
    /// query without a result.
    pub(crate) fn query_into(
        &mut self,
        sql: &[u8],
        collector: Arc<dyn ResultCollector>,
    ) -> Result<MaterializedResult> {
        self.result_collector = Some(collector);
        let result = self.query_bytes_with(sql, QueryResultMemoryType::InMemory);
        self.result_collector = None;
        result
    }

    fn query_bytes_with(&mut self, sql: &[u8], memory_type: QueryResultMemoryType) -> Result<MaterializedResult> {
        self.sync_global_settings();
        let mut statements = self.iterate_statements(sql)
            .map_err(|error| self.process_error(error, sql).rethrown())?;
        let mut result: Option<MaterializedResult> = None;
        while let Some(statement) = statements.next_statement_to_run(self)
            .map_err(|error| self.process_error(error, sql).rethrown())?
        {
            let query = statement.query.clone();
            let next = self.execute_statement_with(&query, statement, memory_type)?;
            let has_rows = |result: &MaterializedResult| {
                result.return_type() == roastedduck_planner::StatementReturnType::QueryResult
            };
            if has_rows(&next) {
                self.result_collector = None;
            }
            if !result.as_ref().is_some_and(has_rows) {
                result = Some(next);
            }
        }
        Ok(result.unwrap_or_default())
    }

    /// Runs parsed statements and returns the result of the last one; errors are put in
    /// the context of their statement's text.
    pub fn execute_statements(&mut self, statements: Vec<SqlStatement>) -> Result<MaterializedResult> {
        let mut result = MaterializedResult::default();
        for statement in statements {
            let query = statement.query.clone();
            result = self.execute_statement(&query, statement)?;
        }
        Ok(result)
    }

    /// Runs one parsed statement of `query` (DuckDB's `PendingStatementInternal` and
    /// `ExecutePendingQueryInternal`): bind and plan, resolve column bindings, build the
    /// physical plan and run it, all inside the connection's transaction.
    pub fn execute_statement(
        &mut self,
        query: impl AsRef<[u8]>,
        statement: SqlStatement,
    ) -> Result<MaterializedResult> {
        let query = query.as_ref();
        self.execute_statement_with(query, statement, QueryResultMemoryType::InMemory)
    }

    /// [`Connection::execute_statement`] with the result's rows kept as `memory_type`
    /// says (`Connection::Query(statement, memory_type)`).
    pub fn execute_statement_with(
        &mut self,
        query: impl AsRef<[u8]>,
        statement: SqlStatement,
        memory_type: QueryResultMemoryType,
    ) -> Result<MaterializedResult> {
        let query = query.as_ref();
        let submitted =
            self.submit_statement(query, statement, ParameterValues::default(), RunMode::Materialize(memory_type))?;
        let outcome = submitted.started.and_then(StatementRun::into_materialized);
        self.end_query(&submitted.query, outcome)
            .map(|result| result.with_statement_type(submitted.statement_type))
    }

    /// `ClientContext::BeginQueryInternal` up to the logging: nothing runs on an invalidated
    /// instance; the statement sees the latest global settings, and the profiler starts.
    pub(crate) fn begin_query(&mut self, query: impl AsRef<[u8]>, statement: &SqlStatement) -> Result<()> {
        let query = query.as_ref();
        if let Some(message) = self.database.instance().validity.invalidated() {
            return Err(invalidated_database_error(&message).with_query_context_bytes(query));
        }
        self.sync_global_settings();
        self.function_client.set_query(query);
        self.function_client
            .set_settings(self.settings_snapshot());
        self.expansion_wrote = false;
        // `BeginQueryInternal`: `max_execution_time` milliseconds from now, if set.
        let max_execution_time = self.settings.max_execution_time();
        self.query_deadline = u64::try_from(max_execution_time)
            .ok()
            .filter(|milliseconds| *milliseconds > 0)
            .and_then(|milliseconds| {
                std::time::Instant::now().checked_add(std::time::Duration::from_millis(milliseconds))
            });
        // An internal connection is also out of time when the query it runs for is.
        self.query_deadline = match (self.query_deadline, self.base_deadline) {
            (Some(own), Some(base)) => Some(own.min(base)),
            (own, base) => own.or(base),
        };
        self.function_client.set_query_deadline(self.query_deadline);
        // `PendingStatementOrPreparedStatement` starts the profiler first.
        self.start_profiler(query, statement);
        Ok(())
    }

    /// Whether `statement` is, or executes, an `EXPLAIN ANALYZE`.
    fn is_explain_analyze(&self, statement: &SqlStatement) -> bool {
        use roastedduck_ast::SqlStatementKind as K;
        match &statement.kind {
            K::Explain(explain) => explain.explain_type == roastedduck_ast::ExplainType::ExplainAnalyze,
            K::Execute(execute) => self
                .prepared_statements
                .get(&execute.name)
                .is_some_and(|prepared| self.is_explain_analyze(&prepared.unbound_statement)),
            _ => false,
        }
    }

    fn start_profiler(&mut self, query: &[u8], statement: &SqlStatement) {
        let is_explain_analyze = self.is_explain_analyze(statement);
        self.profiler.start_query(
            &self.settings.profiler,
            query,
            is_explain_analyze,
            &self.database.instance().env.buffer_manager,
        );
    }

    /// `ClientContext::AdvanceStatementInternal`: ends the profile of the step that ran and
    /// starts the next one's: a step has its own profile, query number and log entries.
    pub(crate) fn begin_expansion_step(&mut self, statement: &SqlStatement) -> Result<()> {
        self.profiler.end_query(
            &self.settings.profiler,
            self.logger.as_ref(),
            self.function_client.http_stats(),
        )?;
        self.function_client.set_query(&statement.query);
        self.function_client
            .set_settings(self.settings_snapshot());
        self.start_profiler(&statement.query, statement);
        self.begin_query_logging(&statement.query)?;
        Ok(())
    }

    /// Activates the running query's thread-local context until the returned scope is
    /// dropped: the metrics its profiler records into, and the connection as the opener of
    /// the files it opens (they read its settings and log to its loggers).
    pub(crate) fn query_scope(&self) -> QueryScope {
        if let Some(context) = self
            .active_query
            .as_ref()
            .and_then(|query| query.callback_context.as_ref())
        {
            let context: Arc<dyn std::any::Any + Send + Sync> = Arc::clone(context) as _;
            self.function_client
                .set_transaction_context(Some(Arc::downgrade(&context)));
        }
        QueryScope {
            _metrics: roastedduck_common::profiling::activate(Some(self.profiler.metrics())),
            _opener: roastedduck_function::file_system::activate_opener(Arc::clone(&self.function_client)),
        }
    }

    /// Runs `work` within the running query's [scope](Connection::query_scope).
    pub(crate) fn in_query_scope<T>(&mut self, work: impl FnOnce(&mut Self) -> T) -> T {
        let _scope = self.query_scope();
        work(self)
    }

    /// Binding outside query execution leaves an aborted synthetic transaction for
    /// its query owner to roll back, matching the client-context transaction helper.
    fn end_client_statement(&mut self, success: bool, invalidates: bool) -> Result<()> {
        let ended = self.transactions.end_statement(success, invalidates);
        // `MetaTransaction::Finalize`: an ended transaction lets go of its databases.
        let released = if self.transactions.has_current() {
            Ok(())
        } else {
            self.release_databases()
        };
        ended.and(released)
    }

    /// `ClientContext::EndQueryInternal`: applies the configuration changes functions made,
    /// ends the statement in its transaction (committing or rolling back an auto-commit
    /// one), writes the profile, checkpoints automatically and releases the databases the
    /// transaction used. Errors are put in the context of `query`.
    pub(crate) fn end_query(
        &mut self,
        query: impl AsRef<[u8]>,
        outcome: Result<MaterializedResult>,
    ) -> Result<MaterializedResult> {
        let query = query.as_ref();
        self.end_query_internal(query, outcome, true)
    }

    /// [`Connection::end_query`]; a failure invalidates an explicit transaction only if
    /// `invalidate_transaction` (a query whose result was closed unread does not).
    pub(crate) fn end_query_internal(
        &mut self,
        query: impl AsRef<[u8]>,
        outcome: Result<MaterializedResult>,
        invalidate_transaction: bool,
    ) -> Result<MaterializedResult> {
        let query = query.as_ref();
        let invalidate_transaction =
            invalidate_transaction && !std::mem::take(&mut self.outside_local_transaction);
        // `EndQueryInternal`: the query's deadline ends with it.
        self.query_deadline = None;
        self.function_client.set_query_deadline(None);
        let metrics_guard = roastedduck_common::profiling::activate(Some(self.profiler.metrics()));
        let _opener_guard =
            roastedduck_function::file_system::activate_opener(Arc::clone(&self.function_client));
        // Functions that changed the connection's configuration did so while running.
        let requests = self.function_client.take_client_requests();
        let outcome = outcome.and_then(|result| self.apply_client_requests(requests).map(|()| result));
        let invalidates = invalidate_transaction
            && outcome
                .as_ref()
                // `ErrorInvalidatesQueryTransaction`: a statement that expands into several and
                // fails after one of them wrote has applied part of its effect, which only
                // ending the transaction undoes.
                .is_err_and(|error| self.expansion_wrote || invalidates_transaction(error.kind()));
        // The database the transaction wrote to, which its commit may checkpoint. Only a
        // commit takes the undo properties (`DuckTransactionManager::CommitTransaction`): the
        // auto-commit transaction this statement ends, or the explicit one its `COMMIT`
        // ended. They walk the whole undo log, so a statement inside an explicit transaction
        // must not take them.
        let committed = if self.transactions.has_current() {
            if self.transactions.is_auto_commit() {
                let current = self.transactions.current();
                CommittedChanges::of(&current)
            } else {
                None
            }
        } else {
            self.explicit_commit.take()
        };
        // A transaction that used an invalidated database cannot commit
        // (`MetaTransaction::Commit`); it is rolled back.
        let invalid_use = if self.transactions.is_auto_commit() && outcome.is_ok() {
            self.used_databases.invalidated()
        } else {
            None
        };
        let outcome = match invalid_use {
            Some(message) => Err(Error::new_bytes(ErrorKind::Io, message)),
            None => outcome,
        };
        // An auto-commit that checkpoints instead of logging its changes; it is the
        // commit's only checkpoint.
        let checkpoint =
            if self.transactions.is_auto_commit() && self.transactions.has_current() && outcome.is_ok() {
                self.commit_checkpoint(committed.as_ref())
            } else {
                None
            };
        let committed = committed.map(|changes| changes.after_checkpoint(checkpoint.is_some()));
        let was_explicit = !self.transactions.is_auto_commit();
        let ended = self.transactions.end_statement_checkpointing(
            outcome.is_ok(),
            invalidates,
            crate::transaction::StatementEnd::Query {
                allow_invalidation: invalidate_transaction,
            },
            checkpoint,
        );
        if outcome.is_err() {
            self.transactions
                .set_invalidated_message(TransactionContext::QUERY_FAILED);
        }
        if was_explicit && self.transactions.is_auto_commit() {
            self.finish_transaction_attaches(outcome.is_err());
        }
        // Between statements, the connection's functions (and C API clients reading its
        // options) see the settings the statement left.
        self.function_client
            .set_settings(self.settings_snapshot());
        // Keep the query metrics active for the automatic checkpoint
        // triggered by this commit, including its block writes.
        let mut result = outcome.and_then(|result| ended.map(|()| result));
        if result.is_ok()
            && !self.transactions.has_current()
            && let Some(committed) = committed
            && let Err(error) = self.checkpoint_committed_changes(&committed)
        {
            result = Err(error);
        }
        // `EndQueryInternal`: the profile is written before the logger is refreshed.
        drop(metrics_guard);
        let profiled = self.profiler.end_query(
            &self.settings.profiler,
            self.logger.as_ref(),
            self.function_client.http_stats(),
        );
        let logged = self.end_query_logging();
        result = result.and_then(|result| profiled.and(logged).map(|()| result));
        if !self.transactions.has_current()
            && let Err(error) = self.release_databases()
            && result.is_ok()
        {
            result = Err(error);
        }
        // `ApplyInvalidationPolicy`: a fatal error invalidates the database
        // (`Exception::InvalidatesDatabase`), which must be restarted before it is used
        // again; a database already invalidated keeps its first reason.
        if let Err(error) = &result
            && error.kind() == ErrorKind::Fatal
            && self.database.instance().validity.invalidated().is_none()
        {
            self.database
                .instance()
                .validity
                .invalidate(error.raw_message_bytes());
        }
        result.map_err(|error| self.process_error(error, query))
    }

    fn checkpoint_committed_changes(&self, committed: &CommittedChanges) -> Result<()> {
        let instance = self.database.instance();
        let skip = self.settings.skip_checkpoint_on_commit();
        if let Some(database) = committed
            .database
            .as_ref()
            .and_then(|name| self.transaction_database(name))
        {
            instance.auto_checkpoint(
                &database,
                committed.properties.has_updates || committed.properties.has_dropped_entries,
                committed.properties.estimated_size,
                skip,
            )?;
        }
        if committed.properties.temporary_size > 0 {
            self.temp_storage
                .add_wal_size(committed.properties.temporary_size);
            let threshold = instance
                .checkpoint_wal_size
                .load(std::sync::atomic::Ordering::Relaxed);
            if !skip && self.temp_storage.wal_size() > threshold {
                // No other connection can hold a snapshot of these tables.
                crate::storage::create_in_memory_checkpoint(
                    &self.temp_catalog,
                    &self.temp_storage,
                    crate::storage::CheckpointMode::Automatic,
                    None,
                    &|error| error,
                )?;
            }
        }
        Ok(())
    }

    /// The checkpoint the commit of the open transaction, which made `changes`, runs
    /// instead of logging them (see [`DatabaseInstance::skip_wal_checkpoint`]).
    fn commit_checkpoint(
        &mut self,
        changes: Option<&CommittedChanges>,
    ) -> Option<roastedduck_storage::transaction::CommitCheckpoint<'static>> {
        let changes = changes?;
        let database = self.transaction_database(changes.database.as_ref()?)?;
        let current = self.transactions.current();
        self.database.instance().skip_wal_checkpoint(
            &current,
            database,
            changes,
            self.settings.skip_checkpoint_on_commit(),
            self.settings.auto_checkpoint_skip_wal_threshold(),
        )
    }

    /// Binds an ADD PRIMARY KEY or ADD UNIQUE WAL entry while restoring its native tree. Its
    /// index stays staged until the creating replay transaction commits.
    pub(crate) fn replay_unique_constraint(
        &mut self,
        info: roastedduck_ast::AlterInfo,
        stored: &roastedduck_storage::index::art::ArtStorageInfo,
    ) -> Result<(
        Arc<roastedduck_storage::DataTableInfo>,
        roastedduck_storage::index::IndexSlot,
    )> {
        let transaction = self.current_transaction();
        let client = self.client_context(Arc::clone(&transaction));
        let planned = Planner::new(Arc::clone(&client)).create_plan(SqlStatement::new(
            roastedduck_ast::SqlStatementKind::Alter(Box::new(info)),
        ))?;
        let roastedduck_planner::operator::LogicalKind::Alter(alter) = planned
            .plan
            .ok_or_else(|| Error::internal("unique constraint WAL replay without logical plan"))?
            .kind
        else {
            return Err(Error::internal(
                "unique constraint WAL replay produced another plan",
            ));
        };
        roastedduck_execution::operators::AlterEntryAction {
            catalog: client
                .catalog(&alter.catalog)
                .cloned()
                .ok_or_else(|| Error::internal("unique constraint WAL replay catalog is missing"))?,
            schema: alter.schema,
            entry: alter.entry,
            action: alter.action,
            build: roastedduck_storage::index::BuildOptions::default(),
            dependents_allowed: alter.dependents_allowed,
            info: alter.info,
            dependencies: alter.dependencies,
        }
        .execute_replayed_unique_constraint(&transaction, stored)
    }

    /// Executes a checkpoint table function's request while its query metrics and
    /// transaction are still active. Prepared and SQL-text execution share this path.
    fn checkpoint_database(
        &mut self,
        database: Option<roastedduck_common::ByteString>,
        force: bool,
    ) -> Result<()> {
        let instance = self.database.instance();
        let name = database.unwrap_or_else(|| self.default_catalog());
        let attached = match self.used_databases.get(&name) {
            Some(used) => used,
            None => instance.database(&name)?,
        };
        let started = !self.transactions.is_auto_commit() && self.used_databases.is_started(&attached);
        self.use_database(&attached)?;
        let transaction = self.transactions.current();
        if let crate::attached::DatabaseStorage::Postgres(catalog) = &attached.storage {
            return catalog.checkpoint(&self.function_client, &transaction);
        }
        // Explicit checkpoints bind the indexes first, so the written indexes hold
        // the changes replayed from the WAL (`SingleFileCheckpointWriter::WriteTable`
        // with a bind connection).
        if attached.storage.file().is_some() {
            let client = self.client_context(Arc::clone(&transaction));
            let system = Transaction::system();
            for schema in attached.catalog.schemas().scan(&system) {
                let Some(schema_entry) = schema.as_schema() else {
                    continue;
                };
                for table in schema_entry.tables.scan(&system) {
                    if let Err(error) = roastedduck_execution::operators::bind_table_indexes_with_intent(
                        &client,
                        &table,
                        roastedduck_execution::operators::IndexBindIntent::Checkpoint,
                    ) {
                        if matches!(error.kind(), ErrorKind::Fatal | ErrorKind::Internal) {
                            return Err(error);
                        }
                        // An unbound tree can be copied verbatim if there are
                        // no buffered mutations left to lose at checkpoint.
                        if let roastedduck_catalog::EntryKind::Table(data) = &table.kind
                            && data
                                .storage
                                .as_ref()
                                .is_some_and(|storage| storage.indexes().has_buffered_replays())
                        {
                            return Err(Error::new_bytes(
                                error.kind(),
                                roastedduck_common::byte_format!(
                                    "Cannot CHECKPOINT: an index on table \"{}\" has buffered operations and cannot be bound: {}",
                                    table.name(),
                                    error.raw_message_bytes()
                                ),
                            ));
                        }
                    }
                }
            }
        }
        crate::storage::checkpoint(&attached, &transaction, started, force, &instance.transactions)?;
        Ok(())
    }

    /// Checkpoint effects belong to the executor task that called the function:
    /// observe their errors before telling a pending client the task is ready.
    /// Other callback changes keep their existing end-query ordering.
    fn apply_checkpoint_requests(&mut self) -> Result<()> {
        for request in self.function_client.take_client_requests() {
            match request {
                roastedduck_function::ClientRequest::Checkpoint { database, force } => {
                    self.checkpoint_database(database, force)?;
                }
                other => self.function_client.push_client_request(other),
            }
        }
        Ok(())
    }

    /// Applies the configuration changes functions made (`enable_profiling` /
    /// `disable_profiling`, `enable_peg_parser` / `disable_peg_parser`).
    fn apply_client_requests(&mut self, requests: Vec<roastedduck_function::ClientRequest>) -> Result<()> {
        use roastedduck_function::ClientRequest;
        for request in requests {
            match request {
                ClientRequest::EnableProfiling {
                    format,
                    coverage,
                    save_location,
                    mode,
                    metrics,
                } => {
                    // `BindEnableProfiling`'s `DBConfig::CheckLock` calls.
                    self.settings.check_lock("enable_profiling")?;
                    for (given, option) in [
                        (coverage.is_some(), "profiling_coverage"),
                        (save_location.is_some(), "profiling_output"),
                        (mode.is_some(), "profiling_mode"),
                        (metrics.as_ref().is_some_and(|metrics| !metrics.is_null()), "tracked_metrics"),
                    ] {
                        if given {
                            self.settings.check_lock(option)?;
                        }
                    }
                    let options = crate::query_profiler::ProfilingOptions {
                        format: format.as_deref(),
                        coverage: coverage.as_deref(),
                        save_location: save_location.as_deref(),
                        mode: mode.as_deref(),
                        metrics: metrics.as_ref(),
                    };
                    self.settings.profiler.apply_enable_profiling(&options)?;
                }
                ClientRequest::DisableProfiling => {
                    self.settings.check_lock("enable_profiling")?;
                    self.settings.profiler.apply_disable_profiling();
                }
                ClientRequest::SetShellGrammar { active } => {
                    self.settings.check_lock("active_grammar_extensions")?;
                    let extensions = if active { vec![Value::varchar("shell")] } else { Vec::new() };
                    let value = Value::list(LogicalType::VARCHAR, extensions);
                    self.settings.set("active_grammar_extensions", &value)?;
                    self.record_setting("active_grammar_extensions", Some(&value), SetScope::Session);
                }
                ClientRequest::SetGlobalOption { name, value } => {
                    self.settings.set(&name, &value)?;
                    self.record_setting(&name, Some(&value), SetScope::Global);
                }
                ClientRequest::Checkpoint { database, force } => {
                    self.checkpoint_database(database, force)?;
                }
            }
        }
        Ok(())
    }

    /// Applies the options another connection set globally since the last statement
    /// (DuckDB reads them from the shared `DBConfig`); options this connection set itself
    /// keep their value.
    fn sync_global_settings(&mut self) {
        let current = {
            let globals = self
                .database
                .instance()
                .global_settings
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if globals.version == self.synced_globals.version {
                return;
            }
            globals.clone()
        };
        for (name, value) in &current.values {
            let unchanged = self
                .synced_globals
                .values
                .iter()
                .any(|(synced, synced_value)| synced == name && synced_value == value);
            if !unchanged && !self.local_overrides.contains(name) {
                match value {
                    Some(value) => {
                        let _ = self.settings.set(name, value);
                    }
                    None => {
                        let _ = self.settings.reset(name);
                    }
                }
            }
        }
        for (name, _) in &self.synced_globals.values {
            let removed = !current
                .values
                .iter()
                .any(|(current_name, _)| current_name == name);
            if removed && !self.local_overrides.contains(name) {
                let _ = self.settings.reset(name);
            }
        }
        self.synced_globals = current;
    }

    /// `PhysicalSet::SetExtensionVariable`: the option's callback checks the value, which
    /// is then set for the session or globally (without a scope, as the option's default
    /// scope says).
    fn set_extension_variable(
        &mut self,
        name: impl AsRef<[u8]>,
        value: &Value,
        scope: SetScope,
    ) -> Result<()> {
        let name = name.as_ref();
        let instance = Arc::clone(&self.database.instance);
        let option = instance.extension_option(name).ok_or_else(|| {
            Error::invalid_input(roastedduck_common::byte_format!(
                "Extension parameter {name} was not found after autoloading"
            ))
        })?;
        let mut target_value = self.cast_value(value, &option.input_type).map_err(|error| {
            Error::invalid_input(format!("Failed to cast value: {}", error.raw_message()))
        })?;
        let resolved = option.resolve_scope(scope)?;
        if let Some(set_function) = &option.set_function {
            set_function(&mut target_value, scope)?;
        }
        self.apply_enable_legacy_parser(name, &target_value)?;
        crate::postgres::pool::validate_setting(&self.function_client, name, &target_value, scope)?;
        if option.deprecated {
            self.log_warning(crate::settings::deprecation_text(&option.name))?;
        }
        self.apply_postgres_pool_limit(name, &target_value);
        self.apply_postgres_cache_setting(name);
        if resolved == SetScope::Global {
            instance.set_extension_global(&option, Some(target_value));
        } else {
            self.extension_session.insert(&option.name, target_value);
        }
        Ok(())
    }

    /// `SetEnableLegacyParser`: enabling the legacy parser moves
    /// `allow_parser_override_extension` off its default (where no parser override is
    /// consulted) to `strict`, so the 1.5 grammar is the parser; a mode chosen explicitly is
    /// kept.
    fn apply_enable_legacy_parser(&mut self, name: &[u8], value: &Value) -> Result<()> {
        if !name.eq_ignore_ascii_case(LEGACY_PARSER_OPTION.as_bytes())
            || value.is_null()
            || value.as_bool() != Some(true)
            || self.settings.parser_override() != crate::settings::ParserOverride::Default
        {
            return Ok(());
        }
        let strict = Value::varchar("strict");
        self.settings.set("allow_parser_override_extension", &strict)?;
        self.record_setting("allow_parser_override_extension", Some(&strict), SetScope::Global);
        Ok(())
    }

    /// `PhysicalReset::ResetExtensionVariable`: the option's callback checks the default,
    /// which then becomes the session's or the global value (without a scope, as the
    /// option's default scope says).
    fn reset_extension_variable(&mut self, name: impl AsRef<[u8]>, scope: SetScope) -> Result<()> {
        let name = name.as_ref();
        let instance = Arc::clone(&self.database.instance);
        let option = instance.extension_option(name).ok_or_else(|| {
            Error::invalid_input(roastedduck_common::byte_format!(
                "Extension parameter {name} was not found after autoloading"
            ))
        })?;
        let resolved = option.resolve_scope(scope)?;
        let global = resolved == SetScope::Global;
        if let Some(set_function) = &option.set_function {
            set_function(&mut option.default_value.clone(), resolved)?;
        }
        crate::postgres::pool::validate_setting(&self.function_client, name, &option.default_value, scope)?;
        self.apply_postgres_pool_limit(name, &option.default_value);
        self.apply_postgres_cache_setting(name);
        // `PhysicalReset::ResetExtensionVariable`: one level is reset, the global value or
        // the session's (`ClearSetting`), after which the global value applies again.
        if global {
            instance.set_extension_global(&option, None);
        } else {
            self.extension_session.remove(&option.name);
        }
        Ok(())
    }

    /// What is known of the tables of a Postgres database depends on some options.
    fn apply_postgres_cache_setting(&self, name: &[u8]) {
        if crate::postgres::settings::clears_cache(name) {
            crate::postgres::clear_cache::clear(self.database.instance());
        }
    }

    fn apply_postgres_pool_limit(&mut self, name: &[u8], value: &Value) {
        let Some(value) = crate::postgres::pool::legacy_limit(name, value) else {
            return;
        };
        let instance = Arc::clone(&self.database.instance);
        for database in instance.databases.all() {
            if let crate::attached::DatabaseStorage::Postgres(pg) = &database.storage {
                pg.pool.set_max_connections(value.as_u64().unwrap_or(0));
            }
        }
        if let Some(option) = instance.extension_option(b"pg_connection_limit") {
            instance.set_extension_global(&option, Some(value.clone()));
        }
        self.extension_session.insert("pg_pool_max_connections", value);
    }

    /// `DUCKDB_LOG_WARNING(context, message)`.
    pub(crate) fn log_warning(&self, message: impl AsRef<[u8]>) -> Result<()> {
        use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
        if self.logger.should_log(LogScope::Connection, "", LogLevel::Warning) {
            self.logger
                .write_log_bytes(LogScope::Connection, "", LogLevel::Warning, message.as_ref())?;
        }
        Ok(())
    }

    /// Records a `SET` / `RESET` (`value` `None`) of option `name` with `scope`: a global
    /// one is shared with the other connections, a local one overrides the global value.
    /// `ExtensionRepositoryDirectorySetting::OnSet` while the database runs: the directory
    /// decides which signing keys are trusted, so it is fixed at start-up unless unsigned
    /// extensions are allowed anyway.
    fn check_extension_repository_directory(&self, option: &str) -> Result<()> {
        if option == "extension_repository_directory" && !self.settings.flag("allow_unsigned_extensions") {
            return Err(Error::invalid_input(
                "extension_repository_directory can only be set at startup while signature checking is enabled \
                 (allow_unsigned_extensions=false)",
            ));
        }
        Ok(())
    }

    fn record_setting(&mut self, name: impl AsRef<[u8]>, value: Option<&Value>, scope: SetScope) {
        let name = name.as_ref();
        let Some(option) = crate::settings::canonical_option(name) else {
            return;
        };
        let global = match scope {
            SetScope::Global => true,
            SetScope::Session | SetScope::Local => false,
            _ => crate::settings::is_global_option(option),
        };
        if !global {
            if value.is_some() {
                self.local_overrides.insert(option);
                return;
            }
            self.local_overrides.remove(option);
            // The global value applies again.
            if let Some((_, global_value)) = self
                .synced_globals
                .values
                .iter()
                .find(|(name, _)| *name == option)
            {
                match global_value {
                    Some(value) => {
                        let _ = self.settings.set(option, value);
                    }
                    None => {
                        let _ = self.settings.reset(option);
                    }
                }
            }
            return;
        }
        // A session value of the option stays (see `keeps_session_value`).
        let mut globals = self
            .database
            .instance()
            .global_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        globals.values.retain(|(name, _)| *name != option);
        globals.values.push((option, value.cloned()));
        globals.version += 1;
        // This connection already applied the change.
        self.synced_globals = globals.clone();
    }

    /// `EnableExternalAccessSetting::OnSet`: once external access is off, the files of the
    /// attached databases (added if it was `enabled` until now) and the temporary directory
    /// stay accessible.
    fn allow_open_paths(&mut self, enabled: bool) -> Result<()> {
        let instance = Arc::clone(&self.database.instance);
        let mut paths = Vec::new();
        for database in instance.databases.all() {
            if enabled && !database.path.is_empty() && database.storage.file().is_some() {
                paths.extend(database_file_paths(&database.path));
            }
        }
        let mut temporary = instance.env.buffer_manager.temporary_directory();
        if !temporary.is_empty() && !temporary.ends_with(b"/") {
            temporary.push(b'/');
        }
        let directories = if temporary.is_empty() {
            Vec::new()
        } else {
            vec![temporary]
        };
        for (option, added) in [("allowed_paths", paths), ("allowed_directories", directories)] {
            if added.is_empty() {
                continue;
            }
            // `configured_access_paths` lists the paths latest first.
            let mut values = self
                .current_setting(option)?
                .children()
                .unwrap_or_default()
                .to_vec();
            values.reverse();
            values.extend(added.iter().map(|path| Value::bytes(LogicalType::VARCHAR, path)));
            let value = Value::list(LogicalType::VARCHAR, values);
            self.settings.set(option, &value)?;
            let value = self.current_setting(option)?;
            self.record_setting(option, Some(&value), SetScope::Global);
        }
        Ok(())
    }

    /// Whether a `SET` or `RESET` of option `name` in `scope` changes the global value
    /// while this connection keeps its own session value of the option: DuckDB reads the
    /// session's value first (`Settings::Get`), so a global change does not replace it.
    fn keeps_session_value(&self, name: &str, scope: SetScope) -> bool {
        let global = match scope {
            SetScope::Global => true,
            SetScope::Session | SetScope::Local => false,
            _ => crate::settings::is_global_option(name),
        };
        global
            && crate::settings::canonical_option(name).is_some_and(|option| self.local_overrides.contains(option))
    }

    /// `ClientContext::BeginQueryInternal`'s logging: flush, a logger for this query's
    /// connection, transaction and query, and the `QueryLog` entry.
    fn begin_query_logging(&mut self, query: impl AsRef<[u8]>) -> Result<()> {
        use crate::logging::{ContextScope, LoggingContext};
        use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
        let query = query.as_ref();
        self.log_query(query);
        let manager = Arc::clone(&self.logger.manager);
        manager.flush()?;
        // Like DuckDB, the query's transaction starts first when the query is logged.
        let transaction_id = if manager.config().enabled || self.transactions.has_current() {
            let transaction = self.transactions.current();
            self.function_client
                .observe_transaction(transaction.number());
            Some(transaction.number())
        } else {
            None
        };
        self.logger.refresh(LoggingContext {
            scope: ContextScope::Connection,
            connection_id: Some(self.function_client.connection_id()),
            transaction_id,
            query_id: Some(self.function_client.query_id()),
        });
        if self
            .logger
            .should_log(LogScope::Connection, "QueryLog", LogLevel::Info)
        {
            self.logger
                .write_log_bytes(LogScope::Connection, "QueryLog", LogLevel::Info, query)?;
        }
        Ok(())
    }

    /// `ClientContext::LogQueryInternal`: the statement and a newline, synced to disk.
    fn log_query(&mut self, query: impl AsRef<[u8]>) {
        use std::io::Write as _;
        let query = query.as_ref();
        if let Some(writer) = &mut self.log_query_writer {
            let _ = writer
                .write_all(query)
                .and_then(|()| writer.write_all(b"\n"))
                .and_then(|()| writer.sync_data());
        }
    }

    /// `LogQueryPathSetting::OnSet`: an empty path stops logging, any other starts a new
    /// log file there.
    fn set_log_query_path(&mut self, value: Option<&roastedduck_types::Value>) -> Result<()> {
        let path = value
            .map(roastedduck_types::Value::to_varchar)
            .transpose()?
            .unwrap_or_default();
        self.log_query_writer = if path.is_empty() {
            None
        } else {
            Some(open_query_log(&path)?)
        };
        Ok(())
    }

    /// `ClientContext::EndQueryInternal`'s logging: flush and a connection-scoped logger.
    fn end_query_logging(&self) -> Result<()> {
        use crate::logging::{ContextScope, LoggingContext};
        let flushed = self.logger.manager.flush();
        self.logger.refresh(LoggingContext {
            connection_id: Some(self.function_client.connection_id()),
            ..LoggingContext::new(ContextScope::Connection)
        });
        flushed
    }

    /// The logical plan of a parsed statement of `query`, with column references
    /// resolved, as `json_serialize_plan` (without optimization) sees it. A development
    /// aid for comparing plans with DuckDB's.
    pub fn logical_plan(
        &mut self,
        query: impl AsRef<[u8]>,
        statement: SqlStatement,
    ) -> Result<LogicalOperator> {
        let query = query.as_ref();
        let transaction = self.transactions.current();
        let planner = Planner::new(self.client_context(transaction));
        let outcome = planner.create_plan(statement).and_then(|planned| {
            let mut plan = planned
                .plan
                .ok_or_else(|| Error::invalid_input("Not all parameters were bound"))?;
            ColumnBindingResolver::resolve(&mut plan)?;
            Ok(plan)
        });
        let ended = self.end_client_statement(outcome.is_ok(), false);
        outcome
            .and_then(|plan| ended.map(|()| plan))
            .map_err(|error| self.process_error(error, query))
    }

    /// `ClientContext::ProcessError`: the error as JSON under `errors_as_json`, else with
    /// the location in the query.
    fn process_error(&self, error: Error, query: impl AsRef<[u8]>) -> Error {
        let query = query.as_ref();
        if self.settings.errors_as_json() {
            error.into_json()
        } else {
            error.with_query_context_bytes(query)
        }
    }

    /// The transaction the next statement runs in, started if needed.
    pub(crate) fn current_transaction(&mut self) -> Arc<Transaction> {
        self.transactions.current()
    }

    /// The catalogs this connection sees: the attached databases with `default` first,
    /// its `temp` catalog, then `system`.
    fn catalogs(&self, default: &[u8]) -> Vec<Arc<Catalog>> {
        let mut catalogs = self
            .database
            .instance()
            .catalogs(default, self.settings.planner.replaying_wal);
        let system = catalogs.len().saturating_sub(1);
        catalogs.insert(system, Arc::clone(&self.temp_catalog));
        catalogs
    }

    /// The catalogs names find in the current transaction (`GetDatabase(context, name)`):
    /// [`Connection::catalogs`], with the databases the transaction uses in place of the
    /// attached ones of their names, also after another connection detached them.
    fn resolved_catalogs(&self, default: &[u8]) -> Vec<Arc<Catalog>> {
        let mut catalogs = self.catalogs(default);
        let mut referenced = self.used_databases.referenced_catalogs();
        if referenced.is_empty() {
            return catalogs;
        }
        // Most are still attached.
        let attached: std::collections::HashSet<_> =
            catalogs.iter().map(|catalog| catalog.locks().database).collect();
        referenced.retain(|catalog| !attached.contains(&catalog.locks().database));
        for referenced in referenced {
            if let Some(catalog) = catalogs
                .iter_mut()
                .find(|catalog| catalog.name().eq_ignore_ascii_case(&referenced.name()))
            {
                *catalog = referenced;
            } else {
                let temp = catalogs.len().saturating_sub(2);
                catalogs.insert(temp, referenced);
            }
        }
        catalogs
    }

    /// Marks the connection as the one replaying a WAL: its `ALTER`s bind the altered
    /// table again without the defaults (`AlterBindMode::SKIP_BINDING`).
    pub(crate) fn set_replaying_wal(&mut self) {
        self.settings.planner.replaying_wal = true;
    }

    /// Runs `f` with the planner's view of this connection in its current transaction (for
    /// unit tests that inspect the catalog).
    #[cfg(test)]
    pub(crate) fn with_client_context<T>(&mut self, f: impl FnOnce(&ClientContext) -> T) -> T {
        let transaction = self.transactions.current();
        let context = self.client_context(transaction);
        f(&context)
    }

    /// The planner's view of this connection, in `transaction`.
    pub(crate) fn client_context(&self, transaction: Arc<Transaction>) -> Arc<ClientContext> {
        self.function_client
            .observe_transaction(transaction.number());
        self.function_client
            .set_temp_catalog(Arc::new(crate::temp_catalog::StatementTempCatalog {
                catalog: Arc::clone(&self.temp_catalog),
                transaction: Arc::clone(&transaction),
            }));
        let instance = self.database.instance();
        let has_default_database = instance
            .default_database
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some();
        let catalogs = self.catalogs(&instance.default_database_name());
        let transaction_databases = TransactionDatabases {
            used: Arc::clone(&self.used_databases),
            referenced: self.used_databases.referenced_catalogs(),
            attached: catalogs
                .iter()
                .filter(|catalog| {
                    !Arc::ptr_eq(catalog, &self.temp_catalog)
                        && !Arc::ptr_eq(catalog, &instance.system_catalog)
                })
                .cloned()
                .collect(),
            replaying: self.settings.planner.replaying_wal,
            renamed: Default::default(),
        };
        let context = Arc::new(ClientContext {
            catalogs,
            search_path: self.search_path.clone(),
            raw_search_path: self.search_path_set.clone(),
            has_default_database,
            view_search_path: Vec::new(),
            view_default_schema_precedence: false,
            transaction,
            casts: self.casts(),
            evaluator: Arc::new(ScalarEvaluator),
            config: {
                let optimizer = self.settings.optimizer_config();
                roastedduck_planner::PlannerConfig {
                    flip_right_joins: optimizer.enabled
                        && !optimizer
                            .disabled
                            .contains(&roastedduck_optimizer::OptimizerType::BuildSideProbeSide),
                    enable_optimizer: optimizer.enabled,
                    delim_join_as_cte: self.settings.flag("delim_join_as_cte"),
                    verify_column_bindings: self.settings.flag("debug_verify_column_bindings"),
                    verify_serializer: self.settings.flag("debug_verify_serializer").then(|| {
                        self.settings
                            .assigned()
                            .find(|(name, _)| *name == "storage_compatibility_version")
                            .and_then(|(_, value)| value.as_bytes())
                            .and_then(|name| {
                                roastedduck_serde::StorageCompatibility::from_version_name(name).ok()
                            })
                            .unwrap_or_else(roastedduck_serde::StorageCompatibility::latest)
                    }),
                    order_verification: self.settings.order_verification(),
                    verify_aggregate_state_export: self.settings.flag("debug_verify_aggregate_state_export"),
                    cte_deliminator: optimizer.enabled
                        && !optimizer
                            .disabled
                            .contains(&roastedduck_optimizer::OptimizerType::Deliminator),
                    remote_pushdown: optimizer.enabled
                        && !optimizer
                            .disabled
                            .contains(&roastedduck_optimizer::OptimizerType::RemotePushdown),
                    ..self.settings.planner.clone()
                }
            },
            prepared_statements: self.prepared_statements.clone(),
            function_client: Arc::clone(&self.function_client),
            user_variables: self.user_variables.clone(),
            replacement_scans: instance
                .replacement_scans
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            dependency_recorder: Arc::default(),
            database_state: Some(Arc::new(InstanceState {
                secrets: Arc::clone(&instance.secrets),
                instance: Arc::downgrade(&self.database.instance),
                transaction: Some(transaction_databases),
            }) as Arc<dyn roastedduck_planner::DatabaseState>),
        });
        let any: Arc<dyn std::any::Any + Send + Sync> = Arc::clone(&context) as _;
        self.function_client
            .set_transaction_context(Some(Arc::downgrade(&any)));
        context
    }

    /// `COPY FROM DATABASE source TO target (SCHEMA | DATA)` (DuckDB's
    /// `Binder::Bind(CopyDatabaseStatement &)`): the source's entries are created in the
    /// target (in export order), or every source table's rows are inserted into the
    /// target's table of the same name.
    fn copy_database(&mut self, stmt: &roastedduck_ast::CopyDatabaseStatement) -> Result<MaterializedResult> {
        let instance = self.database.instance();
        let source = instance.database(&stmt.from_database)?;
        if stmt
            .to_database
            .eq_ignore_ascii_case(instance.system_catalog.name())
        {
            return Err(Error::binder("Cannot copy to the system catalog"));
        }
        let target = instance.database(&stmt.to_database)?;
        if Arc::ptr_eq(&source.catalog, &target.catalog) {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Cannot copy from \"{}\" to \"{}\" - FROM and TO databases are the same",
                stmt.from_database,
                stmt.to_database
            )));
        }
        let target_name = roastedduck_common::ByteString::from(&*target.name());
        // Read the source in the open transaction, or in a snapshot of its own.
        let (snapshot, temporary) = if self.transactions.has_current() {
            (self.transactions.current(), false)
        } else {
            (Arc::new(instance.transactions.begin()), true)
        };
        // The statements to run; `queries` are SQL texts to run before `statements[i]`.
        let mut statements: Vec<roastedduck_ast::CreateInfo> = Vec::new();
        let mut queries: Vec<(usize, roastedduck_common::ByteString)> = Vec::new();
        let prepared = (|| -> Result<()> {
            if stmt.copy_type == roastedduck_ast::CopyDatabaseType::CopySchema {
                for mut info in roastedduck_catalog::checkpoint::export_create_infos(
                    &source.catalog,
                    &snapshot,
                    &self.function_client,
                )? {
                    info.catalog.clone_from(&target_name);
                    for dependency in &mut info.dependencies.set {
                        dependency.catalog.clone_from(&target_name);
                    }
                    info.on_conflict = if matches!(info.kind, roastedduck_ast::CreateInfoKind::Schema(_)) {
                        roastedduck_ast::OnCreateConflict::IgnoreOnConflict
                    } else {
                        roastedduck_ast::OnCreateConflict::ErrorOnConflict
                    };
                    // Preserve bound definitions and legacy argument metadata.
                    // Reprinting a legacy call would give it modern naming rules.
                    if matches!(
                        info.kind,
                        roastedduck_ast::CreateInfoKind::Schema(_)
                            | roastedduck_ast::CreateInfoKind::Sequence(_)
                            | roastedduck_ast::CreateInfoKind::Type(_)
                            | roastedduck_ast::CreateInfoKind::Macro(_)
                            | roastedduck_ast::CreateInfoKind::TableMacro(_)
                            | roastedduck_ast::CreateInfoKind::View(_)
                    ) {
                        statements.push(info);
                    } else {
                        // Rendering grows the stack itself; dropping the copied trees
                        // recurses along them.
                        let stack = roastedduck_ast::visit::create_info_depth(&mut info).stack_size();
                        let sql = roastedduck_common::stack::grow_to(stack, move || info.to_sql());
                        if let Some(sql) = sql {
                            queries.push((statements.len(), sql));
                        }
                    }
                }
            } else {
                let mut tables = Vec::new();
                // Every schema by its schema key, nested ones included.
                for (schema, _) in source.catalog.scan_schemas(&self.function_client, &snapshot)? {
                    for entry in source.catalog.scan_entries(
                        &self.function_client,
                        &snapshot,
                        roastedduck_catalog::CatalogType::Table,
                        &schema,
                    )? {
                        if matches!(entry.kind, roastedduck_catalog::EntryKind::Table(_)) && !entry.internal {
                            tables.push((schema.clone(), entry));
                        }
                    }
                }
                for (schema, entry) in roastedduck_catalog::checkpoint::reorder_table_entries(tables) {
                    let roastedduck_catalog::EntryKind::Table(table) = &entry.kind else {
                        continue;
                    };
                    let columns: Vec<roastedduck_common::ByteString> = table
                        .physical_columns()
                        .map(|(_, _, column)| {
                            roastedduck_ast::keyword::write_optionally_quoted_bytes(&column.name)
                        })
                        .collect();
                    let columns = roastedduck_common::ByteString::join(&columns, b", ");
                    queries.push((
                        statements.len(),
                        roastedduck_common::byte_format!(
                            "INSERT INTO {} ({columns}) SELECT {columns} FROM {}",
                            roastedduck_ast::qualifier_to_string(&target_name, &schema, entry.name()),
                            roastedduck_ast::qualifier_to_string(source.name(), &schema, entry.name()),
                        ),
                    ));
                }
            }
            Ok(())
        })();
        if temporary {
            instance.transactions.rollback(&snapshot);
        }
        prepared?;
        let mut queries = queries.into_iter().peekable();
        for (index, statement) in statements
            .into_iter()
            .map(Some)
            .chain(std::iter::once(None))
            .enumerate()
        {
            while let Some((_, query)) = queries.next_if(|(before, _)| *before == index) {
                for parsed in roastedduck_parser::parse_bytes(&query)? {
                    self.run_statement(parsed)?;
                }
            }
            if let Some(mut info) = statement {
                let depth = roastedduck_ast::visit::create_info_depth(&mut info);
                roastedduck_common::stack::grow_to(depth.stack_size(), || self.copy_definition(info))?;
            }
        }
        Ok(
            MaterializedResult::new(vec!["Success".into()], vec![LogicalType::BOOLEAN], Vec::new())
                .with_return_type(roastedduck_planner::StatementReturnType::Nothing),
        )
    }

    /// Install a copied macro or view from its catalog definition. Binding
    /// the body here would look up unqualified names in the caller's catalog
    /// instead of the target database. The regular DDL executor still checks
    /// permissions, dependencies and transaction ownership.
    fn copy_definition(&mut self, info: roastedduck_ast::CreateInfo) -> Result<()> {
        use roastedduck_ast::CreateInfoKind;
        use roastedduck_planner::LogicalOperatorType;
        let operator_type = match &info.kind {
            CreateInfoKind::Macro(_) | CreateInfoKind::TableMacro(_) => LogicalOperatorType::LogicalCreateMacro,
            CreateInfoKind::View(view) if view.security_type != roastedduck_ast::ViewSecurityType::SecureView => {
                LogicalOperatorType::LogicalCreateView
            }
            // In particular keep the storage-version check on secure views.
            _ => {
                self.run_statement(SqlStatement::new(roastedduck_ast::SqlStatementKind::Create(
                    Box::new(info),
                )))?;
                return Ok(());
            }
        };
        let plan = LogicalOperator::new(LogicalKind::Create { operator_type, info: Box::new(info) });
        self.register_modifications(&plan, &[], roastedduck_ast::StatementType::CopyDatabaseStatement)?;
        self.run_plan(plan, vec!["Count".into()], vec![LogicalType::BIGINT])?;
        Ok(())
    }

    /// `LOAD` / `INSTALL` (`PhysicalLoad`).
    fn run_load(&mut self, info: &roastedduck_ast::LoadInfo) -> Result<()> {
        let config =
            crate::extensions::ExtensionConfig::from_settings(|name| self.current_setting(name).ok());
        let repositories = self.repository_settings();
        if let Some(name) = crate::extensions::load_extension(info, &config, &self.database, &repositories)?
            && let Some(extension) = StaticExtension::from_name(&name)
        {
            self.database.instance.load_static_extension(extension)?;
        }
        Ok(())
    }

    /// The extension repository configuration of the running statement.
    fn repository_settings(&self) -> crate::extension_repositories::Settings {
        crate::extension_repositories::Settings::from_settings(|name| self.current_setting(name).ok())
    }

    /// `ExecuteRepositoryStatement` of `PhysicalLoad`: `CREATE EXTENSION REPOSITORY` stores the
    /// repository and reports it as stored, with its keys' fingerprints; `DROP EXTENSION
    /// REPOSITORY` removes it.
    fn run_repository_statement(
        &mut self,
        info: &roastedduck_ast::LoadInfo,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
    ) -> Result<MaterializedResult> {
        use crate::extension_repositories as repositories;
        let settings = self.repository_settings();
        let name = String::from_utf8_lossy(&info.repository).into_owned();
        if info.load_type == roastedduck_ast::LoadType::DropRepository {
            repositories::drop_repository(&settings, &name, info.missing_ok)?;
            return Ok(MaterializedResult::new(names, types, Vec::new()));
        }
        let reader = repositories::DatabaseReader {
            database: &self.database,
            autoload: self
                .current_setting("autoload_known_extensions")
                .ok()
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        };
        let requested = repositories::Requested {
            name,
            prefix: info.repository_url.clone(),
            public_keys: info.public_keys.clone(),
        };
        let repository = repositories::create_repository(&settings, &reader, &requested, info.on_conflict)?;
        let fingerprints = repository
            .public_keys
            .iter()
            .map(|key| Value::varchar(repositories::public_key_fingerprint(key)))
            .collect();
        let row = [
            Value::varchar(&repository.name),
            Value::varchar(&repository.path),
            Value::list(LogicalType::VARCHAR, fingerprints),
        ];
        let mut chunk = roastedduck_types::DataChunk::with_types(&types, 1);
        for (column, value) in row.iter().enumerate() {
            chunk.column_mut(column).set_value(0, value)?;
        }
        chunk.set_len(1);
        Ok(MaterializedResult::new(names, types, vec![chunk]))
    }

    /// Load a native extension without closing an active client result.
    pub fn load_extension(&mut self, name: impl AsRef<[u8]>) -> Result<()> {
        self.function_client
            .set_settings(self.settings_snapshot());
        let info = crate::extensions::named_load(name.as_ref(), roastedduck_ast::LoadType::Load);
        self.in_query_scope(|connection| connection.run_load(&info))
    }

    /// Loads the extension of the `ATTACH` storage type `db_type`
    /// (`DatabaseManager::GetDatabaseType`'s `LoadExternalExtension`).
    fn load_storage_extension(&mut self, db_type: &[u8]) -> Result<()> {
        self.run_load(&crate::extensions::named_load(
            db_type,
            roastedduck_ast::LoadType::Load,
        ))
    }

    fn run_statement(&mut self, statement: SqlStatement) -> Result<MaterializedResult> {
        self.start_statement(statement, &ParameterValues::default(), RunMode::MATERIALIZE)
            .and_then(StatementRun::into_materialized)
    }

    /// Starts one parsed statement (DuckDB's `PendingStatementInternal`): statements the
    /// connection runs itself complete right away; a query's physical plan runs to
    /// completion or, in [`RunMode::Pending`], is left to the caller to execute.
    ///
    /// Binding, planning, optimizing, executing and dropping a statement recurse along its
    /// tree: a statement deeper than the caller's stack holds runs on a segment of the
    /// caller's stack that holds it ([`Connection::on_statement_stack`]).
    pub(crate) fn start_statement(
        &mut self,
        statement: SqlStatement,
        values: &ParameterValues,
        mode: RunMode,
    ) -> Result<StatementRun> {
        let mut depth = statement.depth;
        // `EXECUTE` binds the prepared statement again.
        if let roastedduck_ast::SqlStatementKind::Execute(execute) = &statement.kind
            && let Some(prepared) = self.prepared_statements.get(&execute.name)
        {
            depth = depth.max(prepared.unbound_statement.depth);
        }
        self.on_statement_stack(depth, mode, |connection, mode| {
            connection.start_statement_here(statement, values, mode)
        })
    }

    /// Runs `start`, which binds and runs a statement as deep as `depth`, where the caller's
    /// stack continues if it holds the statement
    /// ([`roastedduck_ast::StatementDepth::stack_size`]), else on a segment of the caller's
    /// stack that does ([`Connection::on_stack`]).
    pub(crate) fn on_statement_stack<T>(
        &mut self,
        depth: roastedduck_ast::StatementDepth,
        mode: RunMode,
        start: impl FnOnce(&mut Self, RunMode) -> Result<T>,
    ) -> Result<T> {
        self.on_stack(depth.stack_size(), |connection| start(connection, mode))
    }

    /// Runs `rest`, the work after binding a statement into `plan` (optimizing it, planning
    /// it physically, starting its executor), where the stack continues if it holds what
    /// the plan's measure asks for ([`roastedduck_planner::PlanDepth::stack_size`]), else on a
    /// segment of this thread's stack that does ([`Connection::on_stack`]). Binding expands
    /// views, macros, CTEs and subqueries that the parser's measure
    /// ([`Connection::on_statement_stack`]) cannot see, and grows the stack itself where it
    /// recurses; the plan it produced is measured here.
    pub(crate) fn on_plan_stack<T>(
        &mut self,
        mut plan: LogicalOperator,
        mode: RunMode,
        rest: impl FnOnce(&mut Self, LogicalOperator, RunMode) -> Result<T>,
    ) -> Result<T> {
        let needed = roastedduck_planner::PlanDepth::of(&mut plan).stack_size();
        self.on_stack(needed, |connection| rest(connection, plan, mode))
    }

    /// Runs `work`, a step of starting a statement that needs `needed` bytes of stack, where
    /// the stack continues if that much is left, else on a new segment of this thread's
    /// stack ([`roastedduck_common::stack::grow_to`]): reserved, committed as used, and
    /// unmapped when the step returns. The statement stays on the caller's thread with its
    /// thread-local state and runs as it would anywhere: a pending or streaming plan stays
    /// pending. Its executor keeps the most any step asked for
    /// ([`Connection::statement_stack`]), and every later step of the plan, on this thread
    /// or a worker, runs on that much stack again: each task, each chunk a client fetches,
    /// finishing the plan and dropping it ([`PlanExecution`]).
    fn on_stack<T>(&mut self, needed: usize, work: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let previous = self.statement_stack;
        self.statement_stack = previous.max(needed);
        let result = roastedduck_common::stack::grow_to(needed, || work(self));
        self.statement_stack = previous;
        result
    }

    fn start_statement_here(
        &mut self,
        statement: SqlStatement,
        values: &ParameterValues,
        mode: RunMode,
    ) -> Result<StatementRun> {
        // `SubmitStatementInternal`: a statement run directly may use named parameters the
        // user variables of their names fill (`$name`); any other parameter needs a value.
        if !statement.named_param_map.is_empty()
            && !matches!(statement.kind, roastedduck_ast::SqlStatementKind::Prepare(_))
        {
            let variables = &self.user_variables;
            roastedduck_planner::verify_parameters_with_variables(
                values,
                &statement.named_param_map,
                |name| variables.get(name).is_some(),
            )?;
        }
        if let roastedduck_ast::SqlStatementKind::CopyDatabase(copy) = &statement.kind {
            return self.copy_database(copy).map(StatementRun::Done);
        }
        if let roastedduck_ast::SqlStatementKind::Load(info) = &statement.kind {
            // PhysicalLoad runs inside ExecutorTask in DuckDB, whose error catch
            // rebuilds the exception metadata before the client receives it.
            if matches!(
                info.load_type,
                roastedduck_ast::LoadType::CreateRepository | roastedduck_ast::LoadType::DropRepository
            ) {
                let creates = info.load_type == roastedduck_ast::LoadType::CreateRepository;
                let (names, types) = if creates {
                    (
                        vec![
                            "repository_name".into(),
                            "prefix".into(),
                            "key_fingerprints".into(),
                        ],
                        roastedduck_planner::load_types(info),
                    )
                } else {
                    (vec!["Success".into()], vec![LogicalType::BOOLEAN])
                };
                let result = self
                    .run_repository_statement(info, names, types)
                    .map_err(Error::caught)?;
                return Ok(StatementRun::Done(result.with_return_type(if creates {
                    roastedduck_planner::StatementReturnType::QueryResult
                } else {
                    roastedduck_planner::StatementReturnType::Nothing
                })));
            }
            self.run_load(info).map_err(Error::caught)?;
            // `Binder::Bind(LoadStatement &)`: the statement returns nothing.
            return Ok(StatementRun::Done(
                MaterializedResult::new(vec!["Success".into()], vec![LogicalType::BOOLEAN], Vec::new())
                    .with_return_type(roastedduck_planner::StatementReturnType::Nothing),
            ));
        }
        // `VACUUM tbl` compacts the table's indexes (`PhysicalVacuum::Finalize`).
        let vacuum_table = match &statement.kind {
            roastedduck_ast::SqlStatementKind::Vacuum(info) if info.has_table => info
                .table_ref
                .as_deref()
                .and_then(|table_ref| match &table_ref.kind {
                    roastedduck_ast::TableRefKind::BaseTable(base) => Some((**base).clone()),
                    _ => None,
                }),
            _ => None,
        };
        if vacuum_table.is_none() {
            return self.start_planned(statement, values, mode);
        }
        // The connection finishes these statements itself once their plan ran.
        let result = self.run_planned(statement)?;
        if let Some(base) = vacuum_table {
            let transaction = self.transactions.current();
            let client = self.client_context(transaction);
            let found = client.get_entry(
                base.catalog_name().clone(),
                &base.schema_name(),
                roastedduck_catalog::CatalogType::Table,
                base.table_name().clone(),
                true,
            )?;
            if let Some(found) = found
                && let roastedduck_catalog::EntryKind::Table(table) = &found.entry.kind
                && let Some(storage) = &table.storage
            {
                storage.vacuum_indexes()?;
            }
        }
        Ok(StatementRun::Done(result))
    }

    /// The values of a `PRAGMA`'s parameters, bound and evaluated as constants
    /// (`Binder::BindPragma`).
    fn bind_pragma_parameters(
        &mut self,
        statement: SqlStatement,
    ) -> Result<roastedduck_planner::BoundPragmaInfo> {
        let roastedduck_ast::SqlStatementKind::Pragma(mut pragma) = statement.kind else {
            return Err(Error::internal("expected a PRAGMA"));
        };
        // PRAGMA expansion binds before ordinary statement startup, so it must
        // publish the current settings before catalog lookup can autoload.
        self.function_client
            .set_settings(self.settings_snapshot());
        let transaction = self.transactions.current();
        let planner = Planner::new(self.client_context(transaction));
        planner.bind_pragma(&mut pragma)
    }

    /// Records that the transaction uses `database` (`MetaTransaction::UseDatabase`).
    fn use_database(&self, database: &Arc<AttachedDatabase>) -> Result<()> {
        self.used_databases.use_database(database)
    }

    /// The database `name` finds in the current transaction, which then uses it
    /// (`DatabaseManager::GetDatabase(context, name)`): the one the statement was bound
    /// to, even if another connection detached it since.
    fn transaction_database(&self, name: impl AsRef<[u8]>) -> Option<Arc<AttachedDatabase>> {
        self.database.instance().databases.get_used(
            name,
            &self.used_databases,
            self.settings.planner.replaying_wal,
        )
    }

    /// The reason a database the transaction used was invalidated, if one was.
    fn invalidated_used_database(&self) -> Option<roastedduck_common::ByteString> {
        self.used_databases.invalidated()
    }

    /// Lets go of the databases the finished transaction used; one detached meanwhile is
    /// closed now that no transaction uses it (`MetaTransaction::Finalize`).
    fn release_databases(&mut self) -> Result<()> {
        let used = self.used_databases.take();
        // Only a database detached meanwhile closes here; the setting is read for it alone.
        let instance = self.database.instance();
        let checkpoint = used
            .iter()
            .any(|database| !instance.databases.is_attached(database))
            && self.checkpoint_on_detach();
        let mut result = Ok(());
        for database in used {
            if let Err(error) = AttachedDatabase::close_if_last_reference(database, checkpoint)
                && result.is_ok()
            {
                result = Err(error);
            }
        }
        // A detached database whose last other reference was a passing one (a lookup that
        // overlapped the detach) closes now, as DuckDB's last reference closes it.
        instance.databases.close_detached();
        result
    }

    /// Whether closing a detached database checkpoints it (`InvokeCloseIfLastReference`):
    /// `checkpoint_on_detach` ENABLED or DISABLED decides, DEFAULT defers to
    /// `checkpoint_on_shutdown`.
    fn checkpoint_on_detach(&self) -> bool {
        let setting = self
            .current_setting("checkpoint_on_detach")
            .ok()
            .and_then(|value| value.to_varchar().ok());
        match setting.as_deref() {
            Some(value) if value.eq_ignore_ascii_case("ENABLED") => true,
            Some(value) if value.eq_ignore_ascii_case("DISABLED") => false,
            _ => self.database.instance().checkpoint_on_shutdown(),
        }
    }

    /// Ends the explicit transaction's attaches: kept on commit, detached again when the
    /// transaction rolled back (`RollbackState` of `ATTACHED_DATABASE`).
    fn finish_transaction_attaches(&mut self, rolled_back: bool) {
        let attaches = std::mem::take(&mut self.transaction_attaches);
        if !rolled_back {
            return;
        }
        let instance = self.database.instance();
        let checkpoint = self.checkpoint_on_detach();
        let mut teardowns = Vec::new();
        for attached in attaches {
            let was_current = instance
                .databases
                .get(attached.name())
                .is_some_and(|current| Arc::ptr_eq(&current, &attached));
            instance
                .databases
                .detach_if_current(&attached, checkpoint);
            if was_current && let Some(deleter) = attached.extract_deleter() {
                teardowns.push(deleter);
            }
        }
        // The rollback of an attach tears down the resource it owned, best-effort, once the
        // rollback is done and the attachment closed (`AddPendingTeardown`,
        // `DrainPendingTeardowns`).
        for deleter in teardowns {
            deleter.try_delete();
        }
    }

    /// `PhysicalAttach::GetDataInternal`. `ATTACH TO NEW TEMPORARY EXTERNAL RESOURCE`
    /// provisions a resource the attachment owns: DETACH tears it down. `ATTACH TO EXTERNAL
    /// RESOURCE <name>` borrows a registered one: DETACH leaves it for DESTROY.
    fn run_attach(&mut self, info: &roastedduck_ast::AttachInfo, purpose: AttachPurpose) -> Result<()> {
        let Some(external) = info.external_resource.as_deref() else {
            if let Some(attached) = self.attach_database(info)? {
                self.warn_if_ducklake_metadata(info, &attached)?;
            }
            return Ok(());
        };
        let mut info = info.clone();
        let instance = &self.database.instance;
        let (launched, owner, borrowed) = if external.reference_name.is_empty() {
            // The scoped resource is anonymous; its log entries are labelled with the
            // database it backs, unless that has no name anybody gave it.
            let resource_name = match purpose {
                AttachPurpose::Statement => String::from_utf8_lossy(info.name.as_bytes()).into_owned(),
                AttachPurpose::Connect => String::new(),
            };
            let params: Vec<(roastedduck_common::ByteString, Value)> = external
                .params
                .iter()
                .map(|(key, value)| (key.as_str().into(), value.clone()))
                .collect();
            let launched = crate::external_resources::provision(
                &self.database,
                &self.function_client,
                &external.provider,
                &params,
                &resource_name,
                &Value::null(LogicalType::SQLNULL),
            )?;
            (
                launched,
                Some((external.provider.clone(), resource_name)),
                String::new(),
            )
        } else {
            let Some(resource) = instance.external_resources.lookup(&external.reference_name) else {
                return Err(Error::invalid_input(format!(
                    "no external resource named \"{}\" is registered",
                    external.reference_name
                )));
            };
            // The current endpoint, resolved from the registered handle; no deleter.
            let launched = crate::external_resources::provision(
                &self.database,
                &self.function_client,
                &resource.type_name,
                &[],
                &resource.name,
                &resource.handle,
            )?;
            (launched, None, resource.name)
        };
        let deleter = owner.map(|(resource_type, resource_name)| {
            crate::external_resources::ResourceDeleter::new(
                &self.database,
                launched.deleter_function.clone(),
                launched.deleter_payload.clone(),
                resource_type,
                resource_name,
            )
        });
        // Applying the resource, its options and the attach itself can all fail with the
        // resource provisioned and nothing owning it: one guard covers them all.
        let attached = crate::external_resources::apply_launched_resource(&launched, &mut info)
            .and_then(|()| self.attach_database(&info));
        match attached {
            Ok(Some(attached)) => {
                attached.set_external_resource(crate::attached::AttachmentResource { deleter, borrowed });
                // A warning raised as an error must not reap an owned resource.
                self.warn_if_ducklake_metadata(&info, &attached)
            }
            // IF NOT EXISTS found the name taken.
            Ok(None) => Ok(()),
            Err(error) => {
                // A resource this statement provisioned is reaped; a borrowed one never is.
                if let Some(deleter) = deleter {
                    deleter.try_delete();
                }
                Err(error)
            }
        }
    }

    /// Inspect committed entries only. A lookup in the current transaction
    /// would prevent DETACH inside a transaction that just attached this file.
    fn warn_if_ducklake_metadata(
        &self,
        info: &roastedduck_ast::AttachInfo,
        attached: &AttachedDatabase,
    ) -> Result<()> {
        let catalog = &attached.catalog;
        let path = info.path.as_bytes();
        if catalog.backend().is_some()
            || catalog.attach_info().is_some_and(|options| options.hidden)
            || crate::attached::extension_prefix(path).is_some()
            || info.options.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case(b"type") && value.as_bytes().is_some_and(|ty| !ty.is_empty())
            })
        {
            return Ok(());
        }
        let Some(schema) = catalog.schemas().get_committed_existing(catalog.default_schema()) else {
            return Ok(());
        };
        if let Some(table) = schema
            .as_schema()
            .and_then(|s| s.tables.get_committed_existing("ducklake_metadata"))
            && table.catalog_type() == roastedduck_catalog::CatalogType::Table
            && table.name() == "ducklake_metadata"
        {
            self.log_warning(roastedduck_common::byte_format!(
                "\"{path}\" is a DuckLake metadata catalog, attached as a DuckDB database: only the DuckLake \
                 metadata tables are visible. Use \"ATTACH 'ducklake:{path}'\" to attach the DuckLake, or \
                 \"(TYPE duckdb)\" to attach the metadata catalog without this warning."
            ))?;
        }
        Ok(())
    }

    /// The attach of `PhysicalAttach` (`DatabaseManager::AttachDatabase`): `None` when IF NOT
    /// EXISTS found the name taken.
    fn attach_database(
        &mut self,
        info: &roastedduck_ast::AttachInfo,
    ) -> Result<Option<Arc<AttachedDatabase>>> {
        // `FinalizeAttach`: a replaced attachment's resource is torn down best-effort once the
        // replacement is in effect.
        let replaced = (info.on_conflict == roastedduck_ast::OnCreateConflict::ReplaceOnConflict)
            .then(|| self.database.instance.databases.get(&info.name))
            .flatten();
        let attached = self.attach_database_inner(info)?;
        if let Some(replaced) = replaced
            && attached
                .as_ref()
                .is_some_and(|attached| !Arc::ptr_eq(&replaced, attached))
        {
            let deleter = replaced.extract_deleter();
            // `MetaTransaction::DetachDatabase`: the name now finds the new database.
            self.used_databases.detach(replaced.name());
            // `detached_db.reset()`: the replaced database closes, if this was its last
            // reference, before its resource is torn down.
            drop(replaced);
            self.database.instance.databases.close_detached();
            if let Some(deleter) = deleter {
                deleter.try_delete();
            }
        }
        if let Some(attached) = &attached {
            self.used_databases.use_database(attached)?;
        }
        Ok(attached)
    }

    fn attach_database_inner(
        &mut self,
        info: &roastedduck_ast::AttachInfo,
    ) -> Result<Option<Arc<AttachedDatabase>>> {
        let options = AttachOptions::from_info(info, crate::AccessMode::Automatic)?;
        // `PhysicalAttach::GetDataInternal`: a `type:` prefix names the type when
        // the TYPE option does not; `DatabaseManager::GetDatabaseType` treats
        // `duckdb` as no type, checks the file's magic bytes without one (data
        // files are attached as views on them) and loads the extension of any
        // other type, whose storage roastedduck does not have.
        let mut path = info.path.as_bytes();
        let mut db_type = options.db_type.clone();
        if db_type.is_none()
            && let Some(prefix) = crate::attached::extension_prefix(path)
        {
            db_type = Some(prefix.to_ascii_lowercase().into());
            path = &path[prefix.len() + 1..];
        }
        let duckdb_type = db_type.as_deref() == Some(b"duckdb".as_slice());
        if let Some(db_type) = db_type.filter(|db_type| db_type != "duckdb") {
            if db_type == "arn" {
                self.database.load_extension(StaticExtension::Aws.name())?;
            }
            if let Some(storage) = crate::aws::StorageType::of(&db_type)
                && self.database.instance.is_loaded(StaticExtension::Aws)
            {
                return self.attach_with_aws(storage, info, path, &options);
            }
            self.load_storage_extension(&db_type)?;
            if db_type.eq_ignore_ascii_case(b"postgres") || db_type.eq_ignore_ascii_case(b"postgres_scanner")
            {
                if self.current_setting("enable_external_access")?.as_bool() == Some(false) {
                    return Err(Error::new(
                        ErrorKind::Permission,
                        "Attaching Postgres databases is disabled through configuration",
                    ));
                }
                let config = crate::postgres::attach::AttachConfig::parse(info)?;
                let instance = &self.database.instance;
                let transaction = self.transactions.current();
                let find_secret = |name: &str| -> Result<Option<crate::secrets::KeyValueSecret>> {
                    let find = |storage| instance.secrets.get_secret_by_name(name, storage, &transaction);
                    let secret = match find(None)? {
                        Some(secret) => Some(secret),
                        None => find(Some("local_file"))?,
                    };
                    Ok(secret.map(|entry| entry.secret))
                };
                let secret = if config.secret.is_empty() {
                    find_secret("__default_postgres")?
                } else {
                    let secret = find_secret(&config.secret)?.ok_or_else(|| {
                        Error::binder(format!("Secret with name \"{}\" not found", config.secret))
                    })?;
                    Some(secret)
                };
                let attached = instance.databases.attach_postgres(
                    info,
                    path,
                    &options,
                    &config,
                    secret.as_ref(),
                    find_secret,
                    instance,
                    &self.function_client,
                )?;
                if let Some(attached) = &attached
                    && !self.transactions.is_auto_commit()
                {
                    self.transaction_attaches.push(Arc::clone(attached));
                }
                return Ok(attached);
            }
            if db_type.eq_ignore_ascii_case(b"quack") {
                let transaction = self.transactions.current();
                let context = self.client_context(transaction);
                let attached = crate::quack::attach(&context, info, path, &options)?;
                if let Some(attached) = &attached
                    && !self.transactions.is_auto_commit()
                {
                    self.transaction_attaches.push(Arc::clone(attached));
                }
                return Ok(attached);
            }
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Unrecognized storage type \"{db_type}\""
            )));
        }
        let is_open_file = |path: &[u8]| {
            use roastedduck_function::file_system;
            if path.is_empty() || path == b":memory:" {
                return Ok(false);
            }
            crate::attached::is_open_file(&if file_system::is_remote_file(path) {
                file_system::canonicalize_path_bytes(path)
            } else {
                file_system::canonicalize_local_path_bytes(path)
            })
        };
        // A name that is taken is all that `IF NOT EXISTS` needs to know: the file is not read.
        let exists = info.on_conflict == roastedduck_ast::OnCreateConflict::IgnoreOnConflict
            && self.database.instance.databases.get(&info.name).is_some();
        let attached = if !duckdb_type && !exists && is_open_file(path)? {
            self.database
                .attach_open_file(&info.name, path, &options, info.on_conflict)?
        } else {
            self.database
                .attach(&info.name, path, &options, info.on_conflict)?
        };
        if let Some(attached) = &attached
            && !self.transactions.is_auto_commit()
        {
            self.transaction_attaches.push(Arc::clone(attached));
        }
        Ok(attached)
    }

    /// `PhysicalExternalResource::GetDataInternal`: CREATE / REGISTER record a resource under
    /// its name; DESTROY tears it down, forgets it and then detaches the attachments that
    /// borrowed it (`DetachResourceBorrowers`), best-effort: DETACH refuses a connection's
    /// default database, and DESTROY goes through anyway.
    fn run_external_resource(
        &mut self,
        data: &roastedduck_planner::operator::BoundExternalResource,
    ) -> Result<()> {
        use roastedduck_ast::ExternalResourceOperation;
        match data.operation {
            ExternalResourceOperation::Create | ExternalResourceOperation::Register => {
                crate::external_resources::register_statement(&self.database, &self.function_client, data)
            }
            ExternalResourceOperation::Destroy => {
                let name =
                    crate::external_resources::destroy_statement(&self.database, data.name.as_bytes())?;
                let borrowers: Vec<_> = self
                    .database
                    .instance
                    .databases
                    .all()
                    .into_iter()
                    .filter(|database| database.borrowed_resource_name() == name)
                    .map(|database| database.name())
                    .collect();
                for borrower in borrowers {
                    let _ = self.detach(&roastedduck_ast::DetachInfo {
                        name: borrower.as_ref().into(),
                        if_not_found: roastedduck_ast::OnEntryNotFound::ReturnNull,
                    });
                }
                Ok(())
            }
        }
    }

    /// `QualifyTableCallback` in this connection's search path, in a transaction of its own.
    pub(crate) fn qualify_table_callback(&mut self, name: &str) -> Result<Option<String>> {
        self.query("BEGIN TRANSACTION")?;
        let transaction = self.transactions.current();
        let context = self.client_context(transaction);
        let qualified = crate::external_resources::qualify_table_callback(&context, name);
        drop(context);
        self.query("COMMIT")?;
        qualified
    }

    /// `DETACH name` (`DatabaseManager::DetachDatabase`).
    fn detach(&mut self, info: &roastedduck_ast::DetachInfo) -> Result<()> {
        // A transaction may detach a database it has work on (2.0.1's `PhysicalDetach` no
        // longer refuses it): it keeps the database until it ends.
        if self.default_catalog().eq_ignore_ascii_case(&info.name) {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Cannot detach database \"{}\" because it is the default database. Select a different database \
                 using `USE` to allow detaching this database",
                info.name
            )));
        }
        let instance = self.database.instance();
        // `ExtractDeleter`: the resource the attachment owns is torn down last, as it runs SQL;
        // the detach itself is complete either way. No reference to the database is kept
        // across the detach: the last one closes it, and that checkpoint's error is the
        // DETACH's (`InvokeCloseIfLastReference`).
        let deleter = instance
            .databases
            .get(&info.name)
            .and_then(|database| database.extract_deleter());
        match instance.databases.detach(&info.name, self.checkpoint_on_detach()) {
            Some(result) => {
                // `MetaTransaction::DetachDatabase`: the transaction keeps a database it uses
                // until it ends, but the name no longer finds it.
                self.used_databases.detach(&info.name);
                result?;
                match deleter {
                    Some(deleter) => deleter.delete(),
                    None => Ok(()),
                }
            }
            None if info.if_not_found == roastedduck_ast::OnEntryNotFound::ReturnNull => Ok(()),
            None => Err(Error::binder(roastedduck_common::byte_format!(
                "Failed to detach database with name \"{}\": database not found",
                info.name
            ))),
        }
    }

    /// `SET schema` / `SET search_path` (`CatalogSearchPath::Set`): every entry must name
    /// an existing schema; a single name may be a database (its default schema).
    fn set_search_path(&mut self, name: impl AsRef<[u8]>, value: &roastedduck_types::Value) -> Result<()> {
        let name = name.as_ref();
        let set_schema = name.eq_ignore_ascii_case(b"schema");
        let set_name = if set_schema {
            "SET schema"
        } else {
            "SET search_path"
        };
        let text = value.to_varchar_bytes()?;
        let entries = parse_search_path(&text, set_schema)?;
        self.apply_search_path(entries, set_schema, set_name)
    }

    fn apply_search_path(
        &mut self,
        entries: Vec<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>,
        set_schema: bool,
        set_name: &str,
    ) -> Result<()> {
        let instance = self.database.instance();
        let transaction = self.transactions.current();
        // The catalog of another system reads its schemas for the statement of a client.
        let _context = self.client_context(Arc::clone(&transaction));
        let mut resolved = Vec::with_capacity(entries.len());
        let mut set_paths = Vec::with_capacity(entries.len());
        // `GetDefault().catalog`: the catalog of the first entry set before.
        let previous_default = self
            .search_path_set
            .first()
            .map(|(catalog, _)| catalog.clone())
            .unwrap_or_default();
        // An entry without a catalog keeps the catalog it was resolved in unless the new
        // default catalog resolves it the same way (`CatalogSearchPath::Set`): the default
        // database for the first entry or when the first has no catalog, else the catalog the
        // first entry was set with (`new_paths[0]`, already replaced by its resolved form).
        let current_default = self.default_catalog();
        let set_catalog_for = |first: Option<&roastedduck_common::ByteString>,
                               resolved_catalog: &[u8]|
         -> roastedduck_common::ByteString {
            let default_catalog: &[u8] = match first {
                Some(first) if !first.is_empty() => first,
                _ => &current_default,
            };
            if !resolved_catalog.eq_ignore_ascii_case(b"system")
                && (!previous_default.is_empty() || !resolved_catalog.eq_ignore_ascii_case(default_catalog))
            {
                roastedduck_common::ByteString::from(resolved_catalog)
            } else {
                previous_default.clone()
            }
        };
        for (catalog, schema) in entries {
            // `CatalogSearchEntry::ToString`.
            let display = search_entry_display(&catalog, &schema);
            let not_found = || {
                Error::catalog(roastedduck_common::byte_format!(
                    "{set_name}: No catalog + schema named \"{display}\" found."
                ))
            };
            // A first part that names no database is the first schema of the path; a nested
            // path is looked up in the default catalog of its first schema
            // (`CatalogSearchPath::Set`).
            let is_database = |name: &[u8]| {
                instance.databases.get(name).is_some()
                    || name.eq_ignore_ascii_case(roastedduck_catalog::TEMP_CATALOG.as_bytes())
                    || name.eq_ignore_ascii_case(b"system")
            };
            let (catalog, schema) = if !catalog.is_empty() && !is_database(&catalog) {
                let mut path = vec![catalog];
                path.extend(schema.path());
                (
                    roastedduck_common::ByteString::new(),
                    roastedduck_ast::SchemaKey::from_path(&path),
                )
            } else {
                (catalog, schema)
            };
            if schema.is_nested() {
                // Without a catalog, the path starts in the catalog of the search path entry
                // naming its first schema (`GetDefaultCatalog`), else the default database.
                let lookup_catalog = if catalog.is_empty() {
                    let root = schema.root();
                    self.search_path
                        .iter()
                        .find(|(path_catalog, path_schema)| {
                            !path_catalog.eq_ignore_ascii_case(roastedduck_catalog::TEMP_CATALOG)
                                && path_schema.is_named(&root)
                        })
                        .map_or_else(|| self.default_catalog(), |(path_catalog, _)| path_catalog.clone())
                } else {
                    catalog.clone()
                };
                let database = instance.databases.get(&lookup_catalog).ok_or_else(not_found)?;
                let path = database
                    .catalog
                    .lookup_schema_path(&self.function_client, &transaction, &schema)
                    .map_err(|error| match error.kind() {
                        ErrorKind::Catalog => not_found(),
                        _ => error,
                    })?;
                let names: Vec<_> = path.iter().map(|schema| schema.name().clone()).collect();
                let key = roastedduck_ast::SchemaKey::from_path(&names);
                let database_name: roastedduck_common::ByteString = (&*database.name()).into();
                let set_catalog = if catalog.is_empty() {
                    set_catalog_for(set_paths.first().map(|(catalog, _)| catalog), &database_name)
                } else {
                    catalog
                };
                resolved.push((database_name, key));
                set_paths.push((set_catalog, schema));
                continue;
            }
            if catalog.is_empty() {
                // `GetDefaultCatalog(schema)`: the catalog of the search path entry naming the
                // schema, else the default database.
                let default = self
                    .search_path
                    .iter()
                    .find(|(path_catalog, path_schema)| {
                        !path_catalog.eq_ignore_ascii_case(roastedduck_catalog::TEMP_CATALOG)
                            && path_schema.eq_ignore_ascii_case(&schema)
                    })
                    .map_or_else(|| self.default_catalog(), |(path_catalog, _)| path_catalog.clone());
                let found = match instance.databases.get(&default) {
                    Some(database) => database
                        .catalog
                        .lookup_schema(&self.function_client, &transaction, &schema)?
                        .map(|found| (roastedduck_common::ByteString::from(&*database.name()), found)),
                    None => None,
                };
                // `Catalog::GetSchema` without a catalog also finds the system schemas.
                let found = found.or_else(|| {
                    let found = instance.system_catalog.schema(&transaction, &schema)?;
                    Some(("system".into(), found))
                });
                if let Some((database, found)) = found {
                    let set_catalog = set_catalog_for(set_paths.first().map(|(catalog, _)| catalog), &database);
                    resolved.push((database, roastedduck_ast::SchemaKey::new(found.name())));
                    set_paths.push((set_catalog, schema));
                    continue;
                }
                // The name of no schema may be that of a catalog, which means its default schema.
                let name = schema.leaf();
                if schema.is_named(roastedduck_catalog::TEMP_CATALOG) || schema.is_named("system") {
                    resolved.push((name.to_ascii_lowercase(), roastedduck_ast::SchemaKey::main()));
                    set_paths.push((name, roastedduck_ast::SchemaKey::main()));
                    continue;
                }
                let database = instance.databases.get(&name).ok_or_else(not_found)?;
                let main = database
                    .catalog
                    .lookup_schema(
                        &self.function_client,
                        &transaction,
                        &roastedduck_ast::SchemaKey::new(database.catalog.default_schema()),
                    )?
                    .ok_or_else(not_found)?;
                let main = roastedduck_ast::SchemaKey::new(main.name());
                resolved.push(((&*database.name()).into(), main.clone()));
                set_paths.push((name, main));
                continue;
            }
            let database = instance.databases.get(&catalog).ok_or_else(not_found)?;
            let found = database
                .catalog
                .lookup_schema(&self.function_client, &transaction, &schema)?
                .ok_or_else(not_found)?;
            resolved.push((
                (&*database.name()).into(),
                roastedduck_ast::SchemaKey::new(found.name()),
            ));
            set_paths.push((catalog, schema));
        }
        // `new_paths[0].GetCatalog()`: the catalog the first entry was set with, which keeps
        // the user catalog for a system schema (`SET schema = 'pg_catalog'`).
        if set_schema
            && let Some((catalog, _)) = set_paths.first()
            && (catalog.eq_ignore_ascii_case("temp") || catalog.eq_ignore_ascii_case("system"))
        {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "{set_name} cannot be set to internal schema \"{catalog}\""
            )));
        }
        self.search_path = resolved;
        self.search_path_set = set_paths;
        Ok(())
    }

    /// The configuration functions see while the next statement runs. It is built again
    /// only when one of its inputs changed: the connection's settings (which it shares
    /// until they change), its session options, search path and extension session values,
    /// or a global option the connection has not applied yet. What the database configures
    /// for every connection is read when asked ([`crate::settings::SettingsSnapshot`]).
    fn settings_snapshot(&self) -> Arc<crate::settings::SettingsSnapshot> {
        let global_version = self
            .database
            .instance
            .global_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .version;
        let mut cache = self.snapshot_cache.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(cached) = cache.as_ref()
            && cached.is_current(self, global_version)
        {
            return Arc::clone(&cached.snapshot);
        }
        let snapshot = Arc::new(self.build_settings_snapshot());
        *cache = Some(CachedSnapshot {
            settings: self.settings.share(),
            global_version,
            synced_version: self.synced_globals.version,
            local_overrides: self.local_overrides.clone(),
            search_path: self.search_path.clone(),
            search_path_set: self.search_path_set.clone(),
            extension_session: extension_session_values(&self.extension_session),
            snapshot: Arc::clone(&snapshot),
        });
        snapshot
    }

    /// [`Connection::settings_snapshot`], built.
    fn build_settings_snapshot(&self) -> crate::settings::SettingsSnapshot {
        // Read-only client APIs also observe global changes without first running
        // a statement that synchronizes the connection's planner settings.
        let mut settings = self.settings.share();
        let globals = self
            .database
            .instance
            .global_settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if globals.version != self.synced_globals.version {
            let settings = Arc::make_mut(&mut settings);
            for (name, value) in &globals.values {
                if !self.local_overrides.contains(name) {
                    match value {
                        Some(value) => {
                            let _ = settings.set(name, value);
                        }
                        None => {
                            let _ = settings.reset(name);
                        }
                    }
                }
            }
        }
        drop(globals);
        // `CatalogSearchEntry::ListToString` of the set paths.
        let quoted = |part: &[u8]| {
            if part.iter().any(|byte| b".,\"".contains(byte)) {
                let mut output = roastedduck_common::ByteString::from(b"\"");
                for &byte in part {
                    if byte == b'"' {
                        output.push(byte);
                    }
                    output.push(byte);
                }
                output.push(b'"');
                output
            } else {
                part.into()
            }
        };
        // `CatalogSearchEntry::ToString`: the catalog and each schema of the path.
        let paths: Vec<_> = self
            .search_path_set
            .iter()
            .map(|(catalog, schema)| {
                let mut parts = Vec::new();
                if !catalog.is_empty() {
                    parts.push(quoted(catalog));
                }
                for component in schema.path() {
                    parts.push(quoted(&component));
                }
                roastedduck_common::ByteString::join(&parts, b".")
            })
            .collect();
        let search_path = roastedduck_common::ByteString::join(&paths, b",");
        // `CatalogSearchEntry::GetSchemaName`: a nested schema by its path.
        let schema = self.search_path.first().map_or_else(
            || roastedduck_catalog::DEFAULT_SCHEMA.into(),
            |(_, schema)| schema.display(),
        );
        crate::settings::SettingsSnapshot {
            instance: Arc::downgrade(&self.database.instance),
            settings,
            search_path,
            schema,
            session_options: self.local_overrides.iter().copied().collect(),
            extension_session: extension_session_values(&self.extension_session),
        }
    }

    /// The name of the default database of this connection.
    fn default_catalog(&self) -> roastedduck_common::ByteString {
        match (self.search_path.first(), self.search_path_set.first()) {
            // A system schema (`pg_catalog`, `information_schema`) set without a catalog keeps
            // the catalog it was set in, else the default database (`GetDefault().GetCatalog()`
            // of `CatalogSearchPath::Set`, which stores the set catalog with the schema).
            (Some((resolved, _)), Some((set, _)))
                if resolved.eq_ignore_ascii_case(b"system") && !set.eq_ignore_ascii_case(b"system") =>
            {
                if set.is_empty() {
                    self.database.instance().default_database_name()
                } else {
                    set.clone()
                }
            }
            (Some((catalog, _)), _) => catalog.clone(),
            (None, _) => self.database.instance().default_database_name(),
        }
    }

    fn run_planned(&mut self, statement: SqlStatement) -> Result<MaterializedResult> {
        self.start_planned(statement, &ParameterValues::default(), RunMode::MATERIALIZE)
            .and_then(StatementRun::into_materialized)
    }

    /// Binds and plans `statement` (`CreatePreparedStatementInternal`) and starts its plan.
    fn start_planned(
        &mut self,
        statement: SqlStatement,
        values: &ParameterValues,
        mode: RunMode,
    ) -> Result<StatementRun> {
        let statement_type = statement.kind.statement_type();
        let transaction = self.transactions.current();
        let planner = Planner::new(self.client_context(transaction));
        // `CreatePreparedStatementInternal`: binding is all the planner does here.
        let planner_timer = profiling::start_timer(metric::PLANNER_TOTAL_TIME);
        let binding_timer = profiling::start_timer(metric::PLANNER_BINDING_TIME);
        let planned = crate::postgres::clear_cache::plan(self.database.instance(), statement, |statement| {
            planner.create_plan_with_values(statement, prepared_statement::bound_values(values))
        });
        drop((binding_timer, planner_timer));
        let planned = planned?;
        if self.transactions.is_invalidated() && planned.properties.requires_valid_transaction {
            return Err(TransactionContext::aborted_error());
        }
        // `SubmitStatementInternal`: the parameters were verified before binding; the
        // user variables they read are bound into the plan.
        if planned.properties.parameter_count > 0 && !planned.properties.bound_all_parameters {
            return Err(Error::invalid_input("Not all parameters were bound"));
        }
        let PlannedStatement {
            plan,
            names,
            types,
            properties,
            parameters,
            ..
        } = planned;
        let plan = match plan {
            Some(plan) if properties.bound_all_parameters => plan,
            _ => return Err(Error::invalid_input("Not all parameters were bound")),
        };
        self.verify_bound_parameters(values, &parameters, &properties)?;
        self.on_plan_stack(plan, mode, |connection, plan, mode| {
            connection.start_bound_plan(plan, names, types, &properties, statement_type, mode)
        })
    }

    /// `PreparedStatementData::Bind`: the values stand for the parameters of the statement's own
    /// text. One that a replacement scan's text brought along has none, and stays in the plan
    /// as a parameter unless a value of its name made it a constant.
    fn verify_bound_parameters(
        &self,
        values: &ParameterValues,
        unbound: &CaseInsensitiveMap<roastedduck_planner::expression::SharedParameterData, roastedduck_common::ByteString>,
        properties: &roastedduck_planner::StatementProperties,
    ) -> Result<()> {
        if unbound.is_empty() {
            return if values.is_empty() {
                Ok(())
            } else {
                properties.check_parameter_count(values.len())
            };
        }
        let mut expected = CaseInsensitiveMap::<u64, roastedduck_common::ByteString>::default();
        for (position, (name, _)) in (0..).zip(unbound.iter_keys()) {
            expected.insert(name.clone(), position);
        }
        let variables = &self.user_variables;
        roastedduck_planner::verify_parameters_with_variables(values, &expected, |name| variables.get(name).is_some())
    }

    /// Starts the bound plan of a statement (`PendingPreparedStatementInternal`): the
    /// databases it writes join the transaction, and the result streams only if the
    /// statement as written (`statement_type`) streams as the caller asks
    /// ([`Streaming::streams`]).
    pub(crate) fn start_bound_plan(
        &mut self,
        plan: LogicalOperator,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
        properties: &roastedduck_planner::StatementProperties,
        statement_type: roastedduck_ast::StatementType,
        mode: RunMode,
    ) -> Result<StatementRun> {
        let writes = self.register_modifications(&plan, &properties.modified_databases, statement_type)?;
        let mode = match mode {
            RunMode::Pending { stream, memory_type } => RunMode::Pending {
                stream: if stream.streams(statement_type, properties.return_type, writes) {
                    stream
                } else {
                    Streaming::Off
                },
                memory_type,
            },
            RunMode::Materialize(_)
                if self.result_collector.is_some()
                    && properties.return_type == roastedduck_planner::StatementReturnType::QueryResult =>
            {
                RunMode::Collect
            }
            RunMode::Materialize(_) | RunMode::Collect => mode,
        };
        Ok(self
            .start_plan(plan, names, types, mode)?
            .with_statement(properties.return_type, writes))
    }

    /// The statements a statement was rewritten into (DuckDB's `UnpackMultiStatement`):
    /// outside a transaction, several statements without a SELECT run in one transaction
    /// that a failure rolls back. The result is the last statement's.
    /// `Catalog::AutoloadExtensionByConfigName` for `SET` and `RESET`: the setting of a
    /// bundled extension that is not loaded yet loads it, when known extensions may be
    /// autoloaded. Other names keep their unrecognized-setting error.
    fn autoload_setting_extension(&self, name: &[u8]) -> Result<()> {
        use roastedduck_function::extension_entries::{
            EXTENSION_SETTINGS, can_autoload_extension, find_extension,
        };
        if crate::settings::canonical_option(name).is_some()
            || self.database.instance().extension_option(name).is_some()
        {
            return Ok(());
        }
        let Some(extension) = find_extension(name, EXTENSION_SETTINGS)
            .filter(|extension| can_autoload_extension(extension))
            .and_then(StaticExtension::from_name)
        else {
            return Ok(());
        };
        let autoload = self
            .current_setting("autoload_known_extensions")
            .ok()
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if !autoload {
            return Ok(());
        }
        self.database.instance().load_static_extension(extension)?;
        if self.database.instance().extension_option(name).is_none() {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Extension parameter {name} was not found after autoloading"
            )));
        }
        Ok(())
    }

    /// Records which database the statement writes to in the transaction and rejects
    /// writes to read-only databases (`MetaTransaction::ModifyDatabase` and the check in
    /// `ClientContext::CreatePreparedStatementInternal`). Returns whether the statement
    /// writes to any database (`!StatementProperties::IsReadOnly`).
    fn register_modifications(
        &mut self,
        plan: &LogicalOperator,
        function_modified: &[roastedduck_common::ByteString],
        statement_type: roastedduck_ast::StatementType,
    ) -> Result<bool> {
        let instance = self.database.instance();
        // DuckDB walks its `modified_databases` map, which lists the latest registration
        // first: the databases functions write to come before the statement's own target,
        // which its bind registered earlier.
        let mut modified: Vec<roastedduck_common::ByteString> =
            function_modified.iter().rev().cloned().collect();
        collect_modified_databases(
            plan,
            instance,
            &self.used_databases,
            &self.default_catalog(),
            &mut modified,
        );
        // The databases the statement reads or writes join the transaction
        // (`MetaTransaction::GetTransaction`), unless they were invalidated. Binding found
        // them already: a database another connection detached since stays the one the
        // statement writes through.
        let mut used = modified.clone();
        collect_read_databases(plan, &mut used);
        for name in &used {
            if let Some(database) = self.transaction_database(name) {
                database.check_valid()?;
                self.used_databases.start(&database)?;
            }
        }
        if modified.is_empty() {
            return Ok(false);
        }
        let transaction = self.transactions.current();
        for name in modified {
            if name.eq_ignore_ascii_case("system") || name.eq_ignore_ascii_case("temp") {
                continue;
            }
            if self.transactions.is_read_only() {
                return Err(Error::new_bytes(
                    ErrorKind::Transaction,
                    roastedduck_common::byte_format!(
                        "Cannot write to database \"{name}\" - transaction is launched in read-only mode"
                    ),
                ));
            }
            let Some(database) = self.transaction_database(&name) else {
                continue;
            };
            // The replay of a read-only database's WAL applies its ALTERs in memory, as
            // DuckDB's replay alters the catalog directly.
            if database.read_only && !self.settings.planner.replaying_wal {
                let ty = statement_type.name();
                return Err(Error::invalid_input(roastedduck_common::byte_format!(
                    "Cannot execute statement of type \"{}\" on database \"{}\" which is attached in read-only mode!",
                    ty.strip_suffix("_STATEMENT").unwrap_or(ty),
                    database.name()
                )));
            }
            transaction.modify_database(
                database.name(),
                database.catalog.wal(),
                database.catalog.locks(),
                needs_checkpoint_lock(plan),
                needs_vacuum_lock(plan),
            )?;
        }
        Ok(true)
    }

    /// Runs a bound plan to completion (see [`Connection::start_plan`]).
    fn run_plan(
        &mut self,
        plan: LogicalOperator,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
    ) -> Result<MaterializedResult> {
        self.start_plan(plan, names, types, RunMode::MATERIALIZE)
            .and_then(StatementRun::into_materialized)
    }

    /// Starts a bound plan: statements that act on the connection are executed here
    /// (DuckDB's `PhysicalTransaction`, `PhysicalSet`, `PhysicalPrepare`, ...); queries go
    /// through the physical planner and executor.
    fn start_plan(
        &mut self,
        mut plan: LogicalOperator,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
        mode: RunMode,
    ) -> Result<StatementRun> {
        let nothing =
            || MaterializedResult::new(vec!["Success".into()], vec![LogicalType::BOOLEAN], Vec::new());
        if let LogicalKind::Set { name, scope, .. } | LogicalKind::Reset { name, scope } = &plan.kind
            && *scope != SetScope::Variable
        {
            self.settings.check_lock(name)?;
            self.autoload_setting_extension(name.as_bytes())?;
        }
        // `PhysicalSet` / `PhysicalReset`: `DBConfig::CheckLock`, then the checks of options
        // that cannot change while the database runs.
        match &plan.kind {
            LogicalKind::Set { name, value, scope } if *scope != SetScope::Variable => {
                self.settings.check_lock(name)?;
                Settings::check_session_scope(name, *scope)?;
                Settings::check_scope(name, *scope, false)?;
                Settings::check_running_set(name, value)?;
            }
            LogicalKind::Reset { name, scope } if *scope != SetScope::Variable => {
                self.settings.check_lock(name)?;
                Settings::check_session_scope(name, *scope)?;
                Settings::check_scope(name, *scope, true)?;
                Settings::check_running_reset(name)?;
            }
            _ => {}
        }
        // Statements the connection runs itself are profiled as their physical operator
        // under the result collector.
        let operator_type = match &plan.kind {
            LogicalKind::Transaction { .. } => Some("TRANSACTION"),
            LogicalKind::Connect(_) => Some("CONNECT"),
            LogicalKind::Disconnect => Some("DISCONNECT"),
            LogicalKind::Attach(_) => Some("ATTACH"),
            LogicalKind::ExternalResource(_) => Some("EXTERNAL_RESOURCE"),
            LogicalKind::Detach(_) => Some("DETACH"),
            LogicalKind::Load(_) => Some("LOAD"),
            LogicalKind::UpdateExtensions(_) => Some("UPDATE_EXTENSIONS"),
            LogicalKind::Set {
                scope: SetScope::Variable,
                ..
            } => None,
            LogicalKind::Set { .. } => Some("SET"),
            LogicalKind::Reset { .. } => Some("RESET"),
            LogicalKind::Prepare { .. } => Some("PREPARE"),
            LogicalKind::Deallocate { .. } => Some("DROP"),
            LogicalKind::CreateSecret(_) => Some("CREATE_SECRET"),
            LogicalKind::Drop(info) if info.catalog_type == roastedduck_ast::CatalogType::SecretEntry => {
                Some("DROP")
            }
            LogicalKind::Pragma { .. } => Some("PRAGMA"),
            _ => None,
        };
        if let Some(operator_type) = operator_type {
            self.profiler
                .initialize_statement(&self.settings.profiler, operator_type);
        }
        match &plan.kind {
            LogicalKind::Transaction { info } => {
                match info.transaction_type {
                    TransactionType::BeginTransaction => {
                        let policy = self.resolve_invalidation_policy(info.invalidation_policy);
                        self.transactions.begin_with_options(
                            info.modifier == roastedduck_ast::TransactionModifierType::TransactionReadOnly,
                            policy,
                            info.auto_rollback,
                        )?;
                        // `immediate_transaction_mode` starts the transaction in every valid
                        // database right away.
                        if roastedduck_function::SettingsSource::current_setting(
                            &*self.settings_snapshot(),
                            "immediate_transaction_mode",
                        )
                        .ok()
                        .and_then(|value| value.as_bool())
                            == Some(true)
                        {
                            let transaction = self.transactions.current();
                            for database in self.database.instance().databases.all() {
                                if database.validity.invalidated().is_none() && !database.is_loading() {
                                    transaction.snapshot(database.catalog.locks().database);
                                    self.used_databases.start(&database)?;
                                }
                            }
                        }
                    }
                    TransactionType::Commit => {
                        // A transaction that used an invalidated database is rolled back
                        // (`MetaTransaction::Commit`), as is an aborted one.
                        if let Some(message) = self.invalidated_used_database() {
                            self.transactions.rollback()?;
                            self.finish_transaction_attaches(true);
                            return Err(Error::new_bytes(ErrorKind::Io, message));
                        }
                        let rolls_back = self.transactions.is_invalidated();
                        let mut checkpoint = None;
                        if !rolls_back && self.transactions.has_current() {
                            let current = self.transactions.current();
                            let changes = CommittedChanges::of(&current);
                            checkpoint = self.commit_checkpoint(changes.as_ref());
                            self.explicit_commit =
                                changes.map(|changes| changes.after_checkpoint(checkpoint.is_some()));
                        }
                        let result = self.transactions.commit(checkpoint);
                        self.finish_transaction_attaches(rolls_back || result.is_err());
                        result?;
                    }
                    TransactionType::Rollback => {
                        self.transactions.rollback()?;
                        self.finish_transaction_attaches(true);
                        if let Some(message) = self.invalidated_used_database() {
                            return Err(Error::new_bytes(ErrorKind::Io, message));
                        }
                    }
                    TransactionType::Invalid => {
                        return Err(Error::not_implemented("Unrecognized transaction type!"));
                    }
                }
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Connect(info) => {
                self.run_connect(info)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Disconnect => {
                self.run_disconnect()?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Attach(info) => {
                self.run_attach(info, AttachPurpose::Statement)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::ExternalResource(data) => {
                self.run_external_resource(data)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Detach(info) => {
                self.detach(info)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Load(info) => {
                self.run_load(info).map_err(Error::caught)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::UpdateExtensions(info) => {
                let config =
                    crate::extensions::ExtensionConfig::from_settings(|name| self.current_setting(name).ok());
                let allow_mismatch = self
                    .current_setting("allow_extensions_metadata_mismatch")?
                    .default_cast_as(&LogicalType::BOOLEAN)?
                    .as_bool()
                    .unwrap_or(false);
                let rows =
                    crate::extensions::update_extensions(info, &config, &self.database, allow_mismatch)?;
                let mut chunks = Vec::new();
                for batch in rows.chunks(roastedduck_types::STANDARD_VECTOR_SIZE) {
                    let mut chunk = roastedduck_types::DataChunk::with_types(&types, batch.len());
                    for (row, values) in batch.iter().enumerate() {
                        for (column, value) in values.iter().enumerate() {
                            chunk.column_mut(column).set_value(row, value)?;
                        }
                    }
                    chunk.set_len(batch.len());
                    chunks.push(chunk);
                }
                return Ok(StatementRun::Done(MaterializedResult::new(names, types, chunks)));
            }
            LogicalKind::AlterDatabase(info) => {
                self.database.instance().alter_database(info)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Set {
                name,
                scope: SetScope::Variable,
                ..
            } => {
                // `SET VARIABLE`: the value comes from running the child query
                // (DuckDB's `PhysicalSetVariable`).
                let name = name.clone();
                let child = plan
                    .children
                    .pop()
                    .ok_or_else(|| Error::internal("SET VARIABLE without a value plan"))?;
                let types = child.types.clone();
                let result = self.run_plan(
                    child,
                    vec![roastedduck_common::ByteString::new(); types.len()],
                    types,
                )?;
                match result.row_count() {
                    0 => {}
                    1 => {
                        self.user_variables.insert(&name, result.value(0, 0));
                    }
                    _ => {
                        return Err(Error::invalid_input(
                            "PhysicalSetVariable can only handle a single value",
                        ));
                    }
                }
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Reset {
                name,
                scope: SetScope::Variable,
            } => {
                self.user_variables.remove(name);
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Set { name, value, .. } if is_search_path_setting(name) => {
                self.set_search_path(name, value)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Reset { name, .. } if is_search_path_setting(name) => {
                self.search_path.clear();
                self.search_path_set.clear();
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Set { name, value, scope }
                if crate::settings::canonical_option(name).is_none()
                    && self.database.instance().extension_option(name).is_some() =>
            {
                let (name, value, scope) = (name.clone(), value.clone(), *scope);
                self.set_extension_variable(&name, &value, scope)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Reset { name, scope }
                if crate::settings::canonical_option(name).is_none()
                    && self.database.instance().extension_option(name).is_some() =>
            {
                let (name, scope) = (name.clone(), *scope);
                self.reset_extension_variable(&name, scope)?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Set { name, .. } | LogicalKind::Reset { name, .. }
                if crate::settings::canonical_option(name).is_none()
                    && !is_extension_setting(name)
                    && !self.database.instance().extension_option_values().is_empty() =>
            {
                // `Catalog::UnrecognizedConfigurationError` suggests the extensions' options too.
                let extension_names: Vec<String> = self
                    .database
                    .instance()
                    .extension_option_values()
                    .into_iter()
                    .map(|(option, _)| option.name)
                    .collect();
                return Err(crate::settings::unrecognized_with(name, &extension_names, |_| {
                    false
                }));
            }
            LogicalKind::Set { name, value, scope } => {
                let native_name = name;
                let name = self.settings.resolve_option(native_name)?;
                self.check_extension_repository_directory(name)?;
                // `PhysicalSet::SetVariable`: the value is cast to the option's type before
                // any callback sees it.
                let value = &crate::settings::cast_input(name, value)?;
                self.database.check_provider_switch(name, Some(value))?;
                if is_secret_setting(name) {
                    self.database.instance().secrets.set_option(name, Some(value))?;
                }
                if is_threads_setting(name) {
                    self.database.instance().set_threads(Some(value))?;
                }
                if name.eq_ignore_ascii_case("log_query_path") {
                    self.set_log_query_path(Some(value))?;
                }
                if name.eq_ignore_ascii_case("disabled_filesystems") {
                    let list = value.to_varchar()?;
                    self.database
                        .instance()
                        .set_disabled_file_systems(&list.split(',').map(str::trim).collect::<Vec<_>>())?;
                }
                if name.eq_ignore_ascii_case("current_transaction_invalidation_policy") {
                    let text = value.to_varchar()?;
                    let policy = roastedduck_ast::TransactionInvalidationPolicy::from_name(&text)
                        .ok_or_else(|| {
                            crate::settings::enum_value_error(
                                &text,
                                "TransactionInvalidationPolicy",
                                &[
                                    "STANDARD_POLICY",
                                    "SYNTACTIC_ERRORS_DO_NOT_INVALIDATE",
                                    "ALL_ERRORS_INVALIDATE_TRANSACTION",
                                ],
                            )
                        })?;
                    let policy = self.resolve_invalidation_policy(policy);
                    self.transactions.set_invalidation_policy(policy);
                }
                self.database.instance().set_buffer_setting(name, Some(value))?;
                if name == "logging_storage" {
                    // `LoggingStorage::SetGlobal`: the storage used so far gets the warning.
                    self.log_warning("the logging_storage setting is deprecated: use logging_sink instead")?;
                }
                if crate::logging::is_logging_setting(name) {
                    crate::logging::apply_setting(&self.database.instance().log_manager, name, Some(value))?;
                }
                if name.eq_ignore_ascii_case("active_grammar_extensions") {
                    let registered = self.database.client_extensions().lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .iter().any(|(name, _)| name == "shell");
                    crate::settings::validate_grammars(value, registered)?;
                }
                if name.eq_ignore_ascii_case("default_collation") {
                    self.settings.extension_collations = self.database.instance().extension_collations();
                }
                let external_access = roastedduck_function::file_system::external_access_enabled();
                if self.keeps_session_value(name, *scope) {
                    // A global value does not replace the session's own (`Settings::Get`
                    // reads the session first): it is checked, and published below.
                    let mut checked = (*self.settings).clone();
                    checked.set(name, value)?;
                    for warning in checked.pending_warnings {
                        self.log_warning(&warning)?;
                    }
                } else {
                    let mut changed = (*self.settings).clone();
                    changed.set(name, value)?;
                    // With `warnings_as_errors` the option keeps its value.
                    for warning in std::mem::take(&mut changed.pending_warnings) {
                        self.log_warning(&warning)?;
                    }
                    *self.settings = changed;
                }
                let (option, set_value, set_scope) = (name, value.clone(), *scope);
                self.record_setting(option, Some(&set_value), set_scope);
                if option == "enable_external_access" {
                    self.allow_open_paths(external_access)?;
                }
                if let Some(warning) = crate::settings::deprecation_warning(name) {
                    self.log_warning(&warning)?;
                }
                if is_checkpoint_threshold(name) {
                    self.database.instance().set_checkpoint_threshold(value)?;
                }
                if is_force_compression(name) {
                    self.database.instance().set_force_compression(Some(value))?;
                }
                self.database
                    .instance()
                    .set_checkpoint_setting(name, Some(value))?;
                self.database
                    .instance()
                    .set_optimistic_write_setting(name, Some(value))?;
                self.database
                    .instance()
                    .set_variant_shredding_setting(name, Some(value))?;
                self.database
                    .instance()
                    .set_disabled_compression_methods(name, Some(value))?;
                self.database
                    .instance()
                    .set_wal_autocheckpoint_entries(name, Some(value))?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Reset { name, scope } => {
                let native_name = name;
                let name = self.settings.resolve_option(native_name)?;
                self.check_extension_repository_directory(name)?;
                self.database.check_provider_switch(name, None)?;
                if name.eq_ignore_ascii_case("current_transaction_invalidation_policy") {
                    let policy = self
                        .resolve_invalidation_policy(roastedduck_ast::TransactionInvalidationPolicy::StandardPolicy);
                    self.transactions.set_invalidation_policy(policy);
                }
                if is_secret_setting(name) {
                    self.database.instance().secrets.set_option(name, None)?;
                }
                if crate::logging::is_logging_setting(name) {
                    crate::logging::apply_setting(&self.database.instance().log_manager, name, None)?;
                }
                if name.eq_ignore_ascii_case("disabled_filesystems") {
                    self.database.instance().set_disabled_file_systems(&[])?;
                }
                if self.keeps_session_value(name, *scope) {
                    // `PhysicalReset`: a global reset leaves the session's own value.
                    (*self.settings).clone().reset(name)?;
                } else {
                    self.settings.reset(name)?;
                }
                if name.eq_ignore_ascii_case("log_query_path") {
                    self.set_log_query_path(None)?;
                }
                if is_threads_setting(name) {
                    self.database.instance().set_threads(None)?;
                }
                self.database.instance().set_buffer_setting(name, None)?;
                let (option, reset_scope) = (name, *scope);
                self.record_setting(option, None, reset_scope);
                if is_force_compression(name) {
                    self.database.instance().set_force_compression(None)?;
                }
                self.database.instance().set_checkpoint_setting(name, None)?;
                self.database
                    .instance()
                    .set_optimistic_write_setting(name, None)?;
                self.database
                    .instance()
                    .set_variant_shredding_setting(name, None)?;
                self.database
                    .instance()
                    .set_disabled_compression_methods(name, None)?;
                self.database
                    .instance()
                    .set_wal_autocheckpoint_entries(name, None)?;
                if is_checkpoint_threshold(name) {
                    self.database
                        .instance()
                        .checkpoint_wal_size
                        .store(DEFAULT_CHECKPOINT_WAL_SIZE, std::sync::atomic::Ordering::Relaxed);
                }
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Prepare { name, prepared } => {
                let mut prepared = Arc::clone(prepared);
                self.prepare_nested_statement(Arc::make_mut(&mut prepared))?;
                self.prepared_statements.insert(name.clone(), prepared);
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Deallocate { name } => {
                self.prepared_statements.remove(name);
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::CreateSecret(input) => {
                let autoload = self
                    .function_client
                    .settings()
                    .and_then(|settings| settings.current_setting("autoload_known_extensions").ok())
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false);
                if autoload {
                    for extension in crate::secrets::autoload_extensions(input).into_iter().flatten() {
                        if roastedduck_function::extension_entries::can_autoload_extension(extension) {
                            self.database.load_extension(extension)?;
                        }
                    }
                }
                // `PhysicalCreateSecret`: one row with `true`.
                self.database
                    .instance()
                    .secrets
                    .create_secret(input, &self.transactions.current())?;
                let column = roastedduck_types::Vector::constant(&roastedduck_types::Value::boolean(true))?;
                return Ok(StatementRun::Done(MaterializedResult::new(
                    names,
                    types,
                    vec![roastedduck_types::DataChunk::new(vec![column], 1)],
                )));
            }
            LogicalKind::Drop(info) if info.catalog_type == roastedduck_ast::CatalogType::SecretEntry => {
                let (persist_type, storage) = match info.extra_drop_info.as_deref() {
                    Some(roastedduck_ast::ExtraDropInfo::Secret(extra)) => {
                        (extra.persist_mode, extra.secret_storage.clone())
                    }
                    Some(roastedduck_ast::ExtraDropInfo::Trigger(_)) | None => (
                        roastedduck_ast::SecretPersistType::Default,
                        roastedduck_common::ByteString::new(),
                    ),
                };
                self.database.instance().secrets.drop_secret(
                    &info.name,
                    info.if_not_found,
                    persist_type,
                    &storage,
                    &self.transactions.current(),
                )?;
                return Ok(StatementRun::Done(nothing()));
            }
            LogicalKind::Pragma { name, parameters } => {
                let lower = name.to_ascii_lowercase();
                if lower == "hnsw_compact_index" {
                    let transaction = self.transactions.current();
                    let client = self.client_context(transaction);
                    crate::vss::execute_compact(&client, parameters)?;
                    return Ok(StatementRun::Done(nothing()));
                }
                if lower == "add_parquet_key" {
                    // `ParquetCrypto::AddKey` (`PragmaCall` with two VARCHAR arguments).
                    let [key_name, key] = parameters.as_slice() else {
                        return Err(Error::binder(roastedduck_common::byte_format!(
                            "No function matches the given name and argument types '{name}({})'. You might need to add explicit type casts.",
                            parameters
                                .iter()
                                .map(|parameter| parameter.logical_type().to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )));
                    };
                    if key_name.is_null() || key.is_null() {
                        return Err(Error::invalid_input(
                            "add_parquet_key: key name and key cannot be NULL",
                        ));
                    }
                    roastedduck_parquet::crypto::add_key(
                        &self.database.instance().object_cache,
                        &key_name.to_varchar()?,
                        &key.to_varchar()?,
                    )?;
                    return Ok(StatementRun::Done(nothing()));
                }
                // `PragmaEnableForceParallelism` / `PragmaDisableForceParallelism`.
                if lower == "verify_parallelism" || lower == "disable_verify_parallelism" {
                    self.settings.check_lock("verify_parallelism")?;
                    self.settings.verify_parallelism = lower == "verify_parallelism";
                    return Ok(StatementRun::Done(nothing()));
                }
                // `WarnDeprecatedPragma`: pragmas that no longer do anything.
                if matches!(
                    lower.as_bytes(),
                    b"enable_verification"
                        | b"disable_verification"
                        | b"enable_object_cache"
                        | b"disable_object_cache"
                ) {
                    self.log_warning(&format!(
                        "The '{}' pragma no longer has any effect; it is deprecated and will be removed in a \
                         future release.",
                        String::from_utf8_lossy(&lower)
                    ))?;
                    return Ok(StatementRun::Done(nothing()));
                }
                if lower == "disable_profiling" || lower == "disable_profile" {
                    self.settings.check_lock("enable_profiling")?;
                    self.settings.profiler.disable();
                }
                if lower == "disable_checkpoint_on_shutdown" || lower == "enable_checkpoint_on_shutdown" {
                    self.settings.check_lock("checkpoint_on_shutdown")?;
                    self.database.instance().shutdown_checkpoint_disabled.store(
                        lower.starts_with(b"disable"),
                        std::sync::atomic::Ordering::Relaxed,
                    );
                }
                // `PragmaForceCheckpoint`: checkpoints are written even when the WAL is
                // empty, from now on.
                if lower == "force_checkpoint" {
                    self.settings.check_lock("force_checkpoint")?;
                    self.database
                        .instance()
                        .set_checkpoint_setting("force_checkpoint", Some(&roastedduck_types::Value::boolean(true)))?;
                }
                if NO_OP_PRAGMAS
                    .iter()
                    .any(|pragma| pragma.as_bytes() == lower.as_bytes())
                {
                    return Ok(StatementRun::Done(nothing()));
                }
                return Err(Error::not_implemented(roastedduck_common::byte_format!(
                    "PRAGMA {name}"
                )));
            }
            LogicalKind::Execute { .. } => {
                // The prepared statement was planned again with the values: run that plan.
                plan = plan
                    .children
                    .pop()
                    .ok_or_else(|| Error::internal("EXECUTE without a plan"))?;
            }
            _ => {}
        }
        // `PhysicalDrop`: dropping the current schema, or a schema it is nested in, resets the
        // schema to `main`.
        let dropped_schema = match &plan.kind {
            LogicalKind::Drop(info) if info.catalog_type == roastedduck_ast::CatalogType::SchemaEntry => {
                Some((info.catalog.clone(), info.schema.child(&info.name)))
            }
            _ => None,
        };
        let Some((catalog, schema)) = dropped_schema else {
            return self.start_execution(plan, names, types, mode);
        };
        let result = self.execute_plan(plan, names, types)?;
        {
            let (current_catalog, current_schema) = self
                .search_path
                .first()
                .cloned()
                .unwrap_or_else(|| (self.default_catalog(), roastedduck_ast::SchemaKey::main()));
            if catalog.eq_ignore_ascii_case(&current_catalog) && current_schema.is_within(&schema) {
                self.set_search_path(
                    "schema",
                    &roastedduck_types::Value::varchar(roastedduck_catalog::DEFAULT_SCHEMA),
                )?;
            }
        }
        Ok(StatementRun::Done(result))
    }

    /// Plans and runs a logical plan, collecting its result.
    fn execute_plan(
        &mut self,
        plan: LogicalOperator,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
    ) -> Result<MaterializedResult> {
        self.start_execution(plan, names, types, RunMode::MATERIALIZE)
            .and_then(StatementRun::into_materialized)
    }

    /// Optimizes a logical plan and starts it ([`Connection::start_optimized`]).
    fn start_execution(
        &mut self,
        plan: LogicalOperator,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
        mode: RunMode,
    ) -> Result<StatementRun> {
        if let Some(PlannerHook(hook)) = &self.planner_hook {
            hook();
        }
        let transaction = self.transactions.current();
        let client = self.client_context(transaction);
        let mut optimizer_config = self.settings.optimizer_config();
        // `Planner::Optimize`: `debug_disable_optimizer` disables the optimizer except for
        // EXPLAIN, whose output would change otherwise.
        if self.settings.flag("debug_disable_optimizer") && !matches!(plan.kind, LogicalKind::Explain { .. }) {
            optimizer_config.enabled = false;
        }
        let optimizer_timer = optimizer_config
            .enabled
            .then(|| profiling::start_timer(metric::OPTIMIZER_TOTAL_TIME));
        let optimized = Optimizer::new(Arc::clone(&client), optimizer_config.clone()).optimize(plan);
        drop(optimizer_timer);
        // The optimized plan can be deeper than the bound one.
        self.on_plan_stack(optimized?, mode, |connection, plan, mode| {
            connection.start_optimized(plan, names, types, mode, client, &optimizer_config)
        })
    }

    /// Plans an optimized plan physically and initializes its executor
    /// (`PendingPreparedStatementInternal`); in [`RunMode::Materialize`] the plan also runs
    /// to completion.
    fn start_optimized(
        &mut self,
        mut plan: LogicalOperator,
        names: Vec<roastedduck_common::ByteString>,
        types: Vec<LogicalType>,
        mode: RunMode,
        client: Arc<ClientContext>,
        optimizer_config: &OptimizerConfig,
    ) -> Result<StatementRun> {
        let optimizer_client = optimizer_config.enabled.then(|| Arc::clone(&client));
        let preserve_insertion_order = optimizer_config.preserve_insertion_order;
        // `Planner::Optimize` ends with `RenderSQLExplain`: `EXPLAIN (SQL)` exports the
        // optimized plan.
        roastedduck_planner::sql_export::render_sql_explain(&mut plan, &client)?;
        // `PhysicalPlanGenerator::Plan`: the operators' types are already resolved.
        let physical_planner_timer = profiling::start_timer(metric::PHYSICAL_PLANNER_TOTAL_TIME);
        drop(profiling::start_timer(metric::PHYSICAL_PLANNER_RESOLVE_TYPES));
        {
            let _timer = profiling::start_timer(metric::PHYSICAL_PLANNER_COLUMN_BINDING);
            ColumnBindingResolver::resolve(&mut plan)?;
        }
        seed_samples(&mut plan, &self.function_client);
        let context = PlanContext {
            transaction: self.transactions.current(),
            catalogs: self.resolved_catalogs(&self.default_catalog()),
            join_settings: self.settings.join_plan_settings(),
            explain_output: self.settings.explain_output(),
            query: self.function_client.query(),
            optimizer_client,
            threads: self.database.instance().env.threads(),
            preserve_insertion_order,
            index_scan: self.settings.index_scan_thresholds(),
            client: Arc::clone(&client),
            debug_verify_vector: self.settings.debug_verify_vector(),
        };
        let create_timer = profiling::start_timer(metric::PHYSICAL_PLANNER_CREATE_PLAN);
        let physical = create_physical_plan_with(plan, &context);
        drop((create_timer, physical_planner_timer));
        let roastedduck_execution::PhysicalPlan {
            root: physical,
            estimates,
            delim_joins,
        } = physical?;
        let env = Arc::clone(&self.database.instance().env);
        let streaming = mode.streams();
        let collector = (mode == RunMode::Collect)
            .then(|| self.result_collector.take())
            .flatten();
        let root: PhysicalRef = if let Some(collector) = &collector {
            let order = SinkOrder::of(physical.as_ref(), env.threads(), preserve_insertion_order);
            collector.collect(physical, &names, order)?
        } else if streaming {
            let buffer_size = usize::try_from(self.settings.streaming_buffer_size()).unwrap_or(usize::MAX);
            Arc::new(
                PhysicalResultCollector::streaming(physical, env.threads(), preserve_insertion_order, buffer_size)
                    .with_format(self.result_format.take()),
            )
        } else {
            Arc::new(
                PhysicalResultCollector::for_plan(physical, env.threads(), preserve_insertion_order)
                    .with_memory_type(mode.memory_type()),
            )
        };
        // `Executor::Initialize`; EXPLAIN ANALYZE and profiled queries record what every
        // operator did.
        let profiler =
            self.profiler
                .initialize(&self.settings.profiler, root.as_ref(), &estimates, &delim_joins);
        let stack = self.statement_stack;
        let operator_memory_limit = self
            .settings
            .assigned()
            .find(|(name, value)| *name == "operator_memory_limit" && !value.is_null())
            .map(|(_, value)| crate::settings::optional_memory_limit(&value.to_varchar()?))
            .transpose()?
            .flatten();
        let assigned_text = |option: &str| {
            self.settings
                .assigned()
                .find(|(name, _)| *name == option)
                .and_then(|(_, value)| value.as_str())
        };
        let progress_verification = assigned_text("debug_verify_progress")
            .filter(|mode| !mode.eq_ignore_ascii_case("none"))
            .map(|mode| {
                roastedduck_execution::ProgressVerification::new(
                    mode.eq_ignore_ascii_case("error"),
                    assigned_text("debug_verify_progress_ignore").unwrap_or_default(),
                )
            });
        let options = roastedduck_execution::QueryOptions {
            progress_verification,
            operator_memory_limit,
            profiler: profiler.clone(),
            preserve_insertion_order,
            client_interrupted: Some(self.client.interrupt_flag()),
            estimates,
            streaming_result: streaming,
            force_external: self.settings.force_external(),
            verify_parallelism: self.settings.verify_parallelism,
            force_fetch_row: self.settings.enabled("debug_force_fetch_row"),
            combine_small_chunks: !self.settings.turned_off("debug_enable_caching_operators"),
            stack,
            deadline: self.query_deadline,
            verification_casts: (self.settings.debug_verify_vector()
                == roastedduck_execution::operators::DebugVectorVerification::VariantVector)
                .then(|| self.casts()),
            debug_verify_vector: self.settings.debug_verify_vector(),
        };
        let execution = QueryExecution::new(root, env, &options)?;
        let run = PlanExecution::new(execution, names, types, profiler, streaming, stack)
            .with_context(client);
        match mode {
            RunMode::Collect if collector.is_some() => Self::finish_collected(run).map(StatementRun::Done),
            RunMode::Materialize(_) | RunMode::Collect => self.finish_execution(run).map(StatementRun::Done),
            RunMode::Pending { .. } => Ok(StatementRun::Executing(Box::new(run))),
        }
    }

    /// Runs a plan whose rows go to a [`ResultCollector`]; its result has none.
    fn finish_collected(run: PlanExecution) -> Result<MaterializedResult> {
        roastedduck_common::stack::grow_to(run.stack(), || {
            let (execution, names, types, return_type) = run.into_parts();
            drop(execution.finish()?);
            Ok(MaterializedResult::new(names, types, Vec::new()).with_return_type(return_type))
        })
    }

    /// Finishes an exhausted streaming executor, on the stack the plan needs.
    pub(crate) fn finish_stream(&mut self, run: PlanExecution) -> Result<MaterializedResult> {
        roastedduck_common::stack::grow_to(run.stack(), || {
            let (execution, _, _, _) = run.into_parts();
            drop(execution.finish()?);
            Ok(MaterializedResult::default())
        })
    }

    /// Runs the remaining tasks of a plan and collects its result
    /// (`ClientContext::ExecutePendingQueryInternal`), on the stack the plan needs.
    pub(crate) fn finish_execution(&mut self, run: PlanExecution) -> Result<MaterializedResult> {
        roastedduck_common::stack::grow_to(run.stack(), || {
            let (execution, names, types, return_type) = run.into_parts();
            let rows = PhysicalResultCollector::take_rows(&execution.finish()?)?;
            Ok(MaterializedResult::from_rows(names, types, rows).with_return_type(return_type))
        })
    }
}

/// Gives every unseeded sample a seed from the connection's random engine, children
/// first, as DuckDB's physical planner does (`CreatePlan(LogicalSample &)`).
fn seed_samples(plan: &mut LogicalOperator, client: &roastedduck_function::FunctionClient) {
    for child in &mut plan.children {
        seed_samples(child, client);
    }
    if let LogicalKind::Sample { sample_options } = &mut plan.kind
        && sample_options.seed.is_none()
    {
        sample_options.seed = Some(u64::from(client.random_engine().next_random_integer()));
    }
}

/// Whether `name` is `schema` or `search_path`, which set the catalog search path.
fn is_search_path_setting(name: impl AsRef<[u8]>) -> bool {
    let name = name.as_ref();
    name.eq_ignore_ascii_case(b"schema") || name.eq_ignore_ascii_case(b"search_path")
}

/// `CatalogSearchEntry::ParseList`: comma-separated `[catalog.][parents.]schema` entries
/// with double-quoted identifiers; a deeper entry keeps its schema path as a schema key.
fn parse_search_path(
    input: &[u8],
    single: bool,
) -> Result<Vec<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>> {
    let mut entries = Vec::new();
    let mut parts: Vec<roastedduck_common::ByteString> = Vec::new();
    let mut current = roastedduck_common::ByteString::new();
    let mut chars = input.iter().copied().peekable();
    let finish_part = |current: &mut roastedduck_common::ByteString| {
        if current.is_empty() {
            return Err(Error::parser("Unexpected dot - empty CatalogSearchEntry"));
        }
        Ok(std::mem::take(current))
    };
    let finish_entry = |parts: &mut Vec<roastedduck_common::ByteString>,
                        current: &mut roastedduck_common::ByteString,
                        entries: &mut Vec<(roastedduck_common::ByteString, roastedduck_ast::SchemaKey)>|
     -> Result<()> {
        parts.push(finish_part(current)?);
        let entry = match parts.len() {
            1 => (
                roastedduck_common::ByteString::new(),
                roastedduck_ast::SchemaKey::new(&parts[0]),
            ),
            // `FromSchemaPath`: the first part is the catalog, the rest the schema path.
            _ => (
                parts[0].clone(),
                roastedduck_ast::SchemaKey::from_path(&parts[1..]),
            ),
        };
        parts.clear();
        entries.push(entry);
        Ok(())
    };
    while let Some(c) = chars.next() {
        match c {
            b'"' => loop {
                match chars.next() {
                    Some(b'"') if chars.peek() == Some(&b'"') => {
                        chars.next();
                        current.push(b'"');
                    }
                    Some(b'"') => break,
                    Some(c) => current.push(c),
                    None => return Err(Error::parser("Unterminated quote in qualified name!")),
                }
            },
            b'.' => parts.push(finish_part(&mut current)?),
            b',' => {
                finish_entry(&mut parts, &mut current, &mut entries)?;
                if chars.peek().is_none() {
                    return Ok(entries);
                }
                if single {
                    return Err(Error::parser(roastedduck_common::byte_format!(
                        "Failed to convert entry \"{input}\" to CatalogSearchEntry - expected a single entry"
                    )));
                }
            }
            c => current.push(c),
        }
    }
    // ParseList accepts a completely empty path. Parse requires one entry.
    if single || !input.is_empty() {
        finish_entry(&mut parts, &mut current, &mut entries)?;
    }
    Ok(entries)
}

/// `CatalogSearchEntry::ToString`: the catalog and each schema of the path, quoted when
/// they hold a `.`, `,` or `"`.
fn search_entry_display(
    catalog: &[u8],
    schema: &roastedduck_ast::SchemaKey,
) -> roastedduck_common::ByteString {
    let quoted = |name: &[u8]| {
        if name.iter().any(|&byte| matches!(byte, b'.' | b',' | b'"')) {
            roastedduck_types::identifier::write_quoted_bytes(name, b'"')
        } else {
            roastedduck_common::ByteString::from(name)
        }
    };
    let mut parts = Vec::new();
    if !catalog.is_empty() {
        parts.push(quoted(catalog));
    }
    for component in schema.path() {
        parts.push(quoted(&component));
    }
    roastedduck_common::ByteString::join(&parts, ".")
}

/// The databases a plan writes to: the catalog of DDL statements and the database of
/// the table of DML statements.
/// `ErrorManager::InvalidatedDatabase`: the error of using an invalidated instance.
pub(crate) fn invalidated_database_error(message: &[u8]) -> Error {
    const BASE: &str = "Failed: database has been invalidated because of a previous fatal error. The database must \
                        be restarted prior to being used again.\n";
    if message.windows(BASE.len()).any(|part| part == BASE.as_bytes()) {
        return Error::new_bytes(ErrorKind::Fatal, message.to_owned());
    }
    Error::new_bytes(
        ErrorKind::Fatal,
        roastedduck_common::byte_format!("{BASE}Original error: \"{message}\""),
    )
}

/// The databases whose tables a plan scans.
fn collect_read_databases(plan: &LogicalOperator, out: &mut Vec<roastedduck_common::ByteString>) {
    if let LogicalKind::Get(get) = &plan.kind
        && get.table.is_some()
        && let Some((catalog, _)) = &get.table_schema
        && !catalog.is_empty()
        && !out.iter().any(|existing| existing.eq_ignore_ascii_case(catalog))
    {
        out.push(catalog.clone());
    }
    for child in &plan.children {
        collect_read_databases(child, out);
    }
}

/// The databases `plan` writes to; an empty catalog name (`CREATE SCHEMA` keeps the name
/// as written) is `default_catalog`.
fn collect_modified_databases(
    plan: &LogicalOperator,
    instance: &DatabaseInstance,
    used: &crate::attached::UsedDatabases,
    default_catalog: &[u8],
    out: &mut Vec<roastedduck_common::ByteString>,
) {
    let mut push = |name: &[u8]| {
        if !name.is_empty() && !out.iter().any(|existing| existing.eq_ignore_ascii_case(name)) {
            out.push(name.into());
        }
    };
    // The database whose catalog holds the table: one the transaction uses (the statement
    // was bound to it), else an attached one. A server's table is only known by its catalog.
    let table_database =
        |entry: &roastedduck_catalog::CatalogEntry,
         catalog: &roastedduck_common::ByteString|
         -> Option<roastedduck_common::ByteString> {
            let roastedduck_catalog::EntryKind::Table(table) = &entry.kind else {
                return None;
            };
            if table.backend.is_some() {
                return Some(catalog.clone());
            }
            let storage = table.storage.as_ref()?;
            match used.with_io(storage.io()) {
                Some(database) => Some((&*database.name()).into()),
                None => instance.databases.name_with_io(storage.io()),
            }
        };
    match &plan.kind {
        LogicalKind::Insert(insert) => {
            if let Some(name) = table_database(&insert.table, &insert.catalog) {
                push(&name);
            }
        }
        LogicalKind::Delete(delete) => {
            if let Some(name) = table_database(&delete.table, &delete.catalog) {
                push(&name);
            }
        }
        LogicalKind::Update(update) => {
            if let Some(name) = table_database(&update.table, &update.catalog) {
                push(&name);
            }
        }
        LogicalKind::MergeInto(merge) => {
            // Only UPDATE, DELETE and INSERT actions modify the table.
            let modifies = merge.actions.values().flatten().any(|action| {
                matches!(
                    action.action_type,
                    roastedduck_ast::MergeActionType::MergeUpdate
                        | roastedduck_ast::MergeActionType::MergeDelete
                        | roastedduck_ast::MergeActionType::MergeInsert
                )
            });
            if modifies && let Some(name) = table_database(&merge.table, &merge.catalog) {
                push(&name);
            }
        }
        LogicalKind::CreateTable(info) => push(&info.catalog),
        LogicalKind::Create { info, .. } if info.catalog.is_empty() => push(default_catalog),
        LogicalKind::Create { info, .. } => push(&info.catalog),
        LogicalKind::CreateIndex(index) => {
            if let Some(name) = table_database(&index.table, &index.info.catalog) {
                push(&name);
            }
        }
        LogicalKind::Alter(alter) => push(&alter.catalog),
        LogicalKind::Drop(info) => push(&info.catalog),
        LogicalKind::Get(get) => {
            if let Some(name) = table_function_modified_database(get) {
                push(&name);
            }
        }
        _ => {}
    }
    for child in &plan.children {
        collect_modified_databases(child, instance, used, default_catalog, out);
    }
}

/// The database a table function call writes to, as its bind registered it (DuckDB's
/// `RegisterDBModify`, e.g. by `dbgen`).
fn table_function_modified_database(
    get: &roastedduck_planner::operator::LogicalGet,
) -> Option<roastedduck_common::ByteString> {
    get.bind_data.as_deref()?.modified_database()
}

/// Whether a plan updates table data or changes the catalog, which keeps checkpoints from
/// replacing the table data until the transaction ends (DuckDB's `SetModifications`);
/// inserts and deletes do not.
fn needs_checkpoint_lock(plan: &LogicalOperator) -> bool {
    let own = match &plan.kind {
        LogicalKind::Update(_)
        | LogicalKind::CreateTable(_)
        | LogicalKind::Create { .. }
        | LogicalKind::CreateIndex(_)
        | LogicalKind::Alter(_)
        | LogicalKind::Drop(_) => true,
        // A table function that writes creates catalog entries (`CREATE_CATALOG_ENTRY`).
        LogicalKind::Get(get) => table_function_modified_database(get).is_some(),
        LogicalKind::MergeInto(merge) => merge
            .actions
            .values()
            .flatten()
            .any(|action| action.action_type == roastedduck_ast::MergeActionType::MergeUpdate),
        _ => false,
    };
    own || plan.children.iter().any(needs_checkpoint_lock)
}

/// Whether a plan inserts or deletes rows, which holds the vacuum lock shared
/// (`DuckTransaction::SetModifications` with `InsertData` / `DeleteData`).
fn needs_vacuum_lock(plan: &LogicalOperator) -> bool {
    let own = match &plan.kind {
        LogicalKind::Insert(_) | LogicalKind::Delete(_) => true,
        LogicalKind::MergeInto(merge) => merge.actions.values().flatten().any(|action| {
            matches!(
                action.action_type,
                roastedduck_ast::MergeActionType::MergeInsert | roastedduck_ast::MergeActionType::MergeDelete
            )
        }),
        _ => false,
    };
    own || plan.children.iter().any(needs_vacuum_lock)
}

/// Pragmas without a result that only tune testing or profiling behaviour.
const NO_OP_PRAGMAS: &[&str] = &[
    "disable_profiling",
    "disable_profile",
    "enable_object_cache",
    "disable_object_cache",
    "enable_checkpoint_on_shutdown",
    "disable_checkpoint_on_shutdown",
    // Nothing to checkpoint while databases live in memory.
    "checkpoint",
    "force_checkpoint",
];

/// Whether an error aborts an explicit transaction (DuckDB's
/// `Exception::InvalidatesTransaction`).
const fn invalidates_transaction(kind: ErrorKind) -> bool {
    !matches!(
        kind,
        ErrorKind::Binder
            | ErrorKind::Catalog
            | ErrorKind::Connection
            | ErrorKind::ParameterNotAllowed
            | ErrorKind::Parser
            | ErrorKind::Permission
            | ErrorKind::ResourceInUse
    )
}
