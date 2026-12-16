//! DuckDB's `CatalogEntryInfo` and `LogicalDependency` (`dependency.json`), and the
//! `unordered_set` a `LogicalDependencyList` keeps them in.
//!
//! Written by hand after DuckDB 2.0.1's generated `serialize_dependency.cpp`: the members
//! keep roastedDuck's `schema`, a schema key holding the whole `schema_path`, and `flags`
//! is the raw `DependencyDependentFlags` value, so the spec's member shapes and its
//! `LogicalDependency` constructor (`?Catalog`) do not apply.
//!
//! A `LogicalDependencyList` is serialized in the iteration order of its libc++
//! `unordered_set` (`LogicalDependencyHashFunction`, `LogicalDependencyEquality`), which
//! depends on the names, the catalog and on every insertion and erasure. [`DependencySet`]
//! replays those operations so that the lists come out in DuckDB's order; a list itself
//! ([`crate::LogicalDependencyList`]) keeps that iteration order.

use crate::schema_key::{schema_key, schema_key_name, schema_key_path};
use crate::{CatalogType, LogicalDependencyList};
use roastedduck_common::ByteString;
use roastedduck_common::hash::{hash_bytes, murmur_hash64};
use roastedduck_common::libcxx::UnorderedOrder;
use roastedduck_serde::{
    DeserializeObject, Deserializer, Result, SerializeObject, Serializer, StorageVersion,
};

/// DuckDB's `CatalogEntryInfo`.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogEntryInfo {
    /// `type` (property 100).
    pub catalog_type: CatalogType,
    /// The schema key ([`crate::schema_key`]) of the schemas containing the entry
    /// (`schema_path`, property 103; its innermost schema is `schema`, property 101, before
    /// v2.0.0): the parents of a schema, so empty for a top-level schema.
    pub schema: ByteString,
    /// `name` (property 102).
    pub name: ByteString,
    /// `table` (property 104, from v2.0.0): the table an entry that is only unique within
    /// its table belongs to (a trigger); empty for every other entry.
    pub table: ByteString,
}

impl SerializeObject for CatalogEntryInfo {
    /// `CatalogEntryInfo::Serialize` of DuckDB 2.0.1.
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        let v2 = serializer.should_serialize(StorageVersion::V2_0_0);
        serializer.write_property(100, "type", &self.catalog_type)?;
        if !v2 {
            serializer.write_property_with_default(101, "schema", &self.legacy_schema())?;
        }
        serializer.write_property_with_default(102, "name", &self.name)?;
        if v2 {
            serializer.write_property_with_default(103, "schema_path", &self.schema_path())?;
            serializer.write_property_with_default(104, "table", &self.table)?;
        }
        Ok(())
    }
}

impl DeserializeObject for CatalogEntryInfo {
    /// `CatalogEntryInfo::Deserialize` of DuckDB 2.0.1, with its `finalize_deserialization`:
    /// an entry stored before v2.0.0 has its one `schema` as its path.
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let catalog_type: CatalogType = deserializer.read_property(100, "type")?;
        let schema: ByteString = deserializer.read_property_with_default(101, "schema")?;
        let name: ByteString = deserializer.read_property_with_default(102, "name")?;
        let schema_path: Vec<ByteString> = deserializer.read_property_with_default(103, "schema_path")?;
        let table: ByteString = deserializer.read_property_with_default(104, "table")?;
        let schema = if !schema_path.is_empty() {
            schema_key(&schema_path)
        } else if catalog_type == CatalogType::SchemaEntry {
            // A schema's `schema` was its own name (`LegacySchema()`); a legacy schema is
            // top-level.
            ByteString::new()
        } else {
            schema
        };
        Ok(Self {
            catalog_type,
            schema,
            name,
            table,
        })
    }
}

roastedduck_serde::impl_object_serde!(CatalogEntryInfo);

impl CatalogEntryInfo {
    /// DuckDB's `schema_path`: the schemas that contain the entry, outermost first (the
    /// parents of a schema, so none for a top-level schema).
    pub fn schema_path(&self) -> Vec<ByteString> {
        schema_key_path(&self.schema)
    }

    /// `LegacySchema()`, the one schema name written before v2.0.0: a schema's own name,
    /// the innermost containing schema's for any other entry.
    pub fn legacy_schema(&self) -> ByteString {
        if self.catalog_type == CatalogType::SchemaEntry {
            self.name.clone()
        } else {
            ByteString::from(schema_key_name(&self.schema))
        }
    }

    /// Whether `other` names the same entry (`LogicalDependencyEquality` without the
    /// catalog: the type, and the name and schema path compared as identifiers).
    pub fn same_entry(&self, other: &Self) -> bool {
        self.catalog_type == other.catalog_type
            && self.name.eq_ignore_ascii_case(&other.name)
            && self.schema.eq_ignore_ascii_case(&other.schema)
    }

    /// Whether `other` is this entry for the dependency manager (`CatalogEntryInfo::
    /// operator==`): [`CatalogEntryInfo::same_entry`] of the same table.
    pub fn same_object(&self, other: &Self) -> bool {
        self.same_entry(other) && self.table.eq_ignore_ascii_case(&other.table)
    }
}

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
    /// `DependencyDependentFlags()`: a dependency that blocks nothing, such as an index's on
    /// its table (`DuckSchemaEntry::CreateIndex`), which is dropped along with the table.
    pub const NO_FLAGS: u8 = 0;
    /// `DependencyDependentFlags().SetBlocking()`, the default `flags`: the dependent
    /// blocks dropping the entry it depends on.
    pub const BLOCKING: u8 = 1;
    /// `SetOwnedBy()`.
    pub const OWNED_BY: u8 = 2;
    /// `SetAlterBlocking()`: the dependent also blocks altering the entry.
    pub const ALTER_BLOCKING: u8 = 4;

    /// `LogicalDependency(CatalogEntry &)` with the default flags: a dependency on the
    /// entry `name` of type `catalog_type` in `schema` of `catalog` (a schema's `schema`
    /// is empty).
    pub fn on_entry(
        catalog: impl Into<ByteString>,
        catalog_type: CatalogType,
        schema: impl Into<ByteString>,
        name: impl Into<ByteString>,
    ) -> Self {
        Self {
            entry: CatalogEntryInfo {
                catalog_type,
                schema: schema.into(),
                name: name.into(),
                table: ByteString::new(),
            },
            catalog: catalog.into(),
            flags: Self::BLOCKING,
        }
    }

    /// `LogicalDependencyHashFunction`: the name, the schema path and the catalog hashed as
    /// C strings (`Hash(const char *)`, case-sensitive) and the catalog type, combined.
    pub fn hash(&self) -> u64 {
        let c_string = |text: &ByteString| {
            let bytes = text.as_bytes();
            hash_bytes(&bytes[..bytes.iter().position(|&byte| byte == 0).unwrap_or(bytes.len())])
        };
        let mut hash = c_string(&self.entry.name);
        for schema in self.entry.schema_path() {
            hash ^= c_string(&schema);
        }
        hash ^= c_string(&self.catalog);
        hash ^ murmur_hash64(u64::from(self.entry.catalog_type as u8))
    }

    /// `LogicalDependencyEquality`: the same entry of the same catalog (names compared as
    /// identifiers, without case); the flags do not count.
    pub fn same_dependency(&self, other: &Self) -> bool {
        self.entry.same_entry(&other.entry) && self.catalog.eq_ignore_ascii_case(&other.catalog)
    }
}

/// A `LogicalDependencyList`'s set (`unordered_set<LogicalDependency,
/// LogicalDependencyHashFunction, LogicalDependencyEquality>`) as libc++ holds it, so that
/// its iteration order, the order DuckDB serializes the list in, follows DuckDB's.
///
/// The set's bucket count follows from its size: DuckDB's sets only grow by insertions
/// (`AddDependency` replaces a known dependency by erasing and inserting it again, which
/// keeps the size), and copies keep the bucket count of their source. So a list's iteration
/// order is all there is to its set ([`DependencySet::from_list`]).
#[derive(Clone, Debug, Default)]
pub struct DependencySet {
    table: UnorderedOrder<LogicalDependency>,
}

impl DependencySet {
    /// The set whose iteration order is `list` (a copy of the set the list was taken from:
    /// libc++ copies a table's node list and its bucket count as they are).
    pub fn from_list(list: &LogicalDependencyList) -> Self {
        Self::from_dependencies(&list.set)
    }

    /// [`DependencySet::from_list`] of a list's dependencies.
    pub fn from_dependencies(dependencies: &[LogicalDependency]) -> Self {
        let bucket_count = UnorderedOrder::<LogicalDependency>::grown_bucket_count(dependencies.len());
        Self {
            table: UnorderedOrder::from_iteration_order(
                dependencies
                    .iter()
                    .map(|dependency| (dependency.hash(), dependency.clone())),
                bucket_count,
            ),
        }
    }

    /// The set a deserializer reads (`ReadProperty<unordered_set>`): every stored
    /// dependency inserted in its stored order, a repeated one ignored.
    pub fn read(dependencies: impl IntoIterator<Item = LogicalDependency>) -> Self {
        let mut set = Self::default();
        for dependency in dependencies {
            set.table
                .insert(dependency.hash(), dependency, LogicalDependency::same_dependency);
        }
        set
    }

    /// `LogicalDependencyList::AddDependency`: inserts `dependency`, or merges its flags
    /// into the known one, which is erased and inserted again (moving it to the front of
    /// its bucket).
    pub fn add(&mut self, mut dependency: LogicalDependency) {
        let hash = dependency.hash();
        if let Some(index) = self
            .table
            .position(hash, &dependency, LogicalDependency::same_dependency)
        {
            let known = self.table.keys()[index].clone();
            dependency.entry = known.entry;
            dependency.catalog = known.catalog;
            dependency.flags |= known.flags;
            self.table
                .remove(hash, &dependency, LogicalDependency::same_dependency);
        }
        self.table
            .insert(hash, dependency, LogicalDependency::same_dependency);
    }

    /// `LogicalDependencyList::Contains`.
    pub fn contains(&self, dependency: &LogicalDependency) -> bool {
        self.table
            .position(dependency.hash(), dependency, LogicalDependency::same_dependency)
            .is_some()
    }

    /// The dependencies in iteration order.
    pub fn to_vec(&self) -> Vec<LogicalDependency> {
        let keys = self.table.keys();
        self.table
            .order()
            .into_iter()
            .map(|index| keys[index].clone())
            .collect()
    }

    /// The list of these dependencies, in iteration order.
    pub fn to_list(&self) -> LogicalDependencyList {
        LogicalDependencyList { set: self.to_vec() }
    }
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
