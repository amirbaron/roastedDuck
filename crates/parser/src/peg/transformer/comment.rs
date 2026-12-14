//! The transform functions of DuckDB's `transform_comment.cpp`: `COMMENT ON ... IS ...`.

use super::prelude::*;

impl PegTransformer {
    /// `TransformCommentStringLiteralIdentifier`: a quoted name as a one-part path.
    pub(super) fn transform_comment_string_literal_identifier(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<Vec<String>> {
        Ok(vec![self.transform_child(parse_result.list()?, 0)?])
    }

    /// `TransformCommentStatement`: `COMMENT ON type name IS value`; on a column the last
    /// part of the name is the column.
    pub(super) fn transform_comment_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let comment_on_type: CatalogType = self.transform_child(list, 2)?;
        let mut dotted_identifier: Vec<String> = self.transform_child(list, 3)?;
        let comment_value: Value = self.transform_child(list, 5)?;
        let info = match comment_on_type {
            // A column.
            CatalogType::Invalid => {
                let column_name = dotted_identifier
                    .pop()
                    .ok_or_else(|| Error::internal("COMMENT ON COLUMN without a name"))?;
                if dotted_identifier.is_empty() {
                    return Err(Error::parser(byte_format!(
                        "Invalid column reference: {}",
                        roastedduck_ast::keyword::sql_identifier_bytes(column_name.as_bytes())
                    )));
                }
                let qualified_name = QualifiedName::from_parts(dotted_identifier)?;
                AlterInfo {
                    catalog: qualified_name.catalog,
                    schema: qualified_name.schema,
                    name: qualified_name.name,
                    if_not_found: OnEntryNotFound::ThrowException,
                    allow_internal: false,
                    kind: AlterInfoKind::SetColumnComment(Box::new(SetColumnCommentInfo {
                        catalog_entry_type: CatalogType::Invalid,
                        comment_value,
                        column_name: column_name.into(),
                    })),
                    nested_path: Vec::new(),
                }
            }
            CatalogType::DatabaseEntry => {
                return Err(Error::not_implemented(
                    "Adding comments to databases is not implemented",
                ));
            }
            CatalogType::SchemaEntry => {
                return Err(Error::not_implemented(
                    "Adding comments to schemas is not implemented",
                ));
            }
            entry_catalog_type => {
                let qualified_name = QualifiedName::from_parts(dotted_identifier)?;
                AlterInfo {
                    catalog: qualified_name.catalog,
                    schema: qualified_name.schema,
                    name: qualified_name.name,
                    if_not_found: OnEntryNotFound::ThrowException,
                    allow_internal: false,
                    kind: AlterInfoKind::SetComment(SetCommentInfo {
                        entry_catalog_type,
                        comment_value,
                    }),
                    nested_path: Vec::new(),
                }
            }
        };
        Ok(SqlStatement::new(SqlStatementKind::Alter(Box::new(info))))
    }

    /// `TransformCommentOnType`: what is commented on; `COLUMN` is `INVALID`.
    pub(super) fn transform_comment_on_type(&mut self, parse_result: &ParseResult) -> Result<CatalogType> {
        Self::transform_enum(parse_result.list()?.choice(0)?)
    }

    /// `CommentValue <- NullLiteral / StringLiteralValue`: `NULL`, or a string
    /// (`TransformStringLiteralValue`).
    pub(super) fn transform_comment_value(&mut self, parse_result: &ParseResult) -> Result<Value> {
        let choice = parse_result.list()?.choice(0)?;
        match choice.result_type() {
            ParseResultType::String => Ok(Value::varchar(choice.string_literal()?.0)),
            _ if choice.name == "StringLiteralValue" => {
                let text: String = self.transform_child(choice.list()?, 0)?;
                Ok(Value::varchar(text))
            }
            _ => Ok(Value::default()),
        }
    }
}
