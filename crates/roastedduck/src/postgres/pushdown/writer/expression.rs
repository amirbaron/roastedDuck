//! Expressions.
use roastedduck_ast::{
    ColumnRefExpression, ExpressionType, ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind,
    SubqueryExpression, SubqueryType,
};
use roastedduck_common::ByteString;
use roastedduck_types::{LogicalType, LogicalTypeId, Value};
use std::borrow::Cow;

use super::comparison::{Place, operator};
use super::infer::Found;
use super::names::key;
use super::read::Reading;
use super::types::is_null;
use super::{Writer, Written, text, unsupported};
use crate::postgres::identifier;
use crate::postgres::pushdown::constants::{builtin_type, constant_value, interval_literal};

/// What a column is written for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Use {
    /// The server does something with its values.
    Operand,
    /// They are only read.
    Result,
    /// A `NaN` does not matter.
    Filter,
    /// The spaces behind it do not matter.
    Padded,
}

impl<'q> Writer<'q> {
    pub(super) fn expression(&mut self, expression: &'q ParsedExpression) -> Written {
        match &expression.kind {
            ParsedExpressionKind::Constant(constant) => self.constant(&constant.value()?),
            ParsedExpressionKind::ColumnRef(column) => self.column(column, Use::Operand),
            ParsedExpressionKind::Star(star) => {
                if star.relation_name.is_empty() {
                    Ok("*".into())
                } else {
                    Ok(format!("{}.*", self.identifier(&star.relation_name)?))
                }
            }
            ParsedExpressionKind::Function(function) => match interval_literal(expression) {
                Some(interval) => self.constant(&Value::interval(interval)),
                None => self.function(expression, function),
            },
            ParsedExpressionKind::Window(window) => self.window(expression, window),
            ParsedExpressionKind::Comparison(_)
            | ParsedExpressionKind::Conjunction(_)
            | ParsedExpressionKind::Between(_) => self.condition(expression, Place::Value),
            ParsedExpressionKind::Operator(operator) => self.special_operator(expression, &operator.children),
            ParsedExpressionKind::Case(case) => {
                let ty = self.known_type(expression)?;
                if is_null(&ty) {
                    // The server would take it for a text.
                    return Ok("NULL".into());
                }
                let mut sql = "CASE".to_owned();
                for check in &case.case_checks {
                    let condition = self.filter(&check.when_expr)?;
                    sql += &format!(
                        " WHEN {condition} THEN {}",
                        self.converted(&check.then_expr, &ty)?
                    );
                }
                Ok(format!(
                    "{sql} ELSE {} END",
                    self.converted(&case.else_expr, &ty)?
                ))
            }
            ParsedExpressionKind::Cast(cast) => {
                // The cast of a literal is done here.
                if let Some(value) = constant_value(expression) {
                    return self.constant(&value);
                }
                match builtin_type(cast.target_type()) {
                    Some(target) => self.cast_expression(&cast.child, &target),
                    None => unsupported("a cast to a type of the user"),
                }
            }
            ParsedExpressionKind::Subquery(subquery) => self.subquery(subquery),
            ParsedExpressionKind::Default => Ok("DEFAULT".into()),
            _ => unsupported("an expression"),
        }
    }

    fn special_operator(
        &mut self,
        expression: &'q ParsedExpression,
        operands: &'q [ParsedExpression],
    ) -> Written {
        use ExpressionType as E;
        match (expression.expression_type, operands) {
            (ty @ (E::OperatorIsNull | E::OperatorIsNotNull), [operand]) => {
                let is_struct = self.known_type(operand)?.id() == LogicalTypeId::Struct;
                let sql = self.expression(operand)?;
                let negation = if ty == E::OperatorIsNull { "" } else { "NOT " };
                Ok(if is_struct {
                    // There, a row of NULLs is NULL as well.
                    let negation = if negation.is_empty() { "NOT " } else { "" };
                    format!("({sql} IS {negation}DISTINCT FROM NULL)")
                } else {
                    format!("({sql} IS {negation}NULL)")
                })
            }
            (E::OperatorNot, [operand]) => Ok(format!("(NOT {})", self.condition(operand, Place::Value)?)),
            (E::OperatorCoalesce, _) => self.coalesce(expression, &operands.iter().collect::<Vec<_>>()),
            (E::OperatorNullif, [left, right]) => self.null_if(left, right),
            (E::GroupingFunction, _) => Ok(format!("GROUPING({})", self.list(operands)?)),
            (E::CompareIn | E::CompareNotIn, _) => self.condition(expression, Place::Value),
            _ => unsupported("an operator"),
        }
    }

    /// A column that is compared as the server has it, see [`Place::Filter`].
    pub(super) fn raw_column(&mut self, expression: &'q ParsedExpression) -> Written {
        match &expression.kind {
            ParsedExpressionKind::ColumnRef(column) => self.column(column, Use::Filter),
            _ => self.expression(expression),
        }
    }

    pub(super) fn column(&mut self, column: &ColumnRefExpression, usage: Use) -> Written {
        let names = &*column.column_names;
        let first = key(&names[0])?;
        if let Some(sql) = self.named_after_function(names, &first)? {
            return Ok(sql);
        }
        if names.len() == 1 && !self.names.is_column(&first) {
            let value_function = match &*first {
                "current_date" => Some("CURRENT_DATE"),
                "current_timestamp" => Some("CURRENT_TIMESTAMP"),
                "localtimestamp" => Some("LOCALTIMESTAMP"),
                // The server has no such column, and the row id of a table is not always the same.
                "rowid" => return unsupported("the row id"),
                _ => None,
            };
            if let Some(function) = value_function {
                self.needs_time_zone = true;
                return Ok(function.into());
            }
        }
        if names.len() == 1
            && let Some(conflict) = self.conflict.clone()
            && conflict.depth == self.depth
            && let Some(found) = Found::new(&conflict.table, &names[0])
        {
            // There, the name could mean the new row as well.
            let column = found.column();
            return self.read(
                format!("{}.{}", conflict.binding, column.sql()),
                &column.reading,
                usage,
            );
        }
        // The names in front of the column are those of a table; behind it are fields.
        let index: usize = if names.len() >= 2 && self.names.bindings.contains(&first) {
            1
        } else if names.len() >= 3 && self.names.bindings.contains(&key(&names[1])?) {
            2
        } else {
            0
        };
        let found = self.find_column(&names[index.saturating_sub(1)..=index])?;
        if index == 0 && found.is_none() && self.names.is_ambiguous(&first) {
            return unsupported(format!("ambiguous column name {}", text(&names[0])?));
        }
        let mut path = Vec::with_capacity(index + 1);
        for name in &names[..index] {
            path.push(self.identifier(name)?);
        }
        path.push(match &found {
            Some(found) => found.column().sql(),
            None => self.identifier(&names[index])?,
        });
        let sql = path.join(".");
        let fields = &names[index + 1..];
        match found {
            Some(found) if fields.is_empty() => self.read(sql, &found.column().reading, usage),
            Some(found) => self.field(sql, found.column(), fields, usage),
            None => {
                // A query has made it, with the values that it has here.
                let mut sql = sql;
                for field in fields {
                    sql = format!("({sql}).{}", self.identifier(field)?);
                }
                Ok(sql)
            }
        }
    }

    fn read(&self, sql: String, reading: &Reading, usage: Use) -> Written {
        if reading.is_opaque && usage != Use::Result {
            return unsupported("a type that the server has other values for");
        }
        if usage == Use::Padded {
            return Ok(sql);
        }
        Ok(reading.apply(sql, self.nan_is_null && usage != Use::Filter))
    }

    /// A field of a column with a composite type.
    fn field(
        &self,
        mut sql: String,
        column: &super::names::Column,
        fields: &[ByteString],
        usage: Use,
    ) -> Written {
        let (mut ty, mut postgres) = (&column.ty, &column.postgres);
        for field in fields {
            let position = ty.struct_children().and_then(|children| {
                children
                    .iter()
                    .position(|(name, _)| name.eq_ignore_ascii_case(field))
            });
            let Some((name, field_type, field_postgres)) = position.and_then(|index| {
                let (name, ty) = ty.struct_children()?.get(index)?;
                Some((name, ty, postgres.children.get(index)?))
            }) else {
                return unsupported("a field that is not known");
            };
            sql = format!("({sql}).{}", identifier(text(name)?));
            (ty, postgres) = (field_type, field_postgres);
        }
        self.read(sql, &Reading::of_type(ty, postgres), usage)
    }

    /// The column of a table function has the name of the function here, and that of the alias
    /// at the server.
    fn named_after_function(&self, names: &[ByteString], first: &str) -> Written<Option<String>> {
        let functions = &self.names.functions;
        match names {
            [_] if !self.names.is_column(first) => {
                let found = functions.iter().find(|(_, function)| function == first);
                found
                    .map(|(alias, _)| self.identifier(alias.as_bytes()))
                    .transpose()
            }
            [table, column] => {
                let column = key(column)?;
                if !functions
                    .iter()
                    .any(|(alias, function)| alias == first && *function == column)
                {
                    return Ok(None);
                }
                let table = self.identifier(table)?;
                Ok(Some(format!("{table}.{table}")))
            }
            _ => Ok(None),
        }
    }

    fn subquery(&mut self, subquery: &'q SubqueryExpression) -> Written {
        let node = &subquery.subquery.node;
        match (subquery.subquery_type, &subquery.child) {
            (SubqueryType::Exists, _) => Ok(format!("EXISTS({})", self.node(node)?)),
            (SubqueryType::NotExists, _) => Ok(format!("NOT EXISTS({})", self.node(node)?)),
            (SubqueryType::Scalar, _) => Ok(format!("({})", self.node(node)?)),
            (SubqueryType::Any, Some(child)) => {
                let Some(operator) = operator(subquery.comparison_type) else {
                    return unsupported("a comparison");
                };
                let child_type = self.known_type(child)?;
                let Some(column) = self.subquery_type(node)? else {
                    return unsupported("cannot determine the type of a subquery");
                };
                let target = self.common_type_of(&child_type, &column)?;
                let mut value = self.converted(child, &target)?;
                if !matches!(
                    subquery.comparison_type,
                    ExpressionType::CompareEqual | ExpressionType::CompareNotequal
                ) {
                    value = self.ordered(value, &target)?;
                }
                let mut query = self.node(node)?;
                let converted = self.convert("\"c0\"".into(), &column, &target)?;
                if converted != "\"c0\"" {
                    query = format!("SELECT {converted} FROM ({query}) AS \"compared\"(\"c0\")");
                }
                Ok(format!("({value} {operator} ANY({query}))"))
            }
            _ => unsupported("a subquery"),
        }
    }

    /// The type of the column of a subquery, which can use the queries around it.
    fn subquery_type(&mut self, node: &'q QueryNode) -> Written<Option<LogicalType>> {
        if let QueryNodeKind::Select(select) = &node.kind
            && node.cte_map.map.is_empty()
            && let [column] = &*select.select_list
            && !matches!(column.kind, ParsedExpressionKind::Star(_))
        {
            return self.within(vec![Cow::Borrowed(&*select.from_table)], |writer| {
                writer.infer(column)
            });
        }
        Ok(self
            .bound(node.clone())
            .and_then(|bound| bound.types.into_iter().next()))
    }
}
