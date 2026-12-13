//! Qualified names of types and functions and the small keyword-choice rules of DuckDB
//! 2.0.1's grammar (`transform_common.cpp`, `transform_expression.cpp`), where 2.0 split
//! `[catalog.][schema.]name` into one rule per qualification.

use super::common::{simple_type_expression, type_expression};
use super::prelude::*;

/// The text of a name: an identifier, keyword or string, or a rule of one of them.
pub(super) fn name_text(parse_result: &ParseResult) -> Result<String> {
    match &parse_result.kind {
        ParseResultKind::Identifier(text) | ParseResultKind::Keyword(text) => Ok(text.clone()),
        ParseResultKind::String { text, .. } => Ok(text.clone()),
        ParseResultKind::Choice { result, .. } => name_text(result),
        ParseResultKind::List(children) if children.len() == 1 => name_text(&children[0]),
        _ => Err(Error::internal(format!(
            "Expected a name, found {} for rule {}",
            parse_result.result_type().name(),
            parse_result.name
        ))),
    }
}

/// The rule name of the alternative a choice rule matched.
pub(super) fn choice_name(parse_result: &ParseResult) -> Result<&'static str> {
    Ok(parse_result.list()?.choice(0)?.name)
}

impl PegTransformer {
    /// `TransformTypeNameAsQualifiedName`: an unqualified type name.
    pub(super) fn transform_type_name_as_qualified_name(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<QualifiedName> {
        Ok(QualifiedName {
            name: parse_result.list()?.identifier(0)?.to_owned().into(),
            ..QualifiedName::default()
        })
    }

    /// `TransformSchemaReservedTypeName` and friends: `schema.name`.
    pub(super) fn transform_schema_reserved_name(&mut self, parse_result: &ParseResult) -> Result<QualifiedName> {
        let list = parse_result.list()?;
        let schema: String = self.transform_child(list, 0)?;
        QualifiedName::from_path(vec![schema, list.identifier(1)?.to_owned()])
    }

    /// `TransformCatalogReservedSchemaTypeName` and friends: `catalog.schema.name`.
    pub(super) fn transform_catalog_reserved_schema_name(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<QualifiedName> {
        let path = self.transform_catalog_qualified_path(parse_result.list()?)?;
        QualifiedName::from_path(path)
    }

    /// `TransformCharacterSimpleType`: every character type is a VARCHAR.
    pub(super) fn transform_character_simple_type(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let modifiers: Vec<ParsedExpression> = self.transform_optional(parse_result.list()?, 1)?.unwrap_or_default();
        Ok(simple_type_expression("VARCHAR", modifiers))
    }

    /// `TransformQualifiedSimpleType`: a (qualified) type name with its modifiers.
    pub(super) fn transform_qualified_simple_type(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let name: QualifiedName = self.transform_child(list, 0)?;
        let modifiers: Vec<ParsedExpression> = self.transform_optional(list, 1)?.unwrap_or_default();
        Ok(type_expression(name.catalog, name.schema, name.name, modifiers))
    }

    /// `TransformCastOrTryCast`: whether `TRY_CAST`.
    pub(super) fn transform_cast_or_try_cast(&mut self, parse_result: &ParseResult) -> Result<bool> {
        Ok(choice_name(parse_result)? == "TryCastKeyword")
    }

    /// `TransformColLabelIdentifier`, `TransformColIdOrString`'s alternatives and other
    /// rules of one name: the name.
    pub(super) fn transform_single_name(&mut self, parse_result: &ParseResult) -> Result<String> {
        let child = parse_result.list()?.child(0)?;
        match &child.kind {
            ParseResultKind::Identifier(identifier) => Ok(identifier.clone()),
            ParseResultKind::String { text, .. } => Ok(text.clone()),
            _ => self.transform(child),
        }
    }

    /// `TransformIntervalStringParameter`: the string of `INTERVAL '...'`.
    pub(super) fn transform_interval_string_parameter(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let text = parse_result.list()?.child(0)?.string_literal()?.0;
        Ok(crate::build::varchar_constant(text))
    }

    /// `TransformExplainSelectStatement`: a SELECT as an explainable statement.
    pub(super) fn transform_explain_select_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let select: SelectStatement = self.transform_child(parse_result.list()?, 0)?;
        Ok(SqlStatement::new(SqlStatementKind::Select(select)))
    }

    /// `TransformCreateTypeFromType`: `CREATE TYPE t AS type`.
    pub(super) fn transform_create_type_from_type(&mut self, parse_result: &ParseResult) -> Result<LogicalType> {
        self.transform_child(parse_result.list()?, 0)
    }

    /// `TransformTopCheckConstraint`: a table-level `CHECK (...)`.
    pub(super) fn transform_top_check_constraint(&mut self, parse_result: &ParseResult) -> Result<Constraint> {
        self.transform_child(parse_result.list()?, 0)
    }

    /// `TransformResetVariableOrSetting`: what `RESET` resets.
    pub(super) fn transform_reset_variable_or_setting(&mut self, parse_result: &ParseResult) -> Result<SettingInfo> {
        self.transform_child(parse_result.list()?, 0)
    }

    /// `TransformIdentifierWindowFrame`: `OVER name`, a copy of the named window.
    pub(super) fn transform_identifier_window_frame(&mut self, parse_result: &ParseResult) -> Result<WindowExpr> {
        self.get_window_clause(parse_result.list()?.identifier(0)?)
    }

    /// `TransformExtractDatePartArgument`, `TransformExtractIdentifierArgument` and
    /// `TransformExtractStringArgument`: the date part of `EXTRACT`, as a string constant.
    pub(super) fn transform_extract_argument_rule(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let child = parse_result.list()?.child(0)?;
        let text = match parse_result.name {
            "ExtractDatePartArgument" => {
                let date_part: DatePartSpecifier = Self::transform_enum(child.list()?.choice(0)?)?;
                date_part.enum_name().to_owned()
            }
            _ => name_text(child)?,
        };
        Ok(crate::build::varchar_constant(&text))
    }

    /// `TransformDistinctOrAll`: whether `DISTINCT`.
    pub(super) fn transform_distinct_or_all(&mut self, parse_result: &ParseResult) -> Result<bool> {
        Ok(choice_name(parse_result)? == "DistinctKeyword")
    }
}
