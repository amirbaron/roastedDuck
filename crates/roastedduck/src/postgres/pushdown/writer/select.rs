//! Queries.
use roastedduck_ast::{
    CommonTableExpressionMap, CteMaterialize, ExpressionType, ParsedExpression, ParsedExpressionKind,
    QueryNode, QueryNodeKind, RecursiveCteNode, ResultModifier, SelectNode, SetOperationNode,
    SetOperationType, StarExpression, TableRefKind,
};
use roastedduck_common::ByteString;
use roastedduck_types::{LogicalType, LogicalTypeId as L};
use std::borrow::Cow;

use super::expression::Use;
use super::read::Reading;
use super::types::{as_result, is_float, is_integer, is_null, is_timestamp, type_name};
use super::{Writer, Written, address, text, unsupported};
use crate::postgres::identifier;

/// The server cuts longer names off.
const MAX_NAME_LENGTH: usize = 63;

/// The name that a column without one has here (`PostgresColumnAlias`). A long one gets the
/// number of the column, so that no two are the same.
fn column_name(expression: &ParsedExpression, index: usize) -> Written {
    let name = expression.to_sql_bytes();
    let name = text(&name)?;
    if name.len() <= MAX_NAME_LENGTH {
        return Ok(identifier(name));
    }
    let suffix = format!("_{index}");
    let mut end = MAX_NAME_LENGTH - suffix.len();
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    Ok(identifier(&(name[..end].to_owned() + &suffix)))
}

/// Whether the server gives a column of these types in a set operation the values it has here.
fn is_united(source: &LogicalType, target: &LogicalType) -> bool {
    source == target
        || is_null(source)
        || (is_integer(source) && is_integer(target))
        || (target.id() == L::Double && (is_float(source) || is_integer(source) || source.id() == L::Decimal))
        || (is_timestamp(source) && is_timestamp(target))
}

/// Whether only rows that differ belong to a result.
fn distinct_targets(node: &QueryNode) -> Option<&[ParsedExpression]> {
    node.modifiers.iter().find_map(|modifier| match modifier {
        ResultModifier::Distinct(distinct) => Some(&*distinct.distinct_on_targets),
        _ => None,
    })
}

/// Whether the rows are ordered by something else than columns of the result.
fn orders_by_expressions(node: &QueryNode) -> bool {
    node.modifiers.iter().any(|modifier| match modifier {
        ResultModifier::Order(order) => order.orders.iter().any(|order| {
            !matches!(
                order.expression.kind,
                ParsedExpressionKind::Constant(_) | ParsedExpressionKind::ColumnRef(_)
            )
        }),
        _ => false,
    })
}

impl<'q> Writer<'q> {
    /// `WITH …`. A CTE can be named by those behind it, and by itself if it is recursive.
    pub(super) fn cte_list(&mut self, ctes: &'q CommonTableExpressionMap) -> Written {
        let mut parts = Vec::new();
        let mut is_recursive = false;
        for (name, cte) in ctes.map.iter() {
            let names_itself = matches!(cte.query_node.kind, QueryNodeKind::RecursiveCte(_));
            is_recursive |= names_itself;
            if names_itself {
                self.ctes.push((name, cte));
            }
            let mut sql = self.identifier(name)?;
            if !cte.aliases.is_empty() {
                sql += &format!(" ({})", self.identifiers(&cte.aliases)?);
            }
            let materialized = match cte.materialized {
                CteMaterialize::CteMaterializeAlways => "MATERIALIZED ",
                CteMaterialize::CteMaterializeNever => "NOT MATERIALIZED ",
                CteMaterialize::CteMaterializeDefault => "",
            };
            sql += &format!(" AS {materialized}({})", self.node(&cte.query_node)?);
            parts.push(sql);
            if !names_itself {
                self.ctes.push((name, cte));
            }
        }
        if parts.is_empty() {
            return Ok(String::new());
        }
        let recursive = if is_recursive { "RECURSIVE " } else { "" };
        Ok(format!("WITH {recursive}{} ", parts.join(", ")))
    }

    pub(super) fn select(&mut self, node: &'q QueryNode, select: &'q SelectNode) -> Written {
        self.within(vec![Cow::Borrowed(&*select.from_table)], |writer| {
            writer.select_in_scope(node, select)
        })
    }

    fn select_in_scope(&mut self, node: &'q QueryNode, select: &'q SelectNode) -> Written {
        if select.qualify.is_some() || select.sample.is_some() {
            return unsupported("QUALIFY or a sample");
        }
        let mut sql = "SELECT ".to_owned();
        let distinct = distinct_targets(node);
        if let Some(targets) = distinct {
            sql += "DISTINCT ";
            if !targets.is_empty() {
                let mut keys = Vec::with_capacity(targets.len());
                for target in targets {
                    // They have to be the first keys of the order, with the same collation.
                    let mut key = self.ordering_key(target)?;
                    if !self.binary_collation {
                        let ty = self.known_type(target)?;
                        key = self.ordered(key, &ty)?;
                    }
                    keys.push(key);
                }
                sql += &format!("ON ({}) ", keys.join(", "));
            }
        }
        sql += &self.select_list(node, select, distinct.is_some())?;
        if !matches!(select.from_table.kind, TableRefKind::Empty) {
            sql += &format!(" FROM {}", self.table_ref(&select.from_table, false)?);
        }
        if let Some(condition) = &select.where_clause {
            sql += &format!(" WHERE {}", self.filter(condition)?);
        }
        sql += &self.groups(select)?;
        if let Some(condition) = &select.having {
            sql += &format!(" HAVING {}", self.filter(condition)?);
        }
        Ok(sql + &self.modifiers(node)?)
    }

    fn select_list(&mut self, node: &'q QueryNode, select: &'q SelectNode, is_distinct: bool) -> Written {
        let is_star = |column: &ParsedExpression| matches!(column.kind, ParsedExpressionKind::Star(_));
        // A set operation is between the result and what its operands select.
        let is_result = self.results.contains(&address(node));
        let is_read_as_is = is_result && !is_distinct && self.depth == 1;
        let has_result_types = is_result && !select.select_list.iter().any(is_star);
        // The server only orders distinct rows by an expression if it is selected as it is.
        let has_casts = !is_distinct || !orders_by_expressions(node);
        let mut columns = Vec::with_capacity(select.select_list.len());
        for (index, column) in select.select_list.iter().enumerate() {
            if let ParsedExpressionKind::Star(star) = &column.kind {
                columns.push(if is_read_as_is {
                    self.expression(column)?
                } else {
                    self.star(star)?
                });
                continue;
            }
            let mut name = match &column.kind {
                _ if !column.alias.is_empty() => Some(self.identifier(&column.alias)?),
                // The server names it so, too.
                ParsedExpressionKind::ColumnRef(_) => None,
                _ => Some(column_name(column, index)?),
            };
            let sql = if let ParsedExpressionKind::ColumnRef(reference) = &column.kind {
                let usage = if is_read_as_is { Use::Result } else { Use::Operand };
                let sql = self.column(reference, usage)?;
                if name.is_none() && sql.starts_with("NULLIF(") {
                    name = reference
                        .column_names
                        .last()
                        .map(|name| self.identifier(name))
                        .transpose()?;
                }
                sql
            } else {
                let sql = self.expression(column)?;
                if !has_casts {
                    sql
                } else if has_result_types {
                    as_result(sql, self.result_types.get(index))
                } else {
                    let ty = self.infer(column)?;
                    as_result(sql, ty.as_ref())
                }
            };
            columns.push(match name {
                Some(name) => format!("{sql} AS {name}"),
                None => sql,
            });
        }
        Ok(columns.join(", "))
    }

    /// The columns of the tables with the values that they have here.
    fn star(&mut self, star: &StarExpression) -> Written {
        let relation = &star.relation_name;
        let scope = self.scope_tables(self.scopes.len() - 1)?;
        let tables: Vec<_> = scope
            .tables
            .iter()
            .filter(|(binding, _)| relation.is_empty() || binding.eq_ignore_ascii_case(relation))
            .collect();
        let is_plain = |reading: &Reading| *reading == Reading::PLAIN;
        if tables
            .iter()
            .flat_map(|(_, table)| &table.columns)
            .all(|column| is_plain(&column.reading))
        {
            return Ok(if relation.is_empty() {
                "*".into()
            } else {
                format!("{}.*", self.identifier(relation)?)
            });
        }
        if scope.has_others && relation.is_empty() {
            return unsupported("a star for columns that the server has other values for");
        }
        let mut columns = Vec::new();
        for (binding, table) in tables {
            let binding = self.identifier(binding)?;
            for column in &table.columns {
                if column.reading.is_opaque {
                    return unsupported("a type that the server has other values for");
                }
                let name = column.sql();
                let sql = format!("{binding}.{name}");
                columns.push(if is_plain(&column.reading) {
                    sql
                } else {
                    format!("{} AS {name}", column.reading.apply(sql, self.nan_is_null))
                });
            }
        }
        Ok(columns.join(", "))
    }

    fn groups(&mut self, select: &'q SelectNode) -> Written {
        let mut sets = Vec::with_capacity(select.group_sets.len());
        for set in &select.group_sets {
            let mut keys = Vec::new();
            for index in set {
                let Some(key) = usize::try_from(*index)
                    .ok()
                    .and_then(|index| select.group_expressions.get(index))
                else {
                    return unsupported("a group that is not known");
                };
                keys.push(self.ordering_key(key)?);
            }
            sets.push(keys.join(", "));
        }
        Ok(match &*sets {
            [] => String::new(),
            [set] if set.is_empty() => " GROUP BY ()".into(),
            [set] => format!(" GROUP BY {set}"),
            _ => format!(" GROUP BY GROUPING SETS (({}))", sets.join("), (")),
        })
    }

    pub(super) fn set_operation(&mut self, node: &'q QueryNode, operation: &'q SetOperationNode) -> Written {
        let operator = match operation.setop_type {
            SetOperationType::Union => "UNION",
            SetOperationType::Except => "EXCEPT",
            SetOperationType::Intersect => "INTERSECT",
            SetOperationType::None | SetOperationType::UnionByName => return unsupported("a set operation"),
        };
        let all = if operation.setop_all { " ALL" } else { "" };
        let mut plain = node.clone();
        plain.modifiers.clear();
        let Some(bound) = self.bound(plain) else {
            return unsupported("cannot determine the types of a set operation");
        };
        let mut operands = Vec::with_capacity(operation.children.len());
        for child in &operation.children {
            let sql = self.node(child)?;
            let Some(types) = self.bound(child.clone()).map(|bound| bound.types) else {
                return unsupported("cannot determine the types of a set operation");
            };
            operands.push(format!(
                "({})",
                self.united(sql, &types, &bound.types, &bound.names)?
            ));
        }
        Ok(operands.join(&format!(" {operator}{all} ")) + &self.modifiers(node)?)
    }

    /// A query with the types of the set operation that it is an operand of.
    fn united(
        &mut self,
        sql: String,
        types: &[LogicalType],
        targets: &[LogicalType],
        names: &[ByteString],
    ) -> Written {
        if types.len() != targets.len() {
            return unsupported("operands of a set operation with different numbers of columns");
        }
        if types
            .iter()
            .zip(targets)
            .all(|(source, target)| is_united(source, target))
        {
            return Ok(sql);
        }
        let mut columns = Vec::with_capacity(types.len());
        let mut aliases = Vec::with_capacity(types.len());
        for (index, ((source, target), name)) in types.iter().zip(targets).zip(names).enumerate() {
            let alias = identifier(&format!("c{index}"));
            let value = if is_united(source, target) {
                alias.clone()
            } else if type_name(target).is_ok() {
                self.cast(alias.clone(), source, target)?
            } else {
                as_result(alias.clone(), Some(target))
            };
            columns.push(format!("{value} AS {}", self.identifier(name)?));
            aliases.push(alias);
        }
        Ok(format!(
            "SELECT {} FROM ({sql}) AS \"operand\"({})",
            columns.join(", "),
            aliases.join(", ")
        ))
    }

    pub(super) fn recursive_cte(&mut self, node: &'q QueryNode, cte: &'q RecursiveCteNode) -> Written {
        let union = if cte.union_all { "UNION ALL" } else { "UNION" };
        let left = self.node(&cte.left)?;
        let right = self.node(&cte.right)?;
        Ok(format!("({left}) {union} ({right}){}", self.modifiers(node)?))
    }

    /// ` RETURNING …`.
    pub(super) fn returning(&mut self, columns: &'q [ParsedExpression]) -> Written {
        if columns.is_empty() {
            return Ok(String::new());
        }
        let has_star = columns
            .iter()
            .any(|column| column.expression_type == ExpressionType::Star);
        let mut written = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            let sql = match &column.kind {
                ParsedExpressionKind::ColumnRef(reference) => self.column(reference, Use::Result)?,
                _ => self.expression(column)?,
            };
            let sql = if has_star {
                sql
            } else {
                as_result(sql, self.result_types.get(index))
            };
            written.push(match &column.kind {
                _ if !column.alias.is_empty() => format!("{sql} AS {}", self.identifier(&column.alias)?),
                ParsedExpressionKind::Star(_) | ParsedExpressionKind::ColumnRef(_) => sql,
                _ => format!("{sql} AS {}", column_name(column, index)?),
            });
        }
        Ok(format!(" RETURNING {}", written.join(", ")))
    }
}
