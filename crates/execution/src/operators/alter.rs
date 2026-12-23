//! `ALTER TABLE` / `ALTER VIEW` (DuckDB's `PhysicalAlter`, `Catalog::Alter` and the
//! storage side of `DuckTableEntry::AlterEntry`). The binder checked the statement and
//! computed the new definition; this changes storage and replaces the catalog entry.

use std::sync::Arc;

use roastedduck_catalog::{Catalog, CatalogEntry, EntryKind, StorageHook, TableEntry};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_planner::Expression;
use roastedduck_planner::operator::AlterAction;
use roastedduck_storage::index::{IndexConstraintType, IndexId, IndexSlot};
use roastedduck_storage::index::art::IndexKeyExpressions;
use roastedduck_storage::{ColumnDefinition, DataTable, StorageIndex, Transaction};
use roastedduck_types::{DataChunk, Vector};

use super::ddl::DdlAction;
use crate::expression_executor::ExpressionExecutor;

/// Runs a bound `ALTER`.
#[derive(Debug)]
pub struct AlterEntryAction {
    pub catalog: Arc<Catalog>,
    pub schema: roastedduck_ast::SchemaKey,
    pub entry: Option<Arc<CatalogEntry>>,
    pub action: AlterAction,
    pub dependents_allowed: bool,
    /// The query, for the index of a new constraint.
    pub build: roastedduck_storage::index::BuildOptions,
    /// The statement the WAL logs.
    pub info: Option<Box<roastedduck_ast::AlterInfo>>,
    /// The dependencies the altered table stores when the `ALTER` binds it again; `None`
    /// keeps the table's.
    pub dependencies: Option<roastedduck_planner::operator::AlterDependencies>,
}

/// Evaluates `expression` over `input` into a single vector.
fn evaluate(expression: &Expression, input: &DataChunk) -> Result<Vector> {
    let mut executor = ExpressionExecutor::new(vec![expression.clone()]);
    let mut output = DataChunk::default();
    executor.execute(input, &mut output)?;
    output
        .into_columns()
        .into_iter()
        .next()
        .ok_or_else(|| Error::internal("expression produced no column"))
}

impl AlterEntryAction {
    /// Restores an ADD PRIMARY KEY or ADD UNIQUE WAL tree and changes the table definition.
    /// The caller publishes the returned index only after replay commit.
    pub fn execute_replayed_unique_constraint(
        &self,
        transaction: &Transaction,
        stored: &roastedduck_storage::index::art::ArtStorageInfo,
    ) -> Result<(
        Arc<roastedduck_storage::DataTableInfo>,
        roastedduck_storage::index::IndexSlot,
    )> {
        let AlterAction::AddUniqueConstraint {
            is_primary,
            definition,
            keys,
            index_name,
            ..
        } = &self.action
        else {
            return Err(Error::internal(
                "unique constraint WAL replay requires ADD PRIMARY KEY or ADD UNIQUE",
            ));
        };
        let storage = self
            .entry
            .as_ref()
            .and_then(|entry| match &entry.kind {
                EntryKind::Table(table) => table.storage.as_ref(),
                _ => None,
            })
            .ok_or_else(|| Error::internal("unique constraint WAL replay without table storage"))?;
        let mut art = unique_constraint_art(storage, definition, keys, index_name, *is_primary)?;
        if !storage.restore_index(&mut art, stored)? {
            return Err(Error::serialization(
                "unique constraint WAL entry without native allocator metadata",
            ));
        }
        let slot = IndexSlot::from_bound(art);
        self.execute_internal(transaction, Some(slot.id()))?;
        Ok((Arc::clone(storage.info()), slot))
    }

    /// `DependencyManager::AlterObject`: a table with indexes can only get new columns
    /// and defaults.
    fn check_dependents(&self, transaction: &Transaction, entry: &CatalogEntry) -> Result<()> {
        if self.dependents_allowed {
            return Ok(());
        }
        let has_indexes = matches!(entry.kind, EntryKind::Table(_))
            && !self
                .catalog
                .table_indexes(transaction, &self.schema, entry.name())
                .is_empty();
        // The triggers of a table block altering it if their bodies read it, and renaming
        // it: they name it (`AlterObject`).
        let triggers_block = matches!(entry.kind, EntryKind::Table(_))
            && self
                .catalog
                .table_triggers(transaction, &self.schema, entry.name())
                .iter()
                .any(|trigger| {
                    matches!(self.action, AlterAction::Rename(_))
                        || trigger.dependencies.iter().any(|dependency| {
                            dependency.flags & roastedduck_ast::LogicalDependency::ALTER_BLOCKING != 0
                                && entry.is_described_by(&self.schema, &dependency.entry)
                        })
                });
        if !has_indexes
            && !triggers_block
            && self
                .catalog
                .dependents(transaction, &self.schema, entry)
                .is_empty()
        {
            return Ok(());
        }
        Err(dependency_error(entry))
    }

    /// Replaces the table entry by `definition` stored in `storage`.
    fn replace(
        &self,
        transaction: &Transaction,
        entry: &CatalogEntry,
        mut definition: TableEntry,
        storage: Option<Arc<DataTable>>,
        hook: StorageHook,
    ) -> Result<()> {
        definition.storage = storage;
        // Every version of the table shares its triggers (`DuckTableEntry(..., triggers)`).
        if let EntryKind::Table(table) = &entry.kind {
            definition.triggers = table.triggers.clone();
        }
        let mut new_entry = self.catalog.new_entry(entry.name(), EntryKind::Table(definition));
        new_entry.inherit_links(entry);
        let mut new_dependencies = None;
        if let Some(dependencies) = &self.dependencies {
            new_entry.logical_dependencies.clone_from(&dependencies.stored);
            if dependencies.replace_manager {
                new_entry.dependencies = roastedduck_catalog::dependencies::manager_dependencies(
                    roastedduck_ast::CatalogType::TableEntry,
                    &dependencies.stored,
                );
                new_dependencies = Some(&dependencies.stored);
            }
        }
        self.catalog.alter_entry(
            transaction,
            &self.schema,
            entry.catalog_type(),
            entry.name(),
            new_entry,
            hook,
            self.info.as_deref().cloned(),
        )?;
        // `DuckTableEntry::RenameColumn`: the `UPDATE OF` lists of the table's triggers
        // follow the column.
        if let Some(roastedduck_ast::AlterInfoKind::AlterTable(roastedduck_ast::AlterTableInfo::RenameColumn(
            rename,
        ))) = self.info.as_deref().map(|info| &info.kind)
        {
            self.catalog
                .rename_trigger_columns(transaction, entry, &rename.old_name, &rename.new_name)?;
        }
        // `AlterObject` records the alter's new dependencies (`CreateDependencies`), which
        // must still exist when the transaction commits.
        if let Some(stored) = new_dependencies {
            self.catalog.verify_dependencies_on_commit(
                transaction,
                entry.name(),
                stored.iter().map(|dependency| &dependency.entry),
            );
        }
        Ok(())
    }

    /// Runs a storage change that creates a new version of `storage`; if the catalog
    /// refuses the alter, the old version becomes the table again.
    fn replace_storage(
        &self,
        transaction: &Transaction,
        entry: &CatalogEntry,
        definition: &TableEntry,
        storage: &Arc<DataTable>,
        change: impl FnOnce() -> Result<Arc<DataTable>>,
    ) -> Result<()> {
        let new_storage = change()?;
        let result = self.replace(
            transaction,
            entry,
            definition.clone(),
            Some(new_storage),
            StorageHook::AlteredTable(Arc::clone(storage)),
        );
        if result.is_err() {
            storage.set_as_main_table();
        }
        result
    }
}

impl DdlAction for AlterEntryAction {
    fn execute(&self, transaction: &Transaction) -> Result<()> {
        self.execute_internal(transaction, None)
    }
}

/// Only a leading table qualifier changes when a table is renamed.
struct RenameQualifier<'a> {
    old: &'a [u8],
    new: &'a [u8],
}

impl roastedduck_ast::visit::VisitorMut for RenameQualifier<'_> {
    fn visit_expression(&mut self, expression: &mut roastedduck_ast::ParsedExpression) {
        if let roastedduck_ast::ParsedExpressionKind::ColumnRef(column) = &mut expression.kind
            && column.column_name_index(self.old) == 1
        {
            column.column_names[0] = self.new.into();
        }
        roastedduck_ast::visit::walk_expression(self, expression);
    }
}

fn dependency_error(entry: &CatalogEntry) -> Error {
    Error::new_bytes(
        ErrorKind::Dependency,
        roastedduck_common::byte_format!(
            "Cannot alter entry \"{}\" because there are entries that depend on it.",
            entry.name()
        ),
    )
}

fn constraint_index_count(table: &TableEntry) -> usize {
    use roastedduck_ast::{Constraint, ForeignKeyType};
    table
        .constraints
        .iter()
        .filter(|constraint| match constraint {
            Constraint::Unique(_) => true,
            Constraint::ForeignKey(fk) => matches!(
                fk.fk_type,
                ForeignKeyType::FkTypeForeignKeyTable | ForeignKeyType::FkTypeSelfReferenceTable
            ),
            _ => false,
        })
        .count()
}

fn unique_constraint_art(
    storage: &Arc<DataTable>,
    definition: &TableEntry,
    keys: &[usize],
    index_name: &roastedduck_common::ByteString,
    is_primary: bool,
) -> Result<roastedduck_storage::index::Art> {
    let names: Vec<_> = definition
        .physical_columns()
        .map(|(_, _, column)| column.name.clone())
        .collect();
    let key_names = keys.iter().filter_map(|&key| names.get(key).cloned()).collect();
    let key_types = keys
        .iter()
        .filter_map(|&key| storage.columns().get(key).map(|column| column.ty.clone()))
        .collect();
    storage.new_art_with_expressions(
        index_name,
        if is_primary {
            IndexConstraintType::Primary
        } else {
            IndexConstraintType::Unique
        },
        keys,
        key_types,
        IndexKeyExpressions::Columns(key_names),
    )
}

impl AlterEntryAction {
    fn execute_internal(&self, transaction: &Transaction, replayed_unique: Option<IndexId>) -> Result<()> {
        let Some(entry) = &self.entry else {
            return Ok(());
        };
        let storage = match &entry.kind {
            EntryKind::Table(table) => table.storage.clone(),
            _ => None,
        };
        match &self.action {
            AlterAction::Nothing => Ok(()),
            AlterAction::SchemaOptions { reset } => Err(Error::not_implemented(if *reset {
                "RESET (<options>) is not supported for DuckDB schemas"
            } else {
                "SET (<options>) is not supported for DuckDB schemas"
            })),
            AlterAction::SetComment(comment) => self.catalog.set_comment(
                transaction,
                &self.schema,
                entry,
                comment.clone(),
                self.info.as_deref().cloned(),
            ),
            AlterAction::SetColumnComment { column, comment } => self.catalog.set_column_comment(
                transaction,
                &self.schema,
                entry,
                (column, comment.clone()),
                self.dependencies
                    .as_ref()
                    .map(|dependencies| dependencies.stored.clone()),
                self.info.as_deref().cloned(),
            ),
            // `CatalogSet::AlterOwnership` only adds the dependency (`AddOwnership`), which is
            // not logged: like the links, the ownership is neither in the WAL nor in a
            // checkpoint. A logged `ALTER` would make the replay of the WAL own the entry
            // again, and fail on the `DROP` that went with its owner.
            AlterAction::ChangeOwnership {
                owner_schema,
                owner_name,
            } => self.catalog.change_ownership(
                transaction,
                &self.schema,
                entry,
                (owner_schema, owner_name),
                None,
            ),
            AlterAction::Rename(new_name) => {
                // `CatalogSet::AlterEntry` finds a name conflict before the dependency
                // manager checks the dependents.
                if !new_name.eq_ignore_ascii_case(entry.name())
                    && self
                        .catalog
                        .get_entry(transaction, entry.catalog_type(), &self.schema, new_name)
                        .is_some()
                {
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "Could not rename \"{}\" to \"{new_name}\": another entry with this name already exists!",
                        entry.name()
                    )));
                }
                self.check_dependents(transaction, entry)?;
                let kind = match &entry.kind {
                    EntryKind::Table(table) => {
                        use roastedduck_ast::visit::VisitorMut;
                        let mut table = table.clone();
                        let mut rename = RenameQualifier { old: entry.name(), new: new_name };
                        for constraint in &mut table.constraints {
                            if let roastedduck_ast::Constraint::Check(check) = constraint {
                                rename.visit_expression(&mut check.expression);
                            }
                        }
                        EntryKind::Table(table)
                    }
                    EntryKind::View(view) => EntryKind::View(view.clone()),
                    _ => return Err(Error::internal("rename of an unexpected entry")),
                };
                let mut renamed = self.catalog.new_entry(new_name.clone(), kind);
                renamed.inherit_links(entry);
                let hook = match &storage {
                    Some(storage) => {
                        StorageHook::RenamedTable(Arc::clone(storage.info()), entry.name().to_owned())
                    }
                    None => StorageHook::None,
                };
                self.catalog.rename_entry(
                    transaction,
                    &self.schema,
                    entry.catalog_type(),
                    entry.name(),
                    renamed,
                    hook,
                    self.info.as_deref().cloned(),
                )?;
                if let Some(storage) = &storage {
                    storage.info().set_table_name(new_name.clone());
                }
                Ok(())
            }
            AlterAction::Definition(definition) => {
                self.check_dependents(transaction, entry)?;
                self.replace(transaction, entry, definition.clone(), storage, StorageHook::None)
            }
            AlterAction::AddColumn {
                definition,
                name,
                logical_type,
                default,
            } => {
                let storage = storage.ok_or_else(|| Error::internal("ALTER of a table without storage"))?;
                super::ddl::check_type_is_supported(logical_type, &self.catalog)?;
                self.check_dependents(transaction, entry)?;
                let column = ColumnDefinition::new(name.clone(), logical_type.clone());
                let fill = |count: usize| evaluate(default, &DataChunk::new(Vec::new(), count));
                self.replace_storage(transaction, entry, definition, &storage, || {
                    storage.add_column(transaction, &column, &fill)
                })
            }
            AlterAction::RemoveColumn { definition, column } => {
                let storage = storage.ok_or_else(|| Error::internal("ALTER of a table without storage"))?;
                // `DataTable::DataTable(parent, removed_column)` binds the indexes.
                storage.indexes().mark_bound();
                storage.verify_remove_column(*column)?;
                self.check_dependents(transaction, entry)?;
                self.replace_storage(transaction, entry, definition, &storage, || {
                    storage.remove_column(transaction, *column)
                })
            }
            AlterAction::AlterType {
                definition,
                column,
                target,
                expression,
                bound_columns,
            } => {
                let storage = storage.ok_or_else(|| Error::internal("ALTER of a table without storage"))?;
                super::ddl::check_type_is_supported(target, &self.catalog)?;
                // `DataTable::DataTable(parent, changed_idx, ...)` binds the indexes.
                storage.indexes().mark_bound();
                storage.verify_alter_type(*column)?;
                self.check_dependents(transaction, entry)?;
                let mut scanned: Vec<StorageIndex> = bound_columns
                    .iter()
                    .map(|&c| StorageIndex::new(c as u64))
                    .collect();
                if scanned.is_empty() {
                    scanned.push(StorageIndex::row_id());
                }
                let cast = |chunk: &DataChunk| evaluate(expression, chunk);
                let required = definition
                    .physical_to_logical(*column)
                    .filter(|logical| definition.not_null_columns.contains(logical))
                    .map(|_| definition.physical_columns().map(|(_, _, col)| col.name.clone()).collect::<Vec<_>>());
                self.replace_storage(transaction, entry, definition, &storage, || {
                    storage.alter_type_checked(
                        transaction,
                        *column,
                        target,
                        &scanned,
                        &cast,
                        required.as_deref(),
                    )
                })
            }
            AlterAction::SetNotNull { definition, column } => {
                let storage = storage.ok_or_else(|| Error::internal("ALTER of a table without storage"))?;
                // `DataTable::DataTable(parent, constraint)` binds the indexes.
                storage.indexes().mark_bound();
                self.check_dependents(transaction, entry)?;
                self.replace_storage(transaction, entry, definition, &storage, || {
                    let names: Vec<roastedduck_common::ByteString> = definition
                        .physical_columns()
                        .map(|(_, _, column)| column.name.clone())
                        .collect();
                    storage.add_not_null_constraint_named(transaction, *column, &names)
                })
            }
            AlterAction::AddUniqueConstraint {
                is_primary,
                definition,
                keys,
                index_name,
                existing,
            } => {
                let storage = storage.ok_or_else(|| Error::internal("ALTER of a table without storage"))?;
                let art = if replayed_unique.is_some() {
                    None
                } else {
                    let mut art = unique_constraint_art(&storage, definition, keys, index_name, *is_primary)?;
                    storage.build_index(transaction, &mut art, *is_primary, &self.build)?;
                    Some(art)
                };
                storage.check_main_table_for_index_creation()?;
                if let Some(existing) = existing {
                    let reason = if *is_primary {
                        "can have only one primary key:"
                    } else {
                        "already has the constraint"
                    };
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "table \"{}\" {reason} {existing}",
                        entry.name()
                    )));
                }
                // A concurrent CREATE INDEX can be registered in storage
                // before the catalog dependency is visible to this transaction.
                if let EntryKind::Table(table) = &entry.kind
                    && storage.indexes().len() > constraint_index_count(table)
                {
                    return Err(dependency_error(entry));
                }
                self.check_dependents(transaction, entry)?;
                // `DuckTableEntry::AddConstraint`: a new version of the storage, sharing
                // the indexes, to which the key's index is added.
                let required: &[usize] = if *is_primary { keys } else { &[] };
                let names: Vec<_> = definition
                    .physical_columns()
                    .map(|(_, _, col)| col.name.clone())
                    .collect();
                let new_storage = storage.add_constraint(transaction, required, &names)?;
                let id = replayed_unique.unwrap_or_else(IndexId::internal);
                if let Some(art) = art {
                    new_storage.add_index_with_id(id, art)?;
                }
                let hook = StorageHook::AddedUniqueConstraint(Arc::clone(&storage), id);
                let result = self.replace(transaction, entry, definition.clone(), Some(new_storage), hook);
                if result.is_err() {
                    storage.set_as_main_table();
                    storage.indexes().remove_id(id);
                }
                result
            }
        }
    }
}
