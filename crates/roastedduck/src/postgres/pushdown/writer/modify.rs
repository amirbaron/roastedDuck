//! `UPDATE` and `DELETE`, and the values that columns are set to.
use roastedduck_ast::{
    DeleteQueryNode, ParsedExpression, ParsedExpressionKind, TableRef, TableRefKind, UpdateQueryNode,
    UpdateSetInfo,
};
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{LogicalType, LogicalTypeId as L};
use std::borrow::Cow;
use std::sync::Arc;

use super::names::{Column, Native, Table};
use super::types::cast_sql;
use super::{Writer, Written, unsupported};
use crate::postgres::catalog::table::ColumnDefault;
use crate::postgres::pushdown::constants::{constant_value, supports_value};

fn is_null_or_default(expression: &ParsedExpression) -> bool {
    matches!(expression.kind, ParsedExpressionKind::Default)
        || constant_value(expression).is_some_and(|value| value.is_null())
}

impl<'q> Writer<'q> {
    /// The value of `expression` for a column.
    pub(super) fn assignment(&mut self, expression: &'q ParsedExpression, column: &Column) -> Written {
        if matches!(expression.kind, ParsedExpressionKind::Default) {
            return Ok("DEFAULT".into());
        }
        if let Some(value) = constant_value(expression) {
            if value.is_null() {
                return Ok("NULL".into());
            }
            let converted = value.try_cast_as(&self.context.casts, &column.ty, false);
            if column.native == Native::Same {
                if let Ok(value) = converted
                    && supports_value(&value)
                {
                    return self.constant(&value);
                }
            } else {
                // The server reads the text, but it may accept more than is valid here.
                if converted.is_err() {
                    return unsupported(format!("invalid value for a column of type {}", column.ty));
                }
                if value.logical_type().id() == L::Varchar {
                    return self.constant(&value);
                }
            }
        }
        let source = self.known_type(expression)?;
        let sql = self.expression(expression)?;
        self.assigned(sql, &source, column)
    }

    /// `sql`, which has the type `source`, as a value for a column. The server would cast it as
    /// well, but with other results.
    pub(super) fn assigned(&mut self, sql: String, source: &LogicalType, column: &Column) -> Written {
        let native = match &column.native {
            Native::Same if source == &column.ty => return Ok(sql),
            Native::Same => return self.cast(sql, source, &column.ty),
            Native::OtherElements(name) => {
                let sql = if source == &column.ty { sql } else { self.cast(sql, source, &column.ty)? };
                return Ok(cast_sql(&sql, name));
            }
            Native::Other(_) | Native::Unknown
                if source == &column.ty && (source.id() != L::Varchar || source.alias().is_some()) =>
            {
                return Ok(sql);
            }
            Native::Other(name) if matches!(column.ty.id(), L::Varchar | L::Enum) => name.clone(),
            _ => {
                return unsupported(format!(
                    "unsupported assignment to a column of type {}",
                    column.ty
                ));
            }
        };
        let text = if source.id() == L::Varchar {
            sql
        } else {
            self.cast(sql, source, &LogicalType::VARCHAR)?
        };
        Ok(cast_sql(&text, &native))
    }

    /// The value of a new row for a column, or nothing if the server computes it.
    pub(super) fn inserted(
        &mut self,
        value: &'q ParsedExpression,
        column: &Column,
    ) -> Written<Option<String>> {
        match column.default {
            ColumnDefault::Generated => {
                if is_null_or_default(value) {
                    Ok(None)
                } else {
                    unsupported("INSERT into a generated column")
                }
            }
            ColumnDefault::Value if is_null_or_default(value) => Ok(Some("DEFAULT".into())),
            // It could be NULL, which stands for the default.
            ColumnDefault::Value
                if !matches!(
                    value.kind,
                    ParsedExpressionKind::Constant(_) | ParsedExpressionKind::Cast(_)
                ) || constant_value(value).is_none() =>
            {
                unsupported("INSERT of a non-constant value into a column with a default")
            }
            _ => self.assignment(value, column).map(Some),
        }
    }

    /// The table that a statement changes.
    pub(super) fn target(&mut self, table: &TableRef) -> Written<Arc<Table>> {
        if let TableRefKind::BaseTable(base) = &table.kind
            && !self.is_cte(&base.qualified_name)
            && let Some(table) = self.table(&base.qualified_name)?
        {
            return Ok(table);
        }
        unsupported("unsupported DML target")
    }

    pub(super) fn set_clause(&mut self, set_info: &'q UpdateSetInfo, table: &Table) -> Written {
        let mut parts = Vec::with_capacity(set_info.columns.len());
        for (name, value) in set_info.columns.iter().zip(&set_info.expressions) {
            let Some(column) = table.column(name) else {
                return unsupported("column not found");
            };
            // A value that has not changed its type does not have to be read.
            let value = match self.same_type_column(value, column)? {
                Some(value) => value,
                None => self.assignment(value, column)?,
            };
            parts.push(format!("{} = {value}", column.sql()));
        }
        Ok(parts.join(", "))
    }

    /// The value of another column with the same type at the server.
    fn same_type_column(&mut self, value: &'q ParsedExpression, column: &Column) -> Written<Option<String>> {
        let ParsedExpressionKind::ColumnRef(reference) = &value.kind else {
            return Ok(None);
        };
        let [table, _] = &*reference.column_names else {
            return Ok(None);
        };
        if !table.eq_ignore_ascii_case(b"excluded") {
            return Ok(None);
        }
        let Some(found) = self.find_column(&reference.column_names)? else {
            return Ok(None);
        };
        let source = found.column();
        let is_same = source.native == column.native
            && source.ty == column.ty
            && column.native != Native::Unknown;
        Ok(is_same.then(|| format!("\"excluded\".{}", source.sql())))
    }

    pub(super) fn update(&mut self, update: &'q UpdateQueryNode) -> Written {
        let target = self.target(&update.table)?;
        let mut tables = vec![Cow::Borrowed(&*update.table)];
        tables.extend(update.from_table.as_deref().map(Cow::Borrowed));
        self.within(tables, |writer| {
            let mut sql = format!(
                "UPDATE {} SET {}",
                writer.table_ref(&update.table, false)?,
                writer.set_clause(&update.set_info, &target)?
            );
            if let Some(from) = &update.from_table {
                sql += &format!(" FROM {}", writer.table_ref(from, false)?);
            }
            if let Some(condition) = &update.set_info.condition {
                sql += &format!(" WHERE {}", writer.filter(condition)?);
            }
            Ok(sql + &writer.returning(&update.returning_list)?)
        })
    }

    pub(super) fn delete(&mut self, delete: &'q DeleteQueryNode) -> Written {
        self.target(&delete.table)?;
        let mut tables = vec![Cow::Borrowed(&*delete.table)];
        tables.extend(delete.using_clauses.iter().map(Cow::Borrowed));
        self.within(tables, |writer| {
            let mut sql = format!("DELETE FROM {}", writer.table_ref(&delete.table, false)?);
            let mut using = Vec::with_capacity(delete.using_clauses.len());
            for table in &delete.using_clauses {
                using.push(writer.table_ref(table, false)?);
            }
            if !using.is_empty() {
                sql += &format!(" USING {}", using.join(", "));
            }
            if let Some(condition) = &delete.condition {
                sql += &format!(" WHERE {}", writer.filter(condition)?);
            }
            Ok(sql + &writer.returning(&delete.returning_list)?)
        })
    }
}
