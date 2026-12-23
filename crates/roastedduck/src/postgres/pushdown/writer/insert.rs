//! `INSERT`.
use roastedduck_ast::{
    AggregateHandling, Constraint, ExpressionListRef, InsertQueryNode, OnConflictAction, OnConflictInfo,
    ParsedExpressionKind, QualifiedName, QueryNode, QueryNodeKind, TableRef, TableRefKind, build,
};
use roastedduck_common::ByteString;
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{LogicalType, SchemaKey, Value};
use std::borrow::Cow;
use std::sync::Arc;

use super::names::{Column, Native, Table};
use super::{Conflict, Writer, Written, unsupported};
use crate::postgres::catalog::table::ColumnDefault;
use crate::postgres::identifier;
use crate::postgres::pushdown::constants::constant_value;

/// The rows of `INSERT … VALUES` (`InsertQueryNode::GetValuesList`).
fn values_list(insert: &InsertQueryNode) -> Option<&ExpressionListRef> {
    let node = &insert.select_statement.as_ref()?.node;
    let QueryNodeKind::Select(select) = &node.kind else {
        return None;
    };
    let is_plain = select.where_clause.is_none()
        && select.qualify.is_none()
        && select.having.is_none()
        && node.cte_map.map.is_empty()
        && node.modifiers.is_empty()
        && select.group_sets.is_empty()
        && select.aggregate_handling == AggregateHandling::StandardHandling;
    match (&*select.select_list, &select.from_table.kind) {
        ([column], TableRefKind::ExpressionList(list))
            if is_plain && matches!(column.kind, ParsedExpressionKind::Star(_)) =>
        {
            Some(list)
        }
        _ => None,
    }
}

/// The columns of `table` with these names, or all without names.
pub(super) fn target_columns<'t>(table: &'t Table, names: &[ByteString]) -> Written<Vec<&'t Column>> {
    if names.is_empty() {
        return Ok(table.columns.iter().collect());
    }
    names
        .iter()
        .map(|name| {
            table
                .column(name)
                .map_or_else(|| unsupported("INSERT column not found"), Ok)
        })
        .collect()
}

fn column_list(columns: &[&Column]) -> String {
    columns
        .iter()
        .map(|column| column.sql())
        .collect::<Vec<_>>()
        .join(", ")
}

impl<'q> Writer<'q> {
    pub(super) fn insert(&mut self, insert: &'q InsertQueryNode) -> Written {
        let Some(table) = self.table(&insert.qualified_name)? else {
            return unsupported("INSERT target table not found");
        };
        let columns = target_columns(&table, &insert.columns)?;
        // The server computes these. Values for them are not sent, and have to be NULL.
        let sent: Vec<_> = columns
            .iter()
            .copied()
            .filter(|column| column.default != ColumnDefault::Generated)
            .collect();
        let mut sql = format!("INSERT INTO {}", table.sql());
        let alias = insert.table_ref.as_ref().map(|table| &table.alias);
        if let Some(alias) = alias.filter(|alias| !alias.is_empty()) {
            sql += &format!(" AS {}", self.identifier(alias)?);
        }
        if !insert.default_values && !sent.is_empty() {
            sql += &format!(" ({})", column_list(&sent));
        }
        let values = values_list(insert);
        if insert.default_values {
            sql += " DEFAULT VALUES";
        } else if let Some(values) = values {
            sql += &self.inserted_rows(values, &columns, sent.is_empty())?;
        } else if let Some(select) = &insert.select_statement {
            sql += &self.inserted_query(&select.node, &columns)?;
        } else {
            return unsupported("INSERT without a source");
        }
        if let Some(on_conflict) = &insert.on_conflict_info {
            let binding = match alias.filter(|alias| !alias.is_empty()) {
                Some(alias) => self.identifier(alias)?,
                None => identifier(&table.name),
            };
            sql += &self.on_conflict(
                on_conflict,
                &table,
                binding,
                &sent,
                values.map(|values| (values, &*columns)),
            )?;
        }
        let target = match &insert.table_ref {
            Some(target) => Cow::Borrowed(&**target),
            None => Cow::Owned(build::base_table(insert.qualified_name.clone())),
        };
        self.within(vec![target], |writer| {
            Ok(sql + &writer.returning(&insert.returning_list)?)
        })
    }

    fn inserted_rows(
        &mut self,
        values: &'q ExpressionListRef,
        columns: &[&Column],
        is_empty: bool,
    ) -> Written {
        let mut rows = Vec::with_capacity(values.values.len());
        self.within(Vec::new(), |writer| {
            for row in &values.values {
                if row.len() != columns.len() {
                    return unsupported("INSERT column count mismatch");
                }
                let mut written = Vec::with_capacity(row.len());
                for (value, column) in row.iter().zip(columns) {
                    written.extend(writer.inserted(value, column)?);
                }
                rows.push(format!("({})", written.join(", ")));
            }
            Ok(())
        })?;
        if !is_empty {
            return Ok(format!(" VALUES {}", rows.join(", ")));
        }
        if rows.len() != 1 {
            return unsupported("INSERT of multiple rows of default values");
        }
        Ok(" DEFAULT VALUES".into())
    }

    fn inserted_query(&mut self, node: &'q QueryNode, columns: &[&Column]) -> Written {
        // A NULL among the rows would stand for the default.
        if columns.iter().any(|column| column.default != ColumnDefault::None) {
            return unsupported("INSERT ... SELECT into a column with a default");
        }
        let Some(types) = self.bound(node.clone()).map(|bound| bound.types) else {
            return unsupported("cannot determine the types of the inserted values");
        };
        if types.len() != columns.len() {
            return unsupported("INSERT column count mismatch");
        }
        let query = self.node(node)?;
        let is_same = |(source, column): (&LogicalType, &&Column)| {
            *source == column.ty && column.native == Native::Same
        };
        if types.iter().zip(columns).all(is_same) {
            return Ok(format!(" {query}"));
        }
        let mut values = Vec::with_capacity(columns.len());
        let mut aliases = Vec::with_capacity(columns.len());
        for (index, (source, column)) in types.iter().zip(columns).enumerate() {
            let alias = identifier(&format!("c{index}"));
            values.push(self.assigned(alias.clone(), source, column)?);
            aliases.push(alias);
        }
        Ok(format!(
            " SELECT {} FROM ({query}) AS \"insert_values\"({})",
            values.join(", "),
            aliases.join(", ")
        ))
    }

    fn on_conflict(
        &mut self,
        info: &'q OnConflictInfo,
        table: &Arc<Table>,
        binding: String,
        sent: &[&Column],
        values: Option<(&'q ExpressionListRef, &[&Column])>,
    ) -> Written {
        if info.action_type == OnConflictAction::Throw {
            return Ok(String::new());
        }
        let keys = if info.indexed_columns.is_empty() {
            // Without columns it is about the primary key, which the server has to be told if
            // it is to update.
            if info.action_type == OnConflictAction::Nothing {
                Vec::new()
            } else {
                primary_key(table)
            }
        } else {
            target_columns(table, &info.indexed_columns)?
        };
        let mut sql = " ON CONFLICT".to_owned();
        if !keys.is_empty() {
            sql += &format!(" ({})", column_list(&keys));
        }
        if info.action_type == OnConflictAction::Nothing {
            return Ok(sql + " DO NOTHING");
        }
        if keys.is_empty() {
            return unsupported("ON CONFLICT DO UPDATE without a primary key");
        }
        let Some((values, columns)) = values else {
            return unsupported("ON CONFLICT DO UPDATE with a query");
        };
        self.check_distinct_keys(values, columns, &keys)?;
        if info.action_type == OnConflictAction::Replace {
            let set: Vec<_> = sent
                .iter()
                .filter(|column| !keys.iter().any(|key| std::ptr::eq(*key, **column)))
                .map(|column| format!("{0} = \"excluded\".{0}", column.sql()))
                .collect();
            return Ok(if set.is_empty() {
                sql + " DO NOTHING"
            } else {
                format!("{sql} DO UPDATE SET {}", set.join(", "))
            });
        }
        let Some(set_info) = &info.set_info else {
            return unsupported("ON CONFLICT DO UPDATE without values");
        };
        let schema = SchemaKey::new(&table.schema);
        let existing = build::base_table(QualifiedName::from_parts(
            ByteString::new(),
            &schema,
            &*table.name,
        ));
        let excluded = TableRef {
            alias: "excluded".into(),
            ..existing.clone()
        };
        self.conflict = Some(Conflict {
            table: table.clone(),
            binding,
            depth: self.depth,
        });
        let update = self.within(vec![Cow::Owned(existing), Cow::Owned(excluded)], |writer| {
            let mut sql = format!("{sql} DO UPDATE SET {}", writer.set_clause(set_info, table)?);
            if let Some(condition) = &set_info.condition {
                sql += &format!(" WHERE {}", writer.filter(condition)?);
            }
            Ok(sql)
        })?;
        self.conflict = None;
        Ok(update)
    }

    /// The server fails if a statement would update a row twice. Here the last one counts.
    fn check_distinct_keys(
        &self,
        values: &ExpressionListRef,
        columns: &[&Column],
        keys: &[&Column],
    ) -> Written<()> {
        let mut known: Vec<Vec<Value>> = Vec::new();
        for row in &values.values {
            let mut key = Vec::with_capacity(keys.len());
            for column in keys {
                let Some(index) = columns
                    .iter()
                    .position(|inserted| std::ptr::eq(*inserted, *column))
                else {
                    return unsupported("ON CONFLICT column is not inserted");
                };
                let value = row.get(index).and_then(constant_value);
                let value =
                    value.and_then(|value| value.try_cast_as(&self.context.casts, &column.ty, false).ok());
                let Some(value) = value else {
                    return unsupported("ON CONFLICT DO UPDATE with non-constant keys");
                };
                key.push(value);
            }
            let is_same = |other: &Vec<Value>| {
                key.iter()
                    .zip(other)
                    .all(|(left, right)| !left.is_null() && left == right)
            };
            if known.iter().any(is_same) {
                return unsupported("ON CONFLICT DO UPDATE with duplicate keys");
            }
            known.push(key);
        }
        Ok(())
    }
}

fn primary_key(table: &Table) -> Vec<&Column> {
    let mut columns = Vec::new();
    for constraint in &table.constraints {
        if let Constraint::Unique(unique) = constraint
            && unique.is_primary_key
        {
            let index = usize::try_from(unique.index.0).ok();
            match index.and_then(|index| table.columns.get(index)) {
                Some(column) => columns.push(column),
                None => columns.extend(unique.columns.iter().filter_map(|name| table.column(name))),
            }
        }
    }
    columns
}
