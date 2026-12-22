//! The two forms of a data-modifying statement: the statement and the query node that is the
//! body of a CTE. 2.0's C++ statements hold the node (`InsertStatement::node` and the like).

use roastedduck_common::ByteString;

use crate::{
    DeleteQueryNode, DeleteStatement, InsertQueryNode, InsertStatement, MergeIntoStatement, MergeQueryNode,
    QualifiedName, QueryNode, QueryNodeKind, SchemaKey, SqlStatementKind, UpdateQueryNode, UpdateStatement,
};

impl SqlStatementKind {
    /// The query node of a data-modifying statement, whose `WITH` clause becomes the CTE map
    /// of the node. `None` for other statements.
    pub fn into_dml_node(self) -> Option<QueryNode> {
        let (cte_map, kind) = match self {
            Self::Insert(insert) => {
                let insert = *insert;
                let node = InsertQueryNode {
                    select_statement: insert.select_statement,
                    columns: insert.columns,
                    returning_list: insert.returning_list,
                    on_conflict_info: insert.on_conflict_info,
                    table_ref: insert.table_ref,
                    default_values: insert.default_values,
                    column_order: insert.column_order,
                    qualified_name: QualifiedName::from_parts(insert.catalog, &insert.schema, insert.table),
                };
                (insert.cte_map, QueryNodeKind::Insert(Box::new(node)))
            }
            Self::Update(update) => {
                let update = *update;
                let node = UpdateQueryNode {
                    table: update.table,
                    from_table: update.from_table,
                    returning_list: update.returning_list,
                    set_info: update.set_info,
                    prioritize_table_when_binding: update.prioritize_table_when_binding,
                };
                (update.cte_map, QueryNodeKind::Update(node))
            }
            Self::Delete(delete) => {
                let delete = *delete;
                let node = DeleteQueryNode {
                    condition: delete.condition,
                    table: delete.table,
                    using_clauses: delete.using_clauses,
                    returning_list: delete.returning_list,
                };
                (delete.cte_map, QueryNodeKind::Delete(node))
            }
            Self::MergeInto(merge) => {
                let merge = *merge;
                let node = MergeQueryNode {
                    target: merge.target,
                    source: merge.source,
                    join_condition: merge.join_condition,
                    using_columns: merge.using_columns,
                    actions: merge.actions.into_iter().collect(),
                    returning_list: merge.returning_list,
                };
                (merge.cte_map, QueryNodeKind::Merge(Box::new(node)))
            }
            _ => return None,
        };
        Some(QueryNode {
            modifiers: Vec::new(),
            cte_map,
            kind,
        })
    }
}

impl QueryNode {
    /// The statement of a data-modifying node. `None` for other nodes.
    pub fn into_dml_statement(self) -> Option<SqlStatementKind> {
        let cte_map = self.cte_map;
        Some(match self.kind {
            QueryNodeKind::Insert(insert) => {
                let insert = *insert;
                let (catalog, schema, table) = insert.qualified_name.into_parts_or(
                    ByteString::new(),
                    SchemaKey::default(),
                    ByteString::new(),
                );
                SqlStatementKind::Insert(Box::new(InsertStatement {
                    select_statement: insert.select_statement,
                    columns: insert.columns,
                    catalog,
                    schema,
                    table,
                    table_ref: insert.table_ref,
                    returning_list: insert.returning_list,
                    on_conflict_info: insert.on_conflict_info,
                    cte_map,
                    default_values: insert.default_values,
                    column_order: insert.column_order,
                }))
            }
            QueryNodeKind::Update(update) => SqlStatementKind::Update(Box::new(UpdateStatement {
                table: update.table,
                from_table: update.from_table,
                set_info: update.set_info,
                returning_list: update.returning_list,
                cte_map,
                prioritize_table_when_binding: update.prioritize_table_when_binding,
            })),
            QueryNodeKind::Delete(delete) => SqlStatementKind::Delete(Box::new(DeleteStatement {
                table: delete.table,
                condition: delete.condition,
                using_clauses: delete.using_clauses,
                returning_list: delete.returning_list,
                cte_map,
            })),
            QueryNodeKind::Merge(merge) => {
                let merge = *merge;
                SqlStatementKind::MergeInto(Box::new(MergeIntoStatement {
                    target: merge.target,
                    source: merge.source,
                    join_condition: merge.join_condition,
                    using_columns: merge.using_columns,
                    actions: merge.actions.into_iter().collect(),
                    returning_list: merge.returning_list,
                    cte_map,
                }))
            }
            _ => return None,
        })
    }
}
