//! What the binder needs from the running connection (the parts of DuckDB's
//! `ClientContext` the planner uses): catalog access in a transaction, settings, casts,
//! prepared statements and constant folding.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use roastedduck_ast::{OrderByNullType, OrderType, SchemaKey};
use roastedduck_catalog::{Catalog, CatalogEntry, CatalogType, DEFAULT_SCHEMA, TEMP_CATALOG, Transaction};
use roastedduck_common::string_util::similarity_rating;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_types::{LogicalType, Value};

use crate::expression::Expression;
use crate::prepared::PreparedStatementData;

type QualifiedEntryName = (ByteString, SchemaKey, ByteString);

/// Evaluates foldable expressions at bind time (DuckDB's `ExpressionExecutor::EvaluateScalar`,
/// which lives in the execution layer above the planner).
pub trait ExpressionEvaluator: Send + Sync + fmt::Debug {
    /// The value of a foldable expression.
    fn evaluate_scalar(&self, expression: &Expression) -> Result<Value>;
}

/// The settings the binder reads (DuckDB's `ClientConfig`/`DBConfig` options).
#[derive(Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one flag per boolean setting, like DuckDB's options"
)]
pub struct PlannerConfig {
    /// `default_order`: the direction of `ORDER BY x` without `ASC`/`DESC`.
    pub default_order: OrderType,
    /// `default_null_order`.
    pub default_null_order: DefaultNullOrder,
    /// `max_expression_depth`.
    pub max_expression_depth: u64,
    /// `order_by_non_integer_literal`: allow `ORDER BY 'a'`.
    pub order_by_non_integer_literal: bool,
    /// `catalog_error_max_schemas`.
    pub catalog_error_max_schemas: usize,
    /// `scalar_subquery_error_on_multiple_rows`: scalar subqueries returning several rows
    /// raise an error (instead of returning one of them).
    pub scalar_subquery_error_on_multiple_rows: bool,
    /// `default_collation`: the collation of VARCHAR values without one, lowercase.
    pub default_collation: String,
    /// `pivot_filter_threshold`: up to this many pivot columns, PIVOT uses filtered
    /// aggregates instead of the LIST-based plan.
    pub pivot_filter_threshold: u64,
    /// `pivot_limit`: the maximum number of pivot columns.
    pub pivot_limit: u64,
    /// `enable_view_dependencies`: views depend on the entries they reference.
    pub enable_view_dependencies: bool,
    /// `enable_macro_dependencies`: macros depend on the entries they reference.
    pub enable_macro_dependencies: bool,
    /// `allow_unredacted_secrets`: `duckdb_secrets(redact := false)` may show secrets.
    pub allow_unredacted_secrets: bool,
    /// Whether RIGHT joins are planned as LEFT joins with the sides swapped: the optimizer
    /// is enabled and `build_side_probe_side` is not disabled.
    pub flip_right_joins: bool,
    /// `enable_optimizer`: without it, correlated subqueries always deduplicate their
    /// correlated columns (`PerformDuplicateElimination`).
    pub enable_optimizer: bool,
    /// `delim_join_as_cte`: decorrelation rewrites delim joins into materialized CTEs.
    pub delim_join_as_cte: bool,
    /// Whether the `deliminator` optimizer is enabled: the delim-join CTE rewrite then also
    /// removes the joins with the generated CTEs (DuckDB 2.0.1's `cte_deliminator_enabled`).
    pub cte_deliminator: bool,
    /// Whether statements on an attached server run there as a whole (off when the
    /// `remote_pushdown` optimizer is disabled).
    pub remote_pushdown: bool,
    /// `old_implicit_casting`: any type casts implicitly to VARCHAR, and types combine
    /// even without a common type.
    pub old_implicit_casting: bool,
    /// The pre-2.0 binder replaced untyped NULL results with INTEGER.
    pub legacy_disable_null_type: bool,
    /// `ignore_unknown_crs`: GEOMETRY types with an unrecognized coordinate system drop it
    /// instead of failing to bind.
    pub ignore_unknown_crs: bool,
    /// Whether the statements are replayed from the WAL: an `ALTER` binds the table again
    /// without its defaults (`AlterBindMode::SKIP_BINDING`). Not a setting.
    pub replaying_wal: bool,
    /// `debug_verify_column_bindings`: the plan's column bindings are verified after
    /// binding and decorrelation (`LogicalPlanVerifier::Verify`).
    pub verify_column_bindings: bool,
    /// Binary plan verification and its storage compatibility target.
    pub verify_serializer: Option<roastedduck_serde::StorageCompatibility>,
    /// `debug_order_verification`.
    pub order_verification: OrderVerification,
    /// `debug_verify_aggregate_state_export`: grouped aggregates are computed through
    /// their exported states (`Binder::DebugAggregateStateExportVerify`).
    pub verify_aggregate_state_export: bool,
}

/// `DebugOrderVerification`: how ORDER BY results are verified.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OrderVerification {
    /// ORDER BY is evaluated normally.
    #[default]
    None,
    /// `ORDER BY x, y` becomes `ORDER BY create_sort_key(x, ..., y, ...)`, to verify that the
    /// sort key orders as the comparison does.
    CreateSortKey,
    /// Every ORDER BY expression is cast to VARIANT, to verify that the VARIANT comparator
    /// orders as the comparison does.
    Variant,
}

impl OrderVerification {
    /// `EnumUtil::FromString<DebugOrderVerification>` (case-insensitive); unknown values
    /// mean no verification.
    pub fn from_name(name: &str) -> Self {
        match name.to_ascii_uppercase().as_str() {
            "CREATE_SORT_KEY" => Self::CreateSortKey,
            "VARIANT" => Self::Variant,
            _ => Self::None,
        }
    }
}

/// The `default_null_order` setting (DuckDB's `DefaultOrderByNullType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultNullOrder {
    NullsFirst,
    NullsLast,
    NullsFirstOnAscLastOnDesc,
    NullsLastOnAscFirstOnDesc,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            default_order: OrderType::Ascending,
            default_null_order: DefaultNullOrder::NullsLast,
            max_expression_depth: 1000,
            order_by_non_integer_literal: false,
            catalog_error_max_schemas: 100,
            scalar_subquery_error_on_multiple_rows: true,
            default_collation: String::new(),
            pivot_filter_threshold: 20,
            pivot_limit: 100_000,
            enable_view_dependencies: false,
            enable_macro_dependencies: false,
            allow_unredacted_secrets: false,
            flip_right_joins: true,
            enable_optimizer: true,
            delim_join_as_cte: true,
            cte_deliminator: true,
            remote_pushdown: true,
            old_implicit_casting: false,
            legacy_disable_null_type: false,
            ignore_unknown_crs: false,
            replaying_wal: false,
            verify_column_bindings: false,
            verify_serializer: None,
            order_verification: OrderVerification::None,
            verify_aggregate_state_export: false,
        }
    }
}

impl PlannerConfig {
    /// The direction of an order term (DuckDB's `DBConfig::ResolveOrder`).
    pub fn resolve_order(&self, order: OrderType) -> OrderType {
        if order == OrderType::OrderDefault {
            self.default_order
        } else {
            order
        }
    }

    /// The NULL placement of an order term (DuckDB's `DBConfig::ResolveNullOrder`).
    pub fn resolve_null_order(&self, order: OrderType, null_order: OrderByNullType) -> OrderByNullType {
        if null_order != OrderByNullType::OrderDefault {
            return null_order;
        }
        match (self.default_null_order, order == OrderType::Ascending) {
            (DefaultNullOrder::NullsFirst, _)
            | (DefaultNullOrder::NullsFirstOnAscLastOnDesc, true)
            | (DefaultNullOrder::NullsLastOnAscFirstOnDesc, false) => OrderByNullType::NullsFirst,
            _ => OrderByNullType::NullsLast,
        }
    }
}

/// State of the embedding database that its own functions read through the client
/// context (DuckDB's `ClientContext::db`).
pub trait DatabaseState: std::fmt::Debug + Send + Sync {
    fn as_any(&self) -> &dyn std::any::Any;

    /// Loads a compiled-in provider after a catalog miss. The planner checks the
    /// autoload setting and known-provider list before calling the embedding database.
    fn autoload_extension(&self, _extension: &str) -> Result<bool> {
        Ok(false)
    }

    /// The catalogs of the databases the transaction already uses, which their names find
    /// before any attached database (`MetaTransaction::GetReferencedDatabase`): a database
    /// another connection detached or replaced stays the one this transaction sees.
    fn referenced_catalogs(&self) -> &[Arc<Catalog>] {
        &[]
    }

    /// Makes the transaction use the attached database of `catalog` until it ends
    /// (`MetaTransaction::UseDatabase` in `DatabaseManager::GetDatabase(context, name)`),
    /// so that no other connection closes it under the statement, and returns the catalog
    /// its name finds now: `catalog`, or the one of the database attached under the name
    /// since the catalogs were listed (`None` if there is none any more).
    fn use_catalog<'a>(&'a self, catalog: &'a Arc<Catalog>) -> Option<&'a Arc<Catalog>> {
        Some(catalog)
    }

    /// `MetaTransaction::GetTransaction` for a catalog met while looking through every
    /// attached database (`Catalog::GetSchemas` with the client's transaction): the
    /// transaction uses its database from then on. An error if the database's name already
    /// finds another database in this transaction.
    fn start_transaction(&self, _catalog: &Arc<Catalog>) -> Result<()> {
        Ok(())
    }
}

/// What a replacement scan is asked about (DuckDB's `ReplacementScanInput`): a table
/// that does not exist.
#[derive(Clone, Copy, Debug)]
pub struct ReplacementScanInput<'a> {
    /// The caller's current settings and catalog context (C++ passes it alongside input).
    pub context: &'a ClientContext,
    pub catalog_name: &'a [u8],
    pub schema_name: &'a [u8],
    pub table_name: &'a [u8],
}

/// What a replacement scan computes: the table reference to read in place of a table
/// that does not exist, if it has one.
pub type ReplacementScanFunction =
    dyn Fn(&ReplacementScanInput<'_>) -> Result<Option<roastedduck_ast::TableRef>> + Send + Sync;

/// A replacement scan a client added to the database (DuckDB's `ReplacementScan` in
/// `DBConfig::replacement_scans`).
#[derive(Clone)]
pub struct ReplacementScan(pub Arc<ReplacementScanFunction>);

impl fmt::Debug for ReplacementScan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReplacementScan")
    }
}

/// The context a statement is bound in.
#[derive(Clone, Debug)]
pub struct ClientContext {
    /// The attached catalogs, the default one first; the `system` catalog holds built-ins.
    pub catalogs: Vec<Arc<Catalog>>,
    /// Resolved `(catalog, schema)` entries of `search_path` / `USE`.
    pub search_path: Vec<(ByteString, SchemaKey)>,
    /// The set paths before resolving an implicit catalog. Qualification compares
    /// these raw names, including the empty catalog of the default database.
    pub raw_search_path: Vec<(ByteString, SchemaKey)>,
    /// `DatabaseManager::HasDefaultDatabase`; bootstrap type binding uses `system`.
    pub has_default_database: bool,
    /// The entries searched before `search_path` while a view is bound (DuckDB's
    /// `CatalogEntryRetriever::SetSearchPath` with `Binder::GetSearchPath`): the view's
    /// schema, then its catalog with an empty schema, which non-table lookups resolve to
    /// the catalog's default schema in place (`default_schema_precedence`).
    pub view_search_path: Vec<(ByteString, SchemaKey)>,
    /// Views give their catalog's default schema precedence; `SetSearchPath` for
    /// binding declared types does not (`CatalogSearchEntry::default_schema_precedence`).
    pub view_default_schema_precedence: bool,
    pub transaction: Arc<Transaction>,
    pub casts: Arc<CastFunctionSet>,
    pub evaluator: Arc<dyn ExpressionEvaluator>,
    pub config: PlannerConfig,
    /// Prepared statements of the connection, by name.
    pub prepared_statements: roastedduck_common::CaseInsensitiveMap<Arc<PreparedStatementData>, ByteString>,
    /// Connection state functions use (random engine, ...).
    pub function_client: Arc<FunctionClient>,
    /// The entries looked up while recording (DuckDB's catalog lookup callback of the
    /// binder, which collects the dependencies of a created entry).
    pub dependency_recorder: Arc<std::sync::Mutex<Option<Vec<EntryLookup>>>>,
    /// The embedding database's state, if any.
    pub database_state: Option<Arc<dyn DatabaseState>>,
    /// `SET VARIABLE` values of the connection (DuckDB's `ClientConfig::user_variables`).
    pub user_variables: roastedduck_common::CaseInsensitiveMap<Value, ByteString>,
    /// The replacement scans clients added, tried in order after the built-in ones.
    pub replacement_scans: Vec<ReplacementScan>,
}

/// A catalog entry found by a lookup, with where it was found.
#[derive(Clone, Debug)]
pub struct EntryLookup {
    pub catalog: ByteString,
    /// The key of the schema the entry was found in.
    pub schema: SchemaKey,
    pub entry: Arc<CatalogEntry>,
}

impl ClientContext {
    /// `DUCKDB_LOG_WARNING(context, message)`: an error with `warnings_as_errors`.
    pub fn log_warning(&self, message: impl AsRef<[u8]>) -> Result<()> {
        use roastedduck_function::logging::{LogLevel, LogScope};
        if let Some(logger) = self.function_client.logger()
            && logger.should_log(LogScope::Connection, "", LogLevel::Warning)
        {
            logger.write_log_bytes(LogScope::Connection, "", LogLevel::Warning, message.as_ref())?;
        }
        Ok(())
    }

    /// The common type of two types (DuckDB's `LogicalType::TryGetMaxLogicalType` with a
    /// client context): with `old_implicit_casting` any two types combine.
    pub fn try_max_logical_type(&self, left: &LogicalType, right: &LogicalType) -> Option<LogicalType> {
        if self.config.old_implicit_casting {
            return Some(LogicalType::force_max_logical_type(left, right));
        }
        LogicalType::try_max_logical_type(left, right)
    }

    /// Starts recording the entries looked up; returns the recording it interrupts.
    pub fn start_recording_dependencies(&self) -> Option<Vec<EntryLookup>> {
        self.dependency_recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .replace(Vec::new())
    }

    /// Stops recording and returns the entries looked up since the start; `previous`
    /// (from [`ClientContext::start_recording_dependencies`]) resumes.
    pub fn stop_recording_dependencies(&self, previous: Option<Vec<EntryLookup>>) -> Vec<EntryLookup> {
        let mut recorder = self
            .dependency_recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recorded = recorder.take().unwrap_or_default();
        *recorder = previous;
        if let Some(outer) = recorder.as_mut() {
            outer.extend(recorded.iter().cloned());
        }
        recorded
    }

    /// The catalog called `name` (case-insensitive), which the transaction then uses
    /// (`DatabaseManager::GetDatabase(context, name)`): one it already uses first, else
    /// the attached one.
    pub fn catalog(&self, name: impl AsRef<[u8]>) -> Option<&Arc<Catalog>> {
        let name = name.as_ref();
        let state = self.database_state.as_deref();
        if let Some(referenced) = state.and_then(|state| {
            state
                .referenced_catalogs()
                .iter()
                .find(|catalog| catalog.name().eq_ignore_ascii_case(name))
        }) {
            return Some(referenced);
        }
        let found = self
            .catalogs
            .iter()
            .find(|catalog| catalog.name().eq_ignore_ascii_case(name))?;
        match state {
            Some(state) => state.use_catalog(found),
            None => Some(found),
        }
    }

    /// Whether catalog `catalog` has the schema `schema`.
    pub fn has_schema(&self, catalog: impl AsRef<[u8]>, schema: &SchemaKey) -> bool {
        self.catalog(catalog)
            .is_some_and(|found| found.schema(&self.transaction, schema).is_some())
    }

    /// The name of the default catalog (`DatabaseManager::GetDefaultDatabase`): the
    /// catalog of the first `search_path` entry, else the database opened first.
    pub fn default_catalog(&self) -> ByteString {
        let default_database = || {
            self.catalogs.first().map_or_else(ByteString::new, |catalog| {
                ByteString::from(catalog.name().as_ref())
            })
        };
        match (self.search_path.first(), self.raw_search_path.first()) {
            // A system schema (`pg_catalog`) set without a catalog keeps the catalog it was
            // set in, else the default database (`CatalogSearchPath::Set` stores the set
            // catalog with the schema).
            (Some((resolved, _)), Some((set, _)))
                if resolved.eq_ignore_ascii_case(b"system") && !set.eq_ignore_ascii_case(b"system") =>
            {
                if set.is_empty() {
                    default_database()
                } else {
                    set.clone()
                }
            }
            (Some((catalog, _)), _) => catalog.clone(),
            (None, _) => default_database(),
        }
    }

    /// `Binder::BindSchemaOrCatalog`: a lone `schema` that names an attached database
    /// stands for that database, unless the default catalog also has a schema of that
    /// name (an ambiguous reference).
    pub fn bind_schema_or_catalog(
        &self,
        catalog: impl AsRef<[u8]>,
        schema: &SchemaKey,
    ) -> Result<(ByteString, SchemaKey)> {
        let catalog = catalog.as_ref();
        let name = schema.leaf();
        if !catalog.is_empty() || schema.is_empty() || schema.is_nested() || self.catalog(&name).is_none() {
            return Ok((ByteString::from(catalog), schema.clone()));
        }
        let mut catalog_names: Vec<ByteString> = self
            .search_path
            .iter()
            .filter(|(_, path_schema)| path_schema.eq_ignore_ascii_case(schema))
            .map(|(path_catalog, _)| path_catalog.clone())
            .collect();
        if catalog_names.is_empty() {
            catalog_names.push(self.default_catalog());
        }
        for catalog_name in catalog_names {
            if self
                .catalog(&catalog_name)
                .is_some_and(|found| found.schema(&self.transaction, schema).is_some())
            {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Ambiguous reference to catalog or schema \"{name}\" - use a fully qualified path like '{}.{}'",
                    roastedduck_types::identifier::sql_identifier_bytes(&catalog_name),
                    roastedduck_types::identifier::sql_identifier_bytes(&name)
                )));
            }
        }
        Ok((name, SchemaKey::default()))
    }

    /// Whether `name` names a database in `Binder::ResolveCatalog`'s sense: an attached one,
    /// or `temp` and `system`, which are databases in DuckDB whether or not they are
    /// attached here.
    pub fn is_database(&self, name: impl AsRef<[u8]>) -> bool {
        let name = name.as_ref();
        self.catalog(name).is_some()
            || name.eq_ignore_ascii_case(TEMP_CATALOG.as_bytes())
            || name.eq_ignore_ascii_case(b"system")
    }

    /// `Binder::ResolveCatalog` and `BindTableName` for a name the parser split into
    /// `catalog` and the schema key `schema` (a path of the parser's `[catalog, schema...,
    /// name]`): a leading part that names no database is the first schema of a nested
    /// schema path, and a nested path without a catalog resolves to the catalog holding its
    /// outermost schema (the search path's, else the default database). Other names are
    /// returned as they are, for the search path to resolve.
    pub fn resolve_qualification(&self, catalog: &[u8], schema: &SchemaKey) -> (ByteString, SchemaKey) {
        let (catalog, schema) = if !catalog.is_empty() && !self.is_database(catalog) {
            let mut path = vec![ByteString::from(catalog)];
            path.extend(schema.path());
            (ByteString::new(), SchemaKey::from_path(&path))
        } else {
            (ByteString::from(catalog), schema.clone())
        };
        if catalog.is_empty() && schema.is_nested() {
            return (self.catalog_of_schema(&schema.root()), schema);
        }
        (catalog, schema)
    }

    /// The catalog holding the top-level schema `schema` (`Catalog::GetSchema` through the
    /// search path, then its `ParentCatalog`): the first search path catalog that has it,
    /// else the default database.
    pub fn catalog_of_schema(&self, schema: &[u8]) -> ByteString {
        for (catalog, _) in self.lookup_paths() {
            if catalog.eq_ignore_ascii_case(TEMP_CATALOG.as_bytes()) {
                continue;
            }
            if self.has_schema(&catalog, &SchemaKey::new(schema)) {
                return catalog;
            }
        }
        self.default_catalog()
    }

    /// The default schema (`CatalogSearchPath::GetDefault`).
    pub fn default_schema(&self) -> SchemaKey {
        self.search_path
            .first()
            .map_or_else(SchemaKey::main, |(_, schema)| schema.clone())
    }

    /// The default schema of `catalog` (`CatalogSearchPath::GetDefaultSchema`): that of
    /// the first search path entry in it, else `main`.
    pub fn default_schema_for(&self, catalog: impl AsRef<[u8]>) -> SchemaKey {
        let catalog = catalog.as_ref();
        self.search_path
            .iter()
            .find(|(path_catalog, _)| path_catalog.eq_ignore_ascii_case(catalog))
            .map_or_else(
                || {
                    self.catalog(catalog)
                        .map_or_else(SchemaKey::main, |c| SchemaKey::new(c.default_schema()))
                },
                |(_, schema)| schema.clone(),
            )
    }

    /// The catalog an entry of `schema` goes to by default
    /// (`CatalogSearchPath::GetDefaultCatalog`).
    pub fn default_catalog_for(&self, schema: &SchemaKey) -> ByteString {
        if is_default_schema(schema) {
            return ByteString::from("system");
        }
        self.search_path
            .iter()
            .find(|(_, path_schema)| path_schema.eq_ignore_ascii_case(schema))
            .map_or_else(|| self.default_catalog(), |(catalog, _)| catalog.clone())
    }

    /// Every `(catalog, schema)` searched for unqualified names, in order
    /// (`CatalogSearchPath::Get`): the set entries, the default database's `main`, then
    /// `system.main`.
    pub fn full_search_path(&self) -> Vec<(ByteString, SchemaKey)> {
        // `CatalogSearchPath::SetPaths`: `temp.main` comes first.
        let mut paths = Vec::with_capacity(self.search_path.len() + 4);
        if self.catalog(TEMP_CATALOG).is_some() {
            paths.push((ByteString::from(TEMP_CATALOG), SchemaKey::main()));
        }
        paths.extend(self.search_path.iter().cloned());
        paths.push((self.default_catalog(), SchemaKey::main()));
        paths.push((ByteString::from("system"), SchemaKey::main()));
        paths.push((ByteString::from("system"), SchemaKey::new("pg_catalog")));
        let mut unique: Vec<(ByteString, SchemaKey)> = Vec::with_capacity(paths.len());
        for path in paths {
            if !unique
                .iter()
                .any(|(c, s)| c.eq_ignore_ascii_case(&path.0) && s.eq_ignore_ascii_case(&path.1))
            {
                unique.push(path);
            }
        }
        unique
    }

    /// The context binding a view stored in `catalog.schema`: its names resolve there
    /// first (`Binder::GetSearchPath(catalog, schema, true)` set on the view binder's
    /// entry retriever). The system and temporary catalogs keep the client's path.
    #[must_use]
    pub fn with_view_search_path(&self, catalog: impl AsRef<[u8]>, schema: &SchemaKey) -> Self {
        let catalog = catalog.as_ref();
        let mut context = self.clone();
        if catalog.is_empty()
            || catalog.eq_ignore_ascii_case(b"system")
            || catalog.eq_ignore_ascii_case(TEMP_CATALOG.as_bytes())
        {
            return context;
        }
        let schema = if schema.is_empty() {
            SchemaKey::main()
        } else {
            schema.clone()
        };
        context.view_search_path = vec![
            (ByteString::from(catalog), schema),
            (ByteString::from(catalog), SchemaKey::default()),
        ];
        context.view_default_schema_precedence = true;
        context
    }

    /// `Binder::SetSearchPath` for a table's declared types: its schema is searched
    /// first, but its catalog-only entry does not precede the client's set paths.
    #[must_use]
    pub fn with_type_search_path(&self, catalog: impl AsRef<[u8]>, schema: &SchemaKey) -> Self {
        let catalog = catalog.as_ref();
        if catalog.is_empty()
            || catalog.eq_ignore_ascii_case(b"system")
            || catalog.eq_ignore_ascii_case(TEMP_CATALOG.as_bytes())
        {
            return self.clone();
        }
        let mut context = self.with_view_search_path(catalog, schema);
        context.view_default_schema_precedence = false;
        context
    }

    /// The entries of the lookup search path (`CatalogSearchPath::paths`): `temp.main`,
    /// the view's entries, the set entries, the default database's `main`, `system.main`
    /// and `system.pg_catalog`. Entries with an empty schema name a catalog only.
    fn lookup_paths(&self) -> Vec<(ByteString, SchemaKey)> {
        if self.view_search_path.is_empty() {
            return self.full_search_path();
        }
        let mut paths = Vec::with_capacity(self.view_search_path.len() + self.search_path.len() + 4);
        if self.catalog(TEMP_CATALOG).is_some() {
            paths.push((ByteString::from(TEMP_CATALOG), SchemaKey::main()));
        }
        paths.extend(self.view_search_path.iter().cloned());
        paths.extend(self.search_path.iter().cloned());
        paths.push((self.default_catalog(), SchemaKey::main()));
        paths.push((ByteString::from("system"), SchemaKey::main()));
        paths.push((ByteString::from("system"), SchemaKey::new("pg_catalog")));
        let mut unique: Vec<(ByteString, SchemaKey)> = Vec::with_capacity(paths.len());
        for path in paths {
            if !unique
                .iter()
                .any(|(c, s)| c.eq_ignore_ascii_case(&path.0) && s.eq_ignore_ascii_case(&path.1))
            {
                unique.push(path);
            }
        }
        unique
    }

    /// The `(catalog, schema)` pairs searched for a name of type `ty` qualified by
    /// `catalog` and `schema`, either of which may be empty (`Catalog::GetCatalogEntries`).
    fn search_path(
        &self,
        catalog: impl AsRef<[u8]>,
        schema: &SchemaKey,
        ty: CatalogType,
    ) -> Vec<(ByteString, SchemaKey)> {
        let catalog = catalog.as_ref();
        let paths = self.lookup_paths();
        let unique = |entries: Vec<(ByteString, SchemaKey)>| {
            let mut result: Vec<(ByteString, SchemaKey)> = Vec::with_capacity(entries.len());
            for entry in entries {
                if !result
                    .iter()
                    .any(|(c, s)| c.eq_ignore_ascii_case(&entry.0) && s.eq_ignore_ascii_case(&entry.1))
                {
                    result.push(entry);
                }
            }
            result
        };
        match (catalog.is_empty(), schema.is_empty()) {
            // Tables skip catalog-only entries; other lookups search the catalog's
            // default schema there (`GetWithPrecedenceSchemas`).
            (true, true) => unique(
                paths
                    .into_iter()
                    .filter_map(|(path_catalog, path_schema)| {
                        if !path_schema.is_empty() {
                            Some((path_catalog, path_schema))
                        } else if ty == CatalogType::Table || !self.view_default_schema_precedence {
                            None
                        } else {
                            Some((path_catalog, SchemaKey::main()))
                        }
                    })
                    .collect(),
            ),
            (true, false) if is_default_schema(schema) => {
                vec![(ByteString::from("system"), schema.to_ascii_lowercase())]
            }
            (true, false) => {
                // `GetCatalogsForSchema`: catalog-only entries match every schema.
                let mut entries: Vec<(ByteString, SchemaKey)> = paths
                    .into_iter()
                    .filter(|(_, path_schema)| {
                        path_schema.is_empty() || path_schema.eq_ignore_ascii_case(schema)
                    })
                    .map(|(path_catalog, _)| (path_catalog, schema.clone()))
                    .collect();
                if entries.is_empty() {
                    let default = self
                        .view_search_path
                        .first()
                        .map_or_else(|| self.default_catalog(), |(c, _)| c.clone());
                    entries.push((default, schema.clone()));
                }
                unique(entries)
            }
            (false, true) if self.view_search_path.is_empty() => {
                vec![(ByteString::from(catalog), self.default_schema_for(catalog))]
            }
            (false, true) => {
                // `GetSchemasForCatalog`, else the catalog's default schema.
                let mut entries: Vec<(ByteString, SchemaKey)> = paths
                    .into_iter()
                    .filter(|(path_catalog, path_schema)| {
                        !path_schema.is_empty() && path_catalog.eq_ignore_ascii_case(catalog)
                    })
                    .map(|(_, path_schema)| (ByteString::from(catalog), path_schema))
                    .collect();
                if entries.is_empty() {
                    entries.push((ByteString::from(catalog), self.default_schema_for(catalog)));
                }
                unique(entries)
            }
            (false, false) => vec![(ByteString::from(catalog), schema.clone())],
        }
    }

    /// Records `lookup` for the dependencies of an entry being created.
    fn record_lookup(&self, lookup: EntryLookup) -> EntryLookup {
        self.transaction.access_database(&lookup.catalog);
        if let Some(recorded) = self
            .dependency_recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            recorded.push(lookup.clone());
        }
        lookup
    }

    /// The default table of the attached database called `name` (`TryLookupDefaultTable`).
    fn default_table_lookup(&self, name: impl AsRef<[u8]>) -> Result<Option<EntryLookup>> {
        let name = name.as_ref();
        let Some(catalog) = self.catalog(name) else {
            return Ok(None);
        };
        let Some((schema, table)) = catalog.default_table() else {
            return Ok(None);
        };
        let Some(entry) = catalog.lookup_entry(
            &self.function_client,
            &self.transaction,
            CatalogType::Table,
            &schema,
            &table,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(EntryLookup {
            catalog: ByteString::from(catalog.name().as_ref()),
            schema,
            entry,
        }))
    }

    fn lookup_in(
        &self,
        catalog: impl AsRef<[u8]>,
        schema: &SchemaKey,
        ty: CatalogType,
        name: impl AsRef<[u8]>,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        let catalog = catalog.as_ref();
        let name = name.as_ref();
        let Some(catalog) = self.catalog(catalog) else {
            return Ok(None);
        };
        catalog.lookup_entry(&self.function_client, &self.transaction, ty, schema, name)
    }

    /// Looks up an entry like DuckDB's `CatalogEntryRetriever::GetEntry`: through the search
    /// path for unqualified names. The name is one the parser split
    /// ([`Self::resolve_qualification`]). `Ok(None)` if not found and `if_exists`; otherwise a
    /// missing entry is a Catalog Error with "Did you mean" suggestions.
    pub fn get_entry(
        &self,
        catalog: impl AsRef<[u8]>,
        schema: &SchemaKey,
        ty: CatalogType,
        name: impl AsRef<[u8]>,
        if_exists: bool,
    ) -> Result<Option<EntryLookup>> {
        let (catalog, schema) = self.resolve_qualification(catalog.as_ref(), schema);
        self.get_named_entry(&catalog, &schema, ty, name, if_exists)
    }

    /// [`Self::get_entry`] of a catalog, schema and name given as such (`Catalog::GetEntry`
    /// of a client API): a catalog that names no database is not read as a schema.
    pub fn get_named_entry(
        &self,
        catalog: &[u8],
        schema: &SchemaKey,
        ty: CatalogType,
        name: impl AsRef<[u8]>,
        if_exists: bool,
    ) -> Result<Option<EntryLookup>> {
        let name = name.as_ref();
        let mut path = self.search_path(catalog, schema, ty);
        // A schema without a parent is a top-level schema of each catalog of the search path
        // (the search path's schemas are not its parents).
        if ty == CatalogType::Schema && schema.is_empty() {
            for (_, schema_name) in &mut path {
                *schema_name = SchemaKey::default();
            }
            path.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
        }
        // An unqualified table name may name an attached database with a default table
        // (`TryLookupDefaultTable`).
        let default_lookup = catalog.is_empty() && schema.is_empty() && ty == CatalogType::Table;
        for (catalog_name, schema_name) in &path {
            // `TryLookupEntry`: a search path entry whose database is gone (detached by
            // another connection) ends the lookup.
            if self.catalog(catalog_name).is_none() {
                if if_exists {
                    return Ok(None);
                }
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Catalog \"{catalog_name}\" does not exist!"
                )));
            }
            if let Some(entry) = self.lookup_in(catalog_name, schema_name, ty, name)? {
                let lookup = EntryLookup {
                    catalog: catalog_name.clone(),
                    schema: schema_name.clone(),
                    entry,
                };
                if default_lookup && let Some(default_table) = self.default_table_lookup(name)? {
                    return Err(default_table_ambiguity(&lookup, &default_table, name));
                }
                return Ok(Some(self.record_lookup(lookup)));
            }
        }
        if default_lookup && let Some(default_table) = self.default_table_lookup(name)? {
            return Ok(Some(self.record_lookup(default_table)));
        }
        // `Catalog::AutoLoadExtensionByCatalogEntry`: retry the same search path
        // once after registering the missing entry's provider, including lookups
        // that otherwise return NULL. Avoid retrying indefinitely if a provider
        // does not actually register this name/type.
        if self.autoload_catalog_entry(ty, name)? {
            for (catalog_name, schema_name) in &path {
                if let Some(entry) = self.lookup_in(catalog_name, schema_name, ty, name)? {
                    return Ok(Some(self.record_lookup(EntryLookup {
                        catalog: catalog_name.clone(),
                        schema: schema_name.clone(),
                        entry,
                    })));
                }
            }
        }
        if if_exists {
            return Ok(None);
        }
        if !catalog.is_empty() && self.catalog(catalog).is_none() {
            // `Catalog::GetCatalog`: `temp` or `system` without that database.
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Catalog \"{}\" does not exist!",
                ByteString::from(catalog)
            )));
        }
        // Metadata providers may need I/O to distinguish a missing schema from
        // a missing table. Preserve errors from that lookup as well. A nested schema path is
        // unambiguous, so it is reported for every entry type.
        if (ty == CatalogType::Table || schema.is_nested()) && !schema.is_empty() {
            let mut schema_exists = false;
            for (catalog_name, schema_name) in &path {
                if let Some(catalog) = self.catalog(catalog_name)
                    && catalog
                        .lookup_schema(&self.function_client, &self.transaction, schema_name)?
                        .is_some()
                {
                    schema_exists = true;
                    break;
                }
            }
            if !schema_exists {
                // `CatalogException(lookup_info.GetErrorContext(), ...)`: the lookup's position
                // is attached by the caller.
                let schema = schema.dotted();
                return Err(Error::catalog(roastedduck_common::byte_format!(
                    "{} with name \"{schema}.{name}\" does not exist because schema \"{schema}\" does not exist.",
                    ty.display_name()
                ))
                .with_extra_info_slot("position")
                .with_extra_info_slot("location")
                .with_extra_info_round_trip());
            }
        }
        Err(self.missing_entry_error(&path, ty, name)?)
    }

    fn autoload_catalog_entry(&self, ty: CatalogType, name: &[u8]) -> Result<bool> {
        use roastedduck_function::extension_entries::{self as entries, ExtensionFunctionType as F};
        if !self.autoloads_extensions() {
            return Ok(false);
        }
        let extension = match ty {
            CatalogType::TableFunction
            | CatalogType::ScalarFunction
            | CatalogType::AggregateFunction
            | CatalogType::PragmaFunction => {
                let scalar = matches!(ty, CatalogType::ScalarFunction | CatalogType::AggregateFunction);
                entries::find_extension_functions(name)
                    .into_iter()
                    .find(|(_, function_type)| {
                        if scalar {
                            matches!(function_type, F::Scalar | F::Aggregate | F::Macro)
                        } else {
                            matches!(function_type, F::Table | F::TableMacro | F::Pragma)
                        }
                    })
                    .map(|(extension, _)| extension)
            }
            CatalogType::Type => entries::find_extension(name, entries::EXTENSION_TYPES),
            CatalogType::CopyFunction => entries::find_extension(name, entries::EXTENSION_COPY_FUNCTIONS),
            CatalogType::Collation => entries::find_extension(name, entries::EXTENSION_COLLATIONS),
            _ => None,
        };
        extension.map_or(Ok(false), |extension| self.autoload_extension(extension))
    }

    /// The setting `autoload_known_extensions`.
    fn autoloads_extensions(&self) -> bool {
        self.function_client
            .settings()
            .and_then(|settings| settings.current_setting("autoload_known_extensions").ok())
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    }

    fn autoload_extension(&self, extension: &str) -> Result<bool> {
        match &self.database_state {
            Some(database) if roastedduck_function::extension_entries::can_autoload_extension(extension) => {
                database.autoload_extension(extension)
            }
            _ => Ok(false),
        }
    }

    /// `TryLoadExtensionForReplacementScan`: loads the extension that reads files with names
    /// like `path`, when known extensions may be autoloaded.
    pub(crate) fn autoload_file_extension(&self, path: &[u8]) -> Result<bool> {
        use roastedduck_function::extension_entries::{EXTENSION_FILE_CONTAINS, EXTENSION_FILE_POSTFIXES};
        if !self.autoloads_extensions() {
            return Ok(false);
        }
        let path = path.to_ascii_lowercase();
        let contains = |part: &str| path.windows(part.len()).any(|window| window == part.as_bytes());
        EXTENSION_FILE_POSTFIXES
            .iter()
            .find(|(postfix, _)| path.ends_with(postfix.as_bytes()))
            .or_else(|| EXTENSION_FILE_CONTAINS.iter().find(|(part, _)| contains(part)))
            .map_or(Ok(false), |(_, extension)| self.autoload_extension(extension))
    }

    /// The best similar entry name in each schema, with the catalog and schema it is in
    /// (DuckDB's `SimilarEntriesInSchemas`).
    fn similar_entries(
        &self,
        schemas: &[(ByteString, SchemaKey)],
        ty: CatalogType,
        name: impl AsRef<[u8]>,
    ) -> Result<(f64, Vec<QualifiedEntryName>)> {
        let name = name.as_ref();
        let mut best = 0.0;
        let mut results: Vec<(ByteString, SchemaKey, ByteString)> = Vec::new();
        for (catalog_name, schema_name) in schemas {
            let Some(catalog) = self.catalog(catalog_name) else {
                continue;
            };
            let (mut entry_score, mut entry_name) = if catalog.backend().is_some() {
                let mut score = 0.0;
                let mut found = ByteString::new();
                for entry in
                    catalog.scan_entries(&self.function_client, &self.transaction, ty, schema_name)?
                {
                    let candidate_score = similarity_rating(entry.name(), name);
                    if candidate_score > score {
                        score = candidate_score;
                        entry.name().clone_into(&mut found);
                    }
                }
                (score, found)
            } else {
                let Some(schema) = catalog.schema(&self.transaction, schema_name) else {
                    continue;
                };
                let Some(schema) = schema.as_schema() else {
                    continue;
                };
                let set = match ty {
                    CatalogType::Table | CatalogType::View => &schema.tables,
                    CatalogType::TableFunction | CatalogType::TableMacro => &schema.table_functions,
                    CatalogType::Sequence => &schema.sequences,
                    CatalogType::Index => &schema.indexes,
                    CatalogType::Type => &schema.types,
                    CatalogType::Collation => &schema.collations,
                    CatalogType::PragmaFunction => &schema.pragma_functions,
                    CatalogType::CopyFunction => &schema.copy_functions,
                    _ => &schema.functions,
                };
                set.similar_entry(name)
            };
            let mut consider = |candidate: &str| {
                let score = similarity_rating(candidate, name);
                if score > entry_score {
                    entry_score = score;
                    entry_name = candidate.into();
                }
            };
            if ty == CatalogType::Collation && catalog_name == "system" {
                for builtin in crate::collation_binding::builtin_collation_names() {
                    consider(builtin);
                }
            }
            if entry_name.is_empty() {
                continue;
            }
            if results.is_empty() || best <= entry_score {
                if best < entry_score {
                    results.clear();
                }
                best = entry_score;
                results.push((
                    ByteString::from(catalog.name().as_ref()),
                    schema_name.clone(),
                    entry_name,
                ));
            }
        }
        Ok((best, results))
    }

    /// `name` in `catalog.schema`, qualified only as far as the search path requires
    /// (DuckDB's `FindMinimalQualification` with `SimilarCatalogEntry::GetQualifiedName`).
    fn minimally_qualified(
        &self,
        catalog: impl AsRef<[u8]>,
        schema: &SchemaKey,
        name: impl AsRef<[u8]>,
    ) -> ByteString {
        let catalog = catalog.as_ref();
        let name = name.as_ref();
        // `FindMinimalQualification` compares the unresolved search-path catalog,
        // not the database it will resolve to during an actual lookup.
        let mut paths = vec![(ByteString::from(TEMP_CATALOG), SchemaKey::main())];
        paths.extend(self.view_search_path.iter().cloned());
        paths.extend(self.raw_search_path.iter().cloned());
        paths.push((ByteString::new(), SchemaKey::main()));
        paths.push((ByteString::from("system"), SchemaKey::main()));
        paths.push((ByteString::from("system"), SchemaKey::new("pg_catalog")));
        if schema.is_nested() {
            // A nested schema is qualified by its whole path, and by its catalog too unless
            // the search path holds that very schema (`FindMinimalQualification` never
            // qualifies a nested schema by its catalog alone), each part written as an SQL
            // identifier (`QualifiedName::ToString`).
            let path = schema.display();
            let name = roastedduck_types::identifier::sql_identifier_bytes(name);
            let on_path = paths.iter().any(|(c, s)| {
                s.eq_ignore_ascii_case(schema) && (c.is_empty() || c.eq_ignore_ascii_case(catalog))
            });
            return if on_path {
                roastedduck_common::byte_format!("{path}.{name}")
            } else {
                let catalog = roastedduck_types::identifier::sql_identifier_bytes(catalog);
                roastedduck_common::byte_format!("{catalog}.{path}.{name}")
            };
        }
        let mut schema_catalogs: Vec<ByteString> = if is_default_schema(schema) {
            vec![ByteString::from("system")]
        } else {
            paths
                .iter()
                .filter(|(_, s)| s.is_empty() || s.eq_ignore_ascii_case(schema))
                .map(|(c, _)| c.clone())
                .collect()
        };
        if schema_catalogs.is_empty() {
            let default = self.view_search_path.first().or(self.raw_search_path.first());
            schema_catalogs.push(
                default
                    .filter(|(c, _)| !c.is_empty())
                    .map_or_else(|| self.default_catalog(), |(c, _)| c.clone()),
            );
        }
        let schema_name = schema.leaf();
        if schema_catalogs.iter().any(|c| c.eq_ignore_ascii_case(catalog)) {
            roastedduck_common::byte_format!("{schema_name}.{name}")
        } else {
            let catalog_schemas: Vec<&SchemaKey> = paths
                .iter()
                .filter(|(c, s)| c.eq_ignore_ascii_case(catalog) && !s.is_empty())
                .map(|(_, s)| s)
                .collect();
            if (catalog_schemas.is_empty() && schema.is_named(DEFAULT_SCHEMA))
                || catalog_schemas.iter().any(|s| s.eq_ignore_ascii_case(schema))
            {
                roastedduck_common::byte_format!("{catalog}.{name}")
            } else {
                roastedduck_common::byte_format!("{catalog}.{schema_name}.{name}")
            }
        }
    }

    /// The part of `Catalog::CreateMissingEntryException` that points at the extension
    /// providing a missing function, type, copy function or collation.
    fn extension_entry_error(&self, ty: CatalogType, name: impl AsRef<[u8]>) -> Option<Error> {
        use roastedduck_function::extension_entries::{self as entries, ExtensionFunctionType as F};
        let name = name.as_ref();
        let extension = match ty {
            CatalogType::TableFunction
            | CatalogType::ScalarFunction
            | CatalogType::AggregateFunction
            | CatalogType::PragmaFunction => {
                // `CompareCatalogTypes`: scalar functions, aggregates and macros match each
                // other, as do table functions, table macros and pragmas.
                let is_scalar = |ty: F| matches!(ty, F::Scalar | F::Aggregate | F::Macro);
                let is_table = |ty: F| matches!(ty, F::Table | F::TableMacro | F::Pragma);
                let wanted_scalar =
                    matches!(ty, CatalogType::ScalarFunction | CatalogType::AggregateFunction);
                let found = entries::find_extension_functions(name);
                if found.is_empty() {
                    return None;
                }
                let mut other_types = Vec::new();
                let mut extension_for_error = "";
                let mut matched = None;
                for (extension, function_type) in found {
                    if (wanted_scalar && is_scalar(function_type))
                        || (!wanted_scalar && is_table(function_type))
                    {
                        matched = Some(extension);
                        break;
                    }
                    extension_for_error = extension;
                    other_types.push(function_type.display_name());
                }
                match matched {
                    Some(extension) => extension,
                    None if other_types.len() == 1 => {
                        return Some(Error::catalog(roastedduck_common::byte_format!(
                            "{} with name \"{name}\" is not in the catalog, a function by this name exists in the \
                             {extension_for_error} extension, but it's of a different type, namely {}",
                            ty.display_name(),
                            other_types[0]
                        )));
                    }
                    None => {
                        return Some(Error::catalog(roastedduck_common::byte_format!(
                            "{} with name \"{name}\" is not in the catalog, functions with this name exist in the \
                             {extension_for_error} extension, but they are of different types, namely {}",
                            ty.display_name(),
                            other_types.join(", ")
                        )));
                    }
                }
            }
            CatalogType::Type => entries::find_extension(name, entries::EXTENSION_TYPES)?,
            CatalogType::CopyFunction => entries::find_extension(name, entries::EXTENSION_COPY_FUNCTIONS)?,
            CatalogType::Collation => entries::find_extension(name, entries::EXTENSION_COLLATIONS)?,
            _ => return None,
        };
        let message = roastedduck_common::byte_format!(
            "{} with name \"{name}\" is not in the catalog, but it exists in the {extension} extension.",
            ty.display_name()
        );
        Some(Error::catalog(entries::add_client_install_hint_bytes(
            &self.function_client,
            &message,
            extension,
        )))
    }

    /// DuckDB's `Catalog::CreateMissingEntryException`.
    fn missing_entry_error(
        &self,
        searched: &[(ByteString, SchemaKey)],
        ty: CatalogType,
        name: impl AsRef<[u8]>,
    ) -> Result<Error> {
        const UNSEEN_PENALTY: f64 = 0.2;
        let name = name.as_ref();
        let (seen_score, seen) = self.similar_entries(searched, ty, name)?;
        let mut unseen_schemas = Vec::new();
        for catalog in &self.catalogs {
            // Hidden attachments remain directly addressable. Do not open
            // a transaction on them to suggest an unrelated missing name.
            if catalog.attach_info().is_some_and(|info| info.hidden) {
                continue;
            }
            if unseen_schemas.len() >= self.config.catalog_error_max_schemas {
                break;
            }
            // `GetSchemas` scans the catalog in the client's transaction.
            if let Some(state) = &self.database_state {
                state.start_transaction(catalog)?;
            }
            for (schema, _) in catalog.scan_schemas(&self.function_client, &self.transaction)? {
                let key = (ByteString::from(catalog.name().as_ref()), schema);
                if unseen_schemas.len() < self.config.catalog_error_max_schemas {
                    unseen_schemas.push(key);
                }
            }
        }
        let unseen_schemas: Vec<(ByteString, SchemaKey)> = unseen_schemas
            .into_iter()
            .filter(|key| !searched.contains(key))
            .collect();
        if let Some(error) = self.extension_entry_error(ty, name) {
            return Ok(error);
        }
        let (unseen_score, unseen) = self.similar_entries(&unseen_schemas, ty, name)?;
        let mut suggestions = BTreeSet::new();
        if !unseen.is_empty() && (unseen_score >= 1.0 || unseen_score - UNSEEN_PENALTY > seen_score) {
            // Entries outside the search path need (minimal) qualification.
            for (catalog, schema, entry) in unseen {
                suggestions.insert(self.minimally_qualified(&catalog, &schema, &entry));
            }
        } else {
            suggestions.extend(seen.into_iter().map(|(_, _, entry)| entry));
        }
        let mut suggestions: Vec<ByteString> = suggestions.into_iter().collect();
        let did_you_mean = if suggestions.len() > 2 {
            let last = suggestions.pop().unwrap_or_default();
            roastedduck_common::byte_format!("{}, or {last}", ByteString::join(&suggestions, ", "))
        } else {
            ByteString::join(&suggestions, " or ")
        };
        let hint = if did_you_mean.is_empty() {
            ByteString::new()
        } else {
            roastedduck_common::byte_format!("\nDid you mean \"{did_you_mean}\"?")
        };
        // `CatalogException::MissingEntry`, caught into the lookup's `ErrorData`; the
        // position of the lookup follows the subtype.
        let error = Error::catalog(roastedduck_common::byte_format!(
            "{} with name {name} does not exist!{hint}",
            ty.display_name()
        ))
        .with_subtype("MISSING_ENTRY")
        .with_extra_info_slot("position")
        .with_extra_info_slot("location")
        .with_extra_info("name", name)
        .with_extra_info("type", ty.display_name());
        let error = if did_you_mean.is_empty() {
            error
        } else {
            error.with_extra_info("candidates", did_you_mean)
        };
        Ok(error.with_extra_info_round_trip())
    }
}

/// Whether `schema` is one of the schemas of the system catalog every database shows
/// (DuckDB's `DefaultSchemaGenerator::IsDefaultSchema`).
pub fn is_default_schema(schema: &SchemaKey) -> bool {
    schema.is_named("information_schema") || schema.is_named("pg_catalog")
}

/// Attaches `location` to a missing-entry error of a catalog lookup; errors about a
/// missing catalog or schema have no position in DuckDB.
pub fn position_missing_entry(error: Error, location: roastedduck_common::QueryLocation) -> Error {
    if error.kind() == roastedduck_common::ErrorKind::Catalog {
        error.with_location(location)
    } else {
        error
    }
}

/// DuckDB's `ThrowDefaultTableAmbiguityException`: `name` is both an entry on the search
/// path and an attached database with a default table.
fn default_table_ambiguity(
    found: &EntryLookup,
    default_table: &EntryLookup,
    name: impl AsRef<[u8]>,
) -> Error {
    let name = name.as_ref();
    let entry_type = found.entry.catalog_type().display_name();
    // `SchemaCatalogEntry::GetQualifiedName(entry).ToString()`: the catalog, the schema's
    // path and the name.
    let qualified = |lookup: &EntryLookup| {
        roastedduck_ast::QualifiedName::from_parts(
            lookup.catalog.clone(),
            &lookup.schema,
            lookup.entry.name().clone(),
        )
        .to_sql(roastedduck_ast::QualifiedNameToStringMode::Default)
    };
    Error::catalog(roastedduck_common::byte_format!(
        "Ambiguity detected for '{name}': this could either refer to the '{entry_type}' '{name}', or the attached \
         catalog '{name}' which has a default table. To avoid this error, either detach the catalog and reattach \
         under a different name, or use a fully qualified name for the '{entry_type}': '{}' or for the Catalog \
         Default Table: '{}'.",
        qualified(found),
        qualified(default_table)
    ))
}

