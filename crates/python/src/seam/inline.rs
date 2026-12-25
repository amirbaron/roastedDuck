//! Writes every registry name a query reads as a copy of the table the name stands for.
//!
//! A Python object's scan, the rows of a result and a relation's text then travel inside the
//! query, which is what a view's catalog entry has to hold to own its sources: a name would leave
//! the view reading a registry entry that its transaction does not govern.

use super::view::registered_source;
use crate::engine::sources::SourceRegistry;
use crate::files::OBJECT_STORE_PROTOCOL;
use roastedduck_ast::visit::{self, VisitorMut};
use roastedduck_ast::{
    LiteralKind, ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind, SelectStatement,
    SubqueryRef, TableRef, TableRefKind,
};
use roastedduck_common::{ByteString, Error, Result, stack};
use roastedduck_parser::build;
use roastedduck_planner::ClientContext;

pub struct SourceInliner<'a> {
    context: &'a ClientContext,
    registry: &'a SourceRegistry,
    /// The names of the common table expressions in scope where the walk stands.
    scope: Vec<ByteString>,
    /// Whether the query reads a Python object or a file of the object store, which live only in
    /// this process and which no database file can store.
    pub reads_process: bool,
    /// Whether the query reads rows held in this process.
    pub reads_rows: bool,
    failure: Option<Error>,
}

impl<'a> SourceInliner<'a> {
    pub fn new(context: &'a ClientContext, registry: &'a SourceRegistry) -> Self {
        Self {
            context,
            registry,
            scope: Vec::new(),
            reads_process: false,
            reads_rows: false,
            failure: None,
        }
    }

    pub fn run(&mut self, query: &mut SelectStatement) -> Result<()> {
        self.visit_query_node(&mut query.node);
        self.failure.take().map_or(Ok(()), Err)
    }

    fn is_shadowed(&self, name: &[u8]) -> bool {
        self.scope
            .iter()
            .any(|defined| defined.eq_ignore_ascii_case(name))
    }

    fn read_table(&mut self, reference: &mut TableRef) -> Result<()> {
        let TableRefKind::BaseTable(base) = &mut reference.kind else {
            return Ok(());
        };
        let name = base.qualified_name.name().clone();
        if base.qualified_name.path.len() != 1 || self.is_shadowed(&name) {
            return Ok(());
        }
        if !SourceRegistry::is_source_name(&name) {
            // A view `register()` made stays a name here, and counts as what its source is.
            if registered_source(self.context, &name)?
                .is_some_and(|source| !matches!(source.kind, TableRefKind::Subquery(_)))
            {
                self.reads_process = true;
            }
            return Ok(());
        }
        let text = String::from_utf8_lossy(&name);
        let Some(mut copy) = self.registry.lookup(&text) else {
            return self.registry.check_released(&text);
        };
        // A relation's text is walked for what it reads in turn.
        match copy.kind {
            TableRefKind::ColumnData(_) => self.reads_rows = true,
            TableRefKind::Subquery(_) => {}
            _ => self.reads_process = true,
        }
        // The query refers to the source by its name, so the copy keeps answering to it.
        if copy.alias.is_empty() {
            copy.alias = if reference.alias.is_empty() {
                name
            } else {
                reference.alias.clone()
            };
        }
        if copy.sample.is_none() {
            copy.sample = reference.sample.take();
        }
        let aliases = std::mem::take(&mut base.column_name_alias);
        *reference = if aliases.is_empty() {
            copy
        } else {
            with_column_aliases(copy, aliases)
        };
        Ok(())
    }
}

/// The table with its columns renamed. A table function or a subquery takes the names itself;
/// anything else is read through a subquery that takes them.
fn with_column_aliases(mut table: TableRef, aliases: Vec<ByteString>) -> TableRef {
    match &mut table.kind {
        TableRefKind::TableFunction(function) => function.column_name_alias = aliases,
        TableRefKind::Subquery(subquery) => subquery.column_name_alias = aliases,
        _ => {
            let alias = table.alias.clone();
            table = build::table_ref(TableRefKind::Subquery(SubqueryRef {
                subquery: Box::new(select_all(table)),
                column_name_alias: aliases,
            }));
            table.alias = alias;
        }
    }
    table
}

/// `SELECT * FROM table`.
pub fn select_all(table: TableRef) -> SelectStatement {
    let mut select = build::select_node();
    select.select_list = vec![build::star()];
    select.from_table = Box::new(table);
    build::select_statement(build::query_node(QueryNodeKind::Select(Box::new(select))))
}

/// Finds a string that names a file of the object store.
struct StoredFiles(bool);

impl VisitorMut for StoredFiles {
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        if let ParsedExpressionKind::Constant(constant) = &expression.kind
            && constant.literal.kind == LiteralKind::String
            && constant
                .literal
                .text
                .strip_prefix(OBJECT_STORE_PROTOCOL.as_bytes())
                .is_some_and(|rest| rest.starts_with(b"://"))
        {
            self.0 = true;
        }
        stack::grow(|| visit::walk_expression(self, expression));
    }
}

impl VisitorMut for SourceInliner<'_> {
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        stack::grow(|| visit::walk_expression(self, expression));
    }

    fn visit_query_node(&mut self, node: &mut QueryNode) {
        if !matches!(
            node.kind,
            QueryNodeKind::Select(_) | QueryNodeKind::SetOperation(_) | QueryNodeKind::RecursiveCte(_)
        ) {
            self.failure.get_or_insert_with(|| {
                Error::not_implemented(
                    "A view over Python sources cannot be created from this kind of statement",
                )
            });
            return;
        }
        let outer = self.scope.len();
        // A name a common table expression defines is never a registry entry, from where the
        // engine lets it be read: the later expressions and the node, and its own body only when
        // that is recursive.
        let mut expressions = std::mem::take(&mut node.cte_map);
        for (name, expression) in expressions.map.iter_mut() {
            let recursive = matches!(expression.query_node.kind, QueryNodeKind::RecursiveCte(_));
            if recursive {
                self.scope.push(name.clone());
            }
            self.visit_query_node(&mut expression.query_node);
            if !recursive {
                self.scope.push(name.clone());
            }
        }
        stack::grow(|| visit::walk_query_node(self, node));
        node.cte_map = expressions;
        self.scope.truncate(outer);
    }

    fn visit_table_ref(&mut self, reference: &mut TableRef) {
        if let TableRefKind::TableFunction(function) = &mut reference.kind {
            let mut files = StoredFiles(false);
            files.visit_expression(&mut function.function);
            self.reads_process |= files.0;
        }
        if let Err(error) = self.read_table(reference) {
            self.failure.get_or_insert(error);
            return;
        }
        // A copy can read other entries: a relation's text, or the input of a map.
        if let TableRefKind::BaseTable(_) = reference.kind {
            return;
        }
        if let TableRefKind::TableFunction(function) = &mut reference.kind {
            stack::grow(|| self.visit_expression(&mut function.function));
            return;
        }
        stack::grow(|| visit::walk_table_ref(self, reference));
    }
}
