//! Whether the server can run a query, given that it can run its expressions and tables.
use std::collections::{HashMap, HashSet};

use roastedduck_ast::children::{Part, children, walk};
use roastedduck_ast::{
    AggregateHandling, CommonTableExpressionMap, CteMaterialize, InsertColumnOrder, JoinRefType,
    LimitValueType, MergeActionCondition, MergeActionType, MergeQueryNode, OnConflictAction,
    ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind, ResultModifier, SelectNode,
    SetOperationType, TableRef, TableRefKind,
};
use roastedduck_common::ByteString;
use roastedduck_planner::parsed_equality::parsed_equals;

use super::super::constants::{is_integer_from, is_position};
use super::{Server, has_columns_star};

impl Server {
    pub(in crate::postgres::pushdown) fn supports_query(&self, node: &QueryNode) -> bool {
        if !self.supports_ctes(&node.cte_map) || hides_table(Part::Query(node), &mut Vec::new()) {
            return false;
        }
        match &node.kind {
            QueryNodeKind::Select(select) => {
                supports_select(select)
                    && supports_alias_usage(select, &node.modifiers)
                    && self.supports_modifiers(&node.modifiers, Some(&select.select_list))
            }
            QueryNodeKind::SetOperation(operation) => {
                // The server orders the result by its columns only.
                let by_column = |expression: &ParsedExpression| {
                    unqualified_column(expression).is_some() || is_position(expression)
                };
                let is_supported = matches!(
                    operation.setop_type,
                    SetOperationType::Union | SetOperationType::Except | SetOperationType::Intersect
                );
                is_supported
                    && orders(&node.modifiers).all(by_column)
                    && self.supports_modifiers(&node.modifiers, None)
            }
            QueryNodeKind::RecursiveCte(cte) => {
                cte.key_targets.is_empty() && self.supports_modifiers(&node.modifiers, None)
            }
            // What may not be changed is an error here.
            _ if self.read_only || !node.modifiers.is_empty() => false,
            QueryNodeKind::Update(update) => is_table(&update.table),
            QueryNodeKind::Delete(delete) => is_table(&delete.table),
            QueryNodeKind::Insert(insert) => {
                let supports_conflict = insert.on_conflict_info.as_ref().is_none_or(|conflict| {
                    conflict.condition.is_none()
                        && (conflict.action_type != OnConflictAction::Update || conflict.set_info.is_some())
                });
                insert.column_order == InsertColumnOrder::InsertByPosition
                    && (insert.select_statement.is_some() || insert.default_values)
                    && supports_conflict
            }
            QueryNodeKind::Merge(merge) => self.supports_merge(merge),
            QueryNodeKind::Copy(_) => false,
        }
    }

    fn supports_ctes(&self, ctes: &CommonTableExpressionMap) -> bool {
        ctes.map.iter().all(|(_, cte)| {
            cte.key_targets.is_empty()
                && (cte.materialized == CteMaterialize::CteMaterializeDefault || !self.version.before(12, 0))
        })
    }

    fn supports_modifiers(
        &self,
        modifiers: &[ResultModifier],
        select_list: Option<&[ParsedExpression]>,
    ) -> bool {
        let mut is_distinct = false;
        let mut is_distinct_on = false;
        for modifier in modifiers {
            let is_supported = match modifier {
                ResultModifier::Order(order) => self.supports_orders(&order.orders, select_list),
                // A number below 0 is an error here.
                ResultModifier::Limit(limit) => {
                    let mut numbers = [&limit.limit, &limit.offset].into_iter().flatten();
                    limit.limit_type == LimitValueType::RowCount
                        && numbers.all(|number| is_integer_from(number, 0))
                }
                ResultModifier::Distinct(distinct) => {
                    if distinct.distinct_on_targets.is_empty() {
                        is_distinct = true;
                    } else {
                        is_distinct_on = true;
                    }
                    select_list.is_some()
                }
            };
            if !is_supported {
                return false;
            }
        }
        let mut orders = orders(modifiers).peekable();
        if orders.peek().is_none() {
            return true;
        }
        // The server wants to order by what is distinct first.
        if is_distinct_on {
            return false;
        }
        let selected = |expression: &ParsedExpression| {
            is_position(expression)
                || matches!(expression.kind, ParsedExpressionKind::Star(_))
                || select_list.unwrap_or_default().iter().any(|column| {
                    parsed_equals(column, expression)
                        || unqualified_column(expression)
                            .is_some_and(|name| column.alias.eq_ignore_ascii_case(name))
                })
        };
        !is_distinct || orders.all(selected)
    }

    fn supports_merge(&self, merge: &MergeQueryNode) -> bool {
        let since = if merge.returning_list.is_empty() { 15 } else { 17 };
        if self.version.before(since, 0) || !is_table(&merge.target) {
            return false;
        }
        merge.actions.iter().all(|(condition, actions)| {
            if *condition == MergeActionCondition::WhenNotMatchedBySource && self.version.before(17, 0) {
                return false;
            }
            actions.iter().all(|action| {
                let is_supported = match action.action_type {
                    // Without a list these set or insert all columns by name here.
                    MergeActionType::MergeUpdate => action
                        .update_info
                        .as_ref()
                        .is_some_and(|update| !update.columns.is_empty()),
                    MergeActionType::MergeInsert => action.default_values || !action.expressions.is_empty(),
                    MergeActionType::MergeDelete | MergeActionType::MergeDoNothing => true,
                    MergeActionType::MergeError => false,
                };
                is_supported
                    && action.exclude_columns.is_empty()
                    && action.column_order == InsertColumnOrder::InsertByPosition
            })
        })
    }
}

fn supports_select(select: &SelectNode) -> bool {
    if select.qualify.is_some()
        || select.sample.is_some()
        || select.aggregate_handling == AggregateHandling::ForceAggregates
    {
        return false;
    }
    let conditions = [&select.where_clause, &select.having];
    let mut expressions = select
        .select_list
        .iter()
        .chain(&select.group_expressions)
        .chain(conditions.into_iter().flatten().map(|condition| &**condition));
    if expressions.any(has_columns_star) {
        return false;
    }
    // The columns that two tables share come first there, and where the left table has them here.
    let is_star = |column: &ParsedExpression| matches!(&column.kind, ParsedExpressionKind::Star(star) if star.relation_name.is_empty());
    !(shares_columns(&select.from_table) && select.select_list.iter().any(is_star))
}

fn is_table(table: &TableRef) -> bool {
    matches!(table.kind, TableRefKind::BaseTable(_))
}

fn orders(modifiers: &[ResultModifier]) -> impl Iterator<Item = &ParsedExpression> {
    modifiers
        .iter()
        .filter_map(|modifier| match modifier {
            ResultModifier::Order(order) => Some(&order.orders),
            _ => None,
        })
        .flatten()
        .map(|order| &*order.expression)
}

fn unqualified_column(expression: &ParsedExpression) -> Option<&[u8]> {
    match &expression.kind {
        ParsedExpressionKind::ColumnRef(column) => match &*column.column_names {
            [name] => Some(name),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a join has columns of both tables as one.
fn shares_columns(table: &TableRef) -> bool {
    let TableRefKind::Join(join) = &table.kind else {
        return false;
    };
    join.ref_type == JoinRefType::Natural
        || !join.using_columns.is_empty()
        || shares_columns(&join.left)
        || shares_columns(&join.right)
}

/// The names of the tables that a query reads.
pub(super) fn table_names(node: &QueryNode) -> HashSet<ByteString> {
    let mut names = HashSet::new();
    walk(Part::Query(node), &mut |part| {
        if let Part::Table(TableRef {
            kind: TableRefKind::BaseTable(base),
            ..
        }) = part
        {
            names.insert(base.qualified_name.name().to_ascii_lowercase());
        }
        true
    });
    names
}

/// Whether a table would be taken for a CTE of the same name: the server is not told in which
/// database it is. `visible` are the CTEs that can be named where `part` is.
fn hides_table(part: Part<'_>, visible: &mut Vec<ByteString>) -> bool {
    let node = match part {
        Part::Query(node) => node,
        Part::Table(TableRef {
            kind: TableRefKind::BaseTable(base),
            ..
        }) => {
            let name = &base.qualified_name;
            return name.path.len() > 1 && visible.iter().any(|cte| cte.eq_ignore_ascii_case(name.name()));
        }
        _ => {
            return children(part)
                .into_iter()
                .any(|child| hides_table(child, visible));
        }
    };
    let outer = visible.len();
    let mut is_hidden = false;
    for (name, cte) in node.cte_map.map.iter() {
        let query = Part::Query(&cte.query_node);
        // Only a recursive one can use itself.
        if matches!(cte.query_node.kind, QueryNodeKind::RecursiveCte(_)) {
            visible.push(name.clone());
            is_hidden |= hides_table(query, visible);
        } else {
            is_hidden |= hides_table(query, visible);
            visible.push(name.clone());
        }
    }
    let is_cte = |child: &Part<'_>| matches!(child, Part::Query(child) if node.cte_map.map.iter().any(|(_, cte)| std::ptr::eq(*child, &raw const *cte.query_node)));
    is_hidden |= children(part)
        .into_iter()
        .filter(|child| !is_cte(child))
        .any(|child| hides_table(child, visible));
    visible.truncate(outer);
    is_hidden
}

/// The columns without a table that are named in an expression, in lower case.
fn column_names(expression: &ParsedExpression) -> HashSet<ByteString> {
    let mut names = HashSet::new();
    walk(Part::Expression(expression), &mut |part| {
        if let Part::Expression(expression) = part {
            names.extend(
                unqualified_column(expression).map(|name| ByteString::from(name.to_ascii_lowercase())),
            );
        }
        true
    });
    names
}

/// Whether the names in a `SELECT` mean the same for the server.
///
/// In more places than there, a name can be that of a column of the result here. Both prefer a
/// column of a table, but which columns there are is not known yet. So a name is only taken for
/// one of a table if it is used where it cannot be one of the result, too: by a column of the
/// result that is not behind the one with this name.
fn supports_alias_usage(select: &SelectNode, modifiers: &[ResultModifier]) -> bool {
    let mut aliases = HashMap::new();
    for (position, column) in select.select_list.iter().enumerate() {
        if !column.alias.is_empty() {
            aliases
                .entry(column.alias.to_ascii_lowercase())
                .or_insert(position);
        }
    }
    if aliases.is_empty() {
        return true;
    }
    let mut of_tables = HashSet::new();
    let mut suspects = HashSet::new();
    for (position, column) in select.select_list.iter().enumerate() {
        for name in column_names(column) {
            match aliases.get(&name) {
                Some(alias) if *alias < position => suspects.insert(name),
                _ => of_tables.insert(name),
            };
        }
    }
    let conditions = [&select.where_clause, &select.having];
    let groups = select.group_expressions.iter().chain(orders(modifiers));
    let expressions = conditions
        .into_iter()
        .flatten()
        .map(|condition| &**condition)
        // A name alone can be one of the result there, too.
        .chain(groups.filter(|group| !matches!(group.kind, ParsedExpressionKind::ColumnRef(_))));
    suspects.extend(expressions.flat_map(column_names));
    suspects
        .iter()
        .all(|name| !aliases.contains_key(name) || of_tables.contains(name))
}

impl Server {
    /// Whether the server can run a query whatever the types of its columns are.
    pub(super) fn supports_whole_query(&self, node: &QueryNode) -> bool {
        self.supports_query(node)
            && children(Part::Query(node))
                .into_iter()
                .all(|part| self.supports_whole(part))
    }
}
