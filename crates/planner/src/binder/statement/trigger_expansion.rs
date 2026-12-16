//! Statement triggers (DuckDB 2.0.1's `bind_trigger_expansion.cpp`).
//!
//! An `INSERT`, `UPDATE` or `DELETE` on a table with `FOR EACH STATEMENT` triggers for its
//! event is bound as a chain of data-modifying CTEs: the `BEFORE` bodies, the statement
//! itself (materialized, returning its rows), then the `AFTER` bodies, each with its
//! transition tables as CTEs over the statement's rows. The materialized CTEs run in that
//! order ([`crate::operator::LogicalOperator::has_side_effects`]); the query reads the
//! statement's rows (its `RETURNING` list, rebound here as without triggers) or counts
//! them.
//!
//! While a table's triggers are expanded, statements on it in its own trigger chain do not
//! fire them again (`trigger_expanded_tables`); a trigger whose body would, found when the
//! trigger is created, is a cycle.

use std::sync::Arc;

use roastedduck_ast::{
    CommonTableExpressionInfo, CteMaterialize, DeleteQueryNode, InsertQueryNode, OnConflictAction,
    ParsedExpression, ParsedExpressionKind, QualifiedColumnName, QualifiedName, QueryNode, QueryNodeKind,
    TableRefKind, TriggerEventType, TriggerForEach, TriggerTiming, UpdateQueryNode,
};
use roastedduck_catalog::{CatalogEntry, EntryKind, TableEntry};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_types::LogicalType;

use super::create_trigger::quoted;
use crate::binder::expression::expand_star_expression;
use crate::binder::query_node::bind_node;
use crate::binder::query_node::build;
use crate::binder::{BindScope, Binder, Binding, BindingAlias, BindingKind, BoundStatement};
use crate::expression_binder::{ExpressionBinder, ReturningBinder};
use crate::operator::{ColumnIndex, LogicalOperator, SharedColumnIds};
use crate::prepared::StatementReturnType;

const TRIGGER_BASE_CTE_PREFIX: &str = "__duckdb_trigger_base_";
const TRIGGER_BODY_CTE_PREFIX: &str = "__duckdb_trigger_body_";
const TRIGGER_BEFORE_BODY_CTE_PREFIX: &str = "__duckdb_trigger_before_body_";

/// The statement a trigger chain expands, as the query node of a data-modifying CTE.
pub(super) struct TriggeredStatement {
    pub node: QueryNode,
    /// The table's alias in the statement (empty without one).
    pub alias: ByteString,
}

impl TriggeredStatement {
    /// An `INSERT` into the table `name` (bound: `catalog` and `schema` resolved).
    pub fn insert(statement: &roastedduck_ast::InsertStatement, name: QualifiedName) -> Self {
        let alias = statement
            .table_ref
            .as_ref()
            .map(|table| table.alias.clone())
            .unwrap_or_default();
        Self {
            node: build::query_node(QueryNodeKind::Insert(Box::new(InsertQueryNode {
                select_statement: statement.select_statement.clone(),
                columns: statement.columns.clone(),
                returning_list: statement.returning_list.clone(),
                on_conflict_info: statement.on_conflict_info.clone(),
                table_ref: statement.table_ref.clone(),
                default_values: statement.default_values,
                column_order: statement.column_order,
                qualified_name: name,
            }))),
            alias,
        }
    }

    /// An `UPDATE`.
    pub fn update(statement: &roastedduck_ast::UpdateStatement) -> Self {
        Self {
            node: build::query_node(QueryNodeKind::Update(UpdateQueryNode {
                table: statement.table.clone(),
                from_table: statement.from_table.clone(),
                returning_list: statement.returning_list.clone(),
                set_info: statement.set_info.clone(),
                prioritize_table_when_binding: statement.prioritize_table_when_binding,
            })),
            alias: statement.table.alias.clone(),
        }
    }

    /// A `DELETE`.
    pub fn delete(statement: &roastedduck_ast::DeleteStatement) -> Self {
        Self {
            node: build::query_node(QueryNodeKind::Delete(DeleteQueryNode {
                condition: statement.condition.clone(),
                table: statement.table.clone(),
                using_clauses: statement.using_clauses.clone(),
                returning_list: statement.returning_list.clone(),
            })),
            alias: statement.table.alias.clone(),
        }
    }

    fn returning_list(&mut self) -> &mut Vec<ParsedExpression> {
        match &mut self.node.kind {
            QueryNodeKind::Insert(insert) => &mut insert.returning_list,
            QueryNodeKind::Update(update) => &mut update.returning_list,
            QueryNodeKind::Delete(delete) => &mut delete.returning_list,
            _ => unreachable!("a triggered statement is an INSERT, UPDATE or DELETE"),
        }
    }
}

/// The triggers of `table` for `timing` and `event`, by name (`GetTriggersForEvent`).
fn triggers_for_event(
    triggers: &[Arc<CatalogEntry>],
    timing: TriggerTiming,
    event: TriggerEventType,
    for_each: TriggerForEach,
) -> Vec<Arc<CatalogEntry>> {
    triggers
        .iter()
        .filter(|entry| match &entry.kind {
            EntryKind::Trigger(trigger) => {
                trigger.timing == timing && trigger.event_type == event && trigger.for_each == for_each
            }
            _ => false,
        })
        .cloned()
        .collect()
}

fn trigger_info(entry: &CatalogEntry) -> &roastedduck_ast::CreateTriggerInfo {
    match &entry.kind {
        EntryKind::Trigger(trigger) => trigger,
        _ => unreachable!("a trigger set holds triggers"),
    }
}

/// `Binder::TryExpandTriggers`: binds `statement` on `table` (an entry of `catalog` and the
/// schema with key `schema`) with its `FOR EACH STATEMENT` triggers for `event`, if it has
/// any that fire and they are not expanded already.
pub(super) fn try_expand_triggers(
    scope: &mut BindScope<'_>,
    statement: &mut TriggeredStatement,
    table: &Arc<CatalogEntry>,
    (catalog, schema): (&[u8], &roastedduck_ast::SchemaKey),
    event: TriggerEventType,
) -> Result<Option<BoundStatement>> {
    let (expanded, creation) = scope.binder.with_triggers(|state| {
        (
            state.expanded_tables.contains(&table.oid),
            state.creation.clone(),
        )
    });
    if expanded {
        if let Some((creation_table, name)) = creation
            && creation_table == table.oid
        {
            return Err(Error::not_implemented(roastedduck_common::byte_format!(
                "Recursive trigger chains are not yet supported (trigger cycle detected through trigger {} on \
                 table {})",
                quoted(&name),
                quoted(table.name())
            )));
        }
        return Ok(None);
    }
    let Some(catalog_entry) = scope.context.catalog(catalog).cloned() else {
        return Ok(None);
    };
    let triggers = catalog_entry.table_triggers(&scope.context.transaction, schema, table.name());
    if triggers.is_empty() {
        return Ok(None);
    }
    // Row triggers expand separately (`TryExpandRowTriggers`).
    let mut before = triggers_for_event(&triggers, TriggerTiming::Before, event, TriggerForEach::Statement);
    let mut after = triggers_for_event(&triggers, TriggerTiming::After, event, TriggerForEach::Statement);
    // `UPDATE OF columns`: a trigger fires only if the statement sets one of its columns.
    if let QueryNodeKind::Update(update) = &statement.node.kind {
        let updated = &update.set_info.columns;
        let fires = |entry: &Arc<CatalogEntry>| {
            let columns = &trigger_info(entry).columns;
            columns.is_empty()
                || columns
                    .iter()
                    .any(|column| updated.iter().any(|set| set.eq_ignore_ascii_case(column)))
        };
        before.retain(fires);
        after.retain(fires);
    }
    if before.is_empty() && after.is_empty() {
        return Ok(None);
    }
    if let QueryNodeKind::Insert(insert) = &statement.node.kind
        && insert
            .on_conflict_info
            .as_ref()
            .is_some_and(|info| info.action_type != OnConflictAction::Nothing)
        && after
            .iter()
            .any(|entry| !trigger_info(entry).referencing_new_table.is_empty())
    {
        return Err(Error::not_implemented(
            "ON CONFLICT DO UPDATE is not yet supported with REFERENCING NEW TABLE AS triggers",
        ));
    }
    scope
        .binder
        .with_triggers(|state| state.expanded_tables.push(table.oid));
    let bound = expand_triggers(scope, statement, table, (catalog, schema), &before, &after);
    // Expanded for its own subtree of the trigger chain only.
    scope.binder.with_triggers(|state| {
        if let Some(position) = state.expanded_tables.iter().rposition(|&oid| oid == table.oid) {
            state.expanded_tables.remove(position);
        }
    });
    bound.map(Some)
}

/// `OldCaptureColumnNames`: the names the old values of the table's stored columns are
/// returned under by the `UPDATE` of a chain with `REFERENCING OLD TABLE`, one per stored
/// column; the prefix grows until no column name starts with it.
fn old_capture_column_names(table: &TableEntry) -> Vec<ByteString> {
    let mut prefix = String::from("__duckdb_old_col_");
    while table.columns.iter().any(|column| {
        column.name.len() >= prefix.len() && column.name.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
    }) {
        prefix.push('_');
    }
    table
        .physical_columns()
        .map(|(physical, _, _)| ByteString::from(format!("{prefix}{physical}")))
        .collect()
}

/// `SELECT * [EXCLUDE (columns)] FROM name`.
fn select_star_from(name: &[u8], exclude: &[ByteString]) -> QueryNode {
    let mut star = build::star();
    if let ParsedExpressionKind::Star(star) = &mut star.kind {
        for column in exclude {
            star.exclude_list.push(QualifiedColumnName {
                column: column.clone(),
                ..QualifiedColumnName::default()
            });
        }
    }
    let mut select = build::select_node();
    select.select_list.push(star);
    *select.from_table = build::base_table(QualifiedName::new(ByteString::from(name)));
    build::query_node(QueryNodeKind::Select(Box::new(select)))
}

fn cte(query_node: QueryNode, materialized: CteMaterialize, trigger_generated: bool) -> CommonTableExpressionInfo {
    CommonTableExpressionInfo {
        aliases: Vec::new(),
        query_node: Box::new(query_node),
        materialized,
        key_targets: Vec::new(),
        payload_aggregates: Vec::new(),
        is_trigger_generated: trigger_generated,
    }
}

/// `InlineGeneratedColumnRefs`: references to generated columns are replaced by their
/// expressions, recursively, so that the expression reads stored columns only.
fn inline_generated_columns(expression: &mut ParsedExpression, table: &TableEntry) {
    if let ParsedExpressionKind::ColumnRef(column) = &expression.kind
        && column.column_names.len() == 1
        && let Some((_, definition)) = table.column(&column.column_names[0])
        && let Some(generated) = &definition.generated
    {
        *expression = generated.clone();
        inline_generated_columns(expression, table);
        return;
    }
    let _ = crate::expression_binder::for_each_child(expression, &mut |child| {
        inline_generated_columns(child, table);
        Ok(())
    });
}

/// `MakeUpdateOldAliasCTE`: the `OLD TABLE` of an `UPDATE`, the old values the base CTE
/// returns under the reserved names, renamed back, with the generated columns computed
/// over them: exactly the table's columns, in order.
fn update_old_alias(table: &TableEntry, base_name: &[u8], old_names: &[ByteString]) -> QueryNode {
    let mut inner = build::select_node();
    for ((_, logical, _), name) in table.physical_columns().zip(old_names) {
        let mut column = ParsedExpression::column_ref([name.clone()]);
        column.alias.clone_from(&table.columns[logical].name);
        inner.select_list.push(column);
    }
    *inner.from_table = build::base_table(QualifiedName::new(ByteString::from(base_name)));
    if !table.has_generated_columns() {
        return build::query_node(QueryNodeKind::Select(Box::new(inner)));
    }
    let mut outer = build::select_node();
    for column in &table.columns {
        match &column.generated {
            Some(generated) => {
                let mut expression = generated.clone();
                inline_generated_columns(&mut expression, table);
                expression.alias.clone_from(&column.name);
                outer.select_list.push(expression);
            }
            None => outer
                .select_list
                .push(ParsedExpression::column_ref([column.name.clone()])),
        }
    }
    *outer.from_table = build::table_ref(TableRefKind::Subquery(roastedduck_ast::SubqueryRef {
        subquery: Box::new(roastedduck_ast::SelectStatement {
            node: Box::new(build::query_node(QueryNodeKind::Select(Box::new(inner)))),
            named_param_map: roastedduck_common::CaseInsensitiveMap::default(),
        }),
        column_name_alias: Vec::new(),
    }));
    build::query_node(QueryNodeKind::Select(Box::new(outer)))
}

/// `BuildTriggerChain`: `SELECT * | count_star() FROM base` with the CTEs of the `BEFORE`
/// bodies, the statement (`base`), and the `AFTER` bodies, which see their transition
/// tables.
#[allow(clippy::too_many_arguments, reason = "mirrors BuildTriggerChain")]
fn build_trigger_chain(
    statement: &TriggeredStatement,
    table: &CatalogEntry,
    definition: &TableEntry,
    before: &[Arc<CatalogEntry>],
    after: &[Arc<CatalogEntry>],
    suffix: &str,
    base_name: &ByteString,
    has_returning: bool,
    old_names: &[ByteString],
) -> QueryNode {
    let mut outer = build::select_node();
    outer.select_list.push(if has_returning {
        build::star()
    } else {
        ParsedExpression::function("count_star", Vec::new())
    });
    let mut from = build::base_table(QualifiedName::new(base_name.clone()));
    from.alias = if statement.alias.is_empty() {
        table.name().clone()
    } else {
        statement.alias.clone()
    };
    *outer.from_table = from;
    let mut node = build::query_node(QueryNodeKind::Select(Box::new(outer)));
    // The BEFORE bodies (transition tables are refused for them at CREATE).
    for (index, trigger) in before.iter().enumerate() {
        let body = trigger_info(trigger).trigger_action.as_deref().cloned();
        if let Some(body) = body {
            node.cte_map.map.insert(
                ByteString::from(format!("{TRIGGER_BEFORE_BODY_CTE_PREFIX}{}_{suffix}", index + 1)),
                cte(body, CteMaterialize::CteMaterializeDefault, true),
            );
        }
    }
    // The statement, returning all of its rows (for the transition tables).
    let mut base = statement.node.clone();
    match &mut base.kind {
        QueryNodeKind::Insert(insert) => insert.returning_list = vec![build::star()],
        QueryNodeKind::Update(update) => update.returning_list = vec![build::star()],
        QueryNodeKind::Delete(delete) => delete.returning_list = vec![build::star()],
        _ => {}
    }
    node.cte_map
        .map
        .insert(base_name.clone(), cte(base, CteMaterialize::CteMaterializeAlways, true));
    // `AddAfterTriggerCTEs`: the transition tables are CTEs of each body, which its sibling
    // bodies cannot see. The OLD TABLE of an UPDATE renames the captured old values.
    for (index, trigger) in after.iter().enumerate() {
        let info = trigger_info(trigger);
        let Some(mut body) = info.trigger_action.as_deref().cloned() else {
            continue;
        };
        if !info.referencing_new_table.is_empty() && body.cte_map.map.get(&info.referencing_new_table).is_none() {
            body.cte_map.map.insert(
                info.referencing_new_table.clone(),
                cte(select_star_from(base_name, old_names), CteMaterialize::CteMaterializeDefault, false),
            );
        }
        if !info.referencing_old_table.is_empty() && body.cte_map.map.get(&info.referencing_old_table).is_none() {
            let old = if old_names.is_empty() {
                select_star_from(base_name, &[])
            } else {
                update_old_alias(definition, base_name, old_names)
            };
            body.cte_map.map.insert(
                info.referencing_old_table.clone(),
                cte(old, CteMaterialize::CteMaterializeDefault, false),
            );
        }
        node.cte_map.map.insert(
            ByteString::from(format!("{TRIGGER_BODY_CTE_PREFIX}{}_{suffix}", index + 1)),
            cte(body, CteMaterialize::CteMaterializeDefault, true),
        );
    }
    node
}

/// `Binder::ExpandTriggers`.
fn expand_triggers(
    scope: &mut BindScope<'_>,
    statement: &mut TriggeredStatement,
    table: &Arc<CatalogEntry>,
    (catalog, schema): (&[u8], &roastedduck_ast::SchemaKey),
    before: &[Arc<CatalogEntry>],
    after: &[Arc<CatalogEntry>],
) -> Result<BoundStatement> {
    let EntryKind::Table(definition) = &table.kind else {
        return Err(Error::internal("triggers of an entry that is not a table"));
    };
    // The statement's own RETURNING is bound over the chain's rows.
    let returning = std::mem::take(statement.returning_list());
    let has_returning = !returning.is_empty();
    let suffix = crate::operator::random_uuid(4);
    let base_name = ByteString::from(format!("{TRIGGER_BASE_CTE_PREFIX}{suffix}"));
    // The old values of an UPDATE whose AFTER triggers read the OLD TABLE.
    let old_names = if matches!(statement.node.kind, QueryNodeKind::Update(_))
        && after
            .iter()
            .any(|entry| !trigger_info(entry).referencing_old_table.is_empty())
    {
        old_capture_column_names(definition)
    } else {
        Vec::new()
    };
    let mut chain_node = build_trigger_chain(
        statement,
        table,
        definition,
        before,
        after,
        &suffix,
        &base_name,
        has_returning,
        &old_names,
    );
    // The base UPDATE captures the old values while the chain is bound.
    if !old_names.is_empty() {
        scope
            .binder
            .with_triggers(|state| state.old_capture.push((table.oid, old_names.clone())));
    }
    let chain = bind_node(scope, &mut chain_node);
    if !old_names.is_empty() {
        scope.binder.with_triggers(|state| {
            state.old_capture.retain(|(oid, _)| *oid != table.oid);
        });
    }
    let chain = chain?;
    if !has_returning {
        scope.with_properties(|properties| properties.return_type = StatementReturnType::ChangedRows);
        return Ok(chain);
    }
    bind_chain_returning(scope, statement, table, definition, (catalog, schema), returning, chain)
}

/// The `RETURNING` list of a triggered statement, bound with `ReturningBinder` over the
/// chain's `SELECT *` as over the table: the chain returns every column of the table, in
/// order, from one projection.
fn bind_chain_returning(
    scope: &mut BindScope<'_>,
    statement: &TriggeredStatement,
    table: &Arc<CatalogEntry>,
    definition: &TableEntry,
    (catalog, schema): (&[u8], &roastedduck_ast::SchemaKey),
    returning: Vec<ParsedExpression>,
    chain: BoundStatement,
) -> Result<BoundStatement> {
    let bindings = chain.plan.column_bindings();
    let base_index = bindings
        .first()
        .map(|binding| binding.table_index)
        .ok_or_else(|| Error::internal("trigger chain without columns"))?;
    let mut binder = Binder::new(Arc::clone(&scope.context))?;
    let shared = SharedColumnIds::default();
    {
        let mut ids = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for logical in 0..definition.columns.len() {
            ids.push(ColumnIndex::new(logical as u64));
        }
    }
    let names: Vec<ByteString> = definition.columns.iter().map(|column| column.name.clone()).collect();
    let types: Vec<LogicalType> = definition
        .columns
        .iter()
        .map(|column| column.logical_type.clone())
        .collect();
    let alias = if statement.alias.is_empty() {
        BindingAlias::qualified(
            catalog,
            roastedduck_ast::SchemaKey::new(schema.leaf()),
            table.name(),
        )
    } else {
        BindingAlias::new(&statement.alias)
    };
    binder.bind_context.add_binding(Binding::new(
        BindingKind::Table {
            bound_column_ids: shared,
            entry: Some(Arc::clone(table)),
            virtual_columns: Vec::new(),
        },
        alias,
        types,
        names,
        base_index,
    )?);
    let mut expanded = Vec::new();
    {
        let mut returning_scope = BindScope::root(&mut binder);
        for expression in returning {
            expand_star_expression(&mut returning_scope, expression, &mut expanded)?;
        }
    }
    if expanded.is_empty() {
        return Err(Error::binder("RETURNING list is empty!"));
    }
    let mut names = Vec::new();
    let mut types = Vec::new();
    let mut projections = Vec::new();
    for mut expression in expanded {
        super::table::verify_not_excluded(&mut expression)?;
        let mut returning_binder = ReturningBinder::new(&mut binder, None);
        let bound = returning_binder.bind(&mut expression, true)?;
        names.push(bound.name());
        types.push(bound.return_type.clone());
        projections.push(bound);
    }
    let projection = LogicalOperator::projection(scope.generate_table_index(), projections, chain.plan);
    scope.with_properties(|properties| properties.return_type = StatementReturnType::QueryResult);
    Ok(BoundStatement::new(projection, names, types))
}

/// The old-value capture an expansion requested for the `UPDATE` of `table`, taken: the
/// names its old values are returned under.
pub(super) fn take_old_capture(scope: &BindScope<'_>, table: &CatalogEntry) -> Option<Vec<ByteString>> {
    scope.binder.with_triggers(|state| {
        let position = state.old_capture.iter().position(|(oid, _)| *oid == table.oid)?;
        Some(state.old_capture.remove(position).1)
    })
}

/// `Binder::TryExpandRowTriggers` up to the expansion: the `FOR EACH ROW` triggers of
/// `table` for `event` refuse the statement forms they cannot fire for.
pub(super) fn check_row_triggers(
    scope: &mut BindScope<'_>,
    statement: &TriggeredStatement,
    table: &Arc<CatalogEntry>,
    (catalog, schema): (&[u8], &roastedduck_ast::SchemaKey),
    event: TriggerEventType,
) -> Result<()> {
    if scope
        .binder
        .with_triggers(|state| state.expanded_tables.contains(&table.oid))
    {
        return Ok(());
    }
    let Some(catalog_entry) = scope.context.catalog(catalog).cloned() else {
        return Ok(());
    };
    let triggers = catalog_entry.table_triggers(&scope.context.transaction, schema, table.name());
    if triggers_for_event(&triggers, TriggerTiming::After, event, TriggerForEach::Row).is_empty() {
        return Ok(());
    }
    if let QueryNodeKind::Insert(insert) = &statement.node.kind
        && insert.on_conflict_info.is_some()
    {
        return Err(Error::not_implemented(
            "ON CONFLICT is not yet supported on tables with FOR EACH ROW triggers",
        ));
    }
    let returning = match &statement.node.kind {
        QueryNodeKind::Insert(insert) => &insert.returning_list,
        QueryNodeKind::Delete(delete) => &delete.returning_list,
        QueryNodeKind::Update(update) => &update.returning_list,
        _ => return Ok(()),
    };
    if !returning.is_empty() {
        return Err(Error::not_implemented(
            "RETURNING is not yet supported on tables with FOR EACH ROW triggers",
        ));
    }
    // `ExpandRowTriggers` decorrelates each body as a dependent join over the statement's
    // rows; the flattening of data-modifying operators it needs is part of the 2.0
    // decorrelation rework, not ported yet.
    Err(Error::not_implemented(
        "Firing FOR EACH ROW triggers is not supported yet",
    ))
}
