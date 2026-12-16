//! `RemotePushdownOptimizer::StripCatalogName` (DuckDB 2.0.1 `remote_pushdown_optimizer.cpp`),
//! as `Binder::BindCreateViewInfo` uses it: a view's references to its own catalog resolve
//! through the view's search path anyway, so the qualifier is dropped and the view keeps
//! working when its database is attached under another alias.
//!
//! The walk is C++'s, not the generic one of [`roastedduck_ast::visit`]: it leaves `AT`
//! clauses, PIVOT and SHOW refs, INSERT's table ref and the CTE payload aggregates as they
//! are, as 2.0.1 does.

use roastedduck_ast::visit::{VisitorMut, walk_expression};
use roastedduck_ast::{
    CommonTableExpressionMap, ParsedExpression, ParsedExpressionKind, QualifiedName, QueryNode,
    QueryNodeKind, ResultModifier, TableRef, TableRefKind, UpdateSetInfo,
};
use roastedduck_common::ByteString;

/// Drops the catalog `catalog` from the names in a view's query.
pub(crate) fn strip_catalog_name(node: &mut QueryNode, catalog: &[u8]) {
    StripCatalog { catalog }.visit_query_node(node);
}

struct StripCatalog<'a> {
    catalog: &'a [u8],
}

impl StripCatalog<'_> {
    /// `Identifier` comparison: case-insensitive (`StringUtil::CIEquals`).
    fn is_catalog(&self, name: &ByteString) -> bool {
        name.as_bytes().eq_ignore_ascii_case(self.catalog)
    }

    /// `StripCatalogFromName`: a two-part name (`db.t`) parses as schema.name, so the catalog
    /// can sit in either slot.
    fn strip_name(&self, name: &mut QualifiedName) {
        if self.is_catalog(name.catalog()) {
            name.strip_catalog();
        } else if name.catalog().is_empty() && self.is_catalog(name.schema()) {
            *name = QualifiedName::new(name.name().clone());
        }
    }

    /// The function, window and type form: the whole schema path, which a nested schema
    /// makes longer than one schema, stays when the catalog goes.
    fn strip_function_name(&self, name: &mut QualifiedName) {
        if self.is_catalog(name.catalog()) {
            *name = name.with_catalog(ByteString::new());
        } else if name.catalog().is_empty() && self.is_catalog(name.schema()) {
            *name = QualifiedName::new(name.name().clone());
        }
    }

    fn strip_all(&mut self, expressions: &mut [ParsedExpression]) {
        for expression in expressions {
            self.visit_expression(expression);
        }
    }

    fn strip_optional(&mut self, expression: &mut Option<Box<ParsedExpression>>) {
        if let Some(expression) = expression {
            self.visit_expression(expression);
        }
    }

    /// Each CTE's query and its `USING KEY` targets.
    fn strip_cte_map(&mut self, cte_map: &mut CommonTableExpressionMap) {
        for (_, cte) in cte_map.map.iter_mut() {
            self.visit_query_node(&mut cte.query_node);
            self.strip_all(&mut cte.key_targets);
        }
    }

    fn strip_modifiers(&mut self, modifiers: &mut [ResultModifier]) {
        for modifier in modifiers {
            match modifier {
                ResultModifier::Order(order) => {
                    for order in &mut order.orders {
                        self.visit_expression(&mut order.expression);
                    }
                }
                ResultModifier::Limit(limit) => {
                    self.strip_optional(&mut limit.limit);
                    self.strip_optional(&mut limit.offset);
                }
                ResultModifier::Distinct(distinct) => self.strip_all(&mut distinct.distinct_on_targets),
            }
        }
    }

    fn strip_set_info(&mut self, set_info: &mut UpdateSetInfo) {
        self.strip_optional(&mut set_info.condition);
        self.strip_all(&mut set_info.expressions);
    }
}

impl VisitorMut for StripCatalog<'_> {
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        match &mut expression.kind {
            // `catalog.table.col` and longer: only the catalog goes (the trailing names may be
            // struct fields); a two-part name is table.col or column.field, never a catalog.
            ParsedExpressionKind::ColumnRef(column) => {
                if column.column_names.len() >= 3 && self.is_catalog(&column.column_names[0]) {
                    column.column_names.remove(0);
                }
                return;
            }
            ParsedExpressionKind::Function(function) => {
                self.strip_function_name(&mut function.qualified_name);
            }
            ParsedExpressionKind::Window(window) => self.strip_function_name(&mut window.qualified_name),
            // The cast target is not an expression child.
            ParsedExpressionKind::Cast(cast) => self.visit_expression(&mut cast.cast_type),
            ParsedExpressionKind::Type(ty) => self.strip_function_name(&mut ty.qualified_name),
            _ => {}
        }
        walk_expression(self, expression);
    }

    fn visit_query_node(&mut self, node: &mut QueryNode) {
        if matches!(node.kind, QueryNodeKind::Copy(_)) {
            return;
        }
        self.strip_cte_map(&mut node.cte_map);
        match &mut node.kind {
            QueryNodeKind::Select(select) => {
                self.visit_table_ref(&mut select.from_table);
                self.strip_all(&mut select.select_list);
                self.strip_optional(&mut select.where_clause);
                self.strip_all(&mut select.group_expressions);
                self.strip_optional(&mut select.having);
                self.strip_optional(&mut select.qualify);
                self.strip_modifiers(&mut node.modifiers);
            }
            QueryNodeKind::SetOperation(set_operation) => {
                for child in &mut set_operation.children {
                    self.visit_query_node(child);
                }
                self.strip_modifiers(&mut node.modifiers);
            }
            QueryNodeKind::RecursiveCte(cte) => {
                self.strip_all(&mut cte.key_targets);
                self.strip_modifiers(&mut node.modifiers);
                self.visit_query_node(&mut cte.left);
                self.visit_query_node(&mut cte.right);
            }
            QueryNodeKind::Insert(insert) => {
                self.strip_name(&mut insert.qualified_name);
                if let Some(select) = &mut insert.select_statement {
                    self.visit_query_node(&mut select.node);
                }
                if let Some(on_conflict) = &mut insert.on_conflict_info {
                    self.strip_optional(&mut on_conflict.condition);
                    if let Some(set_info) = &mut on_conflict.set_info {
                        self.strip_set_info(set_info);
                    }
                }
                self.strip_all(&mut insert.returning_list);
            }
            QueryNodeKind::Delete(delete) => {
                self.visit_table_ref(&mut delete.table);
                self.strip_optional(&mut delete.condition);
                for using in &mut delete.using_clauses {
                    self.visit_table_ref(using);
                }
                self.strip_all(&mut delete.returning_list);
            }
            QueryNodeKind::Update(update) => {
                self.visit_table_ref(&mut update.table);
                if let Some(from) = &mut update.from_table {
                    self.visit_table_ref(from);
                }
                self.strip_set_info(&mut update.set_info);
                self.strip_all(&mut update.returning_list);
            }
            QueryNodeKind::Merge(merge) => {
                self.visit_table_ref(&mut merge.target);
                self.visit_table_ref(&mut merge.source);
                self.strip_optional(&mut merge.join_condition);
                for (_, actions) in merge.actions.iter_mut() {
                    for action in actions {
                        self.strip_optional(&mut action.condition);
                        if let Some(update) = &mut action.update_info {
                            self.strip_set_info(update);
                        }
                        self.strip_all(&mut action.expressions);
                    }
                }
                self.strip_all(&mut merge.returning_list);
            }
            QueryNodeKind::Copy(_) => {}
        }
    }

    fn visit_table_ref(&mut self, table_ref: &mut TableRef) {
        match &mut table_ref.kind {
            TableRefKind::BaseTable(base) => self.strip_name(&mut base.qualified_name),
            TableRefKind::Join(join) => {
                self.visit_table_ref(&mut join.left);
                self.visit_table_ref(&mut join.right);
                self.strip_optional(&mut join.condition);
            }
            TableRefKind::Subquery(subquery) => self.visit_query_node(&mut subquery.subquery.node),
            TableRefKind::TableFunction(function) => self.visit_expression(&mut function.function),
            TableRefKind::ExpressionList(list) => {
                for row in &mut list.values {
                    self.strip_all(row);
                }
            }
            _ => {}
        }
    }
}
