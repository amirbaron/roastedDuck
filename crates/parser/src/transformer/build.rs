//! Constructors of parse-tree nodes with the defaults of DuckDB's C++ constructors.

use roastedduck_ast::{
    CaseCheck, CaseExpression, ColumnRefExpression, CommonTableExpressionMap, ComparisonExpression,
    ConjunctionExpression, DeleteQueryNode, ExpressionType, FunctionArgument, FunctionExpression,
    InsertQueryNode, MergeQueryNode, OperatorExpression, OrderModifier, ParsedExpression,
    ParsedExpressionKind, PositionalReferenceExpression, QualifiedName, QueryNode, QueryNodeKind, SelectNode,
    SelectStatement, SqlStatementKind, StarExpression, SubqueryRef, TableRef, TableRefKind, UpdateQueryNode,
};
use roastedduck_common::{CaseInsensitiveMap, OrderedMap};
use roastedduck_types::{LogicalType, Value};

/// `SetQueryLocation`: negative (unknown) locations are ignored.
pub fn set_location(expr: &mut ParsedExpression, location: i32) {
    if let Ok(location) = u64::try_from(location) {
        expr.query_location = Some(location);
    }
}

/// `SetQueryLocation` for table refs.
pub fn set_ref_location(table_ref: &mut TableRef, location: i32) {
    if let Ok(location) = u64::try_from(location) {
        table_ref.query_location = Some(location);
    }
}

/// `ConstantExpression(value)`.
pub fn constant(value: Value) -> ParsedExpression {
    ParsedExpression::constant(value)
}

/// `ColumnRefExpression(names)`.
pub fn column_ref<K: Into<roastedduck_common::ByteString>>(names: Vec<K>) -> ParsedExpression {
    ParsedExpression::new(
        ExpressionType::ColumnRef,
        ParsedExpressionKind::ColumnRef(ColumnRefExpression {
            column_names: names.into_iter().map(Into::into).collect(),
        }),
    )
}

/// `ColumnRefExpression(column_name, table_name)`.
pub fn qualified_column_ref(
    column: roastedduck_common::ByteString,
    table: roastedduck_common::ByteString,
) -> ParsedExpression {
    if table.is_empty() {
        column_ref(vec![column])
    } else {
        column_ref(vec![table, column])
    }
}

/// `StarExpression()` / `StarExpression(relation_name)`.
pub fn star_expression(relation_name: impl Into<roastedduck_common::ByteString>) -> StarExpression {
    StarExpression {
        relation_name: relation_name.into(),
        exclude_list: Vec::new(),
        replace_list: CaseInsensitiveMap::default(),
        rename_list: OrderedMap::default(),
        columns: false,
        expr: None,
    }
}

/// A plain `*`.
pub fn star() -> ParsedExpression {
    ParsedExpression::new(
        ExpressionType::Star,
        ParsedExpressionKind::Star(Box::new(star_expression(String::new()))),
    )
}

/// `FunctionExpression(catalog, schema, name, children, filter, order_bys, distinct,
/// is_operator, export_state)`; the name is lower-cased like DuckDB does.
#[allow(clippy::too_many_arguments, clippy::fn_params_excessive_bools)]
pub fn function_full(
    catalog: impl Into<roastedduck_common::ByteString>,
    schema: &roastedduck_ast::SchemaKey,
    name: impl AsRef<[u8]>,
    children: Vec<ParsedExpression>,
    filter: Option<Box<ParsedExpression>>,
    order_bys: OrderModifier,
    distinct: bool,
    is_operator: bool,
    export_state: bool,
) -> ParsedExpression {
    let name = roastedduck_common::ByteString::from(name.as_ref().to_ascii_lowercase());
    ParsedExpression::new(
        ExpressionType::Function,
        ParsedExpressionKind::Function(Box::new(FunctionExpression {
            qualified_name: QualifiedName::from_parts(catalog, schema, name),
            arguments: children.into_iter().map(FunctionArgument::from_child).collect(),
            filter,
            order_bys,
            distinct,
            is_operator,
            export_state,
            is_legacy_function_call: false,
        })),
    )
}

/// `FunctionExpression(name, children)`.
pub fn function(name: impl AsRef<[u8]>, children: Vec<ParsedExpression>) -> ParsedExpression {
    function_full(
        String::new(),
        &roastedduck_ast::SchemaKey::default(),
        name,
        children,
        None,
        OrderModifier { orders: Vec::new() },
        false,
        false,
        false,
    )
}

/// `OperatorExpression(type, children)`.
pub fn operator(expression_type: ExpressionType, children: Vec<ParsedExpression>) -> ParsedExpression {
    ParsedExpression::new(
        expression_type,
        ParsedExpressionKind::Operator(OperatorExpression { children }),
    )
}

/// `ComparisonExpression(type, left, right)`.
pub fn comparison(
    expression_type: ExpressionType,
    left: ParsedExpression,
    right: ParsedExpression,
) -> ParsedExpression {
    ParsedExpression::new(
        expression_type,
        ParsedExpressionKind::Comparison(ComparisonExpression {
            left: Box::new(left),
            right: Box::new(right),
        }),
    )
}

/// `ConjunctionExpression(type, left, right)`: children that are conjunctions of the
/// same type are flattened (`AddExpression`).
pub fn conjunction(
    expression_type: ExpressionType,
    left: ParsedExpression,
    right: ParsedExpression,
) -> ParsedExpression {
    let mut children = Vec::new();
    for child in [left, right] {
        if child.expression_type == expression_type
            && let ParsedExpressionKind::Conjunction(inner) = child.kind
        {
            children.extend(inner.children);
        } else {
            children.push(child);
        }
    }
    ParsedExpression::new(
        expression_type,
        ParsedExpressionKind::Conjunction(ConjunctionExpression { children }),
    )
}

/// `CastExpression(target, child, try_cast)`: the target is the type expression of the
/// (UNBOUND or resolved) type.
pub fn cast(target: &LogicalType, child: ParsedExpression, try_cast: bool) -> ParsedExpression {
    ParsedExpression::cast_to(child, ParsedExpression::type_of(target), try_cast)
}

/// A one-armed `CASE WHEN when THEN then ELSE else END`.
pub fn case_expression(checks: Vec<CaseCheck>, else_expr: ParsedExpression) -> ParsedExpression {
    ParsedExpression::new(
        ExpressionType::CaseExpr,
        ParsedExpressionKind::Case(CaseExpression {
            case_checks: checks,
            else_expr: Box::new(else_expr),
        }),
    )
}

/// `PositionalReferenceExpression(index)`.
pub fn positional_reference(index: u64) -> ParsedExpression {
    ParsedExpression::new(
        ExpressionType::PositionalReference,
        ParsedExpressionKind::PositionalReference(PositionalReferenceExpression { index }),
    )
}

/// A table ref with no alias, sample or location.
pub fn table_ref(kind: TableRefKind) -> TableRef {
    TableRef {
        external_dependency: roastedduck_ast::ExternalDependency::default(),
        alias: String::new().into(),
        sample: None,
        query_location: None,
        kind,
        query_location_length: 0,
    }
}

/// `EmptyTableRef`.
pub fn empty_table_ref() -> TableRef {
    table_ref(TableRefKind::Empty)
}

/// `SubqueryRef(subquery)`.
pub fn subquery_ref(subquery: SelectStatement) -> TableRef {
    table_ref(TableRefKind::Subquery(SubqueryRef {
        subquery: Box::new(subquery),
        column_name_alias: Vec::new(),
    }))
}

/// A `SelectNode` with an empty FROM and nothing else.
pub fn select_node() -> SelectNode {
    SelectNode {
        select_list: Vec::new(),
        from_table: Box::new(empty_table_ref()),
        where_clause: None,
        group_expressions: Vec::new(),
        group_sets: Vec::new(),
        aggregate_handling: roastedduck_ast::AggregateHandling::StandardHandling,
        having: None,
        sample: None,
        qualify: None,
    }
}

/// A query node without modifiers or CTEs.
pub fn query_node(kind: QueryNodeKind) -> QueryNode {
    QueryNode {
        modifiers: Vec::new(),
        cte_map: CommonTableExpressionMap::default(),
        kind,
    }
}

/// A `SelectStatement` around a query node.
pub fn select_statement(node: QueryNode) -> SelectStatement {
    SelectStatement {
        node: Box::new(node),
        named_param_map: CaseInsensitiveMap::default(),
    }
}

/// `ConstantExpression(Value(text))`.
pub fn varchar_constant(text: &str) -> ParsedExpression {
    constant(Value::varchar(text))
}

/// Native `ConstantExpression(Value(bytes))`; validation matches C++'s Value constructor.
pub fn try_varchar_constant(bytes: impl AsRef<[u8]>) -> roastedduck_common::Result<ParsedExpression> {
    Ok(constant(Value::try_varchar(bytes.as_ref())?))
}

/// `UUID::ToString(UUID::GenerateRandomUUID())`: a random version-4 UUID (the names of
/// the enum types PIVOT statements create).
pub fn random_uuid() -> String {
    use std::fmt::Write as _;
    use std::hash::{BuildHasher, Hasher};

    let state = std::collections::hash_map::RandomState::new();
    let mut bytes = [0_u8; 16];
    for (i, chunk) in bytes.chunks_mut(8).enumerate() {
        let mut hasher = state.build_hasher();
        hasher.write_usize(i);
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        chunk.copy_from_slice(&hasher.finish().to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = bytes.iter().fold(String::with_capacity(32), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Converts name bytes into a SQL value at DuckDB's checked VARCHAR boundary.
pub fn varchar_constant_bytes(text: &[u8]) -> roastedduck_common::Result<ParsedExpression> {
    Ok(constant(Value::try_varchar(text)?))
}

/// The query node of a data-modifying statement (`InsertStatement::node` and the like, which
/// 2.0 statements hold): its `WITH` clause becomes the node's CTE map. `None` for other
/// statements.
pub(crate) fn dml_query_node(kind: SqlStatementKind) -> Option<QueryNode> {
    let (cte_map, kind) = match kind {
        SqlStatementKind::Insert(insert) => {
            let insert = *insert;
            let qualified_name = QualifiedName::from_parts(insert.catalog, &insert.schema, insert.table);
            let node = InsertQueryNode {
                select_statement: insert.select_statement,
                columns: insert.columns,
                returning_list: insert.returning_list,
                on_conflict_info: insert.on_conflict_info,
                table_ref: insert.table_ref,
                default_values: insert.default_values,
                column_order: insert.column_order,
                qualified_name,
            };
            (insert.cte_map, QueryNodeKind::Insert(Box::new(node)))
        }
        SqlStatementKind::Update(update) => {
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
        SqlStatementKind::Delete(delete) => {
            let delete = *delete;
            let node = DeleteQueryNode {
                condition: delete.condition,
                table: delete.table,
                using_clauses: delete.using_clauses,
                returning_list: delete.returning_list,
            };
            (delete.cte_map, QueryNodeKind::Delete(node))
        }
        SqlStatementKind::MergeInto(merge) => {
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
    let mut node = query_node(kind);
    node.cte_map = cte_map;
    Some(node)
}
