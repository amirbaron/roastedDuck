//! The types that the parts of a statement have here. They are found by binding a query for
//! them (`InferType`).
use roastedduck_ast::visit::{VisitorMut, walk_expression};
use roastedduck_ast::{
    ExpressionType, JoinRefType, JoinType, ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind,
    SubqueryType, TableRef, TableRefKind, TypeExpression, build,
};
use roastedduck_common::ByteString;
use roastedduck_planner::remote_pushdown::{BoundQuery, bind_query};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};
use std::sync::Arc;

use super::names::{Column, Table};
use super::{Failure, Writer, Written, address, qualify_tables, unsupported};
use crate::postgres::pushdown::constants::{builtin_type, interval_literal};
use crate::postgres::pushdown::subquery;

/// The tables of a server that a query reads from.
#[derive(Debug, Default)]
pub(super) struct ScopeTables {
    pub tables: Vec<(ByteString, Arc<Table>)>,
    /// Whether there are other columns than those of `tables`.
    pub has_others: bool,
}

/// A column of a table of the server.
#[derive(Clone, Debug)]
pub(super) struct Found {
    pub table: Arc<Table>,
    index: usize,
}

impl Found {
    pub fn column(&self) -> &Column {
        &self.table.columns[self.index]
    }

    pub(super) fn new(table: &Arc<Table>, name: &[u8]) -> Option<Self> {
        let index = table
            .columns
            .iter()
            .position(|column| column.name.as_bytes().eq_ignore_ascii_case(name))?;
        Some(Self {
            table: table.clone(),
            index,
        })
    }
}

fn binding(table: &TableRef) -> &ByteString {
    match &table.kind {
        TableRefKind::BaseTable(base) if table.alias.is_empty() => base.qualified_name.name(),
        _ => &table.alias,
    }
}

/// The type of an expression whose parts do not matter for it.
fn evident_type(expression: &ParsedExpression) -> Option<LogicalType> {
    use ExpressionType as E;
    match &expression.kind {
        ParsedExpressionKind::Constant(constant) => {
            constant.value().ok().map(|value| value.logical_type().clone())
        }
        ParsedExpressionKind::Cast(cast) => builtin_type(cast.target_type()),
        ParsedExpressionKind::Comparison(_)
        | ParsedExpressionKind::Between(_)
        | ParsedExpressionKind::Conjunction(_) => Some(LogicalType::BOOLEAN),
        // It can only be bound together with the groups of its query.
        ParsedExpressionKind::Operator(_) if expression.expression_type == E::GroupingFunction => {
            Some(LogicalType::BIGINT)
        }
        ParsedExpressionKind::Operator(_) => matches!(
            expression.expression_type,
            E::OperatorIsNull | E::OperatorIsNotNull | E::OperatorNot | E::CompareIn | E::CompareNotIn
        )
        .then_some(LogicalType::BOOLEAN),
        ParsedExpressionKind::Subquery(subquery) => {
            (subquery.subquery_type != SubqueryType::Scalar).then_some(LogicalType::BOOLEAN)
        }
        ParsedExpressionKind::Function(_) => interval_literal(expression).map(|_| LogicalType::INTERVAL),
        _ => None,
    }
}

impl<'q> Writer<'q> {
    /// The type that an expression has here, if that can be told.
    pub(super) fn infer(&mut self, expression: &'q ParsedExpression) -> Written<Option<LogicalType>> {
        if let Some(known) = self.types.get(&address(expression)) {
            return Ok(known.clone());
        }
        let ty = match evident_type(expression) {
            Some(ty) => Some(ty),
            None => match &expression.kind {
                ParsedExpressionKind::ColumnRef(column) => {
                    self.infer_column(expression, &column.column_names)?
                }
                _ => self
                    .infer_by_types(expression)?
                    .or_else(|| self.infer_in_scope(expression)),
            },
        };
        if ty
            .as_ref()
            .is_some_and(|ty| ty.id() == LogicalTypeId::TimestampTz)
        {
            self.needs_time_zone = true;
        }
        self.types.insert(address(expression), ty.clone());
        Ok(ty)
    }

    /// The type of something that cannot be written without it.
    pub(super) fn known_type(&mut self, expression: &'q ParsedExpression) -> Written<LogicalType> {
        match self.infer(expression)? {
            Some(ty) => Ok(ty),
            None => unsupported("cannot determine the type of an expression"),
        }
    }

    fn infer_column(
        &mut self,
        expression: &ParsedExpression,
        names: &[ByteString],
    ) -> Written<Option<LogicalType>> {
        if let Some(found) = self.find_column(names)? {
            return Ok(Some(found.column().ty.clone()));
        }
        Ok((0..self.scopes.len())
            .rev()
            .find_map(|scope| self.bind_in(scope, expression.clone())))
    }

    /// Binds an expression with other columns of the same types. So its tables do not have to be
    /// bound, and it can use those of outer queries.
    fn infer_by_types(&mut self, expression: &'q ParsedExpression) -> Written<Option<LogicalType>> {
        /// Numbers the columns.
        struct Renamed(usize);
        impl VisitorMut for Renamed {
            fn visit_expression(&mut self, expression: &mut ParsedExpression) {
                if !matches!(expression.kind, ParsedExpressionKind::ColumnRef(_)) {
                    return walk_expression(self, expression);
                }
                *expression = ParsedExpression::column_ref([column_name(self.0)]);
                self.0 += 1;
            }
        }
        fn column_name(index: usize) -> ByteString {
            format!("c{index}").into()
        }
        let mut columns = Vec::new();
        if !columns_of(expression, &mut columns) {
            return Ok(None);
        }
        let mut from = build::select_node();
        for column in columns {
            match self.infer(column)? {
                Some(ty) if TypeExpression::from_logical_type(&ty).is_ok() => {
                    let value = ParsedExpression::constant(Value::null(LogicalType::SQLNULL));
                    let name = column_name(from.select_list.len());
                    from.select_list
                        .push(ParsedExpression::cast(value, ty).with_alias(name));
                }
                _ => return Ok(None),
            }
        }
        let mut probe = expression.clone();
        let mut renamed = Renamed(0);
        renamed.visit_expression(&mut probe);
        if renamed.0 != from.select_list.len() {
            return Ok(None);
        }
        let from =
            (renamed.0 > 0).then(|| subquery(build::query_node(QueryNodeKind::Select(Box::new(from)))));
        Ok(self.bind(probe, from))
    }

    fn infer_in_scope(&self, expression: &ParsedExpression) -> Option<LogicalType> {
        let probe = expression.clone();
        match self.scopes.len().checked_sub(1) {
            Some(scope) => self.bind_in(scope, probe),
            None => self.bind(probe, None),
        }
    }

    fn bind_in(&self, scope: usize, probe: ParsedExpression) -> Option<LogicalType> {
        let mut tables = self.scopes[scope].iter().map(|table| (**table).clone());
        let first = tables.next()?;
        let from = tables.fold(first, build::cross_join);
        self.bind(probe, Some(from))
    }

    fn bind(&self, probe: ParsedExpression, from: Option<TableRef>) -> Option<LogicalType> {
        let mut select = build::select_node();
        select.select_list = vec![probe];
        if let Some(from) = from {
            select.from_table = Box::new(from);
        }
        let node = build::query_node(QueryNodeKind::Select(Box::new(select)));
        // The columns of outer queries are not known there.
        let [ty] = <[_; 1]>::try_from(self.bound(node)?.types).ok()?;
        Some(ty)
    }

    /// The names and types of the columns of a query at this place, if it can be bound without
    /// the queries around it.
    pub(super) fn bound(&self, mut node: QueryNode) -> Option<BoundQuery> {
        // Each can use those in front of it. Inner ones hide outer ones.
        let own = std::mem::take(&mut node.cte_map);
        for (index, (name, cte)) in self.ctes.iter().enumerate() {
            let is_same = |other: &ByteString| other.eq_ignore_ascii_case(name);
            if !self.ctes[index + 1..].iter().any(|(other, _)| is_same(other)) && !own.map.contains_key(name)
            {
                node.cte_map.map.insert((*name).clone(), (*cte).clone());
            }
        }
        for (name, cte) in own.map {
            node.cte_map.map.insert(name, cte);
        }
        qualify_tables(&mut node, &self.catalog.name().ok()?);
        bind_query(self.context, node).ok()
    }

    pub(super) fn scope_tables(&mut self, scope: usize) -> Written<ScopeTables> {
        let mut found = ScopeTables::default();
        for index in 0..self.scopes[scope].len() {
            let table = self.scopes[scope][index].clone();
            self.add_scope_tables(&table, &mut found)?;
        }
        Ok(found)
    }

    pub(super) fn add_scope_tables(
        &mut self,
        table: &TableRef,
        found: &mut ScopeTables,
    ) -> Result<(), Failure> {
        match &table.kind {
            TableRefKind::BaseTable(base) if !self.is_cte(&base.qualified_name) => {
                match self.table(&base.qualified_name)? {
                    // The aliases of its columns are names that it does not have.
                    Some(entry) if base.column_name_alias.is_empty() => {
                        found.tables.push((binding(table).clone(), entry));
                    }
                    _ => found.has_others = true,
                }
            }
            TableRefKind::Join(join) => {
                // These do not have the columns of both tables as they are.
                if matches!(join.join_type, JoinType::Semi | JoinType::Anti)
                    || !join.using_columns.is_empty()
                    || join.ref_type == JoinRefType::Natural
                {
                    found.has_others = true;
                }
                self.add_scope_tables(&join.left, found)?;
                self.add_scope_tables(&join.right, found)?;
            }
            TableRefKind::Empty => {}
            _ => found.has_others = true,
        }
        Ok(())
    }

    /// The table of the server that a column is of. `None` if it is of a query, or not known.
    pub(super) fn find_column(&mut self, names: &[ByteString]) -> Written<Option<Found>> {
        let (qualifier, name) = match names {
            [name] => (None, name),
            [qualifier, name] => (Some(qualifier), name),
            _ => return Ok(None),
        };
        if qualifier.is_none()
            && let Some(conflict) = &self.conflict
            && conflict.depth == self.depth
            && let Some(found) = Found::new(&conflict.table, name)
        {
            return Ok(Some(found));
        }
        for scope in (0..self.scopes.len()).rev() {
            let hides = |table: &TableRef| {
                qualifier.is_some_and(|qualifier| {
                    !matches!(table.kind, TableRefKind::BaseTable(_))
                        && table.alias.eq_ignore_ascii_case(qualifier)
                })
            };
            if self.scopes[scope].iter().any(|table| hides(table)) {
                return Ok(None);
            }
            let found = self.scope_tables(scope)?;
            let mut matches = found
                .tables
                .iter()
                .filter(|(binding, _)| {
                    qualifier.is_none_or(|qualifier| binding.eq_ignore_ascii_case(qualifier))
                })
                .filter_map(|(_, table)| Found::new(table, name));
            if let Some(found) = matches.next() {
                // The columns of `USING` have one name and several tables.
                if matches.any(|other| other.column().reading != found.column().reading) {
                    return unsupported(format!("ambiguous column name {}", found.column().name));
                }
                return Ok(Some(found));
            }
            // It may be one of a subquery.
            if found.has_others
                && qualifier.is_none()
                && self
                    .bind_in(scope, ParsedExpression::column_ref([name.clone()]))
                    .is_some()
            {
                return Ok(None);
            }
        }
        // A subquery in FROM can use the tables next to it.
        let Some(qualifier) = qualifier else {
            return Ok(None);
        };
        let table = self.names.tables.get(&super::names::key(qualifier)?);
        Ok(table.and_then(|table| Found::new(table, name)))
    }
}

/// Finds the columns that an expression uses. The result is false if it has a query or stars,
/// which cannot be bound without their tables.
fn columns_of<'q>(expression: &'q ParsedExpression, columns: &mut Vec<&'q ParsedExpression>) -> bool {
    use roastedduck_ast::children::{Part, children};
    match &expression.kind {
        ParsedExpressionKind::ColumnRef(_) => {
            columns.push(expression);
            true
        }
        ParsedExpressionKind::Star(_) | ParsedExpressionKind::Subquery(_) => false,
        _ => children(Part::Expression(expression))
            .into_iter()
            .all(|child| match child {
                Part::Expression(child) => columns_of(child, columns),
                Part::Query(_) | Part::Table(_) => false,
            }),
    }
}
