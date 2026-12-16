//! Schema keys: a schema path held as one value.
//!
//! DuckDB 2.0 schemas nest (`CREATE SCHEMA a.b`): a schema is named by its path from the
//! catalog, outermost first (`SchemaCatalogEntry::GetSchemaPath`). roastedDuck's catalog,
//! binder and storage address the schema of an entry by one value, so a schema path is
//! carried as a [`SchemaKey`]. A key is not a name: it has no `Display` and no byte view
//! that reads as one. [`SchemaKey::leaf`] is the schema's own name, [`SchemaKey::path`] its
//! path, and [`SchemaKey::display`] how DuckDB prints the schema in messages.
//!
//! The parse tree, `CreateInfo`, `AlterInfo`, `DropInfo`, `CatalogEntryInfo` and unbound
//! types keep a key in their `schema`, and write it out as the path DuckDB writes
//! (`QualifiedName::FromCatalogSchema`, `schema_path`) with the innermost schema's name as
//! the legacy `schema` property.

use std::borrow::Cow;

use roastedduck_common::ByteString;
use roastedduck_serde::{DefaultValue, Deserialize, Deserializer};

use crate::identifier::sql_identifier_bytes;

/// The byte between the components of a key, the separator DuckDB's own mangled catalog
/// names use (`MangledEntryName`).
const SEPARATOR: u8 = 0;
/// Escapes the separator and itself inside a component: any name, NUL bytes included,
/// is one component (a name never reads as a path).
const ESCAPE: u8 = 1;
/// The byte after [`ESCAPE`] standing for a NUL byte of the name.
const ESCAPED_NUL: u8 = 2;

/// A schema named by its path from the catalog, outermost first. See the module
/// documentation.
///
/// The components are joined by NUL bytes; inside a component, NUL and `\x01` are escaped
/// (`\x01\x02` and `\x01\x01`). The key of a top-level schema whose name holds neither is
/// its name; two keys are equal when their paths are.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SchemaKey(ByteString);

/// Appends the component `name`, escaped, to `key`.
fn push_component(key: &mut ByteString, name: &[u8]) {
    for &byte in name {
        match byte {
            SEPARATOR => key.push_bytes(&[ESCAPE, ESCAPED_NUL]),
            ESCAPE => key.push_bytes(&[ESCAPE, ESCAPE]),
            _ => key.push(byte),
        }
    }
}

/// The name an escaped component stands for.
fn unescape(component: &[u8]) -> Cow<'_, [u8]> {
    if !component.contains(&ESCAPE) {
        return Cow::Borrowed(component);
    }
    let mut name = Vec::with_capacity(component.len());
    let mut bytes = component.iter();
    while let Some(&byte) = bytes.next() {
        if byte == ESCAPE {
            name.push(if bytes.next() == Some(&ESCAPED_NUL) {
                SEPARATOR
            } else {
                ESCAPE
            });
        } else {
            name.push(byte);
        }
    }
    Cow::Owned(name)
}

impl SchemaKey {
    /// The key of the top-level schema `name`.
    pub fn new(name: impl AsRef<[u8]>) -> Self {
        let mut key = ByteString::new();
        push_component(&mut key, name.as_ref());
        Self(key)
    }

    /// The key of the default schema `main` (`DEFAULT_SCHEMA`).
    pub fn main() -> Self {
        Self(ByteString::from("main"))
    }

    /// The key of the schema path `path` (outermost first).
    pub fn from_path<P: AsRef<[u8]>>(path: &[P]) -> Self {
        let mut key = ByteString::new();
        for (index, component) in path.iter().enumerate() {
            if index > 0 {
                key.push(SEPARATOR);
            }
            push_component(&mut key, component.as_ref());
        }
        Self(key)
    }

    /// The key of the schema `name` inside this one; inside the empty key, the top-level
    /// schema `name`.
    #[must_use]
    pub fn child(&self, name: impl AsRef<[u8]>) -> Self {
        let mut key = self.0.clone();
        if !key.is_empty() {
            key.push(SEPARATOR);
        }
        push_component(&mut key, name.as_ref());
        Self(key)
    }

    /// Whether no schema is named (an unqualified name).
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether the key names a nested schema (a path of more than one schema).
    pub fn is_nested(&self) -> bool {
        self.0.contains(&SEPARATOR)
    }

    fn components(&self) -> impl DoubleEndedIterator<Item = &[u8]> {
        self.0.split(|&byte| byte == SEPARATOR)
    }

    /// The schema path, outermost first (`GetSchemaPath`); empty for the empty key.
    pub fn path(&self) -> Vec<ByteString> {
        if self.is_empty() {
            return Vec::new();
        }
        self.components()
            .map(|component| ByteString::from(unescape(component).as_ref()))
            .collect()
    }

    /// The schema's own name: the last component of its path (`SchemaCatalogEntry::name`,
    /// and `QualifiedName::Schema()` of an entry in it).
    pub fn leaf(&self) -> ByteString {
        let last = self.components().next_back().unwrap_or_default();
        ByteString::from(unescape(last).as_ref())
    }

    /// The first schema of the path: the top-level schema containing this one.
    pub fn root(&self) -> ByteString {
        let first = self.components().next().unwrap_or_default();
        ByteString::from(unescape(first).as_ref())
    }

    /// The key of the schema containing this one, if it is nested (`GetParentSchema`).
    pub fn parent(&self) -> Option<Self> {
        let position = self.0.iter().rposition(|&byte| byte == SEPARATOR)?;
        Some(Self(ByteString::from(&self.0[..position])))
    }

    /// Whether the key names the top-level schema `name`, ignoring ASCII case.
    pub fn is_named(&self, name: impl AsRef<[u8]>) -> bool {
        let name = name.as_ref();
        !self.is_nested() && unescape(&self.0).eq_ignore_ascii_case(name)
    }

    /// Whether both keys name the same schema, ignoring ASCII case (catalog names are case
    /// insensitive).
    pub fn eq_ignore_ascii_case(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(&other.0)
    }

    /// The key with every component in ASCII lowercase.
    #[must_use]
    pub fn to_ascii_lowercase(&self) -> Self {
        Self(self.0.to_ascii_lowercase())
    }

    /// Whether this schema is `ancestor` or nested in it, ignoring ASCII case.
    pub fn is_within(&self, ancestor: &Self) -> bool {
        let (key, ancestor) = (&self.0, &ancestor.0);
        key.len() >= ancestor.len()
            && key[..ancestor.len()].eq_ignore_ascii_case(ancestor)
            && (key.len() == ancestor.len() || key[ancestor.len()] == SEPARATOR)
    }

    /// The schema as DuckDB prints a schema in messages (`GetSchemaName`,
    /// `QualifiedName::FromPath(schema_path).ToString()`): a top-level schema by its name, a
    /// nested one by its path with each component written as an SQL identifier.
    pub fn display(&self) -> ByteString {
        if !self.is_nested() {
            return self.leaf();
        }
        let parts: Vec<ByteString> = self
            .path()
            .iter()
            .map(|component| sql_identifier_bytes(component))
            .collect();
        ByteString::join(&parts, ".")
    }

    /// The path joined by `.` as written, without quoting (the spelling of DuckDB messages
    /// that join a path with `StringUtil::Join(path, ".")`).
    pub fn dotted(&self) -> ByteString {
        ByteString::join(&self.path(), ".")
    }

    /// The key's bytes, for hashing and ordering keys case-insensitively: not a name.
    pub fn encoded(&self) -> &[u8] {
        &self.0
    }
}

/// A serialized `schema` property is a schema name: the key of the top-level schema of
/// that name (the path of a nested one is read from `qualified_name` or `schema_path`).
impl Deserialize for SchemaKey {
    fn deserialize(deserializer: &mut dyn Deserializer) -> roastedduck_serde::Result<Self> {
        ByteString::deserialize(deserializer).map(Self::new)
    }
}

impl DefaultValue for SchemaKey {
    fn is_default(&self) -> bool {
        self.is_empty()
    }

    fn default_value() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_top_level_key_is_the_schema_name() {
        let key = SchemaKey::new("main");
        assert_eq!(key.encoded(), b"main");
        assert!(!key.is_nested());
        assert_eq!(key.leaf(), "main");
        assert_eq!(key.parent(), None);
        assert_eq!(key.display(), "main");
        assert!(key.is_named("MAIN"));
        assert_eq!(SchemaKey::default().path(), Vec::<ByteString>::new());
    }

    #[test]
    fn a_nested_key_keeps_its_path() {
        let key = SchemaKey::from_path(&["a", "b.c", "D"]);
        assert!(key.is_nested());
        assert_eq!(key.path(), ["a", "b.c", "D"]);
        assert_eq!(key.leaf(), "D");
        assert_eq!(key.parent(), Some(SchemaKey::from_path(&["a", "b.c"])));
        assert_eq!(key.root(), "a");
        assert_eq!(SchemaKey::from_path(&["a", "b.c"]).child("D"), key);
        assert_eq!(SchemaKey::default().child("a"), SchemaKey::new("a"));
        assert_eq!(key.display(), "a.\"b.c\".D");
        assert_eq!(key.dotted(), "a.b.c.D");
        assert!(key.is_within(&SchemaKey::new("A")));
        assert!(key.is_within(&SchemaKey::from_path(&["a", "B.C"])));
        assert!(!key.is_within(&SchemaKey::from_path(&["a", "b"])));
        assert!(!SchemaKey::new("ab").is_within(&SchemaKey::new("a")));
        assert!(!key.is_named("a"));
    }

    #[test]
    fn a_name_holding_nul_is_one_component() {
        let forged = SchemaKey::new("a\0b");
        assert!(!forged.is_nested());
        assert_ne!(forged, SchemaKey::from_path(&["a", "b"]));
        assert_eq!(forged.path(), [ByteString::from("a\0b")]);
        assert_eq!(forged.leaf(), "a\0b");
        assert_eq!(forged.parent(), None);
        assert!(forged.is_named("A\0B"));
        let escape = SchemaKey::from_path(&["x\x01", "\x01\x02\0"]);
        assert_eq!(
            escape.path(),
            [ByteString::from("x\x01"), ByteString::from("\x01\x02\0")]
        );
        assert_eq!(escape.leaf(), "\x01\x02\0");
        assert_eq!(escape.parent(), Some(SchemaKey::new("x\x01")));
    }
}
