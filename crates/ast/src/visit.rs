//! Walking a parse tree mutably (DuckDB's `ParsedExpressionIterator`).
//!
//! Implement [`VisitorMut`], override the `visit_*` methods of interest, and call the
//! matching `walk_*` function from them to continue into the children:
//!
//! ```
//! use roastedduck_ast::visit::{VisitorMut, walk_table_ref};
//! use roastedduck_ast::TableRef;
//!
//! /// Drops all table aliases.
//! struct ClearAliases;
//!
//! impl VisitorMut for ClearAliases {
//!     fn visit_table_ref(&mut self, table_ref: &mut TableRef) {
//!         table_ref.alias.clear();
//!         walk_table_ref(self, table_ref);
//!     }
//! }
//! ```

use crate::{
    CommonTableExpressionMap, OrderByNode, ParsedExpression, ParsedExpressionKind, PivotColumn, QueryNode,
    QueryNodeKind, ResultModifier, SelectStatement, TableRef, TableRefKind,
};

/// A mutable visit of expressions, query nodes and table refs, including those nested
/// in subqueries, CTEs, joins and set operations.
pub trait VisitorMut {
    /// Visits an expression; the default continues into its children.
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        walk_expression(self, expression);
    }

    /// Visits a query node; the default continues into its children.
    fn visit_query_node(&mut self, node: &mut QueryNode) {
        walk_query_node(self, node);
    }

    /// Visits a table ref; the default continues into its children.
    fn visit_table_ref(&mut self, table_ref: &mut TableRef) {
        walk_table_ref(self, table_ref);
    }
}

fn visit_all<V: VisitorMut + ?Sized>(visitor: &mut V, expressions: &mut [ParsedExpression]) {
    for expression in expressions {
        visitor.visit_expression(expression);
    }
}

fn visit_optional<V: VisitorMut + ?Sized>(visitor: &mut V, expression: &mut Option<Box<ParsedExpression>>) {
    if let Some(expression) = expression {
        visitor.visit_expression(expression);
    }
}

fn visit_orders<V: VisitorMut + ?Sized>(visitor: &mut V, orders: &mut [OrderByNode]) {
    for order in orders {
        visitor.visit_expression(&mut order.expression);
    }
}

fn visit_statement<V: VisitorMut + ?Sized>(visitor: &mut V, statement: &mut SelectStatement) {
    visitor.visit_query_node(&mut statement.node);
}

/// Visits the children of an expression.
pub fn walk_expression<V: VisitorMut + ?Sized>(visitor: &mut V, expression: &mut ParsedExpression) {
    match &mut expression.kind {
        ParsedExpressionKind::Between(between) => {
            visitor.visit_expression(&mut between.input);
            visitor.visit_expression(&mut between.lower);
            visitor.visit_expression(&mut between.upper);
        }
        ParsedExpressionKind::Case(case) => {
            for check in &mut case.case_checks {
                visitor.visit_expression(&mut check.when_expr);
                visitor.visit_expression(&mut check.then_expr);
            }
            visitor.visit_expression(&mut case.else_expr);
        }
        ParsedExpressionKind::Cast(cast) => visitor.visit_expression(&mut cast.child),
        ParsedExpressionKind::Collate(collate) => visitor.visit_expression(&mut collate.child),
        ParsedExpressionKind::Comparison(comparison) => {
            visitor.visit_expression(&mut comparison.left);
            visitor.visit_expression(&mut comparison.right);
        }
        ParsedExpressionKind::Conjunction(conjunction) => visit_all(visitor, &mut conjunction.children),
        ParsedExpressionKind::Function(function) => {
            for child in function.children_mut() {
                visitor.visit_expression(child);
            }
            visit_optional(visitor, &mut function.filter);
            visit_orders(visitor, &mut function.order_bys.orders);
        }
        ParsedExpressionKind::Lambda(lambda) => {
            visitor.visit_expression(&mut lambda.lhs);
            visitor.visit_expression(&mut lambda.expr);
        }
        ParsedExpressionKind::Operator(operator) => visit_all(visitor, &mut operator.children),
        ParsedExpressionKind::Star(star) => {
            for (_, replacement) in star.replace_list.iter_mut() {
                visitor.visit_expression(replacement);
            }
            visit_optional(visitor, &mut star.expr);
        }
        ParsedExpressionKind::Subquery(subquery) => {
            visit_statement(visitor, &mut subquery.subquery);
            visit_optional(visitor, &mut subquery.child);
        }
        ParsedExpressionKind::Type(ty) => visit_all(visitor, &mut ty.children),
        ParsedExpressionKind::Window(window) => {
            for child in window.children_mut() {
                visitor.visit_expression(child);
            }
            visit_all(visitor, &mut window.partitions);
            visit_orders(visitor, &mut window.orders);
            for bound in [
                &mut window.start_expr,
                &mut window.end_expr,
                &mut window.filter_expr,
            ] {
                visit_optional(visitor, bound);
            }
            visit_orders(visitor, &mut window.arg_orders);
        }
        ParsedExpressionKind::ColumnRef(_)
        | ParsedExpressionKind::Constant(_)
        | ParsedExpressionKind::Default
        | ParsedExpressionKind::LambdaRef(_)
        | ParsedExpressionKind::Parameter(_)
        | ParsedExpressionKind::PositionalReference(_)
        | ParsedExpressionKind::Bound(_) => {}
    }
}

fn walk_cte_map<V: VisitorMut + ?Sized>(visitor: &mut V, cte_map: &mut CommonTableExpressionMap) {
    for (_, cte) in cte_map.map.iter_mut() {
        visitor.visit_query_node(&mut cte.query_node);
        visit_all(visitor, &mut cte.key_targets);
        visit_all(visitor, &mut cte.payload_aggregates);
    }
}

/// Visits the children of a query node: modifiers, CTEs and the node's own clauses.
pub fn walk_query_node<V: VisitorMut + ?Sized>(visitor: &mut V, node: &mut QueryNode) {
    for modifier in &mut node.modifiers {
        match modifier {
            ResultModifier::Limit(limit) => {
                visit_optional(visitor, &mut limit.limit);
                visit_optional(visitor, &mut limit.offset);
            }
            ResultModifier::Distinct(distinct) => visit_all(visitor, &mut distinct.distinct_on_targets),
            ResultModifier::Order(order) => visit_orders(visitor, &mut order.orders),
        }
    }
    walk_cte_map(visitor, &mut node.cte_map);
    match &mut node.kind {
        QueryNodeKind::Select(select) => {
            visit_all(visitor, &mut select.select_list);
            visitor.visit_table_ref(&mut select.from_table);
            visit_optional(visitor, &mut select.where_clause);
            visit_all(visitor, &mut select.group_expressions);
            visit_optional(visitor, &mut select.having);
            visit_optional(visitor, &mut select.qualify);
        }
        QueryNodeKind::SetOperation(set_operation) => {
            for child in &mut set_operation.children {
                visitor.visit_query_node(child);
            }
        }
        QueryNodeKind::RecursiveCte(cte) => {
            visitor.visit_query_node(&mut cte.left);
            visitor.visit_query_node(&mut cte.right);
            visit_all(visitor, &mut cte.key_targets);
        }
        QueryNodeKind::Update(update) => {
            visitor.visit_table_ref(&mut update.table);
            if let Some(from) = &mut update.from_table {
                visitor.visit_table_ref(from);
            }
            walk_update_set(visitor, &mut update.set_info);
            visit_all(visitor, &mut update.returning_list);
        }
        QueryNodeKind::Delete(delete) => {
            visitor.visit_table_ref(&mut delete.table);
            for using in &mut delete.using_clauses {
                visitor.visit_table_ref(using);
            }
            visit_optional(visitor, &mut delete.condition);
            visit_all(visitor, &mut delete.returning_list);
        }
        QueryNodeKind::Insert(insert) => {
            if let Some(select) = &mut insert.select_statement {
                visit_statement(visitor, select);
            }
            if let Some(table_ref) = &mut insert.table_ref {
                visitor.visit_table_ref(table_ref);
            }
            if let Some(on_conflict) = &mut insert.on_conflict_info {
                if let Some(set_info) = &mut on_conflict.set_info {
                    walk_update_set(visitor, set_info);
                }
                visit_optional(visitor, &mut on_conflict.condition);
            }
            visit_all(visitor, &mut insert.returning_list);
        }
        QueryNodeKind::Merge(merge) => {
            visitor.visit_table_ref(&mut merge.target);
            visitor.visit_table_ref(&mut merge.source);
            visit_optional(visitor, &mut merge.join_condition);
            for (_, actions) in merge.actions.iter_mut() {
                for action in actions {
                    visit_optional(visitor, &mut action.condition);
                    if let Some(update) = &mut action.update_info {
                        walk_update_set(visitor, update);
                    }
                    visit_all(visitor, &mut action.expressions);
                }
            }
            visit_all(visitor, &mut merge.returning_list);
        }
        QueryNodeKind::Copy(_) => {}
    }
}

fn walk_update_set<V: VisitorMut + ?Sized>(visitor: &mut V, set_info: &mut crate::UpdateSetInfo) {
    visit_optional(visitor, &mut set_info.condition);
    visit_all(visitor, &mut set_info.expressions);
}

fn walk_pivot<V: VisitorMut + ?Sized>(visitor: &mut V, pivot: &mut PivotColumn) {
    visit_all(visitor, &mut pivot.pivot_expressions);
    for entry in &mut pivot.entries {
        visit_optional(visitor, &mut entry.star_expr);
    }
}

/// Visits the children of a table ref.
pub fn walk_table_ref<V: VisitorMut + ?Sized>(visitor: &mut V, table_ref: &mut TableRef) {
    match &mut table_ref.kind {
        TableRefKind::BaseTable(table) => {
            if let Some(at) = &mut table.at_clause {
                visitor.visit_expression(&mut at.expr);
            }
        }
        TableRefKind::Join(join) => {
            visitor.visit_table_ref(&mut join.left);
            visitor.visit_table_ref(&mut join.right);
            visit_optional(visitor, &mut join.condition);
            visit_optional(visitor, &mut join.ranking_expression);
            visit_all(visitor, &mut join.duplicate_eliminated_columns);
        }
        TableRefKind::Subquery(subquery) => visit_statement(visitor, &mut subquery.subquery),
        TableRefKind::TableFunction(function) => visitor.visit_expression(&mut function.function),
        TableRefKind::ExpressionList(list) => {
            for row in &mut list.values {
                visit_all(visitor, row);
            }
        }
        TableRefKind::Pivot(pivot) => {
            visitor.visit_table_ref(&mut pivot.source);
            visit_all(visitor, &mut pivot.aggregates);
            for column in &mut pivot.pivots {
                walk_pivot(visitor, column);
            }
        }
        TableRefKind::Show(show) => {
            if let Some(query) = &mut show.query {
                visitor.visit_query_node(query);
            }
        }
        TableRefKind::Empty | TableRefKind::ColumnData(_) => {}
    }
}

/// Measures how deeply a parse tree nests: one level per expression, query node and table
/// ref on the longest path. The walk recurses, growing the stack where it runs low
/// ([`roastedduck_common::stack::grow`]), so trees of any depth can be measured.
#[derive(Debug, Default)]
struct DepthMeasure {
    current: u64,
    deepest: u64,
}

impl DepthMeasure {
    fn level(&mut self, walk: impl FnOnce(&mut Self)) {
        self.current += 1;
        self.deepest = self.deepest.max(self.current);
        roastedduck_common::stack::grow(|| walk(self));
        self.current -= 1;
    }
}

impl VisitorMut for DepthMeasure {
    fn visit_expression(&mut self, expression: &mut ParsedExpression) {
        self.level(|measure| walk_expression(measure, expression));
    }

    fn visit_query_node(&mut self, node: &mut QueryNode) {
        self.level(|measure| walk_query_node(measure, node));
    }

    fn visit_table_ref(&mut self, table_ref: &mut TableRef) {
        self.level(|measure| walk_table_ref(measure, table_ref));
    }
}

/// The depth of a stored query (a view's), as a [`StatementDepth`](crate::StatementDepth):
/// expanding it while a statement is bound copies, walks, binds and drops it, which
/// recurses as deep as it nests, every level counted as an expression level.
pub fn query_depth(node: &mut QueryNode) -> crate::StatementDepth {
    let mut measure = DepthMeasure::default();
    measure.visit_query_node(node);
    crate::StatementDepth {
        expressions: measure.deepest,
        ..crate::StatementDepth::default()
    }
}

/// The depth of a stored expression (a macro's body), as for [`query_depth`].
pub fn expression_depth(expression: &mut ParsedExpression) -> crate::StatementDepth {
    let mut measure = DepthMeasure::default();
    measure.visit_expression(expression);
    crate::StatementDepth {
        expressions: measure.deepest,
        ..crate::StatementDepth::default()
    }
}

/// The levels of `ty` (a LIST of INTEGER has two), walked without recursion: dropping the
/// last reference to a type recurses along it.
pub fn type_depth(ty: &roastedduck_types::LogicalType) -> u64 {
    if ty.child_type().is_none() && ty.struct_children().is_none() {
        return 1;
    }
    let mut deepest = 0;
    let mut pending = vec![(ty, 1)];
    while let Some((ty, level)) = pending.pop() {
        deepest = deepest.max(level);
        if let Some(child) = ty.child_type() {
            pending.push((child, level + 1));
        }
        if let Some(children) = ty.struct_children() {
            pending.extend(children.iter().map(|(_, child)| (child, level + 1)));
        }
    }
    deepest
}

/// The depth of the bodies of macro overloads, as for [`query_depth`].
pub fn macro_depth(macros: &mut [crate::MacroFunction]) -> crate::StatementDepth {
    macros
        .iter_mut()
        .map(|function| match &mut function.kind {
            crate::MacroFunctionKind::Scalar(scalar) => expression_depth(&mut scalar.expression),
            crate::MacroFunctionKind::Table(table) => query_depth(&mut table.query_node),
        })
        .fold(crate::StatementDepth::default(), crate::StatementDepth::max)
}

/// The deepest of `expressions` and `types`, as an expression depth.
pub fn trees_depth<'a>(
    expressions: impl IntoIterator<Item = &'a mut ParsedExpression>,
    types: impl IntoIterator<Item = &'a roastedduck_types::LogicalType>,
) -> crate::StatementDepth {
    let deepest = expressions
        .into_iter()
        .map(|expression| expression_depth(expression).expressions)
        .chain(types.into_iter().map(type_depth))
        .max()
        .unwrap_or(0);
    crate::StatementDepth {
        expressions: deepest,
        ..crate::StatementDepth::default()
    }
}

/// The depth of what a `CREATE` stores (a view's query, macro bodies, a table's defaults,
/// generated columns, CHECKs and column types, an index's expressions, a type), as for
/// [`query_depth`]: copying, serializing, rendering and dropping it recurse as deep as it
/// nests. Opening a database, replaying its WAL, committing, checkpointing and exporting
/// size the stack of each entry they handle with it.
pub fn create_info_depth(info: &mut crate::CreateInfo) -> crate::StatementDepth {
    use crate::{Constraint, CreateInfoKind};
    match &mut info.kind {
        CreateInfoKind::View(view) => {
            query_depth(&mut view.query.node).max(trees_depth([], view.types.iter()))
        }
        CreateInfoKind::Macro(info) | CreateInfoKind::TableMacro(info) => macro_depth(&mut info.macros),
        CreateInfoKind::Table(table) => {
            let types: Vec<roastedduck_types::LogicalType> = table
                .columns
                .columns
                .iter()
                .map(|column| column.logical_type.clone())
                .collect();
            let mut expressions: Vec<&mut ParsedExpression> = Vec::new();
            for column in &mut table.columns.columns {
                expressions.extend(column.expression.as_deref_mut());
            }
            for constraint in &mut table.constraints {
                if let Constraint::Check(check) = constraint {
                    expressions.push(&mut *check.expression);
                }
            }
            expressions.extend(table.partition_keys.iter_mut());
            expressions.extend(table.sort_keys.iter_mut());
            let query = table
                .query
                .as_deref_mut()
                .map_or_else(crate::StatementDepth::default, |query| {
                    query_depth(&mut query.node)
                });
            trees_depth(expressions, types.iter()).max(query)
        }
        CreateInfoKind::Index(index) => {
            let types = index.scan_types.clone();
            trees_depth(index.parsed_expressions.iter_mut(), types.iter())
        }
        CreateInfoKind::Type(ty) => trees_depth([], [&ty.logical_type]),
        CreateInfoKind::Schema(_)
        | CreateInfoKind::Sequence(_)
        | CreateInfoKind::Trigger(_)
        | CreateInfoKind::Secret(_) => crate::StatementDepth::default(),
    }
}
