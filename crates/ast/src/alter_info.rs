//! DuckDB's `AlterInfo`, the root of the `ALTER` parse data (`parse_info.json`).
//!
//! The subclasses are generated from the specs; the root is written by hand because its
//! storage version v2.0.0 form (DuckDB 2.0.1's generated `AlterInfo::Serialize`) adds the
//! entry's `qualified_name` path, which the 1.5.6 specs the generator reads do not
//! describe.

use crate::create_info::{qualified_path, read_qualified_name, split_qualified_path, write_qualified_name};
use crate::{
    AlterDatabaseInfo, AlterSchemaInfo, AlterTableInfo, AlterType, AlterViewInfo, ChangeOwnershipInfo,
    OnEntryNotFound, SetColumnCommentInfo, SetCommentInfo,
};
use roastedduck_common::ByteString;
use roastedduck_serde::{
    DeserializeObject, Deserializer, Error, Result, SerializeObject, Serializer, StorageVersion,
};

/// DuckDB's `AlterInfo`: the members shared by all subclasses, with the subclass in `kind`.
#[derive(Clone, Debug, PartialEq)]
pub struct AlterInfo {
    /// `catalog` (property 201).
    pub catalog: ByteString,
    /// `schema` (property 202).
    pub schema: ByteString,
    /// `name` (property 203).
    pub name: ByteString,
    /// `if_not_found` (property 204).
    pub if_not_found: OnEntryNotFound,
    /// `allow_internal` (property 205).
    pub allow_internal: bool,
    /// The whole `qualified_name` path (property 206) of an entry in a nested schema
    /// (longer than `catalog.schema.name`), empty otherwise. Nested schemas are bound in a
    /// later milestone (M3).
    pub nested_path: Vec<ByteString>,
    /// The subclass, serialized as `type` (property 200).
    pub kind: AlterInfoKind,
}

impl AlterInfo {
    /// An error for an entry of a nested schema, which cannot be altered yet.
    pub fn reject_nested_schema(&self) -> roastedduck_common::Result<()> {
        if self.nested_path.is_empty() {
            Ok(())
        } else {
            Err(crate::qualified_name::nested_schema_error(&self.nested_path))
        }
    }

    /// The `AlterType` of this object's subclass.
    pub const fn alter_type(&self) -> AlterType {
        self.kind.alter_type()
    }
}

/// The subclasses of [`AlterInfo`], selected by its `AlterType`.
#[derive(Clone, Debug, PartialEq)]
pub enum AlterInfoKind {
    /// `AlterTableInfo` (`AlterType::ALTER_TABLE`).
    AlterTable(AlterTableInfo),
    /// `SetCommentInfo` (`AlterType::SET_COMMENT`).
    SetComment(SetCommentInfo),
    /// `ChangeOwnershipInfo` (`AlterType::CHANGE_OWNERSHIP`).
    ChangeOwnership(ChangeOwnershipInfo),
    /// `SetColumnCommentInfo` (`AlterType::SET_COLUMN_COMMENT`).
    SetColumnComment(Box<SetColumnCommentInfo>),
    /// `AlterViewInfo` (`AlterType::ALTER_VIEW`).
    AlterView(AlterViewInfo),
    /// `AlterDatabaseInfo` (`AlterType::ALTER_DATABASE`).
    AlterDatabase(AlterDatabaseInfo),
    /// `AlterSchemaInfo` (`AlterType::ALTER_SCHEMA`).
    AlterSchema(AlterSchemaInfo),
}

impl AlterInfoKind {
    /// The `AlterType` this subclass is serialized with.
    pub const fn alter_type(&self) -> AlterType {
        match self {
            Self::AlterTable(_) => AlterType::AlterTable,
            Self::SetComment(_) => AlterType::SetComment,
            Self::ChangeOwnership(_) => AlterType::ChangeOwnership,
            Self::SetColumnComment(_) => AlterType::SetColumnComment,
            Self::AlterView(_) => AlterType::AlterView,
            Self::AlterDatabase(_) => AlterType::AlterDatabase,
            Self::AlterSchema(_) => AlterType::AlterSchema,
        }
    }

    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        match self {
            Self::AlterTable(value) => value.serialize_fields(serializer),
            Self::SetComment(value) => value.serialize_fields(serializer),
            Self::ChangeOwnership(value) => value.serialize_fields(serializer),
            Self::SetColumnComment(value) => value.serialize_fields(serializer),
            Self::AlterView(value) => value.serialize_fields(serializer),
            Self::AlterDatabase(value) => value.serialize_fields(serializer),
            Self::AlterSchema(value) => value.serialize_fields(serializer),
        }
    }
}

impl SerializeObject for AlterInfo {
    /// `AlterInfo::Serialize` of DuckDB 2.0.1.
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property(200, "type", &self.kind.alter_type())?;
        serializer.write_property_with_default(201, "catalog", &self.catalog)?;
        serializer.write_property_with_default(202, "schema", &self.schema)?;
        serializer.write_property_with_default(203, "name", &self.name)?;
        serializer.write_property(204, "if_not_found", &self.if_not_found)?;
        serializer.write_property_with_default(205, "allow_internal", &self.allow_internal)?;
        // A path longer than catalog.schema.name (nested schemas) is written for older
        // versions too.
        if !self.nested_path.is_empty() {
            write_qualified_name(serializer, 206, "qualified_name", &self.nested_path)?;
        } else if serializer.should_serialize(StorageVersion::V2_0_0) {
            let path = qualified_path(&self.catalog, &self.schema, &self.name);
            write_qualified_name(serializer, 206, "qualified_name", &path)?;
        }
        self.kind.serialize_fields(serializer)
    }
}

impl DeserializeObject for AlterInfo {
    /// `AlterInfo::Deserialize` of DuckDB 2.0.1.
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let alter_type: AlterType = deserializer.read_property(200, "type")?;
        let mut catalog: ByteString = deserializer.read_property_with_default(201, "catalog")?;
        let mut schema: ByteString = deserializer.read_property_with_default(202, "schema")?;
        let mut name: ByteString = deserializer.read_property_with_default(203, "name")?;
        let if_not_found: OnEntryNotFound = deserializer.read_property(204, "if_not_found")?;
        let allow_internal: bool = deserializer.read_property_with_default(205, "allow_internal")?;
        let qualified_name = read_qualified_name(deserializer, 206, "qualified_name")?;
        if !qualified_name.is_empty() {
            (catalog, schema, name) = split_qualified_path(&qualified_name);
        }
        let nested_path = if qualified_name.len() > 3 {
            qualified_name
        } else {
            Vec::new()
        };
        let kind = match alter_type {
            AlterType::AlterTable => {
                AlterInfoKind::AlterTable(AlterTableInfo::deserialize_fields(deserializer)?)
            }
            AlterType::SetComment => {
                AlterInfoKind::SetComment(SetCommentInfo::deserialize_fields(deserializer)?)
            }
            AlterType::ChangeOwnership => {
                AlterInfoKind::ChangeOwnership(ChangeOwnershipInfo::deserialize_fields(deserializer)?)
            }
            AlterType::SetColumnComment => AlterInfoKind::SetColumnComment(Box::new(
                SetColumnCommentInfo::deserialize_fields(deserializer)?,
            )),
            AlterType::AlterView => {
                AlterInfoKind::AlterView(AlterViewInfo::deserialize_fields(deserializer)?)
            }
            AlterType::AlterDatabase => {
                AlterInfoKind::AlterDatabase(AlterDatabaseInfo::deserialize_fields(deserializer)?)
            }
            AlterType::AlterSchema => {
                AlterInfoKind::AlterSchema(AlterSchemaInfo::deserialize_fields(deserializer)?)
            }
            AlterType::Invalid
            | AlterType::AlterSequence
            | AlterType::AlterScalarFunction
            | AlterType::AlterTableFunction => {
                return Err(Error::serialization(
                    "Unsupported type for deserialization of AlterInfo!",
                ));
            }
        };
        Ok(Self {
            catalog,
            schema,
            name,
            if_not_found,
            allow_internal,
            nested_path,
            kind,
        })
    }
}

/// The `column_path` an `ALTER ... COLUMN` writes: only a nested path (a struct field);
/// a plain column is its `column_name`.
pub(crate) fn serialized_column_path(path: &[ByteString]) -> Vec<ByteString> {
    if path.len() > 1 { path.to_vec() } else { Vec::new() }
}
