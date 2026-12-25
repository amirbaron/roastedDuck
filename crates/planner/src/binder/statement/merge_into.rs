//! `MERGE INTO` and `INSERT ... ON CONFLICT` (DuckDB's `bind_merge_into.cpp` and
//! `Binder::GenerateMergeInto` of `bind_insert.cpp`): an upsert is rewritten into the
//! equivalent MERGE, which joins the source with the target table and runs per-row
//! actions over a projection of the join.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use roastedduck_ast::{
    AggregateHandling, BaseTableRef, CaseCheck, CaseExpression, CommonTableExpressionMap,
    ComparisonExpression, ConjunctionExpression, Constraint, DistinctModifier, ExpressionType, ExternalDependency, InsertColumnOrder, InsertStatement, JoinRefType, JoinType,
    MergeActionCondition, MergeActionType, MergeIntoAction, MergeIntoStatement, OnConflictAction,
    ParsedExpression, ParsedExpressionKind, QueryNode, QueryNodeKind, ResultModifier, SelectNode,
    SelectStatement, StarExpression, SubqueryRef, TableRef, TableRefKind, UpdateSetInfo,
};
use roastedduck_catalog::{CatalogEntry, TableEntry};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::super::query_node::plan_subqueries;
use super::super::tableref::bind_joinref::{JoinSpec, bind_bound_join};
use super::super::tableref::{InsertColumnCount, bind_table_ref};
use super::super::{BindScope, Binder, BindingAlias, BoundStatement, Scope};
use super::modify::{
    InsertColumnList, UpdateSet, bind_insert_column_list, bind_row_id_column, bind_update_constraints,
    bind_update_set, check_column_count, expand_default_in_values_list,
};
use super::table::{
    bind_constraints, bind_default_values, bind_returning_with_virtual, expand_default, table_of,
};
use crate::ColumnBinding;
use crate::expression::Expression;
use crate::expression_binder::{
    ExpressionBinder, InsertBinder, ProjectionBinder, for_each_child, is_lambda_function,
};
use crate::operator::{
    BoundConstraint, BoundMergeIntoAction, LogicalKind, LogicalMergeInto, LogicalOperator,
};
use crate::prepared::StatementReturnType;
use crate::sql_export::expression::{collate, is_sql_representable, varchar_collation};

/// A source column: the alias of its relation and its name.
type SourceColumn = (BindingAlias, ByteString);

/// The bound pieces of the merge the actions share.
struct MergeTarget<'a> {
    table: &'a TableEntry,
    table_name: &'a [u8],
    return_chunk: bool,
    proj_index: u64,
}

/// A table scan somewhere in `op` with table index `table_index`.
fn find_get(op: &mut LogicalOperator, table_index: u64) -> Option<&mut LogicalOperator> {
    if let LogicalKind::Get(get) = &op.kind
        && get.table_index == table_index
    {
        return Some(op);
    }
    op.children
        .iter_mut()
        .find_map(|child| find_get(child, table_index))
}

/// Column references to the source columns (DuckDB's `GenerateColumnReferences`).
fn column_references(binder: &Binder, source: &[SourceColumn]) -> Vec<ParsedExpression> {
    source
        .iter()
        .map(|(alias, name)| {
            binder
                .bind_context
                .create_column_reference_unexpanded(alias, name)
        })
        .collect()
}

/// `CheckMergeAction`.
fn check_merge_action(condition: MergeActionCondition, action_type: MergeActionType) -> Result<()> {
    if condition == MergeActionCondition::WhenNotMatchedByTarget
        && matches!(
            action_type,
            MergeActionType::MergeUpdate | MergeActionType::MergeDelete
        )
    {
        return Err(Error::parser(
            "WHEN NOT MATCHED (BY TARGET) cannot be combined with UPDATE or DELETE actions - as there is no \
             corresponding row in the target to update or delete.\nDid you mean to use WHEN MATCHED or WHEN \
             NOT MATCHED BY SOURCE?",
        ));
    }
    Ok(())
}

/// `Binder::BindMergeAction`: conditions, new values and error messages are computed by
/// the projection below the merge (`expressions`), and the action refers to them.
#[allow(clippy::too_many_lines, reason = "mirrors Binder::BindMergeAction")]
fn bind_merge_action(
    scope: &mut BindScope<'_>,
    target: &MergeTarget<'_>,
    bound_constraints: &[BoundConstraint],
    get: &mut LogicalOperator,
    expressions: &mut Vec<Expression>,
    action: &mut MergeIntoAction,
    source: &[SourceColumn],
) -> Result<BoundMergeIntoAction> {
    let table = target.table;
    let mut result = BoundMergeIntoAction {
        action_type: action.action_type,
        condition: None,
        columns: Vec::new(),
        expressions: Vec::new(),
        column_index_map: Vec::new(),
        update_is_del_and_insert: false,
    };
    if let Some(condition) = &mut action.condition {
        let (inner, outer) = scope.split();
        let mut binder = ProjectionBinder::new(
            inner,
            outer,
            target.proj_index,
            expressions,
            "WHERE clause",
            LogicalType::BOOLEAN,
        );
        result.condition = Some(binder.bind(condition, true)?);
    }
    match action.action_type {
        MergeActionType::MergeUpdate => {
            let update_info = match &mut action.update_info {
                Some(info) => info,
                none => {
                    let mut info = UpdateSetInfo {
                        condition: None,
                        columns: Vec::new(),
                        expressions: Vec::new(),
                    };
                    if action.column_order == InsertColumnOrder::InsertByName {
                        for (alias, name) in source {
                            if action.exclude_columns.contains(name) {
                                continue;
                            }
                            info.columns.push(name.clone());
                            info.expressions.push(
                                scope
                                    .binder
                                    .bind_context
                                    .create_column_reference_unexpanded(alias, name),
                            );
                        }
                    } else {
                        info.columns = table
                            .physical_columns()
                            .map(|(_, _, column)| column.name.clone())
                            .collect();
                        if source.len() != info.columns.len() {
                            return Err(Error::binder(roastedduck_common::byte_format!(
                                "Data provided for UPDATE did not match column count in table - expected {} \
                                 columns but got {}",
                                info.columns.len(),
                                source.len()
                            )));
                        }
                        info.expressions = column_references(scope.binder, source);
                    }
                    none.insert(Box::new(info))
                }
            };
            let mut set = UpdateSet {
                proj_index: target.proj_index,
                projection_expressions: std::mem::take(expressions),
                ..UpdateSet::default()
            };
            let bound = bind_update_set(scope, None, update_info, table, &mut set);
            let bound = bound.and_then(|()| {
                bind_update_constraints(table, get, bound_constraints, target.return_chunk, &mut set)
            });
            *expressions = std::mem::take(&mut set.projection_expressions);
            result.update_is_del_and_insert = bound?;
            result.columns = set.columns;
            result.expressions = set.update_expressions;
        }
        MergeActionType::MergeInsert => {
            if action.column_order == InsertColumnOrder::InsertByName {
                if !action.insert_columns.is_empty() {
                    return Err(Error::internal(
                        "INSERT BY NAME cannot be combined with a column list",
                    ));
                }
                action.insert_columns = source.iter().map(|(_, name)| name.clone()).collect();
            }
            let InsertColumnList {
                named_column_map,
                expected_types,
                column_index_map,
            } = bind_insert_column_list(
                table,
                target.table_name,
                &action.insert_columns,
                action.default_values,
            )?;
            result.column_index_map = column_index_map;
            if !action.default_values && action.expressions.is_empty() {
                action.expressions = column_references(scope.binder, source);
            }
            check_column_count(
                expected_types.len(),
                action.expressions.len(),
                !action.insert_columns.is_empty(),
                target.table_name,
            )?;
            let mut insert_expressions = Vec::with_capacity(action.expressions.len());
            for (expression, &logical) in action.expressions.iter_mut().zip(&named_column_map) {
                let column = &table.columns[logical];
                expand_default(expression, column.default_value.as_ref(), &column.logical_type);
                let (inner, outer) = scope.split();
                let mut binder = InsertBinder::new(inner, outer);
                binder.set_target_type(Some(column.logical_type.clone()));
                insert_expressions.push(binder.bind(expression, true)?);
            }
            for expression in insert_expressions {
                result.expressions.push(Expression::column_ref(
                    "",
                    expression.return_type.clone(),
                    ColumnBinding::new(target.proj_index, expressions.len() as u64),
                    0,
                ));
                expressions.push(expression);
            }
        }
        MergeActionType::MergeError => {
            for expression in &mut action.expressions {
                let (inner, outer) = scope.split();
                let mut binder = ProjectionBinder::new(
                    inner,
                    outer,
                    target.proj_index,
                    expressions,
                    "Error Message",
                    LogicalType::VARCHAR,
                );
                result.expressions.push(binder.bind(expression, true)?);
            }
        }
        MergeActionType::MergeDelete | MergeActionType::MergeDoNothing => {}
    }
    Ok(result)
}

/// The join operator below the filters/projections that binding the join produced.
/// Whether the subtree of `op` holds the operator with node id `target`.
fn contains_operator(op: &LogicalOperator, target: u64) -> bool {
    op.node_id() == target
        || roastedduck_common::stack::grow(|| op.children.iter().any(|child| contains_operator(child, target)))
}

/// The join between the source and the target (DuckDB 2.0.1's `FindMergeJoin`):
/// subqueries in the join condition add other joins above it. Returns the join and the
/// position of its source child.
fn find_merge_join(op: &mut LogicalOperator, source: u64, target: u64) -> Option<(&mut LogicalOperator, usize)> {
    if op.children.len() == 2 {
        for source_index in 0..2 {
            if contains_operator(&op.children[source_index], source)
                && contains_operator(&op.children[1 - source_index], target)
            {
                return Some((op, source_index));
            }
        }
    }
    roastedduck_common::stack::grow(move || {
        op.children
            .iter_mut()
            .find_map(|child| find_merge_join(child, source, target))
    })
}

/// [`find_merge_join`], or the error of a join that was not found.
fn join_operator(root: &mut LogicalOperator, source: u64, target: u64) -> Result<(&mut LogicalOperator, usize)> {
    let operator_type = root.operator_type();
    find_merge_join(root, source, target).ok_or_else(|| {
        Error::not_implemented(roastedduck_common::byte_format!(
            "Expected a join after binding a join operator - but got a {}",
            operator_type.name()
        ))
    })
}

/// `MERGE INTO` (DuckDB's `Binder::Bind(MergeIntoStatement &)`).
#[allow(clippy::too_many_lines, reason = "mirrors Binder::Bind(MergeIntoStatement &)")]
pub fn bind_merge_into(scope: &mut BindScope<'_>, stmt: &mut MergeIntoStatement) -> Result<BoundStatement> {
    // The target table.
    let mut target_binder = scope.binder.child()?;
    let table_alias = stmt.target.alias.clone();
    let mut bound_table = {
        let mut target_scope = BindScope {
            binder: &mut target_binder,
            outer: Some(scope as &mut dyn Scope),
        };
        bind_table_ref(&mut target_scope, &mut stmt.target)?
    };
    let (entry, target_index, (catalog, schema)) = match &bound_table.plan.kind {
        LogicalKind::Get(get) => (
            get.table.clone(),
            get.table_index,
            get.table_schema.clone().unwrap_or_default(),
        ),
        _ => (None, 0, Default::default()),
    };
    let entry: Arc<CatalogEntry> = entry.ok_or_else(|| Error::binder("Can only merge into base tables!"))?;
    // A MERGE of a trigger chain (an upsert in a trigger expansion) fires nothing; a
    // MERGE of the statement itself cannot fire triggers yet.
    if let Some(catalog_entry) = scope.context.catalog(&catalog)
        && !catalog_entry
            .table_triggers(&scope.context.transaction, &schema, entry.name())
            .is_empty()
        && !scope
            .binder
            .with_triggers(|state| state.expanded_tables.contains(&entry.oid))
    {
        return Err(Error::not_implemented(
            "MERGE INTO is not supported on tables with triggers",
        ));
    }
    let table = table_of(&entry)?;
    let table_name = entry.name().to_owned();

    // The source.
    let mut source_binder = scope.binder.child()?;
    let source_bound = {
        let mut source_scope = BindScope {
            binder: &mut source_binder,
            outer: Some(scope as &mut dyn Scope),
        };
        bind_table_ref(&mut source_scope, &mut stmt.source)?
    };
    let source: Vec<SourceColumn> = source_binder
        .bind_context
        .bindings()
        .iter()
        .flat_map(|binding| {
            binding
                .names
                .iter()
                .map(|name| (binding.alias.clone(), name.clone()))
        })
        .collect();

    let return_chunk = !stmt.returning_list.is_empty();
    let merge_table_index = scope.generate_table_index();
    let proj_index = scope.generate_table_index();
    let target = MergeTarget {
        table,
        table_name: &table_name,
        return_chunk,
        proj_index,
    };
    let mut projection_expressions = Vec::new();
    let mut actions: BTreeMap<MergeActionCondition, Vec<BoundMergeIntoAction>> = BTreeMap::new();

    // WHEN NOT MATCHED BY SOURCE / TARGET only see one side.
    for (&condition, condition_actions) in &mut stmt.actions {
        if condition == MergeActionCondition::WhenMatched {
            continue;
        }
        let side_binder = if condition == MergeActionCondition::WhenNotMatchedByTarget {
            &mut source_binder
        } else {
            &mut target_binder
        };
        let mut bound_actions = Vec::with_capacity(condition_actions.len());
        for action in condition_actions {
            check_merge_action(condition, action.action_type)?;
            let mut side_scope = BindScope {
                binder: &mut *side_binder,
                outer: Some(scope as &mut dyn Scope),
            };
            // The table's constraints are bound after these actions (as in DuckDB).
            bound_actions.push(bind_merge_action(
                &mut side_scope,
                &target,
                &[],
                &mut bound_table.plan,
                &mut projection_expressions,
                action,
                &source,
            )?);
        }
        actions.insert(condition, bound_actions);
    }

    // The join between source and target: unmatched source rows need an outer source
    // side, unmatched target rows an outer target side.
    let has_not_matched_by_source = stmt
        .actions
        .contains_key(&MergeActionCondition::WhenNotMatchedBySource);
    let has_not_matched_by_target = stmt
        .actions
        .contains_key(&MergeActionCondition::WhenNotMatchedByTarget);
    let join_type = match (has_not_matched_by_source, has_not_matched_by_target) {
        (true, true) => JoinType::Outer,
        (true, false) => JoinType::Right,
        (false, true) => JoinType::Left,
        (false, false) => JoinType::Inner,
    };
    let using_columns = if stmt.join_condition.is_some() {
        Vec::new()
    } else {
        std::mem::take(&mut stmt.using_columns)
    };
    let mut join_condition = stmt.join_condition.take();
    let source_node = source_bound.plan.node_id();
    let target_node = find_get(&mut bound_table.plan, target_index)
        .map(|get| get.node_id())
        .ok_or_else(|| Error::internal("MERGE target scan not found"))?;
    let bound_join = bind_bound_join(
        scope,
        JoinSpec {
            join_type,
            ref_type: JoinRefType::Regular,
            using_columns: &using_columns,
            condition: &mut join_condition,
            location: roastedduck_common::QueryLocation::default(),
        },
        (source_binder, source_bound),
        (target_binder, bound_table),
    )?;
    let mut root = bound_join.plan;

    // The table's defaults and constraints, which the actions may need.
    // Binding the table's defaults, CHECKs and generated columns copies, walks and drops
    // the trees it stores: on the stack they take.
    let (bound_defaults, bound_constraints) =
        roastedduck_common::stack::grow_to(entry.stack_size(), || -> Result<_> {
            Ok((
                bind_default_values(scope, table)?,
                bind_constraints(scope, &table_name, table)?,
            ))
        })?;

    // WHEN MATCHED sees both sides.
    if let Some(condition_actions) = stmt.actions.get_mut(&MergeActionCondition::WhenMatched) {
        let mut bound_actions = Vec::with_capacity(condition_actions.len());
        for action in condition_actions {
            check_merge_action(MergeActionCondition::WhenMatched, action.action_type)?;
            let get = find_get(&mut root, target_index)
                .ok_or_else(|| Error::internal("MERGE target scan not found"))?;
            bound_actions.push(bind_merge_action(
                scope,
                &target,
                &bound_constraints,
                get,
                &mut projection_expressions,
                action,
                &source,
            )?);
        }
        actions.insert(MergeActionCondition::WhenMatched, bound_actions);
    }

    // Subqueries of the actions.
    for expression in &mut projection_expressions {
        plan_subqueries(scope, expression, &mut root)?;
    }

    let mut merge = LogicalMergeInto {
        table: Arc::clone(&entry),
        catalog,
        schema,
        table_index: merge_table_index,
        bound_defaults,
        row_id_start: 0,
        delete_return_columns: Vec::new(),
        source_marker: None,
        bound_constraints,
        return_chunk,
        actions,
    };

    if has_not_matched_by_source {
        // A marker pushed into the source tells whether a row has a source match.
        let new_proj_index = scope.generate_table_index();
        let (source_bindings, marker_binding, source_node) = {
            let (join, source_side) = join_operator(&mut root, source_node, target_node)?;
            let source_plan = &mut join.children[source_side];
            source_plan.resolve_operator_types()?;
            let source_bindings = source_plan.column_bindings();
            let mut select_list: Vec<Expression> = source_bindings
                .iter()
                .zip(&source_plan.types)
                .map(|(&binding, ty)| Expression::column_ref("", ty.clone(), binding, 0))
                .collect();
            let marker_binding = ColumnBinding::new(new_proj_index, select_list.len() as u64);
            let mut marker = Expression::constant(Value::integer(42));
            marker.alias = "source_marker".into();
            select_list.push(marker);
            let source_op = std::mem::replace(source_plan, LogicalOperator::new(LogicalKind::CrossProduct));
            *source_plan = LogicalOperator::projection(new_proj_index, select_list, source_op);
            (source_bindings, marker_binding, source_plan.node_id())
        };
        // Remap the source references above the marker projection, those of correlated
        // subqueries in the join condition included (2.0.1's `CorrelatedColumnBindingReplacer`
        // with the source as stop operator).
        let mut replacer = crate::binding_rewrite::ColumnBindingReplacer::correlated();
        replacer.add_replacements(
            &source_bindings,
            &crate::generate_column_bindings(new_proj_index, source_bindings.len()),
        )?;
        replacer.stop_operator = Some(source_node);
        replacer.visit_operator(&mut root, Some(scope.binder));
        for action in merge.actions.values_mut().flatten() {
            if let Some(condition) = &mut action.condition {
                replacer.visit_expression(condition, Some(scope.binder));
            }
            for expression in &mut action.expressions {
                replacer.visit_expression(expression, Some(scope.binder));
            }
        }
        for expression in &mut projection_expressions {
            replacer.visit_expression(expression, Some(scope.binder));
        }
        merge.source_marker = Some(projection_expressions.len());
        let mut marker_ref = Expression::column_ref("source_marker", LogicalType::INTEGER, marker_binding, 0);
        marker_ref.alias = "source_marker".into();
        projection_expressions.push(marker_ref);
    }

    let get =
        find_get(&mut root, target_index).ok_or_else(|| Error::internal("MERGE target scan not found"))?;
    if merge.return_chunk
        && merge
            .actions
            .values()
            .flatten()
            .any(|action| action.action_type == MergeActionType::MergeDelete)
    {
        // Pass the target row through the join so DELETE can return it without
        // fetching the row again. Generated columns stay in RETURNING.
        let LogicalKind::Get(scan) = &get.kind else {
            return Err(Error::internal("Expected a MERGE target scan"));
        };
        let shared = scan
            .shared_column_ids
            .as_ref()
            .ok_or_else(|| Error::internal("Missing MERGE target columns"))?;
        let mut ids = shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for (_, logical, col) in table.physical_columns() {
            let position = ids
                .iter()
                .position(|id| id.index == logical as u64)
                .unwrap_or_else(|| {
                    ids.push(crate::operator::ColumnIndex::new(logical as u64));
                    ids.len() - 1
                });
            merge
                .delete_return_columns
                .push(projection_expressions.len() as u64);
            projection_expressions.push(Expression::column_ref(
                "",
                col.logical_type.clone(),
                ColumnBinding::new(scan.table_index, position as u64),
                0,
            ));
        }
    }
    // The target's row id ends the projection.
    merge.row_id_start = projection_expressions.len();
    projection_expressions.push(bind_row_id_column(get)?);

    let projection = LogicalOperator::projection(proj_index, projection_expressions, root);
    let plan = LogicalOperator::new(LogicalKind::MergeInto(Box::new(merge))).with_children(vec![projection]);

    if return_chunk {
        let returning = std::mem::take(&mut stmt.returning_list);
        return bind_returning_with_virtual(
            scope,
            returning,
            &table_name,
            &entry,
            &table_alias,
            merge_table_index,
            plan,
            Some(("merge_action", LogicalType::VARCHAR)),
        );
    }
    scope.with_properties(|properties| properties.return_type = StatementReturnType::ChangedRows);
    Ok(BoundStatement::new(
        plan,
        vec!["Count".into()],
        vec![LogicalType::BIGINT],
    ))
}

/// A parsed `relation.column` reference.
fn qualified_column(relation: impl AsRef<[u8]>, column: impl AsRef<[u8]>) -> ParsedExpression {
    ParsedExpression::column_ref([
        ByteString::from(relation.as_ref()),
        ByteString::from(column.as_ref()),
    ])
}

/// `DoUpdateSetQualify`: unqualified column references in `DO UPDATE SET` refer to the
/// target table, so they are qualified with it to avoid ambiguity with `excluded`.
fn do_update_set_qualify(
    expr: &mut ParsedExpression,
    table_name: &[u8],
    lambda_params: &mut Vec<HashSet<ByteString>>,
) -> Result<()> {
    match &mut expr.kind {
        ParsedExpressionKind::ColumnRef(column) => {
            if column.column_names.len() > 1 {
                return Ok(());
            }
            let name = column.column_names[0].clone();
            if lambda_params.iter().any(|level| level.contains(&name)) {
                return Ok(());
            }
            *expr = qualified_column(table_name, &name);
            return Ok(());
        }
        ParsedExpressionKind::Function(function) if is_lambda_function(function) => {
            for child in function.children_mut() {
                let ParsedExpressionKind::Lambda(lambda) = &mut child.kind else {
                    do_update_set_qualify(child, table_name, lambda_params)?;
                    continue;
                };
                let Some(parameters) = roastedduck_ast::lambda_parameters(lambda) else {
                    // Possibly a JSON function: qualify both sides.
                    for_each_child(&mut lambda.lhs, &mut |child| {
                        do_update_set_qualify(child, table_name, lambda_params)
                    })?;
                    for_each_child(&mut lambda.expr, &mut |child| {
                        do_update_set_qualify(child, table_name, lambda_params)
                    })?;
                    continue;
                };
                lambda_params.push(parameters.iter().map(|parameter| parameter.name()).collect());
                for_each_child(&mut lambda.expr, &mut |child| {
                    do_update_set_qualify(child, table_name, lambda_params)
                })?;
                lambda_params.pop();
            }
            return Ok(());
        }
        ParsedExpressionKind::Subquery(_) => {
            return Err(Error::binder("DO UPDATE SET clause cannot contain a subquery"));
        }
        _ => {}
    }
    for_each_child(expr, &mut |child| {
        do_update_set_qualify(child, table_name, lambda_params)
    })
}

/// The physical columns of each unique index of `table`, in index order.
fn unique_index_columns(context: &crate::ClientContext, table: &TableEntry) -> Result<Vec<HashSet<usize>>> {
    if let Some(backend) = &table.backend {
        if !backend.has_storage_info(&context.function_client, &context.transaction)? {
            return Ok(Vec::new());
        }
        let columns = table
            .constraints
            .iter()
            .filter_map(|constraint| {
                let roastedduck_ast::Constraint::Unique(unique) = constraint else {
                    return None;
                };
                if unique.index.0 != u64::MAX {
                    return table
                        .logical_to_physical(unique.index.0 as usize)
                        .map(|c| HashSet::from([c]));
                }
                unique
                    .columns
                    .iter()
                    .map(|name| table.column(name).and_then(|(i, _)| table.logical_to_physical(i)))
                    .collect::<Option<HashSet<_>>>()
            })
            .collect();
        return Ok(columns);
    }
    Ok(table.storage.as_ref().map_or_else(Vec::new, |storage| {
        storage
            .indexes()
            .unique_column_sets()
            .into_iter()
            .map(|columns| columns.into_iter().collect())
            .collect()
    }))
}

/// `CreateSetInfoForReplace`: `INSERT OR REPLACE` updates every inserted column that is
/// not part of a unique key to its `excluded` value.
fn create_set_info_for_replace(
    table: &TableEntry,
    insert: &InsertStatement,
    unique: &[HashSet<usize>],
) -> UpdateSetInfo {
    let conflict: HashSet<usize> = unique.iter().flatten().copied().collect();
    let mut columns = Vec::new();
    if insert.columns.is_empty() {
        for (physical, _, column) in table.physical_columns() {
            if !conflict.contains(&physical) {
                columns.push(column.name.clone());
            }
        }
    } else {
        for name in &insert.columns {
            let physical = table
                .column(name)
                .and_then(|(logical, _)| table.logical_to_physical(logical));
            if physical.is_some_and(|physical| conflict.contains(&physical)) {
                continue;
            }
            columns.push(name.clone());
        }
    }
    let expressions = columns
        .iter()
        .map(|column| qualified_column("excluded", column))
        .collect();
    UpdateSetInfo {
        condition: None,
        columns,
        expressions,
    }
}

/// A `SELECT ... FROM source` wrapped as the subquery `excluded`.
fn excluded_subquery(
    select_list: Vec<ParsedExpression>,
    from: TableRef,
    modifiers: Vec<ResultModifier>,
) -> TableRef {
    let node = QueryNode {
        modifiers,
        cte_map: CommonTableExpressionMap::default(),
        kind: QueryNodeKind::Select(Box::new(SelectNode {
            select_list,
            from_table: Box::new(from),
            where_clause: None,
            group_expressions: Vec::new(),
            group_sets: Vec::new(),
            aggregate_handling: AggregateHandling::StandardHandling,
            having: None,
            sample: None,
            qualify: None,
        })),
    };
    subquery_ref(
        SelectStatement {
            node: Box::new(node),
            named_param_map: CaseInsensitiveMap::default(),
        },
        Vec::new(),
    )
}

fn subquery_ref(subquery: SelectStatement, column_name_alias: Vec<ByteString>) -> TableRef {
    TableRef {
        external_dependency: roastedduck_ast::ExternalDependency::default(),
        alias: "excluded".into(),
        sample: None,
        query_location: None,
        kind: TableRefKind::Subquery(SubqueryRef {
            subquery: Box::new(subquery),
            column_name_alias,
        }),
        query_location_length: 0,
    }
}

/// Sets the column aliases of a source table ref (`TableRef::column_name_alias`).
fn column_name_alias(source: &mut TableRef) -> Option<&mut Vec<ByteString>> {
    match &mut source.kind {
        TableRefKind::Subquery(subquery) => Some(&mut subquery.column_name_alias),
        TableRefKind::BaseTable(base) => Some(&mut base.column_name_alias),
        _ => None,
    }
}

fn star() -> ParsedExpression {
    ParsedExpression::new(
        ExpressionType::Star,
        ParsedExpressionKind::Star(Box::new(StarExpression {
            relation_name: ByteString::new(),
            exclude_list: Vec::new(),
            replace_list: CaseInsensitiveMap::default(),
            rename_list: roastedduck_common::OrderedMap::default(),
            columns: false,
            expr: None,
        })),
    )
}

/// `left = right`, AND-ed or OR-ed lists.
fn comparison(left: ParsedExpression, right: ParsedExpression) -> ParsedExpression {
    ParsedExpression::new(
        ExpressionType::CompareEqual,
        ParsedExpressionKind::Comparison(ComparisonExpression {
            left: Box::new(left),
            right: Box::new(right),
        }),
    )
}

fn conjunction(expression_type: ExpressionType, mut children: Vec<ParsedExpression>) -> ParsedExpression {
    if children.len() == 1 {
        return children.remove(0);
    }
    ParsedExpression::new(
        expression_type,
        ParsedExpressionKind::Conjunction(ConjunctionExpression { children }),
    )
}

/// `source` with the conflict columns cast to the types of `table`, so they are compared as
/// they are inserted.
fn cast_conflict_columns(table: &TableEntry, keys: &[Vec<ByteString>], source: TableRef) -> TableRef {
    let mut cast_star = star();
    let ParsedExpressionKind::Star(casts) = &mut cast_star.kind else {
        return source;
    };
    for name in keys.iter().flatten() {
        let Some((_, column)) = table.column(name) else {
            continue;
        };
        let ty = &column.logical_type;
        // A parsed cast resolves an ENUM or a named type again, by name or from all its values.
        if !is_sql_representable(ty) || ty.alias().is_some() || ty.id() == LogicalTypeId::Enum {
            continue;
        }
        let mut key = ParsedExpression::cast(ParsedExpression::column_ref([name]), ty);
        if ty.id() == LogicalTypeId::Varchar {
            // A cast from VARCHAR keeps the collation of its source.
            key = collate(key, varchar_collation(ty).cloned().unwrap_or_default());
        }
        casts.replace_list.insert(name.clone(), key);
    }
    if casts.replace_list.is_empty() {
        return source;
    }
    excluded_subquery(vec![cast_star], source, Vec::new())
}

/// The DISTINCT ON target that keeps every row with a NULL in a key apart: NULLs are distinct
/// in a unique index, so those rows never conflict. `None` if no key column can be NULL.
fn distinct_null_key(table: &TableEntry, key: &[ByteString]) -> Option<ParsedExpression> {
    let is_nullable = |name: &&ByteString| {
        let logical = table.column(name).map(|(logical, _)| logical as u64);
        !table.constraints.iter().any(|constraint| {
            matches!(constraint, Constraint::NotNull(not_null) if Some(not_null.index.0) == logical)
        })
    };
    let any_null = key
        .iter()
        .filter(is_nullable)
        .map(|name| {
            ParsedExpression::operator(
                ExpressionType::OperatorIsNull,
                vec![ParsedExpression::column_ref([name])],
            )
        })
        .reduce(|left, right| conjunction(ExpressionType::ConjunctionOr, vec![left, right]))?;
    Some(ParsedExpression::new(
        ExpressionType::CaseExpr,
        ParsedExpressionKind::Case(CaseExpression {
            case_checks: vec![CaseCheck {
                when_expr: Box::new(any_null),
                then_expr: Box::new(ParsedExpression::function("uuid", Vec::new())),
            }],
            else_expr: Box::new(ParsedExpression::constant(Value::null(LogicalType::SQLNULL))),
        }),
    ))
}

/// `Binder::GenerateMergeInto`: the MERGE INTO statement equivalent to an
/// `INSERT ... ON CONFLICT`.
#[allow(clippy::too_many_lines, reason = "mirrors Binder::GenerateMergeInto")]
pub fn generate_merge_into(
    context: &crate::ClientContext,
    stmt: &mut InsertStatement,
    entry: &CatalogEntry,
) -> Result<MergeIntoStatement> {
    let table = table_of(entry)?;
    let mut on_conflict_info = stmt
        .on_conflict_info
        .take()
        .ok_or_else(|| Error::internal("GenerateMergeInto without ON CONFLICT"))?;
    let target = match stmt.table_ref.take() {
        Some(target) => target,
        None => Box::new(TableRef {
            external_dependency: roastedduck_ast::ExternalDependency::default(),
            alias: ByteString::new(),
            sample: None,
            query_location: None,
            kind: TableRefKind::BaseTable(Box::new(BaseTableRef::new(
                stmt.catalog.clone(),
                &stmt.schema,
                stmt.table.clone(),
            ))),
            query_location_length: 0,
        }),
    };
    let table_name = if target.alias.is_empty() {
        stmt.table.clone()
    } else {
        target.alias.clone()
    };
    let unique = unique_index_columns(context, table)?;

    // The join between the target and `excluded`.
    let mut all_distinct_on_columns: Vec<Vec<ByteString>> = Vec::new();
    let mut join_condition = None;
    let mut using_columns = Vec::new();
    if on_conflict_info.indexed_columns.is_empty() {
        // Without a conflict target, match on any unique key.
        let mut join_conditions = Vec::new();
        let mut found_matching_indexes = 0;
        for indexed_columns in &unique {
            let mut and_children = Vec::new();
            let mut distinct_on_columns = Vec::new();
            for (physical, _, column) in table.physical_columns() {
                if !indexed_columns.contains(&physical) {
                    continue;
                }
                and_children.push(comparison(
                    qualified_column(&table_name, &column.name),
                    qualified_column("excluded", &column.name),
                ));
                distinct_on_columns.push(column.name.clone());
            }
            all_distinct_on_columns.push(distinct_on_columns);
            if and_children.is_empty() {
                continue;
            }
            join_conditions.push(conjunction(ExpressionType::ConjunctionAnd, and_children));
            found_matching_indexes += 1;
        }
        if found_matching_indexes == 0 {
            return Err(Error::binder(
                "There are no UNIQUE/PRIMARY KEY constraints that refer to this table, specify ON CONFLICT \
                 columns manually",
            ));
        }
        if found_matching_indexes != 1 && on_conflict_info.action_type != OnConflictAction::Nothing {
            return Err(Error::binder(
                "Conflict target has to be provided for a DO UPDATE operation when the table has multiple \
                 UNIQUE/PRIMARY KEY constraints",
            ));
        }
        join_condition = Some(Box::new(conjunction(
            ExpressionType::ConjunctionOr,
            join_conditions,
        )));
    } else {
        let mut on_conflict_filter = HashSet::new();
        for name in &on_conflict_info.indexed_columns {
            let Some((logical, column)) = table.column(name) else {
                if name.eq_ignore_ascii_case("rowid") {
                    return Err(Error::binder("Cannot specify ROWID as ON CONFLICT target"));
                }
                return Err(super::table::missing_column_error(table, &stmt.table, name));
            };
            if column.generated.is_some() {
                return Err(Error::binder(
                    "Cannot specify a generated column as ON CONFLICT target",
                ));
            }
            if let Some(physical) = table.logical_to_physical(logical) {
                on_conflict_filter.insert(physical);
            }
        }
        if !unique.contains(&on_conflict_filter) {
            return Err(Error::binder(
                "The specified columns as conflict target are not referenced by a UNIQUE/PRIMARY KEY CONSTRAINT \
                 or INDEX",
            ));
        }
        all_distinct_on_columns.push(on_conflict_info.indexed_columns.clone());
        using_columns = std::mem::take(&mut on_conflict_info.indexed_columns);
    }

    // The MERGE only uses the column list as aliases of its source: check it as a plain INSERT
    // does.
    let mut named_column_map = Vec::new();
    if stmt.column_order == InsertColumnOrder::InsertByPosition {
        named_column_map =
            bind_insert_column_list(table, &stmt.table, &stmt.columns, stmt.default_values)?.named_column_map;
    }
    let has_values_list = super::modify::values_list(stmt).is_some();
    if has_values_list {
        expand_default_in_values_list(stmt, table, stmt.table.clone(), &named_column_map)?;
    }

    // The source `excluded`.
    let mut source = match stmt.select_statement.take() {
        Some(select) => {
            let mut source = subquery_ref(*select, Vec::new());
            if stmt.column_order == InsertColumnOrder::InsertByPosition && !has_values_list {
                let columns_provided = !stmt.columns.is_empty();
                source.external_dependency = ExternalDependency::new(Arc::new(InsertColumnCount {
                    expected: if columns_provided {
                        stmt.columns.len()
                    } else {
                        table.physical_columns().count()
                    },
                    columns_provided,
                    table: stmt.table.clone(),
                }));
            }
            source
        }
        None => TableRef {
            external_dependency: roastedduck_ast::ExternalDependency::default(),
            alias: ByteString::new(),
            sample: None,
            query_location: None,
            kind: TableRefKind::Empty,
            query_location_length: 0,
        },
    };
    if stmt.column_order == InsertColumnOrder::InsertByPosition {
        if !stmt.columns.is_empty() || stmt.default_values {
            // Only some columns are inserted: the others get their defaults.
            if let Some(aliases) = column_name_alias(&mut source) {
                aliases.clone_from(&stmt.columns);
            }
            let set_columns: HashSet<ByteString> =
                stmt.columns.iter().map(ByteString::to_ascii_lowercase).collect();
            let mut select_list = Vec::new();
            for (_, _, column) in table.physical_columns() {
                select_list.push(if set_columns.contains(&column.name.to_ascii_lowercase()) {
                    ParsedExpression::column_ref([column.name.clone()])
                } else {
                    column.default_value.clone().unwrap_or_else(|| {
                        ParsedExpression::constant(Value::null(column.logical_type.clone()))
                    })
                });
            }
            source = excluded_subquery(select_list, source, Vec::new());
        }
        if let Some(aliases) = column_name_alias(&mut source) {
            aliases.extend(table.physical_columns().map(|(_, _, column)| column.name.clone()));
        }
    }
    source = cast_conflict_columns(table, &all_distinct_on_columns, source);
    // DISTINCT ON each key: one row per key value is inserted or updated.
    for distinct_on_columns in all_distinct_on_columns {
        let mut distinct_on_targets: Vec<_> = distinct_on_columns
            .iter()
            .map(|column| ParsedExpression::column_ref([column]))
            .collect();
        distinct_on_targets.extend(distinct_null_key(table, &distinct_on_columns));
        let distinct = DistinctModifier { distinct_on_targets };
        source = excluded_subquery(vec![star()], source, vec![ResultModifier::Distinct(distinct)]);
    }

    if on_conflict_info.action_type == OnConflictAction::Replace {
        if stmt.column_order != InsertColumnOrder::InsertByName {
            on_conflict_info.set_info = Some(Box::new(create_set_info_for_replace(table, stmt, &unique)));
        }
        on_conflict_info.action_type = OnConflictAction::Update;
    }
    let mut actions = BTreeMap::new();
    actions.insert(
        MergeActionCondition::WhenNotMatchedByTarget,
        vec![MergeIntoAction {
            action_type: MergeActionType::MergeInsert,
            condition: None,
            update_info: None,
            insert_columns: Vec::new(),
            expressions: Vec::new(),
            column_order: stmt.column_order,
            default_values: false,
            exclude_columns: std::collections::BTreeSet::new(),
        }],
    );
    if on_conflict_info.condition.is_some() {
        return Err(Error::binder(
            "ON CONFLICT WHERE clause is only supported in DO UPDATE SET ... WHERE ...\nThe WHERE clause after \
             the conflict columns is used for partial indexes which are not supported.",
        ));
    }
    if on_conflict_info.action_type == OnConflictAction::Update {
        let conflict: HashSet<usize> = unique.iter().flatten().copied().collect();
        let exclude_columns = table
            .physical_columns()
            .filter(|(physical, _, _)| conflict.contains(physical))
            .map(|(_, _, column)| column.name.clone())
            .collect();
        let mut update_action = MergeIntoAction {
            action_type: MergeActionType::MergeUpdate,
            condition: None,
            update_info: None,
            insert_columns: Vec::new(),
            expressions: Vec::new(),
            column_order: stmt.column_order,
            default_values: false,
            exclude_columns,
        };
        if let Some(mut set_info) = on_conflict_info.set_info.take() {
            for expression in &mut set_info.expressions {
                do_update_set_qualify(expression, &table_name, &mut Vec::new())?;
            }
            if let Some(mut condition) = set_info.condition.take() {
                do_update_set_qualify(&mut condition, &table_name, &mut Vec::new())?;
                update_action.condition = Some(condition);
            }
            update_action.update_info = Some(set_info);
        }
        actions.insert(MergeActionCondition::WhenMatched, vec![update_action]);
    }
    Ok(MergeIntoStatement {
        target,
        source: Box::new(source),
        join_condition,
        using_columns,
        actions,
        returning_list: std::mem::take(&mut stmt.returning_list),
        cte_map: std::mem::take(&mut stmt.cte_map),
    })
}
