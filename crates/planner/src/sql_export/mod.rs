//! DuckDB 2.0.1's logical-plan-to-SQL exporter (`src/planner/sql_export/`,
//! `LogicalPlanSQLExporter::Export`): an optimized logical plan becomes one query whose
//! result is the plan's, written as a parse tree and formatted with the core SQL formatter.
//! It serves `EXPLAIN (SQL)` and the `explain_sql` / `explain_sql_strict` statement
//! verifications.
//!
//! Every operator becomes a SELECT over its children's relations: a child is a subquery
//! aliased `r<N>(c0, c1, ...)`, base tables are `catalog.schema.table AS r<N>(column0, ...)`,
//! and a child that is a plain projection of named relations is merged into its parent
//! (`PlainScope`). Constructs without a faithful SQL spelling fail with an issue; the
//! caller decides whether that is an error (`EXPLAIN (SQL)`, `explain_sql_strict`) or a
//! fallback to the original statement (`explain_sql`).
//!
//! Not ported: the composition rules of `sql_export_composition.cpp` (they only merge
//! scopes, the SQL means the same), data-modifying statements (`sql_export_dml.cpp`),
//! PIVOT, secure views, scalar LIMIT inputs read from other relations, USING KEY
//! recursive CTEs, RANGE frames with offsets and lambdas: these are refused.

mod composition;
mod dml;
pub(crate) mod expression;
mod limit;
mod pivot;

use std::collections::HashSet;

use roastedduck_ast::{
    CommonTableExpressionInfo, CommonTableExpressionMap, CteMaterialize, DistinctModifier, ExpressionListRef,
    ExpressionType, FunctionArgument, JoinRef, JoinRefType, LimitModifier, LimitValueType, OrderModifier,
    OrdinalityType, ParsedExpression, ParsedExpressionKind, QualifiedName, QueryNode, QueryNodeKind, RecursiveCteNode,
    ResultModifier, SelectNode, SelectStatement, SetOperationNode, SetOperationType, SubqueryRef, TableFunctionRef,
    TableRef, TableRefKind,
};
use roastedduck_ast::{BaseTableRef, JoinType};
use roastedduck_common::ByteString;
use roastedduck_storage::TableFilter;
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

pub(crate) use self::expression::{BindingContext, ExpressionExporter, ResolvedColumn};
use self::expression::{
    conjoin, conjoin2, export_constant, is_sql_value_type, order_expression, system_function,
};
use crate::ColumnBinding;
use crate::binder::query_node::builtin_scalar;
use crate::context::ClientContext;
use crate::expression::{BoundOrderByNode, Expression, ExpressionKind};
use crate::generated::enums::LogicalOperatorType;
use crate::logical_plan_verifier::{VerificationConstruct, VerificationIssue, VerificationIssueCode};
use crate::operator::{LogicalGet, LogicalKind, LogicalOperator};

/// A result of the exporter: its value, or the issues that keep it from SQL
/// (`LogicalPlanVerificationResult`).
pub type ExportResult<T> = std::result::Result<T, Vec<VerificationIssue>>;

/// One output column of an exported relation (`LogicalPlanSQLExportField`).
#[derive(Clone, Debug)]
pub struct ExportField {
    pub binding: ColumnBinding,
    /// The type the exported SQL expression has.
    pub ty: LogicalType,
    /// The optimizer-selected type of the bound plan, when it differs.
    pub optimizer_type: Option<LogicalType>,
}

/// An exported relation: a query and the bindings of its columns
/// (`LogicalPlanSQLExportRelation`). A zero-column relation has a placeholder column that
/// `fields` leaves out.
#[derive(Clone, Debug)]
pub struct ExportRelation {
    pub query: QueryNode,
    pub fields: Vec<ExportField>,
}

/// A child relation under the alias its parent reads it by (`LogicalPlanSQLExportedChild`).
#[derive(Debug)]
struct ExportedChild {
    relation: ExportRelation,
    alias: ByteString,
}

fn unsupported(code: VerificationIssueCode, message: impl Into<String>) -> Vec<VerificationIssue> {
    vec![VerificationIssue::new(code, message)]
}

/// `PlanUnsupportedFeature` / `UnsupportedFeature`.
pub(crate) fn unsupported_feature(message: impl Into<String>) -> Vec<VerificationIssue> {
    unsupported(VerificationIssueCode::UnsupportedExportFeature, message)
}

fn unsupported_operator() -> Vec<VerificationIssue> {
    unsupported(
        VerificationIssueCode::UnsupportedOperator,
        "The logical operator does not have a SQL AST representation in this exporter",
    )
}

/// `UnsupportedSource`, with the table function it is about.
fn unsupported_source(function: &str, guard: &str) -> Vec<VerificationIssue> {
    if crate::operator::debug_plan_enabled() {
        eprintln!("sql export: source {function} refused ({guard})");
    }
    let mut issue = VerificationIssue::new(
        VerificationIssueCode::UnsupportedSource,
        "The logical source does not expose structural SQL export semantics",
    );
    issue.construct = Some(VerificationConstruct::SourceFunction(function.to_owned()));
    vec![issue]
}

/// `FieldIdentifier`: `c<ordinal>`.
fn field_identifier(ordinal: usize) -> ByteString {
    ByteString::from(format!("c{ordinal}"))
}

fn table_ref(kind: TableRefKind, alias: ByteString) -> TableRef {
    TableRef {
        alias,
        sample: None,
        query_location: None,
        query_location_length: 0,
        external_dependency: roastedduck_ast::ExternalDependency::default(),
        kind,
    }
}

fn empty_select() -> SelectNode {
    SelectNode {
        select_list: Vec::new(),
        from_table: Box::new(table_ref(TableRefKind::Empty, ByteString::new())),
        where_clause: None,
        group_expressions: Vec::new(),
        group_sets: Vec::new(),
        aggregate_handling: roastedduck_ast::AggregateHandling::StandardHandling,
        having: None,
        sample: None,
        qualify: None,
    }
}

fn select_query(select: SelectNode) -> QueryNode {
    QueryNode {
        modifiers: Vec::new(),
        cte_map: CommonTableExpressionMap::default(),
        kind: QueryNodeKind::Select(Box::new(select)),
    }
}

fn as_select(query: &QueryNode) -> Option<&SelectNode> {
    match &query.kind {
        QueryNodeKind::Select(select) => Some(select),
        _ => None,
    }
}

fn column(names: Vec<ByteString>) -> ParsedExpression {
    ParsedExpression::column_ref(names)
}

/// `CreateSubquery`: the child as `(query) AS alias(c0, c1, ...)`.
fn create_subquery(child: ExportedChild) -> TableRef {
    let column_name_alias = (0..child.relation.fields.len()).map(field_identifier).collect();
    table_ref(
        TableRefKind::Subquery(SubqueryRef {
            subquery: Box::new(SelectStatement {
                node: Box::new(child.relation.query),
                named_param_map: Default::default(),
            }),
            column_name_alias,
        }),
        child.alias,
    )
}

/// `CollectScopeAliases`: the aliases a FROM clause binds, or `false` when it is not a
/// tree of aliased relations.
fn collect_scope_aliases(table: &TableRef, aliases: &mut HashSet<Vec<u8>>) -> bool {
    if table.sample.is_some() {
        return false;
    }
    if !table.alias.is_empty() {
        return aliases.insert(table.alias.as_bytes().to_ascii_lowercase());
    }
    match &table.kind {
        TableRefKind::Join(join) => {
            collect_scope_aliases(&join.left, aliases) && collect_scope_aliases(&join.right, aliases)
        }
        _ => false,
    }
}

/// `PlainScope`: a SELECT of `alias.column` references over named relations, whose FROM
/// and WHERE its parent can take over.
fn plain_scope(query: &QueryNode) -> bool {
    if !query.modifiers.is_empty() || !query.cte_map.map.is_empty() {
        return false;
    }
    let Some(select) = as_select(query) else {
        return false;
    };
    if select.sample.is_some() || select.from_table.sample.is_some() {
        return false;
    }
    if !select.group_expressions.is_empty()
        || !select.group_sets.is_empty()
        || select.having.is_some()
        || select.qualify.is_some()
        || select.aggregate_handling != roastedduck_ast::AggregateHandling::StandardHandling
    {
        return false;
    }
    let mut aliases = HashSet::new();
    if !collect_scope_aliases(&select.from_table, &mut aliases) {
        return false;
    }
    select.select_list.iter().all(|expression| match &expression.kind {
        ParsedExpressionKind::ColumnRef(column) => {
            column.column_names.len() == 2 && aliases.contains(&column.column_names[0].as_bytes().to_ascii_lowercase())
        }
        _ => false,
    })
}

/// The column names of a plain scope's select list entry.
fn plain_column_names(query: &QueryNode, index: usize) -> Vec<ByteString> {
    match as_select(query).map(|select| &select.select_list[index].kind) {
        Some(ParsedExpressionKind::ColumnRef(column)) => column.column_names.clone(),
        _ => Vec::new(),
    }
}

/// `ChildColumn`: field `index` of a child, read through its plain scope when it has one.
fn child_column(child: &ExportedChild, index: usize, plain: bool) -> ParsedExpression {
    if plain {
        return column(plain_column_names(&child.relation.query, index));
    }
    column(vec![child.alias.clone(), field_identifier(index)])
}

/// `SetChildScope`: the FROM clause of `select` reads the child, merging a plain scope.
fn set_child_scope(select: &mut SelectNode, child: ExportedChild, plain: bool) {
    if !plain {
        select.from_table = Box::new(create_subquery(child));
        return;
    }
    let QueryNodeKind::Select(source) = child.relation.query.kind else {
        unreachable!("a plain scope is a SELECT");
    };
    let source = *source;
    select.from_table = source.from_table;
    select.where_clause = conjoin2(source.where_clause.map(|w| *w), select.where_clause.take().map(|w| *w)).map(Box::new);
}

/// `CreateBindingContext`: every field of the children by the name the parent reads it
/// with.
fn binding_context(children: &[(&ExportedChild, bool)]) -> BindingContext {
    let mut context = BindingContext {
        discard_optimizer_metadata: true,
        ..BindingContext::default()
    };
    for (child, plain) in children {
        for (index, field) in child.relation.fields.iter().enumerate() {
            let names = if *plain {
                plain_column_names(&child.relation.query, index)
            } else {
                vec![child.alias.clone(), field_identifier(index)]
            };
            context.entries.insert(
                field.binding,
                ResolvedColumn {
                    names,
                    ty: field.ty.clone(),
                    optimizer_type: field.optimizer_type.clone(),
                },
            );
        }
    }
    context
}

/// `PropagateSemanticTypes`: a field forwarded from a child keeps the child's SQL type.
fn propagate_semantic_types(fields: &mut [ExportField], children: &[&ExportedChild]) {
    for field in fields.iter_mut() {
        for child in children {
            for child_field in &child.relation.fields {
                if field.binding != child_field.binding || field.ty == child_field.ty {
                    continue;
                }
                field.optimizer_type = Some(std::mem::replace(&mut field.ty, child_field.ty.clone()));
            }
        }
    }
}

/// `SemanticExpressionType`: the SQL type of an expression over the binding context.
fn semantic_expression_type(expression: &Expression, context: &BindingContext) -> LogicalType {
    let expression = composition::semantic(expression);
    if let ExpressionKind::ColumnRef(column) = &expression.kind
        && let Some(resolved) = context.resolve(column.binding)
    {
        let matches_optimizer_type = resolved
            .optimizer_type
            .as_ref()
            .is_some_and(|ty| ty == &expression.return_type);
        if resolved.ty == expression.return_type || matches_optimizer_type {
            return resolved.ty.clone();
        }
    }
    expression.return_type.clone()
}

/// `ApplySemanticType`.
fn apply_semantic_type(field: &mut ExportField, expression: &Expression, context: &BindingContext) {
    let semantic = semantic_expression_type(expression, context);
    if semantic == field.ty {
        return;
    }
    field.optimizer_type = Some(std::mem::replace(&mut field.ty, semantic));
}

/// `IsIdentityProjection`.
fn is_identity_projection(expressions: &[Expression], fields: &[ExportField]) -> bool {
    expressions.len() == fields.len()
        && expressions.iter().zip(fields).all(|(expression, field)| match &expression.kind {
            ExpressionKind::ColumnRef(column) => {
                column.depth == 0
                    && column.binding == field.binding
                    && expression.return_type == field.ty
                    && expression::varchar_collation(&expression.return_type) == expression::varchar_collation(&field.ty)
            }
            _ => false,
        })
}

/// `HasSimpleGroups`: groups that are distinct column references, in one grouping set.
fn has_simple_groups(aggregate: &crate::operator::LogicalAggregate) -> bool {
    if !aggregate.grouping_functions.is_empty() || aggregate.grouping_sets.len() > 1 {
        return false;
    }
    if aggregate
        .grouping_sets
        .first()
        .is_some_and(|set| set.len() != aggregate.groups.len())
    {
        return false;
    }
    let mut bindings = HashSet::new();
    aggregate.groups.iter().all(|group| match &group.kind {
        ExpressionKind::ColumnRef(column) => column.depth == 0 && bindings.insert(column.binding),
        _ => false,
    })
}

struct NamedRelation {
    index: u64,
    name: ByteString,
    is_recurring: bool,
    references: usize,
}

/// `LogicalPlanSQLExportContext`: alias allocation and the named relations (CTEs) in
/// scope.
struct ExportContext<'a> {
    client: &'a ClientContext,
    next_ordinal: u64,
    aliases: HashSet<Vec<u8>>,
    named: Vec<NamedRelation>,
    /// Scalar producers shared by the current LIMIT and its child query.
    limit_sources: Vec<(u64, ExportedChild)>,
    /// Whether the nearest LIMIT or Top-N above has kept the offset of the query.
    has_unpruned_offset: bool,
}

impl<'a> ExportContext<'a> {
    fn new(client: &'a ClientContext) -> Self {
        Self {
            client,
            next_ordinal: 0,
            aliases: HashSet::new(),
            named: Vec::new(),
            limit_sources: Vec::new(),
            has_unpruned_offset: false,
        }
    }

    /// `NextRelationAlias`: the preferred name when it is free, else the next `r<N>`.
    fn next_alias(&mut self, preferred: &[u8]) -> ByteString {
        if !preferred.is_empty() && self.aliases.insert(preferred.to_ascii_lowercase()) {
            return ByteString::from(preferred);
        }
        loop {
            let name = format!("r{}", self.next_ordinal);
            self.next_ordinal += 1;
            if self.aliases.insert(name.as_bytes().to_vec()) {
                return ByteString::from(name);
            }
        }
    }

    fn reference_named(&mut self, index: u64, is_recurring: bool) -> Option<ByteString> {
        let relation = self
            .named
            .iter_mut()
            .rev()
            .find(|relation| relation.index == index && relation.is_recurring == is_recurring)?;
        relation.references += 1;
        Some(relation.name.clone())
    }

    /// `Export` with `EnsureSQLProjection`.
    fn export(&mut self, op: &LogicalOperator) -> ExportResult<ExportRelation> {
        let mut result = if let Some((_, child)) = self
            .limit_sources
            .iter()
            .rev()
            .find(|(id, _)| *id == op.node_id())
        {
            let fields = child.relation.fields.clone();
            let alias = child.alias.clone();
            let select = self.create_named_source(&alias, &fields, false);
            ExportRelation { query: select_query(select), fields }
        } else {
            roastedduck_common::stack::grow(|| self.export_operator(op))?
        };
        if result.fields.is_empty()
            && let QueryNodeKind::Select(select) = &mut result.query.kind
            && select.select_list.is_empty()
        {
            // SQL needs a SELECT expression even when the relation only carries row counts.
            select.select_list.push(ParsedExpression::null_constant());
        }
        Ok(result)
    }

    /// `ExportChild`: the child under a fresh alias.
    fn export_child(&mut self, op: &LogicalOperator) -> ExportResult<ExportedChild> {
        let relation = self.export(op)?;
        let alias = self.next_alias(b"");
        Ok(ExportedChild { relation, alias })
    }

    /// `CreateFields`.
    fn create_fields(op: &LogicalOperator) -> ExportResult<Vec<ExportField>> {
        let bindings = op.column_bindings();
        let mut fields = Vec::with_capacity(bindings.len());
        for (binding, ty) in bindings.into_iter().zip(&op.types) {
            if !is_sql_value_type(ty) {
                return Err(unsupported_feature("Output type cannot be represented in SQL"));
            }
            fields.push(ExportField {
                binding,
                ty: ty.clone(),
                optimizer_type: None,
            });
        }
        Ok(fields)
    }

    /// `ForwardFields`: the child's columns in the order of `fields`.
    fn forward_fields(child: &ExportedChild, fields: &[ExportField], plain: bool) -> SelectNode {
        let mut select = empty_select();
        for field in fields {
            if let Some(index) = child
                .relation
                .fields
                .iter()
                .position(|child_field| child_field.binding == field.binding)
            {
                let expression = child_column(child, index, plain).with_alias(field_identifier(select.select_list.len()));
                select.select_list.push(expression);
            }
        }
        select
    }

    /// `CreateNamedSource`: `SELECT alias.c0, ... FROM name AS alias(c0, ...)`.
    fn create_named_source(&mut self, name: &ByteString, fields: &[ExportField], recurring: bool) -> SelectNode {
        let alias = self.next_alias(b"");
        let qualified_name = if recurring {
            QualifiedName::from_path(vec!["recurring".into(), name.clone()])
        } else {
            QualifiedName::new(name.clone())
        };
        let mut select = empty_select();
        let mut column_name_alias = Vec::with_capacity(fields.len());
        for index in 0..fields.len() {
            column_name_alias.push(field_identifier(index));
            select
                .select_list
                .push(column(vec![alias.clone(), field_identifier(index)]));
        }
        select.from_table = Box::new(table_ref(
            TableRefKind::BaseTable(Box::new(BaseTableRef {
                column_name_alias,
                at_clause: None,
                qualified_name,
            })),
            alias,
        ));
        select
    }

    /// Reference the public relation and replay caller predicates. In particular,
    /// a failed mapping must never fall back to exporting the view's child.
    fn export_secure_view(&mut self, op: &LogicalOperator, view: &crate::operator::LogicalSecureView) -> ExportResult<ExportRelation> {
        let source = view.source.as_ref().ok_or_else(|| unsupported_feature(
            "The secure view does not retain its qualified source metadata",
        ))?;
        if source.name.path.is_empty() || source.name.path.iter().any(|part| part.is_empty())
            || source.types.is_empty() || !source.types.iter().all(expression::is_sql_representable) {
            return Err(unsupported_feature("The secure view source cannot be represented in SQL"));
        }
        if source.filters.len() != view.pushed_filters.len() {
            return Err(unsupported_feature(
                "The secure view does not retain every caller predicate",
            ));
        }
        let fields = Self::create_fields(op)?;
        let alias = self.next_alias(b"");
        let mut context = BindingContext::default();
        let mut column_name_alias = Vec::with_capacity(source.types.len());
        for (i, ty) in source.types.iter().enumerate() {
            let name = field_identifier(i);
            column_name_alias.push(name.clone());
            context.entries.insert(
                ColumnBinding::new(0, i as u64),
                ResolvedColumn {
                    names: vec![alias.clone(), name],
                    ty: ty.clone(),
                    optimizer_type: None,
                },
            );
        }
        let mut select = empty_select();
        select.from_table = Box::new(table_ref(
            TableRefKind::BaseTable(Box::new(BaseTableRef {
                column_name_alias,
                at_clause: None,
                qualified_name: source.name.clone(),
            })),
            alias,
        ));
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        for (index, field) in fields.iter().enumerate() {
            let mut candidates = source.outputs.iter().filter(|(binding, expr)| {
                *binding == field.binding && expr.return_type.equals_including_collation(&field.ty)
            });
            let Some((_, expr)) = candidates.next() else {
                return Err(unsupported_feature(
                    "The secure view output mapping is incomplete",
                ));
            };
            if candidates.any(|(_, other)| !expr.equals(other)) {
                return Err(unsupported_feature("The secure view output mapping is ambiguous"));
            }
            select
                .select_list
                .push(exporter.export(expr)?.with_alias(field_identifier(index)));
        }
        let predicates = source
            .filters
            .iter()
            .map(|predicate| exporter.export(predicate))
            .collect::<ExportResult<Vec<_>>>()?;
        select.where_clause = conjoin(predicates).map(Box::new);
        Ok(ExportRelation { query: select_query(select), fields })
    }

    fn export_operator(&mut self, op: &LogicalOperator) -> ExportResult<ExportRelation> {
        match &op.kind {
            LogicalKind::Insert(_)
            | LogicalKind::Update(_)
            | LogicalKind::Delete(_)
            | LogicalKind::MergeInto(_) => self.export_write(op, None),
            LogicalKind::Get(get) => self.export_get(op, get),
            LogicalKind::Pivot { bound_pivot, .. } => self.export_pivot(op, bound_pivot),
            LogicalKind::SecureView(view) => self.export_secure_view(op, view),
            LogicalKind::Filter { projection_map } => self.export_filter(op, projection_map),
            LogicalKind::Projection { .. } => self.export_projection(op),
            LogicalKind::Aggregate(aggregate) => self.export_aggregate(op, aggregate),
            LogicalKind::Order { orders, .. } => self.export_ordered(op, orders),
            LogicalKind::TopN {
                orders,
                limit,
                offset,
                unpruned_offset,
                ..
            } => {
                let above = std::mem::replace(&mut self.has_unpruned_offset, unpruned_offset.is_some());
                let result = self.export_ordered(op, orders);
                self.has_unpruned_offset = above;
                let mut result = result?;
                let offset = unpruned_offset.unwrap_or(*offset);
                result.query.modifiers.push(ResultModifier::Limit(LimitModifier {
                    limit: Some(Box::new(ParsedExpression::constant(Value::bigint(*limit as i64)))),
                    offset: Some(Box::new(ParsedExpression::constant(Value::bigint(offset as i64)))),
                    limit_type: LimitValueType::RowCount,
                }));
                Ok(result)
            }
            LogicalKind::Limit {
                limit,
                offset,
                unpruned_offset,
            } => {
                let above = std::mem::replace(&mut self.has_unpruned_offset, unpruned_offset.is_some());
                let unpruned_offset = unpruned_offset.map(crate::BoundLimitNode::ConstantValue);
                let result = self.export_limit(op, limit, unpruned_offset.as_ref().unwrap_or(offset));
                self.has_unpruned_offset = above;
                result
            }
            LogicalKind::Distinct {
                distinct_targets,
                order_by,
                ..
            } => self.export_distinct(op, distinct_targets, order_by.as_ref().map(|order| &order.orders[..])),
            LogicalKind::Window { .. } | LogicalKind::Unnest { .. } => self.export_context_expressions(op),
            LogicalKind::Sample { sample_options } => {
                let fields = Self::create_fields(op)?;
                let child = self.export_child(&op.children[0])?;
                Self::sample_relation(child, fields, sample_options.clone())
            }
            LogicalKind::SetOperation { operator_type, setop_all, .. } => {
                let fields = Self::create_fields(op)?;
                let mut children = Vec::with_capacity(op.children.len() + 1);
                for child in &op.children {
                    children.push(self.export(child)?.query);
                }
                if op.children.len() == 1 {
                    // Retain the UNION boundary when optimization removed every other arm.
                    children.push(self.export_constant_source(&fields, false)?.query);
                }
                let setop_type = match operator_type {
                    LogicalOperatorType::LogicalUnion => SetOperationType::Union,
                    LogicalOperatorType::LogicalExcept => SetOperationType::Except,
                    _ => SetOperationType::Intersect,
                };
                Ok(ExportRelation {
                    query: QueryNode {
                        modifiers: Vec::new(),
                        cte_map: CommonTableExpressionMap::default(),
                        kind: QueryNodeKind::SetOperation(SetOperationNode {
                            setop_type,
                            setop_all: *setop_all,
                            children,
                        }),
                    },
                    fields,
                })
            }
            LogicalKind::ComparisonJoin(join)
                if join.operator_type == LogicalOperatorType::LogicalDelimJoin =>
            {
                Err(unsupported_operator())
            }
            LogicalKind::ComparisonJoin(_)
            | LogicalKind::AnyJoin { .. }
            | LogicalKind::CrossProduct
            | LogicalKind::PositionalJoin => self.export_join(op),
            LogicalKind::MaterializedCte {
                ctename, table_index, ..
            } => self.export_materialized_cte(op, ctename, *table_index),
            LogicalKind::CteRef {
                cte_index,
                is_recurring,
                ..
            } => {
                let Some(name) = self.reference_named(*cte_index, *is_recurring) else {
                    return Err(unsupported_feature(
                        "The referenced CTE is not in the exported relation scope",
                    ));
                };
                let fields = Self::create_fields(op)?;
                let select = self.create_named_source(&name, &fields, *is_recurring);
                Ok(ExportRelation {
                    query: select_query(select),
                    fields,
                })
            }
            LogicalKind::RecursiveCte { ctename, .. } => {
                let name = self.next_alias(ctename.as_bytes());
                let recursive = self.export_recursive_definition(op, &name)?;
                let QueryNodeKind::RecursiveCte(node) = &recursive.query.kind else {
                    unreachable!("a recursive CTE definition is a RECURSIVE_CTE_NODE");
                };
                let aliases = node.aliases.clone();
                let key_targets = node.key_targets.clone();
                let mut select = self.create_named_source(&name, &recursive.fields, false);
                let mut query = select_query(std::mem::replace(&mut select, empty_select()));
                query.cte_map.map.insert(
                    name,
                    CommonTableExpressionInfo {
                        aliases,
                        query_node: Box::new(recursive.query),
                        materialized: CteMaterialize::CteMaterializeNever,
                        key_targets,
                        payload_aggregates: Vec::new(),
                        is_trigger_generated: false,
                    },
                );
                Ok(ExportRelation {
                    query,
                    fields: recursive.fields,
                })
            }
            LogicalKind::ExpressionGet { expressions, .. } => self.export_expression_get(op, expressions),
            LogicalKind::ChunkGet {
                column_ids,
                collection,
                ..
            } => self.export_chunk_get(op, column_ids, collection),
            LogicalKind::DummyScan { .. } => {
                let fields = Self::create_fields(op)?;
                self.export_constant_source(&fields, true)
            }
            LogicalKind::EmptyResult { .. } => {
                let fields = Self::create_fields(op)?;
                self.export_constant_source(&fields, false)
            }
            LogicalKind::DelimGet { .. } => Err(unsupported_source("logical_source", "delim_get")),
            _ => Err(unsupported_operator()),
        }
    }

    /// `ExportConstantSource`: typed NULLs, without rows for an empty result.
    fn export_constant_source(&mut self, fields: &[ExportField], has_rows: bool) -> ExportResult<ExportRelation> {
        let mut select = empty_select();
        for (index, field) in fields.iter().enumerate() {
            let value = export_constant(&field.ty, &Value::null(field.ty.clone()))?;
            select.select_list.push(value.with_alias(field_identifier(index)));
        }
        if !has_rows {
            select.where_clause = Some(Box::new(ParsedExpression::constant(Value::boolean(false))));
        }
        Ok(ExportRelation {
            query: select_query(select),
            fields: fields.to_vec(),
        })
    }

    /// `LogicalGet::ExportSQLSource`.
    fn export_get(&mut self, op: &LogicalOperator, get: &LogicalGet) -> ExportResult<ExportRelation> {
        let function_name = String::from_utf8_lossy(get.function.name.as_bytes()).into_owned();
        if get
            .bind_data
            .as_ref()
            .is_some_and(|data| data.has_pushed_projection())
        {
            return Err(unsupported_source(&function_name, "projection_expression"));
        }
        let mut table_argument = match op.children.as_slice() {
            [] => None,
            [input]
                if get.function.in_out_function.is_some()
                    && get
                        .function
                        .arguments
                        .iter()
                        .any(|ty| ty.id() == LogicalTypeId::Table)
                    && !get.input_table_types.is_empty()
                    && get.input_table_types.len() == get.input_table_names.len()
                    && get.projected_input.is_empty() =>
            {
                let child = self.export_child(input)?;
                if child.relation.fields.len() < get.input_table_types.len() {
                    return Err(unsupported_source(&function_name, "input_columns"));
                }
                let mut query = empty_select();
                for (i, name) in get.input_table_names.iter().enumerate() {
                    query
                        .select_list
                        .push(child_column(&child, i, false).with_alias(name.clone()));
                }
                query.from_table = Box::new(create_subquery(child));
                Some(ParsedExpression::new(
                    ExpressionType::Subquery,
                    ParsedExpressionKind::Subquery(roastedduck_ast::SubqueryExpression {
                        subquery_type: roastedduck_ast::SubqueryType::Scalar,
                        subquery: Box::new(SelectStatement {
                            node: Box::new(select_query(query)),
                            named_param_map: roastedduck_common::CaseInsensitiveMap::default(),
                        }),
                        child: None,
                        comparison_type: ExpressionType::Invalid,
                    }),
                ))
            }
            _ => return Err(unsupported_source(&function_name, "input_child")),
        };
        if (!get.file_filters.filters.is_empty() || get.file_filters.total_files.is_some())
            && get.file_filters.expressions.is_none()
        {
            return Err(unsupported_feature(
                "The source does not retain the SQL predicate used for file pruning",
            ));
        }
        if !self.has_unpruned_offset && get
            .row_group_order
            .as_ref()
            .is_some_and(|options| options.row_group_offset != 0 || options.leading_null_group_offset != 0)
        {
            return Err(unsupported_feature(
                "The row group pruning does not retain its original SQL offset",
            ));
        }
        let fields = Self::create_fields(op)?;
        let relation_alias = self.next_alias(b"");
        // The source and its columns (`ReconstructSQLSource`).
        let mut column_name_alias = Vec::with_capacity(get.returned_types.len());
        for index in 0..get.returned_types.len() {
            column_name_alias.push(ByteString::from(format!("column{index}")));
        }
        let source_kind = if let Some(table) = &get.table {
            let Some((catalog, schema)) = &get.table_schema else {
                return Err(unsupported_source(&function_name, "table_schema"));
            };
            TableRefKind::BaseTable(Box::new(BaseTableRef {
                column_name_alias: column_name_alias.clone(),
                at_clause: None,
                qualified_name: QualifiedName::from_parts(catalog.clone(), schema, table.name().clone()),
            }))
        } else {
            if get.bind_data.is_some() && is_process_local(&function_name) {
                return Err(unsupported_source(&function_name, "process_local_input"));
            }
            if get.ordinality_index.is_some() {
                return Err(unsupported_source(&function_name, "ordinality"));
            }
            let mut arguments = Vec::with_capacity(get.parameters.len() + get.named_parameters.len());
            for (i, parameter) in get.parameters.iter().enumerate() {
                let expression = if get
                    .function
                    .arguments
                    .get(i)
                    .is_some_and(|ty| ty.id() == LogicalTypeId::Table)
                {
                    table_argument
                        .take()
                        .ok_or_else(|| unsupported_source(&function_name, "table_parameter"))?
                } else {
                    export_constant(parameter.logical_type(), parameter)
                        .map_err(|_| unsupported_source(&function_name, "positional_parameter_expression"))?
                };
                arguments.push(FunctionArgument::from_child(expression));
            }
            if table_argument.is_some() {
                return Err(unsupported_source(&function_name, "unused_input"));
            }
            for (name, value) in &get.named_parameters {
                let value =
                    export_constant(value.logical_type(), value).map_err(|_| unsupported_source(&function_name, "named_parameter_expression"))?;
                arguments.push(FunctionArgument::from_child(ParsedExpression::comparison(
                    ExpressionType::CompareEqual,
                    ParsedExpression::column_ref([name.clone()]),
                    value,
                )));
            }
            TableRefKind::TableFunction(TableFunctionRef {
                function: Box::new(ParsedExpression::function_with_arguments(
                    expression::system_name(get.function.name.as_bytes()),
                    arguments,
                )),
                column_name_alias: column_name_alias.clone(),
                with_ordinality: OrdinalityType::WithoutOrdinality,
            })
        };
        let mut source_select = empty_select();
        let mut scan_fields = Vec::with_capacity(get.column_ids.len());
        for (index, column_index) in get.column_ids.iter().enumerate() {
            let ty = get.column_type(column_index);
            let expression = if column_index.index == crate::operator::COLUMN_IDENTIFIER_ROW_ID {
                column(vec![relation_alias.clone(), "rowid".into()])
            } else if column_index.index == roastedduck_storage::COLUMN_IDENTIFIER_ROW_NUMBER
                && get.is_native_table()
            {
                // A physical row id has gaps after deletes. Reconstruct the
                // window over the visible rows rather than naming a column.
                let window = roastedduck_ast::WindowExpression {
                    qualified_name: expression::system_name(b"row_number"),
                    arguments: Vec::new(),
                    partitions: Vec::new(),
                    orders: Vec::new(),
                    filter_expr: None,
                    has_ignore_nulls: false,
                    ignore_nulls: false,
                    distinct: false,
                    start: roastedduck_ast::WindowBoundary::UnboundedPreceding,
                    end: roastedduck_ast::WindowBoundary::CurrentRowRange,
                    exclude_clause: roastedduck_ast::WindowExcludeMode::NoOther,
                    start_expr: None,
                    end_expr: None,
                    arg_orders: Vec::new(),
                    is_legacy_function_call: false,
                };
                ParsedExpression::new(
                    ExpressionType::WindowRowNumber,
                    ParsedExpressionKind::Window(Box::new(window)),
                )
            } else if column_index.index == crate::operator::COLUMN_IDENTIFIER_EMPTY {
                // Nothing reads the column of a scan that only counts rows.
                export_constant(&ty, &Value::null(ty.clone()))?
            } else if let Some((name, virtual_type)) = get.virtual_column(column_index.index) {
                // A virtual column is outside the positional alias list.
                if !virtual_type.equals_including_collation(&ty) || column_index.is_pushdown_extract() {
                    return Err(unsupported_source(&function_name, "virtual_column_type"));
                }
                column(vec![relation_alias.clone(), name])
            } else {
                let Some(source_type) = get.returned_types.get(column_index.index as usize) else {
                    return Err(unsupported_source(&function_name, "column_index"));
                };
                let base = column(vec![relation_alias.clone(), column_name_alias[column_index.index as usize].clone()]);
                let Some(expression) = table_scan_column_to_sql(column_index, source_type, base) else {
                    return Err(unsupported_source(&function_name, "column_path"));
                };
                expression
            };
            if !is_sql_value_type(&ty) {
                return Err(unsupported_feature("Scan type cannot be represented in SQL"));
            }
            source_select.select_list.push(expression);
            scan_fields.push(ExportField {
                binding: ColumnBinding::new(get.table_index, index as u64),
                ty,
                optimizer_type: None,
            });
        }
        if let Some(predicates) = &get.file_filters.expressions {
            let mut context = BindingContext::default();
            for (i, (ty, name)) in get.returned_types.iter().zip(&column_name_alias).enumerate() {
                context.entries.insert(
                    ColumnBinding::new(crate::operator::FileFilterInfo::TABLE_INDEX, i as u64),
                    ResolvedColumn {
                        names: vec![relation_alias.clone(), name.clone()],
                        ty: ty.clone(),
                        optimizer_type: None,
                    },
                );
            }
            let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
            let filters = predicates
                .iter()
                .map(|expr| exporter.export(expr))
                .collect::<ExportResult<Vec<_>>>()?;
            source_select.where_clause = conjoin(filters).map(Box::new);
        }
        source_select.from_table = Box::new(table_ref(source_kind, relation_alias.clone()));
        let source = ExportedChild {
            relation: ExportRelation {
                query: select_query(source_select),
                fields: scan_fields,
            },
            alias: relation_alias,
        };
        let plain = plain_scope(&source.relation.query);
        let context = binding_context(&[(&source, plain)]);
        let mut select = Self::forward_fields(&source, &fields, plain);
        let mut predicates = Vec::new();
        for (key, filter) in &get.table_filters.filters {
            // A filter names a column of the scan, which can be a field of a table column.
            let Some(field) = source.relation.fields.get(*key) else {
                return Err(unsupported_feature("The table filter has no scan column"));
            };
            let column = Expression::column_ref(ByteString::new(), field.ty.clone(), field.binding, 0);
            if let Some(predicate) = table_filter_expression(self.client, filter, &column)? {
                predicates.push(predicate);
            }
        }
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut exported = Vec::with_capacity(predicates.len());
        for predicate in &predicates {
            exported.push(exporter.export(predicate)?);
        }
        select.where_clause = conjoin(exported).map(Box::new);
        set_child_scope(&mut select, source, plain);
        let relation = ExportRelation {
            query: select_query(select),
            fields,
        };
        let Some(mut sample) = get.sample_options.clone() else {
            return Ok(relation);
        };
        // The optimizer can choose a seed and compute a rate for a scan.
        // Only an explicit REPEATABLE seed belongs in the exported SQL.
        if !sample.repeatable {
            sample.seed = None;
        }
        sample.sample_rate = -1.0;
        let fields = relation.fields.clone();
        let child = ExportedChild {
            relation,
            alias: self.next_alias(b""),
        };
        Self::sample_relation(child, fields, sample)
    }

    fn sample_relation(
        child: ExportedChild,
        fields: Vec<ExportField>,
        sample: Box<roastedduck_ast::SampleOptions>,
    ) -> ExportResult<ExportRelation> {
        if sample.seed.is_some() != sample.repeatable {
            return Err(unsupported_feature(
                "SQL sampling seeds imply repeatable sampling",
            ));
        }
        if sample.seed.is_some_and(|seed| seed > i64::MAX as u64) {
            return Err(unsupported_feature("The sampling seed has no SQL spelling"));
        }
        let mut select = Self::forward_fields(&child, &fields, false);
        select.sample = Some(sample);
        select.from_table = Box::new(create_subquery(child));
        Ok(ExportRelation {
            query: select_query(select),
            fields,
        })
    }

    /// `LogicalFilter::ToSQL`.
    fn export_filter(&mut self, op: &LogicalOperator, projection_map: &[u64]) -> ExportResult<ExportRelation> {
        let mut fields = Self::create_fields(op)?;
        let child = self.export_child(&op.children[0])?;
        propagate_semantic_types(&mut fields, &[&child]);
        let mut plain = plain_scope(&child.relation.query);
        let child_has_where = as_select(&child.relation.query).is_some_and(|select| select.where_clause.is_some());
        if plain && child_has_where {
            // Merging two WHERE clauses lets the optimizer reorder them: only when neither
            // side can throw or is volatile.
            let unsafe_predicates = op
                .expressions
                .iter()
                .any(|expression| expression.is_volatile() || crate::expression::can_throw(expression));
            if unsafe_predicates || !has_safe_predicates(&op.children[0]) {
                plain = false;
            }
        }
        let mut context = binding_context(&[(&child, plain)]);
        let composed = !plain && composition::compose_input(op, &child, &mut context);
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut predicates = Vec::with_capacity(op.expressions.len());
        for expression in &op.expressions {
            predicates.push(exporter.export(expression)?);
        }
        let mut select = empty_select();
        for index in 0..fields.len() {
            let child_index = if projection_map.is_empty() {
                index
            } else {
                projection_map[index] as usize
            };
            let output = if composed {
                context.substitutions[&child.relation.fields[child_index].binding].clone()
            } else {
                child_column(&child, child_index, plain)
            };
            select
                .select_list
                .push(output.with_alias(field_identifier(index)));
        }
        select.where_clause = conjoin(predicates).map(Box::new);
        set_child_scope(&mut select, child, plain || composed);
        Ok(ExportRelation {
            query: select_query(select),
            fields,
        })
    }

    /// `LogicalProjection::ToSQL`.
    fn export_projection(&mut self, op: &LogicalOperator) -> ExportResult<ExportRelation> {
        let mut fields = Self::create_fields(op)?;
        if dml::is_write(&op.children[0]) {
            return self.export_write(&op.children[0], Some(op));
        }
        let mut fromless = matches!(op.children[0].kind, LogicalKind::DummyScan { .. });
        let mut child = self.export_child(&op.children[0])?;
        if is_identity_projection(&op.expressions, &child.relation.fields) {
            return Ok(ExportRelation {
                query: child.relation.query,
                fields,
            });
        }
        let plain = plain_scope(&child.relation.query);
        let context = binding_context(&[(&child, plain)]);
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut select = empty_select();
        for (index, expression) in op.expressions.iter().enumerate() {
            fromless = fromless && expression.is_scalar();
            apply_semantic_type(&mut fields[index], expression, &context);
            let exported = exporter.export(expression)?;
            select.select_list.push(exported.with_alias(field_identifier(index)));
        }
        if !fromless && !plain && self.compose_projection(op, &mut child, &mut select, context) {
            return Ok(ExportRelation { query: child.relation.query, fields });
        }
        if !fromless {
            set_child_scope(&mut select, child, plain);
        }
        Ok(ExportRelation {
            query: select_query(select),
            fields,
        })
    }

    /// `LogicalAggregate::ToSQL`.
    fn export_aggregate(
        &mut self,
        op: &LogicalOperator,
        aggregate: &crate::operator::LogicalAggregate,
    ) -> ExportResult<ExportRelation> {
        let mut fields = Self::create_fields(op)?;
        let mut child = self.export_child(&op.children[0])?;
        let mut plain = plain_scope(&child.relation.query);
        let mut context = binding_context(&[(&child, plain)]);
        for (index, group) in aggregate.groups.iter().enumerate() {
            apply_semantic_type(&mut fields[index], group, &context);
        }
        let input_field_count = child.relation.fields.len();
        let stage_groups = !has_simple_groups(aggregate);
        if stage_groups && !aggregate.groups.is_empty() {
            // Equal group expressions can still occupy distinct grouping-set positions.
            let mut input = empty_select();
            let mut input_fields = child.relation.fields.clone();
            for index in 0..input_field_count {
                input
                    .select_list
                    .push(child_column(&child, index, plain).with_alias(field_identifier(index)));
            }
            let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
            for (index, group) in aggregate.groups.iter().enumerate() {
                let exported = exporter.export(group)?;
                input
                    .select_list
                    .push(exported.with_alias(field_identifier(input_fields.len())));
                input_fields.push(fields[index].clone());
            }
            set_child_scope(&mut input, child, plain);
            let alias = self.next_alias(b"");
            child = ExportedChild {
                relation: ExportRelation {
                    query: select_query(input),
                    fields: input_fields,
                },
                alias,
            };
            plain = false;
            context = binding_context(&[(&child, false)]);
        }
        let composed = !plain && !stage_groups && composition::compose_input(op, &child, &mut context);
        let mut select = empty_select();
        {
            let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
            for (index, group) in aggregate.groups.iter().enumerate() {
                let result = if stage_groups {
                    child_column(&child, input_field_count + index, false)
                } else {
                    exporter.export(group)?
                };
                select.group_expressions.push(result.clone());
                select.select_list.push(result.with_alias(field_identifier(index)));
            }
            for expression in &op.expressions {
                let exported = exporter.export(expression)?;
                let ordinal = select.select_list.len();
                select.select_list.push(exported.with_alias(field_identifier(ordinal)));
            }
        }
        select.group_sets = aggregate.grouping_sets.clone();
        if select.group_sets.is_empty() && !aggregate.groups.is_empty() {
            select.group_sets.push((0..aggregate.groups.len() as u64).collect());
        }
        if select.group_sets.is_empty() && op.expressions.is_empty() {
            // GROUP BY () keeps an aggregate without groups or aggregates at one row.
            select.group_sets.push(Default::default());
        }
        for grouping in &aggregate.grouping_functions {
            let arguments = grouping
                .iter()
                .map(|index| select.group_expressions[*index as usize].clone())
                .collect();
            let ordinal = select.select_list.len();
            select.select_list.push(
                ParsedExpression::operator(ExpressionType::GroupingFunction, arguments)
                    .with_alias(field_identifier(ordinal)),
            );
        }
        set_child_scope(&mut select, child, plain || composed);
        Ok(ExportRelation {
            query: select_query(select),
            fields,
        })
    }

    /// `ExportOrderedRelation`: ORDER BY over the child.
    fn export_ordered(&mut self, op: &LogicalOperator, orders: &[BoundOrderByNode]) -> ExportResult<ExportRelation> {
        let mut fields = Self::create_fields(op)?;
        let child = self.export_child(&op.children[0])?;
        propagate_semantic_types(&mut fields, &[&child]);
        let plain = plain_scope(&child.relation.query);
        let mut context = binding_context(&[(&child, plain)]);
        let composed = !plain && composition::compose_order(op, &child, &fields, orders, &mut context);
        let mut select = Self::forward_fields(&child, &fields, plain);
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut order_nodes = Vec::with_capacity(orders.len());
        for order in orders {
            let exported = exporter.export(&order.expression)?;
            if expression::is_constant_order_key(&order.expression, &exported) {
                continue;
            }
            let ty = semantic_expression_type(&order.expression, &context);
            order_nodes.push(roastedduck_ast::OrderByNode {
                order_type: order.order_type,
                null_order: order.null_order,
                expression: Box::new(order_expression(&ty, exported)),
            });
        }
        let mut query = if composed {
            child.relation.query
        } else {
            set_child_scope(&mut select, child, plain);
            select_query(select)
        };
        if !order_nodes.is_empty() {
            query
                .modifiers
                .push(ResultModifier::Order(OrderModifier { orders: order_nodes }));
        }
        Ok(ExportRelation { query, fields })
    }

    /// `LogicalDistinct::ToSQL`: `DISTINCT ON (targets)` over the child.
    fn export_distinct(
        &mut self,
        op: &LogicalOperator,
        targets: &[Expression],
        orders: Option<&[BoundOrderByNode]>,
    ) -> ExportResult<ExportRelation> {
        let mut fields = Self::create_fields(op)?;
        let child = self.export_child(&op.children[0])?;
        propagate_semantic_types(&mut fields, &[&child]);
        let context = binding_context(&[(&child, false)]);
        let mut select = Self::forward_fields(&child, &fields, false);
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut distinct_on_targets = Vec::with_capacity(targets.len());
        for target in targets {
            distinct_on_targets.push(exporter.export(target)?);
        }
        let mut modifiers = vec![ResultModifier::Distinct(DistinctModifier { distinct_on_targets })];
        if let Some(orders) = orders {
            let order_nodes = exporter.export_orders(orders)?;
            if !order_nodes.is_empty() {
                modifiers.push(ResultModifier::Order(OrderModifier { orders: order_nodes }));
            }
        }
        select.from_table = Box::new(create_subquery(child));
        let mut query = select_query(select);
        query.modifiers = modifiers;
        Ok(ExportRelation { query, fields })
    }

    /// `ExportContextExpressions` of windows and UNNESTs: the child's columns followed by
    /// the operator's expressions.
    fn export_context_expressions(&mut self, op: &LogicalOperator) -> ExportResult<ExportRelation> {
        let mut fields = Self::create_fields(op)?;
        let child = self.export_child(&op.children[0])?;
        propagate_semantic_types(&mut fields, &[&child]);
        let plain = plain_scope(&child.relation.query);
        let mut select = empty_select();
        for index in 0..child.relation.fields.len() {
            select.select_list.push(child_column(&child, index, plain));
        }
        let context = binding_context(&[(&child, plain)]);
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        for expression in &op.expressions {
            let exported = match &expression.kind {
                ExpressionKind::Window(window) => exporter.export_window(expression, window)?,
                _ => exporter.export(expression)?,
            };
            let ordinal = select.select_list.len();
            select.select_list.push(exported.with_alias(field_identifier(ordinal)));
        }
        set_child_scope(&mut select, child, plain);
        Ok(ExportRelation {
            query: select_query(select),
            fields,
        })
    }

    /// `ExportJoin`: comparison, ANY, cross and positional joins.
    fn export_join(&mut self, op: &LogicalOperator) -> ExportResult<ExportRelation> {
        let mut fields = Self::create_fields(op)?;
        let left = self.export_child(&op.children[0])?;
        let right = self.export_child(&op.children[1])?;
        propagate_semantic_types(&mut fields, &[&left, &right]);
        let has_where = |child: &ExportedChild| {
            as_select(&child.relation.query).is_some_and(|select| select.where_clause.is_some())
        };
        let mut left_plain = plain_scope(&left.relation.query) && !has_where(&left);
        let mut right_plain = plain_scope(&right.relation.query) && !has_where(&right);
        let mut left_aliases = HashSet::new();
        let mut right_aliases = HashSet::new();
        if left_plain {
            if let Some(select) = as_select(&left.relation.query) {
                collect_scope_aliases(&select.from_table, &mut left_aliases);
            }
            if left_aliases.contains(&right.alias.as_bytes().to_ascii_lowercase()) {
                left_plain = false;
            }
        }
        if right_plain {
            if let Some(select) = as_select(&right.relation.query) {
                collect_scope_aliases(&select.from_table, &mut right_aliases);
            }
            if right_aliases.contains(&left.alias.as_bytes().to_ascii_lowercase()) {
                right_plain = false;
            }
        }
        if left_plain && right_plain && left_aliases.iter().any(|alias| right_aliases.contains(alias)) {
            right_plain = false;
        }
        let context = binding_context(&[(&left, left_plain), (&right, right_plain)]);
        let mut join_type = JoinType::Inner;
        let mut ref_type = JoinRefType::Regular;
        let mut condition = None;
        let mut mark_index = None;
        match &op.kind {
            LogicalKind::CrossProduct => ref_type = JoinRefType::Cross,
            LogicalKind::PositionalJoin => ref_type = JoinRefType::Positional,
            LogicalKind::AnyJoin {
                join_type: any_type,
                condition: any_condition,
                mark_index: any_mark,
                ..
            } => {
                if *any_type == JoinType::Mark {
                    return Err(unsupported_feature(
                        "The MARK condition requires conjunction execution semantics",
                    ));
                }
                join_type = *any_type;
                let _ = any_mark;
                condition = Some(ExpressionExporter::new(&context).with_client(self.client).export(any_condition)?);
            }
            LogicalKind::ComparisonJoin(join) => {
                join_type = join.join_type;
                if join.operator_type == LogicalOperatorType::LogicalAsofJoin {
                    ref_type = JoinRefType::Asof;
                }
                if !join.duplicate_eliminated_columns.is_empty() {
                    return Err(unsupported_feature(
                        "The join requires a duplicate-eliminated input scope",
                    ));
                }
                if join.join_type == JoinType::Mark {
                    mark_index = Some(join.mark_index);
                    check_mark_conditions(join)?;
                }
                let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
                let mut predicate = None;
                for join_condition in &join.conditions {
                    let left_side = exporter.export(&join_condition.left)?;
                    let right_side = exporter.export(&join_condition.right)?;
                    predicate = conjoin2(
                        predicate,
                        Some(ParsedExpression::comparison(join_condition.comparison, left_side, right_side)),
                    );
                }
                if let Some(extra) = &join.predicate {
                    predicate = conjoin2(predicate, Some(exporter.export(extra)?));
                }
                condition = Some(predicate.unwrap_or_else(|| ParsedExpression::constant(Value::boolean(true))));
            }
            _ => return Err(unsupported_operator()),
        }
        let mut select = empty_select();
        for field in &fields {
            let expression = if mark_index.is_some_and(|index| field.binding.table_index == index) {
                column(vec!["__mark_join_marker".into()])
            } else {
                let Some(resolved) = context.resolve(field.binding) else {
                    return Err(unsupported(
                        VerificationIssueCode::InternalInvariant,
                        "Join output field has no matching SQL column binding",
                    ));
                };
                if resolved.ty != field.ty {
                    return Err(unsupported(
                        VerificationIssueCode::InternalInvariant,
                        "Join output field has no matching SQL column binding",
                    ));
                }
                column(resolved.names.clone())
            };
            let ordinal = select.select_list.len();
            select.select_list.push(expression.with_alias(field_identifier(ordinal)));
        }
        let take_from = |child: ExportedChild, plain: bool| -> TableRef {
            if plain {
                let QueryNodeKind::Select(source) = child.relation.query.kind else {
                    unreachable!("a plain scope is a SELECT");
                };
                *source.from_table
            } else {
                create_subquery(child)
            }
        };
        let join = JoinRef {
            left: Box::new(take_from(left, left_plain)),
            right: Box::new(take_from(right, right_plain)),
            condition: condition.map(Box::new),
            join_type,
            ref_type,
            using_columns: Vec::new(),
            delim_flipped: false,
            duplicate_eliminated_columns: Vec::new(),
            is_implicit: false,
            ranking_expression: None,
            nearest_count: 0,
            nearest_order_type: roastedduck_ast::OrderType::Ascending,
            nearest_approx: false,
        };
        select.from_table = Box::new(table_ref(TableRefKind::Join(Box::new(join)), ByteString::new()));
        Ok(ExportRelation {
            query: select_query(select),
            fields,
        })
    }

    /// `ExportNamedProducer`: a CTE definition, its recursive form for a recursive CTE.
    fn export_named_producer(&mut self, op: &LogicalOperator, name: &ByteString) -> ExportResult<ExportedChild> {
        if matches!(op.kind, LogicalKind::MergeInto(_)) || op.children.first().is_some_and(|child| matches!(child.kind, LogicalKind::MergeInto(_))) {
            return Err(unsupported_feature("MERGE INTO cannot be exported as a CTE body"));
        }
        if matches!(op.kind, LogicalKind::Projection { .. }) && op.children.first().is_some_and(dml::is_write)
        {
            return self.export_child(op);
        }
        if let LogicalKind::Projection { .. } = op.kind {
            let fields = Self::create_fields(op);
            let child_fields = Self::create_fields(&op.children[0]);
            if let (Ok(fields), Ok(child_fields)) = (fields, child_fields)
                && is_identity_projection(&op.expressions, &child_fields)
            {
                let mut exported = self.export_named_producer(&op.children[0], name)?;
                exported.relation.fields = fields;
                return Ok(exported);
            }
        }
        if !matches!(op.kind, LogicalKind::RecursiveCte { .. }) {
            return self.export_child(op);
        }
        let relation = self.export_recursive_definition(op, name)?;
        let alias = self.next_alias(b"");
        Ok(ExportedChild { relation, alias })
    }

    /// `LogicalMaterializedCTE::ToSQL`.
    fn export_materialized_cte(
        &mut self,
        op: &LogicalOperator,
        ctename: &ByteString,
        table_index: u64,
    ) -> ExportResult<ExportRelation> {
        let fields = Self::create_fields(op)?;
        let name = self.next_alias(ctename.as_bytes());
        let producer = self.export_named_producer(&op.children[0], &name)?;
        self.named.push(NamedRelation {
            index: table_index,
            name: name.clone(),
            is_recurring: false,
            references: 0,
        });
        let consumer = self.export_child(&op.children[1]);
        let references = self.named.pop().map_or(0, |relation| relation.references);
        let consumer = consumer?;
        if references == 0 {
            return Err(unsupported_feature("SQL would discard the unreferenced CTE producer"));
        }
        let key_targets = match &producer.relation.query.kind {
            QueryNodeKind::RecursiveCte(node) => node.key_targets.clone(),
            _ => Vec::new(),
        };
        let aliases = (0..producer.relation.fields.len()).map(field_identifier).collect();
        // Keep modifying statements in the outermost WITH scope.
        let mut query = if matches!(consumer.relation.query.kind, QueryNodeKind::Insert(_) | QueryNodeKind::Update(_) | QueryNodeKind::Delete(_) | QueryNodeKind::Merge(_))
            || consumer.relation.query.cte_map.map.iter().any(|(_, info)| matches!(info.query_node.kind, QueryNodeKind::Insert(_) | QueryNodeKind::Update(_) | QueryNodeKind::Delete(_))) {
            consumer.relation.query
        } else {
            let mut select = Self::forward_fields(&consumer, &fields, false);
            select.from_table = Box::new(create_subquery(consumer));
            select_query(select)
        };
        let nested = std::mem::take(&mut query.cte_map.map);
        query.cte_map.map.insert(
            name,
            CommonTableExpressionInfo {
                aliases,
                query_node: Box::new(producer.relation.query),
                materialized: CteMaterialize::CteMaterializeAlways,
                key_targets,
                payload_aggregates: Vec::new(),
                is_trigger_generated: false,
            },
        );
        for (alias, info) in nested {
            query.cte_map.map.insert(alias, info);
        }
        Ok(ExportRelation { query, fields })
    }

    /// `LogicalRecursiveCTE::ExportSQLDefinition`.
    fn export_recursive_definition(&mut self, op: &LogicalOperator, name: &ByteString) -> ExportResult<ExportRelation> {
        let LogicalKind::RecursiveCte {
            table_index,
            union_all,
            key_targets,
            payload_aggregates,
            ref_recurring,
            ..
        } = &op.kind
        else {
            return Err(unsupported_operator());
        };
        let fields = Self::create_fields(op)?;
        let seed = self.export(&op.children[0])?;
        let mut targets = Vec::new();
        if !key_targets.is_empty() {
            let mut context = BindingContext::default();
            for (i, field) in seed.fields.iter().enumerate() {
                context.entries.insert(
                    ColumnBinding::new(*table_index, i as u64),
                    ResolvedColumn {
                        names: vec![field_identifier(i)],
                        ty: field.ty.clone(),
                        optimizer_type: field.optimizer_type.clone(),
                    },
                );
            }
            let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
            let mut keys = std::collections::HashSet::new();
            for key in key_targets {
                let ExpressionKind::ColumnRef(column) = &key.kind else {
                    return Err(unsupported_feature("Expected a recursive key column"));
                };
                keys.insert(column.binding.column_index as usize);
                targets.push(exporter.export(key)?);
            }
            let payload = (0..seed.fields.len()).filter(|i| !keys.contains(i));
            for (i, expression) in payload.zip(payload_aggregates) {
                let ExpressionKind::Aggregate(aggregate) = &expression.kind else {
                    return Err(unsupported_feature("Expected a recursive payload aggregate"));
                };
                if aggregate.is_distinct() || aggregate.order_bys.is_some() || aggregate.filter.is_some() {
                    return Err(unsupported_feature(
                        "The recursive payload clause cannot preserve these aggregate modifiers",
                    ));
                }
                let call = exporter.export_aggregate_call(expression, aggregate)?;
                targets.push(
                    ParsedExpression::new(
                        ExpressionType::Function,
                        ParsedExpressionKind::Function(Box::new(call)),
                    )
                    .with_alias(field_identifier(i)),
                );
            }
        }
        for is_recurring in [false, true] {
            self.named.push(NamedRelation {
                index: *table_index,
                name: name.clone(),
                is_recurring,
                references: 0,
            });
        }
        let step = self.export(&op.children[1]);
        let recurring_references = self.named.pop().map_or(0, |relation| relation.references);
        let references = self.named.pop().map_or(0, |relation| relation.references);
        let mut step = step?;
        if (references == 0 && recurring_references == 0) || (*ref_recurring && recurring_references == 0) {
            // Binding still needs a self reference when optimization removed the recursive scan.
            let mut empty = self.create_named_source(name, &fields, *ref_recurring);
            empty.select_list.clear();
            for field in &seed.fields {
                empty
                    .select_list
                    .push(export_constant(&field.ty, &Value::null(field.ty.clone()))?);
            }
            empty.where_clause = Some(Box::new(ParsedExpression::constant(Value::boolean(false))));
            step.query = QueryNode {
                modifiers: Vec::new(),
                cte_map: CommonTableExpressionMap::default(),
                kind: QueryNodeKind::SetOperation(SetOperationNode {
                    setop_type: SetOperationType::Union,
                    setop_all: true,
                    children: vec![step.query, select_query(empty)],
                }),
            };
        }
        let aliases = (0..fields.len()).map(field_identifier).collect();
        let query = QueryNode {
            modifiers: Vec::new(),
            cte_map: CommonTableExpressionMap::default(),
            kind: QueryNodeKind::RecursiveCte(Box::new(RecursiveCteNode {
                cte_name: name.clone(),
                union_all: *union_all,
                left: Box::new(seed.query),
                right: Box::new(step.query),
                aliases,
                key_targets: targets,
            })),
        };
        Ok(ExportRelation { query, fields })
    }

    /// `LogicalExpressionGet::ToSQL`: `VALUES` rows, evaluated once per input row when the
    /// rows read an input (`ExportSQLInput`).
    fn export_expression_get(
        &mut self,
        op: &LogicalOperator,
        rows: &[Vec<Expression>],
    ) -> ExportResult<ExportRelation> {
        let fields = Self::create_fields(op)?;
        if !matches!(op.children[0].kind, LogicalKind::DummyScan { .. }) {
            return self.export_expression_get_input(op, rows, fields);
        }
        let alias = self.next_alias(b"");
        let context = BindingContext::default();
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut values = Vec::with_capacity(rows.len());
        for row in rows {
            let mut exported_row = Vec::with_capacity(row.len());
            for expression in row {
                exported_row.push(exporter.export(expression)?);
            }
            values.push(exported_row);
        }
        let mut select = empty_select();
        for index in 0..fields.len() {
            select
                .select_list
                .push(column(vec![alias.clone(), field_identifier(index)]));
        }
        let LogicalKind::ExpressionGet { expr_types, .. } = &op.kind else {
            unreachable!("caller matched an expression get");
        };
        select.from_table = Box::new(table_ref(
            TableRefKind::ExpressionList(Box::new(ExpressionListRef {
                expected_names: (0..fields.len()).map(field_identifier).collect(),
                expected_types: expr_types.clone(),
                values,
            })),
            alias,
        ));
        Ok(ExportRelation {
            query: select_query(select),
            fields,
        })
    }

    /// `LogicalExpressionGet::ExportSQLInput`: each input row yields every VALUES row, a row
    /// built as one `struct_pack` and unnested.
    fn export_expression_get_input(
        &mut self,
        op: &LogicalOperator,
        rows: &[Vec<Expression>],
        fields: Vec<ExportField>,
    ) -> ExportResult<ExportRelation> {
        let effectful = rows
            .iter()
            .flatten()
            .any(|expression| expression.is_volatile() || crate::expression::can_throw(expression));
        if effectful {
            return Err(unsupported_feature(
                "VALUES with input requires nonvolatile, nonthrowing expressions",
            ));
        }
        let child = self.export_child(&op.children[0])?;
        let context = binding_context(&[(&child, false)]);
        let mut exporter = ExpressionExporter::new(&context).with_client(self.client);
        let mut select = empty_select();
        select.from_table = Box::new(create_subquery(child));
        let row_alias = self.next_alias(b"");
        let mut checks = Vec::new();
        let mut else_value = None;
        let mut ordinals = Vec::with_capacity(rows.len());
        for (row_index, row) in rows.iter().enumerate() {
            let mut arguments = Vec::with_capacity(row.len());
            for (column_index, expression) in row.iter().enumerate() {
                arguments.push(FunctionArgument {
                    name: field_identifier(column_index),
                    expression: Box::new(exporter.export(expression)?),
                });
            }
            let value = ParsedExpression::function_with_arguments(expression::system_name(b"struct_pack"), arguments);
            if row_index + 1 == rows.len() {
                else_value = Some(value);
            } else {
                checks.push(roastedduck_ast::CaseCheck {
                    when_expr: Box::new(ParsedExpression::comparison(
                        ExpressionType::CompareEqual,
                        column(vec![row_alias.clone(), field_identifier(0)]),
                        ParsedExpression::constant(Value::bigint(row_index as i64)),
                    )),
                    then_expr: Box::new(value),
                });
            }
            ordinals.push(vec![ParsedExpression::constant(Value::bigint(row_index as i64))]);
        }
        let else_value = else_value.unwrap_or_else(ParsedExpression::null_constant);
        let value = if rows.len() == 1 {
            else_value
        } else {
            let rows_ref = table_ref(
                TableRefKind::ExpressionList(Box::new(ExpressionListRef {
                    expected_names: vec![field_identifier(0)],
                    expected_types: vec![LogicalType::BIGINT],
                    values: ordinals,
                })),
                row_alias,
            );
            let from = std::mem::replace(&mut select.from_table, Box::new(table_ref(TableRefKind::Empty, ByteString::new())));
            select.from_table = Box::new(table_ref(
                TableRefKind::Join(Box::new(JoinRef {
                    left: from,
                    right: Box::new(rows_ref),
                    condition: None,
                    join_type: JoinType::Inner,
                    ref_type: JoinRefType::Cross,
                    using_columns: Vec::new(),
                    delim_flipped: false,
                    duplicate_eliminated_columns: Vec::new(),
                    is_implicit: false,
                    ranking_expression: None,
                    nearest_count: 0,
                    nearest_order_type: roastedduck_ast::OrderType::Ascending,
                    nearest_approx: false,
                })),
                ByteString::new(),
            ));
            ParsedExpression::new(
                ExpressionType::CaseExpr,
                ParsedExpressionKind::Case(roastedduck_ast::CaseExpression {
                    case_checks: checks,
                    else_expr: Box::new(else_value),
                }),
            )
        };
        Ok(self.export_row(select, value, fields))
    }

    /// `ExportRow`: rows evaluated below consumers that filter or limit them.
    fn export_row(&mut self, mut select: SelectNode, value: ParsedExpression, fields: Vec<ExportField>) -> ExportRelation {
        let list = system_function("list_value", vec![value]);
        select
            .select_list
            .push(ParsedExpression::function("unnest", vec![list]).with_alias(field_identifier(0)));
        let packed_alias = self.next_alias(b"");
        let packed = table_ref(
            TableRefKind::Subquery(SubqueryRef {
                subquery: Box::new(SelectStatement {
                    node: Box::new(select_query(select)),
                    named_param_map: Default::default(),
                }),
                column_name_alias: vec![field_identifier(0)],
            }),
            packed_alias.clone(),
        );
        let mut outer = empty_select();
        outer.from_table = Box::new(packed);
        for index in 0..fields.len() {
            let value = ParsedExpression::operator(
                ExpressionType::StructExtract,
                vec![
                    column(vec![packed_alias.clone(), field_identifier(0)]),
                    ParsedExpression::constant(Value::varchar(format!("c{index}"))),
                ],
            );
            outer.select_list.push(value.with_alias(field_identifier(index)));
        }
        ExportRelation {
            query: select_query(outer),
            fields,
        }
    }

    /// `LogicalColumnDataGet::ToSQL`: the materialized rows as `VALUES`.
    fn export_chunk_get(
        &mut self,
        op: &LogicalOperator,
        column_ids: &[u64],
        collection: &[roastedduck_types::DataChunk],
    ) -> ExportResult<ExportRelation> {
        let fields = Self::create_fields(op)?;
        let count: usize = collection.iter().map(roastedduck_types::DataChunk::len).sum();
        if count == 0 {
            return self.export_constant_source(&fields, false);
        }
        let alias = self.next_alias(b"");
        let mut values = Vec::with_capacity(count);
        for chunk in collection {
            for row in 0..chunk.len() {
                let mut exported_row = Vec::with_capacity(column_ids.len());
                if column_ids.is_empty() {
                    exported_row.push(ParsedExpression::null_constant());
                }
                for &column_index in column_ids {
                    let value = chunk.column(column_index as usize).get_value(row);
                    let exported = export_constant(value.logical_type(), &value).map_err(|_| {
                        unsupported_feature("The materialized value cannot be represented in SQL")
                    })?;
                    exported_row.push(exported);
                }
                values.push(exported_row);
            }
        }
        let mut select = empty_select();
        for index in 0..fields.len() {
            select
                .select_list
                .push(column(vec![alias.clone(), field_identifier(index)]));
        }
        select.from_table = Box::new(table_ref(
            TableRefKind::ExpressionList(Box::new(ExpressionListRef {
                expected_names: (0..fields.len()).map(field_identifier).collect(),
                expected_types: op.types.clone(),
                values,
            })),
            alias,
        ));
        Ok(ExportRelation {
            query: select_query(select),
            fields,
        })
    }
}

/// `TableScanColumnToSQL`: a scanned column, a pushed-down field extract as
/// `column['field']` (an unnamed STRUCT's field by position), a pushed-down cast as a
/// cast.
fn table_scan_column_to_sql(
    index: &roastedduck_types::ColumnIndex,
    ty: &LogicalType,
    expression: ParsedExpression,
) -> Option<ParsedExpression> {
    if !index.is_pushdown_extract() {
        if index.has_type() && &index.ty != ty {
            return Some(ParsedExpression::cast(expression, &index.ty));
        }
        return Some(expression);
    }
    let [child] = index.child_indexes.as_slice() else {
        return None;
    };
    let (key, child_type) = if child.has_primary_index() {
        let field = child.index as usize;
        let (name, child_type) = ty.struct_children()?.get(field)?;
        let key = if name.is_empty() {
            Value::bigint(field as i64 + 1)
        } else {
            Value::varchar(String::from_utf8_lossy(name.as_bytes()))
        };
        (key, child_type.clone())
    } else if ty.id() == roastedduck_types::LogicalTypeId::Variant {
        (Value::varchar(String::from_utf8_lossy(child.field_name())), ty.clone())
    } else {
        return None;
    };
    let extract = ParsedExpression::operator(
        ExpressionType::ArrayExtract,
        vec![expression, ParsedExpression::constant(key)],
    );
    table_scan_column_to_sql(child, &child_type, extract)
}

/// Sources that read state of this process (`bind_info` in DuckDB: Arrow and pandas
/// scans), which SQL cannot name.
fn is_process_local(function: &str) -> bool {
    matches!(
        function,
        "arrow_scan" | "arrow_scan_dumb" | "arrow_scan_view" | "pandas_scan" | "python_object_scan"
    )
}

/// `HasSafePredicates`: filters and projections below whose predicates may be reordered
/// with the parent's.
fn has_safe_predicates(op: &LogicalOperator) -> bool {
    match &op.kind {
        LogicalKind::ExpressionGet { expressions, .. } => {
            !expressions
                .iter()
                .flatten()
                .any(|expression| expression.is_volatile() || crate::expression::can_throw(expression))
                && (matches!(op.children[0].kind, LogicalKind::DummyScan { .. }) || has_safe_predicates(&op.children[0]))
        }
        LogicalKind::Filter { .. } | LogicalKind::Projection { .. } => {
            !op.expressions
                .iter()
                .any(|expression| expression.is_volatile() || crate::expression::can_throw(expression))
                && has_safe_predicates(&op.children[0])
        }
        _ => false,
    }
}

/// A grouped quantifier can be exported only if rebinding the comparisons
/// recovers exactly the original group types, including nested collations.
fn check_mark_conditions(join: &crate::operator::LogicalComparisonJoin) -> ExportResult<()> {
    if let Some(groups) = join.mark_group_types()
        && groups.len() == join.mark_types.len()
        && groups
            .iter()
            .zip(&join.mark_types)
            .all(|(a, b)| a.equals_including_collation(b))
    {
        return Ok(());
    }
    if !join.supports_plain_mark() {
        return Err(unsupported_feature(
            "The MARK condition requires conjunction execution semantics",
        ));
    }
    if !join.mark_types.is_empty() {
        let tuple_comparison = join
            .conditions
            .iter()
            .any(|condition| condition.left.return_type.id() == roastedduck_types::LogicalTypeId::Tuple);
        let all_equal = join
            .conditions
            .iter()
            .all(|c| c.comparison == ExpressionType::CompareEqual);
        if join.conditions.len() == join.mark_types.len() + 1
            || ((join.conditions.len() > 1 || tuple_comparison) && all_equal)
        {
            return Err(unsupported_feature(
                "The MARK join requires its group-specific NULL semantics",
            ));
        }
    }
    Ok(())
}

/// Field `index` of the struct `column`, by its name or its position.
fn struct_field(client: &ClientContext, column: &Expression, index: usize) -> Option<Expression> {
    let (name, _) = column.return_type.struct_children()?.get(index)?;
    let (function, key) = if name.is_empty() {
        ("array_extract", Value::bigint(index as i64 + 1))
    } else {
        (
            "struct_extract",
            Value::varchar(String::from_utf8_lossy(name.as_bytes())),
        )
    };
    builtin_scalar(client, function, vec![column.clone(), Expression::constant(key)]).ok()
}

/// A table filter as a predicate over `column` (`TableFilter::ToExpression`); optional
/// and dynamic filters only prune and are left out.
fn table_filter_expression(
    client: &ClientContext,
    filter: &TableFilter,
    column: &Expression,
) -> ExportResult<Option<Expression>> {
    use roastedduck_types::compare::CompareOp;
    Ok(match filter {
        TableFilter::ConstantComparison { op, constant } => {
            let expression_type = match op {
                CompareOp::Equal => ExpressionType::CompareEqual,
                CompareOp::NotEqual => ExpressionType::CompareNotequal,
                CompareOp::LessThan => ExpressionType::CompareLessthan,
                CompareOp::LessThanOrEqual => ExpressionType::CompareLessthanorequalto,
                CompareOp::GreaterThan => ExpressionType::CompareGreaterthan,
                CompareOp::GreaterThanOrEqual => ExpressionType::CompareGreaterthanorequalto,
            };
            Some(Expression::comparison(
                expression_type,
                column.clone(),
                Expression::constant(constant.clone()),
            ))
        }
        TableFilter::IsNull => Some(Expression::operator(
            ExpressionType::OperatorIsNull,
            LogicalType::BOOLEAN,
            vec![column.clone()],
        )),
        TableFilter::IsNotNull => Some(Expression::operator(
            ExpressionType::OperatorIsNotNull,
            LogicalType::BOOLEAN,
            vec![column.clone()],
        )),
        TableFilter::And(children) | TableFilter::Or(children) => {
            let mut predicates = Vec::with_capacity(children.len());
            for child in children {
                if let Some(predicate) = table_filter_expression(client, child, column)? {
                    predicates.push(predicate);
                } else if matches!(filter, TableFilter::Or(_)) {
                    // An OR with a pruning-only branch filters nothing.
                    return Ok(None);
                }
            }
            match predicates.len() {
                0 => None,
                1 => predicates.pop(),
                _ => Some(Expression::conjunction(
                    if matches!(filter, TableFilter::And(_)) {
                        ExpressionType::ConjunctionAnd
                    } else {
                        ExpressionType::ConjunctionOr
                    },
                    predicates,
                )),
            }
        }
        TableFilter::In(values) => {
            let mut children = Vec::with_capacity(values.len() + 1);
            children.push(column.clone());
            children.extend(values.iter().cloned().map(Expression::constant));
            Some(Expression::operator(ExpressionType::CompareIn, LogicalType::BOOLEAN, children))
        }
        TableFilter::Optional(_) | TableFilter::SelectivityOptional(_) | TableFilter::Dynamic(_) => None,
        TableFilter::StructExtract {
            child_index,
            child_filter,
            ..
        } => {
            let field = struct_field(client, column, *child_index).ok_or_else(|| {
                unsupported_feature("The struct field filter has no SQL spelling in this exporter")
            })?;
            table_filter_expression(client, child_filter, &field)?
        }
        TableFilter::Expression(expression_filter) => {
            let Some(filter) = expression_filter
                .as_any()
                .downcast_ref::<crate::operator::ExpressionTableFilter>()
            else {
                return Err(unsupported_feature("The scan filter has no SQL spelling in this exporter"));
            };
            fn replace(expression: &mut Expression, column: &Expression) {
                if matches!(expression.kind, ExpressionKind::Reference(_)) {
                    *expression = column.clone();
                    return;
                }
                expression.for_each_child_mut(|child| replace(child, column));
            }
            let mut predicate = filter.expression.clone();
            replace(&mut predicate, column);
            Some(predicate)
        }
    })
}

/// `LogicalPlanSQLExporter::Export`: the plan as one query whose output columns carry
/// `output_names`. The plan's types are resolved and its bindings verified first
/// (`LogicalPlanVerifier::VerifyAlways`).
pub fn export_plan(
    client: &ClientContext,
    root: &mut LogicalOperator,
    output_names: Option<&[ByteString]>,
) -> ExportResult<ExportRelation> {
    crate::logical_plan_verifier::verify_always(root)?;
    let mut context = ExportContext::new(client);
    let result = context.export(root)?;
    let Some(output_names) = output_names else {
        return Ok(result);
    };
    if output_names.len() != result.fields.len() {
        return Err(unsupported_feature("Output name count does not match the exported plan"));
    }
    if output_names.is_empty() {
        return Ok(result);
    }
    let mut result = result;
    if let Some(list) = dml::returning(&mut result.query.kind) {
        for (expr, name) in list.iter_mut().zip(output_names) {
            expr.alias = name.clone();
        }
        return Ok(result);
    }
    if let QueryNodeKind::Select(select) = &mut result.query.kind {
        for (expression, name) in select.select_list.iter_mut().zip(output_names) {
            expression.alias = name.clone();
        }
        return Ok(result);
    }
    // `ApplyOutputNames` over a set operation: one more SELECT.
    let fields = result.fields.clone();
    let child = ExportedChild {
        relation: result,
        alias: ByteString::from("exported_query"),
    };
    let mut select = empty_select();
    for (index, name) in output_names.iter().enumerate() {
        select
            .select_list
            .push(column(vec![child.alias.clone(), field_identifier(index)]).with_alias(name.clone()));
    }
    select.from_table = Box::new(create_subquery(child));
    Ok(ExportRelation {
        query: select_query(select),
        fields,
    })
}

/// `FormatSQL(query->ToString())`: the exported query as `EXPLAIN (SQL)` prints it.
pub fn format_exported_query(query: &QueryNode) -> String {
    let text = query.to_sql_bytes();
    roastedduck_parser::peg::sql_formatter::format_sql(
        &String::from_utf8_lossy(text.as_bytes()),
        &roastedduck_parser::peg::sql_formatter::FormatterConfig::default(),
    )
}

/// The message `LogicalExplain::CreateSQLResult` raises for an export failure: a table
/// function is named, anything else described.
pub fn explain_sql_error_message(issues: &[VerificationIssue]) -> String {
    let Some(first) = issues.first() else {
        return "EXPLAIN (SQL) cannot render this query".to_owned();
    };
    if let Some(VerificationConstruct::SourceFunction(function)) = &first.construct
        && function != "logical_source"
    {
        return format!("EXPLAIN (SQL) cannot render table function \"{function}\".");
    }
    format!("EXPLAIN (SQL) cannot render this query: {}", first.message)
}

/// Whether an export failure is an expected refusal rather than a broken plan (the issue
/// codes `CreateSQLResult` accepts).
pub fn issues_are_refusals(issues: &[VerificationIssue]) -> bool {
    issues.iter().all(|issue| {
        matches!(
            issue.code,
            VerificationIssueCode::UnsupportedOperator
                | VerificationIssueCode::UnsupportedExpression
                | VerificationIssueCode::UnsupportedFunction
                | VerificationIssueCode::UnsupportedSource
                | VerificationIssueCode::UnsupportedExtension
                | VerificationIssueCode::UnsupportedExportFeature
        )
    })
}

/// `RenderSQLExplain` (`planner.cpp`) with `LogicalExplain::CreateSQLResult`: after
/// optimization, an `EXPLAIN (SQL)` becomes the rows it returns, one `("sql", text)` row
/// or none when the plan has no SQL form and the statement allows that.
pub fn render_sql_explain(plan: &mut LogicalOperator, client: &ClientContext) -> roastedduck_common::Result<()> {
    use roastedduck_common::Error;
    match &plan.kind {
        LogicalKind::Prepare { .. } | LogicalKind::Execute { .. } => {
            for child in &mut plan.children {
                render_sql_explain(child, client)?;
            }
            Ok(())
        }
        LogicalKind::Explain {
            explain_type: roastedduck_ast::ExplainType::ExplainSql,
            sql_output_names,
            allow_unsupported_sql,
            ..
        } => {
            let allow_unsupported_sql = *allow_unsupported_sql;
            let sql_output_names = sql_output_names.clone();
            let Some(child) = plan.children.first_mut() else {
                return Err(Error::internal("EXPLAIN must have one child"));
            };
            // A data-modifying statement reports a change count; that is not a projection
            // of the generated SQL.
            let output_names = match child.kind {
                LogicalKind::Insert(_) | LogicalKind::Update(_) | LogicalKind::Delete(_) | LogicalKind::MergeInto(_) => {
                    None
                }
                _ => Some(sql_output_names),
            };
            let exported = export_plan(client, child, output_names.as_deref());
            let types = vec![LogicalType::VARCHAR, LogicalType::VARCHAR];
            let mut chunks = Vec::new();
            match exported {
                Ok(relation) => {
                    let sql = format_exported_query(&relation.query);
                    let mut chunk = roastedduck_types::DataChunk::with_types(&types, 1);
                    chunk.column_mut(0).set_value(0, &Value::varchar("sql"))?;
                    chunk.column_mut(1).set_value(0, &Value::varchar(sql))?;
                    chunk.set_len(1);
                    chunks.push(chunk);
                }
                Err(issues) => {
                    if !issues_are_refusals(&issues) {
                        return Err(Error::internal(format!(
                            "EXPLAIN (SQL) cannot render this query: {}",
                            issues.first().map_or("", |issue| issue.message.as_str())
                        )));
                    }
                    if !allow_unsupported_sql {
                        return Err(Error::not_implemented(explain_sql_error_message(&issues)));
                    }
                }
            }
            *plan = LogicalOperator::chunk_get(0, types, chunks.into());
            plan.resolve_operator_types()
        }
        _ => Ok(()),
    }
}
