//! The transform functions of DuckDB's `transform_drop.cpp`: `DROP ...`; one object at
//! a time.

use super::create_table::{base_table_ref, on_entry_not_found};
use super::prelude::*;

/// A `DropInfo()` of `catalog_type`.
fn drop_info(catalog_type: CatalogType) -> DropInfo {
    DropInfo {
        catalog_type,
        catalog: String::new().into(),
        schema: SchemaKey::default(),
        name: String::new().into(),
        if_not_found: OnEntryNotFound::ThrowException,
        cascade: false,
        allow_drop_internal: false,
        extra_drop_info: None,
        qualified_name: roastedduck_ast::QualifiedName::default(),
    }
}

/// The one entry of `List(entry)`.
fn single_entry<'a>(entries: &'a ParseResult<'a>) -> Result<&'a ParseResult<'a>> {
    let entries = entries.list_elements()?;
    if entries.len() > 1 {
        return Err(Error::not_implemented("Can only drop one object at a time"));
    }
    entries
        .first()
        .copied()
        .ok_or_else(|| Error::internal("DROP without an object"))
}

impl PegTransformer {
    /// `TransformDropStatement`: `DROP entries [CASCADE | RESTRICT]`.
    pub(super) fn transform_drop_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let mut drop_entry: DropInfo = self.transform_child(list, 1)?;
        if let Some(cascade) = self.transform_optional(list, 2)? {
            if drop_entry.catalog_type == CatalogType::SecretEntry {
                return Err(Error::parser("CASCADE and RESTRICT are not supported for DROP SECRET"));
            }
            drop_entry.cascade = cascade;
        }
        Ok(SqlStatement::new(SqlStatementKind::Drop(Box::new(drop_entry))))
    }

    /// `TransformDropEntries`: what is dropped.
    pub(super) fn transform_drop_entries(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        self.transform(parse_result.list()?.choice(0)?)
    }

    /// `TransformDropTable`: `TABLE | VIEW | MATERIALIZED VIEW [IF EXISTS] table`.
    pub(super) fn transform_drop_table(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        let list = parse_result.list()?;
        let catalog_type: CatalogType = self.transform_child(list, 0)?;
        let if_exists = list.has(1)?;
        let base_table_pr = single_entry(list.child(2)?)?;
        let base_table = base_table_ref(self.transform(base_table_pr)?)?;
        let mut info = drop_info(catalog_type);
        info.catalog = base_table.catalog_name().clone();
        info.schema = base_table.schema_name().clone();
        info.name = base_table.table_name().clone();
        info.if_not_found = on_entry_not_found(if_exists);
        Ok(info)
    }

    /// `TransformTableOrView`; `MATERIALIZED VIEW` (`TransformMaterializedViewEntry`) is not
    /// supported.
    pub(super) fn transform_table_or_view(&mut self, parse_result: &ParseResult) -> Result<CatalogType> {
        let choice = parse_result.list()?.choice(0)?;
        if choice.name == "MaterializedViewEntry" {
            return Err(Error::not_implemented("Cannot drop MATERIALIZED VIEW yet"));
        }
        Self::transform_enum(choice)
    }

    /// `TransformDropTableFunction`: `MACRO TABLE [IF EXISTS] name`.
    pub(super) fn transform_drop_table_function(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        let list = parse_result.list()?;
        list.list(0)?;
        let catalog_type: CatalogType = Self::transform_enum(list.child(0)?)?;
        let if_exists = list.has(1)?;
        let table_function: QualifiedName = self.transform(single_entry(list.child(2)?)?)?;
        let mut info = drop_info(catalog_type);
        info.catalog = table_function.catalog;
        info.schema = table_function.schema;
        info.name = table_function.name;
        info.if_not_found = on_entry_not_found(if_exists);
        Ok(info)
    }

    /// `TransformDropFunction`: `MACRO | FUNCTION [IF EXISTS] name`.
    pub(super) fn transform_drop_function(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let function: QualifiedName = self.transform(single_entry(list.child(2)?)?)?;
        let mut info = drop_info(CatalogType::MacroEntry);
        info.catalog = function.catalog;
        info.schema = function.schema;
        info.name = function.name;
        info.if_not_found = on_entry_not_found(if_exists);
        Ok(info)
    }

    /// `TransformDropSchema`: `SCHEMA [IF EXISTS] [catalog.][parents.]schema`. The whole
    /// dotted path is kept (`a`, `a.b` in `catalog` and `name`, `a.b.c` in all three, a
    /// deeper one in `qualified_name` as well): the binder resolves its leading part into a
    /// catalog or a parent schema (`Binder::Bind(DropStatement &)` with `ResolveCatalog`).
    pub(super) fn transform_drop_schema(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let path = self.qualified_name_path(single_entry(list.child(2)?)?)?;
        let mut info = drop_info(CatalogType::SchemaEntry);
        if path.len() > 3 {
            info.qualified_name = roastedduck_ast::QualifiedName {
                path: path.iter().map(|part| part.as_str().into()).collect(),
            };
            info.catalog = path[0].as_str().into();
            info.schema = SchemaKey::new(&path[path.len() - 2]);
            info.name = path[path.len() - 1].as_str().into();
        } else {
            let schema = QualifiedName::from_path(path)?;
            if schema.catalog.is_empty() {
                info.catalog = schema.schema.leaf();
            } else {
                info.catalog = schema.catalog;
                info.schema = schema.schema;
            }
            info.name = schema.name;
        }
        info.if_not_found = on_entry_not_found(if_exists);
        Ok(info)
    }

    /// `TransformQualifiedSchemaName`: `[catalog.]schema`, as the catalog and schema.
    pub(super) fn transform_qualified_schema_name(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<QualifiedName> {
        let list = parse_result.list()?;
        let mut result = QualifiedName::default();
        if let Some(catalog) = self.transform_optional(list, 0)? {
            result.catalog = catalog;
        }
        result.schema = SchemaKey::new(list.identifier(1)?);
        Ok(result)
    }

    /// `TransformDropIndex`: `INDEX [IF EXISTS] name`.
    pub(super) fn transform_drop_index(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let index: QualifiedName = self.transform(single_entry(list.child(2)?)?)?;
        let mut info = drop_info(CatalogType::IndexEntry);
        info.catalog = index.catalog;
        info.schema = index.schema;
        info.name = index.name;
        info.if_not_found = on_entry_not_found(if_exists);
        Ok(info)
    }

    /// `TransformDropSequence`: `SEQUENCE [IF EXISTS] name`.
    pub(super) fn transform_drop_sequence(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let sequence: QualifiedName = self.transform(single_entry(list.child(2)?)?)?;
        let mut info = drop_info(CatalogType::SequenceEntry);
        if sequence.schema.is_empty() {
            info.schema = SchemaKey::new(sequence.catalog);
        } else {
            info.catalog = sequence.catalog;
            info.schema = sequence.schema;
        }
        info.name = sequence.name;
        info.if_not_found = on_entry_not_found(if_exists);
        Ok(info)
    }

    /// `TransformDropCollation`: `COLLATION [IF EXISTS] name` is not supported.
    pub(super) fn transform_drop_collation(&mut self, _parse_result: &ParseResult) -> Result<DropInfo> {
        Err(Error::not_implemented("Cannot drop collation yet"))
    }

    /// `TransformDropType`: `TYPE [IF EXISTS] name`.
    pub(super) fn transform_drop_type(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let ty: QualifiedName = self.transform(single_entry(list.child(2)?)?)?;
        let mut info = drop_info(CatalogType::TypeEntry);
        if ty.schema.is_empty() {
            info.schema = SchemaKey::new(ty.catalog);
        } else {
            info.catalog = ty.catalog;
            info.schema = ty.schema;
        }
        info.name = ty.name;
        info.if_not_found = on_entry_not_found(if_exists);
        Ok(info)
    }

    /// `TransformDropBehavior`: true for `CASCADE`.
    pub(super) fn transform_drop_behavior(&mut self, parse_result: &ParseResult) -> Result<bool> {
        let keyword = parse_result.list()?.choice(0)?.keyword_text()?;
        Ok(keyword.eq_ignore_ascii_case("cascade"))
    }

    /// `TransformDropSecret`: `[TEMPORARY | PERSISTENT] SECRET [IF EXISTS] name [FROM
    /// storage]`.
    pub(super) fn transform_drop_secret(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        let list = parse_result.list()?;
        let mut info = drop_info(CatalogType::SecretEntry);
        let mut extra_drop_info = ExtraDropSecretInfo {
            persist_mode: SecretPersistType::Default,
            secret_storage: String::new().into(),
        };
        if let Some(persist_mode) = self.transform_optional(list, 0)? {
            extra_drop_info.persist_mode = persist_mode;
        }
        let if_exists = list.has(2)?;
        info.if_not_found = on_entry_not_found(if_exists);
        info.name = self.transform_child(list, 3)?;
        if let Some(secret_storage) = self.transform_optional(list, 4)? {
            if extra_drop_info.persist_mode == SecretPersistType::Temporary {
                return Err(Error::parser(
                    "Can not combine TEMPORARY with specifying a storage for drop secret",
                ));
            }
            extra_drop_info.secret_storage = secret_storage;
        }
        info.extra_drop_info = Some(Box::new(ExtraDropInfo::Secret(extra_drop_info)));
        Ok(info)
    }

    /// `TransformDropSecretStorage`: `FROM storage`.
    pub(super) fn transform_drop_secret_storage(&mut self, parse_result: &ParseResult) -> Result<String> {
        Ok(parse_result.list()?.identifier(1)?.to_owned())
    }
}
