//! The statements that change the server's catalog. Their text is that of the C++ extension,
//! as it shows in the server's log.
use roastedduck_ast::visit::{VisitorMut, walk_expression};
use roastedduck_ast::{
    ColumnDefinition, Constraint, CreateIndexInfo, CreateInfo, CreateInfoKind, CreateTableInfo,
    CreateViewInfo, ForeignKeyType, IndexConstraintType, OnCreateConflict, ParsedExpression,
    ParsedExpressionKind, SchemaKey, TableColumnType,
};
use roastedduck_catalog::{CatalogType, IndexEntry};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result};
use roastedduck_postgres::types::{stored_type, type_sql};
use roastedduck_types::LogicalType;
use std::collections::HashSet;

use super::utf8;
use crate::postgres::{identifier, literal, short_identifier};

/// `schema` is empty for a schema.
pub(super) fn drop_entry(
    kind: CatalogType,
    schema: &str,
    name: &str,
    if_exists: bool,
    cascade: bool,
) -> Result<String> {
    let keyword = match kind {
        CatalogType::Schema => "Schema",
        CatalogType::Table => "Table",
        CatalogType::View => "View",
        CatalogType::Type => "Type",
        CatalogType::Index => "Index",
        _ => {
            return Err(Error::not_implemented(
                "This DROP operation is not implemented for Postgres",
            ));
        }
    };
    let condition = if if_exists { " IF EXISTS " } else { "" };
    let qualifier = if kind == CatalogType::Schema || schema.is_empty() {
        String::new()
    } else {
        format!("{}.", identifier(schema))
    };
    let cascade = if cascade { " CASCADE" } else { "" };
    Ok(format!(
        "DROP {keyword} {condition}{qualifier}{}{cascade}",
        identifier(name)
    ))
}

pub(super) fn create_schema(name: &str, if_not_exists: bool) -> String {
    let condition = if if_not_exists { " IF NOT EXISTS" } else { "" };
    format!("CREATE SCHEMA {condition}{}", identifier(name))
}

/// The type goes into the schema that is first in the connection's search path.
pub(super) fn create_type(name: &str, ty: &LogicalType) -> Result<String> {
    let definition = if let Some(values) = ty.enum_values() {
        let values = values
            .iter()
            .map(|value| utf8(value).map(literal))
            .collect::<Result<Vec<_>>>()?;
        format!("ENUM({})", values.join(", "))
    } else if let Some(fields) = ty.struct_children() {
        let fields = fields
            .iter()
            .map(|(name, ty)| Ok(format!("{} {}", identifier(utf8(name)?), type_sql(ty)?)))
            .collect::<Result<Vec<_>>>()?;
        format!("({})", fields.join(", "))
    } else {
        return Err(Error::binder("Unsupported type for CREATE TYPE in Postgres"));
    };
    Ok(format!("CREATE TYPE {} AS {definition}", identifier(name)))
}

pub(super) fn create_view(schema: &str, view: &CreateViewInfo) -> Result<String> {
    let mut sql = format!(
        "CREATE VIEW {}.{} ",
        short_identifier(schema),
        short_identifier(utf8(&view.view_name)?)
    );
    if !view.aliases.is_empty() {
        let aliases = view.aliases.iter().map(|name| utf8(name).map(short_identifier));
        sql += &format!("({}) ", aliases.collect::<Result<Vec<_>>>()?.join(", "));
    }
    Ok(sql + &format!("AS {}", view.query))
}

/// Gives the columns the types that the server has for them, and returns the statement.
pub(in crate::postgres) fn create_table(
    schema: &str,
    info: &mut CreateTableInfo,
    on_conflict: OnCreateConflict,
) -> Result<String> {
    for column in &mut info.columns.columns {
        column.logical_type = stored_type(&column.logical_type);
    }
    let condition = if on_conflict == OnCreateConflict::IgnoreOnConflict {
        "IF NOT EXISTS "
    } else {
        ""
    };
    Ok(format!(
        "CREATE TABLE {condition}{}.{}({});",
        identifier(schema),
        identifier(utf8(&info.table)?),
        columns(info)?
    ))
}

/// The columns and constraints of a table (`PostgresColumnsToSQL`).
fn columns(info: &CreateTableInfo) -> Result<String> {
    let mut not_null = HashSet::new();
    let mut primary = HashSet::new();
    let mut unique = HashSet::new();
    let mut in_primary_key = HashSet::new();
    // What is not about one column comes after all of them.
    let mut extra = Vec::new();
    for constraint in &info.constraints {
        match constraint {
            Constraint::NotNull(constraint) => {
                not_null.insert(constraint.index.0);
            }
            Constraint::Unique(constraint) if constraint.index.0 != u64::MAX => {
                let columns = if constraint.is_primary_key {
                    &mut primary
                } else {
                    &mut unique
                };
                columns.insert(constraint.index.0);
            }
            Constraint::Unique(constraint) => {
                let keyword = if constraint.is_primary_key {
                    in_primary_key.extend(constraint.columns.iter());
                    "PRIMARY KEY"
                } else {
                    "UNIQUE"
                };
                extra.push(format!("{keyword}({})", identifiers(&constraint.columns)?));
            }
            // The table on the other side of a foreign key has a note of it, which is no
            // constraint of its own.
            Constraint::ForeignKey(constraint)
                if !matches!(
                    constraint.fk_type,
                    ForeignKeyType::FkTypeForeignKeyTable | ForeignKeyType::FkTypeSelfReferenceTable
                ) => {}
            _ => extra.push(utf8(&constraint.to_sql())?.to_owned()),
        }
    }
    let mut parts = Vec::with_capacity(info.columns.columns.len() + extra.len());
    for (index, column) in info.columns.columns.iter().enumerate() {
        let index = index as u64;
        let mut sql = format!(
            "{} {}",
            identifier(utf8(&column.name)?),
            type_sql(&column.logical_type)?
        );
        if not_null.contains(&index) && !primary.contains(&index) && !in_primary_key.contains(&column.name) {
            sql += " NOT NULL";
        }
        if primary.contains(&index) {
            sql += " PRIMARY KEY";
        }
        if unique.contains(&index) {
            sql += " UNIQUE";
        }
        if let Some(expression) = &column.expression {
            sql += &if column.category == TableColumnType::Generated {
                format!(" GENERATED ALWAYS AS({expression})")
            } else {
                format!(" DEFAULT({expression})")
            };
        }
        parts.push(sql);
    }
    parts.extend(extra);
    Ok(parts.join(", "))
}

fn identifiers(names: &[ByteString]) -> Result<String> {
    let names = names
        .iter()
        .map(|name| utf8(name).map(identifier))
        .collect::<Result<Vec<_>>>()?;
    Ok(names.join(", "))
}

pub(super) fn rename_table(new_name: &str) -> String {
    format!(" RENAME TO {}", identifier(new_name))
}

pub(super) fn rename_column(name: &str, new_name: &str) -> String {
    format!(" RENAME COLUMN  {} TO {}", identifier(name), identifier(new_name))
}

pub(super) fn drop_column(name: &str, if_exists: bool) -> String {
    let condition = if if_exists { "IF EXISTS " } else { "" };
    format!(" DROP COLUMN  {condition}{}", identifier(name))
}

pub(super) fn add_column(column: &ColumnDefinition, if_not_exists: bool) -> Result<String> {
    let condition = if if_not_exists { "IF NOT EXISTS " } else { "" };
    let mut sql = format!(
        " ADD COLUMN  {condition}{} {}",
        identifier(utf8(&column.name)?),
        column.logical_type
    );
    if let Some(expression) = &column.expression {
        let ParsedExpressionKind::Constant(value) = &expression.kind else {
            return Err(Error::binder(
                "Unsupported ALTER TABLE DEFAULT expression type - only constant DEFAULT expressions are supported",
            ));
        };
        sql += " DEFAULT ";
        sql += utf8(&value.value()?.try_to_sql_string()?)?;
    }
    Ok(sql)
}

/// The server knows the columns of an index without the name of their table.
struct Unqualify;

impl VisitorMut for Unqualify {
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        if let ParsedExpressionKind::ColumnRef(column) = &mut expression.kind {
            if let Some(name) = column.column_names.pop() {
                column.column_names = vec![name];
            }
            return;
        }
        walk_expression(self, expression);
    }
}

pub(super) fn create_index(schema: &str, table: &str, info: &mut CreateIndexInfo) -> Result<String> {
    let mut expressions = Vec::with_capacity(info.parsed_expressions.len());
    for expression in &mut info.parsed_expressions {
        Unqualify.visit_expression(expression);
        expressions.push(utf8(&expression.to_sql_bytes())?.to_owned());
    }
    let unique = if info.constraint_type == IndexConstraintType::Unique {
        " UNIQUE"
    } else {
        ""
    };
    Ok(format!(
        "CREATE{unique} INDEX {} ON {}.{}({})",
        short_identifier(utf8(&info.name)?),
        short_identifier(schema),
        short_identifier(table),
        expressions.join(", ")
    ))
}

/// An index of which only the name is known.
pub(super) fn named_index(schema: &str, table: &str, name: &str) -> IndexEntry {
    let info = CreateIndexInfo {
        name: name.into(),
        table: table.into(),
        constraint_type: IndexConstraintType::None,
        parsed_expressions: Vec::new(),
        scan_types: Vec::new(),
        names: Vec::new(),
        column_ids: Vec::new(),
        options: CaseInsensitiveMap::default(),
        index_type_name: ByteString::default(),
    };
    IndexEntry {
        info,
        schema: SchemaKey::new(schema),
        storage: None,
        sql: ByteString::new(),
    }
}

/// What a Postgres database cannot create.
pub(super) fn unsupported(info: &CreateInfo) -> Error {
    let what = match &info.kind {
        CreateInfoKind::Sequence(_) => "sequences",
        _ => "functions",
    };
    Error::binder(format!("Postgres databases do not support creating {what}"))
}
