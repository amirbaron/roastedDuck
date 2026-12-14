//! DuckDB's `AlterInfo`, the root of the `ALTER` parse data (`parse_info.json`).
//!
//! The struct and its (de)serialization are generated from the 2.0.1 specs
//! (`generated/parse_info.rs`); this module holds what the generated code calls: the
//! entry's `qualified_name` written from its `catalog`, `schema` and `name`, and the names
//! read back from it (`SetQualifiedName` and `finalize_deserialization`). An entry of a
//! nested schema keeps its whole path in `nested_path`.

use crate::create_info::{qualified_path, split_qualified_path};
use crate::{AlterInfo, QualifiedName};
use roastedduck_common::ByteString;

impl AlterInfo {
    /// An error for an entry of a nested schema, which cannot be altered yet.
    pub fn reject_nested_schema(&self) -> roastedduck_common::Result<()> {
        if self.nested_path.is_empty() {
            Ok(())
        } else {
            Err(crate::qualified_name::nested_schema_error(&self.nested_path))
        }
    }

    /// The `qualified_name` of the entry: its nested path, else `catalog.schema.name`.
    pub(crate) fn qualified_path(&self) -> Vec<ByteString> {
        if self.nested_path.is_empty() {
            qualified_path(&self.catalog, &self.schema, &self.name)
        } else {
            self.nested_path.clone()
        }
    }
}

/// `SetQualifiedName(catalog, schema, name)` and the `finalize_deserialization` of
/// `AlterInfo::Deserialize`: a stored `qualified_name` names the entry; one longer than
/// `catalog.schema.name` (a nested schema) is kept whole. Returns the catalog, the schema,
/// the name and the nested path.
pub(crate) fn qualification(
    catalog: ByteString,
    schema: ByteString,
    name: ByteString,
    qualified_name: QualifiedName,
) -> (ByteString, ByteString, ByteString, Vec<ByteString>) {
    if qualified_name.path.is_empty() {
        return (catalog, schema, name, Vec::new());
    }
    let (catalog, schema, name) = split_qualified_path(&qualified_name.path);
    let nested_path = if qualified_name.path.len() > 3 {
        qualified_name.path
    } else {
        Vec::new()
    };
    (catalog, schema, name, nested_path)
}

/// The `column_path` an `ALTER ... COLUMN` writes: only a nested path (a struct field);
/// a plain column is its `column_name`.
pub(crate) fn serialized_column_path(path: &[ByteString]) -> Vec<ByteString> {
    if path.len() > 1 { path.to_vec() } else { Vec::new() }
}
