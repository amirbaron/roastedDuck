//! Writes a statement for the server so that it has the result there that it has here
//! (`postgres_sql_writer.cpp`).
//!
//! What a statement means can depend on the types of its columns, so parts of it are bound here
//! while it is written. If that shows that the server cannot run it, it runs here instead.
use roastedduck_ast::{
    CommonTableExpressionInfo, ParsedExpression, QueryNode, QueryNodeKind, SqlStatementKind, TableRef,
};
use roastedduck_common::{ByteString, Error};
use roastedduck_planner::ClientContext;
use roastedduck_types::LogicalType;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::postgres::catalog::PgCatalog;
use crate::postgres::settings;

mod aggregate;
mod comparison;
mod dates;
mod definition;
mod expression;
mod infer;
mod insert;
mod math;
mod merge;
mod modify;
mod names;
mod ordering;
mod qualify;
mod read;
mod scalar;
mod select;
mod table;
mod types;
mod window;

pub(super) use qualify::qualify_tables;

use names::{Names, Table};

/// Why a statement was not written.
#[derive(Debug)]
pub(super) enum Failure {
    /// The server has nothing that means the same.
    NotSupported(String),
    Failed(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Failed(error)
    }
}

type Written<T = String> = Result<T, Failure>;

fn unsupported<T>(reason: impl Into<String>) -> Written<T> {
    Err(Failure::NotSupported(reason.into()))
}

/// The server's names are text.
fn text(name: &[u8]) -> Written<&str> {
    std::str::from_utf8(name).or_else(|_| unsupported("a name that is not UTF-8"))
}

/// What the catalog has to read again after a statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::postgres) enum Changed {
    Table,
    /// All tables of the schema.
    Tables,
    Index,
    Type,
    Schema,
}

/// A statement for the server.
#[derive(Debug, Default)]
pub(super) struct Statement {
    /// Statements to run before it, in the same transaction.
    pub before: Vec<String>,
    pub sql: String,
    /// Whether its result is how many rows it has changed.
    pub counts_rows: bool,
    /// Whether the server has to have the time zone of the client.
    pub needs_time_zone: bool,
    /// What it changes, with the names of the schema and the entry.
    pub changed: Vec<(Changed, String, String)>,
}

#[allow(clippy::struct_excessive_bools, reason = "they do not depend on each other")]
struct Writer<'q> {
    context: &'q Arc<ClientContext>,
    catalog: &'q PgCatalog,
    /// The server orders strings as they are ordered here.
    binary_collation: bool,
    /// A numeric that is not a number is read as NULL.
    nan_is_null: bool,
    names: Names,
    /// The CTEs that can be named where the writer is.
    ctes: Vec<(&'q ByteString, &'q CommonTableExpressionInfo)>,
    /// The tables of each query around where the writer is.
    scopes: Vec<Vec<Cow<'q, TableRef>>>,
    needs_iso_dates: bool,
    needs_time_zone: bool,
    /// The types that were found, by the address of the expression.
    types: HashMap<usize, Option<LogicalType>>,
    /// The addresses of the queries whose columns are those of the result, and their types.
    results: HashSet<usize>,
    result_types: Vec<LogicalType>,
    depth: usize,
    conflict: Option<Conflict>,
    unnamed_subqueries: usize,
}

/// The `ON CONFLICT DO UPDATE` that is written.
#[derive(Clone, Debug)]
struct Conflict {
    table: Arc<Table>,
    /// The name of the table there.
    binding: String,
    depth: usize,
}

fn address<T>(node: &T) -> usize {
    std::ptr::from_ref(node).addr()
}

/// Writes a query or a change of rows. `types` are those of its result here.
pub(super) fn query(
    context: &Arc<ClientContext>,
    catalog: &PgCatalog,
    node: &QueryNode,
    types: Vec<LogicalType>,
) -> Written<Statement> {
    let mut writer = Writer::new(context, catalog);
    writer.collect_names(node)?;
    writer.collect_results(node);
    writer.result_types = types;
    let sql = writer.node(node)?;
    Ok(writer.finish(Statement {
        sql,
        ..Statement::default()
    }))
}

/// Writes a change of the catalog.
pub(super) fn definition(
    context: &Arc<ClientContext>,
    catalog: &PgCatalog,
    statement: &SqlStatementKind,
) -> Written<Statement> {
    let mut writer = Writer::new(context, catalog);
    let written = writer.definition(statement)?;
    Ok(writer.finish(written))
}

impl<'q> Writer<'q> {
    fn new(context: &'q Arc<ClientContext>, catalog: &'q PgCatalog) -> Self {
        Self {
            context,
            catalog,
            binary_collation: catalog
                .pushdown_server()
                .is_none_or(|server| server.binary_collation),
            nan_is_null: settings::type_options(&context.function_client).numeric_nan_as_null,
            names: Names::default(),
            ctes: Vec::new(),
            scopes: Vec::new(),
            needs_iso_dates: false,
            needs_time_zone: false,
            types: HashMap::new(),
            results: HashSet::new(),
            result_types: Vec::new(),
            depth: 0,
            conflict: None,
            unnamed_subqueries: 0,
        }
    }

    fn finish(&self, mut statement: Statement) -> Statement {
        statement.needs_time_zone = self.needs_time_zone;
        if self.needs_iso_dates {
            // It holds until the end of the transaction.
            statement.before.push("SET LOCAL DateStyle = 'ISO'".into());
        }
        statement
    }

    fn collect_results(&mut self, node: &QueryNode) {
        match &node.kind {
            QueryNodeKind::Select(_) => {
                self.results.insert(address(node));
            }
            QueryNodeKind::SetOperation(operation) => {
                for child in &operation.children {
                    self.collect_results(child);
                }
            }
            _ => {}
        }
    }

    fn node(&mut self, node: &'q QueryNode) -> Written {
        self.depth += 1;
        let outer = self.ctes.len();
        let ctes = self.cte_list(&node.cte_map)?;
        let sql = roastedduck_common::stack::grow(|| match &node.kind {
            QueryNodeKind::Select(select) => self.select(node, select),
            QueryNodeKind::SetOperation(operation) => self.set_operation(node, operation),
            QueryNodeKind::RecursiveCte(cte) => self.recursive_cte(node, cte),
            QueryNodeKind::Update(update) => self.update(update),
            QueryNodeKind::Delete(delete) => self.delete(delete),
            QueryNodeKind::Insert(insert) => self.insert(insert),
            QueryNodeKind::Merge(merge) => self.merge(merge),
            QueryNodeKind::Copy(_) => unsupported("COPY"),
        })?;
        self.ctes.truncate(outer);
        self.depth -= 1;
        Ok(ctes + &sql)
    }

    /// Writes with the tables of another query in reach.
    fn within<T>(
        &mut self,
        tables: Vec<Cow<'q, TableRef>>,
        write: impl FnOnce(&mut Self) -> Written<T>,
    ) -> Written<T> {
        self.scopes.push(tables);
        let written = write(self)?;
        self.scopes.pop();
        Ok(written)
    }

    fn list(&mut self, expressions: impl IntoIterator<Item = &'q ParsedExpression>) -> Written {
        let mut parts = Vec::new();
        for expression in expressions {
            parts.push(self.expression(expression)?);
        }
        Ok(parts.join(", "))
    }
}
