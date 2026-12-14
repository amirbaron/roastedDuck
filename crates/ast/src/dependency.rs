//! DuckDB's `CatalogEntryInfo` and `LogicalDependency` (`dependency.json`).
//!
//! Written by hand after DuckDB 2.0.1's generated `serialize_dependency.cpp`: the members
//! keep roastedDuck's flat `schema` with a nested `schema_path` beside it (nested schemas
//! are M3's), and `flags` is the raw `DependencyDependentFlags` value, so the spec's member
//! shapes and its `LogicalDependency` constructor (`?Catalog`) do not apply.

use crate::CatalogType;
use roastedduck_common::ByteString;
use roastedduck_serde::{
    DeserializeObject, Deserializer, Result, SerializeObject, Serializer, StorageVersion,
};

/// DuckDB's `CatalogEntryInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogEntryInfo {
    /// `type` (property 100).
    pub catalog_type: CatalogType,
    /// `schema` (property 101; the last element of `schema_path`, property 103, from
    /// v2.0.0).
    pub schema: ByteString,
    /// `name` (property 102).
    pub name: ByteString,
    /// The whole `schema_path` (property 103) of an entry in a nested schema (`schema` is
    /// its last element), or of a nested schema; empty otherwise. Nested schemas are bound
    /// in a later milestone (M3).
    pub nested_schema_path: Vec<ByteString>,
}

impl SerializeObject for CatalogEntryInfo {
    /// `CatalogEntryInfo::Serialize` of DuckDB 2.0.1.
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        let v2 = serializer.should_serialize(StorageVersion::V2_0_0);
        serializer.write_property(100, "type", &self.catalog_type)?;
        if !v2 {
            serializer.write_property_with_default(101, "schema", &self.schema)?;
        }
        serializer.write_property_with_default(102, "name", &self.name)?;
        if v2 {
            // A schema is not inside one, unless it is nested.
            let schema_path = if !self.nested_schema_path.is_empty() {
                self.nested_schema_path.clone()
            } else if self.schema.is_empty() || self.catalog_type == CatalogType::SchemaEntry {
                Vec::new()
            } else {
                vec![self.schema.clone()]
            };
            serializer.write_property_with_default(103, "schema_path", &schema_path)?;
            // `table` (104): the table of a table-level entry (a trigger); roastedduck
            // has none.
        }
        Ok(())
    }
}

impl DeserializeObject for CatalogEntryInfo {
    /// `CatalogEntryInfo::Deserialize` of DuckDB 2.0.1.
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let catalog_type: CatalogType = deserializer.read_property(100, "type")?;
        let mut schema: ByteString = deserializer.read_property_with_default(101, "schema")?;
        let name: ByteString = deserializer.read_property_with_default(102, "name")?;
        let schema_path: Vec<ByteString> = deserializer.read_property_with_default(103, "schema_path")?;
        // TODO(M3): the table of a dependency on a trigger.
        let _table: ByteString = deserializer.read_property_with_default(104, "table")?;
        // A nested schema path keeps its innermost schema (nested schemas are M3's).
        if let Some(last) = schema_path.last() {
            schema.clone_from(last);
        }
        let nested_schema_path = if schema_path.len() > 1 || catalog_type == CatalogType::SchemaEntry {
            schema_path
        } else {
            Vec::new()
        };
        Ok(Self {
            catalog_type,
            schema,
            name,
            nested_schema_path,
        })
    }
}

roastedduck_serde::impl_object_serde!(CatalogEntryInfo);

/// DuckDB's `LogicalDependency`.
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalDependency {
    /// `entry` (property 100).
    pub entry: CatalogEntryInfo,
    /// `catalog` (property 101).
    pub catalog: ByteString,
    /// `flags` (property 102, from v2.0.0): the raw `DependencyDependentFlags`.
    pub flags: u8,
}

impl LogicalDependency {
    /// `DependencyDependentFlags().SetBlocking()`, the default `flags`: the dependent
    /// blocks dropping the entry it depends on. DuckDB 2.0.1 records an index's
    /// dependency on its table with no flags (`DuckSchemaEntry::CreateIndex`).
    pub const BLOCKING: u8 = 1;
}

impl SerializeObject for LogicalDependency {
    /// `LogicalDependency::Serialize` of DuckDB 2.0.1.
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property(100, "entry", &self.entry)?;
        serializer.write_property_with_default(101, "catalog", &self.catalog)?;
        if serializer.should_serialize(StorageVersion::V2_0_0) {
            // `DependencyDependentFlags::Serialize`.
            serializer.write_optional_with(102, "flags", self.flags == Self::BLOCKING, |s| {
                s.write_object_with(|s| s.write_property_with_default(100, "value", &self.flags))
            })?;
        }
        Ok(())
    }
}

impl DeserializeObject for LogicalDependency {
    /// `LogicalDependency::Deserialize` of DuckDB 2.0.1.
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let entry: CatalogEntryInfo = deserializer.read_property(100, "entry")?;
        let catalog: ByteString = deserializer.read_property_with_default(101, "catalog")?;
        let mut flags = Self::BLOCKING;
        if deserializer.on_optional_property_begin(102, "flags")? {
            // `DependencyDependentFlags::Deserialize`.
            // TODO(M3): act on the flags (non-blocking, owned-by and alter-blocking
            // dependencies): roastedduck's dependency checks treat every one alike.
            deserializer.on_object_begin()?;
            flags = deserializer.read_property_with_default(100, "value")?;
            deserializer.on_object_end()?;
            deserializer.on_optional_property_end(true)?;
        }
        Ok(Self {
            entry,
            catalog,
            flags,
        })
    }
}

roastedduck_serde::impl_object_serde!(LogicalDependency);
