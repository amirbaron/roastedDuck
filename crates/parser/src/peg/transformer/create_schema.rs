//! The transform functions of DuckDB's `transform_create_schema.cpp`.

use super::create_table::{create_info, on_create_conflict};
use super::prelude::*;

/// `DEFAULT_SCHEMA`, the schema of a `CreateSchemaInfo()`.
const DEFAULT_SCHEMA: &str = "main";

impl PegTransformer {
    /// `TransformCreateSchemaStmt`: `SCHEMA [IF NOT EXISTS] name`, a dotted path whose leading
    /// parts the binder resolves into a catalog and parent schemas (`Binder::BindCreateSchema`).
    /// `a.b` keeps the 1.5.6 shape (catalog `a`, schema `b`); a longer path is kept whole in
    /// `nested_path`.
    pub(super) fn transform_create_schema_stmt(&mut self, parse_result: &ParseResult) -> Result<CreateInfo> {
        let list = parse_result.list()?;
        let if_not_exists = list.has(1)?;
        let mut path = self.qualified_name_path(list.child(2)?)?;
        let mut info = create_info(
            DEFAULT_SCHEMA,
            CreateInfoKind::Schema(CreateSchemaInfo::default()),
        );
        info.on_conflict = on_create_conflict(if_not_exists);
        if path.len() > 2 {
            info.nested_path = path.iter().map(|part| part.as_str().into()).collect();
        }
        info.schema = path.pop().unwrap_or_default().into();
        if let Some(first) = path.first() {
            info.catalog = first.as_str().into();
        }
        Ok(info)
    }

    /// Every part of a `QualifiedName`, however deep (`QualifiedName::Path`).
    pub(super) fn qualified_name_path(&mut self, parse_result: &ParseResult) -> Result<Vec<String>> {
        let choice = parse_result.list()?.choice(0)?;
        if choice.name == "CatalogReservedSchemaIdentifier" {
            return self.catalog_reserved_schema_identifier_path(choice);
        }
        let name: QualifiedName = self.transform(choice)?;
        Ok(name
            .path()
            .iter()
            .map(|part| String::from_utf8_lossy(part.as_bytes()).into_owned())
            .collect())
    }
}
