//! The transform functions of DuckDB's `transform_create_schema.cpp`.

use super::create_table::{create_info, on_create_conflict};
use super::prelude::*;

/// `DEFAULT_SCHEMA`, the schema of a `CreateSchemaInfo()`.
const DEFAULT_SCHEMA: &str = "main";

impl PegTransformer {
    /// `TransformCreateSchemaStmt`: `SCHEMA [IF NOT EXISTS] name`, a dotted path whose leading
    /// parts the binder resolves into a catalog and parent schemas (`Binder::BindCreateSchema`).
    /// `a.b` keeps the 1.5.6 shape (catalog `a`, schema `b`); a longer path keeps its first
    /// part as the catalog and the rest as the schema key (`[catalog, path..., ""]`).
    pub(super) fn transform_create_schema_stmt(&mut self, parse_result: &ParseResult) -> Result<CreateInfo> {
        let list = parse_result.list()?;
        let if_not_exists = list.has(1)?;
        let mut path = self.qualified_name_path(list.child(2)?)?;
        let mut info = create_info(
            SchemaKey::new(DEFAULT_SCHEMA),
            CreateInfoKind::Schema(CreateSchemaInfo {options:self.transform_optional(list,3)?.unwrap_or_default()}),
        );
        info.on_conflict = on_create_conflict(if_not_exists);
        if path.len() > 1 {
            info.catalog = path.remove(0).into();
        }
        let schema: Vec<ByteString> = path.into_iter().map(ByteString::from).collect();
        info.schema = roastedduck_ast::SchemaKey::from_path(&schema);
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
