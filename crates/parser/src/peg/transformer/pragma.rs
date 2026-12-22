//! The transform functions of DuckDB's `transform_pragma.cpp`.

use super::prelude::*;

/// A `PRAGMA` parameter: an unqualified column is its name and a qualified one its
/// text, as string constants.
fn pragma_parameter(parameter: ParsedExpression) -> Result<ParsedExpression> {
    if parameter.expression_type == ExpressionType::ColumnRef
        && let ParsedExpressionKind::ColumnRef(colref) = &parameter.kind
    {
        let text = if colref.column_names.len() > 1 {
            byte_format!("{parameter}")
        } else {
            colref.column_names.last().cloned().unwrap_or_default()
        };
        return Ok(ParsedExpression::constant(Value::try_varchar(&text)?));
    }
    Ok(parameter)
}

/// `PragmaStatement()`: a `PRAGMA` without parameters.
fn pragma_info(name: String) -> PragmaInfo {
    PragmaInfo {
        name: name.into(),
        parameters: Vec::new(),
        named_parameters: CaseInsensitiveMap::default(),
    }
}

impl PegTransformer {
    /// `TransformPragmaStatement`: `PRAGMA (PragmaAssign / PragmaFunction)`.
    pub(super) fn transform_pragma_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        self.transform(parse_result.list()?.list(1)?.choice(0)?)
    }

    /// `TransformPragmaAssign`: `SettingName '=' VariableList` is a `SET`, except for
    /// SQLite's `PRAGMA table_info = 't'`, which is a call.
    pub(super) fn transform_pragma_assign(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let mut info = pragma_info(list.identifier(0)?.to_owned());
        let value_list: Vec<ParsedExpression> = self.transform_child(list, 2)?;
        let Ok([expr]) = <[ParsedExpression; 1]>::try_from(value_list) else {
            return Err(Error::parser(
                "PRAGMA statement with assignment should contain exactly one parameter",
            ));
        };
        info.parameters.push(pragma_parameter(expr)?);
        // SQLite does not distinguish between "PRAGMA table_info='integers'" and
        // "PRAGMA table_info('integers')": pragmas matching the SQLite ones are calls.
        if info.name.eq_ignore_ascii_case("table_info") {
            return Ok(SqlStatement::new(SqlStatementKind::Pragma(Box::new(info))));
        }
        let value = info.parameters.pop().map(Box::new);
        Ok(SqlStatement::new(SqlStatementKind::Set(SetStatement {
            name: info.name,
            scope: SetScope::Automatic,
            value,
            from_pragma: true,
        })))
    }

    /// `TransformPragmaFunction`: `PragmaName PragmaParameters?`.
    pub(super) fn transform_pragma_function(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let mut info = pragma_info(list.identifier(0)?.to_owned());
        if let Some(parameters) = list.optional(1)? {
            let parameters: Vec<ParsedExpression> = self.transform(parameters)?;
            let mut named_parameters: crate::hash_order::CiHashMap<ParsedExpression, ByteString> =
                crate::hash_order::CiHashMap::new_with_keys();
            for parameter in parameters {
                // `name = value` is a named parameter
                if parameter.expression_type == ExpressionType::CompareEqual
                    && let ParsedExpressionKind::Comparison(comparison) = parameter.kind
                {
                    let ParsedExpressionKind::ColumnRef(column_ref) = &comparison.left.kind else {
                        return Err(Error::parser("Named parameter requires a column reference on the LHS"));
                    };
                    let name = column_ref.column_names.last().cloned().unwrap_or_default();
                    named_parameters.insert(name, *comparison.right);
                    continue;
                }
                info.parameters.push(pragma_parameter(parameter)?);
            }
            info.named_parameters = named_parameters.into_ordered().into_iter().collect();
        }
        Ok(SqlStatement::new(SqlStatementKind::Pragma(Box::new(info))))
    }

    /// `TransformPragmaParameters`: `Parens(List(Expression))`.
    pub(super) fn transform_pragma_parameters(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<Vec<ParsedExpression>> {
        parse_result
            .list()?
            .child(0)?
            .parens_content()?
            .list_elements()?
            .into_iter()
            .map(|expr| self.transform(expr))
            .collect()
    }
}
