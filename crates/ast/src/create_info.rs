//! DuckDB's `CreateInfo`, the root of the `CREATE` parse data (`create_info.json`).
//!
//! The struct and its (de)serialization are generated from the 2.0.1 specs
//! (`generated/create_info.rs`); this module holds what the generated code calls: the
//! entry's `qualified_name` written from its `catalog`, `schema` and name, and the
//! qualification read back from it (`SetQualification` and `finalize_deserialization`).
//! The members stay 1.5.6's `catalog`/`schema` (and the subclass's name), which binder and
//! catalog use; `schema` is a schema key ([`crate::schema_key`]), so an entry of a nested
//! schema keeps its whole schema path there.

use crate::schema_key::{is_nested_schema_key, schema_key_name};
use crate::{CreateInfo, CreateInfoKind, QualifiedName};
use roastedduck_common::ByteString;

impl CreateInfo {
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
    /// `QualifiedName::FromCatalogSchema(catalog, schema_path, name)` builds it. A schema
    /// (whose name is its own schema) ends in an empty name: `[schema, ""]` for a stored
    /// top-level one (`SchemaCatalogEntry::GetInfo`, which has no catalog), `[catalog,
    /// parents..., schema, ""]` for a nested one or one written with its catalog.
    pub(crate) fn qualified_path(&self) -> Vec<ByteString> {
        qualified_path(&self.catalog, &self.schema, self.entry_name())
    }

    /// Whether the entry's `qualified_name` is longer than `catalog.schema.name`, which
    /// is written at every storage version (the serialize condition of `qualified_name`).
    pub(crate) fn has_nested_name(&self) -> bool {
        is_nested_schema_key(&self.schema)
    }

    /// `qualified_name.Schema()`: the innermost schema, the one `schema` property written
    /// before v2.0.0.
    pub(crate) fn legacy_schema(&self) -> ByteString {
        ByteString::from(schema_key_name(&self.schema))
    }
}

/// The path of the C++ `QualifiedName(catalog, schema, name)`: the non-empty prefix of
/// `catalog.schema` followed by the name, with a schema key expanded into its path.
pub(crate) fn qualified_path(catalog: &ByteString, schema: &ByteString, name: &[u8]) -> Vec<ByteString> {
    QualifiedName::from_parts(catalog.clone(), schema.clone(), ByteString::from(name)).path
}

/// `QualifiedName::Catalog()`, the schema key and `Name()` of a non-empty path.
pub(crate) fn split_qualified_path(path: &[ByteString]) -> (ByteString, ByteString, ByteString) {
    QualifiedName::from_path(path.to_vec()).into_parts_or(ByteString::new(), ByteString::new(), ByteString::new())
}

/// `SetQualification(catalog, schema)` and the `finalize_deserialization` of
/// `CreateInfo::Deserialize`: a stored `qualified_name` names the entry. Returns the
/// catalog and the schema key.
#[allow(clippy::needless_pass_by_value, reason = "the generated finalize_deserialization passes the read values")]
pub(crate) fn qualification(
    catalog: ByteString,
    schema: ByteString,
    qualified_name: QualifiedName,
) -> (ByteString, ByteString) {
    if qualified_name.path.is_empty() {
        return (catalog, schema);
    }
    // The name is the subclass's own property.
    let (catalog, schema, _) = split_qualified_path(&qualified_name.path);
    (catalog, schema)
}
