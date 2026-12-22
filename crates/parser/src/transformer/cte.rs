//! Common table expressions (`transform_cte.cpp`).

use roastedduck_ast::{
    CommonTableExpressionInfo, CommonTableExpressionMap, CteMaterialize, ParsedExpression, QueryNodeKind,
    RecursiveCteNode, SelectStatement,
};
use roastedduck_common::{Error, Result};
use roastedduck_pg_parser::nodes::{
    CommonTableExpr, CteMaterialize as PgCteMaterialize, Node, SetOperation, WithClause,
};

use super::build;
use super::{Transformer, cast_node, required, string_list};

impl<'a> Transformer<'a> {
    /// `TransformCTE`: the WITH clause into `cte_map`.
    pub(crate) fn transform_cte(
        &mut self,
        with: &'a WithClause,
        cte_map: &mut CommonTableExpressionMap,
    ) -> Result<()> {
        // `stored_cte_map.push_back(cte_map)`: the map is recorded before it is filled, so
        // CTEs see the earlier ones of the same WITH clause.
        let slot = self.may_pivot().then(|| {
            let frame = self.frame();
            frame.stored_cte_maps.push(CommonTableExpressionMap::default());
            frame.stored_cte_maps.len() - 1
        });
        for node in &with.ctes {
            let cte: &'a CommonTableExpr = cast_node(node)?;
            let mut key_targets = Vec::new();
            if cte
                .recursive_keys
                .first()
                .is_some_and(|key| !matches!(key, Node::List(list) if list.is_empty()))
            {
                self.transform_expression_list(&cte.recursive_keys, &mut key_targets)?;
            }
            let aliases = string_list(&cte.aliascolnames)?;
            if !cte.ctecolnames.is_empty() {
                return Err(Error::not_implemented(
                    "Column name setting not supported in CTEs",
                ));
            }
            if !cte.ctecoltypes.is_empty() {
                return Err(Error::not_implemented(
                    "Column type setting not supported in CTEs",
                ));
            }
            if !cte.ctecoltypmods.is_empty() {
                return Err(Error::not_implemented(
                    "Column type modification not supported in CTEs",
                ));
            }
            if !cte.ctecolcollations.is_empty() {
                return Err(Error::not_implemented("CTE collations not supported"));
            }
            let query = cte
                .ctequery
                .as_ref()
                .ok_or_else(|| Error::parser("A CTE needs a query"))?;
            let query_node = if matches!(query, Node::SelectStmt(_)) {
                if cte.cterecursive || with.recursive {
                    self.transform_recursive_cte(cte, &aliases, &key_targets)?.node
                } else {
                    self.child(|child| child.transform_select_stmt_node(query, true))?
                        .node
                }
            } else {
                if cte.cterecursive || with.recursive {
                    return Err(Error::parser(if matches!(query, Node::CopyStmt(_)) {
                        "Recursive CTEs with COPY statements are not supported"
                    } else {
                        "Recursive CTEs with DML statements are not supported"
                    }));
                }
                let kind = self.child(|child| child.transform_statement_internal(query))?;
                let node = match kind {
                    roastedduck_ast::SqlStatementKind::Copy(info) => {
                        if info.is_from {
                            return Err(Error::parser("COPY FROM cannot be used as a CTE body"));
                        }
                        build::query_node(QueryNodeKind::Copy(roastedduck_ast::CopyQueryNode {
                            info: *info,
                        }))
                    }
                    kind @ (roastedduck_ast::SqlStatementKind::Insert(_)
                    | roastedduck_ast::SqlStatementKind::Update(_)
                    | roastedduck_ast::SqlStatementKind::Delete(_)) => kind
                        .into_dml_node()
                        .ok_or_else(|| Error::internal("expected a DML query node"))?,
                    _ => {
                        return Err(Error::parser(
                            "A CTE body must be a SELECT, INSERT, UPDATE, DELETE, or COPY TO statement",
                        ));
                    }
                };
                Box::new(node)
            };
            let cte_name = cte.ctename.clone().unwrap_or_default();
            if cte_map.map.contains_key(&cte_name) {
                return Err(Error::parser(roastedduck_common::byte_format!(
                    "Duplicate CTE name \"{}\"",
                    roastedduck_types::identifier::write_quoted_bytes(&cte_name, b'"')
                )));
            }
            let materialized = match cte.ctematerialized {
                PgCteMaterialize::Default => CteMaterialize::CteMaterializeDefault,
                PgCteMaterialize::Always => CteMaterialize::CteMaterializeAlways,
                PgCteMaterialize::Never => CteMaterialize::CteMaterializeNever,
            };
            let info = CommonTableExpressionInfo {
                aliases: aliases.into_iter().collect(),
                query_node,
                materialized,
                key_targets,
                payload_aggregates: Vec::new(),
                is_trigger_generated: false,
            };
            if let Some(slot) = slot {
                self.frame().stored_cte_maps[slot]
                    .map
                    .insert(cte_name.clone(), info.clone());
            }
            cte_map.map.insert(cte_name, info);
        }
        Ok(())
    }

    /// `TransformRecursiveCTE`: a UNION becomes a recursive CTE node; anything else is a
    /// plain query.
    fn transform_recursive_cte(
        &mut self,
        cte: &'a CommonTableExpr,
        aliases: &[roastedduck_common::ByteString],
        key_targets: &[ParsedExpression],
    ) -> Result<SelectStatement> {
        let query = required(cte.ctequery.as_ref(), "CTE query")?;
        let stmt = cast_node::<roastedduck_pg_parser::nodes::SelectStmt>(query)?;
        if stmt.op != SetOperation::Union {
            let node = self.transform_select_node(query, true)?;
            return Ok(build::select_statement(node));
        }
        let mut cte_map = CommonTableExpressionMap::default();
        if let Some(with) = &stmt.with_clause {
            self.transform_cte(with, &mut cte_map)?;
        }
        let left =
            self.transform_select_node(required(stmt.larg.as_ref(), "recursive CTE operand")?, true)?;
        let right =
            self.transform_select_node(required(stmt.rarg.as_ref(), "recursive CTE operand")?, true)?;
        let mut node = build::query_node(QueryNodeKind::RecursiveCte(Box::new(RecursiveCteNode {
            cte_name: cte.ctename.clone().unwrap_or_default(),
            union_all: stmt.all,
            left: Box::new(left),
            right: Box::new(right),
            aliases: aliases.iter().map(Into::into).collect(),
            key_targets: key_targets.to_vec(),
        })));
        node.cte_map = cte_map;
        if stmt.limit_count.is_some() || stmt.limit_offset.is_some() {
            return Err(Error::parser(
                "LIMIT or OFFSET in a recursive query is not allowed",
            ));
        }
        if !stmt.sort_clause.is_empty() {
            return Err(Error::parser("ORDER BY in a recursive query is not allowed"));
        }
        Ok(build::select_statement(node))
    }
}
