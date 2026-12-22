//! `ORDER BY`, `LIMIT` and what else follows a query. The server orders strings by the rules of
//! a language and NULLs as the greatest values, unless it is told otherwise.
use roastedduck_ast::children::{Part, walk};
use roastedduck_ast::{
    OrderByNode, OrderByNullType, OrderType, ParsedExpression, ParsedExpressionKind, QueryNode,
    QueryNodeKind, ResultModifier, SelectNode,
};
use roastedduck_common::ByteString;
use roastedduck_types::LogicalType;

use super::comparison::StringOrder;
use super::types::{cast_sql, type_name};
use super::{Failure, Writer, Written, unsupported};
use crate::postgres::pushdown::constants::{constant_integer, constant_value, is_position};

const OTHER_ORDER: &str = "the string ordering of the database differs from DuckDB's";

/// The column of a query's result that a key of `ORDER BY` means.
#[derive(Clone, Copy, Debug)]
enum Target<'q> {
    /// One that the select list names.
    Alias(&'q ParsedExpression),
    /// One that has the name of the column that it is.
    Column,
    Position(&'q ParsedExpression),
    /// One that a star stands for.
    Unknown,
    Expression,
}

fn is_star(expression: &ParsedExpression) -> bool {
    matches!(expression.kind, ParsedExpressionKind::Star(_))
}

/// The name of a column without the table.
fn plain_name(expression: &ParsedExpression) -> Option<&ByteString> {
    match &expression.kind {
        ParsedExpressionKind::ColumnRef(column) => match &*column.column_names {
            [name] => Some(name),
            _ => None,
        },
        _ => None,
    }
}

fn find_target<'q>(key: &'q ParsedExpression, select_list: &'q [ParsedExpression]) -> Target<'q> {
    if is_position(key) {
        if select_list.iter().any(is_star) {
            return Target::Unknown;
        }
        let entry = constant_integer(key)
            .and_then(|position| usize::try_from(position.checked_sub(1)?).ok())
            .and_then(|index| select_list.get(index));
        return entry.map_or(Target::Unknown, Target::Position);
    }
    let Some(name) = plain_name(key) else {
        return Target::Expression;
    };
    let alias = select_list
        .iter()
        .find(|entry| !entry.alias.is_empty() && entry.alias.eq_ignore_ascii_case(name));
    if let Some(entry) = alias {
        return Target::Alias(entry);
    }
    let has_column = select_list.iter().any(|entry| match &entry.kind {
        ParsedExpressionKind::ColumnRef(column) if entry.alias.is_empty() => column
            .column_names
            .last()
            .is_some_and(|last| last.eq_ignore_ascii_case(name)),
        _ => false,
    });
    if has_column {
        Target::Column
    } else {
        Target::Expression
    }
}

/// The `SELECT` that gives a set operation its names.
fn first_select(node: &QueryNode) -> Option<&SelectNode> {
    match &node.kind {
        QueryNodeKind::Select(select) => Some(select),
        QueryNodeKind::SetOperation(operation) => first_select(operation.children.first()?),
        QueryNodeKind::RecursiveCte(cte) => first_select(&cte.left),
        _ => None,
    }
}

/// Whether `key` uses a name of the select list inside of an expression. There, the server
/// takes it for a column of the tables.
fn uses_alias(key: &ParsedExpression, select_list: &[ParsedExpression]) -> bool {
    let mut found = false;
    walk(Part::Expression(key), &mut |part| {
        if let Part::Expression(part) = part
            && let Some(name) = plain_name(part)
            && let Target::Alias(entry) = find_target(part, select_list)
        {
            let is_same = plain_name(entry).is_some_and(|column| column.eq_ignore_ascii_case(name));
            found |= !is_same;
        }
        !matches!(part, Part::Query(_))
    });
    found
}

impl<'q> Writer<'q> {
    /// A key of `ORDER BY` or `GROUP BY`. A number is a position, and a cast of one is not.
    pub(super) fn ordering_key(&mut self, expression: &'q ParsedExpression) -> Written {
        if !matches!(expression.kind, ParsedExpressionKind::Constant(_))
            && let Some(value) = constant_value(expression)
        {
            return Ok(cast_sql(
                &self.constant(&value)?,
                &type_name(value.logical_type())?,
            ));
        }
        self.expression(expression)
    }

    fn direction(&self, order: &OrderByNode) -> &'static str {
        let config = &self.context.config;
        let order_type = config.resolve_order(order.order_type);
        let nulls_first =
            config.resolve_null_order(order_type, order.null_order) == OrderByNullType::NullsFirst;
        match (order_type == OrderType::Descending, nulls_first) {
            (false, false) => "ASC NULLS LAST",
            (false, true) => "ASC NULLS FIRST",
            (true, false) => "DESC NULLS LAST",
            (true, true) => "DESC NULLS FIRST",
        }
    }

    /// The order of a window or an aggregate.
    pub(super) fn order_list(&mut self, orders: &'q [OrderByNode]) -> Written {
        let mut keys = Vec::with_capacity(orders.len());
        for order in orders {
            let mut key = self.ordering_key(&order.expression)?;
            if !self.binary_collation {
                let ty = self.known_type(&order.expression)?;
                key = self.ordered(key, &ty)?;
            }
            keys.push(format!("{key} {}", self.direction(order)));
        }
        Ok(keys.join(", "))
    }

    /// The order of the result of a query.
    fn query_order(&mut self, node: &'q QueryNode, orders: &'q [OrderByNode]) -> Written {
        let Some(select) = first_select(node) else {
            return unsupported("ORDER BY without a select list");
        };
        let select_list = &*select.select_list;
        let is_select = matches!(node.kind, QueryNodeKind::Select(_));
        let is_distinct = node
            .modifiers
            .iter()
            .any(|modifier| matches!(modifier, ResultModifier::Distinct(_)));
        let mut keys = Vec::new();
        for order in orders {
            let direction = self.direction(order);
            if is_star(&order.expression) {
                // `ORDER BY ALL`
                if !is_select || select_list.iter().any(is_star) {
                    return unsupported("ORDER BY ALL without a select list");
                }
                for (index, entry) in select_list.iter().enumerate() {
                    let ty = self.infer(entry)?;
                    let key = self.result_key((index + 1).to_string(), entry, ty, is_distinct)?;
                    keys.push(format!("{key} {direction}"));
                }
                continue;
            }
            let target = find_target(&order.expression, select_list);
            let key = match target {
                _ if !is_select => self.set_operation_key(node, &order.expression, target)?,
                Target::Position(entry) | Target::Alias(entry) => {
                    let ty = self.infer(entry)?;
                    let key = match plain_name(&order.expression) {
                        Some(name) => self.identifier(name)?,
                        None => self.expression(&order.expression)?,
                    };
                    self.result_key(key, entry, ty, is_distinct)?
                }
                Target::Unknown => {
                    if !self.binary_collation {
                        return unsupported(OTHER_ORDER);
                    }
                    self.expression(&order.expression)?
                }
                Target::Expression if uses_alias(&order.expression, select_list) => {
                    return unsupported("ORDER BY of an expression with a name of the select list");
                }
                Target::Column | Target::Expression => {
                    let key = self.ordering_key(&order.expression)?;
                    if self.binary_collation {
                        key
                    } else {
                        let ty = self.known_type(&order.expression)?;
                        if is_distinct && StringOrder::of(&ty) != StringOrder::None {
                            return unsupported(OTHER_ORDER);
                        }
                        self.ordered(key, &ty)?
                    }
                }
            };
            keys.push(format!("{key} {direction}"));
        }
        Ok(keys.join(", "))
    }

    /// A key that is a column of the result: `key` names it, and `entry` is what it is. A name
    /// cannot have a collation, and only a column of the result can order distinct rows.
    fn result_key(
        &mut self,
        key: String,
        entry: &'q ParsedExpression,
        ty: Option<LogicalType>,
        is_distinct: bool,
    ) -> Written {
        if self.binary_collation {
            return Ok(key);
        }
        let Some(ty) = ty else {
            return unsupported("cannot determine the type of an expression");
        };
        if StringOrder::of(&ty) == StringOrder::None {
            return Ok(key);
        }
        if is_distinct {
            return unsupported(OTHER_ORDER);
        }
        let sql = self.expression(entry)?;
        self.ordered(sql, &ty)
    }

    /// The rows of a set operation can only be ordered by their columns.
    fn set_operation_key(
        &mut self,
        node: &QueryNode,
        key: &'q ParsedExpression,
        target: Target<'q>,
    ) -> Written {
        if matches!(target, Target::Expression) {
            return unsupported("unsupported ORDER BY of a set operation");
        }
        if !self.binary_collation {
            let mut plain = node.clone();
            plain.modifiers.clear();
            let types = self.bound(plain).map(|bound| bound.types);
            let is_ordered =
                types.is_some_and(|types| types.iter().all(|ty| StringOrder::of(ty) == StringOrder::None));
            if !is_ordered {
                return unsupported(OTHER_ORDER);
            }
        }
        match plain_name(key) {
            Some(name) => self.identifier(name),
            None => self.expression(key),
        }
    }

    /// `ORDER BY`, `LIMIT` and `OFFSET`.
    pub(super) fn modifiers(&mut self, node: &'q QueryNode) -> Result<String, Failure> {
        let mut sql = String::new();
        for modifier in &node.modifiers {
            match modifier {
                ResultModifier::Order(order) => {
                    sql += &format!(" ORDER BY {}", self.query_order(node, &order.orders)?);
                }
                ResultModifier::Limit(limit) => {
                    if let Some(limit) = &limit.limit {
                        sql += &format!(" LIMIT {}", self.expression(limit)?);
                    }
                    if let Some(offset) = &limit.offset {
                        sql += &format!(" OFFSET {}", self.expression(offset)?);
                    }
                }
                // It is a part of the `SELECT`.
                ResultModifier::Distinct(_) => {}
            }
        }
        Ok(sql)
    }
}
