//! Checkpointing the catalog to a database file and loading it back, and checkpointing
//! in-memory databases (DuckDB's `SingleFileCheckpointWriter`, `CheckpointReader` and
//! `InMemoryCheckpointer`).
//!
//! The catalog is written as one list of entries: per schema its sequences, tables
//! (referenced tables before referencing ones), views and indexes. Each entry is its
//! `CreateInfo`; tables are followed by the pointer to their data.

use std::sync::Arc;

use roastedduck_ast::{
    CatalogType as AstCatalogType, ColumnDefinition, ColumnList, Constraint, CreateInfo, CreateInfoKind,
    CreateMacroInfo, CreateSequenceInfo, CreateTableInfo, CreateTypeInfo, CreateViewInfo, ForeignKeyType,
    IndexConstraintType as AstIndexConstraintType, LogicalDependency, LogicalDependencyList,
    OnCreateConflict, ParsedExpressionKind, SchemaKey, TableColumnType,
};
use roastedduck_common::{CaseInsensitiveMap, Error, Result};
use roastedduck_serde::binary::BinarySerializer;
use roastedduck_serde::{Deserializer, Serializer};
use roastedduck_storage::checkpoint::pointers::deserialize_index_storage_info;
use roastedduck_storage::checkpoint::pointers::{
    deserialize_meta_block_pointer, serialize_meta_block_pointer,
};
use roastedduck_storage::checkpoint::stream::StreamDeserializer;
use roastedduck_storage::checkpoint::table_reader::{load_row_groups, read_table_data};
use roastedduck_storage::checkpoint::table_writer::{
    BlockWriter, checkpoint_in_memory_table, finish_table_checkpoint, write_table_data,
};
use roastedduck_storage::checkpoint_lock::ExclusiveCheckpointGuard;
use roastedduck_storage::index::art::ArtStorageInfo;
use roastedduck_storage::index::{IndexConstraintType, IndexSlot, UnboundIndex, UnboundIndexStorage};
use roastedduck_storage::metadata::{MetaBlockPointer, MetadataReader, MetadataWriter};
use roastedduck_storage::storage_info::{DatabaseHeader, STANDARD_VECTOR_SIZE};
use roastedduck_storage::storage_manager::{CheckpointAbort, InMemoryStorageManager, StorageManager};
use roastedduck_storage::{ColumnDefinition as StorageColumn, DataTable};
use roastedduck_types::{LogicalType, Value};

use crate::{
    Catalog, CatalogEntry, CatalogType, EntryKind, IndexEntry, MacroEntry, SequenceEntry, TableEntry,
    Transaction, TypeEntry, ViewEntry,
};

/// Whether a checkpoint needs a connection to apply deferred expression-index keys.
/// Automatic checkpoints without a binder must retain the recoverable WAL instead.
pub fn has_pending_index_replays(catalog: &Catalog) -> bool {
    let transaction = Transaction::system();
    catalog.schemas().scan(&transaction).iter().any(|schema| {
        schema.as_schema().is_some_and(|schema| {
            schema.tables.scan(&transaction).iter().any(|entry| {
                if let EntryKind::Table(table) = &entry.kind {
                    table.storage.as_ref().is_some_and(|storage| {
                        storage.info().indexes().slots().iter().any(
                            |slot| matches!(slot, IndexSlot::Unbound(index) if index.has_buffered_replays()),
                        )
                    })
                } else {
                    false
                }
            })
        })
    })
}

pub(crate) fn base_info(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    temporary: bool,
    kind: CreateInfoKind,
) -> CreateInfo {
    let catalog = catalog.as_ref();
    CreateInfo {
        catalog: catalog.into(),
        schema: schema.clone(),
        temporary,
        internal: false,
        on_conflict: OnCreateConflict::ErrorOnConflict,
        sql: roastedduck_common::ByteString::new(),
        comment: Value::default(),
        tags: CaseInsensitiveMap::default(),
        dependencies: LogicalDependencyList::default(),
        kind,
        extension_name: roastedduck_common::ByteString::new(),
    }
}

/// The `CreateInfo` of schema `schema` (`SchemaCatalogEntry::GetInfo`).
pub fn schema_create_info(catalog: impl AsRef<[u8]>, schema: &SchemaKey) -> CreateInfo {
    let catalog = catalog.as_ref();
    base_info(
        catalog,
        schema,
        false,
        CreateInfoKind::Schema(roastedduck_ast::CreateSchemaInfo::default()),
    )
}

/// [`base_info`] carrying the dependencies `entry` records.
fn entry_info(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    entry: &CatalogEntry,
    temporary: bool,
    kind: CreateInfoKind,
) -> CreateInfo {
    let catalog = catalog.as_ref();
    let mut info = base_info(catalog, schema, temporary, kind);
    // A copy of the entry's set iterates as it does.
    info.dependencies.set.clone_from(&entry.logical_dependencies);
    info.comment.clone_from(&entry.comment);
    info
}

/// `TableCatalogEntry::GetInfo`.
pub fn table_create_info(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    entry: &CatalogEntry,
    table: &TableEntry,
) -> CreateInfo {
    let catalog = catalog.as_ref();
    entry_info(
        catalog,
        schema,
        entry,
        entry.temporary,
        CreateInfoKind::Table(Box::new(table_definition(entry.name(), table))),
    )
}

/// `TriggerCatalogEntry::GetInfo`: the trigger in the schema of its table, with its
/// dependencies and comment.
pub(crate) fn trigger_create_info(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    entry: &CatalogEntry,
    trigger: &roastedduck_ast::CreateTriggerInfo,
) -> CreateInfo {
    let mut trigger = trigger.clone();
    trigger.trigger_name.clone_from(entry.name());
    entry_info(catalog, schema, entry, false, CreateInfoKind::Trigger(Box::new(trigger)))
}

/// The `CreateTableInfo` of table `name` with definition `table` (the table part of
/// `TableCatalogEntry::GetInfo`).
pub fn table_definition(name: impl AsRef<[u8]>, table: &TableEntry) -> CreateTableInfo {
    let columns = table
        .columns
        .iter()
        .map(|column| {
            let (expression, category) = match (&column.generated, &column.default_value) {
                (Some(generated), _) => (Some(Box::new(generated.clone())), TableColumnType::Generated),
                (None, default) => (default.clone().map(Box::new), TableColumnType::Standard),
            };
            ColumnDefinition {
                name: column.name.clone(),
                logical_type: column.logical_type.clone(),
                expression,
                category,
                compression_type: column.compression_type,
                comment: column.comment.clone(),
                tags: roastedduck_common::CaseInsensitiveMap::default(),
            }
        })
        .collect();
    CreateTableInfo {
        table: name.as_ref().into(),
        columns: ColumnList { columns },
        constraints: table.constraints.clone(),
        query: None,
        partition_keys: Vec::new(),
        sort_keys: Vec::new(),
        options: CaseInsensitiveMap::default(),
    }
}

/// `ViewCatalogEntry::GetInfo`.
pub(crate) fn view_create_info(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    entry: &CatalogEntry,
    view: &ViewEntry,
) -> CreateInfo {
    let catalog = catalog.as_ref();
    let mut info = entry_info(
        catalog,
        schema,
        entry,
        entry.temporary,
        CreateInfoKind::View(Box::new(CreateViewInfo {
            view_name: entry.name().to_owned(),
            aliases: view.aliases.clone(),
            types: view.types.clone(),
            query: Box::new(view.query.clone()),
            names: view.names.clone(),
            column_comments: view.column_comments.clone(),
            security_type: view.security_type,
            defer_binding: false,
        })),
    );
    info.sql.clone_from(&view.sql);
    info
}

/// `IndexCatalogEntry::GetInfo`: the definition without the scan types and column names
/// the binder used to build the index.
pub(crate) fn index_create_info(
    catalog: impl AsRef<[u8]>,
    entry: &CatalogEntry,
    index: &IndexEntry,
) -> CreateInfo {
    let mut definition = index.info.clone();
    definition.scan_types.clear();
    definition.names.clear();
    let mut info = entry_info(
        catalog,
        &index.schema,
        entry,
        entry.temporary,
        CreateInfoKind::Index(Box::new(definition)),
    );
    info.sql.clone_from(&index.sql);
    info
}

/// `SequenceCatalogEntry::GetInfo`: the counter is stored as the start value.
pub fn sequence_create_info(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    entry: &CatalogEntry,
    sequence: &SequenceEntry,
) -> CreateInfo {
    let catalog = catalog.as_ref();
    let data = sequence.data();
    entry_info(
        catalog,
        schema,
        entry,
        entry.temporary,
        CreateInfoKind::Sequence(Box::new(CreateSequenceInfo {
            name: entry.name().to_owned(),
            usage_count: data.usage_count,
            increment: data.increment,
            min_value: data.min_value,
            max_value: data.max_value,
            start_value: data.counter,
            cycle: data.cycle,
            // `SequenceCatalogEntry::GetInfo`: the value `currval` returns, if known.
            last_value: data.last_value,
        })),
    )
}

/// `TypeCatalogEntry::GetInfo`.
pub(crate) fn type_create_info(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    entry: &CatalogEntry,
    ty: &TypeEntry,
) -> CreateInfo {
    let catalog = catalog.as_ref();
    entry_info(
        catalog,
        schema,
        entry,
        entry.temporary,
        CreateInfoKind::Type(CreateTypeInfo {
            name: entry.name().to_owned(),
            logical_type: ty.user_type.clone(),
            query: None,
        }),
    )
}

/// `MacroCatalogEntry::GetInfo` (the entry's temporary flag is not part of it).
pub(crate) fn macro_create_info(
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    entry: &CatalogEntry,
) -> Option<CreateInfo> {
    let catalog = catalog.as_ref();
    let (macros, table) = match &entry.kind {
        EntryKind::Macro(function) => (function, false),
        EntryKind::TableMacro(function) => (function, true),
        _ => return None,
    };
    let info = CreateMacroInfo {
        name: entry.name().to_owned(),
        macros: macros.macros.clone(),
    };
    let kind = if table {
        CreateInfoKind::TableMacro(info)
    } else {
        CreateInfoKind::Macro(info)
    };
    Some(entry_info(catalog, schema, entry, false, kind))
}

/// The catalog entry a `CREATE TYPE` or `CREATE MACRO` info describes (DuckDB's
/// `TypeCatalogEntry` / `MacroCatalogEntry` constructors).
pub fn entry_from_create_info(catalog: &Catalog, info: &CreateInfo) -> Result<CatalogEntry> {
    let mut entry = match &info.kind {
        CreateInfoKind::Type(ty) => catalog.new_entry(
            ty.name.clone(),
            EntryKind::Type(TypeEntry {
                user_type: ty.logical_type.clone(),
            }),
        ),
        CreateInfoKind::Macro(function) => catalog.new_entry(
            function.name.clone(),
            EntryKind::Macro(MacroEntry::new(function.macros.clone())),
        ),
        CreateInfoKind::TableMacro(function) => catalog.new_entry(
            function.name.clone(),
            EntryKind::TableMacro(MacroEntry::new(function.macros.clone())),
        ),
        _ => return Err(Error::internal("expected a type or macro")),
    };
    entry.temporary = info.temporary;
    entry.internal = info.internal;
    entry.logical_dependencies.clone_from(&info.dependencies.set);
    entry.dependencies =
        crate::dependencies::manager_dependencies(info.catalog_type(), &info.dependencies.set);
    entry.comment.clone_from(&info.comment);
    Ok(entry)
}

/// Writes `info` as a nullable object property (`WriteProperty(field, tag, entry pointer)`).
pub(crate) fn write_create_info(
    serializer: &mut dyn Serializer,
    field: roastedduck_serde::FieldId,
    tag: &'static str,
    info: &CreateInfo,
) -> Result<()> {
    serializer.on_property_begin(field, tag);
    serializer.on_nullable_begin(true);
    serializer.write_object(info)?;
    serializer.on_nullable_end();
    serializer.on_property_end();
    Ok(())
}

/// Orders tables so that tables referenced by foreign keys come first
/// (`ReorderTableEntries`).
fn reorder_tables(tables: Vec<Arc<CatalogEntry>>) -> Vec<Arc<CatalogEntry>> {
    let mut remaining = tables;
    let mut ordered: Vec<Arc<CatalogEntry>> = Vec::with_capacity(remaining.len());
    while !remaining.is_empty() {
        let before = remaining.len();
        let mut index = 0;
        while index < remaining.len() {
            let ready = match &remaining[index].kind {
                EntryKind::Table(table) => table.constraints.iter().all(|constraint| match constraint {
                    Constraint::ForeignKey(fk) if fk.fk_type == ForeignKeyType::FkTypeForeignKeyTable => {
                        ordered
                            .iter()
                            .any(|done| done.name().eq_ignore_ascii_case(&fk.table))
                    }
                    _ => true,
                }),
                _ => true,
            };
            if ready {
                ordered.push(remaining.remove(index));
            } else {
                index += 1;
            }
        }
        if remaining.len() == before {
            // A cycle or a reference to another schema: keep the rest as they are.
            ordered.append(&mut remaining);
        }
    }
    ordered
}

/// `ReorderTableEntries`: tables referenced by foreign keys first.
pub fn reorder_table_entries<T>(tables: Vec<(T, Arc<CatalogEntry>)>) -> Vec<(T, Arc<CatalogEntry>)> {
    let references = |entry: &CatalogEntry| -> Vec<roastedduck_common::ByteString> {
        let EntryKind::Table(table) = &entry.kind else {
            return Vec::new();
        };
        table
            .constraints
            .iter()
            .filter_map(|constraint| match constraint {
                Constraint::ForeignKey(fk) if fk.fk_type == ForeignKeyType::FkTypeForeignKeyTable => {
                    Some(fk.table.clone())
                }
                _ => None,
            })
            .collect()
    };
    let mut ordered: Vec<(T, Arc<CatalogEntry>)> = Vec::new();
    // `ScanForeignKeyTable`: moves the tables whose references are ordered.
    let scan = |ordered: &mut Vec<(T, Arc<CatalogEntry>)>,
                unordered: Vec<(T, Arc<CatalogEntry>)>,
                primary_keys_only: bool| {
        let mut remaining = Vec::new();
        for (schema, entry) in unordered {
            let refs = references(&entry);
            let movable = if primary_keys_only {
                refs.is_empty()
            } else {
                refs.iter().all(|table| {
                    ordered
                        .iter()
                        .any(|(_, done)| done.name().eq_ignore_ascii_case(table))
                })
            };
            if movable {
                ordered.push((schema, entry));
            } else {
                remaining.push((schema, entry));
            }
        }
        remaining
    };
    let mut unordered = scan(&mut ordered, tables, true);
    while !unordered.is_empty() {
        let before = unordered.len();
        unordered = scan(&mut ordered, unordered, false);
        if unordered.len() == before {
            // A reference that never resolves (DuckDB would loop): keep the rest as is.
            ordered.append(&mut unordered);
        }
    }
    ordered
}

/// The `CREATE` statements of a catalog's entries in the order `EXPORT DATABASE`
/// writes them (DuckDB's `PhysicalExport::GetNaiveExportOrder`): schemas, sequences,
/// types, tables (referenced tables first), macros (by creation), views, indexes. The
/// catalog name is left out.
pub fn export_create_infos(
    catalog: &Catalog,
    transaction: &Transaction,
    client: &Arc<roastedduck_function::FunctionClient>,
) -> Result<Vec<CreateInfo>> {
    let mut schemas = Vec::new();
    let mut sequences = Vec::new();
    let mut types = Vec::new();
    let mut tables = Vec::new();
    let mut macros = Vec::new();
    let mut views = Vec::new();
    let mut indexes = Vec::new();
    // `ScanSchemas`: each schema followed by the schemas nested in it, by schema key.
    for (schema_name, schema) in catalog.scan_schemas(client, transaction)? {
        if !schema.internal {
            schemas.push(schema_create_info("", &schema_name));
        }
        for entry in catalog.scan_entries(client, transaction, crate::CatalogType::Table, &schema_name)? {
            if entry.internal {
                continue;
            }
            match &entry.kind {
                EntryKind::Table(_) => tables.push((schema_name.clone(), entry)),
                EntryKind::View(view) => views
                    .push(roastedduck_common::stack::grow_to(entry.stack_size(), || {
                        view_create_info("", &schema_name, &entry, view)
                    })),
                _ => {}
            }
        }
        for entry in catalog.scan_entries(client, transaction, crate::CatalogType::Sequence, &schema_name)? {
            if let (false, EntryKind::Sequence(sequence)) = (entry.internal, &entry.kind) {
                sequences.push(sequence_create_info("", &schema_name, &entry, sequence));
            }
        }
        for entry in catalog.scan_entries(client, transaction, crate::CatalogType::Type, &schema_name)? {
            if let (false, EntryKind::Type(ty)) = (entry.internal, &entry.kind) {
                types.push(type_create_info("", &schema_name, &entry, ty));
            }
        }
        for entry in catalog.scan_entries(client, transaction, crate::CatalogType::Index, &schema_name)? {
            if let (false, EntryKind::Index(index)) = (entry.internal, &entry.kind) {
                indexes.push(roastedduck_common::stack::grow_to(entry.stack_size(), || {
                    entry_info(
                        "",
                        &schema_name,
                        &entry,
                        entry.temporary,
                        CreateInfoKind::Index(Box::new(index.info.clone())),
                    )
                }));
            }
        }
        for entry in catalog
            .scan_entries(client, transaction, crate::CatalogType::Macro, &schema_name)?
            .into_iter()
            .chain(catalog.scan_entries(client, transaction, crate::CatalogType::TableMacro, &schema_name)?)
        {
            if !entry.internal && matches!(entry.kind, EntryKind::Macro(_) | EntryKind::TableMacro(_)) {
                macros.push((entry.oid, schema_name.clone(), entry));
            }
        }
    }
    let mut ordered_tables = Vec::new();
    for (schema, entry) in reorder_table_entries(tables) {
        if let EntryKind::Table(table) = &entry.kind {
            ordered_tables.push(roastedduck_common::stack::grow_to(entry.stack_size(), || {
                table_create_info("", &schema, &entry, table)
            }));
        }
    }
    macros.sort_by_key(|(oid, _, _)| *oid);
    let macros = macros.iter().filter_map(|(_, schema, entry)| {
        roastedduck_common::stack::grow_to(entry.stack_size(), || macro_create_info("", schema, entry))
    });
    let mut result = schemas;
    result.extend(sequences);
    result.extend(types);
    result.extend(ordered_tables);
    result.extend(macros);
    result.extend(views);
    result.extend(indexes);
    Ok(reorder_by_dependencies(result))
}

/// The name of the entry `info` creates (a schema's own name, the leaf of its path).
fn create_info_name(info: &CreateInfo) -> roastedduck_common::ByteString {
    match &info.kind {
        CreateInfoKind::Schema(_) => info.schema.leaf(),
        CreateInfoKind::Table(table) => table.table.clone(),
        CreateInfoKind::View(view) => view.view_name.clone(),
        CreateInfoKind::Sequence(sequence) => sequence.name.clone(),
        CreateInfoKind::Type(ty) => ty.name.clone(),
        CreateInfoKind::Macro(function) | CreateInfoKind::TableMacro(function) => function.name.clone(),
        CreateInfoKind::Index(index) => index.name.clone(),
        CreateInfoKind::Trigger(trigger) => trigger.trigger_name.clone(),
        CreateInfoKind::Secret(_) => roastedduck_common::ByteString::new(),
    }
}

/// `MangledEntryName` (`Type\0schema\0name`), lowercased: the key DuckDB's dependency
/// manager keeps an entry's dependencies under, compared without case.
fn mangled_name(
    catalog_type: CatalogType,
    schema_path: &[roastedduck_common::ByteString],
    name: &[u8],
) -> Vec<u8> {
    let mut mangled = catalog_type.display_name().as_bytes().to_vec();
    mangled.push(0);
    for schema in schema_path {
        mangled.extend_from_slice(schema.as_bytes());
        mangled.push(0);
    }
    mangled.extend_from_slice(name);
    mangled.make_ascii_lowercase();
    mangled
}

/// `DependencyManager::ReorderEntries` of a checkpoint: every entry comes after the
/// entries the dependency manager records it depends on (its schema, the entries its
/// dependencies name and the entries it owns), which are visited in the order of their
/// mangled names; the rest keep their order (`GetCatalogEntries`).
fn reorder_entries(entries: Vec<(SchemaKey, Arc<CatalogEntry>)>) -> Vec<(SchemaKey, Arc<CatalogEntry>)> {
    fn visit(index: usize, subjects: &[Vec<usize>], visited: &mut [bool], order: &mut Vec<usize>) {
        if visited[index] {
            return;
        }
        visited[index] = true;
        for &subject in &subjects[index] {
            visit(subject, subjects, visited, order);
        }
        order.push(index);
    }
    // A schema is paired with its own schema key, any other entry with its schema's.
    let schema_name = |key: &SchemaKey| {
        mangled_name(
            CatalogType::Schema,
            &key.parent().unwrap_or_default().path(),
            &key.leaf(),
        )
    };
    let entry_name = |(schema, entry): &(SchemaKey, Arc<CatalogEntry>)| {
        if entry.catalog_type() == CatalogType::Schema {
            schema_name(schema)
        } else {
            mangled_name(entry.catalog_type(), &schema.path(), entry.name())
        }
    };
    let names: Vec<Vec<u8>> = entries.iter().map(entry_name).collect();
    let position = |name: &[u8]| names.iter().position(|candidate| candidate == name);
    let subjects: Vec<Vec<usize>> = entries
        .iter()
        .enumerate()
        .map(|(index, (schema, entry))| {
            let mut keys = Vec::new();
            if entry.catalog_type() != CatalogType::Schema {
                keys.push(schema_name(schema));
            } else if let Some(parent) = schema.parent() {
                // A nested schema depends on its parent (`DuckSchemaEntry::CreateSchema`).
                keys.push(schema_name(&parent));
            }
            for dependency in &entry.dependencies {
                if let Some(ty) = CatalogType::from_ast(dependency.entry.catalog_type) {
                    keys.push(mangled_name(
                        ty,
                        &dependency.entry.schema_path(),
                        &dependency.entry.name,
                    ));
                }
            }
            // An owner depends on the entries it owns.
            for (owned_schema, owned) in &entries {
                if owned
                    .owned_by
                    .as_ref()
                    .is_some_and(|owner| entry.is_described_by(schema, owner))
                {
                    keys.push(mangled_name(
                        owned.catalog_type(),
                        &owned_schema.path(),
                        owned.name(),
                    ));
                }
            }
            keys.sort();
            keys.dedup();
            keys.iter()
                .filter_map(|key| position(key))
                .filter(|&subject| subject != index)
                .collect()
        })
        .collect();
    let mut visited = vec![false; entries.len()];
    let mut order = Vec::with_capacity(entries.len());
    for index in 0..entries.len() {
        visit(index, &subjects, &mut visited, &mut order);
    }
    let mut slots: Vec<Option<_>> = entries.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|index| slots[index].take())
        .collect()
}

/// `DependencyManager::ReorderEntries`: every entry comes after the entries it depends on.
fn reorder_by_dependencies(infos: Vec<CreateInfo>) -> Vec<CreateInfo> {
    fn visit(index: usize, infos: &[CreateInfo], visited: &mut [bool], order: &mut Vec<usize>) {
        if visited[index] {
            return;
        }
        visited[index] = true;
        for dependency in &infos[index].dependencies.set {
            let found = infos.iter().position(|info| {
                info.kind.catalog_type() == dependency.entry.catalog_type
                    && info.schema.eq_ignore_ascii_case(&dependency.entry.schema)
                    && create_info_name(info).eq_ignore_ascii_case(dependency.entry.name.as_bytes())
            });
            if let Some(found) = found {
                visit(found, infos, visited, order);
            }
        }
        order.push(index);
    }
    let mut visited = vec![false; infos.len()];
    let mut order = Vec::with_capacity(infos.len());
    for index in 0..infos.len() {
        visit(index, &infos, &mut visited, &mut order);
    }
    let mut slots: Vec<Option<CreateInfo>> = infos.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|index| slots[index].take())
        .collect()
}

/// What a checkpoint does with the WAL before it writes anything (`WALStartCheckpoint`):
/// called with the root the checkpoint will have and a function to call while commits
/// wait, it records the root and makes commits go to the checkpoint WAL; it returns the
/// last commit the checkpoint includes.
pub type WalStart<'a> = dyn FnMut(MetaBlockPointer, &mut dyn FnMut()) -> Result<u64> + 'a;

/// Writes a checkpoint: the catalog visible to `transaction` and all table data
/// (`SingleFileCheckpointWriter::CreateCheckpoint`).
///
/// `on_start` starts the checkpoint around the WAL (see [`WalStart`]). Commits continue
/// while the tables are written: a commit that appends to a table waits while the
/// checkpoint writes it, and rows appended earlier go to row groups the checkpoint leaves
/// out. Tables with indexes are locked from the start, so that the written indexes hold
/// the rows of the written data.
pub fn write_checkpoint(
    catalog: &Catalog,
    storage: &StorageManager,
    transaction: &Transaction,
    on_start: &mut WalStart<'_>,
    replace_in_memory: bool,
    vacuum: bool,
    lowest_active_start: u64,
) -> Result<()> {
    if storage.is_read_only() {
        return Ok(());
    }
    let mut persisted = Vec::new();
    let mut index_blocks = Vec::new();
    // A failure leaves the tables as they were, except for index row ids a vacuum moved:
    // the caller invalidates the database (`StorageManager::CreateCheckpoint`), so they are
    // never used.
    write_checkpoint_data(
        catalog,
        storage,
        transaction,
        on_start,
        (replace_in_memory, vacuum, lowest_active_start),
        &mut persisted,
        &mut index_blocks,
    )?;
    let verify_tables: Vec<Arc<DataTable>> = if storage.checkpoint_config().verify_blocks {
        persisted.iter().map(|(table, _)| Arc::clone(table)).collect()
    } else {
        Vec::new()
    };
    for (table, data) in persisted {
        // Replacing the table's row groups drops the old ones, along its nested columns.
        roastedduck_common::stack::grow_to(table.stack_size(), || {
            finish_table_checkpoint(&table, data, replace_in_memory)
        })?;
    }
    if storage.checkpoint_config().verify_blocks {
        verify_checkpoint_blocks(storage, &verify_tables, &index_blocks)?;
    }
    // The file is cut once the replaced row groups let go of the blocks the header freed:
    // DuckDB drops them before `WriteHeader`, so `AddFreeBlock` finds no handle and the
    // free blocks at the end of the file go in the same checkpoint (`Truncate`).
    let abort = storage.checkpoint_config().abort;
    abort.check(CheckpointAbort::BeforeTruncate)?;
    storage.block_manager().truncate()?;
    abort.check(CheckpointAbort::BeforeWalFinish)?;
    Ok(())
}

/// `debug_verify_blocks` (`SingleFileCheckpointWriter::CreateCheckpoint`): every block the
/// new checkpoint references (its metadata blocks, the segments and overflow blocks of
/// every table, the buffers of every index) counted, and checked against the free list
/// (`SingleFileBlockManager::VerifyBlocks`).
fn verify_checkpoint_blocks(storage: &StorageManager, tables: &[Arc<DataTable>], index_blocks: &[i64]) -> Result<()> {
    let mut usage: std::collections::BTreeMap<i64, u64> = std::collections::BTreeMap::new();
    for &block in index_blocks {
        *usage.entry(block).or_default() += 1;
    }
    for info in storage.metadata().metadata_info() {
        *usage.entry(info.block_id).or_default() += 1;
    }
    for table in tables {
        let segments = table
            .row_groups()
            .column_segment_info(roastedduck_storage::table::ColumnSegmentInfoScanOptions::default())?;
        for segment in segments {
            *usage.entry(segment.block_id).or_default() += 1;
            for &block in &segment.additional_blocks {
                *usage.entry(block).or_default() += 1;
            }
        }
    }
    storage.block_manager().verify_blocks(&usage)
}

/// The tables a checkpoint wrote, with what it wrote; the tables take it over once the
/// checkpoint is complete.
type PersistedTables = Vec<(Arc<DataTable>, roastedduck_storage::checkpoint::table_writer::TableDataPointer)>;

/// [`write_checkpoint`] up to the new database header; `modes` is `replace_in_memory`,
/// `vacuum` and `lowest_active_start`.
fn write_checkpoint_data(
    catalog: &Catalog,
    storage: &StorageManager,
    transaction: &Transaction,
    on_start: &mut WalStart<'_>,
    modes: (bool, bool, u64),
    persisted: &mut PersistedTables,
    index_blocks: &mut Vec<i64>,
) -> Result<()> {
    let (replace_in_memory, vacuum, lowest_active_start) = modes;
    let metadata = storage.metadata();
    let options = storage.serialization_options();
    let mut writer = MetadataWriter::new(metadata);
    let mut table_writer = MetadataWriter::new(metadata);
    let meta_block = writer.meta_block_pointer()?;
    let mut blocks = BlockWriter::new(Arc::clone(storage.block_manager()));
    let table_settings = storage.table_write_settings(replace_in_memory && vacuum, lowest_active_start);
    let catalog_name = catalog.name();

    // `GetCatalogEntries` over `ScanSchemas`: each schema followed by the schemas nested in
    // it, each paired with its schema key.
    let mut entries: Vec<(SchemaKey, Arc<CatalogEntry>)> = Vec::new();
    for (schema_name, schema) in catalog.schema_tree(transaction) {
        let Some(schema_entry) = schema.as_schema() else {
            continue;
        };
        entries.push((schema_name.clone(), Arc::clone(&schema)));
        for ty in schema_entry.types.scan(transaction) {
            if !ty.internal {
                entries.push((schema_name.clone(), ty));
            }
        }
        for sequence in schema_entry.sequences.scan(transaction) {
            if !sequence.internal {
                entries.push((schema_name.clone(), sequence));
            }
        }
        let mut tables = Vec::new();
        let mut views = Vec::new();
        for entry in schema_entry.tables.scan(transaction) {
            if entry.internal {
                continue;
            }
            match entry.kind {
                EntryKind::Table(_) => tables.push(entry),
                EntryKind::View(_) => views.push(entry),
                _ => {}
            }
        }
        let tables = reorder_tables(tables);
        for table in &tables {
            entries.push((schema_name.clone(), Arc::clone(table)));
        }
        for view in views {
            entries.push((schema_name.clone(), view));
        }
        // The triggers of each table (`ScanTriggersNonTransactional`), kept in its set.
        for table in &tables {
            for trigger in Catalog::triggers_of(transaction, table) {
                if !trigger.internal {
                    entries.push((schema_name.clone(), trigger));
                }
            }
        }
        for function in schema_entry.functions.scan(transaction) {
            if !function.internal && matches!(function.kind, EntryKind::Macro(_)) {
                entries.push((schema_name.clone(), function));
            }
        }
        for function in schema_entry.table_functions.scan(transaction) {
            if !function.internal && matches!(function.kind, EntryKind::TableMacro(_)) {
                entries.push((schema_name.clone(), function));
            }
        }
        for index in schema_entry.indexes.scan(transaction) {
            // DuckDB drops an index with its table, and a commit that would leave an index
            // without its table fails (`VerifyExistence`), so the load can always find the
            // table (`CheckpointReader::ReadIndex`). A file that broke that would be lost
            // to both engines: refuse to write it.
            let EntryKind::Index(info) = &index.kind else {
                continue;
            };
            let has_table = schema_entry
                .tables
                .get(transaction, &info.info.table)
                .is_some_and(|table| matches!(table.kind, EntryKind::Table(_)));
            if !has_table {
                return Err(Error::internal(roastedduck_common::byte_format!(
                    "Checkpoint of index \"{}\" without its table \"{}.{}\"",
                    index.name(),
                    schema_name.dotted(),
                    info.info.table
                )));
            }
            entries.push((schema_name.clone(), index));
        }
    }
    let entries = reorder_entries(entries);

    // The tables with indexes are locked before commits continue.
    let indexed_tables: Vec<Arc<DataTable>> = entries
        .iter()
        .filter_map(|(_, entry)| match &entry.kind {
            EntryKind::Table(table) => table.storage.clone(),
            _ => None,
        })
        .filter(|table| table.has_indexes())
        .collect();
    let mut table_locks: Vec<Option<ExclusiveCheckpointGuard>> = Vec::new();
    let checkpoint_id = on_start(meta_block, &mut || {
        table_locks = indexed_tables
            .iter()
            .map(|table| Some(table.info().checkpoint_lock().exclusive()))
            .collect();
    })?;
    let sleep_ms = storage.checkpoint_config().sleep_ms;
    if sleep_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
    }

    let mut serializer = BinarySerializer::new(options.clone());
    serializer.begin();
    {
        let serializer: &mut dyn Serializer = &mut serializer;
        serializer.on_property_begin(100, "catalog_entries");
        serializer.on_list_begin(entries.len());
        for (schema, entry) in &entries {
            // Each entry's `CreateInfo` copies its trees, which are serialized and dropped:
            // on the stack that takes.
            roastedduck_common::stack::grow_to(entry.stack_size(), || -> Result<()> {
                serializer.on_object_begin();
                match &entry.kind {
                    EntryKind::Schema(_) => {
                        serializer.write_property(99, "catalog_type", &AstCatalogType::SchemaEntry)?;
                        // `SchemaCatalogEntry::GetInfo`: the schema name and comment, no
                        // catalog; a nested schema by its whole path in its catalog.
                        let info_catalog: &[u8] = if schema.is_nested() { &catalog_name } else { b"" };
                        let mut info = base_info(
                            info_catalog,
                            schema,
                            false,
                            CreateInfoKind::Schema(roastedduck_ast::CreateSchemaInfo::default()),
                        );
                        info.comment.clone_from(&entry.comment);
                        write_create_info(serializer, 100, "schema", &info)?;
                    }
                    EntryKind::Type(ty) => {
                        serializer.write_property(99, "catalog_type", &AstCatalogType::TypeEntry)?;
                        write_create_info(
                            serializer,
                            100,
                            "type",
                            &type_create_info(&catalog_name, schema, entry, ty),
                        )?;
                    }
                    EntryKind::Macro(_) | EntryKind::TableMacro(_) => {
                        let info = macro_create_info(&catalog_name, schema, entry)
                            .ok_or_else(|| Error::internal("expected a macro"))?;
                        let (ty, tag) = if matches!(entry.kind, EntryKind::Macro(_)) {
                            (AstCatalogType::MacroEntry, "macro")
                        } else {
                            (AstCatalogType::TableMacroEntry, "table_macro")
                        };
                        serializer.write_property(99, "catalog_type", &ty)?;
                        write_create_info(serializer, 100, tag, &info)?;
                    }
                    EntryKind::Sequence(sequence) => {
                        serializer.write_property(99, "catalog_type", &AstCatalogType::SequenceEntry)?;
                        write_create_info(
                            serializer,
                            100,
                            "sequence",
                            &sequence_create_info(&catalog_name, schema, entry, sequence),
                        )?;
                    }
                    EntryKind::Table(table) => {
                        serializer.write_property(99, "catalog_type", &AstCatalogType::TableEntry)?;
                        write_create_info(
                            serializer,
                            100,
                            "table",
                            &table_create_info(&catalog_name, schema, entry, table),
                        )?;
                        let storage_table = table
                            .storage
                            .as_ref()
                            .ok_or_else(|| Error::internal("checkpoint of a table without storage"))?;
                        // Commits appending to the table wait while it is written
                        // (`DataTable::GetCheckpointLock`).
                        let table_lock = match indexed_tables
                            .iter()
                            .position(|indexed| Arc::ptr_eq(indexed, storage_table))
                        {
                            Some(position) => table_locks.get_mut(position).and_then(Option::take),
                            None => Some(storage_table.info().checkpoint_lock().exclusive()),
                        };
                        // DuckDB's catalog serializer writes into the metadata as it goes:
                        // the entry's bytes take their metadata blocks before the table's
                        // data takes its own, and the table pointer before the indexes'
                        // blocks are allocated.
                        writer.write_data(&serializer.take_written())?;
                        let mut data = write_table_data(
                            storage_table,
                            metadata,
                            &mut table_writer,
                            &mut blocks,
                            &options,
                            checkpoint_id,
                            table_settings,
                        )?;
                        serializer.write_object_property(101, "table_pointer", |s| {
                            serialize_meta_block_pointer(s, data.table_pointer)
                        })?;
                        let total_rows = data.total_rows;
                        let next_row_id = data.next_row_id;
                        serializer.write_property(102, "total_rows", &total_rows)?;
                        writer.write_data(&serializer.take_written())?;
                        let index_infos = serialize_indexes(
                            storage_table,
                            data.rebuilt_indexes.as_deref_mut(),
                            storage,
                            &options,
                            &mut blocks,
                        )?;
                        // `debug_verify_blocks` counts the blocks of the index buffers.
                        for info in &index_infos {
                            for allocator in &info.allocator_infos {
                                index_blocks.extend(allocator.block_pointers.iter().map(|pointer| pointer.block_id));
                            }
                        }
                        persisted.push((Arc::clone(storage_table), data));
                        drop(table_lock);
                        // Empty block pointers for forwards compatibility.
                        serializer.on_property_begin(103, "index_pointers");
                        serializer.on_list_begin(0);
                        serializer.on_list_end();
                        serializer.on_property_end();
                        serializer.write_list_property(
                            104,
                            "index_storage_infos",
                            index_infos.len(),
                            |s, index| {
                                s.on_object_begin();
                                roastedduck_storage::checkpoint::pointers::serialize_index_storage_info(
                                    s,
                                    &index_infos[index],
                                )?;
                                s.on_object_end();
                                Ok(())
                            },
                        )?;
                        // From v2.0.0 on the row id the next append gets is stored: row ids
                        // can have gaps. Older versions are written without gaps.
                        if options.should_serialize(roastedduck_serde::StorageVersion::V2_0_0) {
                            serializer.write_property(105, "next_row_id", &next_row_id)?;
                        }
                    }
                    EntryKind::View(view) => {
                        serializer.write_property(99, "catalog_type", &AstCatalogType::ViewEntry)?;
                        write_create_info(
                            serializer,
                            100,
                            "view",
                            &view_create_info(&catalog_name, schema, entry, view),
                        )?;
                    }
                    EntryKind::Index(index) => {
                        serializer.write_property(99, "catalog_type", &AstCatalogType::IndexEntry)?;
                        let info = index_create_info(&catalog_name, entry, index);
                        write_create_info(serializer, 100, "index", &info)?;
                    }
                    // `CheckpointWriter::WriteTrigger`.
                    EntryKind::Trigger(trigger) => {
                        serializer.write_property(99, "catalog_type", &AstCatalogType::TriggerEntry)?;
                        let info = trigger_create_info(&catalog_name, schema, entry, trigger);
                        write_create_info(serializer, 100, "trigger", &info)?;
                    }
                    _ => {}
                }
                serializer.on_object_end();
                Ok(())
            })?;
        }
        serializer.on_list_end();
        serializer.on_property_end();
    }
    serializer.end();
    writer.write_data(serializer.bytes())?;
    writer.flush()?;
    table_writer.flush()?;
    blocks.flush()?;
    let abort = storage.checkpoint_config().abort;
    abort.check(CheckpointAbort::BeforeHeader)?;
    abort.check(CheckpointAbort::BeforeHeaderNonFatal)?;
    let block_manager = storage.block_manager();
    let header = DatabaseHeader {
        iteration: 0,
        meta_block: meta_block.block_pointer,
        free_list: 0,
        block_count: 0,
        block_alloc_size: roastedduck_buffer::BlockManager::block_alloc_size(block_manager.as_ref()) as u64,
        vector_size: STANDARD_VECTOR_SIZE,
        storage_compatibility: block_manager.storage_version(),
    };
    block_manager.write_header(
        metadata,
        header,
        &blocks.used_blocks,
        &blocks.reference_order,
        abort,
    )?;
    Ok(())
}

/// Checkpoints an in-memory database (DuckDB's `InMemoryCheckpointer::CreateCheckpoint`):
/// the data of every committed table is vacuumed (by a `full_checkpoint`) and, unless
/// `vacuum_only` (`CheckpointType::VACUUM_ONLY`), compressed into in-memory blocks; then
/// the estimated size of the changes is reset. The caller guarantees that no transaction
/// writes to the database, and for a full checkpoint that none needs an older version of
/// its data.
pub fn checkpoint_in_memory(
    catalog: &Catalog,
    storage: &InMemoryStorageManager,
    full_checkpoint: bool,
    vacuum_only: bool,
    lowest_active_start: u64,
) -> Result<()> {
    let transaction = Transaction::system();
    let mut tables = Vec::new();
    for schema in catalog.schemas().scan(&transaction) {
        let Some(schema_entry) = schema.as_schema() else {
            continue;
        };
        for entry in schema_entry.tables.scan(&transaction) {
            if let EntryKind::Table(table) = &entry.kind
                && let Some(storage_table) = &table.storage
            {
                tables.push(Arc::clone(storage_table));
            }
        }
    }
    let settings = storage.table_write_settings(full_checkpoint, lowest_active_start);
    let abort = storage.checkpoint_config().abort;
    for table in tables {
        checkpoint_in_memory_table(&table, storage.compression_config(), settings, vacuum_only)?;
        abort.check(CheckpointAbort::InMemoryCheckpoint)?;
    }
    storage.set_wal_size(0);
    Ok(())
}

/// Writes the data of every index of `table` (`TableIndexList::SerializeToDisk`). Each
/// index fills its own partial blocks.
fn serialize_indexes(
    table: &DataTable,
    mut rebuilt: Option<&mut [roastedduck_storage::index::BoundIndex]>,
    storage: &StorageManager,
    options: &roastedduck_serde::SerializationOptions,
    blocks: &mut BlockWriter,
) -> Result<Vec<roastedduck_storage::index::art::ArtStorageInfo>> {
    let mut index_options = CaseInsensitiveMap::default();
    if options.compatibility.storage_version >= roastedduck_serde::StorageVersion::V1_2_0 {
        index_options.insert("v1_0_0_storage", Value::boolean(false));
    }
    let mut infos = Vec::new();
    // The position of the next bound index in `rebuilt`.
    let mut bound = 0;
    for slot in table.info().indexes().slots() {
        let mut index_blocks = BlockWriter::new(Arc::clone(storage.block_manager()));
        // Unchanged buffers of a bound index and an unbound index (written as it was
        // stored) keep their blocks, which stay in use.
        let mut kept = Vec::new();
        let info = match &slot {
            // Indexes rebuilt by a vacuum are written instead of the table's current ones,
            // which the table replaces by them once the checkpoint is complete.
            IndexSlot::Bound(_)
                if let Some(index) = rebuilt.as_deref_mut().and_then(|rebuilt| rebuilt.get_mut(bound)) =>
            {
                bound += 1;
                index
                    .as_art_mut()
                    .ok_or_else(|| {
                        Error::not_implemented("Persistence of secondary indexes is not supported")
                    })?
                    .serialize_to_disk(&index_options, &mut index_blocks, &mut |block| kept.push(block))?
            }
            IndexSlot::Bound(entry) => {
                bound += 1;
                entry
                    .lock()
                    .index
                    .as_art_mut()
                    .ok_or_else(|| {
                        Error::not_implemented("Persistence of secondary indexes is not supported")
                    })?
                    .serialize_to_disk(&index_options, &mut index_blocks, &mut |block| kept.push(block))?
            }
            IndexSlot::Unbound(index) => {
                if index.has_buffered_replays() {
                    return Err(Error::internal(
                        "checkpoint requires binding pending index replays",
                    ));
                }
                index.serialize_to_disk(&mut index_blocks, &mut |block| kept.push(block))?
            }
        };
        for block in kept {
            *blocks.used_blocks.entry(block).or_insert(0) += 1;
        }
        for (block, count) in index_blocks.used_blocks {
            *blocks.used_blocks.entry(block).or_insert(0) += count;
        }
        blocks.reference_order.extend(index_blocks.reference_order);
        infos.push(info);
    }
    Ok(infos)
}

/// The physical key columns of a UNIQUE constraint.
fn unique_keys(table: &TableEntry, unique: &roastedduck_ast::UniqueConstraint) -> Result<Vec<usize>> {
    if unique.index.0 != u64::MAX {
        return table
            .logical_to_physical(unique.index.0 as usize)
            .map(|p| vec![p])
            .ok_or_else(|| Error::internal("UNIQUE constraint on a generated column"));
    }
    unique
        .columns
        .iter()
        .map(|name| {
            table
                .column(name)
                .and_then(|(logical, _)| table.logical_to_physical(logical))
                .ok_or_else(|| Error::internal("UNIQUE constraint on an unknown column"))
        })
        .collect()
}

/// Reads a `unique_ptr<CreateInfo>` property (`ReadCreateInfo`).
fn read_create_info(
    deserializer: &mut dyn Deserializer,
    expected: AstCatalogType,
    tag: &'static str,
) -> Result<CreateInfo> {
    read_create_info_property(deserializer, 100, expected, tag)
}

/// [`read_create_info`] of an entry loaded into `catalog`, with its dependencies as
/// DuckDB holds them after reading ([`crate::dependencies::read_dependencies`]).
fn read_loaded_info(
    deserializer: &mut dyn Deserializer,
    expected: AstCatalogType,
    tag: &'static str,
    catalog: &Catalog,
) -> Result<CreateInfo> {
    let mut info = read_create_info(deserializer, expected, tag)?;
    info.dependencies.set = crate::dependencies::read_dependencies(&info.dependencies.set, catalog.name());
    Ok(info)
}

/// Reads the `unique_ptr<CreateInfo>` property `field` of an entry of type `expected`.
pub fn read_create_info_property(
    deserializer: &mut dyn Deserializer,
    field: roastedduck_serde::FieldId,
    expected: AstCatalogType,
    tag: &'static str,
) -> Result<CreateInfo> {
    deserializer.on_property_begin(field, tag)?;
    if !deserializer.on_nullable_begin()? {
        return Err(Error::new_bytes(
            roastedduck_common::ErrorKind::DataCorruption,
            roastedduck_common::byte_format!("corrupt database file - {tag} entry without create info"),
        ));
    }
    let info: CreateInfo = deserializer.read_object()?;
    deserializer.on_nullable_end()?;
    deserializer.on_property_end()?;
    if info.catalog_type() != expected {
        return Err(Error::new_bytes(
            roastedduck_common::ErrorKind::DataCorruption,
            roastedduck_common::byte_format!("corrupt database file - catalog entry type mismatch for {tag}"),
        ));
    }
    Ok(info)
}

/// Loads the catalog of the last checkpoint (`SingleFileCheckpointReader::LoadFromStorage`).
/// Entries are created as committed system entries.
/// Runs `work` with a `CreateInfo` just read, on the stack its trees take, and drops the
/// info there: creating the entry copies the trees, and dropping the info recurses along
/// them (reading it grew the stack where it ran low).
fn with_stored_info<T>(mut info: CreateInfo, work: impl FnOnce(&CreateInfo) -> Result<T>) -> Result<T> {
    let stack = roastedduck_ast::visit::create_info_depth(&mut info).stack_size();
    roastedduck_common::stack::grow_to(stack, move || {
        let result = work(&info);
        drop(info);
        result
    })
}

pub fn load_checkpoint(catalog: &Catalog, storage: &StorageManager) -> Result<()> {
    let meta_block = storage.meta_block();
    if !meta_block.is_valid() {
        return Ok(());
    }
    let metadata = storage.metadata();
    let transaction = Transaction::system();
    // The stored index data per table, taken by the index entries that follow
    // (`DataTableInfo::ExtractIndexStorageInfo`).
    let mut index_storage: Vec<(SchemaKey, roastedduck_common::ByteString, Vec<ArtStorageInfo>)> = Vec::new();
    // `CheckpointReader::LoadFromStorage` reads the metadata blocks the free list
    // registered (`EXISTING_BLOCKS`): a catalog pointer to another block is corruption
    // ("Failed to load metadata pointer").
    let mut reader = MetadataReader::new(metadata, meta_block, false)?;
    let mut deserializer =
        StreamDeserializer::new(&mut reader).with_storage_version(storage.block_manager().storage_version());
    deserializer.begin()?;
    let d: &mut dyn Deserializer = &mut deserializer;
    d.on_property_begin(100, "catalog_entries")?;
    let count = d.on_list_begin()?;
    for _ in 0..count {
        d.on_object_begin()?;
        let ty: AstCatalogType = d.read_property(99, "type")?;
        match ty {
            AstCatalogType::SchemaEntry => {
                let info = read_loaded_info(d, ty, "schema", catalog)?;
                catalog.create_schema_committed(&info.schema)?;
            }
            AstCatalogType::TypeEntry | AstCatalogType::MacroEntry | AstCatalogType::TableMacroEntry => {
                let tag = match ty {
                    AstCatalogType::TypeEntry => "type",
                    AstCatalogType::MacroEntry => "macro",
                    _ => "table_macro",
                };
                let info = read_loaded_info(d, ty, tag, catalog)?;
                with_stored_info(info, |info| {
                    catalog.create_entry_committed(&info.schema, entry_from_create_info(catalog, info)?)
                })?;
            }
            AstCatalogType::SequenceEntry => {
                let info = read_loaded_info(d, ty, "sequence", catalog)?;
                let CreateInfoKind::Sequence(sequence) = &info.kind else {
                    return Err(Error::internal("expected a sequence"));
                };
                let sequence_entry = SequenceEntry::new(sequence);
                // `CheckpointReader::ReadSequence`: storage versions before v2.0.0 do not
                // store the value `currval` returns.
                if storage.block_manager().storage_version() < roastedduck_serde::StorageVersion::V2_0_0 {
                    sequence_entry.derive_last_value();
                }
                let mut entry = catalog.new_entry(sequence.name.clone(), EntryKind::Sequence(sequence_entry));
                entry.temporary = info.temporary;
                entry.comment.clone_from(&info.comment);
                catalog.create_entry_committed(&info.schema, entry)?;
            }
            AstCatalogType::TableEntry => {
                let info = read_loaded_info(d, ty, "table", catalog)?;
                with_stored_info(info, |info| -> Result<()> {
                    let table_pointer: MetaBlockPointer =
                        d.read_object_property(101, "table_pointer", deserialize_meta_block_pointer)?;
                    let total_rows: u64 = d.read_property(102, "total_rows")?;
                    // Files of DuckDB versions before v0.10 point to each index's root
                    // (`index_pointers`, with deprecated storage). Decode their allocator
                    // metadata so the buffers can still be loaded lazily.
                    let legacy_pointers =
                        read_block_pointer_list(d, 103, "index_pointers")?.unwrap_or_default();
                    let mut index_versions = std::collections::HashMap::new();
                    let mut stored_indexes = legacy_pointers
                        .into_iter()
                        .filter(roastedduck_storage::checkpoint::pointers::BlockPointer::is_valid)
                        .map(|pointer| {
                            roastedduck_storage::index::art::read_legacy_index_storage(metadata, pointer)
                        })
                        .collect::<Result<Vec<_>>>()?;
                    if d.on_optional_property_begin(104, "index_storage_infos")? {
                        // Modern checkpoints embed the allocator metadata directly.
                        let stored = d.on_list_begin()?;
                        for _ in 0..stored {
                            d.on_object_begin()?;
                            let info = deserialize_index_storage_info(d)?;
                            d.on_object_end()?;
                            // The storage version the index was created with, recorded
                            // since v1.5.0.
                            let version = info
                                .options
                                .get("storage_version")
                                .and_then(roastedduck_types::Value::as_u64);
                            index_versions.insert(info.name.clone(), version);
                            stored_indexes.push(info);
                        }
                        d.on_list_end()?;
                        d.on_optional_property_end(true)?;
                    }
                    // `next_row_id` (v2.0.0): the row id the next append gets. Older storage
                    // versions have no row-id gaps, so it is the row count there.
                    let next_row_id: u64 =
                        d.read_property_with_explicit_default(105, "next_row_id", total_rows)?;
                    if next_row_id < total_rows {
                        return Err(Error::new(
                            roastedduck_common::ErrorKind::DataCorruption,
                            format!(
                                "corrupt database file - next row id {next_row_id} is lower than the total row count \
                             {total_rows}"
                            ),
                        ));
                    }
                    let CreateInfoKind::Table(create) = &info.kind else {
                        return Err(Error::internal("expected a table"));
                    };
                    let mut entry = TableEntry::from_create_info(create);
                    let columns: Vec<StorageColumn> = entry
                        .physical_columns()
                        .map(|(_, _, column)| {
                            StorageColumn::new(column.name.clone(), column.logical_type.clone())
                                .with_compression(column.storage_compression())
                        })
                        .collect();
                    let types: Vec<LogicalType> = columns.iter().map(|c| c.ty.clone()).collect();
                    let data = read_table_data(metadata, table_pointer, &types, total_rows, next_row_id)?;
                    let collection = load_row_groups(storage.io(), metadata, &types, data)?;
                    let table = DataTable::from_collection(
                        Arc::clone(storage.io()),
                        info.schema.clone(),
                        create.table.clone(),
                        columns,
                        collection,
                    );
                    table.info().set_stored_index_versions(index_versions);
                    for (index, constraint) in entry.constraints.iter().enumerate() {
                        match constraint {
                            Constraint::Unique(unique) => {
                                let kind = if unique.is_primary_key {
                                    IndexConstraintType::Primary
                                } else {
                                    IndexConstraintType::Unique
                                };
                                restore_constraint_index(
                                    &table,
                                    kind,
                                    &unique_keys(&entry, unique)?,
                                    index,
                                    &mut stored_indexes,
                                )?;
                            }
                            Constraint::ForeignKey(fk)
                                if matches!(
                                    fk.fk_type,
                                    ForeignKeyType::FkTypeForeignKeyTable
                                        | ForeignKeyType::FkTypeSelfReferenceTable
                                ) =>
                            {
                                let keys: Vec<usize> = fk.fk_keys.iter().map(|k| k.0 as usize).collect();
                                restore_constraint_index(
                                    &table,
                                    IndexConstraintType::Foreign,
                                    &keys,
                                    index,
                                    &mut stored_indexes,
                                )?;
                            }
                            _ => {}
                        }
                    }
                    entry.storage = Some(table);
                    if !stored_indexes.is_empty() {
                        index_storage.push((info.schema.clone(), create.table.clone(), stored_indexes));
                    }
                    let mut catalog_entry = catalog.new_entry(create.table.clone(), EntryKind::Table(entry));
                    catalog_entry.temporary = info.temporary;
                    catalog_entry.comment.clone_from(&info.comment);
                    // `DuckSchemaEntry::CreateTable`, as for a new table: the referenced tables of
                    // the foreign keys are dependencies and get the reference again.
                    let alters = crate::dependencies::foreign_key_alters(
                        catalog.name(),
                        &info.schema,
                        &create.table,
                        &create.constraints,
                        roastedduck_ast::AlterForeignKeyType::AftAdd,
                    );
                    let referenced: Vec<LogicalDependency> = alters
                        .iter()
                        .filter_map(|alter| {
                            let parent = catalog.get_entry(
                                &transaction,
                                CatalogType::Table,
                                &info.schema,
                                &alter.name,
                            )?;
                            Some(LogicalDependency::on_entry(
                                &*catalog.name(),
                                AstCatalogType::TableEntry,
                                info.schema.clone(),
                                parent.name().clone(),
                            ))
                        })
                        .collect();
                    let (stored, manager) =
                        crate::dependencies::created_table_dependencies(&info.dependencies.set, referenced);
                    catalog_entry.logical_dependencies = stored;
                    catalog_entry.dependencies = manager;
                    catalog.create_entry_committed(&info.schema, catalog_entry)?;
                    for alter in &alters {
                        catalog.alter_foreign_key(None, alter, None)?;
                    }
                    Ok(())
                })?;
            }
            // `CheckpointReader::ReadTrigger`: into the set of its table.
            AstCatalogType::TriggerEntry => {
                let mut info = read_loaded_info(d, ty, "trigger", catalog)?;
                info.on_conflict = roastedduck_ast::OnCreateConflict::IgnoreOnConflict;
                with_stored_info(info, |info| catalog.create_trigger_committed(&info.schema, info))?;
            }
            AstCatalogType::ViewEntry => {
                let info = read_loaded_info(d, ty, "view", catalog)?;
                with_stored_info(info, |info| -> Result<()> {
                    let CreateInfoKind::View(view) = &info.kind else {
                        return Err(Error::internal("expected a view"));
                    };
                    let mut entry = catalog.new_entry(
                        view.view_name.clone(),
                        EntryKind::View(
                            ViewEntry {
                                query: (*view.query).clone(),
                                aliases: view.aliases.clone(),
                                types: view.types.clone(),
                                names: view.names.clone(),
                                column_comments: view.column_comments.clone(),
                                sql: info.sql.clone(),
                                depth: roastedduck_ast::StatementDepth::default(),
                                security_type: view.security_type,
                            }
                            .measured(),
                        ),
                    );
                    entry.temporary = info.temporary;
                    entry.logical_dependencies.clone_from(&info.dependencies.set);
                    entry.dependencies =
                        crate::dependencies::manager_dependencies(ty, &info.dependencies.set);
                    entry.comment.clone_from(&info.comment);
                    catalog.create_entry_committed(&info.schema, entry)
                })?;
            }
            AstCatalogType::IndexEntry => {
                let info = read_loaded_info(d, ty, "index", catalog)?;
                with_stored_info(info, |info| -> Result<()> {
                    // Files of DuckDB versions before v0.10 store the index behind a root
                    // block pointer (`ReadIndex`).
                    let root = if d.on_optional_property_begin(101, "root_block_pointer")? {
                        d.on_object_begin()?;
                        let pointer =
                            roastedduck_storage::checkpoint::pointers::BlockPointer::deserialize_fields(d)?;
                        d.on_object_end()?;
                        d.on_optional_property_end(true)?;
                        pointer.is_valid().then_some(pointer)
                    } else {
                        None
                    };
                    let stored = match root {
                        Some(pointer) => UnboundIndexStorage::Disk(
                            roastedduck_storage::index::art::read_legacy_index_storage(metadata, pointer)?,
                        ),
                        None => UnboundIndexStorage::Disk(extract_index_storage(&mut index_storage, info)),
                    };
                    load_index(catalog, &transaction, info, stored)
                })?;
            }
            other => {
                let _ = other;
                return Err(Error::new_bytes(
                    roastedduck_common::ErrorKind::Io,
                    b"corrupt database file - unrecognized catalog type in checkpoint".as_slice(),
                ));
            }
        }
        d.on_object_end()?;
    }
    d.on_list_end()?;
    d.on_property_end()?;
    deserializer.end()?;
    Ok(())
}

/// Reads an optional list of `BlockPointer` objects.
fn read_block_pointer_list(
    deserializer: &mut dyn Deserializer,
    field: u16,
    tag: &'static str,
) -> Result<Option<Vec<roastedduck_storage::checkpoint::pointers::BlockPointer>>> {
    if !deserializer.on_optional_property_begin(field, tag)? {
        return Ok(None);
    }
    let mut result = Vec::new();
    deserializer.read_list(|d, _| {
        d.on_object_begin()?;
        result.push(roastedduck_storage::checkpoint::pointers::BlockPointer::deserialize_fields(d)?);
        d.on_object_end()
    })?;
    deserializer.on_optional_property_end(true)?;
    Ok(Some(result))
}

/// Takes the stored data of index `info` from those read with its table
/// (`DataTableInfo::ExtractIndexStorageInfo`); an index without one gets an empty
/// description.
fn extract_index_storage(
    index_storage: &mut [(SchemaKey, roastedduck_common::ByteString, Vec<ArtStorageInfo>)],
    info: &CreateInfo,
) -> ArtStorageInfo {
    let CreateInfoKind::Index(index) = &info.kind else {
        return ArtStorageInfo::default();
    };
    index_storage
        .iter_mut()
        .filter(|(schema, table, _)| {
            schema.eq_ignore_ascii_case(&info.schema) && table.eq_ignore_ascii_case(&index.table)
        })
        .find_map(|(_, _, stored)| {
            let position = stored.iter().position(|stored| stored.name == index.name)?;
            Some(stored.remove(position))
        })
        .unwrap_or_else(|| ArtStorageInfo {
            name: index.name.clone(),
            ..ArtStorageInfo::default()
        })
}

/// Constraint buffers precede explicit indexes, in constraint order, as in C++.
/// ALTER/rename can preserve names different from the current generated ordinal.
fn restore_constraint_index(
    table: &DataTable,
    kind: IndexConstraintType,
    columns: &[usize],
    index: usize,
    stored: &mut Vec<ArtStorageInfo>,
) -> Result<()> {
    let name = roastedduck_common::byte_format!("{}_{}_{index}", kind.name(), table.name());
    let position = stored
        .iter()
        .position(|info| info.name.eq_ignore_ascii_case(&name))
        .or_else(|| stored.iter().position(|info| info.name.is_empty()))
        .or_else(|| (!stored.is_empty()).then_some(0));
    if let Some(position) = position {
        let info = stored.remove(position);
        if table.restore_constraint_index(kind, columns, index, &info)? {
            return Ok(());
        }
    }
    table.load_constraint_index(kind, columns, index)
}

/// Creates an index entry read from a checkpoint (`CheckpointReader::ReadIndex`).
fn load_index(
    catalog: &Catalog,
    transaction: &Transaction,
    info: &CreateInfo,
    stored: UnboundIndexStorage,
) -> Result<()> {
    let (mut entry, storage) = build_index_entry(catalog, transaction, info, stored)?;
    // `ReadIndex` adds an `UnboundIndex`, which DuckDB binds when a statement uses it.
    storage.indexes().mark_stored(entry.name());
    entry.comment.clone_from(&info.comment);
    catalog.create_entry_committed(&info.schema, entry)
}

/// Adds the index `info` to its table and returns the index's catalog entry and the
/// table. An index over plain columns restores its persisted buffers when available;
/// an index over expressions waits unbound until a connection binds it (`UnboundIndex`), keeping its
/// `stored` data meanwhile.
fn build_index_entry(
    catalog: &Catalog,
    transaction: &Transaction,
    info: &CreateInfo,
    stored: UnboundIndexStorage,
) -> Result<(CatalogEntry, Arc<DataTable>)> {
    // CheckpointReader::ReadIndex normalizes files written before property 209.
    // The catalog entry must retain this default too, including for SQL export.
    let mut normalized = info.clone();
    if let CreateInfoKind::Index(index) = &mut normalized.kind
        && index.index_type_name.is_empty()
    {
        index.index_type_name = "ART".into();
    }
    let info = &normalized;
    let CreateInfoKind::Index(index) = &info.kind else {
        return Err(Error::internal("expected an index"));
    };
    let table_entry = catalog
        .get_entry(transaction, CatalogType::Table, &info.schema, &index.table)
        .ok_or_else(|| {
            Error::new_bytes(
                roastedduck_common::ErrorKind::DataCorruption,
                b"corrupt database file - index entry without table entry".as_slice(),
            )
        })?;
    let EntryKind::Table(table) = &table_entry.kind else {
        return Err(Error::internal("index on a non-table"));
    };
    let storage = table
        .storage
        .clone()
        .ok_or_else(|| Error::internal("index on a table without storage"))?;
    let plain_columns: Option<Vec<usize>> = index
        .parsed_expressions
        .iter()
        .map(|expression| match &expression.kind {
            ParsedExpressionKind::ColumnRef(column) => column
                .column_names
                .last()
                .and_then(|name| table.column(name))
                .and_then(|(logical, _)| table.logical_to_physical(logical)),
            _ => None,
        })
        .collect();
    let constraint = match index.constraint_type {
        AstIndexConstraintType::Unique => IndexConstraintType::Unique,
        AstIndexConstraintType::Primary => IndexConstraintType::Primary,
        AstIndexConstraintType::Foreign => IndexConstraintType::Foreign,
        AstIndexConstraintType::None => IndexConstraintType::None,
    };
    match plain_columns {
        Some(columns)
            if !columns.is_empty()
                && (index.index_type_name.is_empty()
                    || index.index_type_name.eq_ignore_ascii_case("ART")) =>
        {
            let mut art = storage.new_art(&index.name, constraint, &columns)?;
            let restored = match &stored {
                UnboundIndexStorage::Disk(info) => storage.restore_index(&mut art, info)?,
                UnboundIndexStorage::Wal(info, buffers) => {
                    storage.restore_wal_index(&mut art, info, buffers)?
                }
                UnboundIndexStorage::Deprecated => false,
            };
            if !restored {
                storage.build_index(transaction, &mut art, false)?;
            }
            storage.add_index(art)?;
        }
        _ => {
            let column_ids = index
                .column_ids
                .iter()
                .map(|&column| {
                    usize::try_from(column).map_err(|_| Error::serialization("invalid index column"))
                })
                .collect::<Result<Vec<_>>>()?;
            let index_type = if index.index_type_name.is_empty() {
                b"ART".as_slice()
            } else {
                index.index_type_name.as_bytes()
            };
            storage.add_unbound_index(UnboundIndex::new(
                index.name.clone(),
                index_type,
                constraint,
                column_ids,
                Arc::new(info.clone()),
                stored,
            ))?;
        }
    }
    let mut entry = catalog.new_entry(
        index.name.clone(),
        EntryKind::Index(IndexEntry {
            info: (**index).clone(),
            schema: info.schema.clone(),
            storage: Some(Arc::clone(storage.info())),
            sql: info.sql.clone(),
        }),
    );
    entry.temporary = info.temporary;
    entry.logical_dependencies = crate::dependencies::created_index_dependencies(
        &info.dependencies.set,
        LogicalDependency::on_entry(
            &*catalog.name(),
            AstCatalogType::TableEntry,
            info.schema.clone(),
            table_entry.name().clone(),
        ),
    );
    entry.dependencies =
        crate::dependencies::manager_dependencies(AstCatalogType::IndexEntry, &entry.logical_dependencies);
    Ok((entry, storage))
}

/// Recreates the catalog entry but returns its native index staged until commit.
/// The stored tree already includes rows inserted by its creating transaction.
pub fn replay_create_index(
    catalog: &Catalog,
    transaction: &Transaction,
    info: &CreateInfo,
    stored: UnboundIndexStorage,
) -> Result<(Arc<roastedduck_storage::DataTableInfo>, IndexSlot)> {
    let (entry, storage) = build_index_entry(catalog, transaction, info, stored)?;
    let name = entry.name().to_owned();
    let index = storage
        .indexes()
        .take_for_replay(&name)
        .ok_or_else(|| Error::internal("replayed index missing from table"))?;
    catalog.create_entry(
        transaction,
        &info.schema,
        entry,
        OnCreateConflict::ErrorOnConflict,
    )?;
    Ok((Arc::clone(storage.info()), index))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DuckDB's load fails on an index without its table (`CheckpointReader::ReadIndex`),
    /// and its commits never leave one (`VerifyExistence`): a checkpoint refuses to write
    /// one, before it changes the file.
    #[test]
    fn a_checkpoint_refuses_an_index_without_its_table() {
        let dir =
            std::env::temp_dir().join(format!("roastedduck-catalog-orphan-index-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("orphan.db");
        let _ = std::fs::remove_file(&path);
        let buffer =
            roastedduck_buffer::BufferManager::new(roastedduck_buffer::BufferManagerConfig::default())
                .unwrap();
        let storage = Arc::new(
            StorageManager::open(
                path.to_str().unwrap(),
                buffer,
                roastedduck_storage::storage_manager::StorageOptions::default(),
            )
            .unwrap(),
        );
        let catalog = Catalog::new("orphan").unwrap();
        catalog.set_io(Arc::clone(storage.io())).unwrap();
        catalog.set_storage(&storage);
        let info = roastedduck_ast::CreateIndexInfo {
            name: "idx1".into(),
            table: "tbl".into(),
            constraint_type: roastedduck_ast::IndexConstraintType::None,
            parsed_expressions: Vec::new(),
            scan_types: Vec::new(),
            names: Vec::new(),
            column_ids: Vec::new(),
            options: CaseInsensitiveMap::default(),
            index_type_name: "ART".into(),
        };
        let index = catalog.new_entry(
            "idx1",
            EntryKind::Index(crate::IndexEntry {
                info,
                schema: SchemaKey::main(),
                storage: None,
                sql: "CREATE INDEX idx1 ON tbl (i)".into(),
            }),
        );
        catalog.create_entry_committed(&SchemaKey::main(), index).unwrap();
        let size_before = std::fs::metadata(&path).map_or(0, |metadata| metadata.len());
        let mut started = false;
        let mut on_start = |_: MetaBlockPointer, lock: &mut dyn FnMut()| {
            started = true;
            lock();
            Ok(0)
        };
        let error = write_checkpoint(
            &catalog,
            &storage,
            &Transaction::system(),
            &mut on_start,
            false,
            false,
            u64::MAX,
        )
        .unwrap_err();
        assert_eq!(
            error.raw_message(),
            "Checkpoint of index \"idx1\" without its table \"main.tbl\""
        );
        assert_eq!(error.kind(), roastedduck_common::ErrorKind::Internal);
        assert!(!started, "the checkpoint failed before it started");
        assert_eq!(
            std::fs::metadata(&path).map_or(0, |metadata| metadata.len()),
            size_before
        );
    }
}
