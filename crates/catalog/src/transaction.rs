//! Transactions are owned by the storage layer (`DuckTransaction`); the catalog records
//! its version changes in the transaction's undo log so that they commit, roll back and
//! are logged in order with the data changes.

use std::sync::Arc;

use roastedduck_common::Result;
use roastedduck_storage::CatalogUndo;
pub use roastedduck_storage::transaction::{
    DatabaseId, MAX_TRANSACTION_ID, TRANSACTION_ID_START, Transaction, TransactionData, TransactionManager,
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
        roastedduck_storage::index::IndexId,
    ),
    /// The previous storage of a table given a unique constraint and the key's index: the
    /// storage is made the main table again and the index removed on rollback.
    AddedUniqueConstraint(
        Arc<roastedduck_storage::DataTable>,
        roastedduck_storage::index::IndexId,
    ),
    /// A dropped index, removed from its table on commit (`DuckIndexEntry::CommitDrop`).
    DroppedIndex(
        Arc<roastedduck_storage::DataTableInfo>,
        roastedduck_storage::index::IndexId,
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
    previous: Option<(Arc<roastedduck_storage::DataTableInfo>, u64)>,
}

impl CatalogUndo for CatalogChange {
    fn is_temporary(&self) -> bool {
        self.set
            .catalog_name()
            .eq_ignore_ascii_case(crate::TEMP_CATALOG.as_bytes())
    }

    fn database(&self) -> Option<DatabaseId> {
        Some(self.set.database())
    }

    /// `CommitState::CommitEntry`: an insert into the table that failed to commit made the
    /// previous storage the main table again, and cut the columns it shares with the new one.
    fn verify_commit(&self, _: &Transaction) -> Result<()> {
        match &self.hook {
            StorageHook::AlteredTable(previous) | StorageHook::AddedUniqueConstraint(previous, _)
                if previous.is_main_table() =>
            {
                Err(roastedduck_common::Error::new_bytes(
                    roastedduck_common::ErrorKind::Transaction,
                    roastedduck_common::byte_format!(
                        "Failed to alter table {} because the underlying table state was reverted by a \
                         concurrent transaction",
                        self.name
                    ),
                ))
            }
            _ => Ok(()),
        }
    }

    fn commit(&self, commit_id: u64) {
        self.version.commit(commit_id);
        if let StorageHook::DroppedTable(table) = &self.hook {
            table.set_as_dropped();
        }
    }

    fn finalize_commit(&self, commit_id: u64) {
        if let Some((table, _)) = &self.previous {
            table.replace_catalog_version(commit_id);
        }
        if let StorageHook::DroppedIndex(info, id) = &self.hook {
            info.indexes().remove_id(*id);
        }
    }

    fn revert_commit(&self, transaction_id: u64) {
        self.version.commit(transaction_id);
        if let StorageHook::DroppedTable(table) = &self.hook {
            table.set_as_main_table();
        }
    }

    fn rollback(&self) {
        if let Some((table, previous)) = &self.previous {
            table.replace_catalog_version(*previous);
        }
        self.set.undo(&self.name, &self.version);
        match &self.hook {
            StorageHook::DroppedTable(table) | StorageHook::AlteredTable(table) => table.set_as_main_table(),
            StorageHook::RenamedTable(info, name) => info.set_table_name(name.clone()),
            StorageHook::CreatedIndex(info, id) => {
                info.indexes().remove_id(*id);
            }
            StorageHook::AddedUniqueConstraint(table, id) => {
                table.set_as_main_table();
                table.info().indexes().remove_id(*id);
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
            StorageHook::CreatedIndex(info, id) => info
                .indexes()
                .find_id(*id)
                .map_or(0, |entry| entry.lock().index.in_memory_size() as u64),
            _ => 0,
        }
    }

    /// Builds the entry's `CreateInfo` (a copy of its trees), serializes it and drops it, on
    /// the stack that takes ([`crate::CatalogEntry::stack_size`]).
    fn write_to_wal(&self, batch: &mut WalBatch) -> Result<()> {
        let stack = match &self.wal {
            WalRecord::Drop(entry) => entry.stack_size(),
            _ => self.version.entry().map_or(0, |entry| entry.stack_size()),
        };
        roastedduck_common::stack::grow_to(stack, || self.write_here(batch))
    }
}

impl CatalogChange {
    fn write_here(&self, batch: &mut WalBatch) -> Result<()> {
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
                let added = match &self.hook {
                    StorageHook::AddedUniqueConstraint(table, id) => Some((table.info(), *id)),
                    _ => None,
                };
                crate::wal::write_alter(batch, info, added)
            }
            WalRecord::None => Ok(()),
        }
    }
}

/// A check made when a transaction commits, without changes of its own.
#[derive(Debug)]
pub(crate) enum CommitCheck {
    /// A dropped entry, `name` of `object` (`CatalogSet::CommitDrop`): no other transaction
    /// may have committed an entry depending on it or owned by it since this one started.
    /// That is judged by the dependency manager's links in the committed view
    /// (`DependencyManager::VerifyCommitDrop`), so another transaction's uncommitted change
    /// of the dependent never hides it. Every entry depends on its schema, so this covers a
    /// dropped schema too.
    Dropped {
        manager: Arc<crate::dependency_manager::DependencyManager>,
        object: roastedduck_ast::CatalogEntryInfo,
        name: roastedduck_common::ByteString,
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
    /// A created `UPDATE OF` trigger (2.0.1's check in `CommitState::CommitEntry`): the
    /// table it was bound against must still be current. A column check would not do: a
    /// concurrent transaction can rename the column and add another of the same name.
    /// `table` of `tables` (its schema's table set) fails the check when another
    /// transaction committed a version of it after this one started, or is changing it.
    TriggerTable {
        trigger: roastedduck_common::ByteString,
        table: roastedduck_common::ByteString,
        tables: Arc<CatalogSet>,
    },
}

impl CatalogUndo for CommitCheck {
    fn changes_database(&self) -> bool {
        false
    }

    fn database(&self) -> Option<DatabaseId> {
        None
    }

    fn commit(&self, _: u64) {}

    fn rollback(&self) {}

    fn verify_commit(&self, transaction: &Transaction) -> Result<()> {
        match self {
            Self::Dropped {
                manager,
                object,
                name,
            } => {
                manager.verify_commit_drop(transaction, object, name)?;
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
            Self::TriggerTable {
                trigger,
                table,
                tables,
            } => {
                let snapshot = transaction.snapshot(tables.database());
                let Some(timestamp) = tables.head_timestamp(table) else {
                    return Ok(());
                };
                let reason = if timestamp >= TRANSACTION_ID_START && timestamp != snapshot.transaction_id {
                    // An uncommitted alter is in flight: this trigger would commit first and
                    // be stale once it does.
                    "is being altered by a concurrent transaction"
                } else if timestamp < TRANSACTION_ID_START && timestamp > snapshot.start_time {
                    // A concurrent alter committed while this trigger was bound.
                    "was altered by a concurrent transaction"
                } else {
                    return Ok(());
                };
                return Err(roastedduck_common::Error::new_bytes(
                    roastedduck_common::ErrorKind::Transaction,
                    roastedduck_common::byte_format!(
                        "Catalog write-write conflict on create with {}: table {} {}",
                        trigger,
                        table,
                        reason
                    ),
                ));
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
        let previous = if matches!(wal, WalRecord::Alter(_))
            && let Some(entry) = version.entry()
            && let crate::EntryKind::Table(table) = &entry.kind
            && let Some(storage) = &table.storage
        {
            let info = storage.info();
            Some((
                Arc::clone(info),
                info.replace_catalog_version(self.transaction_id),
            ))
        } else {
            None
        };
        self.push_catalog_undo(Box::new(CatalogChange {
            set,
            name,
            version,
            hook,
            wal,
            previous,
        }));
    }
}
