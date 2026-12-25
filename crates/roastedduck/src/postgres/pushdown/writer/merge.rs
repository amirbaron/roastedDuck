//! `MERGE INTO`.
use roastedduck_ast::{MergeActionCondition, MergeActionType, MergeIntoAction, MergeQueryNode, TableRefKind};
use std::borrow::Cow;

use super::insert::target_columns;
use super::names::Table;
use super::{Writer, Written, unsupported};

impl<'q> Writer<'q> {
    pub(super) fn merge(&mut self, merge: &'q MergeQueryNode) -> Written {
        let table = self.target(&merge.target)?;
        let tables = vec![Cow::Borrowed(&*merge.target), Cow::Borrowed(&*merge.source)];
        self.within(tables, |writer| {
            let mut sql = format!(
                "MERGE INTO {} USING {} ON {}",
                writer.table_ref(&merge.target, false)?,
                writer.table_ref(&merge.source, false)?,
                writer.merge_condition(merge)?
            );
            for (matched, actions) in merge.actions.iter() {
                for action in actions {
                    sql += match matched {
                        MergeActionCondition::WhenMatched => " WHEN MATCHED",
                        MergeActionCondition::WhenNotMatchedByTarget => " WHEN NOT MATCHED",
                        MergeActionCondition::WhenNotMatchedBySource => " WHEN NOT MATCHED BY SOURCE",
                    };
                    if let Some(condition) = &action.condition {
                        sql += &format!(" AND {}", writer.filter(condition)?);
                    }
                    sql += &format!(" THEN {}", writer.merge_action(action, &table)?);
                }
            }
            Ok(sql + &writer.returning(&merge.returning_list)?)
        })
    }

    fn merge_condition(&mut self, merge: &'q MergeQueryNode) -> Written {
        if let Some(condition) = &merge.join_condition {
            return self.filter(condition);
        }
        if merge.using_columns.is_empty() {
            return Ok("TRUE".into());
        }
        // The server has no `USING` here.
        let target = match &merge.target.kind {
            TableRefKind::BaseTable(base) if merge.target.alias.is_empty() => base.qualified_name.name(),
            _ => &merge.target.alias,
        };
        if merge.source.alias.is_empty() {
            return unsupported("MERGE USING with an unnamed source");
        }
        let (target, source) = (self.identifier(target)?, self.identifier(&merge.source.alias)?);
        let mut parts = Vec::with_capacity(merge.using_columns.len());
        for column in &merge.using_columns {
            let column = self.identifier(column)?;
            parts.push(format!("{target}.{column} = {source}.{column}"));
        }
        Ok(parts.join(" AND "))
    }

    fn merge_action(&mut self, action: &'q MergeIntoAction, table: &Table) -> Written {
        match action.action_type {
            MergeActionType::MergeUpdate => match &action.update_info {
                Some(update) => Ok(format!("UPDATE SET {}", self.set_clause(update, table)?)),
                None => unsupported("MERGE UPDATE without values"),
            },
            MergeActionType::MergeDelete => Ok("DELETE".into()),
            MergeActionType::MergeDoNothing => Ok("DO NOTHING".into()),
            MergeActionType::MergeInsert if action.default_values => Ok("INSERT DEFAULT VALUES".into()),
            MergeActionType::MergeInsert => {
                let columns = target_columns(table, &action.insert_columns)?;
                if columns.len() != action.expressions.len() {
                    return unsupported("MERGE INSERT column count mismatch");
                }
                let mut names = Vec::with_capacity(columns.len());
                let mut values = Vec::with_capacity(columns.len());
                for (column, value) in columns.into_iter().zip(&action.expressions) {
                    if let Some(value) = self.inserted(value, column)? {
                        names.push(column.sql());
                        values.push(value);
                    }
                }
                if names.is_empty() {
                    return Ok("INSERT DEFAULT VALUES".into());
                }
                Ok(format!(
                    "INSERT ({}) VALUES ({})",
                    names.join(", "),
                    values.join(", ")
                ))
            }
            MergeActionType::MergeError => unsupported("a kind of MERGE action"),
        }
    }
}
