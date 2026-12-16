//! DuckDB's `AlterInfo`, the root of the `ALTER` parse data (`parse_info.json`).
//!
//! The struct and its (de)serialization are generated from the 2.0.1 specs
//! (`generated/parse_info.rs`); this module holds what the generated code calls: the
//! entry's `qualified_name` written from its `catalog`, `schema` and `name`, and the names
//! read back from it (`SetQualifiedName` and `finalize_deserialization`). `schema` is a
//! schema key ([`crate::schema_key`]).

use crate::create_info::{qualified_path, split_qualified_path};
use crate::schema_key::{is_nested_schema_key, schema_key_name};
use crate::{AlterInfo, QualifiedName};
use roastedduck_common::ByteString;

impl AlterInfo {
    /// The `qualified_name` of the entry: `catalog.schema.name`, with the schema key
    /// expanded into its path.
    pub(crate) fn qualified_path(&self) -> Vec<ByteString> {
        qualified_path(&self.catalog, &self.schema, &self.name)
    }

    /// Whether the entry's `qualified_name` is longer than `catalog.schema.name` (written
    /// at every storage version).
    pub(crate) fn has_nested_name(&self) -> bool {
        is_nested_schema_key(&self.schema)
    }

    /// `qualified_name.Schema()`: the innermost schema, written before v2.0.0.
    pub(crate) fn legacy_schema(&self) -> ByteString {
        ByteString::from(schema_key_name(&self.schema))
    }
}

/// `SetQualifiedName(catalog, schema, name)` and the `finalize_deserialization` of
/// `AlterInfo::Deserialize`: a stored `qualified_name` names the entry. Returns the
/// catalog, the schema key and the name.
#[allow(clippy::needless_pass_by_value, reason = "the generated finalize_deserialization passes the read values")]
pub(crate) fn qualification(
    catalog: ByteString,
    schema: ByteString,
    name: ByteString,
    qualified_name: QualifiedName,
) -> (ByteString, ByteString, ByteString) {
    if qualified_name.path.is_empty() {
        return (catalog, schema, name);
    }
    split_qualified_path(&qualified_name.path)
}

/// The `column_path` an `ALTER ... COLUMN` writes: only a nested path (a struct field);
/// a plain column is its `column_name`.
pub(crate) fn serialized_column_path(path: &[ByteString]) -> Vec<ByteString> {
    if path.len() > 1 { path.to_vec() } else { Vec::new() }
}
