//! The links of DuckDB's dependency manager (`DependencyManager` with its `subjects` and
//! `dependents` catalog sets of `DependencyEntry`s).
//!
//! Which entries depend on which is kept on the entries themselves
//! ([`crate::CatalogEntry::dependencies`] and [`crate::CatalogEntry::owned_by`]); the
//! dependency manager's checks of a `DROP` read those. What DuckDB also has is a versioned
//! entry for every link, written by the transaction that creates, alters or drops either
//! side of it:
//!
//! - **When a link was created.** A `DROP` commits only if no other transaction committed a
//!   link to the dropped entry after the dropping transaction started
//!   (`DependencyManager::VerifyCommitDrop`). That is judged in the committed view, so
//!   another transaction's uncommitted change of the dependent can never hide the link.
//! - **Write-write conflicts.** Every `ALTER` writes the links of the altered entry again
//!   (`AlterObject`), and every `DROP` drops them (`CleanupDependencies`), before the entry
//!   itself. Two transactions touching the same link conflict on it, as in DuckDB
//!   (`Catalog write-write conflict on alter with "Table\0main\0t\0Index\0main\0idx"`).
//!
//! Both sets are kept as DuckDB keeps them: the `dependents` set keyed by the subject's
//! mangled name and then the dependent's, the `subjects` set the other way around, with the
//! case-insensitive, ordered keys of a `CatalogSet`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use roastedduck_ast::{CatalogEntryInfo, CatalogType as AstCatalogType, LogicalDependency};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_storage::CatalogUndo;

use crate::transaction::{DatabaseId, TRANSACTION_ID_START, Transaction, TransactionData};

/// One dependency (DuckDB's `DependencyInfo`, the content of both of its entries).
#[derive(Clone, Debug)]
pub(crate) struct Link {
    /// The entry depended on (`DependencySubject::entry`).
    pub subject: CatalogEntryInfo,
    /// The entry that depends on it (`DependencyDependent::entry`).
    pub dependent: CatalogEntryInfo,
    /// `DependencyDependentFlags`, as [`LogicalDependency::flags`].
    pub dependent_flags: u8,
    /// `DependencySubjectFlags::IsOwnership`: the subject is owned by the dependent.
    pub ownership: bool,
}

impl Link {
    /// A dependency of `dependent` on `subject` with `flags` (`CreateDependencies`).
    pub fn dependency(dependent: &CatalogEntryInfo, subject: CatalogEntryInfo, flags: u8) -> Self {
        Self {
            subject,
            dependent: dependent.clone(),
            dependent_flags: flags,
            ownership: false,
        }
    }

    /// `owner` owns `owned` (`AddOwnership`): the owner is the dependent, owned by
    /// nothing, and the owned entry the subject of an ownership.
    pub fn ownership(owner: &CatalogEntryInfo, owned: &CatalogEntryInfo) -> Self {
        Self {
            subject: owned.clone(),
            dependent: owner.clone(),
            dependent_flags: LogicalDependency::OWNED_BY,
            ownership: true,
        }
    }

    fn owned_by(&self) -> bool {
        self.dependent_flags & LogicalDependency::OWNED_BY != 0
    }
}

/// `CatalogTypeToString`.
fn type_name(ty: AstCatalogType) -> &'static str {
    match crate::CatalogType::from_ast(ty) {
        Some(ty) => ty.display_name(),
        None => match ty {
            AstCatalogType::PreparedStatement => "Prepared Statement",
            AstCatalogType::DatabaseEntry => "Database",
            AstCatalogType::TriggerEntry => "Trigger",
            AstCatalogType::DependencyEntry => "Dependency",
            _ => "INVALID",
        },
    }
}

/// `MangledEntryName`: `Type\0[Schema\0 for each containing schema]Name`.
pub(crate) fn mangle(info: &CatalogEntryInfo) -> ByteString {
    let mut mangled = ByteString::from(type_name(info.catalog_type));
    mangled.push(0);
    for schema in info.schema_path() {
        mangled.push_bytes(&schema);
        mangled.push(0);
    }
    mangled.push_bytes(&info.name);
    // `[\0Table]`: a trigger is only unique within its table.
    if !info.table.is_empty() {
        mangled.push(0);
        mangled.push_bytes(&info.table);
    }
    mangled
}

/// `CatalogEntryInfoToString` of `CreateDependency`'s missing-entry error.
pub(crate) fn describe(info: &CatalogEntryInfo) -> ByteString {
    let path: Vec<ByteString> = info
        .schema_path()
        .iter()
        .map(|schema| roastedduck_types::identifier::sql_identifier_bytes(schema))
        .collect();
    let mut text = ByteString::join(&path, ".");
    text.push(b'.');
    text.push_bytes(roastedduck_types::identifier::sql_identifier_bytes(&info.name));
    let _ = roastedduck_common::byte_write!(text, "({})", type_name(info.catalog_type));
    text
}

/// `MangledDependencyName`: the two mangled names joined by a null byte.
fn key(from: &[u8], to: &[u8]) -> ByteString {
    let mut key = ByteString::from(from);
    key.push(0);
    key.push_bytes(to);
    key
}

/// One version of a link entry.
#[derive(Debug)]
pub(crate) struct LinkVersion {
    /// The writing transaction's id while uncommitted, then its commit timestamp.
    timestamp: AtomicU64,
    /// The key as written, which conflicts report.
    name: ByteString,
    /// `None` is a tombstone (a dropped link, or the root of a chain a transaction began).
    link: Option<Link>,
}

impl LinkVersion {
    fn new(timestamp: u64, name: ByteString, link: Option<Link>) -> Arc<Self> {
        Arc::new(Self {
            timestamp: AtomicU64::new(timestamp),
            name,
            link,
        })
    }

    fn timestamp(&self) -> u64 {
        self.timestamp.load(Ordering::Acquire)
    }
}

/// Which side of its links a set is keyed by.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Side {
    /// Keyed by the dependent: the entries it depends on (`subjects`).
    #[default]
    Dependent,
    /// Keyed by the subject: the entries depending on it (`dependents`).
    Subject,
}

/// One of the dependency manager's two catalog sets of link entries.
#[derive(Debug)]
struct LinkSet {
    side: Side,
    /// Whether the links are between the temporary objects of a connection.
    temporary: bool,
    database: DatabaseId,
    /// Chains of versions by lower-cased key, newest first.
    chains: Mutex<BTreeMap<ByteString, Vec<Arc<LinkVersion>>>>,
}

/// We wrote this version, or it was committed before we started.
fn visible(transaction: TransactionData, timestamp: u64) -> bool {
    timestamp == transaction.transaction_id || timestamp < transaction.start_time
}

/// Another transaction wrote this version and it is not part of our snapshot
/// (`CatalogSet::HasConflict`).
fn conflicts(transaction: TransactionData, timestamp: u64) -> bool {
    let other_active = timestamp >= TRANSACTION_ID_START && timestamp != transaction.transaction_id;
    let committed_after_start = timestamp < TRANSACTION_ID_START && timestamp > transaction.start_time;
    other_active || committed_after_start
}

/// The version `transaction` uses (`GetEntryForTransaction`): the newest it sees, else the
/// chain's oldest, which is the tombstone a transaction started it with, or the committed
/// link once older versions were cleaned up.
fn version_for<'a>(
    transaction: TransactionData,
    chain: &'a [Arc<LinkVersion>],
) -> Option<&'a Arc<LinkVersion>> {
    let (root, newer) = chain.split_last()?;
    Some(
        newer
            .iter()
            .find(|version| visible(transaction, version.timestamp()))
            .unwrap_or(root),
    )
}

fn conflict_error(action: &str, version: &LinkVersion) -> Error {
    Error::new_bytes(
        ErrorKind::Transaction,
        roastedduck_common::byte_format!(
            "Catalog write-write conflict on {action} with \"{}\"",
            version.name
        ),
    )
}

impl LinkSet {
    fn new(side: Side, temporary: bool, database: DatabaseId) -> Self {
        Self {
            side,
            temporary,
            database,
            chains: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, BTreeMap<ByteString, Vec<Arc<LinkVersion>>>> {
        self.chains.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The mangled name of the entry a link is filed under in this set.
    fn owner_of(&self, link: &Link) -> ByteString {
        match self.side {
            Side::Dependent => mangle(&link.dependent),
            Side::Subject => mangle(&link.subject),
        }
    }

    /// The mangled name of the other entry of a link.
    fn other_of(&self, link: &Link) -> ByteString {
        match self.side {
            Side::Dependent => mangle(&link.subject),
            Side::Subject => mangle(&link.dependent),
        }
    }

    /// The link filed under `owner` to `other` that `transaction` sees (`GetEntry`).
    fn get(&self, transaction: &Transaction, owner: &[u8], other: &[u8]) -> Option<Link> {
        let snapshot = transaction.snapshot(self.database);
        let chains = self.lock();
        let chain = chains.get(&key(owner, other).to_ascii_lowercase())?;
        version_for(snapshot, chain)?.link.clone()
    }

    /// Adds `link` in `transaction` (`CreateEntry`). A chain another transaction wrote to
    /// conflicts; a link that exists already is left alone.
    fn create(self: &Arc<Self>, transaction: &Transaction, link: Link) -> Result<()> {
        let name = key(&self.owner_of(&link), &self.other_of(&link));
        let lower = name.to_ascii_lowercase();
        let version = LinkVersion::new(transaction.transaction_id, name.clone(), Some(link));
        {
            let snapshot = transaction.snapshot(self.database);
            let mut chains = self.lock();
            match chains.get_mut(&lower) {
                None => {
                    let root = LinkVersion::new(0, name, None);
                    chains.insert(lower.clone(), vec![Arc::clone(&version), root]);
                }
                Some(chain) => {
                    let head = &chain[0];
                    if conflicts(snapshot, head.timestamp()) {
                        return Err(conflict_error("create", head));
                    }
                    if head.link.is_some() {
                        return Ok(());
                    }
                    chain.insert(0, Arc::clone(&version));
                }
            }
        }
        transaction.push_catalog_undo(Box::new(LinkChange {
            set: Arc::clone(self),
            key: lower,
            version,
        }));
        Ok(())
    }

    /// Adds `link`, visible to every transaction (links of a loaded checkpoint).
    fn create_committed(&self, link: Link) {
        let name = key(&self.owner_of(&link), &self.other_of(&link));
        let lower = name.to_ascii_lowercase();
        self.lock()
            .insert(lower, vec![LinkVersion::new(0, name, Some(link))]);
    }

    /// Drops the link filed under `owner` to `other` in `transaction` (`DropEntry`):
    /// another transaction's newer version conflicts.
    fn drop_link(self: &Arc<Self>, transaction: &Transaction, owner: &[u8], other: &[u8]) -> Result<()> {
        let lower = key(owner, other).to_ascii_lowercase();
        let version;
        {
            let snapshot = transaction.snapshot(self.database);
            let mut chains = self.lock();
            let Some(chain) = chains.get_mut(&lower) else {
                return Ok(());
            };
            let head = &chain[0];
            if conflicts(snapshot, head.timestamp()) {
                return Err(conflict_error("alter", head));
            }
            if head.link.is_none() {
                return Ok(());
            }
            version = LinkVersion::new(transaction.transaction_id, head.name.clone(), None);
            chain.insert(0, Arc::clone(&version));
        }
        transaction.push_catalog_undo(Box::new(LinkChange {
            set: Arc::clone(self),
            key: lower,
            version,
        }));
        Ok(())
    }

    /// The links filed under `owner` that `transaction` sees, in key order
    /// (`DependencyCatalogSet::Scan`).
    fn scan(&self, transaction: &Transaction, owner: &[u8]) -> Vec<Link> {
        let snapshot = transaction.snapshot(self.database);
        self.scan_versions(owner, |chain| version_for(snapshot, chain))
            .into_iter()
            .filter_map(|version| version.link.clone())
            .collect()
    }

    /// The links filed under `owner` as the catalog holds them without what running
    /// transactions changed: the newest committed version of each
    /// (`CatalogTransaction(MAX_TRANSACTION_ID, VisibilityBound::Before(commit_id))`;
    /// commits run one at a time, and the committing transaction's own versions are not
    /// stamped yet).
    fn scan_committed(&self, owner: &[u8]) -> Vec<Arc<LinkVersion>> {
        self.scan_versions(owner, |chain| {
            chain
                .iter()
                .find(|version| version.timestamp() < TRANSACTION_ID_START)
        })
        .into_iter()
        .filter(|version| version.link.is_some())
        .collect()
    }

    fn scan_versions(
        &self,
        owner: &[u8],
        pick: impl Fn(&[Arc<LinkVersion>]) -> Option<&Arc<LinkVersion>>,
    ) -> Vec<Arc<LinkVersion>> {
        let mut prefix = ByteString::from(owner).to_ascii_lowercase();
        prefix.push(0);
        let chains = self.lock();
        chains
            .range::<[u8], _>((
                std::ops::Bound::Included(prefix.as_bytes()),
                std::ops::Bound::Unbounded,
            ))
            .take_while(|(key, _)| key.starts_with(prefix.as_bytes()))
            .filter_map(|(_, chain)| pick(chain))
            .filter(|version| {
                version
                    .link
                    .as_ref()
                    .is_some_and(|link| self.owner_of(link).eq_ignore_ascii_case(owner))
            })
            .map(Arc::clone)
            .collect()
    }

    /// Removes an uncommitted version (rollback).
    fn undo(&self, key: &[u8], version: &Arc<LinkVersion>) {
        let mut chains = self.lock();
        let Some(chain) = chains.get_mut(key) else { return };
        chain.retain(|other| !Arc::ptr_eq(other, version));
        if chain
            .iter()
            .all(|other| other.link.is_none() && other.timestamp() == 0)
        {
            chains.remove(key);
        }
    }

    /// Drops the versions older than the committed `version`; a drop that is the newest
    /// version removes the chain (`CatalogSet::CleanupEntry`).
    fn cleanup(&self, key: &[u8], version: &Arc<LinkVersion>) {
        let mut chains = self.lock();
        let Some(chain) = chains.get_mut(key) else { return };
        let Some(position) = chain.iter().position(|other| Arc::ptr_eq(other, version)) else {
            return;
        };
        if position == 0 && version.link.is_none() {
            chains.remove(key);
            return;
        }
        chain.truncate(position + 1);
    }
}

/// A written link version, as an undo-log entry (a `CATALOG_ENTRY` of a dependency entry).
#[derive(Debug)]
struct LinkChange {
    set: Arc<LinkSet>,
    key: ByteString,
    version: Arc<LinkVersion>,
}

impl CatalogUndo for LinkChange {
    fn is_temporary(&self) -> bool {
        self.set.temporary
    }

    fn database(&self) -> Option<DatabaseId> {
        Some(self.set.database)
    }

    fn commit(&self, commit_id: u64) {
        self.version.timestamp.store(commit_id, Ordering::Release);
    }

    fn revert_commit(&self, transaction_id: u64) {
        self.version.timestamp.store(transaction_id, Ordering::Release);
    }

    fn rollback(&self) {
        self.set.undo(&self.key, &self.version);
    }

    fn cleanup(&self) {
        self.set.cleanup(&self.key, &self.version);
    }

    /// A dropped link is a `DELETED_ENTRY` (`UndoBuffer::GetProperties`).
    fn is_drop(&self) -> bool {
        self.version.link.is_none()
    }
}

/// The dependency manager of a catalog: its two sets of link entries.
#[derive(Debug)]
pub struct DependencyManager {
    subjects: Arc<LinkSet>,
    dependents: Arc<LinkSet>,
}

impl Default for DependencyManager {
    fn default() -> Self {
        Self::new(false, DatabaseId::unique())
    }
}

impl DependencyManager {
    /// The dependency manager of the catalog of `database`, which may be that of a
    /// connection's `temporary` objects.
    pub(crate) fn new(temporary: bool, database: DatabaseId) -> Self {
        Self {
            subjects: Arc::new(LinkSet::new(Side::Dependent, temporary, database)),
            dependents: Arc::new(LinkSet::new(Side::Subject, temporary, database)),
        }
    }

    /// `CreateDependency`: replaces the link between the two entries `transaction` sees,
    /// keeping its flags, by `link`. Without a transaction the link is committed (a loaded
    /// checkpoint).
    pub(crate) fn create_dependency(&self, transaction: Option<&Transaction>, mut link: Link) -> Result<()> {
        let Some(transaction) = transaction else {
            self.dependents.create_committed(link.clone());
            self.subjects.create_committed(link);
            return Ok(());
        };
        let subject = mangle(&link.subject);
        let dependent = mangle(&link.dependent);
        if let Some(existing) = self.subjects.get(transaction, &dependent, &subject) {
            link.ownership |= existing.ownership;
            self.subjects.drop_link(transaction, &dependent, &subject)?;
        }
        if let Some(existing) = self.dependents.get(transaction, &subject, &dependent) {
            link.dependent_flags |= existing.dependent_flags;
            self.dependents.drop_link(transaction, &subject, &dependent)?;
        }
        self.dependents.create(transaction, link.clone())?;
        self.subjects.create(transaction, link)
    }

    /// `RemoveDependency`.
    fn remove_dependency(&self, transaction: &Transaction, link: &Link) -> Result<()> {
        let subject = mangle(&link.subject);
        let dependent = mangle(&link.dependent);
        if self.dependents.get(transaction, &subject, &dependent).is_some() {
            self.dependents.drop_link(transaction, &subject, &dependent)?;
        }
        if self.subjects.get(transaction, &dependent, &subject).is_some() {
            self.subjects.drop_link(transaction, &dependent, &subject)?;
        }
        Ok(())
    }

    /// `CleanupDependencies`: drops every link of `object`, the entries it depends on
    /// first.
    pub(crate) fn cleanup(&self, transaction: &Transaction, object: &CatalogEntryInfo) -> Result<()> {
        let mangled = mangle(object);
        let mut links = self.subjects.scan(transaction, &mangled);
        links.extend(self.dependents.scan(transaction, &mangled));
        for link in &links {
            self.remove_dependency(transaction, link)?;
        }
        Ok(())
    }

    /// `AlterObject`: `old` became `new`. The links of the entries depending on it and of
    /// the entries it depends on are written again under the new name; with
    /// `new_dependencies` (an ALTER that bound the entry again) those replace what it
    /// depended on, ownership aside.
    pub(crate) fn alter_object(
        &self,
        transaction: &Transaction,
        old: &CatalogEntryInfo,
        new: &CatalogEntryInfo,
        new_dependencies: Option<Vec<Link>>,
    ) -> Result<()> {
        let mangled = mangle(old);
        let mut links: Vec<Link> = self
            .dependents
            .scan(transaction, &mangled)
            .into_iter()
            .map(|mut link| {
                link.subject = new.clone();
                link
            })
            .collect();
        let has_new = new_dependencies.is_some();
        links.extend(
            self.subjects
                .scan(transaction, &mangled)
                .into_iter()
                .filter(|link| !has_new || link.ownership)
                .map(|mut link| {
                    link.dependent = new.clone();
                    link
                }),
        );
        if has_new || old.name != new.name {
            self.cleanup(transaction, old)?;
        }
        for link in new_dependencies.into_iter().flatten() {
            self.create_dependency(Some(transaction), link)?;
        }
        for link in links {
            self.create_dependency(Some(transaction), link)?;
        }
        Ok(())
    }

    /// `VerifyCommitDrop` of `transaction`, which drops `object` (named `name` in the
    /// error): no link to it may have been committed since the transaction started (CASCADE drops the links it knew of in the same transaction, so they are not in the
    /// committed view yet), nor may it have come to own another entry since.
    pub(crate) fn verify_commit_drop(
        &self,
        transaction: &Transaction,
        object: &CatalogEntryInfo,
        name: &[u8],
    ) -> Result<()> {
        let mangled = mangle(object);
        let start_time = transaction.snapshot(self.subjects.database).start_time;
        let created_since = |version: &Arc<LinkVersion>| version.timestamp() >= start_time;
        let dependent_since = self.dependents.scan_committed(&mangled).iter().any(created_since);
        let owned_since = self
            .subjects
            .scan_committed(&mangled)
            .iter()
            .filter(|version| version.link.as_ref().is_some_and(Link::owned_by))
            .any(created_since);
        if dependent_since || owned_since {
            return Err(Error::new_bytes(
                ErrorKind::Dependency,
                roastedduck_common::byte_format!(
                    "Could not commit DROP of \"{}\" because a dependency was created after the transaction started",
                    ByteString::from(name)
                ),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TransactionManager;

    fn info(ty: AstCatalogType, schema: &str, name: &str) -> CatalogEntryInfo {
        CatalogEntryInfo {
            catalog_type: ty,
            schema: roastedduck_ast::SchemaKey::new(schema),
            name: name.into(),
            table: ByteString::new(),
        }
    }

    #[test]
    fn mangled_names_follow_duckdb() {
        let table = info(AstCatalogType::TableEntry, "main", "t");
        let schema = info(AstCatalogType::SchemaEntry, "", "main");
        assert_eq!(mangle(&table), "Table\0main\0t");
        assert_eq!(mangle(&schema), "Schema\0main");
        assert_eq!(
            key(&mangle(&schema), &mangle(&table)),
            "Schema\0main\0Table\0main\0t"
        );
        assert_eq!(
            describe(&info(AstCatalogType::TypeEntry, "main", "mood")),
            "main.mood(Type)"
        );
        assert_eq!(describe(&schema), ".main(Schema)");
    }

    /// The re-review's R1: T2 drops X, T1 commits D depending on X, T3 changes D without
    /// committing. The link T1 committed is what T2's commit is judged by, whatever T3
    /// does to it.
    #[test]
    fn a_drop_sees_committed_links_through_uncommitted_changes() {
        let manager = TransactionManager::default();
        let links = DependencyManager::default();
        let x = info(AstCatalogType::TypeEntry, "main", "mood");
        let d = info(AstCatalogType::TableEntry, "main", "t2");
        let t2 = manager.begin();
        t2.snapshot(links.subjects.database);
        let t1 = manager.begin();
        links
            .create_dependency(
                Some(&t1),
                Link::dependency(&d, x.clone(), LogicalDependency::BLOCKING),
            )
            .unwrap();
        manager.commit(&t1).unwrap();
        let t3 = manager.begin();
        links.cleanup(&t3, &d).unwrap();
        let error = links.verify_commit_drop(&t2, &x, b"mood").unwrap_err();
        assert!(
            error.to_string().contains("Could not commit DROP of \"mood\""),
            "{error}"
        );
        manager.rollback(&t3);
        assert!(links.verify_commit_drop(&t2, &x, b"mood").is_err());
        manager.rollback(&t2);
        // A transaction that started after the link sees it, and may drop X with it.
        let t4 = manager.begin();
        assert!(links.verify_commit_drop(&t4, &x, b"mood").is_ok());
        manager.rollback(&t4);
    }

    /// Re-creating the links of an altered entry conflicts with a concurrent drop of a
    /// dependent, on the link's key (the re-review's permissive `DROP INDEX`).
    #[test]
    fn altering_an_entry_rewrites_its_links() {
        let manager = TransactionManager::default();
        let links = DependencyManager::default();
        let table = info(AstCatalogType::TableEntry, "main", "t");
        let index = info(AstCatalogType::IndexEntry, "main", "idx");
        let setup = manager.begin();
        links
            .create_dependency(Some(&setup), Link::dependency(&index, table.clone(), 0))
            .unwrap();
        manager.commit(&setup).unwrap();
        let alter = manager.begin();
        let drop = manager.begin();
        links.alter_object(&alter, &table, &table, None).unwrap();
        let error = links.cleanup(&drop, &index).unwrap_err();
        // DuckDB prints the null bytes of the key as `\0`.
        assert_eq!(
            error.raw_message(),
            r#"Catalog write-write conflict on alter with "Table\0main\0t\0Index\0main\0idx""#
        );
        manager.rollback(&drop);
        manager.commit(&alter).unwrap();
        let reader = manager.begin();
        assert_eq!(links.dependents.scan(&reader, &mangle(&table)).len(), 1);
        manager.rollback(&reader);
    }
}
