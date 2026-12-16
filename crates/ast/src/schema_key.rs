//! Schema keys: a schema path held as one name.
//!
//! DuckDB 2.0 schemas nest (`CREATE SCHEMA a.b`): a schema is named by its path from the
//! catalog, outermost first (`SchemaCatalogEntry::GetSchemaPath`). roastedDuck's catalog,
//! binder and storage name the schema of an entry by one string, so a schema path is
//! carried as its *schema key*: the components joined by NUL bytes, the separator DuckDB's
//! own mangled catalog names use (`MangledEntryName`: `Type\0Schema\0...\0Name`), which no
//! identifier contains. The key of a top-level schema is its name, so everything that
//! names top-level schemas is unchanged; a nested schema's key holds its parents first.
//!
//! The parse tree, `CreateInfo`, `AlterInfo`, `DropInfo` and `CatalogEntryInfo` keep a
//! schema key in their `schema`, and write it out as the path DuckDB writes
//! (`QualifiedName::FromCatalogSchema`, `schema_path`).

use roastedduck_common::ByteString;

use crate::keyword::sql_identifier_bytes;

/// The byte between the components of a schema key.
pub const SCHEMA_KEY_SEPARATOR: u8 = 0;

/// The key of the schema path `path` (outermost first).
pub fn schema_key(path: &[ByteString]) -> ByteString {
    let mut key = ByteString::new();
    for (index, component) in path.iter().enumerate() {
        if index > 0 {
            key.push(SCHEMA_KEY_SEPARATOR);
        }
        key.push_bytes(component);
    }
    key
}

/// The key of the schema `name` inside the schema `parent` (an empty parent: a top-level
/// schema).
pub fn child_schema_key(parent: &[u8], name: &[u8]) -> ByteString {
    let mut key = ByteString::from(parent);
    if !parent.is_empty() {
        key.push(SCHEMA_KEY_SEPARATOR);
    }
    key.push_bytes(name);
    key
}

/// The schema path of `key`, outermost first (`GetSchemaPath`); empty for an empty key.
pub fn schema_key_path(key: &[u8]) -> Vec<ByteString> {
    if key.is_empty() {
        return Vec::new();
    }
    if !is_nested_schema_key(key) {
        return vec![ByteString::from(key)];
    }
    key.split(|&byte| byte == SCHEMA_KEY_SEPARATOR)
        .map(ByteString::from)
        .collect()
}

/// Whether `key` names a nested schema (a path of more than one schema). Schema names are
/// never empty, so a key with an empty component is one name that holds a NUL byte (the
/// 1.5.6 oracle has such names).
pub fn is_nested_schema_key(key: &[u8]) -> bool {
    key.contains(&SCHEMA_KEY_SEPARATOR) && key.split(|&byte| byte == SCHEMA_KEY_SEPARATOR).all(|part| !part.is_empty())
}

/// The schema's own name: the last component of its path (`SchemaCatalogEntry::name`,
/// and `QualifiedName::Schema()` of an entry in it).
pub fn schema_key_name(key: &[u8]) -> &[u8] {
    if !is_nested_schema_key(key) {
        return key;
    }
    match key.iter().rposition(|&byte| byte == SCHEMA_KEY_SEPARATOR) {
        Some(position) => &key[position + 1..],
        None => key,
    }
}

/// The key of the schema containing the schema `key`, if it is nested
/// (`GetParentSchema`).
pub fn schema_key_parent(key: &[u8]) -> Option<&[u8]> {
    if !is_nested_schema_key(key) {
        return None;
    }
    key.iter()
        .rposition(|&byte| byte == SCHEMA_KEY_SEPARATOR)
        .map(|position| &key[..position])
}

/// The first schema of the path of `key`: the top-level schema containing it.
pub fn schema_key_root(key: &[u8]) -> &[u8] {
    if !is_nested_schema_key(key) {
        return key;
    }
    match key.iter().position(|&byte| byte == SCHEMA_KEY_SEPARATOR) {
        Some(position) => &key[..position],
        None => key,
    }
}

/// Whether the schema `key` is the schema `ancestor` or nested in it.
pub fn schema_key_within(key: &[u8], ancestor: &[u8]) -> bool {
    if !is_nested_schema_key(key) {
        return key.eq_ignore_ascii_case(ancestor);
    }
    key.len() >= ancestor.len()
        && key[..ancestor.len()].eq_ignore_ascii_case(ancestor)
        && (key.len() == ancestor.len() || key[ancestor.len()] == SCHEMA_KEY_SEPARATOR)
}

/// The schema `key` as DuckDB prints a schema in messages (`GetSchemaName`,
/// `QualifiedName::FromPath(schema_path).ToString()`): a top-level schema by its name, a
/// nested one by its path with each component written as an SQL identifier.
pub fn schema_key_display(key: &[u8]) -> ByteString {
    if !is_nested_schema_key(key) {
        return ByteString::from(key);
    }
    let parts: Vec<ByteString> = schema_key_path(key)
        .iter()
        .map(|component| sql_identifier_bytes(component))
        .collect();
    ByteString::join(&parts, ".")
}

/// The schema `key` with its components joined by `.` as written, without quoting (the
/// spelling of DuckDB messages that join a path with `StringUtil::Join(path, ".")`).
pub fn schema_key_dotted(key: &[u8]) -> ByteString {
    ByteString::join(&schema_key_path(key), ".")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(parts: &[&str]) -> Vec<ByteString> {
        parts.iter().map(|part| ByteString::from(*part)).collect()
    }

    #[test]
    fn a_top_level_key_is_the_schema_name() {
        let key = schema_key(&path(&["main"]));
        assert_eq!(key, "main");
        assert!(!is_nested_schema_key(&key));
        assert_eq!(schema_key_name(&key), b"main");
        assert_eq!(schema_key_parent(&key), None);
        assert_eq!(schema_key_display(&key), "main");
    }

    #[test]
    fn a_nested_key_keeps_its_path() {
        let key = schema_key(&path(&["a", "b.c", "D"]));
        assert!(is_nested_schema_key(&key));
        assert_eq!(schema_key_path(&key), path(&["a", "b.c", "D"]));
        assert_eq!(schema_key_name(&key), b"D");
        assert_eq!(schema_key_parent(&key), Some(&b"a\0b.c"[..]));
        assert_eq!(schema_key_root(&key), b"a");
        assert_eq!(child_schema_key(b"a\0b.c", b"D"), key);
        assert_eq!(child_schema_key(b"", b"a"), "a");
        assert_eq!(schema_key_display(&key), "a.\"b.c\".D");
        assert_eq!(schema_key_dotted(&key), "a.b.c.D");
        assert!(schema_key_within(&key, b"A"));
        assert!(schema_key_within(&key, b"a\0B.C"));
        assert!(!schema_key_within(&key, b"a\0b"));
        assert!(!schema_key_within(b"ab", b"a"));
    }
}
