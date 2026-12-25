//! The catalog of an attached database (`postgres_catalog.cpp`, `postgres_schema_entry.cpp`).
//! Entries are read from the server when they are used; the server owns all data.
use roastedduck_ast::{
    AlterInfo, AlterInfoKind, AlterTableInfo, CreateInfo, CreateInfoKind, DropInfo, OnCreateConflict,
    OnEntryNotFound, SchemaKey, TableColumnType,
};
use roastedduck_buffer::BufferManager;
use roastedduck_catalog::backend::{CatalogBackend, RemoteServer};
use roastedduck_catalog::{Catalog, CatalogEntry, CatalogType, EntryKind, TableEntry, Transaction};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_postgres::TextResult;
use roastedduck_postgres::pool::{Config, Pool};
use roastedduck_postgres::types::PostgresType;
use roastedduck_types::LogicalType;
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Mutex, Weak};

use super::attach::{AttachConfig, TextMode};
use super::auth::{Endpoint, with_oauth};
use super::connection::Connection;
use super::pushdown::{Changed, Pushdown, Server};
use super::settings::{self, QueryMode};
use super::transaction::{Participant, PgTransaction};
use super::version::Version;

pub(super) mod ddl;
mod names;
mod queries;
mod schemas;
pub(super) mod table;
pub(super) mod tables;
mod user_types;

use schemas::{Schema, SchemaSet};
use table::{ColumnDefault, PgColumn, PgTable};
use user_types::without_alias;

/// The schema that DuckDB takes when a statement names none.
const DUCKDB_SCHEMA: &str = "main";

#[derive(Debug)]
pub(crate) struct PgCatalog {
    own: Weak<Self>,
    native: Weak<Catalog>,
    pub(crate) pool: Arc<Pool>,
    endpoint: Arc<Endpoint>,
    buffers: BufferManager,
    read_only: bool,
    pub(super) version: Version,
    isolation: &'static str,
    text_mode: TextMode,
    /// The schemas that the database has, or all.
    schemas_to_load: Vec<String>,
    default_schema: String,
    connect_display: String,
    pushdown: Option<Pushdown>,
    schemas: SchemaSet,
    /// Held while types are read, see [`user_types::TypeSet`].
    types_lock: Mutex<()>,
}

impl PgCatalog {
    /// Connects to the server, so that an address that is wrong shows when it is attached.
    pub fn new(
        native: &Arc<Catalog>,
        endpoint: Arc<Endpoint>,
        config: &AttachConfig,
        pool: Config,
        buffers: BufferManager,
        read_only: bool,
        client: &Arc<FunctionClient>,
    ) -> Result<Arc<Self>> {
        let pool = Pool::new(pool, endpoint.factory()?)?;
        let interrupted = client.interrupt_flag();
        let lease = with_oauth(client, || pool.acquire(interrupted.as_deref()))?;
        let version = Version::read(lease.session()?, client);
        let connection = Connection::new(lease, client.clone(), buffers.clone());
        let pushdown = Pushdown::new(client, version, read_only, config.text_mode, |sql| {
            connection.query(sql)
        })?;
        drop(connection);
        let default_schema = config.schemas.first().map_or("public", String::as_str).to_owned();
        Ok(Arc::new_cyclic(|own| Self {
            own: own.clone(),
            native: Arc::downgrade(native),
            pool,
            endpoint,
            buffers,
            read_only,
            version,
            isolation: config.isolation,
            text_mode: config.text_mode,
            schemas_to_load: config.schemas.clone(),
            default_schema,
            connect_display: config.connect_display.clone(),
            pushdown,
            schemas: SchemaSet::default(),
            types_lock: Mutex::default(),
        }))
    }

    fn native(&self) -> Result<Arc<Catalog>> {
        self.native
            .upgrade()
            .ok_or_else(|| Error::internal("Postgres catalog has closed"))
    }

    /// The name under which the database is attached.
    pub(super) fn name(&self) -> Result<String> {
        let name = self.native()?.name();
        std::str::from_utf8(&name)
            .map(str::to_owned)
            .map_err(|_| Error::invalid_input("Invalid UTF-8 in the name of a Postgres database"))
    }

    pub(super) fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Tells the engine that the transaction writes to this database: it can write to one.
    pub(super) fn mark_write(&self, transaction: &Transaction) -> Result<()> {
        if self.read_only {
            return Err(Error::binder("Cannot modify a read-only Postgres database"));
        }
        let native = self.native()?;
        transaction.modify_database(native.name(), None, native.locks(), false, false)
    }

    pub(super) fn default_schema_name(&self) -> &str {
        &self.default_schema
    }

    /// What the server can do for statements, if they may run there.
    pub(super) fn pushdown_server(&self) -> Option<&Server> {
        self.pushdown.as_ref().map(Pushdown::server)
    }

    pub(super) fn has_parallel_scans(&self) -> bool {
        self.pushdown.as_ref().is_some_and(Pushdown::has_parallel_scans)
    }

    /// Reads an entry again when it is used next.
    pub(super) fn forget(&self, changed: Changed, schema: &str, name: &str) {
        if changed == Changed::Schema {
            return self.schemas.forget(name);
        }
        let Some(schema) = self.schemas.known(schema) else {
            return;
        };
        match changed {
            Changed::Table => schema.tables.forget(name),
            Changed::Tables => schema.tables.clear(),
            Changed::Index => schema.with_indexes(|indexes| indexes.remove(name)),
            Changed::Type => schema.types.forget(name),
            Changed::Schema => {}
        }
    }

    /// The server's side of a transaction, with a connection of its own.
    pub(super) fn transaction(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
    ) -> Result<Arc<PgTransaction>> {
        let catalog = self.native()?;
        let participant = transaction.participant(&catalog.name(), || {
            let interrupted = client.interrupt_flag();
            let lease = with_oauth(client, || self.pool.acquire(interrupted.as_deref()))?;
            let transaction = PgTransaction::new(
                lease,
                client.clone(),
                self.buffers.clone(),
                self.isolation,
                self.read_only,
            );
            Ok(Arc::new(Participant {
                transaction,
                catalog: self.own.clone(),
            }))
        })?;
        participant
            .as_any()
            .downcast_ref::<Participant>()
            .map(|participant| participant.transaction.clone())
            .ok_or_else(|| Error::internal("Postgres catalog has another transaction participant"))
    }

    /// The server's side of the transaction that the client is in.
    pub(super) fn current(&self, client: &Arc<FunctionClient>) -> Result<Arc<PgTransaction>> {
        let transaction = client
            .active_transaction()
            .ok_or_else(|| Error::internal("Postgres operation without active transaction"))?;
        let transaction = transaction
            .downcast_ref::<Transaction>()
            .ok_or_else(|| Error::internal("Invalid Postgres transaction state"))?;
        self.transaction(client, transaction)
    }

    pub(crate) fn checkpoint(&self, client: &Arc<FunctionClient>, transaction: &Transaction) -> Result<()> {
        self.transaction(client, transaction)?
            .query("CHECKPOINT")
            .map(drop)
    }

    /// Runs a query on a connection that is not that of the transaction.
    fn query_apart(&self, client: &Arc<FunctionClient>, sql: &str) -> Result<TextResult> {
        let interrupted = client.interrupt_flag();
        let lease = with_oauth(client, || self.pool.acquire(interrupted.as_deref()))?;
        Connection::new(lease, client.clone(), self.buffers.clone()).query(sql)
    }

    pub(super) fn buffers(&self) -> &BufferManager {
        &self.buffers
    }

    /// The transaction's isolation level, as SQL has it.
    pub(super) fn isolation(&self) -> &'static str {
        self.isolation
    }

    /// Whether the server shall send text (`PostgresCatalog::UseTextProtocol`).
    pub(super) fn uses_text(&self, mode: QueryMode, client: &FunctionClient) -> bool {
        mode.is_text(self.text_mode, self.version, client)
    }

    /// Whether binary rows are tried first where nobody has chosen, as Redshift can send them
    /// for some types (`UseBinaryPlainQueryWithTextFallback`).
    pub(super) fn tries_binary(&self, mode: QueryMode, client: &FunctionClient) -> bool {
        mode == QueryMode::Auto
            && self.text_mode == TextMode::Auto
            && !settings::flag(client, "pg_use_text_protocol", false)
            && self.version.redshift()
    }

    fn reads_text(&self, client: &FunctionClient) -> Result<bool> {
        Ok(self.uses_text(QueryMode::of(client)?, client))
    }

    pub(crate) fn clear_cache(&self) {
        self.schemas.clear();
    }

    /// Gives up the connections: a prepared statement can hold the catalog for longer.
    pub fn close(&self) {
        self.pool.shutdown();
    }

    /// The server as a prompt shows it (`GetConnectDisplay`).
    pub(super) fn connect_display(&self) -> String {
        if self.connect_display.is_empty() {
            self.endpoint.display_name()
        } else {
            self.connect_display.clone()
        }
    }

    /// `name` is empty for the default schema.
    fn schema(&self, pg: &PgTransaction, name: &str) -> Result<Option<Arc<Schema>>> {
        if name == "pg_temp" {
            return self.schemas.get(self, pg, &pg.temporary_schema()?);
        }
        let name = if name.is_empty() {
            &self.default_schema
        } else {
            name
        };
        let schema = self.schemas.get(self, pg, name)?;
        if schema.is_none() && name == DUCKDB_SCHEMA {
            return self.schemas.get(self, pg, &self.default_schema);
        }
        Ok(schema)
    }

    /// The schema of a statement that needs one.
    fn required_schema(&self, pg: &PgTransaction, name: &SchemaKey) -> Result<Arc<Schema>> {
        let name = name.leaf();
        let name = utf8(&name)?;
        self.schema(pg, name)?
            .ok_or_else(|| Error::binder(format!("Schema with name \"{name}\" not found")))
    }

    fn entry(
        &self,
        pg: &PgTransaction,
        schema: &Schema,
        kind: CatalogType,
        name: &str,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        match kind {
            CatalogType::Table | CatalogType::View => schema.tables.get(self, pg, name),
            CatalogType::Type => self.type_entry(pg, schema, name),
            CatalogType::Index => Ok(schema.with_indexes(|indexes| indexes.get(name).cloned())),
            _ => Ok(None),
        }
    }

    /// Drops an entry at the server and forgets it. `schema` is `None` for a schema.
    fn drop_at_server(
        &self,
        pg: &PgTransaction,
        kind: CatalogType,
        schema: Option<&Schema>,
        name: &str,
        if_exists: bool,
        cascade: bool,
    ) -> Result<()> {
        let schema_name = schema.map_or("", |schema| &schema.name);
        pg.define(&ddl::drop_entry(kind, schema_name, name, if_exists, cascade)?)?;
        match (kind, schema) {
            (CatalogType::Table | CatalogType::View, Some(schema)) => schema.tables.dropped(pg, name)?,
            (CatalogType::Type, Some(schema)) => schema.types.forget(name),
            (CatalogType::Index, Some(schema)) => {
                schema.with_indexes(|indexes| indexes.remove(name));
            }
            _ => self.schemas.forget(name),
        }
        Ok(())
    }

    fn create_schema(
        &self,
        pg: &PgTransaction,
        name: &str,
        on_conflict: OnCreateConflict,
    ) -> Result<Arc<CatalogEntry>> {
        if let Some(existing) = self.schemas.get(self, pg, name)? {
            match on_conflict {
                OnCreateConflict::ReplaceOnConflict => {
                    self.drop_at_server(pg, CatalogType::Schema, None, name, true, false)?;
                }
                OnCreateConflict::IgnoreOnConflict => return Ok(existing.entry.clone()),
                _ => {
                    return Err(Error::binder(format!(
                        "Failed to create schema \"{name}\": schema already exists"
                    )));
                }
            }
        }
        let if_not_exists = on_conflict == OnCreateConflict::IgnoreOnConflict;
        pg.define(&ddl::create_schema(name, if_not_exists))?;
        Ok(self.schemas.create(self, pg, name)?.entry.clone())
    }

    fn create_table(
        &self,
        pg: &PgTransaction,
        schema: &Schema,
        table: &roastedduck_ast::CreateTableInfo,
        on_conflict: OnCreateConflict,
    ) -> Result<Arc<CatalogEntry>> {
        let mut info = table.clone();
        let name = utf8(&table.table)?;
        pg.define(&ddl::create_table(&schema.name, &mut info, on_conflict)?)?;
        let mut columns = Vec::with_capacity(info.columns.columns.len());
        for column in &mut info.columns.columns {
            column.logical_type = without_alias(std::mem::take(&mut column.logical_type))?;
            columns.push(PgColumn {
                name: utf8(&column.name)?.to_owned(),
                logical_type: column.logical_type.clone(),
                postgres: PostgresType::created(&column.logical_type),
                type_name: None,
                default: match (&column.expression, column.category) {
                    (_, TableColumnType::Generated) => ColumnDefault::Generated,
                    (Some(_), _) => ColumnDefault::Value,
                    (None, _) => ColumnDefault::None,
                },
            });
        }
        let mut entry = TableEntry::from_create_info(&info);
        entry.backend = Some(Arc::new(PgTable {
            catalog: self.own.clone(),
            schema: schema.name.clone(),
            name: name.to_owned(),
            columns,
            pages: Arc::new(AtomicI64::new(0)),
        }));
        let entry = self.native()?.new_entry(name, EntryKind::Table(entry));
        schema.tables.create(pg, name, entry)
    }

    fn create_view(
        &self,
        pg: &PgTransaction,
        schema: &Schema,
        info: &CreateInfo,
        view: &roastedduck_ast::CreateViewInfo,
    ) -> Result<Arc<CatalogEntry>> {
        if info.sql.is_empty() {
            return Err(Error::binder(
                "Cannot create view in Postgres that originated from an empty SQL statement",
            ));
        }
        let name = utf8(&view.view_name)?;
        if info.on_conflict != OnCreateConflict::ErrorOnConflict
            && let Some(existing) = schema.tables.get(self, pg, name)?
        {
            if info.on_conflict == OnCreateConflict::IgnoreOnConflict {
                return Ok(existing);
            }
            self.drop_at_server(pg, CatalogType::View, Some(schema), name, true, false)?;
        }
        pg.define(&ddl::create_view(&schema.name, view)?)?;
        schema
            .tables
            .reload(self, pg, name)?
            .ok_or_else(|| Error::internal("Postgres does not list the view that it created"))
    }

    fn create_index(
        &self,
        pg: &PgTransaction,
        schema: &Schema,
        info: &CreateInfo,
        index: &roastedduck_ast::CreateIndexInfo,
    ) -> Result<Arc<CatalogEntry>> {
        let name = utf8(&index.name)?;
        if let Some(existing) = schema.with_indexes(|indexes| indexes.get(name).cloned()) {
            match info.on_conflict {
                OnCreateConflict::IgnoreOnConflict => return Ok(existing),
                OnCreateConflict::ReplaceOnConflict => {
                    self.drop_at_server(pg, CatalogType::Index, Some(schema), name, true, false)?;
                }
                _ => {
                    return Err(Error::binder(format!(
                        "Index with name \"{name}\" already exists in schema \"{}\"",
                        schema.name
                    )));
                }
            }
        }
        let table = schema
            .tables
            .get(self, pg, utf8(&index.table)?)?
            .ok_or_else(|| Error::catalog("Postgres index table does not exist"))?;
        let mut index = index.clone();
        table.name().clone_into(&mut index.table);
        pg.define(&ddl::create_index(&schema.name, utf8(table.name())?, &mut index)?)?;
        let entry = roastedduck_catalog::IndexEntry {
            info: index,
            schema: SchemaKey::new(schema.name.as_str()),
            storage: None,
            sql: info.sql.clone(),
        };
        schema.add_index(self, entry)
    }
}

impl CatalogBackend for PgCatalog {
    fn catalog_type(&self) -> &'static str {
        "postgres"
    }
    fn default_schema(&self) -> &[u8] {
        self.default_schema.as_bytes()
    }

    fn server(&self) -> Option<&dyn RemoteServer> {
        Some(self)
    }

    fn stored_type(&self, ty: &LogicalType) -> LogicalType {
        roastedduck_postgres::types::stored_type(ty)
    }
    fn database_size(&self, client: &Arc<FunctionClient>) -> Result<Option<u64>> {
        let result = self
            .current(client)?
            .query("SELECT pg_database_size(current_database());")?;
        Ok(result.get(0, 0).and_then(|size| size.parse().ok()))
    }

    fn scan(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        kind: CatalogType,
        schema: &SchemaKey,
    ) -> Result<Vec<Arc<CatalogEntry>>> {
        // Postgres schemas do not nest.
        if schema.is_nested() || kind == CatalogType::Schema && !schema.is_empty() {
            return Ok(Vec::new());
        }
        let pg = self.transaction(client, transaction)?;
        if kind == CatalogType::Schema {
            let schemas = self.schemas.all(self, &pg)?;
            return Ok(schemas.iter().map(|schema| schema.entry.clone()).collect());
        }
        let Some(schema) = self.schema(&pg, utf8(&schema.leaf())?)? else {
            return Ok(Vec::new());
        };
        match kind {
            CatalogType::Table | CatalogType::View => schema.tables.all(self, &pg),
            CatalogType::Type => self.type_entries(&pg, &schema),
            CatalogType::Index => Ok(schema.with_indexes(|indexes| indexes.values().cloned().collect())),
            _ => Ok(Vec::new()),
        }
    }

    fn lookup(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        kind: CatalogType,
        schema: &SchemaKey,
        name: &[u8],
    ) -> Result<Option<Arc<CatalogEntry>>> {
        if schema.is_nested() || kind == CatalogType::Schema && !schema.is_empty() {
            return Ok(None);
        }
        let known = matches!(
            kind,
            CatalogType::Schema
                | CatalogType::Table
                | CatalogType::View
                | CatalogType::Type
                | CatalogType::Index
        );
        // The server has no name that is not text.
        let (true, Ok(name)) = (known, std::str::from_utf8(name)) else {
            return Ok(None);
        };
        let pg = self.transaction(client, transaction)?;
        if kind == CatalogType::Schema {
            return Ok(self.schema(&pg, name)?.map(|schema| schema.entry.clone()));
        }
        match self.schema(&pg, utf8(&schema.leaf())?)? {
            Some(schema) => self.entry(&pg, &schema, kind, name),
            None => Ok(None),
        }
    }

    fn create(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        info: &CreateInfo,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        self.mark_write(transaction)?;
        let pg = self.transaction(client, transaction)?;
        if matches!(info.kind, CreateInfoKind::Schema(_)) {
            let name = info.schema.leaf();
            return self.create_schema(&pg, utf8(&name)?, info.on_conflict).map(Some);
        }
        let schema = self.required_schema(&pg, &info.schema)?;
        let replace = info.on_conflict == OnCreateConflict::ReplaceOnConflict;
        match &info.kind {
            CreateInfoKind::Table(table) => {
                if replace {
                    let name = utf8(&table.table)?;
                    self.drop_at_server(&pg, CatalogType::Table, Some(&schema), name, true, false)?;
                }
                self.create_table(&pg, &schema, table, info.on_conflict)
            }
            CreateInfoKind::View(view) => self.create_view(&pg, &schema, info, view),
            CreateInfoKind::Type(ty) => {
                let name = utf8(&ty.name)?;
                if replace {
                    self.drop_at_server(&pg, CatalogType::Type, Some(&schema), name, true, false)?;
                }
                pg.define(&ddl::create_type(name, &ty.logical_type)?)?;
                schema.types.create(self, &schema, name, &ty.logical_type)
            }
            CreateInfoKind::Index(index) => self.create_index(&pg, &schema, info, index),
            _ => Err(ddl::unsupported(info)),
        }
        .map(Some)
    }

    fn drop_entry(
        &self,
        client: &Arc<FunctionClient>,
        transaction: &Transaction,
        info: &DropInfo,
    ) -> Result<()> {
        let kind = CatalogType::from_ast(info.catalog_type)
            .ok_or_else(|| Error::not_implemented("This DROP operation is not implemented for Postgres"))?;
        self.mark_write(transaction)?;
        let pg = self.transaction(client, transaction)?;
        let schema = if kind == CatalogType::Schema {
            None
        } else {
            Some(self.required_schema(&pg, &info.schema)?)
        };
        let if_exists = info.if_not_found == OnEntryNotFound::ReturnNull;
        let name = utf8(&info.name)?;
        self.drop_at_server(&pg, kind, schema.as_deref(), name, if_exists, info.cascade)
    }

    fn alter(&self, client: &Arc<FunctionClient>, transaction: &Transaction, info: &AlterInfo) -> Result<()> {
        let AlterInfoKind::AlterTable(alter) = &info.kind else {
            return Err(Error::binder("Only altering tables is supported for now"));
        };
        let pg = self.transaction(client, transaction)?;
        let schema = self.required_schema(&pg, &info.schema)?;
        let entry = schema.tables.get(self, &pg, utf8(&info.name)?)?;
        // The server's name of a column can differ in case from that in the statement.
        let column_name = |name: &ByteString| -> Result<String> {
            let known = entry.as_ref().and_then(|entry| {
                let EntryKind::Table(table) = &entry.kind else {
                    return None;
                };
                let (index, _) = table.column(name)?;
                let backend = table.backend.as_ref()?;
                let columns = &(&**backend as &dyn std::any::Any)
                    .downcast_ref::<PgTable>()?
                    .columns;
                Some(columns.get(index)?.name.clone())
            });
            known.map_or_else(|| Ok(utf8(name)?.to_owned()), Ok)
        };
        let change = match alter {
            AlterTableInfo::RenameTable(rename) => ddl::rename_table(utf8(&rename.new_table_name)?),
            AlterTableInfo::RenameColumn(rename) => {
                ddl::rename_column(&column_name(&rename.old_name)?, utf8(&rename.new_name)?)
            }
            AlterTableInfo::AddColumn(add) => ddl::add_column(&add.new_column, add.if_column_not_exists)?,
            AlterTableInfo::RemoveColumn(remove) => {
                ddl::drop_column(&column_name(&remove.removed_column)?, remove.if_column_exists)
            }
            _ => {
                return Err(Error::binder(
                    "Unsupported ALTER TABLE type - Postgres tables only support RENAME TABLE, RENAME COLUMN, ADD COLUMN and DROP COLUMN",
                ));
            }
        };
        self.mark_write(transaction)?;
        let name = entry.as_ref().map_or(&info.name, |entry| entry.name());
        pg.define(&format!(
            "ALTER TABLE {}.{}{change}",
            super::identifier(&schema.name),
            super::identifier(utf8(name)?)
        ))?;
        schema.tables.clear();
        Ok(())
    }
}

fn utf8(value: &ByteString) -> Result<&str> {
    value
        .to_str()
        .map_err(|_| Error::invalid_input("Invalid UTF-8 in Postgres identifier"))
}
