//! The transform functions of DuckDB's `transform_attach.cpp`: `ATTACH` and the generic
//! `(name value, ...)` option lists `ATTACH`, `EXPLAIN`, `EXPORT`, ... share.

use crate::hash_order::CiHashMap;

use super::prelude::*;

impl PegTransformer {
    /// `TransformAttachStatement`: `ATTACH OrReplace? IfNotExists? DATABASE? DatabasePath
    /// AttachAlias? AttachOptions?`.
    pub(super) fn transform_attach_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let or_replace = list.has(1)?;
        let if_not_exists = list.has(2)?;
        if or_replace && if_not_exists {
            return Err(Error::parser(
                "Cannot specify both OR REPLACE and IF NOT EXISTS at the same time",
            ));
        }
        let on_conflict = if or_replace {
            OnCreateConflict::ReplaceOnConflict
        } else if if_not_exists {
            OnCreateConflict::IgnoreOnConflict
        } else {
            OnCreateConflict::ErrorOnConflict
        };
        let mut info = AttachInfo {
            name: String::new().into(),
            path: ByteString::new(),
            options: OrderedMap::default(),
            on_conflict,
            parsed_options: CaseInsensitiveMap::default(),
            parsed_path: None,
            external_resource: None,
        };
        // The binder evaluates the path expression (`parsed_path`); a string constant or a
        // bare name is the path itself.
        let database_path: ParsedExpression = self.transform_child(list, 4)?;
        match &database_path.kind {
            ParsedExpressionKind::Constant(constant)
                if constant.value()?.logical_type().id() == LogicalTypeId::Varchar =>
            {
                info.path = constant.value()?.to_varchar_bytes()?;
            }
            ParsedExpressionKind::ColumnRef(column_ref) if column_ref.column_names.len() == 1 => {
                info.path.clone_from(&column_ref.column_names[0]);
            }
            _ => info.parsed_path = Some(Box::new(database_path)),
        }
        if let Some(name) = self.transform_optional(list, 5)? {
            info.name = name;
        }
        let copy_options: Vec<GenericCopyOption> = self.transform_optional(list, 6)?.unwrap_or_default();
        let (parsed_options, options) = split_generic_options(copy_options, "ATTACH")?;
        info.parsed_options = parsed_options;
        info.options = options;
        Ok(SqlStatement::new(SqlStatementKind::Attach(Box::new(info))))
    }

    /// `TransformAttachAlias`: `AS ColId`.
    pub(super) fn transform_attach_alias(&mut self, parse_result: &ParseResult) -> Result<String> {
        let col_id = parse_result.list()?.list(1)?.choice(0)?;
        if col_id.result_type() == ParseResultType::Identifier {
            return Ok(col_id.identifier()?.to_owned());
        }
        self.transform(col_id)
    }

    /// `TransformAttachOptions`: a `GenericCopyOptionList`.
    pub(super) fn transform_attach_options(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<Vec<GenericCopyOption>> {
        self.transform_child(parse_result.list()?, 0)
    }

    /// `TransformDatabasePath`: the path expression.
    pub(super) fn transform_database_path(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        self.transform_child(parse_result.list()?, 0)
    }
}

/// The options of `ATTACH` (and of `ATTACH TO ... EXTERNAL RESOURCE`): expressions to bind, and
/// values, a bare flag as `true` (DuckDB's `SplitGenericOptions`).
pub(super) fn split_generic_options(
    copy_options: Vec<GenericCopyOption>,
    statement_name: &str,
) -> Result<(
    CaseInsensitiveMap<ParsedExpression, ByteString>,
    OrderedMap<ByteString, Value>,
)> {
    let mut parsed_options = CiHashMap::new();
    let mut options = OrderedMap::default();
    for copy_option in copy_options {
        if let Some(expression) = copy_option.expression {
            parsed_options.set(copy_option.name, expression);
            continue;
        }
        let value = match <[Value; 1]>::try_from(copy_option.children) {
            Ok([value]) => {
                if value.is_null() {
                    return Err(Error::binder(format!(
                        "NULL is not supported as a valid option for {statement_name} option \"{}\"",
                        copy_option.name
                    )));
                }
                value
            }
            Err(children) if children.is_empty() => Value::boolean(true),
            Err(_) => {
                return Err(Error::parser(format!(
                    "Option {} can only have one argument",
                    copy_option.name
                )));
            }
        };
        options.insert(copy_option.name.into(), value);
    }
    Ok((parsed_options.into_ordered().into_iter().collect(), options))
}
