//! Parse-tree nodes that do not come from a parser: the queries of trigger expansions and those
//! that stand for what a server runs.

use crate::{
    AggregateHandling, BaseTableRef, CommonTableExpressionMap, JoinRef, JoinRefType, JoinType, OrderType,
    ParsedExpression, QualifiedName, QueryNode, QueryNodeKind, SelectNode, TableRef, TableRefKind,
};
use roastedduck_common::ByteString;

/// A table reference of kind `kind` without alias or sample.
pub fn table_ref(kind: TableRefKind) -> TableRef {
    TableRef {
        external_dependency: crate::ExternalDependency::default(),
        alias: ByteString::new(),
        sample: None,
        query_location: None,
        kind,
        query_location_length: 0,
    }
}

/// `BaseTableRef` of `name`.
pub fn base_table(name: QualifiedName) -> TableRef {
    table_ref(TableRefKind::BaseTable(Box::new(BaseTableRef {
        column_name_alias: Vec::new(),
        at_clause: None,
        qualified_name: name,
    })))
}

/// `left CROSS JOIN right`.
pub fn cross_join(left: TableRef, right: TableRef) -> TableRef {
    table_ref(TableRefKind::Join(Box::new(JoinRef {
        left: Box::new(left),
        right: Box::new(right),
        condition: None,
        join_type: JoinType::Inner,
        ref_type: JoinRefType::Cross,
        using_columns: Vec::new(),
        delim_flipped: false,
        duplicate_eliminated_columns: Vec::new(),
        is_implicit: false,
        ranking_expression: None,
        nearest_count: 0,
        nearest_order_type: OrderType::Ascending,
        nearest_approx: false,
    })))
}

/// A `SelectNode` with an empty FROM and nothing else.
pub fn select_node() -> SelectNode {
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
pub fn star() -> ParsedExpression {
    ParsedExpression::star()
}

/// A query node without modifiers or CTEs.
pub fn query_node(kind: QueryNodeKind) -> QueryNode {
    QueryNode {
        modifiers: Vec::new(),
        cte_map: CommonTableExpressionMap::default(),
        kind,
    }
}
