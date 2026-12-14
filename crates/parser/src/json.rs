//! `json_serialize_sql`: the JSON form of the SELECT statements of a query, or of the
//! error parsing it.

use roastedduck_ast::json::{JsonSerializeOptions, serialize_error, serialize_statements};
use roastedduck_ast::{SelectStatement, SqlStatement, SqlStatementKind, StatementDepth};
use roastedduck_common::{Error, Result};

/// DuckDB's `json_serialize_sql(sql, ...)`: `{"error":false,"statements":[...]}`, or
/// `{"error":true,"error_type":...,"error_message":...,...}` when the query does not
/// parse or contains a statement other than SELECT.
pub fn serialize_sql(sql: &str, options: &JsonSerializeOptions) -> String {
    serialize(sql, crate::parse, options).unwrap_or_else(|error| {
        // Every extra info entry (2.0 adds `location` to positioned errors), in the order
        // of DuckDB 2.0.1's `ErrorData::ExtraInfo` (checked against the C++ output for the
        // parse errors of the corpus: `location`, `position`, `error_subtype`).
        let error = error.with_extra_info_round_trip();
        let entries: Vec<(&str, String)> = error
            .extra_info()
            .into_iter()
            .map(|(key, value)| (key, String::from_utf8_lossy(value).into_owned()))
            .collect();
        let extra_info: Vec<(&str, &str)> = entries.iter().map(|(key, value)| (*key, value.as_str())).collect();
        serialize_error(&error, &extra_info, options.format)
    })
}

/// `json_serialize_sql` with the legacy (DuckDB 1.5) parser and its error extra info
/// (`error_subtype`, `position`), as DuckDB 1.5.6 printed it.
pub fn legacy_serialize_sql(sql: &str, options: &JsonSerializeOptions) -> String {
    serialize(sql, crate::legacy::parse, options).unwrap_or_else(|error| {
        let position = error.position().map(|position| position.to_string());
        let mut extra_info = Vec::new();
        if let Some(subtype) = error.subtype() {
            extra_info.push(("error_subtype", subtype));
        }
        if let Some(position) = &position {
            extra_info.push(("position", position.as_str()));
        }
        serialize_error(&error, &extra_info, options.format)
    })
}

fn serialize(
    sql: &str,
    parse: fn(&str) -> Result<Vec<SqlStatement>>,
    options: &JsonSerializeOptions,
) -> Result<String> {
    let statements = parse(sql)?;
    // Serializing and dropping the statements recurse along them: deep ones go to a stack
    // that fits them.
    let depth = statements
        .iter()
        .fold(StatementDepth::default(), |depth, statement| {
            depth.max(statement.depth)
        });
    roastedduck_common::stack::with_stack(depth.stack_size(), "roastedduck-json", move || {
        serialize_parsed(statements, options)
    })
}

fn serialize_parsed(statements: Vec<SqlStatement>, options: &JsonSerializeOptions) -> Result<String> {
    let mut selects: Vec<SelectStatement> = Vec::with_capacity(statements.len());
    let mut only_select = true;
    for statement in statements {
        if let SqlStatementKind::Select(select) = statement.kind {
            selects.push(select);
        } else {
            only_select = false;
            break;
        }
    }
    // Statements are serialized in order, so a failure in an earlier SELECT wins.
    let json = serialize_statements(&selects, options)?;
    if !only_select {
        return Err(Error::not_implemented(
            "Only SELECT statements can be serialized to json!",
        ));
    }
    Ok(json)
}
