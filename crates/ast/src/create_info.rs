//! DuckDB's `CreateInfo`, the root of the `CREATE` parse data (`create_info.json`).
//!
//! The subclasses are generated from the specs; the root is written by hand because its
//! storage version v2.0.0 form (DuckDB 2.0.1's generated `CreateInfo::Serialize`) names
//! the entry with a `qualified_name` path instead of the `catalog` and `schema`
//! properties, which the 1.5.6 specs the generator reads do not describe.

use crate::{
    CatalogType, CreateIndexInfo, CreateMacroInfo, CreateTableInfo, CreateTypeInfo, CreateViewInfo,
    LogicalDependencyList, OnCreateConflict,
};
use roastedduck_common::{ByteString, CaseInsensitiveMap};
use roastedduck_serde::{
    DeserializeObject, Deserializer, Error, Result, SerializeObject, Serializer, StorageVersion,
};
use roastedduck_types::Value;

/// DuckDB's `CreateInfo`: the members shared by all subclasses, with the subclass in `kind`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateInfo {
    /// `catalog` (property 101; the catalog of `qualified_name`, property 111, from v2.0.0).
    pub catalog: ByteString,
    /// `schema` (property 102; the schema of `qualified_name`, property 111, from v2.0.0).
    pub schema: ByteString,
    /// `temporary` (property 103).
    pub temporary: bool,
    /// `internal` (property 104).
    pub internal: bool,
    /// `on_conflict` (property 105).
    pub on_conflict: OnCreateConflict,
    /// `sql` (property 106).
    pub sql: ByteString,
    /// `comment` (property 107).
    pub comment: Value,
    /// `tags` (property 108).
    pub tags: CaseInsensitiveMap<String>,
    /// `dependencies` (property 109).
    pub dependencies: LogicalDependencyList,
    /// `extension_name` (property 110): the extension that created the entry, or empty.
    pub extension_name: ByteString,
    /// The whole `qualified_name` path (property 111) of an entry in a nested schema
    /// (longer than `catalog.schema.name`), empty otherwise; `catalog` and `schema` hold
    /// its `Catalog()` and `Schema()`. Nested schemas are bound in a later milestone (M3).
    pub nested_path: Vec<ByteString>,
    /// The subclass, serialized as `type` (property 100).
    pub kind: CreateInfoKind,
}

impl CreateInfo {
    /// An error for an entry of a nested schema, which cannot be created yet.
    pub fn reject_nested_schema(&self) -> roastedduck_common::Result<()> {
        if !self.nested_path.is_empty() {
            return Err(crate::qualified_name::nested_schema_error(&self.nested_path));
        }
        if let CreateInfoKind::Table(table) = &self.kind {
            for constraint in &table.constraints {
                if let crate::Constraint::ForeignKey(foreign_key) = constraint
                    && foreign_key.referenced_table.path.len() > 3
                {
                    return Err(crate::qualified_name::nested_schema_error(
                        &foreign_key.referenced_table.path,
                    ));
                }
            }
        }
        Ok(())
    }

    /// The `CatalogType` of this object's subclass.
    pub const fn catalog_type(&self) -> CatalogType {
        self.kind.catalog_type()
    }

    /// The name of the entry the subclass creates (`qualified_name.Name()`); a schema
    /// is named by its schema.
    fn entry_name(&self) -> &[u8] {
        match &self.kind {
            CreateInfoKind::Index(index) => &index.name,
            CreateInfoKind::Table(table) => &table.table,
            CreateInfoKind::View(view) => &view.view_name,
            CreateInfoKind::Type(ty) => &ty.name,
            CreateInfoKind::Macro(function) | CreateInfoKind::TableMacro(function) => &function.name,
            CreateInfoKind::Sequence(sequence) => &sequence.name,
            CreateInfoKind::Trigger(trigger) => &trigger.trigger_name,
            CreateInfoKind::Schema(_) | CreateInfoKind::Secret(_) => b"",
        }
    }

    /// The `qualified_name` of the entry: `catalog.schema.name` as the C++
    /// `QualifiedName(catalog, schema, name)` builds it, and for a schema (whose name is
    /// its own schema) `schema` followed by an empty name (`SchemaCatalogEntry::GetInfo`).
    fn qualified_path(&self) -> Vec<ByteString> {
        if !self.nested_path.is_empty() {
            return self.nested_path.clone();
        }
        if matches!(self.kind, CreateInfoKind::Schema(_)) {
            return vec![self.schema.clone(), ByteString::new()];
        }
        qualified_path(&self.catalog, &self.schema, self.entry_name())
    }
}

/// The path of the C++ `QualifiedName(catalog, schema, name)`: the non-empty prefix of
/// `catalog.schema` followed by the name.
pub(crate) fn qualified_path(catalog: &ByteString, schema: &ByteString, name: &[u8]) -> Vec<ByteString> {
    let name = ByteString::from(name);
    if !catalog.is_empty() {
        vec![catalog.clone(), schema.clone(), name]
    } else if !schema.is_empty() {
        vec![schema.clone(), name]
    } else {
        vec![name]
    }
}

/// `QualifiedName::Catalog()`, `Schema()` and `Name()` of a non-empty path; a nested
/// schema path keeps its innermost schema (nested schemas are M3's).
pub(crate) fn split_qualified_path(path: &[ByteString]) -> (ByteString, ByteString, ByteString) {
    let len = path.len();
    let catalog = if len >= 3 {
        path[0].clone()
    } else {
        ByteString::new()
    };
    let schema = if len >= 2 {
        path[len - 2].clone()
    } else {
        ByteString::new()
    };
    (catalog, schema, path.last().cloned().unwrap_or_default())
}

/// The subclasses of [`CreateInfo`], selected by its `CatalogType`.
#[derive(Clone, Debug, PartialEq)]
pub enum CreateInfoKind {
    /// `CreateIndexInfo` (`CatalogType::INDEX_ENTRY`).
    Index(Box<CreateIndexInfo>),
    /// `CreateTableInfo` (`CatalogType::TABLE_ENTRY`).
    Table(Box<CreateTableInfo>),
    /// `CreateSchemaInfo` (`CatalogType::SCHEMA_ENTRY`).
    Schema(crate::CreateSchemaInfo),
    /// `CreateViewInfo` (`CatalogType::VIEW_ENTRY`).
    View(Box<CreateViewInfo>),
    /// `CreateTypeInfo` (`CatalogType::TYPE_ENTRY`).
    Type(CreateTypeInfo),
    /// `CreateMacroInfo` (`CatalogType::MACRO_ENTRY`).
    Macro(CreateMacroInfo),
    /// `CreateMacroInfo` (`CatalogType::TABLE_MACRO_ENTRY`).
    TableMacro(CreateMacroInfo),
    /// `CreateSequenceInfo` (`CatalogType::SEQUENCE_ENTRY`).
    Sequence(Box<CreateSequenceInfo>),
    /// `CreateSecretInfo` (`CatalogType::SECRET_ENTRY`); never serialized.
    Secret(Box<crate::CreateSecretInfo>),
    /// `CreateTriggerInfo` (`CatalogType::TRIGGER_ENTRY`).
    Trigger(Box<crate::CreateTriggerInfo>),
}

impl CreateInfoKind {
    /// The `CatalogType` this subclass is serialized with.
    pub const fn catalog_type(&self) -> CatalogType {
        match self {
            Self::Index(_) => CatalogType::IndexEntry,
            Self::Table(_) => CatalogType::TableEntry,
            Self::Schema(_) => CatalogType::SchemaEntry,
            Self::View(_) => CatalogType::ViewEntry,
            Self::Type(_) => CatalogType::TypeEntry,
            Self::Macro(_) => CatalogType::MacroEntry,
            Self::TableMacro(_) => CatalogType::TableMacroEntry,
            Self::Sequence(_) => CatalogType::SequenceEntry,
            Self::Secret(_) => CatalogType::SecretEntry,
            Self::Trigger(_) => CatalogType::TriggerEntry,
        }
    }

    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        match self {
            Self::Index(value) => value.serialize_fields(serializer),
            Self::Table(value) => value.serialize_fields(serializer),
            Self::View(value) => value.serialize_fields(serializer),
            Self::Type(value) => value.serialize_fields(serializer),
            Self::Macro(value) | Self::TableMacro(value) => value.serialize_fields(serializer),
            Self::Sequence(value) => value.serialize_fields(serializer),
            Self::Schema(value) => value.serialize_fields(serializer),
            Self::Trigger(value) => value.serialize_fields(serializer),
            Self::Secret(_) => Err(Error::serialization("Cannot serialize a CREATE SECRET")),
        }
    }
}

/// `QualifiedName::Serialize`: its path (property 100).
pub(crate) fn write_qualified_name(
    serializer: &mut dyn Serializer,
    field_id: u16,
    tag: &'static str,
    path: &[ByteString],
) -> Result<()> {
    serializer.write_object_property(field_id, tag, |s| {
        s.write_property_with_default(100, "path", &path.to_vec())
    })
}

/// An optional `QualifiedName` property (`ReadPropertyWithExplicitDefault<QualifiedName>`):
/// its path, empty when absent.
pub(crate) fn read_qualified_name(
    deserializer: &mut dyn Deserializer,
    field_id: u16,
    tag: &'static str,
) -> Result<Vec<ByteString>> {
    if !deserializer.on_optional_property_begin(field_id, tag)? {
        return Ok(Vec::new());
    }
    deserializer.on_object_begin()?;
    let path: Vec<ByteString> = deserializer.read_property_with_default(100, "path")?;
    deserializer.on_object_end()?;
    deserializer.on_optional_property_end(true)?;
    Ok(path)
}

impl SerializeObject for CreateInfo {
    /// `CreateInfo::Serialize` of DuckDB 2.0.1.
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        let v2 = serializer.should_serialize(StorageVersion::V2_0_0);
        serializer.write_property(100, "type", &self.kind.catalog_type())?;
        if !v2 {
            serializer.write_property_with_default(101, "catalog", &self.catalog)?;
            serializer.write_property_with_default(102, "schema", &self.schema)?;
        }
        serializer.write_property_with_default(103, "temporary", &self.temporary)?;
        serializer.write_property_with_default(104, "internal", &self.internal)?;
        serializer.write_property(105, "on_conflict", &self.on_conflict)?;
        serializer.write_property_with_default(106, "sql", &self.sql)?;
        serializer.write_optional(107, "comment", self.comment.is_null(), &self.comment)?;
        serializer.write_property_with_explicit_default(
            108,
            "tags",
            &self.tags,
            &CaseInsensitiveMap::default(),
        )?;
        if serializer.should_serialize(StorageVersion::V0_10_3) {
            serializer.write_property_with_explicit_default(
                109,
                "dependencies",
                &self.dependencies,
                &LogicalDependencyList::default(),
            )?;
        }
        serializer.write_property_with_default(110, "extension_name", &self.extension_name)?;
        // A path longer than catalog.schema.name (nested schemas) is written for older
        // versions too.
        if v2 || !self.nested_path.is_empty() {
            write_qualified_name(serializer, 111, "qualified_name", &self.qualified_path())?;
        }
        self.kind.serialize_fields(serializer)
    }
}

impl DeserializeObject for CreateInfo {
    /// `CreateInfo::Deserialize` of DuckDB 2.0.1.
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let catalog_type: CatalogType = deserializer.read_property(100, "type")?;
        let mut catalog: ByteString = deserializer.read_property_with_default(101, "catalog")?;
        let mut schema: ByteString = deserializer.read_property_with_default(102, "schema")?;
        let temporary: bool = deserializer.read_property_with_default(103, "temporary")?;
        let internal: bool = deserializer.read_property_with_default(104, "internal")?;
        let on_conflict: OnCreateConflict = deserializer.read_property(105, "on_conflict")?;
        let sql: ByteString = deserializer.read_property_with_default(106, "sql")?;
        let comment: Value =
            deserializer.read_property_with_explicit_default(107, "comment", Value::default())?;
        let tags: CaseInsensitiveMap<String> =
            deserializer.read_property_with_explicit_default(108, "tags", CaseInsensitiveMap::default())?;
        let dependencies: LogicalDependencyList = deserializer.read_property_with_explicit_default(
            109,
            "dependencies",
            LogicalDependencyList::default(),
        )?;
        let extension_name: ByteString = deserializer.read_property_with_default(110, "extension_name")?;
        let qualified_name = read_qualified_name(deserializer, 111, "qualified_name")?;
        if !qualified_name.is_empty() {
            // The name is the subclass's own property.
            (catalog, schema, _) = split_qualified_path(&qualified_name);
        }
        let nested_path = if qualified_name.len() > 3 {
            qualified_name
        } else {
            Vec::new()
        };
        let kind = match catalog_type {
            CatalogType::IndexEntry => {
                CreateInfoKind::Index(Box::new(CreateIndexInfo::deserialize_fields(deserializer)?))
            }
            CatalogType::TableEntry => {
                CreateInfoKind::Table(Box::new(CreateTableInfo::deserialize_fields(deserializer)?))
            }
            CatalogType::SchemaEntry => {
                CreateInfoKind::Schema(crate::CreateSchemaInfo::deserialize_fields(deserializer)?)
            }
            CatalogType::TriggerEntry => CreateInfoKind::Trigger(Box::new(
                crate::CreateTriggerInfo::deserialize_fields(deserializer)?,
            )),
            CatalogType::ViewEntry => {
                CreateInfoKind::View(Box::new(CreateViewInfo::deserialize_fields(deserializer)?))
            }
            CatalogType::TypeEntry => CreateInfoKind::Type(CreateTypeInfo::deserialize_fields(deserializer)?),
            CatalogType::MacroEntry => {
                CreateInfoKind::Macro(CreateMacroInfo::deserialize_fields(deserializer)?)
            }
            CatalogType::TableMacroEntry => {
                CreateInfoKind::TableMacro(CreateMacroInfo::deserialize_fields(deserializer)?)
            }
            CatalogType::SequenceEntry => {
                CreateInfoKind::Sequence(Box::new(CreateSequenceInfo::deserialize_fields(deserializer)?))
            }
            CatalogType::Invalid
            | CatalogType::PreparedStatement
            | CatalogType::CollationEntry
            | CatalogType::DatabaseEntry
            | CatalogType::CoordinateSystemEntry
            | CatalogType::TableFunctionEntry
            | CatalogType::ScalarFunctionEntry
            | CatalogType::AggregateFunctionEntry
            | CatalogType::PragmaFunctionEntry
            | CatalogType::CopyFunctionEntry
            | CatalogType::DeletedEntry
            | CatalogType::RenamedEntry
            | CatalogType::SecretEntry
            | CatalogType::SecretTypeEntry
            | CatalogType::SecretFunctionEntry
            | CatalogType::DependencyEntry
            | CatalogType::WindowFunctionEntry => {
                return Err(Error::serialization(
                    "Unsupported type for deserialization of CreateInfo!",
                ));
            }
        };
        Ok(Self {
            catalog,
            schema,
            temporary,
            internal,
            on_conflict,
            sql,
            comment,
            tags,
            dependencies,
            extension_name,
            nested_path,
            kind,
        })
    }
}

roastedduck_serde::impl_pointee_serde!(CreateInfo);

/// DuckDB's `CreateSequenceInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct CreateSequenceInfo {
    /// `name` (property 200).
    pub name: ByteString,
    /// `usage_count` (property 201).
    pub usage_count: u64,
    /// `increment` (property 202).
    pub increment: i64,
    /// `min_value` (property 203).
    pub min_value: i64,
    /// `max_value` (property 204).
    pub max_value: i64,
    /// `start_value` (property 205).
    pub start_value: i64,
    /// `cycle` (property 206).
    pub cycle: bool,
    /// `last_value` (property 207, v2.0.0): the value `currval` returns, if any.
    pub last_value: Option<i64>,
}

impl SerializeObject for CreateSequenceInfo {
    /// `CreateSequenceInfo::Serialize` of DuckDB 2.0.1.
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(200, "name", &self.name)?;
        serializer.write_property_with_default(201, "usage_count", &self.usage_count)?;
        serializer.write_property_with_default(202, "increment", &self.increment)?;
        serializer.write_property_with_default(203, "min_value", &self.min_value)?;
        serializer.write_property_with_default(204, "max_value", &self.max_value)?;
        serializer.write_property_with_default(205, "start_value", &self.start_value)?;
        serializer.write_property_with_default(206, "cycle", &self.cycle)?;
        if serializer.should_serialize(StorageVersion::V2_0_0) {
            // An `optional<int64_t>` written with its default (absent).
            serializer.write_optional_with(207, "last_value", self.last_value.is_none(), |s| {
                s.on_nullable_begin(true);
                s.write_i64(self.last_value.unwrap_or_default());
                s.on_nullable_end();
                Ok(())
            })?;
        }
        Ok(())
    }
}

impl DeserializeObject for CreateSequenceInfo {
    /// `CreateSequenceInfo::Deserialize` of DuckDB 2.0.1.
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let name: ByteString = deserializer.read_property_with_default(200, "name")?;
        let usage_count: u64 = deserializer.read_property_with_default(201, "usage_count")?;
        let increment: i64 = deserializer.read_property_with_default(202, "increment")?;
        let min_value: i64 = deserializer.read_property_with_default(203, "min_value")?;
        let max_value: i64 = deserializer.read_property_with_default(204, "max_value")?;
        let start_value: i64 = deserializer.read_property_with_default(205, "start_value")?;
        let cycle: bool = deserializer.read_property_with_default(206, "cycle")?;
        let mut last_value = None;
        if deserializer.on_optional_property_begin(207, "last_value")? {
            if deserializer.on_nullable_begin()? {
                last_value = Some(deserializer.read_i64()?);
            }
            deserializer.on_nullable_end()?;
            deserializer.on_optional_property_end(true)?;
        }
        Ok(Self {
            name,
            usage_count,
            increment,
            min_value,
            max_value,
            start_value,
            cycle,
            last_value,
        })
    }
}
