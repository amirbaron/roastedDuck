//! Transactions are owned by the storage layer (`DuckTransaction`); the catalog records
//! its version changes in the transaction's undo log so that they commit, roll back and
//! are logged in order with the data changes.

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_storage::CatalogUndo;
pub use roastedduck_storage::transaction::{
    MAX_TRANSACTION_ID, TRANSACTION_ID_START, Transaction, TransactionManager,
};
use roastedduck_storage::wal::WalBatch;

use crate::WalRecord;
use crate::catalog_set::{CatalogSet, Lookup, Version};

/// What a catalog change does to storage when it commits or rolls back.
#[derive(Debug)]
pub enum StorageHook {
    None,
    /// The previous storage of an altered table, made the main table again on rollback
    /// (`DuckTableEntry::SetAsRoot`).
    AlteredTable(Arc<roastedduck_storage::DataTable>),
    /// A renamed table's storage and its old name, restored on rollback
    /// (`DuckTableEntry::UndoAlter`).
    RenamedTable(
        Arc<roastedduck_storage::DataTableInfo>,
        roastedduck_common::ByteString,
    ),
    /// The storage of a dropped table, restored as the main table on rollback
    /// (`DuckTableEntry::OnDrop` / `SetAsRoot`).
    DroppedTable(Arc<roastedduck_storage::DataTable>),
    /// A created index, removed from its table on rollback (`DuckIndexEntry::Rollback`).
    CreatedIndex(
        Arc<roastedduck_storage::DataTableInfo>,
        roastedduck_common::ByteString,
    ),
    /// The previous storage of a table given a primary key and the key's index: the
    /// storage is made the main table again and the index removed on rollback.
    AddedPrimaryKey(
        Arc<roastedduck_storage::DataTable>,
        roastedduck_common::ByteString,
    ),
    /// A dropped index, removed from its table on commit (`DuckIndexEntry::CommitDrop`).
    DroppedIndex(
        Arc<roastedduck_storage::DataTableInfo>,
        roastedduck_common::ByteString,
    ),
}

/// A created or dropped catalog entry version, as an undo-log entry.
#[derive(Debug)]
struct CatalogChange {
    set: Arc<CatalogSet>,
    name: roastedduck_common::ByteString,
    version: Arc<Version>,
    hook: StorageHook,
    wal: WalRecord,
}

impl CatalogUndo for CatalogChange {
    fn commit(&self, commit_id: u64) {
        self.version.commit(commit_id);
        match &self.hook {
            StorageHook::DroppedIndex(info, name) => {
                info.indexes().remove(name);
            }
            // `CatalogSet::CommitDrop` (`DuckTableEntry::OnDrop`): writes of other
            // transactions to the table now fail to commit.
            StorageHook::DroppedTable(table) => table.set_as_dropped(),
            _ => {}
        }
    }

    fn revert_commit(&self, transaction_id: u64) {
        self.version.commit(transaction_id);
        if let StorageHook::DroppedTable(table) = &self.hook {
            table.set_as_main_table();
        }
    }

    fn rollback(&self) {
        self.set.undo(&self.name, &self.version);
        match &self.hook {
            StorageHook::DroppedTable(table) | StorageHook::AlteredTable(table) => table.set_as_main_table(),
            StorageHook::RenamedTable(info, name) => info.set_table_name(name.clone()),
            StorageHook::CreatedIndex(info, name) => {
                info.indexes().remove(name);
            }
            StorageHook::AddedPrimaryKey(table, name) => {
                table.set_as_main_table();
                table.info().indexes().remove(name);
            }
            StorageHook::None | StorageHook::DroppedIndex(..) => {}
        }
    }

    fn cleanup(&self) {
        self.set.cleanup(&self.name, &self.version);
    }

    fn is_drop(&self) -> bool {
        self.version.is_tombstone()
    }

    fn estimated_size(&self) -> u64 {
        match &self.hook {
            StorageHook::CreatedIndex(info, name) => info
                .indexes()
                .find(name)
                .map_or(0, |entry| entry.lock().index.in_memory_size() as u64),
            _ => 0,
        }
    }

    fn write_to_wal(&self, batch: &mut WalBatch) -> Result<()> {
        let catalog = self.set.catalog_name();
        let schema = self.set.schema_name();
        match &self.wal {
            WalRecord::Create => match self.version.entry() {
                Some(entry) => crate::wal::write_create(batch, &catalog, schema, entry),
                None => Ok(()),
            },
            WalRecord::Drop(entry) => crate::wal::write_drop(batch, schema, entry),
            WalRecord::Alter(info) => {
                let temporary = self.version.entry().is_some_and(|entry| entry.temporary);
                if temporary {
                    return Ok(());
                }
                crate::wal::write_alter(batch, info, self.version.entry().map(AsRef::as_ref))
            }
            WalRecord::None => Ok(()),
        }
    }
}

/// A check made when a transaction commits, without changes of its own.
#[derive(Debug)]
pub(crate) enum CommitCheck {
    /// A dropped schema: no other transaction may have created entries in it since this
    /// one started (`VerifyCommitDrop`; DuckDB's entries depend on their schema).
    SchemaDropped {
        name: roastedduck_common::ByteString,
        sets: Vec<Arc<CatalogSet>>,
    },
    /// A dropped entry: no other transaction may have committed an entry depending on
    /// it or owned by it since this one started (`VerifyCommitDrop`).
    EntryDropped {
        entry: roastedduck_ast::CatalogEntryInfo,
        sets: Vec<Arc<CatalogSet>>,
    },
    /// A dependency the transaction recorded (`DependencyManager::VerifyExistence`, run
    /// for each subject entry of the dependency manager the transaction created): the
    /// entry `subject` of `set` must not have been dropped by a transaction that committed
    /// since, nor dropped and created again (`oid`, the object id the transaction saw;
    /// `None` for an ownership, which DuckDB does not compare). `dependent` is the name
    /// the error reports (`DependencyEntry::SourceInfo`): the entry that depends on
    /// `subject`, or the owner of an owned entry.
    DependencyExists {
        dependent: roastedduck_common::ByteString,
        subject: roastedduck_common::ByteString,
        set: Arc<CatalogSet>,
        oid: Option<u64>,
    },
}

impl CatalogUndo for CommitCheck {
    fn commit(&self, _: u64) {}

    fn rollback(&self) {}

    fn verify_commit(&self, start_time: u64) -> Result<()> {
        match self {
            Self::SchemaDropped { name, sets } => {
                if sets
                    .iter()
                    .any(|set| set.created_since(start_time, |_| true).is_some())
                {
                    return Err(roastedduck_common::Error::new_bytes(
                        roastedduck_common::ErrorKind::Dependency,
                        roastedduck_common::byte_format!(
                            "Could not commit DROP of \"{name}\" because a dependency was created after the transaction started"
                        ),
                    ));
                }
            }
            Self::EntryDropped { entry, sets } => {
                let refers = |candidate: &crate::CatalogEntry| {
                    candidate
                        .dependencies
                        .iter()
                        .any(|dependency| crate::entry::same_entry(&dependency.entry, entry))
                        || candidate
                            .owned_by
                            .as_ref()
                            .is_some_and(|owner| crate::entry::same_entry(owner, entry))
                };
                if sets
                    .iter()
                    .any(|set| set.created_since(start_time, refers).is_some())
                {
                    return Err(roastedduck_common::Error::new_bytes(
                        roastedduck_common::ErrorKind::Dependency,
                        roastedduck_common::byte_format!(
                            "Could not commit DROP of \"{}\" because a dependency was created after the transaction started",
                            entry.name
                        ),
                    ));
                }
            }
            Self::DependencyExists {
                dependent,
                subject,
                set,
                oid,
            } => {
                let quoted = |name: &[u8]| roastedduck_types::identifier::write_quoted_bytes(name, b'"');
                match set.lookup_committed(subject) {
                    Lookup::Deleted => {
                        return Err(roastedduck_common::Error::new_bytes(
                            roastedduck_common::ErrorKind::Dependency,
                            roastedduck_common::byte_format!(
                                "Could not commit creation of dependency, subject {} has been deleted",
                                quoted(dependent)
                            ),
                        ));
                    }
                    Lookup::Found(entry) if oid.is_some_and(|oid| oid != entry.oid) => {
                        return Err(roastedduck_common::Error::new_bytes(
                            roastedduck_common::ErrorKind::Dependency,
                            roastedduck_common::byte_format!(
                                "Could not commit creation of dependency, subject {} was dropped and re-created by another transaction",
                                quoted(subject)
                            ),
                        ));
                    }
                    Lookup::Found(_) | Lookup::NotPresent | Lookup::Invisible => {}
                }
            }
        }
        Ok(())
    }
}

/// Registers catalog changes in a transaction's undo log.
pub(crate) trait TransactionExt {
    fn push_catalog_change(
        &self,
        set: Arc<CatalogSet>,
        name: roastedduck_common::ByteString,
        version: Arc<Version>,
        hook: StorageHook,
        wal: WalRecord,
    );
}

impl TransactionExt for Transaction {
    fn push_catalog_change(
        &self,
        set: Arc<CatalogSet>,
        name: roastedduck_common::ByteString,
        version: Arc<Version>,
        hook: StorageHook,
        wal: WalRecord,
    ) {
        self.push_catalog_undo(Box::new(CatalogChange {
            set,
            name,
            version,
            hook,
            wal,
        }));
    }
}
