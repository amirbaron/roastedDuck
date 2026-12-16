//! Parse-tree nodes the binder builds itself (the queries of trigger expansions).

use roastedduck_ast::{
    AggregateHandling, BaseTableRef, CommonTableExpressionMap, ParsedExpression, QualifiedName, QueryNode,
    QueryNodeKind, SelectNode, TableRef, TableRefKind,
};
use roastedduck_common::ByteString;

/// A table reference of kind `kind` without alias or sample.
pub(crate) fn table_ref(kind: TableRefKind) -> TableRef {
    TableRef {
        external_dependency: roastedduck_ast::ExternalDependency::default(),
        alias: ByteString::new(),
        sample: None,
        query_location: None,
        kind,
        query_location_length: 0,
    }
}

/// `BaseTableRef` of `name`.
pub(crate) fn base_table(name: QualifiedName) -> TableRef {
    table_ref(TableRefKind::BaseTable(Box::new(BaseTableRef {
        column_name_alias: Vec::new(),
        at_clause: None,
        qualified_name: name,
    })))
}

/// A `SelectNode` with an empty FROM and nothing else.
pub(crate) fn select_node() -> SelectNode {
    SelectNode {
        select_list: Vec::new(),
        from_table: Box::new(table_ref(TableRefKind::Empty)),
        where_clause: None,
        group_expressions: Vec::new(),
        group_sets: Vec::new(),
        aggregate_handling: AggregateHandling::StandardHandling,
        having: None,
        sample: None,
        qualify: None,
    }
}

/// `*`.
pub(crate) fn star() -> ParsedExpression {
    ParsedExpression::star()
}

/// A query node without modifiers or CTEs.
pub(crate) fn query_node(kind: QueryNodeKind) -> QueryNode {
    QueryNode {
        modifiers: Vec::new(),
        cte_map: CommonTableExpressionMap::default(),
        kind,
    }
}
