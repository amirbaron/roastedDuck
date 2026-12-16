//! Logging catalog changes to the write-ahead log (DuckDB's
//! `WALWriteState::WriteCatalogEntry` and the `WriteAheadLog::Write*` methods of catalog
//! entries).

use std::sync::Arc;

use roastedduck_ast::schema_key::{child_schema_key, schema_key_path};
use roastedduck_ast::{AlterInfo, AlterInfoKind, AlterTableInfo, Constraint, CreateInfo, ParseInfo, QualifiedName};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result};
use roastedduck_serde::{SerializeObject, Serializer};
use roastedduck_storage::checkpoint::pointers::serialize_index_storage_info;
use roastedduck_storage::index::art::ArtStorageInfo;
use roastedduck_storage::wal::{
    WalBatch, WalCreateMacro, WalCreateSchema, WalCreateSequence, WalCreateTable, WalCreateTableMacro,
    WalCreateTrigger, WalCreateType, WalCreateView, WalDropIndex, WalDropMacro, WalDropSchema, WalDropSequence,
    WalDropTable, WalDropTableMacro, WalDropTrigger, WalDropType, WalDropView, WalType,
};
use roastedduck_types::Value;

use crate::checkpoint::{
    index_create_info, macro_create_info, sequence_create_info, table_create_info, trigger_create_info,
    type_create_info, view_create_info, write_create_info,
};
use crate::{CatalogEntry, EntryKind};

/// How a catalog change is logged.
#[derive(Debug)]
pub enum WalRecord {
    /// The `CREATE` of the new entry.
    Create,
    /// The `DROP` of this entry.
    Drop(Arc<CatalogEntry>),
    /// The `ALTER` that produced the new entry.
    Alter(Box<AlterInfo>),
    /// Nothing: the tombstone of a rename, or an internal change replay redoes itself
    /// (the referenced side of a foreign key).
    None,
}

/// The options of index storage in the WAL (`GetIndexSerializationOptions`): files of
/// storage version v1.2.0 and up mark their indexes as not using the v1.0.0 layout.
fn index_options(batch: &WalBatch) -> CaseInsensitiveMap<Value> {
    let mut options = CaseInsensitiveMap::default();
    if batch.options().compatibility.storage_version >= roastedduck_serde::StorageVersion::V1_2_0 {
        // `options["v1_0_0_storage"] = false` assigns the bool as an INTEGER (`Value(int32_t)`;
        // `Value(bool)` is explicit), unlike the checkpoint's `emplace`.
        options.insert("v1_0_0_storage".to_owned(), Value::integer(0));
    }
    options
}

/// The index `name` of `table`, serialized for the WAL (`SerializeIndex`): its
/// description and the bytes of its buffers per allocator.
fn serialize_index(
    batch: &WalBatch,
    table: Option<&Arc<roastedduck_storage::DataTableInfo>>,
    name: impl AsRef<[u8]>,
) -> Result<(ArtStorageInfo, Vec<Vec<Vec<u8>>>)> {
    let options = index_options(batch);
    let Some(entry) = table.and_then(|table| table.indexes().find(name.as_ref())) else {
        // The index is already gone from storage: log it empty.
        let info = ArtStorageInfo {
            name: name.as_ref().into(),
            options,
            ..ArtStorageInfo::default()
        };
        return Ok((info, Vec::new()));
    };
    let mut state = entry.lock();
    state
        .index
        .as_art_mut()
        .ok_or_else(|| Error::not_implemented("Persistence of secondary indexes is not supported"))?
        .serialize_to_wal(&options)
}

/// Writes the storage of an index (`index_storage_info` and `index_storage`).
fn write_index_storage(
    serializer: &mut dyn Serializer,
    index: &(ArtStorageInfo, Vec<Vec<Vec<u8>>>),
) -> Result<()> {
    let (info, buffers) = index;
    serializer.write_object_property(102, "index_storage_info", |s| {
        serialize_index_storage_info(s, info)
    })?;
    serializer.write_list_property(103, "index_storage", buffers.len(), |s, allocator| {
        for buffer in &buffers[allocator] {
            s.write_data(buffer);
        }
        Ok(())
    })
}

/// Logs the creation of `entry` in the schema with key `schema` of catalog `catalog` (for a
/// schema: in the schema containing it).
pub(crate) fn write_create(
    batch: &mut WalBatch,
    catalog: impl AsRef<[u8]>,
    schema: impl AsRef<[u8]>,
    entry: &CatalogEntry,
) -> Result<()> {
    let catalog = catalog.as_ref();
    let schema = schema.as_ref();
    if entry.temporary || entry.internal {
        return Ok(());
    }
    let info = |info: CreateInfo| Some(Box::new(info));
    match &entry.kind {
        // `WriteCreateSchema`: the schema's path, parents first (`GetSchemaPath`).
        EntryKind::Schema(_) => {
            let wal_entry = WalCreateSchema {
                schema: entry.name().to_owned(),
                qualified_name: QualifiedName::from_path(schema_key_path(&child_schema_key(schema, entry.name()))),
            };
            batch.entry(WalType::CreateSchema, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::Table(table) => {
            let wal_entry = WalCreateTable {
                table: info(table_create_info(catalog, schema, entry, table)),
            };
            batch.entry(WalType::CreateTable, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::View(view) => {
            let wal_entry = WalCreateView {
                view: info(view_create_info(catalog, schema, entry, view)),
            };
            batch.entry(WalType::CreateView, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::Sequence(sequence) => {
            let wal_entry = WalCreateSequence {
                sequence: info(sequence_create_info(catalog, schema, entry, sequence)),
            };
            batch.entry(WalType::CreateSequence, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::Type(ty) => {
            let wal_entry = WalCreateType {
                info: info(type_create_info(catalog, schema, entry, ty)),
            };
            batch.entry(WalType::CreateType, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::Macro(_) | EntryKind::TableMacro(_) => {
            let create = macro_create_info(catalog, schema, entry)
                .ok_or_else(|| roastedduck_common::Error::internal("expected a macro"))?;
            if matches!(entry.kind, EntryKind::Macro(_)) {
                let wal_entry = WalCreateMacro { info: info(create) };
                batch.entry(WalType::CreateMacro, |s| wal_entry.serialize_fields(s))
            } else {
                let wal_entry = WalCreateTableMacro {
                    table_macro: info(create),
                };
                batch.entry(WalType::CreateTableMacro, |s| wal_entry.serialize_fields(s))
            }
        }
        EntryKind::Index(index) => {
            let info = index_create_info(catalog, entry, index);
            let storage = serialize_index(batch, index.storage.as_ref(), entry.name())?;
            batch.entry(WalType::CreateIndex, |s| {
                write_create_info(s, 101, "index_catalog_entry", &info)?;
                write_index_storage(s, &storage)
            })
        }
        // `WriteCreateTrigger`: the trigger's `GetInfo`.
        EntryKind::Trigger(trigger) => {
            let wal_entry = WalCreateTrigger {
                trigger: info(trigger_create_info(catalog, schema, entry, trigger)),
            };
            batch.entry(WalType::CreateTrigger, |s| wal_entry.serialize_fields(s))
        }
        _ => Ok(()),
    }
}

/// Logs the drop of `entry` from the schema with key `schema` (for a schema: the schema
/// containing it).
pub(crate) fn write_drop(batch: &mut WalBatch, schema: impl AsRef<[u8]>, entry: &CatalogEntry) -> Result<()> {
    let schema = schema.as_ref();
    if entry.temporary || entry.internal {
        return Ok(());
    }
    if matches!(entry.kind, EntryKind::Schema(_)) {
        let wal_entry = WalDropSchema {
            schema: entry.name().to_owned(),
            qualified_name: QualifiedName::from_path(schema_key_path(&child_schema_key(schema, entry.name()))),
        };
        return batch.entry(WalType::DropSchema, |s| wal_entry.serialize_fields(s));
    }
    // `WriteDropTable` and the like: the entry's schema path and its name.
    let qualified_name = QualifiedName::from_qualification(schema_key_path(schema), entry.name().to_owned());
    match &entry.kind {
        EntryKind::Table(_) => {
            let wal_entry = WalDropTable { qualified_name };
            batch.entry(WalType::DropTable, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::View(_) => {
            let wal_entry = WalDropView { qualified_name };
            batch.entry(WalType::DropView, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::Sequence(_) => {
            let wal_entry = WalDropSequence { qualified_name };
            batch.entry(WalType::DropSequence, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::Index(_) => {
            let wal_entry = WalDropIndex { qualified_name };
            batch.entry(WalType::DropIndex, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::Type(_) => {
            let wal_entry = WalDropType { qualified_name };
            batch.entry(WalType::DropType, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::Macro(_) => {
            let wal_entry = WalDropMacro { qualified_name };
            batch.entry(WalType::DropMacro, |s| wal_entry.serialize_fields(s))
        }
        EntryKind::TableMacro(_) => {
            let wal_entry = WalDropTableMacro { qualified_name };
            batch.entry(WalType::DropTableMacro, |s| wal_entry.serialize_fields(s))
        }
        // `WriteDropTrigger`: the trigger's schema path and name, and its table.
        EntryKind::Trigger(_) => {
            let wal_entry = WalDropTrigger {
                table: entry.trigger_table().cloned().unwrap_or_default(),
                qualified_name,
            };
            batch.entry(WalType::DropTrigger, |s| wal_entry.serialize_fields(s))
        }
        _ => Ok(()),
    }
}

/// The name of the index an `ADD PRIMARY KEY` creates (`UniqueConstraint::GetName`).
fn primary_key_index_name(info: &AlterInfo) -> Option<ByteString> {
    let AlterInfoKind::AlterTable(AlterTableInfo::AddConstraint(add)) = &info.kind else {
        return None;
    };
    let Constraint::Unique(unique) = add.constraint.as_ref() else {
        return None;
    };
    if !unique.is_primary_key {
        return None;
    }
    let mut name = roastedduck_common::byte_format!("PRIMARY_{}", info.name);
    for column in &unique.columns {
        name.push(b'_');
        name.push_bytes(column);
    }
    Some(name)
}

/// Logs an `ALTER` (`WriteAlter`); `ADD PRIMARY KEY` also logs the new index of the
/// altered entry `altered`.
pub(crate) fn write_alter(
    batch: &mut WalBatch,
    info: &AlterInfo,
    altered: Option<&CatalogEntry>,
) -> Result<()> {
    let parse_info = ParseInfo::Alter(Box::new(info.clone()));
    let index = match primary_key_index_name(info) {
        Some(name) => {
            let table = altered.and_then(|entry| match &entry.kind {
                EntryKind::Table(table) => table.storage.as_ref().map(|storage| Arc::clone(storage.info())),
                _ => None,
            });
            Some(serialize_index(batch, table.as_ref(), &name)?)
        }
        None => None,
    };
    batch.entry(WalType::AlterInfo, |s| {
        s.on_property_begin(101, "info");
        s.on_nullable_begin(true);
        s.write_object(&parse_info)?;
        s.on_nullable_end();
        s.on_property_end();
        match &index {
            Some(index) => write_index_storage(s, index),
            None => Ok(()),
        }
    })
}
