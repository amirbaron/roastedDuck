//! SQL text the relational layer takes apart or splices into a statement.

use crate::engine::connection::Session;
use crate::engine::statements::StatementGroup;
use crate::error::{Result, invalid_input};
use crate::function::{add, native_functions};
use crate::python::text;
use pyo3::prelude::*;
use pyo3::types::PyList;
use roastedduck::SqlStatement;
use roastedduck_ast::{
    AggregateHandling, ParsedExpressionKind, QueryNode, QueryNodeKind, ResultModifier, SelectNode,
    SqlStatementKind, TableRefKind,
};
use roastedduck_common::{Error, byte_format};
use roastedduck_types::identifier::sql_identifier_bytes;
use std::sync::Arc;

/// The clause the text carries beyond its expressions.
fn unconsumed_clause(node: &QueryNode, select: &SelectNode) -> Option<&'static str> {
    if !matches!(select.from_table.kind, TableRefKind::Empty) {
        Some("a FROM clause")
    } else if select.where_clause.is_some() {
        Some("a WHERE clause")
    } else if is_grouped(select) {
        Some("a GROUP BY clause")
    } else if select.having.is_some() {
        Some("a HAVING clause")
    } else if select.qualify.is_some() {
        Some("a QUALIFY clause")
    } else if select.sample.is_some() {
        Some("a SAMPLE clause")
    } else if !node.modifiers.is_empty() {
        Some("a modifier")
    } else {
        None
    }
}

fn is_grouped(select: &SelectNode) -> bool {
    !select.group_expressions.is_empty() || select.aggregate_handling != AggregateHandling::StandardHandling
}

/// The parsed statements of `SELECT text`; how a caller tells SQL text from a column's name is
/// whether this fails.
fn parse_selection(text: &str) -> roastedduck::Result<Vec<SqlStatement>> {
    roastedduck_parser::parse(&format!("SELECT {text}"))
}

fn select_node(statement: &SqlStatement) -> Option<(&QueryNode, Option<&SelectNode>)> {
    let SqlStatementKind::Select(select) = &statement.kind else {
        return None;
    };
    Some((
        &select.node,
        match &select.node.kind {
            QueryNodeKind::Select(node) => Some(node),
            _ => None,
        },
    ))
}

fn single(statements: &[SqlStatement]) -> Option<(&QueryNode, Option<&SelectNode>)> {
    match statements {
        [statement] => select_node(statement),
        _ => None,
    }
}

fn column_reference(text: &str) -> Option<Vec<roastedduck_common::ByteString>> {
    let statements = parse_selection(text).ok()?;
    let (node, select) = single(&statements)?;
    let select = select?;
    if !node.cte_map.map.is_empty() || unconsumed_clause(node, select).is_some() {
        return None;
    }
    let [expression] = select.select_list.as_slice() else {
        return None;
    };
    match &expression.kind {
        ParsedExpressionKind::ColumnRef(column) if expression.alias.is_empty() => {
            Some(column.column_names.clone())
        }
        _ => None,
    }
}

fn parse_expressions(text: &str) -> Result<Vec<roastedduck_common::ByteString>> {
    let refuse = |held: &str| Error::parser(format!("\"{text}\" is not an expression list: it holds {held}"));
    let statements = parse_selection(text)?;
    let (node, select) = single(&statements).ok_or_else(|| refuse("more than one statement"))?;
    let select = select.ok_or_else(|| refuse("a set operation"))?;
    if let Some(clause) = unconsumed_clause(node, select) {
        return Err(refuse(clause).into());
    }
    Ok(select
        .select_list
        .iter()
        .map(|expression| {
            let mut sql = byte_format!("{}", expression);
            if !expression.alias.is_empty() {
                sql.push_bytes(" AS ");
                sql.push_bytes(sql_identifier_bytes(&expression.alias));
            }
            sql
        })
        .collect())
}

/// Checks a verb's SQL text as the connection parses it, alone and for the shape the verb takes,
/// and counts the items it holds. The text is spliced as written afterwards, so this only
/// refuses: a parameter, which no verb's text can be given a value for, and anything past the
/// shape.
pub fn check_text(session: &Arc<Session>, text: &str, shape: &str) -> Result<usize> {
    let (prefix, refusal) = match shape {
        "expressions" => ("SELECT ", "Cannot have any modifiers in the expression list"),
        "order" => ("SELECT 1 ORDER BY ", "Expected a single ORDER clause"),
        "groups" => ("SELECT 42 GROUP BY ", "groups takes only a GROUP BY list"),
        _ => {
            return Err(invalid_input(format!(
                "_check_text takes the shape expressions, order or groups, not '{shape}'"
            )));
        }
    };
    let refuse = || Error::parser(refusal);
    let mut parsed = Vec::new();
    // Ended by a line break, so that a line comment in the text ends where the text does.
    let mut statements = StatementGroup::new(session, &format!("{prefix}{text}\n"), false)?;
    while let Some(statement) = statements.next()? {
        parsed.push(statement);
    }
    let (node, select) = single(&parsed).ok_or_else(refuse)?;
    if !parsed[0].named_param_map.is_empty() {
        return Err(Error::binder(
            "Unexpected prepared parameter. This type of statement can't be prepared!",
        )
        .into());
    }
    let select = select
        .filter(|_| node.cte_map.map.is_empty())
        .ok_or_else(refuse)?;
    let is_plain = matches!(select.from_table.kind, TableRefKind::Empty)
        && select.where_clause.is_none()
        && select.having.is_none()
        && select.qualify.is_none()
        && select.sample.is_none();
    match (shape, node.modifiers.as_slice()) {
        ("expressions", _) if unconsumed_clause(node, select).is_none() => Ok(select.select_list.len()),
        ("groups", []) if is_plain => Ok(select.group_expressions.len()),
        ("order", [ResultModifier::Order(order)]) if is_plain && !is_grouped(select) => {
            Ok(order.orders.len())
        }
        _ => Err(refuse().into()),
    }
}

native_functions! {
    _parse_expressions = c"_parse_expressions" "(text: str) -> list" "Each expression of a SQL expression list, rendered back" => |call| {
        let list = PyList::empty(call.py);
        for sql in parse_expressions(&call.text(0)?)? {
            list.append(text(call.py, &sql)?)?;
        }
        Ok(list)
    };
    _column_reference = c"_column_reference" "(text: str) -> object" "The parts of the column reference a text is, or None" => |call| {
        let Some(parts) = column_reference(&call.text(0)?) else {
            return Ok(None);
        };
        let list = PyList::empty(call.py);
        for part in parts {
            list.append(text(call.py, &part)?)?;
        }
        Ok(Some(list))
    };
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    add::<_parse_expressions>(module)?;
    add::<_column_reference>(module)
}
