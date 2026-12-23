//! Walking a parse tree to read it. [`crate::visit`] walks one to change it.

use crate::{
    OrderByNode, ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind, ResultModifier, TableRef,
    TableRefKind, UpdateSetInfo,
};

/// A part of a parse tree.
#[derive(Clone, Copy, Debug)]
pub enum Part<'a> {
    Expression(&'a ParsedExpression),
    Query(&'a QueryNode),
    Table(&'a TableRef),
}

/// Calls `visit` with `part` and then with all parts below it, those of subqueries and CTEs
/// included. Nothing below a part is visited if `visit` returns false for it.
pub fn walk<'a>(part: Part<'a>, visit: &mut dyn FnMut(Part<'a>) -> bool) {
    if visit(part) {
        roastedduck_common::stack::grow(|| {
            for child in children(part) {
                walk(child, visit);
            }
        });
    }
}

/// The parts directly below `part`.
pub fn children(part: Part<'_>) -> Vec<Part<'_>> {
    let mut children = Children(Vec::new());
    match part {
        Part::Expression(expression) => children.expression(expression),
        Part::Query(node) => children.query(node),
        Part::Table(table) => children.table(table),
    }
    children.0
}

struct Children<'a>(Vec<Part<'a>>);

impl<'a> Children<'a> {
    fn one(&mut self, expression: &'a ParsedExpression) {
        self.0.push(Part::Expression(expression));
    }

    fn optional(&mut self, expression: Option<&'a ParsedExpression>) {
        self.0.extend(expression.map(Part::Expression));
    }

    fn all(&mut self, expressions: impl IntoIterator<Item = &'a ParsedExpression>) {
        self.0.extend(expressions.into_iter().map(Part::Expression));
    }

    fn orders(&mut self, orders: &'a [OrderByNode]) {
        self.all(orders.iter().map(|order| &*order.expression));
    }

    fn set_info(&mut self, set_info: &'a UpdateSetInfo) {
        self.optional(set_info.condition.as_deref());
        self.all(&set_info.expressions);
    }

    fn expression(&mut self, expression: &'a ParsedExpression) {
        match &expression.kind {
            ParsedExpressionKind::Between(between) => {
                self.all([&*between.input, &*between.lower, &*between.upper]);
            }
            ParsedExpressionKind::Case(case) => {
                for check in &case.case_checks {
                    self.all([&*check.when_expr, &*check.then_expr]);
                }
                self.one(&case.else_expr);
            }
            ParsedExpressionKind::Cast(cast) => self.one(&cast.child),
            ParsedExpressionKind::Collate(collate) => self.one(&collate.child),
            ParsedExpressionKind::Comparison(comparison) => self.all([&*comparison.left, &*comparison.right]),
            ParsedExpressionKind::Conjunction(conjunction) => self.all(&conjunction.children),
            ParsedExpressionKind::Function(function) => {
                self.all(function.children());
                self.optional(function.filter.as_deref());
                self.orders(&function.order_bys.orders);
            }
            ParsedExpressionKind::Lambda(lambda) => self.all([&*lambda.lhs, &*lambda.expr]),
            ParsedExpressionKind::Operator(operator) => self.all(&operator.children),
            ParsedExpressionKind::Star(star) => {
                self.all(star.replace_list.iter().map(|(_, replacement)| replacement));
                self.optional(star.expr.as_deref());
            }
            ParsedExpressionKind::Subquery(subquery) => {
                self.0.push(Part::Query(&subquery.subquery.node));
                self.optional(subquery.child.as_deref());
            }
            ParsedExpressionKind::Type(ty) => self.all(&ty.children),
            ParsedExpressionKind::Window(window) => {
                self.all(window.children());
                self.all(&window.partitions);
                self.orders(&window.orders);
                self.optional(window.start_expr.as_deref());
                self.optional(window.end_expr.as_deref());
                self.optional(window.filter_expr.as_deref());
                self.orders(&window.arg_orders);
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

    fn query(&mut self, node: &'a QueryNode) {
        for modifier in &node.modifiers {
            match modifier {
                ResultModifier::Limit(limit) => {
                    self.optional(limit.limit.as_deref());
                    self.optional(limit.offset.as_deref());
                }
                ResultModifier::Distinct(distinct) => self.all(&distinct.distinct_on_targets),
                ResultModifier::Order(order) => self.orders(&order.orders),
            }
        }
        for (_, cte) in node.cte_map.map.iter() {
            self.0.push(Part::Query(&cte.query_node));
            self.all(&cte.key_targets);
            self.all(&cte.payload_aggregates);
        }
        match &node.kind {
            QueryNodeKind::Select(select) => {
                self.all(&select.select_list);
                self.0.push(Part::Table(&select.from_table));
                self.optional(select.where_clause.as_deref());
                self.all(&select.group_expressions);
                self.optional(select.having.as_deref());
                self.optional(select.qualify.as_deref());
            }
            QueryNodeKind::SetOperation(set_operation) => {
                self.0.extend(set_operation.children.iter().map(Part::Query));
            }
            QueryNodeKind::RecursiveCte(cte) => {
                self.0.extend([Part::Query(&cte.left), Part::Query(&cte.right)]);
                self.all(&cte.key_targets);
            }
            QueryNodeKind::Update(update) => {
                self.0.push(Part::Table(&update.table));
                self.0.extend(update.from_table.as_deref().map(Part::Table));
                self.set_info(&update.set_info);
                self.all(&update.returning_list);
            }
            QueryNodeKind::Delete(delete) => {
                self.0.push(Part::Table(&delete.table));
                self.0.extend(delete.using_clauses.iter().map(Part::Table));
                self.optional(delete.condition.as_deref());
                self.all(&delete.returning_list);
            }
            QueryNodeKind::Insert(insert) => {
                let select = insert.select_statement.as_ref();
                self.0.extend(select.map(|select| Part::Query(&select.node)));
                self.0.extend(insert.table_ref.as_deref().map(Part::Table));
                if let Some(on_conflict) = &insert.on_conflict_info {
                    if let Some(set_info) = &on_conflict.set_info {
                        self.set_info(set_info);
                    }
                    self.optional(on_conflict.condition.as_deref());
                }
                self.all(&insert.returning_list);
            }
            QueryNodeKind::Merge(merge) => {
                self.0
                    .extend([Part::Table(&merge.target), Part::Table(&merge.source)]);
                self.optional(merge.join_condition.as_deref());
                for action in merge.actions.iter().flat_map(|(_, actions)| actions) {
                    self.optional(action.condition.as_deref());
                    if let Some(update) = &action.update_info {
                        self.set_info(update);
                    }
                    self.all(&action.expressions);
                }
                self.all(&merge.returning_list);
            }
            QueryNodeKind::Copy(_) => {}
        }
    }

    fn table(&mut self, table: &'a TableRef) {
        match &table.kind {
            TableRefKind::BaseTable(base) => {
                self.optional(base.at_clause.as_ref().map(|at| &*at.expr));
            }
            TableRefKind::Join(join) => {
                self.0.extend([Part::Table(&join.left), Part::Table(&join.right)]);
                self.optional(join.condition.as_deref());
                self.optional(join.ranking_expression.as_deref());
                self.all(&join.duplicate_eliminated_columns);
            }
            TableRefKind::Subquery(subquery) => self.0.push(Part::Query(&subquery.subquery.node)),
            TableRefKind::TableFunction(function) => self.one(&function.function),
            TableRefKind::ExpressionList(list) => self.all(list.values.iter().flatten()),
            TableRefKind::Pivot(pivot) => {
                self.0.push(Part::Table(&pivot.source));
                self.all(&pivot.aggregates);
                for column in &pivot.pivots {
                    self.all(&column.pivot_expressions);
                    for entry in &column.entries {
                        self.optional(entry.star_expr.as_deref());
                    }
                }
            }
            TableRefKind::Show(show) => self.0.extend(show.query.as_deref().map(Part::Query)),
            TableRefKind::Empty | TableRefKind::ColumnData(_) => {}
        }
    }
}
