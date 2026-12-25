//! The transform functions of DuckDB's `transform_use.cpp`.
//!
//! The use targets are DuckDB's `QualifiedName`s, kept here as their rendering
//! (`QualifiedName::ToString`: every part quoted as needed, joined by dots), which is all
//! `USE` needs; a nested schema path (`USE db.schema.child`) renders whole and the binder
//! reports it as an unknown schema.

use roastedduck_ast::keyword::write_optionally_quoted;

use super::prelude::*;

/// `QualifiedName::ToString` of a path.
fn path_to_string(path: &[String]) -> String {
    path.iter()
        .map(|part| write_optionally_quoted(part))
        .collect::<Vec<_>>()
        .join(".")
}

impl PegTransformer {
    /// `TransformUseStatement`: `USE UseTarget` is `SET schema = 'target'`.
    pub(super) fn transform_use_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let target: String = self.transform_child(parse_result.list()?, 1)?;
        Ok(SqlStatement::new(SqlStatementKind::Set(SetStatement {
            name: "schema".to_owned().into(),
            scope: SetScope::Automatic,
            value: Some(Box::new(ParsedExpression::constant(Value::try_varchar(target.as_bytes())?))),
            from_pragma: false,
        })))
    }

    /// `TransformSchemaNameAsUseTarget` / `TransformCatalogNameAsUseTarget`: `USE name`.
    pub(super) fn transform_name_as_use_target(&mut self, parse_result: &ParseResult) -> Result<String> {
        let name = super::names::name_text(parse_result.list()?.choice(0)?)?;
        Ok(path_to_string(&[name]))
    }

    /// `TransformUseTargetCatalogSchema`: `CatalogName '.' ReservedSchemaName ('.'
    /// Identifier)*`, the path `catalog.schema[.child...]`.
    pub(super) fn transform_use_target_catalog_schema(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<String> {
        let list = parse_result.list()?;
        let mut path = vec![list.identifier(0)?.to_owned(), list.identifier(2)?.to_owned()];
        if let Some(dot_identifiers) = list.optional(3)? {
            for dot_identifier in dot_identifiers.repeat()? {
                path.push(dot_identifier.list()?.identifier(1)?.to_owned());
            }
        }
        Ok(path_to_string(&path))
    }
}
