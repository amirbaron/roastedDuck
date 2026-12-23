//! Triggers (DuckDB 2.0.1's `TriggerCatalogEntry`): each table keeps its triggers in a
//! catalog set of its own (`DuckTableEntry::triggers`), so a trigger is only unique within
//! its table, and lives in its table's catalog and schema
//! (`DuckTableEntry::CreateTrigger`, `ScanTriggers`, `GetTrigger`, `DropTrigger`).

use std::sync::Arc;

use roastedduck_ast::{CreateInfo, CreateInfoKind, OnCreateConflict, SchemaKey};
use roastedduck_common::{ByteString, Error, Result};

use super::{Catalog, entry_already_exists, missing_entry};
use crate::{CatalogEntry, CatalogSet, CatalogType, EntryKind, SchemaEntry, Transaction};

impl Catalog {
    /// The table `table` of the schema with key `schema`, if `transaction` sees one.
    fn trigger_table(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        table: &[u8],
    ) -> Option<Arc<CatalogEntry>> {
        let schema_entry = self.schema(transaction, schema)?;
        let contents = schema_entry.as_schema()?;
        contents
            .tables
            .get(transaction, table)
            .filter(|entry| matches!(entry.kind, EntryKind::Table(_)))
    }

    /// The set of the triggers of `table` (a table entry of the schema with key `schema`),
    /// created with its first trigger.
    fn table_trigger_set(&self, schema: &SchemaKey, table: &CatalogEntry) -> Option<Arc<CatalogSet>> {
        let EntryKind::Table(definition) = &table.kind else {
            return None;
        };
        Some(Arc::clone(
            definition
                .triggers
                .get_or_create(|| CatalogSet::new(&self.name, schema.clone())),
        ))
    }

    /// The set an entry of `contents` (the schema with key `schema`) is kept in: a
    /// trigger's is the one of its table (`DependencyManager::LookupTrigger`).
    pub(crate) fn entry_set(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        contents: &SchemaEntry,
        entry: &CatalogEntry,
    ) -> Option<Arc<CatalogSet>> {
        match entry.trigger_table() {
            Some(table) => {
                let table = contents.tables.get(transaction, table)?;
                self.table_trigger_set(schema, &table)
            }
            None => Some(Arc::clone(Self::set_for(contents, entry.catalog_type()))),
        }
    }

    /// The triggers of table `table` of the schema with key `schema`, by name
    /// (`TableCatalogEntry::ScanTriggers`, which yields them in the order of their names).
    pub fn table_triggers(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        table: impl AsRef<[u8]>,
    ) -> Vec<Arc<CatalogEntry>> {
        let Some(table) = self.trigger_table(transaction, schema, table.as_ref()) else {
            return Vec::new();
        };
        Self::triggers_of(transaction, &table)
    }

    /// The triggers of the table entry `table` visible to `transaction`.
    pub(crate) fn triggers_of(transaction: &Transaction, table: &CatalogEntry) -> Vec<Arc<CatalogEntry>> {
        match &table.kind {
            EntryKind::Table(definition) => definition
                .triggers
                .set()
                .map(|set| set.scan(transaction))
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// The trigger entry `info` describes (`TriggerCatalogEntry(catalog, schema, info)`):
    /// its definition, temporariness, dependencies and comment.
    fn trigger_entry(&self, info: &CreateInfo) -> Result<CatalogEntry> {
        let CreateInfoKind::Trigger(trigger) = &info.kind else {
            return Err(Error::internal("expected a trigger"));
        };
        let mut entry = self.new_entry(trigger.trigger_name.clone(), EntryKind::Trigger(trigger.clone()));
        entry.temporary = info.temporary;
        entry.logical_dependencies.clone_from(&info.dependencies.set);
        entry.dependencies = crate::dependencies::manager_dependencies(
            roastedduck_ast::CatalogType::TriggerEntry,
            &info.dependencies.set,
        );
        entry.comment.clone_from(&info.comment);
        entry.tags.clone_from(&info.tags);
        Ok(entry)
    }

    /// `DuckTableEntry::CreateTrigger`: creates the trigger `info` describes on its base
    /// table, of the schema with key `schema`. Returns whether it was created (`IF NOT
    /// EXISTS` on an existing trigger creates nothing; `OR REPLACE` drops it first).
    pub fn create_trigger(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        info: &CreateInfo,
    ) -> Result<bool> {
        let CreateInfoKind::Trigger(trigger) = &info.kind else {
            return Err(Error::internal("expected a trigger"));
        };
        let table_name = base_table_name(&trigger.base_table)?;
        let table = self
            .trigger_table(transaction, schema, &table_name)
            .ok_or_else(|| missing_entry(CatalogType::Table, &table_name))?;
        let set = self
            .table_trigger_set(schema, &table)
            .ok_or_else(|| Error::internal("trigger on an entry that is not a table"))?;
        let entry = self.trigger_entry(info)?;
        let name = entry.name().to_owned();
        let dependencies: Vec<roastedduck_ast::CatalogEntryInfo> = entry
            .dependencies
            .iter()
            .map(|dependency| dependency.entry.clone())
            .collect();
        match info.on_conflict {
            OnCreateConflict::IgnoreOnConflict if set.get(transaction, &name).is_some() => return Ok(false),
            OnCreateConflict::ReplaceOnConflict if set.get(transaction, &name).is_some() => {
                set.drop_entry(transaction, &name, false)?;
            }
            _ => {}
        }
        if !set.create(transaction, entry)? {
            return Err(entry_already_exists(CatalogType::Trigger, &name));
        }
        self.verify_dependencies_on_commit(transaction, &name, &dependencies);
        // An `UPDATE OF` trigger names columns: the table it was bound against must still
        // be current when it commits.
        if !trigger.columns.is_empty()
            && let Some(schema_entry) = self.schema(transaction, schema)
            && let Some(contents) = schema_entry.as_schema()
        {
            transaction.push_catalog_undo(Box::new(crate::transaction::CommitCheck::TriggerTable {
                trigger: name.clone(),
                table: table_name.clone(),
                tables: Arc::clone(&contents.tables),
                transaction_id: transaction.transaction_id,
            }));
        }
        Ok(true)
    }

    /// Adds a trigger read from a checkpoint, visible to every transaction
    /// (`CheckpointReader::ReadTrigger`); its table is stored before it.
    pub fn create_trigger_committed(&self, schema: &SchemaKey, info: &CreateInfo) -> Result<()> {
        let CreateInfoKind::Trigger(trigger) = &info.kind else {
            return Err(Error::internal("expected a trigger"));
        };
        let system = Transaction::system();
        let table_name = base_table_name(&trigger.base_table)?;
        let table = self.trigger_table(&system, schema, &table_name).ok_or_else(|| {
            Error::new_bytes(
                roastedduck_common::ErrorKind::DataCorruption,
                &b"corrupt database file - trigger entry without table entry"[..],
            )
        })?;
        let set = self
            .table_trigger_set(schema, &table)
            .ok_or_else(|| Error::internal("trigger on an entry that is not a table"))?;
        if set.get(&system, &trigger.trigger_name).is_some() {
            return Ok(());
        }
        set.create_committed(self.trigger_entry(info)?)
    }

    /// `DuckTableEntry::DropTrigger`: drops trigger `name` of table `table` of the schema
    /// with key `schema`. Returns `false` when the table has no such trigger.
    pub fn drop_trigger(
        &self,
        transaction: &Transaction,
        schema: &SchemaKey,
        table: impl AsRef<[u8]>,
        name: impl AsRef<[u8]>,
    ) -> Result<bool> {
        let table = table.as_ref();
        let Some(table) = self.trigger_table(transaction, schema, table) else {
            return Err(missing_entry(CatalogType::Table, table));
        };
        let EntryKind::Table(definition) = &table.kind else {
            return Ok(false);
        };
        let Some(set) = definition.triggers.set() else {
            return Ok(false);
        };
        set.drop_entry(transaction, name, false)
    }

    /// Renames column `old` to `new` in the `UPDATE OF` lists of the triggers of table
    /// `table` (`DuckTableEntry::RenameColumn`), which every version of the table shares.
    /// The table's `ALTER` is what the WAL logs, so the new trigger versions are not
    /// logged.
    pub fn rename_trigger_columns(
        &self,
        transaction: &Transaction,
        table: &CatalogEntry,
        old: &[u8],
        new: &[u8],
    ) -> Result<()> {
        let EntryKind::Table(definition) = &table.kind else {
            return Ok(());
        };
        let Some(set) = definition.triggers.set() else {
            return Ok(());
        };
        // Concurrent uncommitted (or later committed) triggers that read the column are
        // not in this snapshot: they conflict, and the caller retries once they are done.
        let mut visible = Vec::new();
        set.scan_with_conflict_detection(
            transaction,
            |entry| visible.push(Arc::clone(entry)),
            |entry| {
                let EntryKind::Trigger(info) = &entry.kind else {
                    return Ok(());
                };
                if info.columns.iter().any(|column| column.eq_ignore_ascii_case(old)) {
                    return Err(Error::new_bytes(
                        roastedduck_common::ErrorKind::Transaction,
                        roastedduck_common::byte_format!(
                            "Catalog write-write conflict on alter with {}: trigger {} references column {} which \
                             is being renamed",
                            table.name(),
                            entry.name(),
                            old
                        ),
                    ));
                }
                Ok(())
            },
        )?;
        for trigger in visible {
            let EntryKind::Trigger(info) = &trigger.kind else {
                continue;
            };
            if !info.columns.iter().any(|column| column.eq_ignore_ascii_case(old)) {
                continue;
            }
            let mut renamed = info.clone();
            for column in &mut renamed.columns {
                if column.eq_ignore_ascii_case(old) {
                    *column = ByteString::from(new);
                }
            }
            let mut entry = self.new_entry(trigger.name().clone(), EntryKind::Trigger(renamed));
            entry.inherit_links(&trigger);
            set.alter(transaction, trigger.name(), entry)?;
        }
        Ok(())
    }
}

/// The table name of a trigger's base table reference.
pub fn base_table_name(base_table: &roastedduck_ast::TableRef) -> Result<ByteString> {
    match &base_table.kind {
        roastedduck_ast::TableRefKind::BaseTable(table) => Ok(table.qualified_name.name().clone()),
        _ => Err(Error::internal("a trigger's base table is not a base table reference")),
    }
}
