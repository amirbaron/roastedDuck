//! Whether the server can run a definition. It is known before the statement is written, as it
//! cannot run here instead if that turns out to be impossible.
use roastedduck_ast::children::{Part, children};
use roastedduck_ast::{
    AlterInfo, AlterInfoKind, AlterTableInfo, CatalogType, ColumnDefinition, CreateInfo, CreateInfoKind,
    OnCreateConflict, ParsedExpressionKind, QueryNode, SqlStatementKind, TableColumnType, TableRefKind,
};
use roastedduck_types::TypeInfo;

use super::super::constants::{builtin_type, constant_value, interval_literal, supports_cast_to};
use super::query::table_names;
use super::{Server, functions};

impl Server {
    pub(in crate::postgres::pushdown) fn supports_statement(&self, statement: &SqlStatementKind) -> bool {
        if self.read_only {
            return false;
        }
        match statement {
            SqlStatementKind::Create(info) => self.supports_create(info),
            SqlStatementKind::Drop(info) => {
                let path = roastedduck_ast::QualifiedName::from_parts(
                    info.catalog.clone(),
                    &info.schema,
                    info.name.clone(),
                );
                path.path.len() <= 2
                    && matches!(
                        info.catalog_type,
                        CatalogType::TableEntry
                            | CatalogType::ViewEntry
                            | CatalogType::IndexEntry
                            | CatalogType::SequenceEntry
                            | CatalogType::TypeEntry
                    )
            }
            SqlStatementKind::Alter(info) => supports_alter(info),
            _ => false,
        }
    }

    fn supports_create(&self, info: &CreateInfo) -> bool {
        if info.temporary {
            return false;
        }
        let replaces = info.on_conflict == OnCreateConflict::ReplaceOnConflict;
        // The query would run even if there is the table, and there is no such view.
        if !replaces && info.on_conflict != OnCreateConflict::ErrorOnConflict {
            return false;
        }
        let query = match &info.kind {
            CreateInfoKind::Table(table) => {
                let is_plain = table.partition_keys.is_empty()
                    && table.sort_keys.is_empty()
                    && table.options.iter().next().is_none();
                // Without a query the catalog sends the statement, and keeps what it says.
                let Some(query) = table.query.as_ref().filter(|_| is_plain) else {
                    return false;
                };
                // The table is dropped before the query runs.
                if replaces && table_names(&query.node).contains(&table.table.to_ascii_lowercase()) {
                    return false;
                }
                &query.node
            }
            CreateInfoKind::View(view) => &view.query.node,
            _ => return false,
        };
        self.supports_whole_statement_query(query)
    }

    fn supports_whole_statement_query(&self, node: &QueryNode) -> bool {
        let without_help = Self {
            writer_orders: false,
            ..*self
        };
        without_help.supports_whole_query(node)
    }

    /// Whether the server can run a part of a statement and all parts below it, whatever the
    /// types of its columns are.
    pub(super) fn supports_whole(&self, part: Part<'_>) -> bool {
        let is_supported = match part {
            Part::Query(node) => return self.supports_whole_query(node),
            Part::Table(table) => {
                super::supports_table(table) && !matches!(table.kind, TableRefKind::TableFunction(_))
            }
            Part::Expression(expression) => {
                let name = match &expression.kind {
                    ParsedExpressionKind::Function(function) => Some(function.function_name()),
                    ParsedExpressionKind::Window(window) => Some(window.function_name()),
                    ParsedExpressionKind::Cast(_) if constant_value(expression).is_none() => return false,
                    _ => None,
                };
                if interval_literal(expression).is_some() {
                    return true;
                }
                let depends_on_types = name.is_some_and(|name| {
                    std::str::from_utf8(name).map_or(true, |name| {
                        functions::depends_on_types(&name.to_ascii_lowercase())
                    })
                });
                self.supports_expression(expression) && !depends_on_types
            }
        };
        is_supported && children(part).into_iter().all(|child| self.supports_whole(child))
    }
}

fn supports_alter(info: &AlterInfo) -> bool {
    let AlterInfoKind::AlterTable(change) = &info.kind else {
        return false;
    };
    match change {
        AlterTableInfo::RenameTable(_)
        | AlterTableInfo::RenameColumn(_)
        | AlterTableInfo::RemoveColumn(_) => true,
        AlterTableInfo::SetNotNull(change) => change.column_path.len() == 1,
        AlterTableInfo::DropNotNull(change) => change.column_path.len() == 1,
        AlterTableInfo::AddColumn(change) => supports_new_column(&change.new_column),
        _ => false,
    }
}

/// The existing rows get the default of a new column from the client.
fn supports_new_column(column: &ColumnDefinition) -> bool {
    if column.expression.is_some() || column.category == TableColumnType::Generated {
        return false;
    }
    let ty = &column.logical_type;
    match ty.info() {
        Some(TypeInfo::Unbound(info)) => roastedduck_ast::type_expression_from_unbound(info)
            .ok()
            .and_then(|name| builtin_type(&name))
            .is_some_and(|ty| supports_cast_to(&ty)),
        _ => supports_cast_to(ty),
    }
}
