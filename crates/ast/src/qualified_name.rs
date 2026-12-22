//! DuckDB 2.0's `QualifiedName` (`duckdb/parser/qualified_name.hpp`): a name with its
//! qualification as one path, `[catalog, schema..., name]`, so that nested schemas fit.
//! Components are `Identifier`s: compared case-insensitively, written as strings.
//!
//! The catalog, binder and DDL infos name a schema by its [`SchemaKey`];
//! [`QualifiedName::from_parts`] expands a key into the path and
//! [`QualifiedName::schema_key`] joins it back.

use std::hash::{Hash, Hasher};

use roastedduck_common::ByteString;
use roastedduck_serde::{DeserializeObject, Deserializer, Result, SerializeObject, Serializer};

use crate::keyword::sql_identifier_bytes;
use crate::schema_key::SchemaKey;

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
    /// catalog without a schema keeps an empty schema placeholder). A nested schema
    /// stands for its whole path (`FromCatalogSchema`).
    pub fn from_parts(
        catalog: impl Into<ByteString>,
        schema: &SchemaKey,
        name: impl Into<ByteString>,
    ) -> Self {
        let (catalog, name) = (catalog.into(), name.into());
        let mut path = Vec::with_capacity(3);
        if !catalog.is_empty() {
            path.push(catalog);
            if schema.is_empty() {
                path.push(ByteString::new());
            }
        }
        path.extend(schema.path());
        path.push(name);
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
            return Self::from_parts(catalog, &SchemaKey::default(), name);
        }
        if !catalog.is_empty() {
            schema_path.insert(0, catalog);
        }
        Self::from_qualification(schema_path, name)
    }

    /// This path if it is not empty, else `QualifiedName(catalog, schema, name)`: the
    /// deserialization of a `qualified_name` property next to the older
    /// catalog/schema/name properties (`SetQualifiedName` and `finalize_deserialization`).
    /// `schema` is the legacy `schema` property: one schema name.
    #[must_use]
    pub fn or_parts(self, catalog: ByteString, schema: ByteString, name: ByteString) -> Self {
        self.or_key_parts(catalog, &SchemaKey::new(schema), name)
    }

    /// [`QualifiedName::or_parts`] with the schema given by its key.
    #[must_use]
    pub fn or_key_parts(self, catalog: ByteString, schema: &SchemaKey, name: ByteString) -> Self {
        if self.path.is_empty() {
            Self::from_parts(catalog, schema, name)
        } else {
            self
        }
    }

    /// The catalog, schema key and name of this path, or the given ones when it is empty.
    pub fn into_parts_or(
        self,
        catalog: ByteString,
        schema: SchemaKey,
        name: ByteString,
    ) -> (ByteString, SchemaKey, ByteString) {
        if self.path.is_empty() {
            return (catalog, schema, name);
        }
        (self.catalog().clone(), self.schema_key(), self.name().clone())
    }

    /// The key of the schema between the catalog and the name: `Schema()` for a path of
    /// up to three components, the whole schema path of a longer one.
    pub fn schema_key(&self) -> SchemaKey {
        if self.path.len() <= 3 {
            return SchemaKey::new(self.schema());
        }
        SchemaKey::from_path(&self.path[1..self.path.len() - 1])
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
            return Self::from_parts(catalog, &SchemaKey::default(), self.name().clone());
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

    /// `TryParse`: [`Self::parse_components`], refusing empty components.
    pub fn try_parse(input: &[u8]) -> std::result::Result<Self, String> {
        let components = Self::parse_components(input)?;
        if components.is_empty() || components.iter().any(|component| component.is_empty()) {
            return Err(format!(
                "Zero-length identifier in qualified name! (input: {})",
                String::from_utf8_lossy(input)
            ));
        }
        Ok(Self::from_path(components))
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
