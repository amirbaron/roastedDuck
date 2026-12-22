//! Query nodes: SELECT, set operations, recursive CTEs and the CTEs attached to any node
//! (DuckDB's `planner/binder/query_node`). Since DuckDB 1.4 binding a node also plans it.

mod bind_recursive_cte_node;
mod bind_select_node;
pub(super) use bind_select_node::bind_select_node;
pub(crate) mod bind_setop_node;
mod modifiers;
mod plan_subquery;

use std::sync::{Arc, Mutex};

use roastedduck_ast::{CommonTableExpressionInfo, CteMaterialize, QueryNode, QueryNodeKind, SampleOptions};
use roastedduck_common::Result;
use roastedduck_types::LogicalType;

use super::binding::{Binding, BindingAlias, BindingKind, CteBindState};
use super::{BindScope, BoundStatement};
use crate::expression::{BoundOrderModifier, Expression};
use crate::expression_binder::SelectBindState;
use crate::generated::enums::DistinctType;
use crate::operator::{BoundLimitNode, GroupingSet, LogicalKind, LogicalOperator};

pub use plan_subquery::{RecursiveDependentJoinPlanner, plan_lateral_join, plan_subqueries};
pub(crate) use plan_subquery::{builtin_aggregate, builtin_scalar, plan_lateral_join_with};

/// GROUP BY terms and grouping sets (DuckDB's `BoundGroupByNode`).
#[derive(Clone, Debug, Default)]
pub struct BoundGroupByNode {
    pub group_expressions: Vec<Expression>,
    pub grouping_sets: Vec<GroupingSet>,
}

/// The UNNEST expressions of one nesting level (DuckDB's `BoundUnnestNode`).
#[derive(Clone, Debug, Default)]
pub struct BoundUnnestNode {
    pub index: u64,
    pub expressions: Vec<Expression>,
}

/// A bound DISTINCT / ORDER BY / LIMIT (DuckDB's `BoundResultModifier`).
#[derive(Clone, Debug)]
pub enum BoundResultModifier {
    Distinct {
        distinct_type: DistinctType,
        targets: Vec<Expression>,
    },
    Order(BoundOrderModifier),
    Limit {
        limit: BoundLimitNode,
        offset: BoundLimitNode,
    },
}

/// A bound SELECT node before planning (DuckDB's `BoundSelectNode`).
#[derive(Clone, Debug, Default)]
pub struct BoundSelectNode {
    pub bind_state: SelectBindState,
    pub select_list: Vec<Expression>,
    pub where_clause: Option<Expression>,
    pub groups: BoundGroupByNode,
    pub having: Option<Expression>,
    pub qualify: Option<Expression>,
    pub sample_options: Option<Box<SampleOptions>>,
    pub modifiers: Vec<BoundResultModifier>,
    pub names: Vec<roastedduck_common::ByteString>,
    pub types: Vec<LogicalType>,
    /// The number of result columns.
    pub column_count: usize,
    /// The number of select-list entries bound so far.
    pub bound_column_count: usize,
    pub projection_index: u64,
    pub group_index: u64,
    pub aggregate_index: u64,
    pub groupings_index: u64,
    pub window_index: u64,
    pub prune_index: u64,
    pub need_prune: bool,
    pub aggregates: Vec<Expression>,
    pub grouping_functions: Vec<Vec<u64>>,
    pub windows: Vec<Expression>,
    /// The select list's UNNESTs by nesting level, planned below the projection.
    pub unnests: std::collections::BTreeMap<u64, BoundUnnestNode>,
    /// The GROUP BY terms' UNNESTs by nesting level (2.0.1's `BoundUnnests::GroupBy`),
    /// planned below the aggregate: they expand the rows before they are grouped.
    pub group_unnests: std::collections::BTreeMap<u64, BoundUnnestNode>,
}

/// A CTE being bound with the node it is attached to (DuckDB's `BoundCTEData`).
#[derive(Debug)]
struct BoundCteData {
    name: roastedduck_common::ByteString,
    materialized: CteMaterialize,
    setop_index: u64,
    bind_state: Arc<Mutex<CteBindState>>,
}

pub(crate) mod build;

/// Binds and plans a query node with its CTEs (DuckDB's `Binder::BindNode(QueryNode &)`).
///
/// Every nested query is bound here (subqueries, views, table macros, CTEs, set operation
/// operands), so binding recursion grows the stack here when it runs low
/// ([`roastedduck_common::stack::grow`]): what a node expands to is not known before it is
/// bound.
pub fn bind_node(scope: &mut BindScope<'_>, node: &mut QueryNode) -> Result<BoundStatement> {
    roastedduck_common::stack::grow(|| {
        let ctes: Vec<(roastedduck_common::ByteString, CommonTableExpressionInfo)> = node
            .cte_map
            .map
            .iter()
            .map(|(name, info)| (name.to_owned(), info.clone()))
            .collect();
        bind_node_with_ctes(scope, node, &ctes)
    })
}

/// Prepares the first CTE in a child binder, binds the rest and the node in it, then
/// wraps the result in the materialized CTE if it was referenced.
fn bind_node_with_ctes(
    scope: &mut BindScope<'_>,
    node: &mut QueryNode,
    ctes: &[(roastedduck_common::ByteString, CommonTableExpressionInfo)],
) -> Result<BoundStatement> {
    bind_with_ctes(scope, ctes, &mut |scope| bind_node_kind(scope, node))
}

/// Binds a statement with the CTEs of its `WITH` clause in scope (DuckDB's
/// `Binder::BindWithCTE`, binding a `StatementNode`).
pub fn bind_statement_with_ctes(
    scope: &mut BindScope<'_>,
    cte_map: &roastedduck_ast::CommonTableExpressionMap,
    bind_inner: &mut dyn FnMut(&mut BindScope<'_>) -> Result<BoundStatement>,
) -> Result<BoundStatement> {
    let ctes: Vec<(roastedduck_common::ByteString, CommonTableExpressionInfo)> = cte_map
        .map
        .iter()
        .map(|(name, info)| (name.to_owned(), info.clone()))
        .collect();
    bind_with_ctes(scope, &ctes, bind_inner)
}

/// `Binder::BindNode(QueryNode &)`'s check of the `WITH` clause: a data-modifying CTE
/// (`INSERT`, `UPDATE`, `DELETE`, `MERGE` or `COPY`) runs once for the statement, so it
/// can only be part of the statement's own `WITH` clause, not of a subquery's (the CTEs a
/// trigger expansion generates excepted).
fn check_side_effecting_ctes(
    scope: &BindScope<'_>,
    ctes: &[(roastedduck_common::ByteString, CommonTableExpressionInfo)],
) -> Result<()> {
    if scope.outer.is_none() {
        return Ok(());
    }
    for (_, info) in ctes {
        if is_side_effecting(&info.query_node) && !info.is_trigger_generated {
            if matches!(info.query_node.kind, QueryNodeKind::Copy(_)) {
                return Err(roastedduck_common::Error::binder(
                    "WITH clause containing a COPY statement must be at the top level",
                ));
            }
            return Err(roastedduck_common::Error::binder(
                "WITH clause containing a data-modifying statement must be at the top level",
            ));
        }
    }
    Ok(())
}

/// Prepares the first CTE in a child binder, binds the rest and the inner part in it,
/// then wraps the result in the materialized CTE if it was referenced, or if it has side
/// effects (`FinishCTE`).
fn bind_with_ctes(
    scope: &mut BindScope<'_>,
    ctes: &[(roastedduck_common::ByteString, CommonTableExpressionInfo)],
    bind_inner: &mut dyn FnMut(&mut BindScope<'_>) -> Result<BoundStatement>,
) -> Result<BoundStatement> {
    check_side_effecting_ctes(scope, ctes)?;
    bind_cte_chain(scope, ctes, bind_inner)
}

fn bind_cte_chain(
    scope: &mut BindScope<'_>,
    ctes: &[(roastedduck_common::ByteString, CommonTableExpressionInfo)],
    bind_inner: &mut dyn FnMut(&mut BindScope<'_>) -> Result<BoundStatement>,
) -> Result<BoundStatement> {
    let Some(((name, info), rest)) = ctes.split_first() else {
        return bind_inner(scope);
    };
    let cte = prepare_cte(scope, name, info);
    let mut child = scope.binder.child()?;
    let binding = Binding::new(
        BindingKind::Cte {
            can_be_referenced: true,
            reference_count: 0,
            bind_state: Some(Arc::clone(&cte.bind_state)),
        },
        BindingAlias::new(name),
        Vec::new(),
        Vec::new(),
        cte.setop_index,
    )?;
    child.bind_context.add_cte_binding(binding)?;
    let child_result = {
        let mut child_scope = BindScope {
            binder: &mut child,
            outer: Some(scope),
        };
        // One child binder per CTE: a `WITH` of many CTEs recurses as deep as it is long.
        roastedduck_common::stack::grow(|| bind_cte_chain(&mut child_scope, rest, bind_inner))?
    };
    finish_cte(scope, cte, child, child_result)
}

/// DuckDB's `Binder::PrepareCTE`: the CTE is bound lazily, on first reference.
fn prepare_cte(
    scope: &mut BindScope<'_>,
    name: &roastedduck_common::ByteString,
    info: &CommonTableExpressionInfo,
) -> BoundCteData {
    let setop_index = scope.generate_table_index();
    BoundCteData {
        name: name.to_owned(),
        materialized: info.materialized,
        setop_index,
        bind_state: Arc::new(Mutex::new(CteBindState {
            definition: (*info.query_node).clone(),
            aliases: info.aliases.clone(),
            bound: None,
            query_binder: None,
        })),
    }
}

/// DuckDB's `Binder::FinishCTE`. A side-effecting CTE that was not referenced is bound
/// now: it always runs.
fn finish_cte(
    scope: &mut BindScope<'_>,
    cte: BoundCteData,
    mut child_binder: super::Binder,
    child: BoundStatement,
) -> Result<BoundStatement> {
    let unbound_side_effects = {
        let state = cte
            .bind_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.bound.is_none() && is_side_effecting(&state.definition)
    };
    if unbound_side_effects {
        super::tableref::bind_cte_query(
            &cte.bind_state,
            cte.setop_index,
            &BindingAlias::new(&cte.name),
            Some(scope),
        )?;
    }
    let (bound, query_binder) = {
        let mut state = cte
            .bind_state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.bound.take(), state.query_binder.take())
    };
    let (Some(bound), Some(mut query_binder)) = (bound, query_binder) else {
        // Never referenced: the CTE is not bound at all.
        scope.binder.move_correlated_expressions(&mut child_binder);
        return Ok(child);
    };
    child_binder.merge_correlated_columns(&query_binder.correlated_columns.clone());
    scope.binder.move_correlated_expressions(&mut child_binder);
    scope.binder.move_correlated_expressions(&mut query_binder);
    let column_count = child.types.len() as u64;
    let plan = LogicalOperator::new(LogicalKind::MaterializedCte {
        ctename: cte.name,
        table_index: cte.setop_index,
        column_count,
        materialize: cte.materialized,
        correlated_columns: super::CorrelatedColumns::default(),
        filter_dependency: None,
    })
    .with_children(vec![bound.plan, child.plan]);
    scope.binder.has_unplanned_dependent_joins = scope.binder.has_unplanned_dependent_joins
        || child_binder.has_unplanned_dependent_joins
        || query_binder.has_unplanned_dependent_joins;
    Ok(BoundStatement::new(plan, child.names, child.types))
}

/// Binds the node itself (DuckDB's `BindNode` switch).
fn bind_node_kind(scope: &mut BindScope<'_>, node: &mut QueryNode) -> Result<BoundStatement> {
    match &node.kind {
        QueryNodeKind::Select(_) => bind_select_node::bind_select(scope, node),
        QueryNodeKind::SetOperation(_) => bind_setop_node::bind_set_operation(scope, node),
        QueryNodeKind::RecursiveCte(_) => bind_recursive_cte_node::bind_recursive_cte(scope, node),
        QueryNodeKind::Insert(_)
        | QueryNodeKind::Update(_)
        | QueryNodeKind::Delete(_)
        | QueryNodeKind::Merge(_)
        | QueryNodeKind::Copy(_) => bind_dml_node(scope, node),
    }
}

/// `BindNode` of an `InsertQueryNode`, `UpdateQueryNode`, `DeleteQueryNode`,
/// `MergeQueryNode` or `CopyQueryNode`: the body of a data-modifying CTE, bound as its
/// statement (whose own `WITH` clause is the node's CTE map, bound around it already).
fn bind_dml_node(scope: &mut BindScope<'_>, node: &QueryNode) -> Result<BoundStatement> {
    let cte_map = roastedduck_ast::CommonTableExpressionMap::default();
    match node.kind.clone() {
        QueryNodeKind::Insert(insert) => {
            let insert = *insert;
            let (catalog, schema, table) = insert.qualified_name.clone().into_parts_or(
                roastedduck_common::ByteString::new(),
                roastedduck_ast::SchemaKey::default(),
                roastedduck_common::ByteString::new(),
            );
            let mut statement = roastedduck_ast::InsertStatement {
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
            };
            super::statement::modify::bind_insert(scope, &mut statement)
        }
        QueryNodeKind::Update(update) => {
            let mut statement = roastedduck_ast::UpdateStatement {
                table: update.table,
                from_table: update.from_table,
                set_info: update.set_info,
                returning_list: update.returning_list,
                cte_map,
                prioritize_table_when_binding: update.prioritize_table_when_binding,
            };
            super::statement::modify::bind_update(scope, &mut statement)
        }
        QueryNodeKind::Delete(delete) => {
            let mut statement = roastedduck_ast::DeleteStatement {
                table: delete.table,
                condition: delete.condition,
                using_clauses: delete.using_clauses,
                returning_list: delete.returning_list,
                cte_map,
            };
            super::statement::modify::bind_delete(scope, &mut statement)
        }
        QueryNodeKind::Merge(merge) => {
            let merge = *merge;
            let mut statement = roastedduck_ast::MergeIntoStatement {
                target: merge.target,
                source: merge.source,
                join_condition: merge.join_condition,
                using_columns: merge.using_columns,
                actions: merge.actions.into_iter().collect(),
                returning_list: merge.returning_list,
                cte_map,
            };
            super::statement::merge_into::bind_merge_into(scope, &mut statement)
        }
        QueryNodeKind::Copy(copy) => {
            let mut info = copy.info;
            super::statement::copy::bind_copy(scope, &mut info)
        }
        _ => Err(roastedduck_common::Error::internal("not a data-modifying query node")),
    }
}

/// Whether `node` is the body of a side-effecting CTE (`IsSideEffectingQueryNode`).
pub(crate) const fn is_side_effecting(node: &QueryNode) -> bool {
    matches!(
        node.kind,
        QueryNodeKind::Insert(_)
            | QueryNodeKind::Update(_)
            | QueryNodeKind::Delete(_)
            | QueryNodeKind::Merge(_)
            | QueryNodeKind::Copy(_)
    )
}
