//! The catalog of an attached server (`QuackCatalog`): what the server says about its schemas,
//! tables and views, and the DDL that goes to it.

use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use roastedduck_ast::keyword::sql_string_bytes;
use roastedduck_ast::{
    AlterInfo, Constraint, CreateInfo, CreateInfoKind, DropInfo, FunctionArgument, ParsedExpression,
    ParsedExpressionKind, QualifiedName, QualifiedNameToStringMode, QueryNode, SchemaKey, SelectStatement,
    SqlStatementKind, TableRef, TableRefKind,
};
use roastedduck_catalog::backend::{
    BackendScan, CatalogBackend, RemotePart, RemotePushdown, RemoteServer, TableBackend,
};
use roastedduck_catalog::{
    Catalog, CatalogEntry, CatalogName, CatalogType, DEFAULT_SCHEMA, EntryKind, MacroEntry, SchemaEntry,
    TableEntry, Transaction, ViewEntry,
};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, ErrorKind, Result, byte_format};
use roastedduck_execution::operators::RemoteInsertPlan;
use roastedduck_function::FunctionClient;
use roastedduck_planner::ClientContext;
use roastedduck_planner::remote_pushdown::function_table;
use roastedduck_types::{DataChunk, LogicalType, Value};

use super::client::{Caller, ClientConnection};
use super::transaction::RemoteTransaction;
use super::{INTERRUPT_INTERVAL, client_streams, insert, scan};

pub(crate) const TYPE: &str = "quack";

/// Every schema of every database of the server by its path, so that a schema `child` in `s1`
/// comes as `['s1', 'child']`. Those of the server's default database come first.
const SCHEMAS: &str = "
WITH RECURSIVE schema_tree AS (
	SELECT oid, database_name, [schema_name] AS schema_path
	FROM duckdb_schemas()
	WHERE parent_schema_oid IS NULL
	UNION ALL
	SELECT nested.oid, nested.database_name, list_append(parent.schema_path, nested.schema_name)
	FROM duckdb_schemas() nested
	JOIN schema_tree parent ON nested.parent_schema_oid = parent.oid
)
SELECT oid, database_name, schema_path, current_database()
FROM schema_tree
WHERE database_name NOT IN ('system', 'temp')
ORDER BY (database_name = current_database()) DESC, database_name, length(schema_path), schema_path
	";

/// Schemas are told apart by their oid: names repeat in other databases and other schemas.
const TABLES: &str = "
SELECT schema_oid, sql, 'table'
FROM duckdb_tables()
UNION ALL
SELECT schema_oid, view_name, 'view'
FROM duckdb_views()
	";

#[derive(Debug)]
pub(crate) struct QuackCatalog {
    own: Weak<Self>,
    native: Weak<Catalog>,
    connection: Arc<ClientConnection>,
    versions: Mutex<Versions>,
    /// Signals that a load of the catalog ended.
    loaded: Condvar,
    /// `<database>.query(sql)`, the same in every schema.
    query_macro: OnceLock<Arc<CatalogEntry>>,
}

#[derive(Debug, Default)]
struct Versions {
    snapshot: Arc<Snapshot>,
    /// Grows whenever something may have changed at the server.
    invalidated: u64,
    /// What `invalidated` was before the snapshot was loaded.
    loaded: u64,
    /// The connection of this process that loads the catalog now.
    loading_connection: Option<u64>,
}

/// What the server had when it was asked.
#[derive(Debug, Default)]
struct Snapshot(Schemas);

type Schemas = CaseInsensitiveMap<Schema, ByteString>;

#[derive(Debug)]
struct Schema {
    entry: Arc<CatalogEntry>,
    schemas: Schemas,
    /// The tables and views.
    tables: CaseInsensitiveMap<Arc<CatalogEntry>, ByteString>,
}

impl Snapshot {
    fn schema(&self, key: &SchemaKey) -> Option<&Schema> {
        let mut path = key.path().into_iter();
        let mut schema = self.0.get(path.next()?)?;
        for name in path {
            schema = schema.schemas.get(name)?;
        }
        Some(schema)
    }

    /// The schemas in `parent`, or the top-level ones if it is empty.
    fn schemas(&self, parent: &SchemaKey) -> Option<&Schemas> {
        if parent.is_empty() {
            Some(&self.0)
        } else {
            self.schema(parent).map(|schema| &schema.schemas)
        }
    }
}

/// The name of an entry at the server. The path of a schema is the same there; only the name of
/// the attached database is this side's (`GetRemoteName`).
fn remote_name(schema: &SchemaKey, name: &ByteString) -> ByteString {
    QualifiedName::from_qualification(schema.path(), name.clone()).to_sql(QualifiedNameToStringMode::Default)
}

/// The statement that creates the entry at the server.
fn remote_sql(info: &CreateInfo) -> Result<ByteString> {
    let mut info = info.clone();
    info.catalog.clear();
    info.to_sql()
        .ok_or_else(|| Error::internal("a CREATE statement without SQL"))
}

impl QuackCatalog {
    /// Loads the catalog of the server at once, so that an attached database that cannot be
    /// used is an error of `ATTACH`.
    pub(super) fn new(
        native: &Arc<Catalog>,
        connection: Arc<ClientConnection>,
        context: &Arc<ClientContext>,
    ) -> Result<Arc<Self>> {
        let catalog = Arc::new_cyclic(|own| Self {
            own: Weak::clone(own),
            native: Arc::downgrade(native),
            connection,
            versions: Mutex::default(),
            loaded: Condvar::new(),
            query_macro: OnceLock::new(),
        });
        let snapshot = Arc::new(catalog.load(context)?);
        catalog.versions().snapshot = snapshot;
        Ok(catalog)
    }

    /// The attached server that a function names (`GetQuackCatalog`).
    pub(super) fn find(context: &ClientContext, name: &ByteString) -> Result<Arc<Self>> {
        let instance = super::instance(context)?;
        let database = instance
            .databases
            .get(name)
            .ok_or_else(|| Error::binder(byte_format!("Failed to find attached database \"{name}\"")))?;
        database.quack().cloned().ok_or_else(|| {
            Error::binder(byte_format!(
                "Attached database \"{name}\" does not refer to a Quack database"
            ))
        })
    }

    /// The address of the server.
    pub(crate) fn uri(&self) -> &str {
        self.connection.uri().uri()
    }

    pub(super) fn connection(&self) -> &Arc<ClientConnection> {
        &self.connection
    }

    fn versions(&self) -> MutexGuard<'_, Versions> {
        self.versions.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The name of the attached database.
    pub(super) fn name(&self) -> Result<Arc<[u8]>> {
        self.native().map(|native| native.name())
    }

    fn native(&self) -> Result<Arc<Catalog>> {
        self.native
            .upgrade()
            .ok_or_else(|| Error::internal("the catalog of a Quack database has closed"))
    }

    /// The catalog of the server may differ from now on.
    pub(super) fn invalidate(&self) {
        self.versions().invalidated += 1;
    }

    pub(super) fn version(&self) -> u64 {
        self.versions().invalidated
    }

    /// Takes back what a transaction did that did not commit: the catalog may have been loaded
    /// while the changes were there.
    pub(super) fn invalidate_if_changed_since(&self, version: u64) {
        let mut versions = self.versions();
        if versions.invalidated != version {
            versions.invalidated += 1;
        }
    }

    /// `QuackCatalog::Refresh`.
    pub(super) fn refresh(&self, client: &Arc<FunctionClient>) -> Result<()> {
        self.invalidate();
        self.snapshot(client).map(drop)
    }

    /// The newest snapshot, loaded if something changed (`AcquireSnapshot`). One statement loads
    /// it, others wait for that.
    fn snapshot(&self, client: &Arc<FunctionClient>) -> Result<Arc<Snapshot>> {
        // A server in this process may ask on behalf of this very connection, which is busy
        // with that statement.
        let is_own_session =
            client_streams::session_id(client).is_some_and(|session| session == self.connection.id());
        let mut versions = self.versions();
        loop {
            // Binding what is loaded looks things up in this catalog too.
            let is_loading_it = versions.loading_connection == Some(client.connection_id());
            if versions.loaded == versions.invalidated || is_own_session || is_loading_it {
                return Ok(Arc::clone(&versions.snapshot));
            }
            if versions.loading_connection.is_none() {
                break;
            }
            client.interrupt_check()?;
            versions = self
                .loaded
                .wait_timeout(versions, INTERRUPT_INTERVAL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        let version = versions.invalidated;
        versions.loading_connection = Some(client.connection_id());
        drop(versions);
        let loaded = client
            .transaction_context()
            .and_then(|context| context.downcast::<ClientContext>().ok())
            .ok_or_else(|| Error::internal("the catalog of a Quack server is loaded outside of a statement"))
            .and_then(|context| self.load(&context));
        let mut versions = self.versions();
        versions.loading_connection = None;
        self.loaded.notify_all();
        let snapshot = Arc::new(loaded?);
        versions.snapshot = Arc::clone(&snapshot);
        versions.loaded = version;
        Ok(snapshot)
    }

    fn load(&self, context: &Arc<ClientContext>) -> Result<Snapshot> {
        self.connection.check_usable(&context.function_client)?;
        let caller = Caller::of(&context.function_client);
        let schemas = self.connection.execute(&caller, SCHEMAS.into())?;
        let tables = self.connection.execute(&caller, TABLES.into())?;
        let mut tables_of_schema: HashMap<_, Vec<_>> = HashMap::new();
        for row in rows(&tables) {
            let [schema, definition, kind] = row?;
            tables_of_schema
                .entry(schema.as_i64())
                .or_default()
                .push((definition.to_varchar_bytes()?, kind.as_str() == Some("table")));
        }
        let mut snapshot = Snapshot::default();
        for row in rows(&schemas) {
            let [oid, database, path, default_database] = row?;
            let mut local_path = Vec::new();
            let database = database.to_varchar_bytes()?;
            if !database.eq_ignore_ascii_case(&default_database.to_varchar_bytes()?) {
                // Another database of the server is a schema that holds its schemas.
                local_path.push(database);
            }
            for name in path.children().unwrap_or_default() {
                local_path.push(name.to_varchar_bytes()?);
            }
            let tables = tables_of_schema.remove(&oid.as_i64()).unwrap_or_default();
            self.add_schema(context, &mut snapshot, &local_path, tables)?;
        }
        Ok(snapshot)
    }

    /// `QuackSchemaSet::RegisterSchema`.
    fn add_schema(
        &self,
        context: &Arc<ClientContext>,
        snapshot: &mut Snapshot,
        path: &[ByteString],
        tables: Vec<(ByteString, bool)>,
    ) -> Result<()> {
        let Some((name, parents)) = path.split_last() else {
            return Ok(());
        };
        let mut schemas = &mut snapshot.0;
        let mut key = SchemaKey::default();
        for parent in parents {
            key = key.child(parent);
            if schemas.get(parent).is_none() {
                // The database that holds the schemas; the server has no schema for it.
                schemas.insert(parent.clone(), self.empty_schema(&key)?);
            }
            schemas = match schemas.get_mut(parent) {
                Some(schema) => &mut schema.schemas,
                None => return Err(Error::internal("a schema of a Quack catalog got lost")),
            };
        }
        if schemas.get(name).is_some() {
            // The schemas of the default database come first and keep their names. Others are
            // in reach of `query()` only.
            return Ok(());
        }
        let key = key.child(name);
        let mut schema = self.empty_schema(&key)?;
        for (definition, is_table) in tables {
            let entry = if is_table {
                self.table(context, &key, &definition)?
            } else {
                self.view(&key, &definition)?
            };
            schema.tables.insert(entry.name().clone(), Arc::new(entry));
        }
        schemas.insert(name.clone(), schema);
        Ok(())
    }

    fn empty_schema(&self, key: &SchemaKey) -> Result<Schema> {
        Ok(Schema {
            entry: Arc::new(self.schema_entry(key)?),
            schemas: Schemas::default(),
            tables: CaseInsensitiveMap::default(),
        })
    }

    fn schema_entry(&self, key: &SchemaKey) -> Result<CatalogEntry> {
        let native = self.native()?;
        let name =
            CatalogName::with_oid_allocator(ByteString::from(native.name().as_ref()), native.oid_allocator());
        Ok(native.new_entry(key.leaf(), EntryKind::Schema(SchemaEntry::new(&name, key))))
    }

    /// A table from its definition (`QuackTableSet`).
    fn table(
        &self,
        context: &Arc<ClientContext>,
        schema: &SchemaKey,
        sql: &ByteString,
    ) -> Result<CatalogEntry> {
        let mut table = match parse_one(sql)? {
            Some(SqlStatementKind::Create(create)) => match create.kind {
                CreateInfoKind::Table(table) => table,
                _ => return Err(Error::internal("Expected a CREATE TABLE")),
            },
            _ => {
                return Err(Error::binder(byte_format!(
                    "Failed to parse CREATE TABLE from the remote catalog - \"{sql}\" - expected a single CREATE statement"
                )));
            }
        };
        // The server enforces them, and binding them would look for tables that are not loaded.
        table
            .constraints
            .retain(|constraint| !matches!(constraint, Constraint::ForeignKey(_)));
        let database = self.native()?.name();
        roastedduck_planner::bind_remote_table(context, &database, schema, &mut table).map_err(|error| {
            Error::binder(byte_format!(
                "Failed to bind remote table {} while attaching quack catalog \"{}\": {}\n\
                 Quack ATTACH requires all remote table definitions to bind on the client.\n\
                 For Iceberg tables listed with UNKNOWN column types, attach the Iceberg catalog on the server \
                 with TABLE_RESOLUTION 'eager'.\n\
                 Alternatively, use quack_query() to run SQL on the server without ATTACH.\nSQL: {sql}",
                remote_name(schema, &table.table),
                ByteString::from(database.as_ref()),
                error.to_bytes()
            ))
        })?;
        self.table_entry(schema, table.table.clone(), TableEntry::from_create_info(&table))
    }

    fn table_entry(
        &self,
        schema: &SchemaKey,
        name: ByteString,
        mut table: TableEntry,
    ) -> Result<CatalogEntry> {
        table.backend = Some(Arc::new(QuackTable {
            catalog: Weak::clone(&self.own),
            connection: Arc::clone(&self.connection),
            name: name.clone(),
            remote_name: remote_name(schema, &name),
            types: table
                .columns
                .iter()
                .map(|column| column.logical_type.clone())
                .collect(),
        }));
        Ok(self.native()?.new_entry(name, EntryKind::Table(table)))
    }

    /// A view runs at the server, whatever its query is (`QuackViewCatalogEntry`).
    fn view(&self, schema: &SchemaKey, name: &ByteString) -> Result<CatalogEntry> {
        let native = self.native()?;
        let sql = byte_format!(
            "FROM quack_query_by_name({}, {})",
            sql_string_bytes(&native.name()),
            sql_string_bytes(byte_format!("FROM {}", remote_name(schema, name)).as_bytes())
        );
        let Some(SqlStatementKind::Select(query)) = parse_one(&sql)? else {
            return Err(Error::internal("the query of a remote view is not a SELECT"));
        };
        let view = ViewEntry {
            query: SelectStatement::clone(&query),
            aliases: Vec::new(),
            columns: roastedduck_catalog::ViewColumns::default(),
            column_comments: roastedduck_common::OrderedMap::default(),
            sql,
            depth: roastedduck_ast::StatementDepth::default(),
            security_type: roastedduck_ast::ViewSecurityType::RegularView,
        };
        Ok(native.new_entry(name.clone(), EntryKind::View(view.measured())))
    }

    fn query_macro(&self) -> Result<Arc<CatalogEntry>> {
        if let Some(entry) = self.query_macro.get() {
            return Ok(Arc::clone(entry));
        }
        let native = self.native()?;
        let sql = byte_format!(
            "CREATE MACRO query(remote_sql_query) AS TABLE FROM quack_query_by_name({}, remote_sql_query)",
            sql_string_bytes(&native.name())
        );
        let Some(SqlStatementKind::Create(create)) = parse_one(&sql)? else {
            return Err(Error::internal("the macro of a Quack database is not a CREATE"));
        };
        let CreateInfoKind::TableMacro(info) = create.kind else {
            return Err(Error::internal(
                "the macro of a Quack database is not a table macro",
            ));
        };
        let mut entry = native.new_entry(info.name, EntryKind::TableMacro(MacroEntry::new(info.macros)));
        entry.internal = true;
        Ok(Arc::clone(self.query_macro.get_or_init(|| Arc::new(entry))))
    }
}

/// The only statement in `sql`.
fn parse_one(sql: &[u8]) -> Result<Option<SqlStatementKind>> {
    let mut statements = roastedduck_parser::parse_bytes(sql)?;
    let statement = statements.pop();
    Ok(statement
        .filter(|_| statements.is_empty())
        .map(|statement| statement.kind))
}

/// The rows of a result with `N` columns.
fn rows<const N: usize>(chunks: &[DataChunk]) -> impl Iterator<Item = Result<[Value; N]>> {
    chunks.iter().flat_map(|chunk| {
        (0..chunk.len()).map(|row| {
            let values: Vec<_> = chunk
                .columns()
                .iter()
                .map(|column| column.get_value(row))
                .collect();
            values.try_into().map_err(|_| {
                Error::new(
                    ErrorKind::Io,
                    "The Quack server described its catalog in an unknown way",
                )
            })
        })
    })
}

impl CatalogBackend for QuackCatalog {
    fn catalog_type(&self) -> &str {
        TYPE
    }

    fn default_schema(&self) -> &[u8] {
        DEFAULT_SCHEMA.as_bytes()
    }

    /// What the server stores is not known here.
    fn database_size(&self, _: &Arc<FunctionClient>) -> Result<Option<u64>> {
        Ok(Some(0))
    }

    fn server(&self) -> Option<&dyn RemoteServer> {
        Some(self)
    }

    fn scan(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        kind: CatalogType,
        schema: &SchemaKey,
    ) -> Result<Vec<Arc<CatalogEntry>>> {
        if !matches!(kind, CatalogType::Schema | CatalogType::Table | CatalogType::View) {
            return Ok(Vec::new());
        }
        let snapshot = self.snapshot_in(client, transaction)?;
        Ok(if kind == CatalogType::Schema {
            let schemas = snapshot.schemas(schema);
            schemas
                .into_iter()
                .flat_map(|map| map.iter())
                .map(|(_, schema)| Arc::clone(&schema.entry))
                .collect()
        } else {
            // Tables and views are one set, as in a native schema.
            let tables = snapshot.schema(schema).map(|schema| &schema.tables);
            tables
                .into_iter()
                .flat_map(|map| map.iter())
                .map(|(_, entry)| Arc::clone(entry))
                .collect()
        })
    }

    fn lookup(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        kind: CatalogType,
        schema: &SchemaKey,
        name: &[u8],
    ) -> Result<Option<Arc<CatalogEntry>>> {
        Ok(match kind {
            CatalogType::TableFunction | CatalogType::TableMacro if name.eq_ignore_ascii_case(b"query") => {
                Some(self.query_macro()?)
            }
            CatalogType::Schema => {
                let snapshot = self.snapshot_in(client, transaction)?;
                let schemas = snapshot.schemas(schema);
                schemas
                    .and_then(|schemas| schemas.get(name))
                    .map(|schema| Arc::clone(&schema.entry))
            }
            CatalogType::Table | CatalogType::View => {
                let snapshot = self.snapshot_in(client, transaction)?;
                let schema = snapshot.schema(schema);
                schema.and_then(|schema| schema.tables.get(name)).map(Arc::clone)
            }
            _ => None,
        })
    }

    fn create(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        info: &CreateInfo,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        let unsupported = |what| Err(Error::not_implemented(format!("{what} not implemented yet")));
        let entry = match &info.kind {
            CreateInfoKind::Schema(_) => {
                self.check_parents(client, transaction, &info.schema)?;
                self.schema_entry(&info.schema)?
            }
            CreateInfoKind::Table(table) => self.table_entry(
                &info.schema,
                table.table.clone(),
                TableEntry::from_create_info(table),
            )?,
            CreateInfoKind::View(view) => self.view(&info.schema, &view.view_name)?,
            CreateInfoKind::Index(_) => return unsupported("BindCreateIndex"),
            CreateInfoKind::Macro(_) | CreateInfoKind::TableMacro(_) => return unsupported("CreateFunction"),
            CreateInfoKind::Sequence(_) => return unsupported("CreateSequence"),
            CreateInfoKind::Type(_) => return unsupported("CreateType"),
            CreateInfoKind::Trigger(_) => {
                return Err(Error::not_implemented(
                    "Triggers are not supported for this table type",
                ));
            }
            CreateInfoKind::Secret(_) => return unsupported("CreateSecret"),
        };
        self.write(client, transaction)?
            .change_catalog(remote_sql(info)?)?;
        Ok(Some(Arc::new(entry)))
    }

    fn drop_entry(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        info: &DropInfo,
    ) -> Result<()> {
        use roastedduck_ast::CatalogType::{SchemaEntry, TableEntry, ViewEntry};
        if !matches!(info.catalog_type, SchemaEntry | TableEntry | ViewEntry) {
            return Err(Error::not_implemented("Drop not supported yet for this entry"));
        }
        let mut info = info.clone();
        info.catalog.clear();
        let sql = info
            .to_sql_bytes()
            .ok_or_else(|| Error::internal("a DROP statement without SQL"))?;
        self.write(client, transaction)?.change_catalog(sql)
    }

    fn create_table_as_plan(&self, info: &CreateInfo) -> Result<Option<Box<dyn Any + Send + Sync>>> {
        let CreateInfoKind::Table(table) = &info.kind else {
            return Err(Error::internal("CREATE TABLE AS without a table"));
        };
        let catalog = self.own()?;
        let target = insert::Target {
            name: table.table.clone(),
            remote_name: remote_name(&info.schema, &table.table),
            create: Some(remote_sql(info)?),
        };
        Ok(Some(Box::new(RemoteInsertPlan(Box::new(move |input| {
            insert::plan(catalog, target, input)
        })))))
    }

    fn alter(&self, _: &Arc<FunctionClient>, _: &Transaction, _: &AlterInfo) -> Result<()> {
        Err(Error::not_implemented("Alter not implemented yet, Alter!"))
    }
}

impl RemoteServer for QuackCatalog {
    fn display_name(&self) -> ByteString {
        self.uri().into()
    }

    /// A `BEGIN` of the user must not end up in a transaction that was begun for it.
    fn execute_text(&self, sql: ByteString) -> Result<ParsedExpression> {
        self.query_call(sql, &[("use_transaction", false)])
    }

    fn pushdown(&self) -> Option<&dyn RemotePushdown> {
        Some(self)
    }
}

impl RemotePushdown for QuackCatalog {
    /// `query` is a function of this catalog, which sends its argument itself.
    fn refusal(&self, _: &dyn Any, part: RemotePart) -> Option<String> {
        let RemotePart::Table(table) = part else {
            return None;
        };
        let TableRefKind::TableFunction(function) = &table.kind else {
            return None;
        };
        let ParsedExpressionKind::Function(call) = &function.function.kind else {
            return None;
        };
        call.qualified_name
            .name()
            .eq_ignore_ascii_case("query")
            .then(|| "table reference not supported: query".into())
    }

    fn execute_query(&self, _: &dyn Any, node: QueryNode) -> Result<TableRef> {
        let call = self.query_call(node.to_sql_bytes(), &[("use_transaction", true)])?;
        Ok(function_table(call))
    }

    fn execute_definition(&self, _: &dyn Any, statement: SqlStatementKind) -> Result<TableRef> {
        let sql = match &statement {
            SqlStatementKind::Create(info) => info.to_sql(),
            SqlStatementKind::Drop(info) => info.to_sql_bytes(),
            SqlStatementKind::Alter(info) => info.to_sql_bytes(),
            _ => None,
        };
        let sql = sql.ok_or_else(|| Error::internal("a definition without SQL"))?;
        let flags = [("use_transaction", true), ("refresh_catalog", true)];
        Ok(function_table(self.query_call(sql, &flags)?))
    }
}

impl QuackCatalog {
    /// The call that has the server run `sql`.
    fn query_call(&self, sql: ByteString, flags: &[(&str, bool)]) -> Result<ParsedExpression> {
        let mut arguments = vec![
            FunctionArgument::new(ParsedExpression::string_constant(self.native()?.name().as_ref())),
            FunctionArgument::new(ParsedExpression::string_constant(sql)),
        ];
        arguments.extend(flags.iter().map(|(name, value)| {
            FunctionArgument::from_child(ParsedExpression::boolean_constant(*value).with_alias(*name))
        }));
        Ok(ParsedExpression::function_with_arguments(
            QualifiedName::new("quack_query_by_name"),
            arguments,
        ))
    }

    fn own(&self) -> Result<Arc<Self>> {
        self.own
            .upgrade()
            .ok_or_else(|| Error::internal("a Quack catalog is used after its end"))
    }

    /// The newest snapshot for a statement of `transaction`, which takes note that it saw it.
    fn snapshot_in(&self, client: &Arc<FunctionClient>, transaction: &Transaction) -> Result<Arc<Snapshot>> {
        RemoteTransaction::of(self.own()?, client, transaction)?;
        self.snapshot(client)
    }

    /// The part at the server of a transaction that writes there.
    pub(super) fn write(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
    ) -> Result<Arc<RemoteTransaction>> {
        let native = self.native()?;
        transaction.modify_database(native.name(), None, native.locks(), false, false)?;
        RemoteTransaction::of(self.own()?, client, transaction)
    }

    /// Finds a wrong path before the server creates something.
    fn check_parents(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        schema: &SchemaKey,
    ) -> Result<()> {
        let snapshot = self.snapshot_in(client, transaction)?;
        let path = schema.path();
        for depth in 1..path.len() {
            if snapshot.schema(&SchemaKey::from_path(&path[..depth])).is_none() {
                return Err(Error::catalog(byte_format!(
                    "Cannot create nested schema \"{}\": parent schema \"{}\" does not exist",
                    schema.leaf(),
                    path[depth - 1]
                )));
            }
        }
        Ok(())
    }
}

/// A table of the server (`QuackTableCatalogEntry`).
#[derive(Debug)]
struct QuackTable {
    /// The catalog has the table in its snapshot.
    catalog: Weak<QuackCatalog>,
    connection: Arc<ClientConnection>,
    name: ByteString,
    /// Its name at the server.
    remote_name: ByteString,
    types: Vec<LogicalType>,
}

impl TableBackend for QuackTable {
    fn scan(&self, _: &Arc<FunctionClient>, _: &Transaction) -> Result<BackendScan> {
        let (function, bind_data) = scan::table_scan(
            Arc::clone(&self.connection),
            self.remote_name.clone(),
            self.types.clone(),
        );
        Ok(BackendScan {
            function,
            bind_data: Some(bind_data),
            virtual_columns: scan::virtual_columns(),
        })
    }

    /// The table is stored on the server.
    fn has_storage_info(&self, _: &Arc<FunctionClient>, _: &Transaction) -> Result<bool> {
        Ok(false)
    }

    fn insert_plan(&self) -> Option<Box<dyn Any + Send + Sync>> {
        let catalog = self.catalog.upgrade()?;
        let target = insert::Target {
            name: self.name.clone(),
            remote_name: self.remote_name.clone(),
            create: None,
        };
        Some(Box::new(RemoteInsertPlan(Box::new(move |input| {
            insert::plan(catalog, target, input)
        }))))
    }

    fn validate_insert(&self, returning: bool) -> Result<()> {
        if returning {
            return Err(Error::not_implemented(
                "RETURNING not yet supported for QUACK_INSERT",
            ));
        }
        Ok(())
    }

    fn validate_update(&self, _returning: bool, _defaults: bool) -> Result<()> {
        Err(Error::not_implemented("PlanUpdate not implemented yet"))
    }

    fn validate_delete(&self, _returning: bool) -> Result<()> {
        Err(Error::not_implemented("PlanDelete not implemented yet"))
    }

    fn validate_merge(&self, returning: bool) -> Result<()> {
        if returning {
            return Err(Error::not_implemented(
                "RETURNING clause not yet supported for MERGE INTO for database type \"quack\"",
            ));
        }
        // The actions are checked one by one, and the scan for their rows fails.
        Ok(())
    }
}
