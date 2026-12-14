//! DuckDB's `CreateInfo`, the root of the `CREATE` parse data (`create_info.json`).
//!
//! The struct and its (de)serialization are generated from the 2.0.1 specs
//! (`generated/create_info.rs`); this module holds what the generated code calls: the
//! entry's `qualified_name` written from its `catalog`, `schema` and name, and the
//! qualification read back from it (`SetQualification` and `finalize_deserialization`).
//! The members stay 1.5.6's `catalog`/`schema` (and the subclass's name), which binder and
//! catalog use; an entry of a nested schema keeps its whole path in `nested_path`.

use crate::{CreateInfo, CreateInfoKind, QualifiedName};
use roastedduck_common::ByteString;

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
    pub(crate) fn qualified_path(&self) -> Vec<ByteString> {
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

/// `SetQualification(catalog, schema)` and the `finalize_deserialization` of
/// `CreateInfo::Deserialize`: a stored `qualified_name` names the entry; one longer than
/// `catalog.schema.name` (a nested schema) is kept whole. Returns the catalog, the schema
/// and the nested path.
pub(crate) fn qualification(
    catalog: ByteString,
    schema: ByteString,
    qualified_name: QualifiedName,
) -> (ByteString, ByteString, Vec<ByteString>) {
    if qualified_name.path.is_empty() {
        return (catalog, schema, Vec::new());
    }
    // The name is the subclass's own property.
    let (catalog, schema, _) = split_qualified_path(&qualified_name.path);
    let nested_path = if qualified_name.path.len() > 3 {
        qualified_name.path
    } else {
        Vec::new()
    };
    (catalog, schema, nested_path)
}
