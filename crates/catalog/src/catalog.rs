use std::sync::{Arc, OnceLock};

use roastedduck_ast::{OnCreateConflict, SchemaKey};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::{AggregateFunctionSet, ScalarFunctionSet, TableFunctionSet};
use roastedduck_types::Value;
use roastedduck_types::identifier::write_quoted_bytes;

use crate::{
    CatalogEntry, CatalogName, CatalogSet, CatalogType, EntryKind, SchemaEntry, StorageHook, Transaction,
};

mod triggers;
pub use triggers::base_table_name;

/// The schema new objects go to when none is given.
pub const DEFAULT_SCHEMA: &str = "main";
/// The name of a connection's catalog of temporary objects (`TEMP_CATALOG`).
pub const TEMP_CATALOG: &str = "temp";

/// A table that the foreign keys of a dropped (or replaced) table reference, by name, with
/// the dependencies it stores once it loses the reference.
pub type ReferencedDependencies = (ByteString, Vec<roastedduck_ast::LogicalDependency>);

/// One attached database's catalog (DuckDB's `DuckCatalog`).
#[derive(Debug)]
pub struct Catalog {
    backend: OnceLock<Arc<dyn crate::backend::CatalogBackend>>,
    name: CatalogName,
    schemas: Arc<CatalogSet>,
    /// Where the database's tables keep their data.
    io: OnceLock<Arc<roastedduck_storage::TableIoManager>>,
    /// The WAL changes to this database are logged to (database files only).
    wal: OnceLock<Arc<roastedduck_storage::wal::WriteAheadLog>>,
    /// The object id of the database (`AttachedDatabase::oid`; 0 for `system`).
    oid: OnceLock<u64>,
    /// Ordinary attached databases have an entry identity while initializing their
    /// catalog/storage; `FinalizeAttach` replaces it with the registered identity.
    provisional_oid: u64,
    /// How the database is attached, for `duckdb_databases()`.
    attach_info: OnceLock<AttachedInfo>,
    /// The table the catalog's name refers to, as (schema, name) (`DEFAULT_TABLE`;
    /// DuckDB's `Catalog::default_table`).
    default_table: std::sync::Mutex<Option<(SchemaKey, ByteString)>>,
    default_entries: Arc<std::sync::Mutex<Vec<(ByteString, ByteString, DefaultEntryKind)>>>,
    /// The storage of a database file (unset in memory), for `pragma_metadata_info`.
    storage: OnceLock<std::sync::Weak<roastedduck_storage::storage_manager::StorageManager>>,
    /// The extension whose entries are being registered ([`Catalog::register_extension`]).
    registering_extension: std::sync::Mutex<ByteString>,
    /// The locks transactions writing to the database hold and checkpoints take.
    locks: roastedduck_storage::checkpoint_lock::DatabaseLocks,
}

/// How a database is attached (the parts of DuckDB's `AttachedDatabase` the catalog
/// functions show).
#[derive(Clone, Debug, Default)]
pub struct AttachedInfo {
    /// The database file, empty for an in-memory database.
    pub path: ByteString,
    pub read_only: bool,
    /// Left out of catalog listings (`HIDDEN`).
    pub hidden: bool,
    /// The ATTACH options the database keeps, as text (`AttachedDatabase::GetAttachOptions`).
    pub options: Vec<(ByteString, ByteString)>,
    /// `AttachedDatabase::tags` (the file's `storage_version`).
    pub tags: Vec<(String, String)>,
    /// The cipher of an encrypted database (`DuckCatalog::GetEncryptionCipher`), `None`
    /// for a plain one.
    pub cipher: Option<String>,
}

#[derive(Clone, Debug)]
enum DefaultEntryKind {
    View(crate::ViewEntry),
    Macro(crate::MacroEntry),
    TableMacro(crate::MacroEntry),
}

impl DefaultEntryKind {
    fn into_entry_kind(self) -> EntryKind {
        match self {
            Self::View(value) => EntryKind::View(value),
            Self::Macro(value) => EntryKind::Macro(value),
            Self::TableMacro(value) => EntryKind::TableMacro(value),
        }
    }
}

impl Catalog {
    /// A catalog containing the empty `main` schema.
    pub fn new(name: impl Into<ByteString>) -> Result<Self> {
        Self::with_oid_allocator(name, Arc::default())
    }

    pub fn with_oid_allocator(
        name: impl Into<ByteString>,
        allocator: Arc<crate::OidAllocator>,
    ) -> Result<Self> {
        Self::with_registration(name, allocator, true, true)
    }

    pub fn unregistered(name: impl Into<ByteString>, allocator: Arc<crate::OidAllocator>) -> Result<Self> {
        Self::with_registration(name, allocator, false, true)
    }

    pub fn unregistered_remote(
        name: impl Into<ByteString>,
        allocator: Arc<crate::OidAllocator>,
    ) -> Result<Self> {
        Self::with_registration(name, allocator, false, false)
    }

    fn with_registration(
        name: impl Into<ByteString>,
        allocator: Arc<crate::OidAllocator>,
        registered: bool,
        native_schema: bool,
    ) -> Result<Self> {
        let name = CatalogName::with_oid_allocator(name.into(), allocator);
        let provisional_oid = if registered { 0 } else { name.next_oid() };
        let catalog = Self {
            locks: roastedduck_storage::checkpoint_lock::DatabaseLocks::new(name.database()),
            backend: OnceLock::new(),
            schemas: Arc::new(CatalogSet::new(&name, SchemaKey::default())),
            name,
            io: OnceLock::new(),
            wal: OnceLock::new(),
            oid: OnceLock::new(),
            provisional_oid,
            attach_info: OnceLock::new(),
            default_table: std::sync::Mutex::default(),
            default_entries: Arc::default(),
            storage: OnceLock::new(),
            registering_extension: std::sync::Mutex::default(),
        };
        if registered && !catalog.name().eq_ignore_ascii_case(b"system") {
            catalog.finalize_registration();
        }
        if native_schema {
            let mut main = catalog.new_entry(
                DEFAULT_SCHEMA,
                EntryKind::Schema(SchemaEntry::new(&catalog.name, &SchemaKey::main())),
            );
            main.internal = true;
            catalog.schemas.create_committed_chain(main)?;
        }
        Ok(catalog)
    }

    /// Allocates from this instance, including constructors preceding conflicts.
    pub fn new_entry(&self, name: impl Into<ByteString>, kind: EntryKind) -> CatalogEntry {
        let mut entry = CatalogEntry::with_oid(name, kind, self.name.next_oid());
        entry.extension_name.clone_from(
            &self
                .registering_extension
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        entry
    }

    /// Registers the entries of the extension `name`, which `register` creates (the
    /// `extension_name` DuckDB's `ExtensionLoader` gives them).
    pub fn register_extension<T>(&self, name: &str, register: impl FnOnce() -> Result<T>) -> Result<T> {
        let set = |name: ByteString| {
            *self
                .registering_extension
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = name;
        };
        set(name.into());
        let result = register();
        set(ByteString::new());
        result
    }

    /// Registers a built-in window function in `main`.
    pub fn register_window_function(&self, function: &'static crate::WindowFunction) -> Result<()> {
        self.register_builtin(function.name.into(), EntryKind::WindowFunction(function))
    }

    pub fn oid_allocator(&self) -> Arc<crate::OidAllocator> {
        self.name.oid_allocator()
    }

    /// Install an engine-owned backend once, before publishing the attachment.
    pub fn set_backend(&self, backend: Arc<dyn crate::backend::CatalogBackend>) -> Result<()> {
        self.backend
            .set(backend)
            .map_err(|_| Error::internal("Catalog backend already initialized"))
    }

    pub fn backend(&self) -> Option<&Arc<dyn crate::backend::CatalogBackend>> {
        self.backend.get()
    }

    pub fn catalog_type(&self) -> &str {
        self.backend.get().map_or("duckdb", |b| b.catalog_type())
    }

    pub fn default_schema(&self) -> &[u8] {
        self.backend
            .get()
            .map_or(DEFAULT_SCHEMA.as_bytes(), |b| b.default_schema())
    }

    /// Enumerates visible native or provider entries, preserving provider errors.
    pub fn scan_entries(
        &self,
        client: &Arc<roastedduck_function::FunctionClient>,
        transaction: &Transaction,
        kind: CatalogType,
        schema: &SchemaKey,
    ) -> Result<Vec<Arc<CatalogEntry>>> {
        if let Some(backend) = self.backend.get() {
            return backend.scan(client, transaction, kind, schema);
        }
        if kind == CatalogType::Schema {
            return Ok(self.schemas.scan(transaction));
        }
        let Some(entry) = self.schema(transaction, schema) else {
            return Ok(Vec::new());
        };
        let Some(schema) = entry.as_schema() else {
            return Ok(Vec::new());
        };
        Ok(Self::set_for(schema, kind).scan(transaction))
    }

    /// Every schema with its schema key (`Catalog::ScanSchemas`): the native schema tree,
    /// each schema followed by the schemas nested in it, or a backend's schemas.
    pub fn scan_schemas(
        &self,
        client: &Arc<roastedduck_function::FunctionClient>,
        transaction: &Transaction,
    ) -> Result<Vec<(SchemaKey, Arc<CatalogEntry>)>> {
        if let Some(backend) = self.backend.get() {
            let mut schemas = Vec::new();
            // The schemas still to visit, the next one last.
            let mut pending = vec![(SchemaKey::default(), None)];
            while let Some((key, schema)) = pending.pop() {
                let nested = backend.scan(client, transaction, CatalogType::Schema, &key)?;
                let nested = nested.into_iter().rev();
                pending.extend(nested.map(|schema| (key.child(schema.name()), Some(schema))));
                schemas.extend(schema.map(|schema| (key, schema)));
            }
            return Ok(schemas);
        }
        Ok(self.schema_tree(transaction))
    }

    /// Fallible lookup used by the binder; native catalog lookup remains in-memory.
    pub fn lookup_entry(
        &self,
        client: &Arc<roastedduck_function::FunctionClient>,
        transaction: &Transaction,
        kind: CatalogType,
        schema: &SchemaKey,
        name: &[u8],
    ) -> Result<Option<Arc<CatalogEntry>>> {
        if let Some(backend) = self.backend.get() {
            backend.lookup(client, transaction, kind, schema, name)
        } else {
            Ok(self.get_entry(transaction, kind, schema, name))
        }
    }

    pub fn lookup_schema(
        &self,
        client: &Arc<roastedduck_function::FunctionClient>,
        transaction: &Transaction,
        key: &SchemaKey,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        if let Some(backend) = self.backend.get() {
            let parent = key.parent().unwrap_or_default();
            backend.lookup(client, transaction, CatalogType::Schema, &parent, &key.leaf())
        } else {
            Ok(self.schema(transaction, key))
        }
    }

    /// The schemas along the path of `key`, outermost first (`Catalog::GetSchema` with a schema
    /// path): the first missing one is the error.
    pub fn lookup_schema_path(
        &self,
        client: &Arc<roastedduck_function::FunctionClient>,
        transaction: &Transaction,
        key: &SchemaKey,
    ) -> Result<Vec<Arc<CatalogEntry>>> {
        let path = key.path();
        let missing = |index: usize| {
            Error::catalog(roastedduck_common::byte_format!(
                "Schema with name {} does not exist!",
                path[index]
            ))
        };
        if self.backend.get().is_none() {
            return self.schema_path_entries(transaction, key).map_err(missing);
        }
        (1..=path.len())
            .map(|length| {
                self.lookup_schema(client, transaction, &SchemaKey::from_path(&path[..length]))?
                    .ok_or_else(|| missing(length - 1))
            })
            .collect()
    }

    /// Defers default entry allocation while keeping definition validation at startup.
    pub fn register_default_entry(&self, schema: &str, name: impl Into<ByteString>, kind: EntryKind) {
        let kind = match kind {
            EntryKind::View(value) => DefaultEntryKind::View(value),
            EntryKind::Macro(value) => DefaultEntryKind::Macro(value),
            EntryKind::TableMacro(value) => DefaultEntryKind::TableMacro(value),
            _ => unreachable!("only validated default views and macros are deferred"),
        };
        let schema_name = ByteString::from(schema);
        let name = name.into();
        self.default_entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((schema_name.clone(), name.clone(), kind.clone()));
        if let Some(entry) = self.schemas.get_committed_existing(schema)
            && let Some(schema) = entry.as_schema()
        {
            Self::install_default(&self.name, schema, name, kind);
            return;
        }
        let catalog_name = self.name.clone();
        let defaults = Arc::downgrade(&self.default_entries);
        self.schemas.register_default(
            schema_name.clone(),
            Arc::new(move || {
                let schema = SchemaEntry::new(&catalog_name, &SchemaKey::new(&schema_name));
                if let Some(defaults) = defaults.upgrade() {
                    for (owner, name, kind) in defaults
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .iter()
                    {
                        if owner.eq_ignore_ascii_case(&schema_name) {
                            Self::install_default(&catalog_name, &schema, name.clone(), kind.clone());
                        }
                    }
                }
                let mut entry = CatalogEntry::with_oid(
                    schema_name.clone(),
                    EntryKind::Schema(schema),
                    catalog_name.next_oid(),
                );
                entry.internal = true;
                entry
            }),
        );
    }

    fn install_default(
        catalog: &CatalogName,
        schema: &SchemaEntry,
        name: ByteString,
        kind: DefaultEntryKind,
    ) {
        let set = match &kind {
            DefaultEntryKind::View(_) => &schema.tables,
            DefaultEntryKind::Macro(_) => &schema.functions,
            DefaultEntryKind::TableMacro(_) => &schema.table_functions,
        };
        let allocator = catalog.clone();
        set.register_default(
            name.clone(),
            Arc::new(move || {
                let mut entry = CatalogEntry::with_oid(
                    name.clone(),
                    kind.clone().into_entry_kind(),
                    allocator.next_oid(),
                );
                entry.internal = true;
                entry
            }),
        );
    }

    pub fn name(&self) -> Arc<[u8]> {
        self.name.get()
    }

    /// Renames the catalog along with its attached database (`AttachedDatabase::SetName`).
    pub fn rename(&self, name: impl AsRef<[u8]>) {
        let name = name.as_ref();
        self.name.set(name);
    }

    /// The locks transactions writing to the database hold and checkpoints take
    /// (`DuckTransactionManager::checkpoint_lock` and `vacuum_lock`).
    pub fn locks(&self) -> &roastedduck_storage::checkpoint_lock::DatabaseLocks {
        &self.locks
    }

    /// The object id of the database.
    pub fn oid(&self) -> u64 {
        self.oid.get().copied().unwrap_or(self.provisional_oid)
    }

    /// Called once after attached storage/catalog initialization, before publication.
    pub fn finalize_registration(&self) {
        if !self.name().eq_ignore_ascii_case(b"system") {
            self.oid.get_or_init(|| self.name.next_oid());
        }
    }

    /// Records how the database is attached (once).
    pub fn set_attach_info(&self, info: AttachedInfo) {
        let _ = self.attach_info.set(info);
    }

    /// Makes the catalog's name refer to `schema.name` (`Catalog::SetDefaultTable`); an
    /// empty schema is `main`.
    pub fn set_default_table(&self, schema: &SchemaKey, name: impl AsRef<[u8]>) {
        let name = name.as_ref();
        let schema = if schema.is_empty() {
            SchemaKey::main()
        } else {
            schema.clone()
        };
        *self
            .default_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((schema, name.into()));
    }

    /// The (schema, name) of the default table, if any (`Catalog::HasDefaultTable`).
    pub fn default_table(&self) -> Option<(SchemaKey, ByteString)> {
        self.default_table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Records the storage of the database file (once).
    pub fn set_storage(&self, storage: &Arc<roastedduck_storage::storage_manager::StorageManager>) {
        let _ = self.storage.set(Arc::downgrade(storage));
    }

    /// The storage version the database file is written with; `None` in memory
    /// (`StorageManager::GetStorageVersion`).
    pub fn storage_version(&self) -> Option<roastedduck_serde::StorageVersion> {
        self.storage
            .get()
            .and_then(std::sync::Weak::upgrade)
            .map(|storage| storage.block_manager().storage_version())
    }

    /// The metadata blocks of the database file; empty in memory
    /// (`DuckCatalog::GetMetadataInfo`).
    pub fn metadata_info(&self) -> Vec<roastedduck_storage::metadata::MetadataBlockInfo> {
        self.storage
            .get()
            .and_then(std::sync::Weak::upgrade)
            .map(|storage| storage.metadata().metadata_info())
            .unwrap_or_default()
    }

    /// How the database is attached; `None` for `system`.
    pub fn attach_info(&self) -> Option<&AttachedInfo> {
        self.attach_info.get()
    }

    /// Sets where the database's tables keep their data (once).
    pub fn set_io(&self, io: Arc<roastedduck_storage::TableIoManager>) -> Result<()> {
        io.set_database(self.name.database())?;
        self.io
            .set(io)
            .map_err(|_| Error::internal("the storage of a catalog is set once"))
    }

    /// Where the database's tables keep their data.
    pub fn io(&self) -> Result<&Arc<roastedduck_storage::TableIoManager>> {
        self.io.get().ok_or_else(|| {
            Error::internal(roastedduck_common::byte_format!(
                "catalog \"{}\" has no storage",
                self.name()
            ))
        })
    }

    /// Logs every following commit to this database to `wal` (once, after replay).
    pub fn set_wal(&self, wal: Arc<roastedduck_storage::wal::WriteAheadLog>) -> Result<()> {
        self.wal
            .set(wal)
            .map_err(|_| Error::internal("the WAL of a database is set once"))
    }

    /// The WAL changes to this database are logged to.
    pub fn wal(&self) -> Option<&Arc<roastedduck_storage::wal::WriteAheadLog>> {
        self.wal.get()
    }

    pub fn schemas(&self) -> &Arc<CatalogSet> {
        &self.schemas
    }

    /// The schema `key` names, if visible to `transaction` (`Catalog::GetSchema` with a
    /// schema path, `LookupSchemaPath`).
    pub fn schema(&self, transaction: &Transaction, key: &SchemaKey) -> Option<Arc<CatalogEntry>> {
        if !key.is_nested() {
            return self.schemas.get(transaction, key.leaf());
        }
        let mut components = key.path().into_iter();
        let mut schema = self.schemas.get(transaction, components.next()?)?;
        for component in components {
            let child = schema.as_schema()?.schemas.get(transaction, component)?;
            schema = child;
        }
        Some(schema)
    }

    /// The schemas along the path of `key`, outermost first, or the index of the first
    /// component no visible schema has (`LookupSchemaPath`). The entries' names spell the
    /// path as created.
    pub fn schema_path_entries(
        &self,
        transaction: &Transaction,
        key: &SchemaKey,
    ) -> std::result::Result<Vec<Arc<CatalogEntry>>, usize> {
        let mut entries: Vec<Arc<CatalogEntry>> = Vec::new();
        for (index, component) in key.path().iter().enumerate() {
            let found = match entries.last() {
                None => self.schemas.get(transaction, component),
                Some(parent) => parent
                    .as_schema()
                    .and_then(|contents| contents.schemas.get(transaction, component)),
            };
            match found {
                Some(found) => entries.push(found),
                None => return Err(index),
            }
        }
        Ok(entries)
    }

    /// `Catalog::ResolveSchema`: the schema a string argument names (a `schema` parameter of a
    /// function): a dotted path names a nested schema when that schema exists, else the
    /// argument is one schema name (`SchemaPathCandidates`). An argument with an empty part
    /// that names no schema is an error; a missing schema is one too. Returns the schema's
    /// key, spelled as the schemas were created.
    pub fn resolve_schema_argument(&self, transaction: &Transaction, argument: &[u8]) -> Result<SchemaKey> {
        let literal = SchemaKey::new(argument);
        let mut candidates = Vec::with_capacity(2);
        let mut parse_error = None;
        match roastedduck_ast::QualifiedName::parse_components(argument) {
            Ok(mut path) => {
                if argument.is_empty() || argument.last() == Some(&b'.') {
                    path.push(ByteString::new());
                }
                if path.iter().any(|component| component.is_empty()) {
                    let text = String::from_utf8_lossy(argument);
                    parse_error = Some(format!(
                        "Failed to parse schema path \"{text}\" - schema paths cannot contain empty components. Schema \
                         names that contain a '.' or a '\"' must be double-quoted (e.g. '\"my.schema\"')"
                    ));
                    candidates.push(literal);
                } else {
                    let key = SchemaKey::from_path(&path);
                    let is_literal = key == literal;
                    candidates.push(key);
                    if !is_literal {
                        candidates.push(literal);
                    }
                }
            }
            Err(_) => candidates.push(literal),
        }
        if candidates.len() > 1 || parse_error.is_some() {
            for candidate in &candidates {
                if let Some(key) = self.canonical_schema_key(transaction, candidate) {
                    return Ok(key);
                }
            }
            if let Some(error) = parse_error {
                return Err(Error::invalid_input(error));
            }
        }
        let key = &candidates[0];
        self.canonical_schema_key(transaction, key).ok_or_else(|| {
            let missing = self
                .schema_path_entries(transaction, key)
                .err()
                .and_then(|index| key.path().into_iter().nth(index))
                .unwrap_or_else(|| key.leaf());
            missing_entry(CatalogType::Schema, missing)
        })
    }

    /// `key` spelled as its schemas were created, if they exist.
    pub fn canonical_schema_key(&self, transaction: &Transaction, key: &SchemaKey) -> Option<SchemaKey> {
        let entries = self.schema_path_entries(transaction, key).ok()?;
        let names: Vec<ByteString> = entries.iter().map(|entry| entry.name().clone()).collect();
        Some(SchemaKey::from_path(&names))
    }

    /// The set holding the schema `key` names: the catalog's schemas for a top-level one,
    /// its parent's for a nested one (`SchemaCatalogEntry::set`). `None` when the parent is
    /// not visible to `transaction`.
    pub fn schema_set(&self, transaction: &Transaction, key: &SchemaKey) -> Option<Arc<CatalogSet>> {
        match key.parent() {
            None => Some(Arc::clone(&self.schemas)),
            Some(parent) => {
                let parent = self.schema(transaction, &parent)?;
                Some(Arc::clone(&parent.as_schema()?.schemas))
            }
        }
    }

    /// Every schema visible to `transaction` with its key, each followed by the schemas
    /// nested in it, depth first (`DuckCatalog::ScanSchemas` with `ScanSchemaTree`).
    pub fn schema_tree(&self, transaction: &Transaction) -> Vec<(SchemaKey, Arc<CatalogEntry>)> {
        let mut result = Vec::new();
        for schema in self.schemas.scan(transaction) {
            let key = SchemaKey::new(schema.name());
            Self::visit_schema_tree(transaction, key, schema, &mut result);
        }
        result
    }

    fn visit_schema_tree(
        transaction: &Transaction,
        key: SchemaKey,
        schema: Arc<CatalogEntry>,
        result: &mut Vec<(SchemaKey, Arc<CatalogEntry>)>,
    ) {
        let children = schema
            .as_schema()
            .filter(|contents| !contents.schemas.is_empty())
            .map(|contents| contents.schemas.scan(transaction))
            .unwrap_or_default();
        let parent = key.clone();
        result.push((key, schema));
        for child in children {
            let child_key = parent.child(child.name());
            Self::visit_schema_tree(transaction, child_key, child, result);
        }
    }

    /// Calls `f` with the key and contents of every schema visible to `transaction`, each
    /// followed by the schemas nested in it, depth first: the walk of
    /// [`Catalog::schema_tree`] without collecting it, for the scans of a `DROP`. A schema's
    /// key is the one its sets carry.
    fn for_each_schema(&self, transaction: &Transaction, f: &mut dyn FnMut(&SchemaKey, &SchemaEntry)) {
        Self::visit_schemas(transaction, &self.schemas, f);
    }

    fn visit_schemas(
        transaction: &Transaction,
        schemas: &CatalogSet,
        f: &mut dyn FnMut(&SchemaKey, &SchemaEntry),
    ) {
        // The schemas are collected first: `f` reads the sets of each.
        for schema in schemas.scan(transaction) {
            let Some(contents) = schema.as_schema() else {
                continue;
            };
            f(contents.tables.schema_name(), contents);
            if !contents.schemas.is_empty() {
                Self::visit_schemas(transaction, &contents.schemas, f);
            }
        }
    }

    /// Registers a built-in scalar function set in `main`.
    pub fn register_scalar_functions(&self, set: ScalarFunctionSet) -> Result<()> {
        let name = set.name.clone();
        self.register_builtin(name, EntryKind::ScalarFunction(set))
    }

    /// Registers a built-in aggregate function set in `main`.
    pub fn register_aggregate_functions(&self, mut set: AggregateFunctionSet) -> Result<()> {
        let name = set.name.to_string();
        // `CreateAggregateFunctionInfo` names every overload after its set.
        for function in &mut set.functions {
            if function.name.is_empty() {
                function.name = std::sync::Arc::clone(&set.name);
            }
        }
        self.register_builtin(name.into(), EntryKind::AggregateFunction(set))
    }

    /// Registers a built-in table function set in `main`.
    pub fn register_table_functions(&self, set: TableFunctionSet) -> Result<()> {
        let name = set.name.to_string();
        self.register_builtin(name.into(), EntryKind::TableFunction(set))
    }

    /// Registers a built-in pragma in `main`.
    pub fn register_pragma_functions(&self, set: roastedduck_function::PragmaFunctionSet) -> Result<()> {
        let name = set.name.to_string();
        self.register_builtin(name.into(), EntryKind::PragmaFunction(set))
    }

    /// Register an extension-defined alias in the system catalog.
    pub fn register_logical_type(&self, ty: roastedduck_types::LogicalType) -> Result<()> {
        let name = ty
            .alias()
            .ok_or_else(|| Error::internal("extension type requires an alias"))?
            .clone();
        self.register_builtin(name, EntryKind::Type(crate::TypeEntry { user_type: ty }))
    }

    /// Registers a built-in COPY file format in `main`.
    pub fn register_copy_function(&self, function: roastedduck_function::CopyFunction) -> Result<()> {
        let name = function.name.to_string();
        self.register_builtin(name.into(), EntryKind::CopyFunction(Box::new(function)))
    }

    /// Registers a built-in view in `main` (DuckDB's `DefaultViewGenerator`).
    pub fn register_view(&self, name: impl AsRef<[u8]>, view: crate::ViewEntry) -> Result<()> {
        let name = name.as_ref();

        self.register_builtin(name.into(), EntryKind::View(view))
    }

    /// Registers a built-in view in `schema`, creating the (internal) schema if needed
    /// (DuckDB's `DefaultSchemaGenerator` and `DefaultViewGenerator`).
    pub fn register_view_in(
        &self,
        schema: &SchemaKey,
        name: impl AsRef<[u8]>,
        view: crate::ViewEntry,
    ) -> Result<()> {
        let name = name.as_ref();
        if self.schema(&Transaction::system(), schema).is_none() {
            let mut entry = self.new_entry(
                schema.leaf(),
                EntryKind::Schema(SchemaEntry::new(&self.name, schema)),
            );
            entry.internal = true;
            self.schemas.create_committed(entry)?;
        }
        let mut entry = self.new_entry(name, EntryKind::View(view));
        entry.internal = true;
        self.create_entry_committed(schema, entry)
    }

    /// Adds the overloads of `set` to the built-in function of that name (DuckDB's
    /// `ExtensionLoader::RegisterFunction`, `ALTER_ON_CONFLICT` with
    /// `MergeFunctionSet(new, override = true)`): an overload with the same arguments,
    /// varargs and return type replaces the existing one in place, the others are appended.
    pub fn register_scalar_functions_merged(&self, set: ScalarFunctionSet) -> Result<()> {
        let schema = self
            .schema(&Transaction::system(), &SchemaKey::main())
            .ok_or_else(missing_main)?;
        let schema = schema.as_schema().ok_or_else(missing_main)?;
        let existing = schema.functions.get_committed(set.name.as_bytes());
        let Some(existing) = existing else {
            return self.register_scalar_functions(set);
        };
        let EntryKind::ScalarFunction(current) = &existing.kind else {
            return Err(roastedduck_common::Error::internal(
                roastedduck_common::byte_format!("\"{}\" is not a scalar function", set.name),
            ));
        };
        let mut merged = current.clone();
        merged.merge_function_set(set, true);
        let mut kind = EntryKind::ScalarFunction(merged);
        kind.set_function_catalog(self.name(), &SchemaKey::main());
        let mut entry = self.new_entry(existing.name(), kind);
        entry.oid = existing.oid;
        entry.internal = true;
        entry.extension_name.clone_from(&existing.extension_name);
        schema.functions.replace_committed(entry);
        Ok(())
    }

    /// Adds the overloads of `set` to the built-in table function of that name
    /// (`MergeFunctionSet` without override: an existing overload is an error).
    pub fn register_table_functions_merged(&self, set: TableFunctionSet) -> Result<()> {
        let schema = self
            .schema(&Transaction::system(), &SchemaKey::main())
            .ok_or_else(missing_main)?;
        let schema = schema.as_schema().ok_or_else(missing_main)?;
        let existing = schema.table_functions.get_committed(set.name.as_bytes());
        let Some(existing) = existing else {
            return self.register_table_functions(set);
        };
        let EntryKind::TableFunction(current) = &existing.kind else {
            return Err(roastedduck_common::Error::internal(
                roastedduck_common::byte_format!("\"{}\" is not a table function", set.name),
            ));
        };
        let mut merged = current.clone();
        let name = Arc::clone(&set.name);
        if !merged.merge_function_set(set) {
            return Err(roastedduck_common::Error::catalog(
                roastedduck_common::byte_format!(
                    "Failed to add new function overloads to function \"{name}\": function overload already exists"
                ),
            ));
        }
        let mut kind = EntryKind::TableFunction(merged);
        kind.set_function_catalog(self.name(), &SchemaKey::main());
        let mut entry = self.new_entry(existing.name(), kind);
        entry.oid = existing.oid;
        entry.internal = true;
        entry.extension_name.clone_from(&existing.extension_name);
        schema.table_functions.replace_committed(entry);
        Ok(())
    }

    /// Applies `alter` to the overloads of the built-in scalar function `name` (an
    /// extension patching a built-in function).
    pub fn alter_builtin_scalar_functions(
        &self,
        name: impl AsRef<[u8]>,
        alter: impl FnOnce(&mut ScalarFunctionSet) -> Result<()>,
    ) -> Result<()> {
        let name = name.as_ref();

        let schema = self
            .schema(&Transaction::system(), &SchemaKey::main())
            .ok_or_else(missing_main)?;
        let schema = schema.as_schema().ok_or_else(missing_main)?;
        let existing = schema.functions.get_committed(name).ok_or_else(|| {
            roastedduck_common::Error::internal(roastedduck_common::byte_format!(
                "Function \"{name}\" not found"
            ))
        })?;
        let EntryKind::ScalarFunction(current) = &existing.kind else {
            return Err(roastedduck_common::Error::internal(
                roastedduck_common::byte_format!("\"{name}\" is not a scalar function"),
            ));
        };
        let mut altered = current.clone();
        alter(&mut altered)?;
        let mut kind = EntryKind::ScalarFunction(altered);
        kind.set_function_catalog(self.name(), &SchemaKey::main());
        let mut entry = self.new_entry(existing.name(), kind);
        entry.oid = existing.oid;
        entry.internal = true;
        entry.extension_name.clone_from(&existing.extension_name);
        schema.functions.replace_committed(entry);
        Ok(())
    }

    /// Registers a built-in collation without a separate serialization function
    /// (`BuiltinFunctions::AddCollation`).
    pub fn register_builtin_collation(
        &self,
        name: impl Into<ByteString>,
        collation: crate::CollationEntry,
    ) -> Result<()> {
        self.register_builtin(name.into(), EntryKind::Collation(collation))
    }

    /// Registers an extension collation in `main` (`ExtensionLoader::RegisterCollation`),
    /// and its function as a scalar function unless one of that name exists (for
    /// serialization, `IGNORE_ON_CONFLICT`).
    pub fn register_collation(&self, name: impl AsRef<[u8]>, collation: crate::CollationEntry) -> Result<()> {
        let name = name.as_ref();

        let schema = self
            .schema(&Transaction::system(), &SchemaKey::main())
            .ok_or_else(missing_main)?;
        let schema = schema.as_schema().ok_or_else(missing_main)?;
        let function = collation.function.clone();
        let mut entry = self.new_entry(name, EntryKind::Collation(collation));
        entry.internal = true;
        if schema.collations.get_committed(name).is_none() {
            schema.collations.create_committed_chain(entry)?;
        }
        let mut set = ScalarFunctionSet::new(function.name.clone());
        set.add(function);
        let name = set.name.clone();
        let mut kind = EntryKind::ScalarFunction(set);
        kind.set_function_catalog(self.name(), &SchemaKey::main());
        let mut entry = self.new_entry(name.clone(), kind);
        entry.internal = true;
        if schema.functions.get_committed(name.as_bytes()).is_none() {
            schema.functions.create_committed_chain(entry)?;
        }
        Ok(())
    }

    /// Adds an internal entry to the set of `main` its kind belongs to.
    fn register_builtin(&self, name: ByteString, mut kind: EntryKind) -> Result<()> {
        let schema = self
            .schema(&Transaction::system(), &SchemaKey::main())
            .ok_or_else(missing_main)?;
        let schema = schema.as_schema().ok_or_else(missing_main)?;
        kind.set_function_catalog(self.name(), &SchemaKey::main());
        let mut entry = self.new_entry(name, kind);
        entry.internal = true;
        let set = match entry.catalog_type() {
            CatalogType::TableFunction => &schema.table_functions,
            CatalogType::Table | CatalogType::View => &schema.tables,
            CatalogType::CopyFunction => &schema.copy_functions,
            CatalogType::PragmaFunction => &schema.pragma_functions,
            CatalogType::Collation => &schema.collations,
            CatalogType::Type => &schema.types,
            _ => &schema.functions,
        };
        set.create_committed_chain(entry)
    }

    /// Looks up an entry of type `ty` in `schema`.
    pub fn get_entry(
        &self,
        transaction: &Transaction,
        ty: CatalogType,
        schema: &SchemaKey,
        name: impl AsRef<[u8]>,
    ) -> Option<Arc<CatalogEntry>> {
        let name = name.as_ref();
        if ty == CatalogType::Schema {
            // A schema of the schema `schema` (empty: of the catalog).
            return self.schema(transaction, &schema.child(name));
        }
        let schema_entry = self.schema(transaction, schema)?;
        let schema_entry = schema_entry.as_schema()?;
        let set = match ty {
            CatalogType::Table | CatalogType::View => &schema_entry.tables,
            CatalogType::ScalarFunction
            | CatalogType::AggregateFunction
            | CatalogType::WindowFunction
            | CatalogType::Macro => &schema_entry.functions,
            CatalogType::TableFunction | CatalogType::TableMacro => &schema_entry.table_functions,
            CatalogType::PragmaFunction => &schema_entry.pragma_functions,
            CatalogType::CopyFunction => &schema_entry.copy_functions,
            CatalogType::Sequence => &schema_entry.sequences,
            CatalogType::Type => &schema_entry.types,
            CatalogType::Collation => &schema_entry.collations,
            CatalogType::Index => &schema_entry.indexes,
            CatalogType::Schema => &schema_entry.schemas,
            // A trigger is only unique within its table ([`Catalog::table_triggers`]).
            CatalogType::Trigger => return None,
        };
        set.get(transaction, name)
    }

    /// The set of `schema` holding entries of type `ty` (`DuckSchemaEntry::GetCatalogSet`).
    /// Triggers are kept in the sets of their tables ([`Catalog::entry_set`]); their tables
    /// are in the set of tables.
    fn set_for(schema: &SchemaEntry, ty: CatalogType) -> &Arc<CatalogSet> {
        match ty {
            CatalogType::Table | CatalogType::View | CatalogType::Trigger => &schema.tables,
            CatalogType::TableFunction | CatalogType::TableMacro => &schema.table_functions,
            CatalogType::PragmaFunction => &schema.pragma_functions,
            CatalogType::CopyFunction => &schema.copy_functions,
            CatalogType::Sequence => &schema.sequences,
            CatalogType::Type => &schema.types,
            CatalogType::Collation => &schema.collations,
            CatalogType::Index => &schema.indexes,
            CatalogType::Schema => &schema.schemas,
            CatalogType::ScalarFunction
            | CatalogType::AggregateFunction
            | CatalogType::WindowFunction
            | CatalogType::Macro => &schema.functions,
        }
    }

    fn schema_entry(&self, transaction: &Transaction, schema: &SchemaKey) -> Result<Arc<CatalogEntry>> {
        self.schema(transaction, schema)
            .ok_or_else(|| missing_entry(CatalogType::Schema, schema.display()))
    }

    /// Creates a schema read from a checkpoint, visible to every transaction; an existing
    /// schema is kept (`IGNORE_ON_CONFLICT`). A nested schema goes into its parent, which
    /// a checkpoint stores before it.
    pub fn create_schema_committed(&self, name: &SchemaKey) -> Result<()> {
        let system = Transaction::system();
        if self.schema(&system, name).is_some() {
            return Ok(());
        }
        let set = self.schema_set(&system, name).ok_or_else(|| {
            Error::catalog(roastedduck_common::byte_format!(
                "Schema with name {} does not exist!",
                name.parent().unwrap_or_default().display()
            ))
        })?;
        let mut entry = self.new_entry(name.leaf(), EntryKind::Schema(SchemaEntry::new(&self.name, name)));
        // Every catalog generates these schemas on demand, as internal ones; older files
        // stored them (`DefaultSchemaGenerator`).
        entry.internal = ["information_schema", "pg_catalog"]
            .iter()
            .any(|schema| name.is_named(schema));
        set.create_committed(entry)
    }

    /// Adds an entry read from a checkpoint to `schema`, visible to every transaction.
    /// What it depends on must exist: the dependency manager cannot link a missing entry
    /// (`CreateDependency` while `CheckpointReader` creates the entry), so a database whose
    /// stored dependency is missing does not load.
    pub fn create_entry_committed(&self, schema: &SchemaKey, entry: CatalogEntry) -> Result<()> {
        let system = Transaction::system();
        let schema_entry = self.schema_entry(&system, schema)?;
        if !entry.internal {
            let catalog = self.name();
            for dependency in &entry.dependencies {
                let other_catalog =
                    !dependency.catalog.is_empty() && !dependency.catalog.eq_ignore_ascii_case(&catalog);
                if other_catalog || self.committed_entry_exists(&system, &dependency.entry) {
                    continue;
                }
                return Err(Error::internal(roastedduck_common::byte_format!(
                    "Couldn't locate entry: '{}'",
                    crate::dependency_manager::describe(&dependency.entry)
                )));
            }
        }
        let schema_entry = schema_entry.as_schema().ok_or_else(missing_main)?;
        Self::set_for(schema_entry, entry.catalog_type()).create_committed(entry)
    }

    /// Whether the entry `info` names exists (`DependencyManager::LookupEntry`).
    fn committed_entry_exists(
        &self,
        transaction: &Transaction,
        info: &roastedduck_ast::CatalogEntryInfo,
    ) -> bool {
        if info.catalog_type == roastedduck_ast::CatalogType::SchemaEntry {
            return self.schema(transaction, &info.schema.child(&info.name)).is_some();
        }
        CatalogType::from_ast(info.catalog_type).is_some_and(|ty| {
            self.get_entry(transaction, ty, &info.schema, &info.name)
                .is_some()
        })
    }

    /// `CREATE SCHEMA` (DuckDB's `DuckCatalog::CreateSchema`) of the schema `name`: a
    /// nested schema is created in its parent (`DuckSchemaEntry::CreateSchema`), on which it
    /// depends.
    pub fn create_schema(
        &self,
        transaction: &Transaction,
        name: &SchemaKey,
        on_conflict: OnCreateConflict,
    ) -> Result<()> {
        if self.create_schema_internal(transaction, name)? {
            return Ok(());
        }
        // `CreateSchemaInfo::ShouldReplaceOnConflict`.
        match on_conflict {
            OnCreateConflict::IgnoreOnConflict => Ok(()),
            OnCreateConflict::ReplaceOnConflict => {
                // Dependent entries make the drop fail (no CASCADE).
                self.drop_schema(transaction, name, false, false)?;
                if !self.create_schema_internal(transaction, name)? {
                    return Err(Error::internal(
                        "Failed to create schema entry in CREATE_OR_REPLACE",
                    ));
                }
                Ok(())
            }
            _ => Err(entry_already_exists(CatalogType::Schema, name.leaf())),
        }
    }

    /// `DuckCatalog::CreateSchemaInternal`: creates the schema `name` in the catalog or in
    /// its parent; `false` when a schema of that name exists there. The parent path is
    /// looked up first (`LookupSchemaPath`): a missing top-level schema is "not a catalog or
    /// schema", a missing schema below it does not exist.
    fn create_schema_internal(&self, transaction: &Transaction, name: &SchemaKey) -> Result<bool> {
        let set = match name.parent() {
            None => Arc::clone(&self.schemas),
            Some(parent) => {
                let mut schema: Option<Arc<CatalogEntry>> = None;
                for component in parent.path() {
                    let found = match &schema {
                        None => self.schemas.get(transaction, &component),
                        Some(schema) => schema
                            .as_schema()
                            .and_then(|contents| contents.schemas.get(transaction, &component)),
                    };
                    let Some(found) = found else {
                        if schema.is_none() {
                            return Err(Error::catalog(roastedduck_common::byte_format!(
                                "{} is not a catalog or schema",
                                roastedduck_types::identifier::write_quoted_bytes(&component, b'"')
                            )));
                        }
                        return Err(missing_entry(CatalogType::Schema, component));
                    };
                    schema = Some(found);
                }
                let parent = schema.ok_or_else(|| Error::internal("empty schema path"))?;
                let contents = parent.as_schema().ok_or_else(missing_main)?;
                Arc::clone(&contents.schemas)
            }
        };
        let entry = self.new_entry(name.leaf(), EntryKind::Schema(SchemaEntry::new(&self.name, name)));
        set.create(transaction, entry)
    }

    /// Adds `entry` to `schema` (DuckDB's `DuckSchemaEntry::AddEntryInternal`). Returns
    /// whether it was created (`IF NOT EXISTS` on an existing entry creates nothing).
    pub fn create_entry(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: CatalogEntry,
        on_conflict: OnCreateConflict,
    ) -> Result<bool> {
        self.create_entry_replacing(transaction, schema, entry, on_conflict, &[])
    }

    /// [`Catalog::create_entry`]. `CREATE OR REPLACE` drops the entry it replaces as
    /// `DROP` does ([`Catalog::drop_entry_internal`]); `referenced` are the dependencies
    /// the tables a replaced table's foreign keys reference keep once they lose the
    /// reference ([`Catalog::drop_entry_referencing`]).
    pub fn create_entry_replacing(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: CatalogEntry,
        on_conflict: OnCreateConflict,
        referenced: &[ReferencedDependencies],
    ) -> Result<bool> {
        let name = entry.name().to_owned();
        let dependencies: Vec<roastedduck_ast::CatalogEntryInfo> = entry
            .dependencies
            .iter()
            .map(|dependency| dependency.entry.clone())
            .collect();
        let created = self.create_entry_in_schema(transaction, schema, entry, on_conflict, referenced)?;
        if created {
            // `AddEntryInternal` adds the schema to the entry's dependencies, which the
            // dependency manager records (`CreateDependencies`).
            let schema = crate::catalog_set::schema_info(schema);
            self.verify_dependencies_on_commit(
                transaction,
                &name,
                std::iter::once(&schema).chain(&dependencies),
            );
        }
        Ok(created)
    }

    /// `DependencyManager::CreateDependencies` as far as commits are concerned: every entry
    /// of `dependencies`, which entry `dependent` depends on, must still exist when
    /// `transaction` commits, and be the object `transaction` sees now
    /// (`CreateDependency` records its object id); otherwise the commit fails
    /// (`VerifyExistence`). An entry `transaction` wrote itself commits before the
    /// dependency is checked and needs no check: no other transaction can drop it first.
    pub fn verify_dependencies_on_commit<'a>(
        &self,
        transaction: &Transaction,
        dependent: impl AsRef<[u8]>,
        dependencies: impl IntoIterator<Item = &'a roastedduck_ast::CatalogEntryInfo>,
    ) {
        let dependent = dependent.as_ref();

        for subject in dependencies {
            let set = if subject.catalog_type == roastedduck_ast::CatalogType::SchemaEntry {
                let Some(set) = self.schema_set(transaction, &subject.schema.child(&subject.name)) else {
                    continue;
                };
                set
            } else {
                let Some(ty) = CatalogType::from_ast(subject.catalog_type) else {
                    continue;
                };
                let Some(schema) = self.schema(transaction, &subject.schema) else {
                    continue;
                };
                let Some(contents) = schema.as_schema() else {
                    continue;
                };
                Arc::clone(Self::set_for(contents, ty))
            };
            let Some((entry, written_by_transaction)) = set.get_with_origin(transaction, &subject.name)
            else {
                continue;
            };
            if written_by_transaction {
                continue;
            }
            transaction.push_catalog_undo(Box::new(crate::transaction::CommitCheck::DependencyExists {
                dependent: dependent.into(),
                subject: subject.name.clone(),
                set,
                oid: Some(entry.oid),
            }));
        }
    }

    fn create_entry_in_schema(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: CatalogEntry,
        on_conflict: OnCreateConflict,
        referenced: &[ReferencedDependencies],
    ) -> Result<bool> {
        let schema_entry = self.schema_entry(transaction, schema)?;
        let schema_entry = schema_entry.as_schema().ok_or_else(missing_main)?;
        let set = Self::set_for(schema_entry, entry.catalog_type());
        let name = entry.name().to_owned();
        let ty = entry.catalog_type();
        if ty == CatalogType::Type && is_builtin_type(schema, &name) {
            // The builtin types of `main` exist in every catalog (DuckDB's
            // `DefaultTypeGenerator`) and are internal entries.
            let _ = set.get(transaction, &name);
            return match on_conflict {
                OnCreateConflict::IgnoreOnConflict => Ok(false),
                OnCreateConflict::ReplaceOnConflict => Err(internal_entry_error(&name)),
                _ => Err(entry_already_exists(CatalogType::Type, &name)),
            };
        }
        if on_conflict == OnCreateConflict::IgnoreOnConflict && set.get(transaction, &name).is_some() {
            return Ok(false);
        }
        if on_conflict == OnCreateConflict::ReplaceOnConflict
            && let Some(old) = set.get(transaction, &name)
        {
            if entry
                .dependencies
                .iter()
                .any(|dependency| old.is_described_by(schema, &dependency.entry))
            {
                return Err(Error::catalog(
                    "CREATE OR REPLACE is not allowed to depend on itself",
                ));
            }
            if old.catalog_type() != ty {
                return Err(Error::catalog(roastedduck_common::byte_format!(
                    "Existing object {} is of type {}, trying to replace with type {}",
                    roastedduck_types::identifier::write_quoted_bytes(name.as_ref(), b'"'),
                    old.catalog_type().display_name(),
                    ty.display_name()
                )));
            }
            // `DropEntryInternal`: what the replaced entry takes with it when dropped (a
            // table's indexes, owned sequences) goes as with `DROP`, logged the same way.
            self.drop_entry_internal(transaction, schema, &old, false, entry.internal, referenced)?;
        }
        if set.create(transaction, entry)? {
            return Ok(true);
        }
        let existing = set
            .get(transaction, &name)
            .map_or(ty, |existing| existing.catalog_type());
        Err(entry_already_exists(existing, &name))
    }

    /// Replaces the entry `name` of type `ty` in `schema` by `entry` (DuckDB's `Alter`).
    pub fn replace_entry(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        ty: CatalogType,
        name: impl AsRef<[u8]>,
        entry: CatalogEntry,
    ) -> Result<()> {
        let name = name.as_ref();
        let schema_entry = self.schema_entry(transaction, schema)?;
        let schema_entry = schema_entry.as_schema().ok_or_else(missing_main)?;
        let set = Self::set_for(schema_entry, ty);
        if !set.alter(transaction, name, entry)? {
            return Err(missing_entry(ty, name));
        }
        Ok(())
    }

    /// Replaces the entry `name` of type `ty` in `schema` by `entry` after the ALTER
    /// `info` (which is logged) changed storage as described by `hook`, which a rollback
    /// undoes.
    #[allow(clippy::too_many_arguments, reason = "mirrors CatalogSet::AlterEntry")]
    pub fn alter_entry(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        ty: CatalogType,
        name: impl AsRef<[u8]>,
        entry: CatalogEntry,
        hook: StorageHook,
        info: Option<roastedduck_ast::AlterInfo>,
    ) -> Result<()> {
        let name = name.as_ref();
        let schema_entry = self.schema_entry(transaction, schema)?;
        let schema_entry = schema_entry.as_schema().ok_or_else(missing_main)?;
        let set = Self::set_for(schema_entry, ty);
        if !set.alter_with_hook(transaction, name, entry, hook, info)? {
            return Err(missing_entry(ty, name));
        }
        Ok(())
    }

    /// `DuckTableEntry::AddForeignKeyConstraint` and `DropForeignKeyConstraint`: the table
    /// `info` names, which a foreign key of table `fk_table` references, gets the
    /// constraint that tells it so (`AFT_ADD`), or loses the ones of `fk_table`
    /// (`AFT_DELETE`).
    ///
    /// DuckDB builds the new version of the table from a fresh `CreateTableInfo`, so after
    /// adding the reference it stores no dependencies, and after dropping it the ones
    /// binding the table again records (`rebound`; `None` keeps them). The dependency
    /// manager keeps the table's dependencies when a reference is added and takes `rebound`
    /// when one is dropped (`SetAlterDependencies`). Adding always appends the constraint,
    /// as DuckDB does, even to a table that holds it already: a stored table gets it again
    /// when the referencing table is loaded.
    ///
    /// With a `transaction` the change is a logged `ALTER`; without one it changes the
    /// committed table (loading a checkpoint).
    pub fn alter_foreign_key(
        &self,
        transaction: Option<&Transaction>,
        info: &roastedduck_ast::AlterInfo,
        rebound: Option<Vec<roastedduck_ast::LogicalDependency>>,
    ) -> Result<()> {
        use roastedduck_ast::{
            AlterForeignKeyType, AlterInfoKind, AlterTableInfo, Constraint, ForeignKeyType,
        };
        let AlterInfoKind::AlterTable(AlterTableInfo::ForeignKeyConstraint(fk)) = &info.kind else {
            return Err(Error::internal("expected a foreign key ALTER"));
        };
        let lookup = Transaction::system();
        let Some(existing) = self.get_entry(
            transaction.unwrap_or(&lookup),
            CatalogType::Table,
            &info.schema,
            &info.name,
        ) else {
            return Ok(());
        };
        let EntryKind::Table(table) = &existing.kind else {
            return Ok(());
        };
        let mut table = table.clone();
        let mut entry_dependencies = existing.logical_dependencies.clone();
        let mut manager = existing.dependencies.clone();
        match fk.alter_fk_type {
            AlterForeignKeyType::AftAdd => {
                table.constraints.push(Constraint::ForeignKey(Box::new(
                    roastedduck_ast::ForeignKeyConstraint {
                        pk_columns: fk.pk_columns.clone(),
                        fk_columns: fk.fk_columns.clone(),
                        fk_type: ForeignKeyType::FkTypePrimaryKeyTable,
                        // `fk_info.schema = info.GetQualifiedName().Schema()`: the innermost
                        // schema.
                        schema: info.schema.leaf(),
                        table: fk.fk_table.clone(),
                        pk_keys: fk.pk_keys.clone(),
                        fk_keys: fk.fk_keys.clone(),
                        referenced_table: roastedduck_ast::QualifiedName::default(),
                    },
                )));
                entry_dependencies.clear();
            }
            AlterForeignKeyType::AftDelete => {
                table.constraints.retain(|constraint| {
                    !matches!(constraint, Constraint::ForeignKey(other)
                        if other.fk_type == ForeignKeyType::FkTypePrimaryKeyTable
                            && other.table.eq_ignore_ascii_case(&fk.fk_table))
                });
                if let Some(rebound) = rebound {
                    manager = crate::dependencies::manager_dependencies(
                        roastedduck_ast::CatalogType::TableEntry,
                        &rebound,
                    );
                    entry_dependencies = rebound;
                }
            }
        }
        let mut entry = self.new_entry(existing.name(), EntryKind::Table(table));
        entry.inherit_links(&existing);
        entry.logical_dependencies = entry_dependencies;
        entry.dependencies = manager;
        if let Some(transaction) = transaction {
            self.alter_entry(
                transaction,
                &info.schema,
                CatalogType::Table,
                existing.name(),
                entry,
                StorageHook::None,
                Some(info.clone()),
            )
        } else {
            let schema_entry = self.schema_entry(&lookup, &info.schema)?;
            let schema_entry = schema_entry.as_schema().ok_or_else(missing_main)?;
            Self::set_for(schema_entry, CatalogType::Table).replace_committed(entry);
            Ok(())
        }
    }

    /// Renames the entry `name` of type `ty` in `schema`; `entry` is the renamed entry
    /// (`CatalogSet::AlterEntry` with `RENAME`), `info` the logged ALTER.
    #[allow(clippy::too_many_arguments, reason = "mirrors CatalogSet::AlterEntry")]
    pub fn rename_entry(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        ty: CatalogType,
        name: impl AsRef<[u8]>,
        entry: CatalogEntry,
        hook: StorageHook,
        info: Option<roastedduck_ast::AlterInfo>,
    ) -> Result<()> {
        let name = name.as_ref();
        let schema_entry = self.schema_entry(transaction, schema)?;
        let schema_entry = schema_entry.as_schema().ok_or_else(missing_main)?;
        let set = Self::set_for(schema_entry, ty);
        // A rename that only changes the case replaces the entry in place
        // (`CatalogSet::AlterEntry` skips `RenameEntryInternal`).
        if entry.name().eq_ignore_ascii_case(name) {
            if !set.alter_with_hook(transaction, name, entry, hook, info)? {
                return Err(missing_entry(ty, name));
            }
            return Ok(());
        }
        if set.get(transaction, entry.name()).is_some() {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "Could not rename \"{name}\" to \"{}\": another entry with this name already exists!",
                entry.name()
            )));
        }
        let previous = set.get(transaction, name);
        let renamed = entry.info(schema);
        if !set.rename(transaction, name, entry, hook, info)? {
            return Err(missing_entry(ty, name));
        }
        // The entries it owns follow the new name (`DependencyManager::AlterObject`
        // re-creates the ownership links).
        if let Some(previous) = previous {
            for (owned_schema, owned) in self.owned_entries(transaction, schema, &previous) {
                let mut copy = owned
                    .try_copy_with_oid(self.name.next_oid())
                    .ok_or_else(|| Error::internal("an owned entry that cannot be copied"))?;
                copy.owned_by = Some(renamed.clone());
                self.alter_entry(
                    transaction,
                    &owned_schema,
                    owned.catalog_type(),
                    owned.name(),
                    copy,
                    StorageHook::None,
                    None,
                )?;
            }
        }
        Ok(())
    }

    /// The index entries of the table `table` in `schema` (the entries depending on it).
    pub fn table_indexes(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        table: impl AsRef<[u8]>,
    ) -> Vec<Arc<CatalogEntry>> {
        let table = table.as_ref();

        let Some(schema_entry) = self.schema(transaction, schema) else {
            return Vec::new();
        };
        let Some(schema_entry) = schema_entry.as_schema() else {
            return Vec::new();
        };
        schema_entry
            .indexes
            .scan(transaction)
            .into_iter()
            .filter(|index| matches!(&index.kind, EntryKind::Index(info) if info.info.table.eq_ignore_ascii_case(table)))
            .collect()
    }

    /// Drops the entry `name` of type `ty` from `schema` (DuckDB's
    /// `DuckSchemaEntry::DropEntry`); schemas are dropped with their contents only with
    /// `cascade`. A missing entry is an error unless `if_exists`.
    pub fn drop_entry(
        &self,
        transaction: &Transaction,
        ty: CatalogType,
        schema: &SchemaKey,
        name: impl AsRef<[u8]>,
        cascade: bool,
        if_exists: bool,
    ) -> Result<()> {
        self.drop_entry_with_internal(transaction, ty, schema, name, cascade, if_exists, false)
    }

    /// Client API removal of an internal entry (`DropInfo::allow_drop_internal`).
    /// SQL DROP continues to reject internal objects through `drop_entry`.
    #[allow(clippy::too_many_arguments)]
    pub fn drop_entry_with_internal(
        &self,
        transaction: &Transaction,
        ty: CatalogType,
        schema: &SchemaKey,
        name: impl AsRef<[u8]>,
        cascade: bool,
        if_exists: bool,
        allow_internal: bool,
    ) -> Result<()> {
        self.drop_entry_referencing(
            transaction,
            ty,
            schema,
            name,
            cascade,
            if_exists,
            allow_internal,
            &[],
        )
    }

    /// [`Catalog::drop_entry_with_internal`]. A dropped table's foreign keys stop
    /// referencing their tables, each of which then stores the dependencies `referenced`
    /// lists for it by name (`DropForeignKeyConstraint` binds them again); a table not
    /// listed keeps the dependencies it has.
    #[allow(clippy::too_many_arguments)]
    pub fn drop_entry_referencing(
        &self,
        transaction: &Transaction,
        ty: CatalogType,
        schema: &SchemaKey,
        name: impl AsRef<[u8]>,
        cascade: bool,
        if_exists: bool,
        allow_internal: bool,
        referenced: &[ReferencedDependencies],
    ) -> Result<()> {
        let name = name.as_ref();
        if ty == CatalogType::Schema {
            // A schema of the schema `schema` (empty: of the catalog).
            return self.drop_schema(transaction, &schema.child(name), cascade, if_exists);
        }
        if if_exists && self.schema(transaction, schema).is_none() {
            return Ok(());
        }
        let schema_entry = self.schema_entry(transaction, schema)?;
        let schema_entry = schema_entry.as_schema().ok_or_else(missing_main)?;
        let set = Self::set_for(schema_entry, ty);
        if ty == CatalogType::Type && is_builtin_type(schema, name) {
            let _ = set.get(transaction, name);
            return Err(internal_entry_error(name));
        }
        let Some(existing) = set.get(transaction, name) else {
            if if_exists {
                return Ok(());
            }
            return Err(missing_entry(ty, name));
        };
        if existing.catalog_type() != ty {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "Existing object {} is of type {}, trying to drop type {}",
                roastedduck_types::identifier::write_quoted_bytes(name, b'"'),
                existing.catalog_type().display_name(),
                ty.display_name()
            )));
        }
        self.drop_entry_internal(
            transaction,
            schema,
            &existing,
            cascade,
            allow_internal,
            referenced,
        )
    }

    /// `DuckSchemaEntry::DropEntryInternal`: drops `existing`, an entry of `schema`, for a
    /// `DROP` and for the `CREATE OR REPLACE` that replaces it. A table that the foreign key
    /// of another table references cannot be dropped; the tables its own foreign keys
    /// reference lose the reference once it is dropped (with the dependencies `referenced`
    /// gives them, see [`Catalog::drop_entry_referencing`]).
    fn drop_entry_internal(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        existing: &Arc<CatalogEntry>,
        cascade: bool,
        allow_internal: bool,
        referenced: &[ReferencedDependencies],
    ) -> Result<()> {
        use roastedduck_ast::{AlterForeignKeyType, Constraint, ForeignKeyType};

        let mut alters = Vec::new();
        if let EntryKind::Table(table) = &existing.kind {
            // `FindForeignKeyInformation` with `AFT_DELETE`.
            for constraint in &table.constraints {
                if let Constraint::ForeignKey(fk) = constraint
                    && fk.fk_type == ForeignKeyType::FkTypePrimaryKeyTable
                {
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "Could not drop the table because this table is main key table of the table \"{}\"",
                        fk.table
                    )));
                }
            }
            let schema_name = self
                .canonical_schema_key(transaction, schema)
                .unwrap_or_else(|| schema.clone());
            alters = crate::dependencies::foreign_key_alters(
                self.name(),
                &schema_name,
                existing.name(),
                &table.constraints,
                AlterForeignKeyType::AftDelete,
            );
        }
        self.drop_object(transaction, schema, existing, cascade, allow_internal, &[])?;
        // The referenced tables lose the reference (`Alter` of each `AlterForeignKeyInfo`).
        for alter in &alters {
            let rebound = referenced
                .iter()
                .find(|(table, _)| table.eq_ignore_ascii_case(&alter.name))
                .map(|(_, dependencies)| dependencies.clone());
            self.alter_foreign_key(Some(transaction), alter, rebound)?;
        }
        Ok(())
    }

    /// `CatalogSet::DropEntry` through `DependencyManager::DropObject`: drops `existing`, an
    /// entry of `schema`, with what goes with it.
    ///
    /// - The entries depending on it block the drop (`CheckDropDependencies`); with
    ///   `cascade` they are dropped with it, each with what goes with it.
    /// - The entries that depend on it without blocking (a table's indexes) and the entries
    ///   it owns are always dropped with it.
    ///
    /// Its links go first (`CleanupDependencies`), then those entries, then the entry
    /// itself, so the WAL drops them before it. `dropping` are the object ids of the
    /// entries whose drop this one is part of: their links are gone, so they neither depend
    /// on this entry nor own it.
    fn drop_object(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        existing: &Arc<CatalogEntry>,
        cascade: bool,
        allow_internal: bool,
        dropping: &[u64],
    ) -> Result<()> {
        let schema_entry = self.schema_entry(transaction, schema)?;
        let contents = schema_entry.as_schema().ok_or_else(missing_main)?;
        let set = self
            .entry_set(transaction, schema, contents, existing)
            .ok_or_else(|| missing_entry(existing.catalog_type(), existing.name()))?;
        // `DropDependencies`.
        if existing.internal && !allow_internal {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "Cannot drop entry \"{}\" because it is an internal system entry",
                existing.name()
            )));
        }
        // `CheckDropDependencies`.
        let targets = self.drop_targets(transaction, schema, existing);
        let mut to_drop: Vec<(SchemaKey, Arc<CatalogEntry>)> = targets
            .dependents
            .into_iter()
            .filter(|(_, dependent)| !dropping.contains(&dependent.oid))
            .collect();
        if !to_drop.is_empty() && !cascade {
            let mut message = roastedduck_common::byte_format!(
                "Cannot drop entry \"{}\" because there are entries that depend on it.\n",
                existing.name()
            );
            self.collect_dependents(transaction, &to_drop, existing, &mut message);
            message.push_bytes("Use DROP...CASCADE to drop all dependents.");
            return Err(Error::new_bytes(
                roastedduck_common::ErrorKind::Dependency,
                message,
            ));
        }
        to_drop.extend(targets.indexes);
        to_drop.extend(targets.triggers);
        to_drop.extend(
            targets
                .owned
                .into_iter()
                .filter(|(_, owned)| !dropping.contains(&owned.oid)),
        );
        // `CleanupDependencies`, then the entries that go with this one.
        set.drop_links(transaction, existing.name())?;
        let mut chain = dropping.to_vec();
        chain.push(existing.oid);
        for (dependent_schema, dependent) in to_drop {
            self.drop_dependent(transaction, &dependent_schema, &dependent, cascade, &chain)?;
        }
        set.drop_entry_internal(transaction, existing.name(), allow_internal)?;
        Ok(())
    }

    /// Drops `entry` of `schema` as part of the drop of the entries `dropping`
    /// ([`Catalog::drop_object`]), unless it was dropped along with an earlier one of them
    /// (`DropEntry` finds nothing to drop).
    fn drop_dependent(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: &CatalogEntry,
        cascade: bool,
        dropping: &[u64],
    ) -> Result<()> {
        let Some(contents) = self.schema(transaction, schema) else {
            return Ok(());
        };
        let Some(contents) = contents.as_schema() else {
            return Ok(());
        };
        let Some(current) = self
            .entry_set(transaction, schema, contents, entry)
            .and_then(|set| set.get(transaction, entry.name()))
        else {
            return Ok(());
        };
        if current.oid != entry.oid {
            return Ok(());
        }
        self.drop_object(transaction, schema, &current, cascade, false, dropping)
    }

    /// What goes with `existing`, an entry of `schema`, when it is dropped
    /// ([`Catalog::drop_object`]), from one scan of the catalog: the entries depending on it
    /// ([`Catalog::dependents`]), a table's indexes, and the entries it owns
    /// ([`Catalog::owned_entries`]), each in the order of its own scan. A cascade drops
    /// entries one by one, and the sets keep the chains of the entries it already dropped,
    /// so each scan visits every name the catalog had: one scan instead of three keeps a
    /// cascade over many tables as fast as the drop of its entries one set at a time was.
    fn drop_targets(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        existing: &CatalogEntry,
    ) -> DropTargets {
        let mut targets = DropTargets::default();
        let table = existing.catalog_type() == CatalogType::Table;
        self.for_each_schema(transaction, &mut |schema_key, contents| {
            let same_schema = schema_key.eq_ignore_ascii_case(schema);
            let mut with_triggers = Vec::new();
            for set in [
                &contents.tables,
                &contents.functions,
                &contents.table_functions,
                &contents.sequences,
                &contents.types,
                &contents.indexes,
            ] {
                // Only tables and sequences are owned (`owned_entries`); only the indexes of
                // the table's own schema are its indexes.
                let tables = Arc::ptr_eq(set, &contents.tables);
                let owned_set = tables || Arc::ptr_eq(set, &contents.sequences);
                let index_set = table && same_schema && Arc::ptr_eq(set, &contents.indexes);
                set.for_each(transaction, |candidate| {
                    if depends_on(candidate, schema_key, existing, schema) {
                        targets.dependents.push((schema_key.clone(), Arc::clone(candidate)));
                    }
                    if tables && has_triggers(candidate) {
                        with_triggers.push(Arc::clone(candidate));
                    }
                    if index_set
                        && matches!(&candidate.kind, EntryKind::Index(info) if info.info.table.eq_ignore_ascii_case(existing.name()))
                    {
                        targets.indexes.push((schema_key.clone(), Arc::clone(candidate)));
                    }
                    if owned_set
                        && candidate
                            .owned_by
                            .as_ref()
                            .is_some_and(|owner| existing.is_described_by(schema, owner))
                    {
                        targets.owned.push((schema_key.clone(), Arc::clone(candidate)));
                    }
                });
            }
            // A table's triggers go with it: they depend on it without blocking its drop
            // (`BindCreateTriggerInfo`), and the dependency manager cascades to them
            // (`CascadeDrop`). The triggers of the other tables whose bodies read the entry
            // depend on it. Only the tables that ever had a trigger have triggers to read.
            for candidate in &with_triggers {
                if table && same_schema && candidate.oid == existing.oid {
                    for trigger in Self::triggers_of(transaction, candidate) {
                        targets.triggers.push((schema_key.clone(), trigger));
                    }
                }
            }
            for candidate in &with_triggers {
                if table && same_schema && candidate.name().eq_ignore_ascii_case(existing.name()) {
                    continue;
                }
                for trigger in Self::triggers_of(transaction, candidate) {
                    if depends_on(&trigger, schema_key, existing, schema) {
                        targets.dependents.push((schema_key.clone(), trigger));
                    }
                }
            }
        });
        targets
    }

    /// The table or sequence that owns `entry`, if it is visible to `transaction`.
    fn owner(&self, transaction: &Transaction, entry: &CatalogEntry) -> Option<Arc<CatalogEntry>> {
        let owner = entry.owned_by.as_ref()?;
        let schema_entry = self.schema(transaction, &owner.schema)?;
        let contents = schema_entry.as_schema()?;
        [&contents.tables, &contents.sequences]
            .into_iter()
            .filter_map(|set| set.get(transaction, &owner.name))
            .find(|candidate| candidate.is_described_by(&owner.schema, owner))
    }

    /// The tables and sequences of this catalog that `entry` of `schema` owns, with
    /// their schemas.
    fn owned_entries(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: &CatalogEntry,
    ) -> Vec<(SchemaKey, Arc<CatalogEntry>)> {
        let mut result = Vec::new();
        self.for_each_schema(transaction, &mut |schema_key, contents| {
            for set in [&contents.tables, &contents.sequences] {
                set.for_each(transaction, |candidate| {
                    if candidate
                        .owned_by
                        .as_ref()
                        .is_some_and(|owner| entry.is_described_by(schema, owner))
                    {
                        result.push((schema_key.clone(), Arc::clone(candidate)));
                    }
                });
            }
        });
        result
    }

    /// `CatalogSet::AlterOwnership` and `DependencyManager::AddOwnership`: `entry` of
    /// `schema` becomes owned by the table or sequence `owner_name` of `owner_schema`,
    /// which then drops it along with itself. `info` is the logged ALTER.
    pub fn change_ownership(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: &CatalogEntry,
        (owner_schema, owner_name): (&SchemaKey, impl AsRef<[u8]>),
        info: Option<roastedduck_ast::AlterInfo>,
    ) -> Result<()> {
        let owner_name = owner_name.as_ref();
        let missing = || {
            Error::catalog(roastedduck_common::byte_format!(
                "CatalogElement \"{}.{owner_name}\" does not exist!",
                owner_schema.dotted()
            ))
        };
        // `GetEntryInternal`: the entry is about to get a new version.
        if let Some(contents) = self
            .schema(transaction, schema)
            .as_deref()
            .and_then(CatalogEntry::as_schema)
        {
            Self::set_for(contents, entry.catalog_type()).check_write_conflict(transaction, entry.name())?;
        }
        let owner_schema_entry = self.schema(transaction, owner_schema).ok_or_else(missing)?;
        let contents = owner_schema_entry.as_schema().ok_or_else(missing)?;
        let owner = contents
            .tables
            .get(transaction, owner_name)
            .or_else(|| contents.sequences.get(transaction, owner_name))
            .ok_or_else(missing)?;
        let owner_schema = self
            .canonical_schema_key(transaction, owner_schema)
            .unwrap_or_else(|| owner_schema.clone());
        let dependency_error =
            |message: ByteString| Error::new_bytes(roastedduck_common::ErrorKind::Dependency, message);
        if let Some(other) = self.owner(transaction, &owner) {
            return Err(dependency_error(roastedduck_common::byte_format!(
                "{} can not become the owner, it is already owned by {}",
                write_quoted_bytes(owner.name(), b'"'),
                write_quoted_bytes(other.name(), b'"')
            )));
        }
        if let Some((_, owned)) = self.owned_entries(transaction, schema, entry).first() {
            return Err(dependency_error(roastedduck_common::byte_format!(
                "{} already owns {}. Cannot have circular dependencies",
                write_quoted_bytes(entry.name(), b'"'),
                write_quoted_bytes(owned.name(), b'"')
            )));
        }
        if let Some(other) = self.owner(transaction, entry) {
            if Arc::ptr_eq(&other, &owner) {
                return Ok(());
            }
            return Err(dependency_error(roastedduck_common::byte_format!(
                "{} is already owned by {}",
                write_quoted_bytes(entry.name(), b'"'),
                write_quoted_bytes(other.name(), b'"')
            )));
        }
        let mut owned = entry
            .try_copy_with_oid(self.name.next_oid())
            .ok_or_else(|| Error::internal("OWNED BY an entry that cannot be copied"))?;
        let owner_info = owner.info(&owner_schema);
        owned.owned_by = Some(owner_info.clone());
        let owned_schema = self.schema_entry(transaction, schema)?;
        let owned_contents = owned_schema.as_schema().ok_or_else(missing_main)?;
        let owned_set = Self::set_for(owned_contents, entry.catalog_type());
        if !owned_set.alter_ownership(transaction, entry.name(), owned, owner_info, info)? {
            return Err(missing_entry(entry.catalog_type(), entry.name()));
        }
        // `VerifyExistence` of an ownership: the owner must still exist when this commits,
        // whatever its object id (an owner this transaction wrote commits first).
        let owner_set = if owner.catalog_type() == CatalogType::Table {
            &contents.tables
        } else {
            &contents.sequences
        };
        if owner_set
            .get_with_origin(transaction, owner.name())
            .is_some_and(|(_, written_by_transaction)| !written_by_transaction)
        {
            transaction.push_catalog_undo(Box::new(crate::transaction::CommitCheck::DependencyExists {
                dependent: owner.name().to_owned(),
                subject: owner.name().to_owned(),
                set: Arc::clone(owner_set),
                oid: None,
            }));
        }
        Ok(())
    }

    /// `COMMENT ON`: a copy of `entry` with `comment` replaces it (the `SET_COMMENT` case
    /// of `CatalogSet::AlterEntry`). `info` is the logged ALTER.
    pub fn set_comment(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: &CatalogEntry,
        comment: Value,
        info: Option<roastedduck_ast::AlterInfo>,
    ) -> Result<()> {
        let mut copy = entry
            .try_copy_with_oid(self.name.next_oid())
            .ok_or_else(|| Error::internal("COMMENT ON an entry that cannot be copied"))?;
        copy.comment = comment;
        self.alter_entry(
            transaction,
            schema,
            entry.catalog_type(),
            entry.name(),
            copy,
            StorageHook::None,
            info,
        )
    }

    /// `COMMENT ON COLUMN` of a table (`DuckTableEntry::SetColumnComment`) or a view
    /// (`ViewCatalogEntry::AlterEntry`). `info` is the logged ALTER.
    pub fn set_column_comment(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: &CatalogEntry,
        (column, comment): (impl AsRef<[u8]>, Value),
        stored_dependencies: Option<Vec<roastedduck_ast::LogicalDependency>>,
        info: Option<roastedduck_ast::AlterInfo>,
    ) -> Result<()> {
        let column = column.as_ref();

        let mut copy = entry
            .try_copy_with_oid(self.name.next_oid())
            .ok_or_else(|| Error::internal("COMMENT ON COLUMN of an entry that cannot be copied"))?;
        // A table is bound again, which records its stored dependencies anew; the
        // dependency manager keeps its own.
        if let Some(stored) = stored_dependencies {
            copy.logical_dependencies = stored;
        }
        match &mut copy.kind {
            EntryKind::Table(table) => {
                let Some(target) = table
                    .columns
                    .iter_mut()
                    .find(|candidate| candidate.name.eq_ignore_ascii_case(column))
                else {
                    let names: Vec<ByteString> =
                        table.columns.iter().map(|column| column.name.clone()).collect();
                    let candidates = roastedduck_common::string_util::candidates_error_message_bytes(
                        &names,
                        column,
                        b"Did you mean",
                    );
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "Table \"{}\" does not have a column with name \"{column}\"\n{candidates}",
                        entry.name()
                    )));
                };
                target.comment = comment;
            }
            EntryKind::View(view) => {
                // `ResolveColumnName`: the column is addressed by its alias, the comment is kept by the
                // name in the query.
                let resolved = match view.columns.get() {
                    None => ByteString::from(column),
                    Some(columns) => columns
                        .names
                        .iter()
                        .enumerate()
                        .find(|(index, name)| {
                            view.aliases
                                .get(*index)
                                .unwrap_or(name)
                                .eq_ignore_ascii_case(column)
                        })
                        .map(|(_, name)| name.clone())
                        .ok_or_else(|| {
                            Error::binder(roastedduck_common::byte_format!(
                                "View \"{}\" does not have a column with name \"{column}\"",
                                entry.name()
                            ))
                        })?,
                };
                match view.column_comments.get_mut(&resolved) {
                    Some(existing) => *existing = comment,
                    None => view.column_comments.push(resolved, comment),
                }
            }
            _ => return Err(Error::internal("COMMENT ON COLUMN of an unexpected entry")),
        }
        self.alter_entry(
            transaction,
            schema,
            entry.catalog_type(),
            entry.name(),
            copy,
            StorageHook::None,
            info,
        )
    }

    /// The entries of this catalog that depend on `entry` of `schema` (DuckDB's
    /// `DependencyManager::ScanDependents`).
    pub fn dependents(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        entry: &CatalogEntry,
    ) -> Vec<(SchemaKey, Arc<CatalogEntry>)> {
        let mut result = Vec::new();
        self.for_each_schema(transaction, &mut |schema_key, contents| {
            let mut with_triggers = Vec::new();
            for set in [
                &contents.tables,
                &contents.functions,
                &contents.table_functions,
                &contents.sequences,
                &contents.types,
                &contents.indexes,
            ] {
                let tables = Arc::ptr_eq(set, &contents.tables);
                set.for_each(transaction, |candidate| {
                    if depends_on(candidate, schema_key, entry, schema) {
                        result.push((schema_key.clone(), Arc::clone(candidate)));
                    }
                    if tables && has_triggers(candidate) {
                        with_triggers.push(Arc::clone(candidate));
                    }
                });
            }
            for table in &with_triggers {
                for trigger in Self::triggers_of(transaction, table) {
                    if depends_on(&trigger, schema_key, entry, schema) {
                        result.push((schema_key.clone(), trigger));
                    }
                }
            }
        });
        result
    }

    /// `DependencyManager::CollectDependents`.
    fn collect_dependents(
        &self,
        transaction: &Transaction,
        dependents: &[(SchemaKey, Arc<CatalogEntry>)],
        subject: &CatalogEntry,
        message: &mut ByteString,
    ) {
        for (schema, dependent) in dependents {
            let _ = roastedduck_common::byte_write!(
                message,
                "{} depends on {}.\n",
                entry_to_string(dependent),
                entry_to_string(subject)
            );
            let nested = self.dependents(transaction, schema, dependent);
            if !nested.is_empty() {
                self.collect_dependents(transaction, &nested, dependent, message);
            }
        }
    }

    /// `DuckCatalog::DropSchema`: drops the schema with key `name` (nested schemas from
    /// their parent's set) with `DependencyManager::DropObject`. What depends on it, its
    /// entries and the schemas nested in it, blocks the drop unless `cascade`, which drops
    /// them first, the nested schemas before the entries.
    fn drop_schema(
        &self,
        transaction: &Transaction,
        name: &SchemaKey,
        cascade: bool,
        if_exists: bool,
    ) -> Result<()> {
        let Some(schema) = self.schema(transaction, name) else {
            if if_exists {
                return Ok(());
            }
            // `LookupSchemaPath`: the first schema of the path that does not exist.
            let missing = self
                .schema_path_entries(transaction, name)
                .err()
                .and_then(|index| name.path().into_iter().nth(index))
                .unwrap_or_else(|| name.leaf());
            return Err(missing_entry(CatalogType::Schema, missing));
        };
        let set = self
            .schema_set(transaction, name)
            .ok_or_else(|| missing_entry(CatalogType::Schema, name.leaf()))?;
        if schema.internal {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "Cannot drop entry \"{}\" because it is an internal system entry",
                schema.name()
            )));
        }
        let contents = schema.as_schema().ok_or_else(missing_main)?;
        let children = contents.schemas.scan(transaction);
        let sets = [
            &contents.tables,
            &contents.functions,
            &contents.table_functions,
            &contents.sequences,
            &contents.types,
            &contents.indexes,
        ];
        let dependents: Vec<Arc<CatalogEntry>> = sets
            .iter()
            .flat_map(|set| set.scan(transaction))
            .filter(|entry| !entry.internal)
            .collect();
        // Every entry depends on its schema (`AddEntryInternal`), but an index's dependency
        // carries the default flags, which `CreateDependencies` turns into none for indexes:
        // it blocks nothing, and an index goes with its table (`CheckDropDependencies` lists
        // only the dependents `CascadeDrop` refuses). A nested schema depends on its parent
        // (`DuckSchemaEntry::CreateSchema`).
        let blocking: Vec<&Arc<CatalogEntry>> = children
            .iter()
            .chain(
                dependents
                    .iter()
                    .filter(|entry| entry.catalog_type() != CatalogType::Index),
            )
            .collect();
        if !blocking.is_empty() && !cascade {
            let mut message = roastedduck_common::byte_format!(
                "Cannot drop entry \"{}\" because there are entries that depend on it.\n",
                schema.name()
            );
            for entry in blocking.into_iter().rev() {
                let _ = roastedduck_common::byte_write!(
                    message,
                    "{} \"{}\" depends on schema \"{}\".\n",
                    entry.catalog_type().display_name().to_lowercase(),
                    entry.name(),
                    schema.name()
                );
                if entry.catalog_type() == CatalogType::Schema {
                    continue;
                }
                // `CollectDependents` goes on to what depends on the entry.
                let nested = self.dependents(transaction, name, entry);
                if !nested.is_empty() {
                    self.collect_dependents(transaction, &nested, entry, &mut message);
                }
            }
            message.push_bytes("Use DROP...CASCADE to drop all dependents.");
            return Err(Error::new_bytes(
                roastedduck_common::ErrorKind::Dependency,
                message,
            ));
        }
        // The nested schemas go first, each with what it holds.
        for child in &children {
            self.drop_schema(transaction, &name.child(child.name()), cascade, true)?;
        }
        // `DependencyManager::DropObject` of the schema: each entry depending on it goes with
        // `CatalogSet::DropEntry` and the schema's CASCADE, that is with the entry's own
        // `DropObject` ([`Catalog::drop_object`]). What depends on the entry (also in other
        // schemas), what it owns and a table's indexes go before it, so the WAL drops an index
        // before its table: `ReplayDropTable` drops the indexes with the table, and a later
        // `ReplayDropIndex` fails (re-review 4, N1).
        //
        // C++ visits the entries in the pointer-hash order of a set. Here the sequences go
        // first, so that an owned sequence takes its owner along before itself: of C++'s
        // orders, the one a replay accepts when the owner's default uses the sequence
        // (re-review 4, backlog 1).
        let chain = [schema.oid];
        for set in [
            &contents.sequences,
            &contents.tables,
            &contents.types,
            &contents.functions,
            &contents.table_functions,
            &contents.indexes,
        ] {
            for entry in set.scan(transaction) {
                if !entry.internal {
                    self.drop_dependent(transaction, name, &entry, cascade, &chain)?;
                }
            }
        }
        set.drop_entry(transaction, schema.name(), false)?;
        Ok(())
    }
}

/// Whether `candidate`, an entry of `candidate_schema`, is a dependent of `entry` of `schema`
/// (DuckDB's `ScanDependents` lists it): one of its dependencies that blocks a drop names the
/// entry, or it owns the entry.
fn depends_on(
    candidate: &CatalogEntry,
    candidate_schema: &SchemaKey,
    entry: &CatalogEntry,
    schema: &SchemaKey,
) -> bool {
    candidate.dependencies.iter().any(|dependency| {
        crate::dependencies::blocks_drop(dependency) && entry.is_described_by(schema, &dependency.entry)
    }) || entry
        .owned_by
        .as_ref()
        .is_some_and(|owner| candidate.is_described_by(candidate_schema, owner))
}

/// Whether `entry` is a table that ever had a trigger (only those have a trigger set).
fn has_triggers(entry: &CatalogEntry) -> bool {
    matches!(&entry.kind, EntryKind::Table(table) if table.triggers.set().is_some())
}

/// What goes with a dropped entry ([`Catalog::drop_targets`]), each with its schema.
#[derive(Default)]
struct DropTargets {
    dependents: Vec<(SchemaKey, Arc<CatalogEntry>)>,
    indexes: Vec<(SchemaKey, Arc<CatalogEntry>)>,
    /// The triggers of a dropped table.
    triggers: Vec<(SchemaKey, Arc<CatalogEntry>)>,
    owned: Vec<(SchemaKey, Arc<CatalogEntry>)>,
}

/// `EntryToString` of the dependency manager.
fn entry_to_string(entry: &CatalogEntry) -> ByteString {
    let kind = match entry.catalog_type() {
        CatalogType::Table => "table",
        CatalogType::Schema => "schema",
        CatalogType::View => "view",
        CatalogType::Index => "index",
        CatalogType::Sequence => "sequence",
        CatalogType::Collation => "collation",
        CatalogType::Type => "type",
        CatalogType::TableFunction => "table function",
        CatalogType::ScalarFunction => "scalar function",
        CatalogType::AggregateFunction => "aggregate function",
        CatalogType::WindowFunction => "window function",
        CatalogType::PragmaFunction => "pragma function",
        CatalogType::CopyFunction => "copy function",
        CatalogType::Macro => "macro function",
        CatalogType::TableMacro => "table macro function",
        CatalogType::Trigger => {
            return roastedduck_common::byte_format!(
                "trigger \"{}\" on table \"{}\"",
                entry.name(),
                entry.trigger_table().cloned().unwrap_or_default()
            );
        }
    };
    roastedduck_common::byte_format!("{kind} \"{}\"", entry.name())
}

/// Whether `name` is one of the builtin types every `main` schema holds (DuckDB's
/// `DefaultTypeGenerator::CreateDefaultEntry`).
fn is_builtin_type(schema: &SchemaKey, name: impl AsRef<[u8]>) -> bool {
    let name = name.as_ref();
    schema.is_named(DEFAULT_SCHEMA) && roastedduck_types::builtin_type_id(name).is_some()
}

/// DuckDB's error for dropping or replacing an internal entry.
fn internal_entry_error(name: impl AsRef<[u8]>) -> Error {
    let name = name.as_ref();

    Error::catalog(roastedduck_common::byte_format!(
        "Cannot drop entry \"{name}\" because it is an internal system entry"
    ))
}

fn missing_main() -> Error {
    Error::internal("the main schema is missing from the catalog")
}

/// `CatalogException::MissingEntry` of a lookup without suggestions, caught into the
/// lookup's `ErrorData` (the position of the lookup, if any, follows the subtype).
fn missing_entry(ty: CatalogType, name: impl AsRef<[u8]>) -> Error {
    let name = name.as_ref();

    Error::catalog(roastedduck_common::byte_format!(
        "{} with name {name} does not exist!",
        ty.display_name()
    ))
    .with_subtype("MISSING_ENTRY")
    .with_extra_info_slot("position")
    .with_extra_info_slot("location")
    .with_extra_info("name", name)
    .with_extra_info("type", ty.display_name())
    .with_extra_info_round_trip()
}

/// `CatalogException::EntryAlreadyExists`, thrown while the statement executes, so that
/// it is caught into an `ErrorData` and thrown again before the client sees it.
fn entry_already_exists(ty: CatalogType, name: impl AsRef<[u8]>) -> Error {
    let name = name.as_ref();

    Error::catalog(roastedduck_common::byte_format!(
        "{} with name \"{name}\" already exists!",
        ty.display_name()
    ))
    .with_subtype("ENTRY_ALREADY_EXISTS")
    .with_extra_info("name", name)
    .with_extra_info("type", ty.display_name())
    .with_extra_info_round_trip()
}

#[cfg(test)]
mod tests {
    use roastedduck_types::LogicalType;

    use super::*;
    use crate::{TransactionManager, TypeEntry};

    #[test]
    fn collation_entries_keep_their_transform_and_ignore_duplicate_extension_registration() {
        let catalog = Catalog::new("system").unwrap();
        let collation = |combinable| crate::CollationEntry {
            function: roastedduck_function::ScalarFunction::new(
                "test_transform",
                vec![LogicalType::VARCHAR],
                LogicalType::VARCHAR,
                |_, _, _| Ok(()),
            ),
            combinable,
            not_required_for_equality: false,
        };
        catalog
            .register_builtin_collation("builtin_test", collation(true))
            .unwrap();
        let schema = catalog
            .schema(&Transaction::system(), &SchemaKey::main())
            .unwrap();
        let schema = schema.as_schema().unwrap();
        assert!(schema.collations.get_committed("builtin_test").is_some());
        assert!(schema.functions.get_committed("test_transform").is_none());

        catalog
            .register_collation("extension_test", collation(true))
            .unwrap();
        let original = schema.collations.get_committed("extension_test").unwrap();
        let transform = schema.functions.get_committed("test_transform").unwrap();
        catalog
            .register_collation("extension_test", collation(false))
            .unwrap();
        let repeated = schema.collations.get_committed("extension_test").unwrap();
        assert!(Arc::ptr_eq(&original, &repeated));
        let EntryKind::Collation(entry) = &repeated.kind else {
            panic!("a collation must keep its catalog type");
        };
        assert!(entry.combinable);
        assert!(Arc::ptr_eq(
            &transform,
            &schema.functions.get_committed("test_transform").unwrap()
        ));
    }

    /// A loaded entry whose stored dependency is missing is refused, as DuckDB's
    /// `CreateDependency` refuses it while `CheckpointReader` creates the entry: the database
    /// does not open (re-review 2, R1).
    #[test]
    fn a_loaded_entry_whose_dependency_is_missing_is_refused() {
        let catalog = Catalog::new("db").unwrap();
        let with_dependency = |name: &str| {
            let mut entry = catalog.new_entry(name, EntryKind::Table(crate::TableEntry::default()));
            entry.dependencies = vec![roastedduck_ast::LogicalDependency::on_entry(
                "db",
                roastedduck_ast::CatalogType::TypeEntry,
                SchemaKey::main(),
                "mood",
            )];
            entry
        };
        let error = catalog
            .create_entry_committed(&SchemaKey::main(), with_dependency("t2"))
            .unwrap_err();
        assert_eq!(error.kind(), roastedduck_common::ErrorKind::Internal);
        assert_eq!(error.raw_message(), "Couldn't locate entry: 'main.mood(Type)'");
        let mood = catalog.new_entry(
            "mood",
            EntryKind::Type(TypeEntry {
                user_type: LogicalType::INTEGER,
            }),
        );
        catalog.create_entry_committed(&SchemaKey::main(), mood).unwrap();
        catalog
            .create_entry_committed(&SchemaKey::main(), with_dependency("t2"))
            .unwrap();
    }

    #[test]
    fn attached_identity_is_allocated_after_initialization_and_only_once() {
        let allocator = Arc::new(crate::OidAllocator::default());
        let catalog = Catalog::unregistered("attached", Arc::clone(&allocator)).unwrap();
        let provisional = catalog.oid();
        assert_eq!(provisional, 20_000);
        let schema = catalog
            .schema(&Transaction::system(), &SchemaKey::main())
            .unwrap();
        assert!(schema.oid > provisional);
        assert_eq!(catalog.oid(), provisional);
        let initialized = catalog.new_entry("loaded", EntryKind::Schema(SchemaEntry::default()));
        catalog.finalize_registration();
        assert!(catalog.oid() > initialized.oid);
        let identity = catalog.oid();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| catalog.finalize_registration());
            }
        });
        assert_eq!(catalog.oid(), identity);
        assert_eq!(allocator.next_oid(), identity + 1);
    }

    #[test]
    fn default_macro_entries_and_schemas_are_allocated_on_first_lookup() {
        let catalog = Catalog::new("system").unwrap();
        let defaults = Arc::downgrade(&catalog.default_entries);
        catalog.register_default_entry(
            "pg_catalog",
            "lazy_macro",
            EntryKind::Macro(crate::MacroEntry::new(vec![])),
        );
        assert!(catalog.schemas.get_committed_existing("pg_catalog").is_none());
        let marker = catalog.new_entry("marker", EntryKind::Schema(SchemaEntry::default()));
        assert_eq!(
            marker.oid, 20_002,
            "registration must consume no object IDs beyond main's chain root"
        );
        let schema = catalog
            .schema(&Transaction::system(), &SchemaKey::new("pg_catalog"))
            .unwrap();
        assert_eq!(schema.oid, marker.oid + 1);
        let functions = &schema.as_schema().unwrap().functions;
        assert!(functions.get_committed_existing("lazy_macro").is_none());
        let entry = functions.get(&Transaction::system(), "lazy_macro").unwrap();
        assert_eq!(entry.oid, schema.oid + 1);
        assert!(Arc::ptr_eq(
            &entry,
            &functions.get(&Transaction::system(), "lazy_macro").unwrap()
        ));
        assert_eq!(functions.scan(&Transaction::system()).len(), 1);
        drop(schema);
        drop(catalog);
        assert!(
            defaults.upgrade().is_none(),
            "default factories must not retain the catalog registry"
        );
    }

    #[test]
    fn deferred_default_is_published_once_for_concurrent_lookups() {
        let catalog = Catalog::new("system").unwrap();
        catalog.register_default_entry(
            "main",
            "lazy_macro",
            EntryKind::Macro(crate::MacroEntry::new(vec![])),
        );
        let entries = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        catalog
                            .get_entry(
                                &Transaction::system(),
                                CatalogType::Macro,
                                &SchemaKey::main(),
                                "lazy_macro",
                            )
                            .unwrap()
                    })
                })
                .collect();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(entries.iter().all(|entry| Arc::ptr_eq(entry, &entries[0])));
        assert_eq!(
            catalog
                .new_entry("marker", EntryKind::Schema(SchemaEntry::default()))
                .oid,
            20_003
        );
    }

    #[test]
    fn unobserved_default_cannot_be_shadowed_and_survives_rollback() {
        let catalog = Catalog::new("system").unwrap();
        catalog.register_default_entry(
            "main",
            "lazy_macro",
            EntryKind::Macro(crate::MacroEntry::new(vec![])),
        );
        let manager = TransactionManager::default();
        let transaction = manager.begin();
        let schema = catalog.schema(&transaction, &SchemaKey::main()).unwrap();
        let functions = &schema.as_schema().unwrap().functions;
        assert!(functions.get_committed_existing("lazy_macro").is_none());
        let attempted = catalog.new_entry("lazy_macro", EntryKind::Macro(crate::MacroEntry::new(vec![])));
        assert!(!functions.create(&transaction, attempted).unwrap());
        let generated = functions.get(&transaction, "lazy_macro").unwrap();
        assert!(generated.internal);
        manager.rollback(&transaction);
        assert!(Arc::ptr_eq(
            &generated,
            &functions.get(&Transaction::system(), "lazy_macro").unwrap()
        ));
    }

    #[test]
    fn transaction_chain_and_successful_drop_nodes_have_instance_owned_ids() {
        let catalog = Catalog::new("system").unwrap();
        let manager = TransactionManager::default();
        let schema = catalog
            .schema(&Transaction::system(), &SchemaKey::main())
            .unwrap();
        let functions = &schema.as_schema().unwrap().functions;
        let transaction = manager.begin();
        let mut entry = catalog.new_entry("user_macro", EntryKind::Macro(crate::MacroEntry::new(vec![])));
        entry.temporary = true;
        let original_oid = entry.oid;
        assert!(functions.create(&transaction, entry).unwrap());
        manager.commit(&transaction).unwrap();
        let marker = catalog.new_entry("marker", EntryKind::Schema(SchemaEntry::default()));
        assert_eq!(
            marker.oid,
            original_oid + 2,
            "the actual INVALID chain node consumes one ID"
        );
        let transaction = manager.begin();
        assert!(!functions.drop_entry(&transaction, "missing", false).unwrap());
        assert!(functions.drop_entry(&transaction, "user_macro", false).unwrap());
        manager.rollback(&transaction);
        assert_eq!(
            functions.get(&Transaction::system(), "user_macro").unwrap().oid,
            original_oid
        );
        assert_eq!(
            catalog
                .new_entry("after", EntryKind::Schema(SchemaEntry::default()))
                .oid,
            marker.oid + 2,
            "only the actual DELETED node consumes an ID, including after rollback"
        );
    }

    #[test]
    fn rename_nodes_keep_snapshot_visibility_and_rollback_identity() {
        let catalog = Catalog::new("system").unwrap();
        let manager = TransactionManager::default();
        let schema = catalog
            .schema(&Transaction::system(), &SchemaKey::main())
            .unwrap();
        let set = &schema.as_schema().unwrap().functions;
        let create = manager.begin();
        let mut entry = catalog.new_entry("old", EntryKind::Macro(crate::MacroEntry::new(vec![])));
        entry.temporary = true;
        let oid = entry.oid;
        assert!(set.create(&create, entry).unwrap());
        manager.commit(&create).unwrap();
        let reader = manager.begin();
        let rename = manager.begin();
        let renamed = catalog.new_entry("new", EntryKind::Macro(crate::MacroEntry::new(vec![])));
        let allocated_before = renamed.oid;
        assert!(
            set.rename(&rename, "old", renamed, StorageHook::None, None)
                .unwrap()
        );
        assert!(set.get(&rename, "old").is_none());
        assert_eq!(set.get(&rename, "new").unwrap().oid, oid);
        assert_eq!(set.get(&reader, "old").unwrap().oid, oid);
        assert!(set.get(&reader, "new").is_none());
        assert_eq!(
            catalog
                .new_entry("marker", EntryKind::Schema(SchemaEntry::default()))
                .oid,
            allocated_before + 5,
            "rename creates three rename/delete nodes plus a new chain root"
        );
        manager.rollback(&rename);
        assert_eq!(set.get(&Transaction::system(), "old").unwrap().oid, oid);
        assert!(set.get(&Transaction::system(), "new").is_none());
        manager.rollback(&reader);
        let rename = manager.begin();
        let renamed = catalog.new_entry("new", EntryKind::Macro(crate::MacroEntry::new(vec![])));
        assert!(
            set.rename(&rename, "old", renamed, StorageHook::None, None)
                .unwrap()
        );
        manager.commit(&rename).unwrap();
        assert!(set.get(&Transaction::system(), "old").is_none());
        assert_eq!(set.get(&Transaction::system(), "new").unwrap().oid, oid);
    }

    #[test]
    fn object_ids_are_owned_by_the_instance_and_shared_with_attached_catalogs() {
        let left = Catalog::with_oid_allocator("system", Arc::default()).unwrap();
        let right = Catalog::with_oid_allocator("system", Arc::default()).unwrap();
        assert_eq!(
            left.new_entry("a", EntryKind::Schema(SchemaEntry::default())).oid,
            20_002
        );
        assert_eq!(
            right
                .new_entry("a", EntryKind::Schema(SchemaEntry::default()))
                .oid,
            20_002
        );
        let attached = Catalog::with_oid_allocator("attached", left.oid_allocator()).unwrap();
        let temp = Catalog::with_oid_allocator("temp", left.oid_allocator()).unwrap();
        let ids = [
            attached.oid(),
            attached
                .schema(&Transaction::system(), &SchemaKey::main())
                .unwrap()
                .oid,
            temp.oid(),
            temp.schema(&Transaction::system(), &SchemaKey::main())
                .unwrap()
                .oid,
            left.new_entry("b", EntryKind::Schema(SchemaEntry::default())).oid,
        ];
        assert_eq!(ids, [20_003, 20_004, 20_006, 20_007, 20_009]);
        assert_eq!(
            right
                .new_entry("b", EntryKind::Schema(SchemaEntry::default()))
                .oid,
            20_003
        );
    }

    #[test]
    fn lazy_default_type_generation_uses_its_catalogs_allocator() {
        let left = Catalog::new("system").unwrap();
        let right = Catalog::new("system").unwrap();
        let a = left
            .get_entry(
                &Transaction::system(),
                CatalogType::Type,
                &SchemaKey::main(),
                "INTEGER",
            )
            .unwrap();
        let b = right
            .get_entry(
                &Transaction::system(),
                CatalogType::Type,
                &SchemaKey::main(),
                "INTEGER",
            )
            .unwrap();
        assert_eq!(a.oid, b.oid);
        let next = left.new_entry("next", EntryKind::Schema(SchemaEntry::default()));
        assert!(next.oid > a.oid);
    }

    fn type_entry(name: impl AsRef<[u8]>) -> CatalogEntry {
        let name = name.as_ref();

        CatalogEntry::new(
            name,
            EntryKind::Type(TypeEntry {
                user_type: LogicalType::INTEGER,
            }),
        )
    }

    #[test]
    fn client_function_removal_is_opt_in_and_transactional() {
        let catalog = Catalog::new("system").unwrap();
        let manager = TransactionManager::default();
        let transaction = manager.begin();
        let mut entry = CatalogEntry::new(
            "python_udf",
            EntryKind::ScalarFunction(roastedduck_function::ScalarFunctionSet::new("python_udf")),
        );
        entry.internal = true;
        catalog
            .create_entry(
                &transaction,
                &SchemaKey::main(),
                entry,
                OnCreateConflict::ErrorOnConflict,
            )
            .unwrap();
        manager.commit(&transaction).unwrap();

        let transaction = manager.begin();
        let error = catalog
            .drop_entry(
                &transaction,
                CatalogType::ScalarFunction,
                &SchemaKey::main(),
                "python_udf",
                false,
                false,
            )
            .unwrap_err();
        assert!(error.to_string().contains("internal system entry"));
        catalog
            .drop_entry_with_internal(
                &transaction,
                CatalogType::ScalarFunction,
                &SchemaKey::main(),
                "python_udf",
                false,
                false,
                true,
            )
            .unwrap();
        assert!(
            catalog
                .get_entry(
                    &transaction,
                    CatalogType::ScalarFunction,
                    &SchemaKey::main(),
                    "python_udf"
                )
                .is_none()
        );
        manager.rollback(&transaction);

        let transaction = manager.begin();
        assert!(
            catalog
                .get_entry(
                    &transaction,
                    CatalogType::ScalarFunction,
                    &SchemaKey::main(),
                    "python_udf"
                )
                .is_some()
        );
        catalog
            .drop_entry_with_internal(
                &transaction,
                CatalogType::ScalarFunction,
                &SchemaKey::main(),
                "python_udf",
                false,
                false,
                true,
            )
            .unwrap();
        manager.commit(&transaction).unwrap();
        let transaction = manager.begin();
        assert!(
            catalog
                .get_entry(
                    &transaction,
                    CatalogType::ScalarFunction,
                    &SchemaKey::main(),
                    "python_udf"
                )
                .is_none()
        );
        assert!(
            catalog
                .drop_entry_with_internal(
                    &transaction,
                    CatalogType::Type,
                    &SchemaKey::main(),
                    "INTEGER",
                    false,
                    false,
                    true
                )
                .is_err()
        );
    }

    #[test]
    fn builtin_types_exist_in_every_main_schema() {
        let catalog = Catalog::new("memory").unwrap();
        let manager = TransactionManager::default();
        let transaction = manager.begin();
        let error = catalog
            .create_entry(
                &transaction,
                &SchemaKey::main(),
                type_entry("INTEGER"),
                OnCreateConflict::ErrorOnConflict,
            )
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Catalog Error: Type with name \"INTEGER\" already exists!"
        );
        let created = catalog
            .create_entry(
                &transaction,
                &SchemaKey::main(),
                type_entry("integer"),
                OnCreateConflict::IgnoreOnConflict,
            )
            .unwrap();
        assert!(!created);
        assert!(
            catalog
                .create_entry(
                    &transaction,
                    &SchemaKey::main(),
                    type_entry("mood"),
                    OnCreateConflict::ErrorOnConflict
                )
                .unwrap()
        );
        assert!(
            catalog
                .get_entry(&transaction, CatalogType::Type, &SchemaKey::main(), "MOOD")
                .is_some()
        );
        catalog
            .drop_entry(
                &transaction,
                CatalogType::Type,
                &SchemaKey::main(),
                "mood",
                false,
                false,
            )
            .unwrap();
        assert!(
            catalog
                .get_entry(&transaction, CatalogType::Type, &SchemaKey::main(), "mood")
                .is_none()
        );
    }
}
