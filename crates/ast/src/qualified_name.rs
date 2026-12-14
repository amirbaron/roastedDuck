//! DuckDB 2.0's `QualifiedName` (`duckdb/parser/qualified_name.hpp`): a name with its
//! qualification as one path, `[catalog, schema..., name]`, so that nested schemas fit.
//! Components are `Identifier`s: compared case-insensitively, written as strings.

use std::hash::{Hash, Hasher};

use roastedduck_common::ByteString;
use roastedduck_serde::{DeserializeObject, Deserializer, Result, SerializeObject, Serializer};

use crate::keyword::sql_identifier_bytes;

/// The error for an entry of a nested schema (a path longer than `catalog.schema.name`):
/// nested schemas are bound in a later milestone (M3). A schema's own qualified name ends
/// in an empty name (`SchemaCatalogEntry::GetInfo`), which the message leaves out.
pub fn nested_schema_error(path: &[ByteString]) -> roastedduck_common::Error {
    let path = match path.split_last() {
        Some((name, schemas)) if name.is_empty() => schemas,
        _ => path,
    };
    let parts: Vec<String> = path
        .iter()
        .map(|part| String::from_utf8_lossy(part.as_bytes()).into_owned())
        .collect();
    roastedduck_common::Error::not_implemented(format!(
        "Nested schemas are not supported yet: \"{}\"",
        parts.join(".")
    ))
}

#[cfg(test)]
mod nested_schema_error_tests {
    use super::*;

    #[test]
    fn a_schema_path_is_named_without_its_empty_name() {
        let message = |path: &[&str]| {
            let path: Vec<ByteString> = path.iter().map(|part| ByteString::from(*part)).collect();
            nested_schema_error(&path).raw_message().into_owned()
        };
        assert_eq!(
            message(&["db", "a", "b", ""]),
            "Nested schemas are not supported yet: \"db.a.b\""
        );
        assert_eq!(
            message(&["db", "a", "b", "t"]),
            "Nested schemas are not supported yet: \"db.a.b.t\""
        );
        assert_eq!(
            message(&["a", "b"]),
            "Nested schemas are not supported yet: \"a.b\""
        );
    }
}

/// The default schema, hidden by [`QualifiedNameToStringMode::HideDefaultSchema`].
const DEFAULT_SCHEMA: &[u8] = b"main";

/// How [`QualifiedName::to_sql`] renders the qualification (`QualifiedNameToStringMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QualifiedNameToStringMode {
    /// Every non-empty component.
    Default,
    /// Omit the schema when it is the only qualification and the default schema.
    HideDefaultSchema,
}

/// A catalog entry's name with its qualification (`QualifiedName`).
///
/// The name is the last component; a catalog is only present when the path has at least
/// three components (`[catalog, schema, name]`), and the schema part may be a nested
/// chain (`[catalog, s1, s2, name]`).
#[derive(Clone, Debug, Default, Eq)]
pub struct QualifiedName {
    /// The full path, ending with the name.
    pub path: Vec<ByteString>,
}

static EMPTY: ByteString = ByteString::new();

impl QualifiedName {
    /// An unqualified name.
    pub fn new(name: impl Into<ByteString>) -> Self {
        Self {
            path: vec![name.into()],
        }
    }

    /// `QualifiedName(catalog, schema, name)`: the catalog and schema when given (a
    /// catalog without a schema keeps an empty schema placeholder).
    pub fn from_parts(
        catalog: impl Into<ByteString>,
        schema: impl Into<ByteString>,
        name: impl Into<ByteString>,
    ) -> Self {
        let (catalog, schema, name) = (catalog.into(), schema.into(), name.into());
        let path = if !catalog.is_empty() {
            vec![catalog, schema, name]
        } else if !schema.is_empty() {
            vec![schema, name]
        } else {
            vec![name]
        };
        Self { path }
    }

    /// `QualifiedName(schema_path, name)`: an explicit qualification followed by the name.
    pub fn from_qualification(mut qualification: Vec<ByteString>, name: impl Into<ByteString>) -> Self {
        qualification.push(name.into());
        Self { path: qualification }
    }

    /// `QualifiedName::FromPath`: a complete path, including its name.
    pub const fn from_path(path: Vec<ByteString>) -> Self {
        Self { path }
    }

    /// `FromCatalogSchema`: an explicit catalog in front of a schema path.
    pub fn from_catalog_schema(
        catalog: impl Into<ByteString>,
        mut schema_path: Vec<ByteString>,
        name: impl Into<ByteString>,
    ) -> Self {
        let catalog = catalog.into();
        if schema_path.is_empty() {
            return Self::from_parts(catalog, ByteString::new(), name);
        }
        if !catalog.is_empty() {
            schema_path.insert(0, catalog);
        }
        Self::from_qualification(schema_path, name)
    }

    /// This path if it is not empty, else `QualifiedName(catalog, schema, name)`: the
    /// deserialization of a `qualified_name` property next to the older
    /// catalog/schema/name properties (`SetQualifiedName` and `finalize_deserialization`).
    #[must_use]
    pub fn or_parts(self, catalog: ByteString, schema: ByteString, name: ByteString) -> Self {
        if self.path.is_empty() {
            Self::from_parts(catalog, schema, name)
        } else {
            self
        }
    }

    /// The catalog, schema and name of this path, or the given ones when it is empty.
    pub fn into_parts_or(
        self,
        catalog: ByteString,
        schema: ByteString,
        name: ByteString,
    ) -> (ByteString, ByteString, ByteString) {
        if self.path.is_empty() {
            return (catalog, schema, name);
        }
        (self.catalog().clone(), self.schema().clone(), self.name().clone())
    }

    /// `Catalog()`: the first component of a fully qualified path, else empty.
    pub fn catalog(&self) -> &ByteString {
        if self.path.len() >= 3 {
            &self.path[0]
        } else {
            &EMPTY
        }
    }

    /// `Schema()`: the component before the name, else empty.
    pub fn schema(&self) -> &ByteString {
        if self.path.len() >= 2 {
            &self.path[self.path.len() - 2]
        } else {
            &EMPTY
        }
    }

    /// `Name()`: the last component.
    pub fn name(&self) -> &ByteString {
        self.path.last().unwrap_or(&EMPTY)
    }

    /// `SchemaPath()`: the non-empty components between the catalog and the name.
    pub fn schema_path(&self) -> Vec<ByteString> {
        let start = usize::from(self.path.len() >= 3);
        let end = self.path.len().saturating_sub(1);
        self.path[start.min(end)..end]
            .iter()
            .filter(|component| !component.is_empty())
            .cloned()
            .collect()
    }

    /// `Parent()`: the qualification as a name of its own.
    #[must_use]
    pub fn parent(&self) -> Self {
        let mut result = self.clone();
        result.path.pop();
        result
    }

    /// `WithName`: the same qualification with another name.
    #[must_use]
    pub fn with_name(&self, name: impl Into<ByteString>) -> Self {
        let mut qualification = self.path.clone();
        qualification.pop();
        Self::from_qualification(qualification, name)
    }

    /// `StripCatalog`: drops the catalog component (and an empty schema placeholder).
    pub fn strip_catalog(&mut self) {
        if self.path.len() < 3 {
            return;
        }
        self.path.remove(0);
        if self.path.len() >= 2 && self.path[0].is_empty() {
            self.path.remove(0);
        }
    }

    /// `WithCatalog`: this name qualified with another catalog (empty: none).
    #[must_use]
    pub fn with_catalog(&self, catalog: impl Into<ByteString>) -> Self {
        let catalog = catalog.into();
        if catalog.is_empty() {
            let mut result = self.clone();
            result.strip_catalog();
            return result;
        }
        if self.path.len() < 2 {
            return Self::from_parts(catalog, ByteString::new(), self.name().clone());
        }
        let start = usize::from(self.path.len() >= 3);
        let mut qualification = vec![catalog];
        qualification.extend(self.path[start..self.path.len() - 1].iter().cloned());
        Self::from_qualification(qualification, self.name().clone())
    }

    /// `QualificationToString`: every component before the name, each followed by `.`.
    pub fn qualification_to_sql(&self, mode: QualifiedNameToStringMode) -> ByteString {
        let mut result = Vec::new();
        let len = self.path.len();
        for (i, component) in self.path.iter().enumerate().take(len.saturating_sub(1)) {
            if component.is_empty() {
                continue;
            }
            if mode == QualifiedNameToStringMode::HideDefaultSchema
                && result.is_empty()
                && i + 2 == len
                && component.eq_ignore_ascii_case(DEFAULT_SCHEMA)
            {
                continue;
            }
            result.extend_from_slice(sql_identifier_bytes(component).as_bytes());
            result.push(b'.');
        }
        ByteString::from(result)
    }

    /// `ToString`: the qualification and the (quoted when needed) name.
    pub fn to_sql(&self, mode: QualifiedNameToStringMode) -> ByteString {
        if self.path.is_empty() {
            return ByteString::new();
        }
        let mut result = self.qualification_to_sql(mode).into_bytes();
        result.extend_from_slice(sql_identifier_bytes(self.name()).as_bytes());
        ByteString::from(result)
    }

    /// `ParseComponents`: the components of `a."b.c".d`. Only whole components can be
    /// double-quoted (doubled quotes collapse); everything but `.` and `"` is accepted
    /// unquoted.
    pub fn parse_components(input: &[u8]) -> std::result::Result<Vec<ByteString>, String> {
        let text = String::from_utf8_lossy(input);
        let mut result = Vec::new();
        let mut idx = 0;
        while idx < input.len() {
            let mut entry = Vec::new();
            if input[idx] == b'"' {
                idx += 1;
                let mut closed = false;
                while idx < input.len() {
                    if input[idx] == b'"' {
                        if input.get(idx + 1) == Some(&b'"') {
                            entry.push(b'"');
                            idx += 2;
                            continue;
                        }
                        idx += 1;
                        closed = true;
                        break;
                    }
                    entry.push(input[idx]);
                    idx += 1;
                }
                if !closed {
                    return Err(format!("Unterminated quote in qualified name! (input: {text})"));
                }
                if entry.is_empty() {
                    return Err(format!(
                        "Zero-length delimited identifier in qualified name! (input: {text})"
                    ));
                }
                if idx < input.len() && input[idx] != b'.' {
                    return Err(format!(
                        "Unexpected character after a quoted identifier in a qualified name! (input: {text})"
                    ));
                }
            } else {
                while idx < input.len() && input[idx] != b'.' {
                    if input[idx] == b'"' {
                        return Err(format!(
                            "Unexpected quote in the middle of a qualified name component! (input: {text})"
                        ));
                    }
                    entry.push(input[idx]);
                    idx += 1;
                }
            }
            result.push(ByteString::from(entry));
            if idx < input.len() {
                idx += 1;
            }
        }
        Ok(result)
    }
}

impl PartialEq for QualifiedName {
    /// Components compare case-insensitively (`Identifier`).
    fn eq(&self, other: &Self) -> bool {
        self.path.len() == other.path.len()
            && self
                .path
                .iter()
                .zip(&other.path)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
    }
}

impl Hash for QualifiedName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.path.len().hash(state);
        for component in &self.path {
            component.as_bytes().to_ascii_lowercase().hash(state);
        }
    }
}

impl SerializeObject for QualifiedName {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property_with_default(100, "path", &self.path)
    }
}

impl DeserializeObject for QualifiedName {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        Ok(Self {
            path: deserializer.read_property_with_default(100, "path")?,
        })
    }
}

roastedduck_serde::impl_object_serde!(QualifiedName);
