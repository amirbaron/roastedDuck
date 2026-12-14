//! Options of `COPY`, `ATTACH`, `EXPORT`, ... (DuckDB 2.0.1's
//! `transform_generic_copy_option.cpp`): `name [value]`, where the value is an
//! expression or a parenthesized list (`ORDER_BY (a DESC, b)`, `PARTITION_BY (a, b)`).

use super::prelude::*;
use crate::build;

/// The value of a generic option (DuckDB's `GenericCopyOptionValue`).
#[derive(Debug, Default)]
pub(crate) struct GenericCopyOptionValue {
    pub expression: Option<ParsedExpression>,
    /// The value was a parenthesized list (`GenericCopyOptionOrderList`).
    pub order_list: Option<Vec<OrderByNode>>,
}

/// `SetGenericCopyOptionExpression`: constants, column names and `row(...)`-like
/// placeholders of constants are kept as values, `'t'`/`'f'` booleans as booleans, other
/// expressions as the expression.
fn set_generic_copy_option_expression(copy_option: &mut GenericCopyOption, expression: ParsedExpression) -> Result<()> {
    let column_name = |column_ref: &ColumnRefExpression| {
        Value::try_varchar(
            column_ref
                .column_names
                .last()
                .map_or(b"".as_slice(), ByteString::as_bytes),
        )
    };
    match (expression.expression_type, &expression.kind) {
        (ExpressionType::ValueConstant, ParsedExpressionKind::Constant(constant)) => {
            copy_option.children.push(constant.value()?.clone());
        }
        (ExpressionType::ColumnRef, ParsedExpressionKind::ColumnRef(column_ref)) => {
            copy_option.children.push(column_name(column_ref)?);
        }
        (ExpressionType::Placeholder, ParsedExpressionKind::Operator(operator)) => {
            for child in &operator.children {
                match &child.kind {
                    ParsedExpressionKind::Constant(constant) => {
                        copy_option.children.push(constant.value()?.clone());
                    }
                    ParsedExpressionKind::ColumnRef(column_ref) => {
                        copy_option.children.push(column_name(column_ref)?);
                    }
                    _ => {
                        return Err(Error::internal(format!(
                            "Unexpected expression type {} encountered for GenericCopyOption",
                            child.expression_class().name()
                        )));
                    }
                }
            }
        }
        (ExpressionType::Star, _) => copy_option.children.push(Value::varchar("*")),
        (ExpressionType::OperatorCast, ParsedExpressionKind::Cast(cast)) => {
            let text = match &cast.child.kind {
                ParsedExpressionKind::Constant(constant)
                    if constant.value()?.logical_type().id() == LogicalTypeId::Varchar =>
                {
                    constant.value()?.to_varchar().ok()
                }
                _ => None,
            };
            match text.as_deref() {
                Some("t") => copy_option.children.push(Value::boolean(true)),
                Some("f") => copy_option.children.push(Value::boolean(false)),
                _ => copy_option.expression = Some(expression),
            }
        }
        _ => copy_option.expression = Some(expression),
    }
    Ok(())
}

/// `CreateRowFunction`.
fn row_function(children: Vec<ParsedExpression>) -> ParsedExpression {
    build::function("row", children)
}

/// `BuildGenericCopyOption`.
fn build_generic_copy_option(name: &str, value: Option<GenericCopyOptionValue>) -> Result<GenericCopyOption> {
    let mut copy_option = GenericCopyOption {
        name: name.to_lowercase(),
        ..GenericCopyOption::default()
    };
    let Some(value) = value else {
        if copy_option.name.eq_ignore_ascii_case("PARTITION_PATH") {
            return Err(Error::parser("PARTITION_PATH expects an expression"));
        }
        return Ok(copy_option);
    };
    if copy_option.name.eq_ignore_ascii_case("PARTITION_PATH") {
        // kept as it is: it is bound against the partition columns
        let Some(orders) = value.order_list else {
            copy_option.expression = value.expression;
            return Ok(copy_option);
        };
        let mut orders = orders;
        if orders.len() != 1
            || orders[0].order_type != OrderType::OrderDefault
            || orders[0].null_order != OrderByNullType::OrderDefault
        {
            return Err(Error::parser("PARTITION_PATH expects a single expression"));
        }
        copy_option.expression = Some(*orders.remove(0).expression);
        return Ok(copy_option);
    }
    match value.order_list {
        Some(orders) => {
            let has_order_modifier = orders
                .iter()
                .any(|order| order.order_type != OrderType::OrderDefault || order.null_order != OrderByNullType::OrderDefault);
            if copy_option.name == "order_by" {
                let children = orders
                    .iter()
                    .map(|order| build::varchar_constant(&order.to_string()))
                    .collect();
                copy_option.expression = Some(row_function(children));
            } else if has_order_modifier {
                return Err(Error::parser(
                    "ORDER BY modifiers are only supported in the ORDER BY option",
                ));
            } else if orders.len() == 1 {
                let mut orders = orders;
                set_generic_copy_option_expression(&mut copy_option, *orders.remove(0).expression)?;
            } else {
                let children = orders.into_iter().map(|order| *order.expression).collect();
                copy_option.expression = Some(row_function(children));
            }
        }
        None => {
            if let Some(expression) = value.expression {
                set_generic_copy_option_expression(&mut copy_option, expression)?;
            }
        }
    }
    Ok(copy_option)
}

impl PegTransformer {
    /// `GenericCopyOptionValue <- GenericCopyOptionOrderList / GenericCopyOptionExpression`.
    fn transform_generic_copy_option_value(&mut self, parse_result: &ParseResult) -> Result<GenericCopyOptionValue> {
        let alternative = parse_result.list()?.choice(0)?;
        let list = alternative.list()?;
        if alternative.name == "GenericCopyOptionOrderList" {
            // GenericCopyOptionParenthesizedExpressionList <- Parens(OrderByExpressionList)
            let orders: Vec<OrderByNode> = self.transform(list.list(0)?.child(0)?.parens_content()?)?;
            return Ok(GenericCopyOptionValue {
                expression: None,
                order_list: Some(orders),
            });
        }
        Ok(GenericCopyOptionValue {
            expression: Some(self.transform_child(list, 0)?),
            order_list: None,
        })
    }

    /// The optional value child `index` of an option rule.
    fn optional_copy_option_value(&mut self, list: List<'_>, index: usize) -> Result<Option<GenericCopyOptionValue>> {
        match list.optional(index)? {
            Some(value) => Ok(Some(self.transform_generic_copy_option_value(value)?)),
            None => Ok(None),
        }
    }

    /// `TransformGenericCopyOption`: `name [value]`.
    pub(super) fn transform_generic_copy_option(&mut self, parse_result: &ParseResult) -> Result<GenericCopyOption> {
        let list = parse_result.list()?;
        let name = super::names::name_text(list.child(0)?)?;
        let value = self.optional_copy_option_value(list, 1)?;
        build_generic_copy_option(&name, value)
    }

    /// `TransformOrderByCopyOption`: `ORDER BY value`.
    pub(super) fn transform_order_by_copy_option(&mut self, parse_result: &ParseResult) -> Result<GenericCopyOption> {
        let value = self.optional_copy_option_value(parse_result.list()?, 2)?;
        build_generic_copy_option("order_by", value)
    }

    /// `TransformPartitionedByCopyOption`: `PARTITION[ED] BY value`.
    pub(super) fn transform_partitioned_by_copy_option(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<GenericCopyOption> {
        let value = self.optional_copy_option_value(parse_result.list()?, 2)?;
        build_generic_copy_option("partition_by", value)
    }

    /// `TransformGenericCopyOptionList`: `(option, ...)` without duplicate names; and
    /// `TransformCopyGenericOptionList`.
    pub(super) fn transform_generic_copy_option_list(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<Vec<GenericCopyOption>> {
        let mut options: Vec<GenericCopyOption> = Vec::new();
        for option in parse_result.list()?.child(0)?.parens_content()?.list_elements()? {
            options.push(self.transform(option)?);
        }
        if parse_result.name == "GenericCopyOptionList" {
            let mut names = std::collections::HashSet::new();
            for option in &options {
                if !names.insert(option.name.to_lowercase()) {
                    // an Identifier formats quoted (`SQLQuotedIdentifier`)
                    return Err(Error::parser(byte_format!(
                        "Unexpected duplicate option {}",
                        roastedduck_types::identifier::write_quoted_bytes(option.name.as_bytes(), b'"')
                    )));
                }
            }
        }
        Ok(options)
    }

    /// `TransformExplainOption`: `name [value]` of `EXPLAIN (...)`.
    pub(super) fn transform_explain_option(&mut self, parse_result: &ParseResult) -> Result<GenericCopyOption> {
        let list = parse_result.list()?;
        // `ExplainOptionName <- AnalyzeKeyword / ColId / ...`: both spellings of ANALYZE
        // are the option `analyze` (`TransformAnalyzeKeyword`)
        let name_result = list.child(0)?;
        let name = if matched_by(name_result, "AnalyzeKeyword") {
            "analyze".to_owned()
        } else {
            super::names::name_text(name_result)?.to_lowercase()
        };
        let mut copy_option = GenericCopyOption {
            name,
            ..GenericCopyOption::default()
        };
        let Some(expression) = self.transform_optional::<ParsedExpression>(list, 1)? else {
            return Ok(copy_option);
        };
        match &expression.kind {
            ParsedExpressionKind::Constant(constant)
                if expression.expression_type == ExpressionType::ValueConstant =>
            {
                copy_option.children.push(constant.value()?.clone());
            }
            ParsedExpressionKind::ColumnRef(column_ref) => {
                let name = column_ref
                    .column_names
                    .last()
                    .map_or(b"".as_slice(), ByteString::as_bytes);
                copy_option.children.push(Value::try_varchar(name)?);
            }
            _ => copy_option.expression = Some(expression),
        }
        Ok(copy_option)
    }

    /// `TransformExplainOptionList`: `(option, ...)`.
    pub(super) fn transform_explain_option_list(&mut self, parse_result: &ParseResult) -> Result<Vec<GenericCopyOption>> {
        let mut options = Vec::new();
        for option in parse_result.list()?.child(0)?.parens_content()?.list_elements()? {
            options.push(self.transform_explain_option(option)?);
        }
        Ok(options)
    }
}

/// Whether `parse_result`, or the single result it wraps, was matched by `rule`.
fn matched_by(parse_result: &ParseResult, rule: &str) -> bool {
    if parse_result.name == rule {
        return true;
    }
    match &parse_result.kind {
        ParseResultKind::Choice { result, .. } => matched_by(result, rule),
        ParseResultKind::List(children) if children.len() == 1 => matched_by(&children[0], rule),
        _ => false,
    }
}
