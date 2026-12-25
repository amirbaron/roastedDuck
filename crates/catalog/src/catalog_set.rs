use std::collections::BTreeMap;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_ast::SchemaKey;
use roastedduck_common::{ByteString, Error, ErrorKind, Result};

use crate::dependency_manager::{DependencyManager, Link};
use crate::transaction::{
    CommitCheck, DatabaseId, StorageHook, TRANSACTION_ID_START, Transaction, TransactionData, TransactionExt,
};
use crate::{CatalogEntry, WalRecord};

/// One version in an entry chain.
#[derive(Debug)]
pub(crate) struct Version {
    /// The creating transaction's id while uncommitted, then its commit timestamp.
    timestamp: AtomicU64,
    /// `None` is a tombstone (a dropped entry, or the root of a chain created by an
    /// uncommitted transaction).
    entry: Option<Arc<CatalogEntry>>,
    /// INVALID/DELETED catalog nodes have identities too, although they are not
    /// visible named entries. Keep that identity with the real version node.
    _internal_oid: Option<u64>,
}

impl Drop for Version {
    /// The last version holding an entry drops its stored trees, recursively: on the stack
    /// they take ([`CatalogEntry::stack_size`]), on whichever thread cleans up, rolls back
    /// or closes the catalog.
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            roastedduck_common::stack::grow_to(entry.stack_size(), move || drop(entry));
        }
    }
}

impl Version {
    fn new(timestamp: u64, entry: Option<Arc<CatalogEntry>>) -> Arc<Self> {
        Arc::new(Self {
            timestamp: AtomicU64::new(timestamp),
            entry,
            _internal_oid: None,
        })
    }

    fn tombstone(timestamp: u64, catalog: &CatalogName) -> Arc<Self> {
        Arc::new(Self {
            timestamp: AtomicU64::new(timestamp),
            entry: None,
            _internal_oid: Some(catalog.next_oid()),
        })
    }

    fn renamed(timestamp: u64, entry: Arc<CatalogEntry>, catalog: &CatalogName) -> Arc<Self> {
        Arc::new(Self {
            timestamp: AtomicU64::new(timestamp),
            entry: Some(entry),
            _internal_oid: Some(catalog.next_oid()),
        })
    }

    fn timestamp(&self) -> u64 {
        self.timestamp.load(Ordering::Acquire)
    }

    pub(crate) fn commit(&self, commit_id: u64) {
        self.timestamp.store(commit_id, Ordering::Release);
    }

    /// Whether this version is a drop (no entry).
    pub(crate) fn is_tombstone(&self) -> bool {
        self.entry.is_none()
    }

    /// The entry of this version (`None` for a tombstone).
    pub(crate) fn entry(&self) -> Option<&Arc<CatalogEntry>> {
        self.entry.as_ref()
    }
}

/// Outcome of a detailed lookup (DuckDB's `EntryLookup::FailureReason`).
#[derive(Debug)]
pub enum Lookup {
    Found(Arc<CatalogEntry>),
    /// No entry by this name ever existed.
    NotPresent,
    /// The visible version is a drop.
    Deleted,
    /// Only versions invisible to this transaction exist.
    Invisible,
}

/// The key spelling of DuckDB's case-insensitive catalog map stays unchanged when
/// versions are replaced or cleaned up. Suggestions compare that spelling as bytes.
#[derive(Debug)]
struct EntryChain {
    name: ByteString,
    versions: Vec<Arc<Version>>,
}

impl EntryChain {
    fn committed(mut entry: CatalogEntry) -> Self {
        entry.measure_trees();
        Self {
            name: entry.name().to_owned(),
            versions: vec![Version::new(0, Some(Arc::new(entry)))],
        }
    }
}

impl Deref for EntryChain {
    type Target = Vec<Arc<Version>>;

    fn deref(&self) -> &Self::Target {
        &self.versions
    }
}

impl DerefMut for EntryChain {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.versions
    }
}

/// Name-keyed, versioned storage for catalog entries (DuckDB's `CatalogSet`).
///
/// Names are case-insensitive. Each chain is ordered newest first.
#[derive(Debug, Default)]
pub struct CatalogSet {
    chains: Mutex<BTreeMap<ByteString, EntryChain>>,
    /// The catalog the set belongs to.
    catalog: CatalogName,
    /// The key of the schema the set belongs to (empty for the set of schemas).
    schema: SchemaKey,
    /// `DefaultTypeGenerator` belongs only to a schema's type set.
    default_types: bool,
    all_default_types: AtomicBool,
    defaults: Mutex<Vec<DeferredEntry>>,
    /// Whether `defaults` holds entries a scan has not created yet (DuckDB's
    /// `DefaultGenerator::created_all_entries`, cleared again by a new default).
    pending_defaults: AtomicBool,
}

struct DeferredEntry {
    name: ByteString,
    create: Arc<dyn Fn() -> CatalogEntry + Send + Sync>,
}

impl std::fmt::Debug for DeferredEntry {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DeferredEntry")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// The schema with key `schema` as the subject of a dependency (`CatalogEntryInfo` of a
/// `SchemaCatalogEntry`): its name, in the schema containing it.
pub fn schema_info(schema: &SchemaKey) -> roastedduck_ast::CatalogEntryInfo {
    roastedduck_ast::CatalogEntryInfo {
        catalog_type: roastedduck_ast::CatalogType::SchemaEntry,
        schema: schema.parent().unwrap_or_default(),
        name: schema.leaf(),
        table: ByteString::new(),
    }
}

/// The name of a catalog, shared by its sets: `ALTER DATABASE ... SET ALIAS TO` renames
/// the attached database, and DuckDB's catalog name is the attached database's
/// (`Catalog::GetName`). The sets also share the catalog's object ids and its dependency
/// manager.
#[derive(Clone, Debug)]
pub struct CatalogName(
    Arc<std::sync::RwLock<Arc<[u8]>>>,
    Arc<crate::OidAllocator>,
    Arc<DependencyManager>,
    DatabaseId,
);

impl Default for CatalogName {
    fn default() -> Self {
        Self::new("")
    }
}

impl CatalogName {
    pub fn new(name: impl AsRef<[u8]>) -> Self {
        Self::with_oid_allocator(name, Arc::default())
    }

    pub fn with_oid_allocator(name: impl AsRef<[u8]>, allocator: Arc<crate::OidAllocator>) -> Self {
        let name = name.as_ref();
        let database = if name.eq_ignore_ascii_case(b"system") {
            DatabaseId::SYSTEM
        } else {
            DatabaseId::unique()
        };
        Self(
            Arc::new(std::sync::RwLock::new(Arc::from(name))),
            allocator,
            Arc::new(DependencyManager::new(
                name.eq_ignore_ascii_case(crate::TEMP_CATALOG.as_bytes()),
                database,
            )),
            database,
        )
    }

    /// The database of the catalog, whatever its name is.
    pub fn database(&self) -> DatabaseId {
        self.3
    }

    /// The catalog's dependency manager.
    pub(crate) fn dependency_manager(&self) -> &Arc<DependencyManager> {
        &self.2
    }

    pub fn next_oid(&self) -> u64 {
        self.1.next_oid()
    }

    pub fn oid_allocator(&self) -> Arc<crate::OidAllocator> {
        Arc::clone(&self.1)
    }

    pub fn get(&self) -> Arc<[u8]> {
        Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Renames the catalog (`AttachedDatabase::SetName`).
    pub fn set(&self, name: impl AsRef<[u8]>) {
        let name = name.as_ref();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::from(name);
    }
}

fn key(name: impl AsRef<[u8]>) -> ByteString {
    let name = name.as_ref();
    name.as_ref().to_ascii_lowercase().into()
}

/// We created this version, or it was committed before we started.
fn visible(transaction: TransactionData, timestamp: u64) -> bool {
    timestamp == transaction.transaction_id || timestamp < transaction.start_time
}

/// Another transaction wrote this version and it is not part of our snapshot.
fn conflicts(transaction: TransactionData, timestamp: u64) -> bool {
    let other_active = timestamp >= TRANSACTION_ID_START && timestamp != transaction.transaction_id;
    let committed_after_start = timestamp < TRANSACTION_ID_START && timestamp > transaction.start_time;
    other_active || committed_after_start
}

impl CatalogSet {
    /// An empty set of schema `schema` of catalog `catalog`.
    pub fn new(catalog: &CatalogName, schema: SchemaKey) -> Self {
        Self {
            chains: Mutex::default(),
            catalog: catalog.clone(),
            schema,
            default_types: false,
            all_default_types: AtomicBool::new(false),
            defaults: Mutex::default(),
            pending_defaults: AtomicBool::new(false),
        }
    }

    /// A type set with DuckDB's lazy builtin generator in `main`.
    pub fn with_default_types(catalog: &CatalogName, schema: &SchemaKey) -> Self {
        Self {
            default_types: schema.is_named(crate::DEFAULT_SCHEMA),
            ..Self::new(catalog, schema.clone())
        }
    }

    /// The database the set belongs to.
    pub(crate) fn database(&self) -> DatabaseId {
        self.catalog.database()
    }

    /// The name of the catalog the set belongs to.
    pub fn catalog_name(&self) -> Arc<[u8]> {
        self.catalog.get()
    }

    /// The key of the schema the set belongs to (empty for the set of schemas).
    pub fn schema_name(&self) -> &SchemaKey {
        &self.schema
    }

    /// Installs validated default data without constructing an entry or consuming an OID.
    pub fn register_default(
        &self,
        name: impl Into<ByteString>,
        create: Arc<dyn Fn() -> CatalogEntry + Send + Sync>,
    ) {
        self.defaults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(DeferredEntry {
                name: name.into(),
                create,
            });
        self.pending_defaults.store(true, Ordering::Release);
    }

    fn create_default(&self, name: &[u8]) {
        let factory = self
            .defaults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(name))
            .map(|entry| Arc::clone(&entry.create));
        if let Some(create) = factory {
            let mut chains = self.lock();
            let name = key(name);
            // The factory clones prevalidated data only. It cannot perform
            // catalog lookup, parsing or binding while this lock is held.
            chains
                .entry(name)
                .or_insert_with(|| EntryChain::committed(create()));
        }
    }

    /// Creates the defaults no scan created yet (`CreateDefaultEntries`); a default created
    /// stays, so later scans skip this.
    fn create_defaults(&self) {
        if !self.pending_defaults.swap(false, Ordering::AcqRel) {
            return;
        }
        let names: Vec<_> = self
            .defaults
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        for name in names {
            self.create_default(&name);
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<ByteString, EntryChain>> {
        self.chains.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn create_default_type(
        &self,
        chains: &mut BTreeMap<ByteString, EntryChain>,
        name: &[u8],
        name_key: &ByteString,
    ) {
        if !self.default_types || chains.contains_key(name_key) {
            return;
        }
        let Some(id) = roastedduck_types::builtin_type_id(name) else {
            return;
        };
        if id == roastedduck_types::LogicalTypeId::Invalid {
            return;
        }
        let mut entry = CatalogEntry::with_oid(
            name,
            crate::EntryKind::Type(crate::TypeEntry {
                user_type: roastedduck_types::LogicalType::simple(id),
            }),
            self.catalog.next_oid(),
        );
        entry.internal = true;
        entry.temporary = true;
        chains.insert(name_key.to_owned(), EntryChain::committed(entry));
    }

    fn create_default_types(&self, chains: &mut BTreeMap<ByteString, EntryChain>) {
        if self.default_types && !self.all_default_types.load(Ordering::Relaxed) {
            for name in roastedduck_types::builtin_type_names() {
                self.create_default_type(chains, name.as_bytes(), &key(name));
            }
            self.all_default_types.store(true, Ordering::Relaxed);
        }
    }

    /// Adds an entry visible to every transaction (built-in objects, and entries of a
    /// loaded checkpoint, whose dependency links are committed with them).
    pub fn create_committed(&self, entry: CatalogEntry) -> Result<()> {
        let links = if entry.internal {
            Vec::new()
        } else {
            self.entry_links(&entry)
        };
        {
            let mut chains = self.lock();
            let name = key(entry.name());
            if chains.contains_key(&name) {
                return Err(Error::internal(roastedduck_common::byte_format!(
                    "Entry with name \"{}\" already exists",
                    entry.name()
                )));
            }
            chains.insert(name, EntryChain::committed(entry));
        }
        for link in links {
            self.links().create_dependency(None, link)?;
        }
        Ok(())
    }

    /// The catalog's dependency manager.
    fn links(&self) -> &Arc<DependencyManager> {
        self.catalog.dependency_manager()
    }

    /// `entry` of this set as the dependency manager names it.
    fn entry_info(&self, entry: &CatalogEntry) -> roastedduck_ast::CatalogEntryInfo {
        entry.info(&self.schema)
    }

    /// The links the dependency manager records for `entry` (`AddEntryInternal` with
    /// `CreateDependencies`): one on its schema, which every entry depends on (without
    /// flags for an index, `CreateDependencies`' legacy correction), one per entry it
    /// depends on in this catalog, and the ownership of its owner. A nested schema depends
    /// on its parent (`DuckSchemaEntry::CreateSchema`) the same way.
    fn entry_links(&self, entry: &CatalogEntry) -> Vec<Link> {
        use roastedduck_ast::{CatalogType as AstCatalogType, LogicalDependency};
        let dependent = self.entry_info(entry);
        let mut links = Vec::new();
        // A trigger goes into its table's set, not through its schema
        // (`DuckTableEntry::CreateTrigger`), so it does not depend on the schema.
        if !self.schema.is_empty() && entry.catalog_type() != crate::CatalogType::Trigger {
            let flags = if entry.catalog_type() == crate::CatalogType::Index {
                LogicalDependency::NO_FLAGS
            } else {
                LogicalDependency::BLOCKING
            };
            links.push(Link::dependency(&dependent, schema_info(&self.schema), flags));
        }
        let catalog = self.catalog.get();
        for dependency in &entry.dependencies {
            let other_catalog =
                !dependency.catalog.is_empty() && !dependency.catalog.eq_ignore_ascii_case(&catalog);
            if other_catalog || dependency.entry.catalog_type == AstCatalogType::SchemaEntry {
                continue;
            }
            links.push(Link::dependency(
                &dependent,
                dependency.entry.clone(),
                dependency.flags,
            ));
        }
        if let Some(owner) = &entry.owned_by {
            links.push(Link::ownership(owner, &dependent));
        }
        links
    }

    /// Bootstrap's ordinary `CreateEntry` has an INVALID chain root too; generated
    /// defaults and loaded committed entries use `create_committed` directly.
    pub fn create_committed_chain(&self, mut entry: CatalogEntry) -> Result<()> {
        entry.measure_trees();
        self.create_default(entry.name());
        let mut chains = self.lock();
        let name = key(entry.name());
        if chains.contains_key(&name) {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "Entry with name \"{}\" already exists",
                entry.name()
            )));
        }
        let original_name = entry.name().to_owned();
        let root = Version::tombstone(0, &self.catalog);
        chains.insert(
            name,
            EntryChain {
                name: original_name,
                versions: vec![Version::new(0, Some(Arc::new(entry))), root],
            },
        );
        Ok(())
    }

    /// Replaces the built-in entry of that name by `entry`, or adds it, visible to every
    /// transaction (an extension altering a built-in, DuckDB's `ALTER_ON_CONFLICT` on the
    /// system catalog). Transactions holding the old entry keep it.
    pub fn replace_committed(&self, mut entry: CatalogEntry) {
        entry.measure_trees();
        let mut chains = self.lock();
        let name = key(entry.name());
        if let Some(chain) = chains.get_mut(&name) {
            // `UpdateEntry` replaces the value, not the map key's spelling.
            chain.versions = vec![Version::new(0, Some(Arc::new(entry)))];
        } else {
            chains.insert(name, EntryChain::committed(entry));
        }
    }

    /// The built-in (committed) entry called `name`, ignoring transactions.
    pub fn get_committed(&self, name: impl AsRef<[u8]>) -> Option<Arc<CatalogEntry>> {
        let name = name.as_ref();

        self.create_default(name);

        self.get_committed_existing(name)
    }

    pub fn get_committed_existing(&self, name: impl AsRef<[u8]>) -> Option<Arc<CatalogEntry>> {
        let name = name.as_ref();

        let chains = self.lock();
        chains
            .get(&key(name))
            .and_then(|chain| {
                chain
                    .iter()
                    .find(|version| version.timestamp() < TRANSACTION_ID_START)
            })
            .and_then(|version| version.entry.clone())
    }

    /// Creates `entry` in `transaction`. Returns `false` if a visible entry with that name
    /// already exists (callers turn this into the appropriate "already exists" error).
    pub fn create(self: &Arc<Self>, transaction: &Transaction, entry: CatalogEntry) -> Result<bool> {
        self.create_logged(transaction, entry, WalRecord::Create)
    }

    /// [`CatalogSet::create`], logged as `wal`.
    fn create_logged(
        self: &Arc<Self>,
        transaction: &Transaction,
        mut entry: CatalogEntry,
        wal: WalRecord,
    ) -> Result<bool> {
        entry.measure_trees();
        let name = key(entry.name());
        let original_name = entry.name().to_owned();
        // StartChain checks generated defaults before constructing a new root.
        // A default is committed independently of the user's transaction.
        self.create_default(&original_name);
        // `CatalogSet::CreateEntry`: the dependency manager records the new entry's links
        // before the entry is added (`AddObject`).
        if !entry.internal {
            for link in self.entry_links(&entry) {
                self.links().create_dependency(Some(transaction), link)?;
            }
        }
        let hook = match &entry.kind {
            crate::EntryKind::Index(index) => index.storage.as_ref().map_or(StorageHook::None, |info| {
                StorageHook::CreatedIndex(
                    Arc::clone(info),
                    roastedduck_storage::index::IndexId::Catalog(entry.oid),
                )
            }),
            _ => StorageHook::None,
        };
        let version = Version::new(transaction.transaction_id, Some(Arc::new(entry)));
        {
            let snapshot = transaction.snapshot(self.catalog.database());
            let mut chains = self.lock();
            self.create_default_type(&mut chains, &original_name, &name);
            match chains.get_mut(&name) {
                None => {
                    // Start the chain with a tombstone so concurrent transactions see
                    // "nothing" instead of our uncommitted entry.
                    chains.insert(
                        name.clone(),
                        EntryChain {
                            name: original_name,
                            versions: vec![Arc::clone(&version), Version::tombstone(0, &self.catalog)],
                        },
                    );
                }
                Some(chain) => {
                    let head = &chain[0];
                    if conflicts(snapshot, head.timestamp()) {
                        return Err(Error::new_bytes(
                            ErrorKind::Transaction,
                            roastedduck_common::byte_format!(
                                "Catalog write-write conflict on create with \"{}\"",
                                display_name(head, &name)
                            ),
                        ));
                    }
                    if head.entry.is_some() {
                        return Ok(false);
                    }
                    chain.insert(0, Arc::clone(&version));
                }
            }
        }
        transaction.push_catalog_change(Arc::clone(self), name, version, hook, wal);
        Ok(true)
    }

    /// Replaces the visible entry called `name` by `entry` (DuckDB's `AlterEntry`)
    /// without logging the change. Returns `false` if no visible entry exists.
    pub fn alter(
        self: &Arc<Self>,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
        entry: CatalogEntry,
    ) -> Result<bool> {
        let name = name.as_ref();

        self.alter_with_hook(transaction, name, entry, StorageHook::None, None)
    }

    /// Renames the visible entry called `name` to the name of `entry`, which replaces it
    /// (DuckDB's `AlterEntry` with a rename). Returns `false` if no visible entry exists.
    pub fn rename(
        self: &Arc<Self>,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
        mut entry: CatalogEntry,
        hook: StorageHook,
        info: Option<roastedduck_ast::AlterInfo>,
    ) -> Result<bool> {
        let name = name.as_ref();

        let old = key(name);
        let new_name = key(entry.name());
        if old == new_name {
            return self.alter_with_hook(transaction, name, entry, hook, info);
        }
        entry.measure_trees();
        self.create_default(entry.name());
        let renamed_old;
        let tombstone;
        let renamed_new;
        let replacement;
        let mut renamed_links = None;
        {
            let snapshot = transaction.snapshot(self.catalog.database());
            let mut chains = self.lock();
            if let Some(chain) = chains.get(&new_name) {
                let head = &chain[0];
                if conflicts(snapshot, head.timestamp()) {
                    return Err(Error::new(
                        ErrorKind::Transaction,
                        "Catalog write-write conflict on rename",
                    ));
                }
                if head.entry.is_some() {
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "Could not rename \"{name}\" to \"{}\": another entry with this name already exists!",
                        entry.name()
                    )));
                }
            }
            let Some(chain) = chains.get_mut(&old) else {
                return Ok(false);
            };
            let head = &chain[0];
            if conflicts(snapshot, head.timestamp()) {
                return Err(Error::new_bytes(
                    ErrorKind::Transaction,
                    roastedduck_common::byte_format!(
                        "Catalog write-write conflict on alter with \"{}\"",
                        display_name(head, &old)
                    ),
                ));
            }
            let Some(current) = &head.entry else {
                return Ok(false);
            };
            // A renamed entry keeps its identity.
            entry.oid = current.oid;
            if !current.internal {
                renamed_links = Some((self.entry_info(current), self.entry_info(&entry)));
            }
            renamed_old = Version::renamed(transaction.transaction_id, Arc::clone(current), &self.catalog);
            tombstone = Version::tombstone(transaction.transaction_id, &self.catalog);
            chain.insert(0, Arc::clone(&renamed_old));
            chain.insert(0, Arc::clone(&tombstone));
            let entry = Arc::new(entry);
            renamed_new = Version::renamed(transaction.transaction_id, Arc::clone(&entry), &self.catalog);
            let chain = chains.entry(new_name.clone()).or_insert_with(|| EntryChain {
                name: entry.name().to_owned(),
                versions: vec![Version::tombstone(0, &self.catalog)],
            });
            replacement = Version::new(transaction.transaction_id, Some(entry));
            chain.insert(0, Arc::clone(&renamed_new));
            chain.insert(0, Arc::clone(&replacement));
        }
        transaction.push_catalog_change(
            Arc::clone(self),
            old.clone(),
            renamed_old,
            StorageHook::None,
            WalRecord::None,
        );
        transaction.push_catalog_change(Arc::clone(self), old, tombstone, hook, WalRecord::None);
        transaction.push_catalog_change(
            Arc::clone(self),
            new_name.clone(),
            renamed_new,
            StorageHook::None,
            WalRecord::None,
        );
        let wal = info.map_or(WalRecord::None, |info| WalRecord::Alter(Box::new(info)));
        transaction.push_catalog_change(Arc::clone(self), new_name, replacement, StorageHook::None, wal);
        // `AlterEntry` then `AlterObject`: the links follow the new name.
        if let Some((old, new)) = renamed_links {
            self.links().alter_object(transaction, &old, &new, None)?;
        }
        Ok(true)
    }

    /// [`CatalogSet::alter`] with the storage change of the alter, undone on rollback,
    /// logged as `info`.
    pub fn alter_with_hook(
        self: &Arc<Self>,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
        entry: CatalogEntry,
        hook: StorageHook,
        info: Option<roastedduck_ast::AlterInfo>,
    ) -> Result<bool> {
        self.alter_versioned(transaction, name, entry, hook, info, None)
    }

    /// `ALTER ... OWNED BY` (`CatalogSet::AlterOwnership`): the entry `name` gets the
    /// version `entry`, which `owner` owns. Its links are not written again: the dependency
    /// manager only adds the ownership (`AddOwnership`).
    pub(crate) fn alter_ownership(
        self: &Arc<Self>,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
        entry: CatalogEntry,
        owner: roastedduck_ast::CatalogEntryInfo,
        info: Option<roastedduck_ast::AlterInfo>,
    ) -> Result<bool> {
        self.alter_versioned(transaction, name, entry, StorageHook::None, info, Some(owner))
    }

    fn alter_versioned(
        self: &Arc<Self>,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
        entry: CatalogEntry,
        hook: StorageHook,
        info: Option<roastedduck_ast::AlterInfo>,
        owner: Option<roastedduck_ast::CatalogEntryInfo>,
    ) -> Result<bool> {
        let name = name.as_ref();

        let name = key(name);
        let mut entry = entry;
        entry.measure_trees();
        let version;
        let mut links = None;
        {
            let snapshot = transaction.snapshot(self.catalog.database());
            let mut chains = self.lock();
            let Some(chain) = chains.get_mut(&name) else {
                return Ok(false);
            };
            let head = &chain[0];
            if conflicts(snapshot, head.timestamp()) {
                return Err(Error::new_bytes(
                    ErrorKind::Transaction,
                    roastedduck_common::byte_format!(
                        "Catalog write-write conflict on alter with \"{}\"",
                        display_name(head, &name)
                    ),
                ));
            }
            let Some(current) = &head.entry else {
                return Ok(false);
            };
            // An altered entry keeps its identity.
            entry.oid = current.oid;
            if !current.internal {
                let new_dependencies = (current.dependencies != entry.dependencies).then(|| {
                    self.entry_links(&entry)
                        .into_iter()
                        .filter(|link| !link.ownership)
                        .collect()
                });
                links = Some((
                    self.entry_info(current),
                    self.entry_info(&entry),
                    new_dependencies,
                ));
            }
            version = Version::new(transaction.transaction_id, Some(Arc::new(entry)));
            chain.insert(0, Arc::clone(&version));
        }
        let wal = info.map_or(WalRecord::None, |info| WalRecord::Alter(Box::new(info)));
        transaction.push_catalog_change(Arc::clone(self), name, version, hook, wal);
        match (links, owner) {
            (Some((_, owned, _)), Some(owner)) => {
                self.links()
                    .create_dependency(Some(transaction), Link::ownership(&owner, &owned))?;
            }
            // `AlterEntry` then `AlterObject`: the links are written again, with the
            // entry's new dependencies if binding it again changed them.
            (Some((old, new, new_dependencies)), None) => {
                self.links()
                    .alter_object(transaction, &old, &new, new_dependencies)?;
            }
            (None, _) => {}
        }
        Ok(true)
    }

    /// Drops the entry called `name` with its links. Returns `false` if no visible entry
    /// exists.
    pub fn drop_entry(
        self: &Arc<Self>,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
        allow_internal: bool,
    ) -> Result<bool> {
        let name = name.as_ref();

        self.drop_links(transaction, name)?;
        self.drop_entry_internal(transaction, name, allow_internal)
    }

    /// `DependencyManager::CleanupDependencies`: drops the links of the entry called `name`
    /// that this transaction sees, before the entry itself is dropped.
    pub(crate) fn drop_links(&self, transaction: &Transaction, name: impl AsRef<[u8]>) -> Result<()> {
        let name = key(name.as_ref());
        let visible = {
            let snapshot = transaction.snapshot(self.catalog.database());
            let chains = self.lock();
            let Some(chain) = chains.get(&name) else {
                return Ok(());
            };
            version_for(snapshot, chain).0.entry.clone()
        };
        if let Some(entry) = visible
            && !entry.internal
        {
            self.links().cleanup(transaction, &self.entry_info(&entry))?;
        }
        Ok(())
    }

    /// `CatalogSet::DropEntryInternal`: replaces the entry called `name` by a tombstone of
    /// this transaction. Returns `false` if no visible entry exists.
    pub(crate) fn drop_entry_internal(
        self: &Arc<Self>,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
        allow_internal: bool,
    ) -> Result<bool> {
        let name = key(name.as_ref());
        let version;
        let mut hook = StorageHook::None;
        let dropped;
        {
            let snapshot = transaction.snapshot(self.catalog.database());
            let mut chains = self.lock();
            let Some(chain) = chains.get_mut(&name) else {
                return Ok(false);
            };
            let head = &chain[0];
            if conflicts(snapshot, head.timestamp()) {
                return Err(Error::new_bytes(
                    ErrorKind::Transaction,
                    roastedduck_common::byte_format!(
                        "Catalog write-write conflict on alter with \"{}\"",
                        display_name(head, &name)
                    ),
                ));
            }
            let Some(entry) = &head.entry else {
                return Ok(false);
            };
            dropped = Arc::clone(entry);
            if entry.internal && !allow_internal {
                return Err(Error::catalog(roastedduck_common::byte_format!(
                    "Cannot drop entry \"{}\" because it is an internal system entry",
                    entry.name()
                )));
            }
            match &entry.kind {
                crate::EntryKind::Table(table) => {
                    if let Some(storage) = &table.storage {
                        // The storage is marked as dropped when the drop commits.
                        transaction.local_storage().drop_table(storage);
                        hook = StorageHook::DroppedTable(Arc::clone(storage));
                    }
                }
                crate::EntryKind::Index(index) => {
                    if let Some(info) = &index.storage {
                        hook = StorageHook::DroppedIndex(
                            Arc::clone(info),
                            roastedduck_storage::index::IndexId::Catalog(entry.oid),
                        );
                    }
                }
                _ => {}
            }
            version = Version::tombstone(transaction.transaction_id, &self.catalog);
            chain.insert(0, Arc::clone(&version));
        }
        let check = (!dropped.internal).then(|| CommitCheck::Dropped {
            manager: Arc::clone(self.links()),
            object: self.entry_info(&dropped),
            name: dropped.name().to_owned(),
        });
        transaction.push_catalog_change(Arc::clone(self), name, version, hook, WalRecord::Drop(dropped));
        // `CatalogSet::CommitDrop`: the drop commits only if no other transaction committed
        // an entry depending on the dropped one since this one started.
        if let Some(check) = check {
            transaction.push_catalog_undo(Box::new(check));
        }
        Ok(true)
    }

    /// Fails if another transaction made a version of `name` that `transaction` may not
    /// build on (the conflict check of `CatalogSet::GetEntryInternal`).
    pub(crate) fn check_write_conflict(
        &self,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
    ) -> Result<()> {
        let name = name.as_ref();

        let snapshot = transaction.snapshot(self.catalog.database());
        let chains = self.lock();
        let Some(head) = chains.get(&key(name)).and_then(|chain| chain.first()) else {
            return Ok(());
        };
        if conflicts(snapshot, head.timestamp()) {
            return Err(Error::new_bytes(
                ErrorKind::Transaction,
                roastedduck_common::byte_format!(
                    "Catalog write-write conflict on alter with \"{}\"",
                    display_name(head, &key(name))
                ),
            ));
        }
        Ok(())
    }

    /// `name` as the catalog holds it once every running transaction has committed or
    /// rolled back, without what they changed: the newest committed version
    /// (`CatalogTransaction(MAX_TRANSACTION_ID, VisibilityBound::Through(commit_id))`, the
    /// view `VerifyExistenceOfDependency` checks with). Commits run one at a time, so a
    /// committing transaction sees every earlier commit.
    pub(crate) fn lookup_committed(&self, name: impl AsRef<[u8]>) -> Lookup {
        let name = name.as_ref();

        let chains = self.lock();
        let Some(chain) = chains.get(&key(name)) else {
            return Lookup::NotPresent;
        };
        match chain
            .iter()
            .find(|version| version.timestamp() < TRANSACTION_ID_START)
            .map(|version| &version.entry)
        {
            Some(Some(entry)) => Lookup::Found(Arc::clone(entry)),
            Some(None) => Lookup::Deleted,
            None => Lookup::Invisible,
        }
    }

    /// The entry called `name` that `transaction` sees (as [`CatalogSet::get`]), and
    /// whether `transaction` wrote that version itself.
    pub(crate) fn get_with_origin(
        &self,
        transaction: &Transaction,
        name: impl AsRef<[u8]>,
    ) -> Option<(Arc<CatalogEntry>, bool)> {
        let name = name.as_ref();

        self.create_default(name);
        let snapshot = transaction.snapshot(self.catalog.database());
        let mut chains = self.lock();
        let name_key = key(name);
        self.create_default_type(&mut chains, name, &name_key);
        let (version, _) = version_for(snapshot, chains.get(&name_key)?);
        let entry = Arc::clone(version.entry.as_ref()?);
        Some((entry, version.timestamp() == transaction.transaction_id))
    }

    /// Looks up `name` as seen by `transaction`.
    pub fn lookup(&self, transaction: &Transaction, name: impl AsRef<[u8]>) -> Lookup {
        let name = name.as_ref();

        self.create_default(name);

        let snapshot = transaction.snapshot(self.catalog.database());
        let mut chains = self.lock();
        let name_key = key(name);
        self.create_default_type(&mut chains, name, &name_key);
        let Some(chain) = chains.get(&name_key) else {
            return Lookup::NotPresent;
        };
        let (version, is_visible) = version_for(snapshot, chain);
        match (&version.entry, is_visible) {
            (Some(entry), _) => Lookup::Found(Arc::clone(entry)),
            (None, true) => Lookup::Deleted,
            (None, false) => Lookup::Invisible,
        }
    }

    /// The entry called `name`, if visible to `transaction`.
    pub fn get(&self, transaction: &Transaction, name: impl AsRef<[u8]>) -> Option<Arc<CatalogEntry>> {
        let name = name.as_ref();

        match self.lookup(transaction, name) {
            Lookup::Found(entry) => Some(entry),
            Lookup::NotPresent | Lookup::Deleted | Lookup::Invisible => None,
        }
    }

    /// Every entry visible to `transaction`, in name order.
    pub fn scan(&self, transaction: &Transaction) -> Vec<Arc<CatalogEntry>> {
        let mut entries = Vec::new();
        self.for_each(transaction, |entry| entries.push(Arc::clone(entry)));
        entries
    }

    /// Calls `f` with every entry visible to `transaction`, in name order: [`CatalogSet::scan`]
    /// without collecting the entries. `f` runs with the set locked, so it must not use the
    /// set.
    pub fn for_each(&self, transaction: &Transaction, mut f: impl FnMut(&Arc<CatalogEntry>)) {
        self.create_defaults();
        let snapshot = transaction.snapshot(self.catalog.database());
        let mut chains = self.lock();
        self.create_default_types(&mut chains);
        for chain in chains.values() {
            if let Some(entry) = &version_for(snapshot, chain).0.entry {
                f(entry);
            }
        }
    }

    /// Calls `visible` with every entry visible to `transaction`, and first `conflict` with
    /// every head version `transaction` does not see (another transaction's uncommitted
    /// version, or one committed after it started) that is not a drop (DuckDB 2.0.1's
    /// `CatalogSet::ScanWithConflictDetection`). The callbacks run with the set locked.
    pub fn scan_with_conflict_detection(
        &self,
        transaction: &Transaction,
        mut visible: impl FnMut(&Arc<CatalogEntry>),
        mut conflict: impl FnMut(&Arc<CatalogEntry>) -> Result<()>,
    ) -> Result<()> {
        self.create_defaults();
        let snapshot = transaction.snapshot(self.catalog.database());
        let mut chains = self.lock();
        self.create_default_types(&mut chains);
        for chain in chains.values() {
            if let Some(head) = chain.first()
                && conflicts(snapshot, head.timestamp())
                && let Some(entry) = &head.entry
            {
                conflict(entry)?;
            }
            if let Some(entry) = &version_for(snapshot, chain).0.entry {
                visible(entry);
            }
        }
        Ok(())
    }

    /// The timestamp of the head version of `name`, unless it is a drop.
    pub(crate) fn head_timestamp(&self, name: impl AsRef<[u8]>) -> Option<u64> {
        let chains = self.lock();
        chains
            .get(&key(name.as_ref()))
            .and_then(|chain| chain.first())
            .filter(|head| head.entry.is_some())
            .map(|head| head.timestamp())
    }

    /// Whether the set never held an entry, or holds none any more: then no transaction
    /// sees one, and a scan finds nothing.
    pub fn is_empty(&self) -> bool {
        !self.pending_defaults.load(Ordering::Acquire) && !self.default_types && self.lock().is_empty()
    }

    /// `CatalogSet::SimilarEntry`: materializes defaults and compares map keys,
    /// including keys whose versions are invisible or deleted in this transaction.
    pub fn similar_entry(&self, name: impl AsRef<[u8]>) -> (f64, ByteString) {
        let name = name.as_ref();

        self.create_defaults();

        let mut chains = self.lock();
        self.create_default_types(&mut chains);
        let mut best = (0.0, ByteString::new());
        for chain in chains.values() {
            let score = roastedduck_common::string_util::similarity_rating(&chain.name, name);
            if score > best.0 {
                best = (score, chain.name.clone());
            }
        }
        best
    }

    /// Drops the versions older than the committed `version`, which no transaction can
    /// see any more (`CatalogSet::CleanupEntry`); a drop that is the newest version
    /// removes the whole chain. Old versions hold the storage of altered tables.
    pub(crate) fn cleanup(&self, name: impl AsRef<[u8]>, version: &Arc<Version>) {
        let name = name.as_ref();
        let mut chains = self.lock();
        let Some(chain) = chains.get_mut(name) else { return };
        let Some(position) = chain.iter().position(|v| Arc::ptr_eq(v, version)) else {
            return;
        };
        if position == 0 && version.is_tombstone() {
            chains.remove(name);
            return;
        }
        chain.truncate(position + 1);
    }

    /// Removes an uncommitted version (rollback).
    pub(crate) fn undo(&self, name: impl AsRef<[u8]>, version: &Arc<Version>) {
        let name = name.as_ref();
        let mut chains = self.lock();
        let Some(chain) = chains.get_mut(name) else { return };
        chain.retain(|v| !Arc::ptr_eq(v, version));
        // A chain left with only its tombstone root never existed.
        if chain.iter().all(|v| v.entry.is_none() && v.timestamp() == 0) {
            chains.remove(name);
        }
    }
}

/// The version of a chain that `transaction` should use (DuckDB's
/// `GetEntryForTransaction`): the newest visible one, falling back to the chain's oldest
/// version, which is reported as not visible.
fn version_for<'a>(transaction: TransactionData, chain: &'a [Arc<Version>]) -> (&'a Version, bool) {
    let (root, newer) = chain
        .split_last()
        .unwrap_or_else(|| unreachable!("chains are never empty"));
    match newer
        .iter()
        .find(|version| visible(transaction, version.timestamp()))
    {
        Some(version) => (version, true),
        None => (root, false),
    }
}

fn display_name(version: &Version, fallback: &[u8]) -> ByteString {
    version
        .entry
        .as_ref()
        .map_or_else(|| ByteString::from(fallback), |entry| entry.name().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EntryKind, TransactionManager};

    fn entry(name: impl AsRef<[u8]>) -> CatalogEntry {
        let name = name.as_ref();

        CatalogEntry::new(name, EntryKind::Schema(crate::SchemaEntry::default()))
    }

    #[test]
    fn raw_names_survive_rename_rollback_and_ascii_case_lookup() {
        for byte in 0..=255 {
            let manager = TransactionManager::default();
            let set = Arc::new(CatalogSet::default());
            let name = ByteString::from(vec![b'N', byte, b'X']);
            let mut renamed = name.clone();
            renamed.push_bytes(b"_renamed");
            let writer = manager.begin();
            assert!(set.create(&writer, entry(&name)).unwrap());
            manager.commit(&writer).unwrap();
            let reader = manager.begin();
            let changer = manager.begin();
            assert!(
                set.rename(&changer, &name, entry(&renamed), StorageHook::None, None)
                    .unwrap()
            );
            assert_eq!(set.get(&reader, name.to_ascii_lowercase()).unwrap().name(), &name);
            assert!(set.get(&reader, &renamed).is_none());
            assert_eq!(set.get(&changer, &renamed).unwrap().name(), &renamed);
            manager.rollback(&changer);
            let fresh = manager.begin();
            assert_eq!(set.get(&fresh, &name).unwrap().name(), &name);
            assert!(set.get(&fresh, &renamed).is_none());
        }
    }

    #[test]
    fn unicode_names_are_distinct_without_unicode_case_folding() {
        let set = CatalogSet::default();
        set.create_committed(entry("Å")).unwrap();
        set.create_committed(entry("å")).unwrap();
        assert_eq!(set.get_committed("Å").unwrap().name(), "Å");
        assert_eq!(set.get_committed("å").unwrap().name(), "å");
        assert_eq!(set.scan(&Transaction::system()).len(), 2);
    }

    #[test]
    fn default_types_preserve_first_spelling_and_survive_rollback() {
        let manager = TransactionManager::default();
        let set = CatalogSet::with_default_types(&CatalogName::new("memory"), &SchemaKey::main());
        let transaction = manager.begin();
        let integer = set.get(&transaction, "INTEGER").unwrap();
        assert_eq!(integer.name(), "INTEGER");
        assert!(integer.internal && integer.temporary);
        assert!(matches!(&integer.kind, EntryKind::Type(ty)
            if ty.user_type == roastedduck_types::LogicalType::INTEGER));
        manager.rollback(&transaction);

        let transaction = manager.begin();
        assert!(Arc::ptr_eq(&integer, &set.get(&transaction, "integer").unwrap()));
        let entries = set.scan(&transaction);
        assert_eq!(entries.len(), roastedduck_types::builtin_type_names().count());
        assert_eq!(
            entries.iter().filter(|entry| entry.name() == "INTEGER").count(),
            1
        );
        assert!(!entries.iter().any(|entry| entry.name() == "integer"));
        assert_eq!(
            set.get(&transaction, "DECIMAL").unwrap().name(),
            "decimal",
            "the scan creates remaining defaults with lowercase names"
        );
        assert!(set.get(&transaction, "not_a_type").is_none());
        manager.rollback(&transaction);
    }

    #[test]
    fn default_types_are_created_once_under_concurrent_lookup() {
        let set = Arc::new(CatalogSet::with_default_types(
            &CatalogName::new("temp"),
            &SchemaKey::main(),
        ));
        let entries = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    let set = Arc::clone(&set);
                    scope.spawn(move || set.get(&Transaction::system(), "INTEGER").unwrap())
                })
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(entries.iter().all(|entry| Arc::ptr_eq(&entries[0], entry)));
        let other = CatalogSet::with_default_types(&CatalogName::new("memory"), &SchemaKey::new("other"));
        assert!(other.get(&Transaction::system(), "INTEGER").is_none());
        assert!(other.scan(&Transaction::system()).is_empty());
    }

    #[test]
    fn suggestions_use_map_key_spelling_including_invisible_entries() {
        let manager = TransactionManager::default();
        let set = Arc::new(CatalogSet::default());
        let writer = manager.begin();
        let reader = manager.begin();
        set.create(&writer, entry("MixedCase")).unwrap();
        assert!(set.scan(&reader).is_empty());
        assert_eq!(set.similar_entry("MixedCas").1, "MixedCase");
        manager.rollback(&writer);
        assert_eq!(set.similar_entry("MixedCas"), (0.0, ByteString::new()));

        set.create_committed(entry("MixedCase")).unwrap();
        set.replace_committed(entry("MIXEDCASE"));
        assert_eq!(set.get(&reader, "mixedcase").unwrap().name(), "MIXEDCASE");
        assert_eq!(
            set.similar_entry("MixedCas").1,
            "MixedCase",
            "replacement keeps the catalog map key's original spelling"
        );
        manager.rollback(&reader);
    }

    #[test]
    fn snapshot_isolation_for_creates_and_drops() {
        let manager = TransactionManager::default();
        let set = Arc::new(CatalogSet::default());
        let t1 = manager.begin();
        let t2 = manager.begin();
        assert!(set.create(&t1, entry("S")).unwrap());
        assert!(set.get(&t1, "s").is_some(), "names are case-insensitive");
        assert!(matches!(set.lookup(&t2, "s"), Lookup::Invisible));
        let conflict = set.create(&t2, entry("s")).unwrap_err();
        assert_eq!(
            conflict.to_string(),
            "TransactionContext Error: Catalog write-write conflict on create with \"S\""
        );
        manager.commit(&t1).unwrap();
        // t2 started before the commit and still cannot see it.
        assert!(set.get(&t2, "s").is_none());
        let t3 = manager.begin();
        assert!(set.get(&t3, "s").is_some());
        assert!(set.drop_entry(&t3, "S", false).unwrap());
        assert!(matches!(set.lookup(&t3, "s"), Lookup::Deleted));
        manager.rollback(&t3);
        let t4 = manager.begin();
        assert!(set.get(&t4, "s").is_some());
    }

    #[test]
    fn rollback_of_create_removes_the_chain() {
        let manager = TransactionManager::default();
        let set = Arc::new(CatalogSet::default());
        let t1 = manager.begin();
        set.create(&t1, entry("x")).unwrap();
        manager.rollback(&t1);
        let t2 = manager.begin();
        assert!(matches!(set.lookup(&t2, "x"), Lookup::NotPresent));
    }
}
