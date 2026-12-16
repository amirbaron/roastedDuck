//! `CREATE TRIGGER` and `DROP TRIGGER` (DuckDB 2.0.1's `Binder::BindCreateTriggerInfo` of
//! `bind_create.cpp` and `Binder::BindDropTrigger` of `bind_drop.cpp`).
//!
//! A trigger lives in the catalog and the (possibly nested) schema of its table, in the
//! table's own set of triggers. Its body is bound once when it is created, to check it and
//! to record what it depends on: dropping a table or view the body reads needs CASCADE,
//! altering one is refused, and dropping the trigger's table drops the trigger.

use std::sync::Arc;

use roastedduck_ast::{
    CommonTableExpressionInfo, CreateInfo, CreateInfoKind, CteMaterialize, DependencySet, DropInfo,
    ExtraDropInfo, LogicalDependency, OnCreateConflict, OnEntryNotFound, QualifiedName, QueryNodeKind,
    TableRefKind, TriggerEventType, TriggerForEach, TriggerTiming,
};
use roastedduck_catalog::{CatalogEntry, EntryKind};
use roastedduck_common::{ByteString, Error, Result};

use super::create::{bind_create_schema, lookup_dependency};
use crate::binder::query_node::bind_node;
use crate::binder::tableref::bind_table_ref;
use crate::binder::{BindScope, Binder};
use crate::context::EntryLookup;
use crate::operator::{LogicalKind, LogicalOperator};

/// An identifier as DuckDB 2.0 formats one into a message: in double quotes.
pub(crate) fn quoted(name: impl AsRef<[u8]>) -> ByteString {
    roastedduck_types::identifier::write_quoted_bytes(name.as_ref(), b'"')
}

/// `Binder::RowScopeName`: the name the row of a `FOR EACH ROW` trigger body is bound
/// under.
pub(crate) fn row_scope_name(event: TriggerEventType) -> &'static str {
    match event {
        TriggerEventType::DeleteEvent => "old",
        _ => "new",
    }
}

/// `MakeTriggerValidationCTE`: a transition table checked at `CREATE TRIGGER` reads the
/// trigger's table itself.
fn validation_cte(
    catalog: &[u8],
    schema: &roastedduck_ast::SchemaKey,
    table: &[u8],
) -> CommonTableExpressionInfo {
    let mut select = crate::binder::query_node::build::select_node();
    select.select_list.push(crate::binder::query_node::build::star());
    *select.from_table = crate::binder::query_node::build::base_table(QualifiedName::from_parts(
        ByteString::from(catalog),
        schema,
        ByteString::from(table),
    ));
    CommonTableExpressionInfo {
        aliases: Vec::new(),
        query_node: Box::new(crate::binder::query_node::build::query_node(QueryNodeKind::Select(
            Box::new(select),
        ))),
        materialized: CteMaterialize::CteMaterializeDefault,
        key_targets: Vec::new(),
        payload_aggregates: Vec::new(),
        is_trigger_generated: false,
    }
}

/// `Binder::BindCreateTriggerInfo`: resolves the trigger's table, from which it takes its
/// catalog, schema and temporariness, checks the definition, and binds the body to check
/// it and to record its dependencies. Returns the `CREATE TRIGGER` plan.
pub(super) fn bind_create_trigger(scope: &mut BindScope<'_>, info: &mut CreateInfo) -> Result<LogicalOperator> {
    if info.temporary {
        // A trigger is temporary iff its table is.
        return Err(Error::binder("Temporary triggers are not supported"));
    }
    let CreateInfoKind::Trigger(trigger) = &info.kind else {
        return Err(Error::internal("expected a trigger"));
    };
    // The table first: the trigger inherits its catalog and schema (as in Postgres).
    let TableRefKind::BaseTable(base) = &trigger.base_table.kind else {
        return Err(Error::binder("CREATE TRIGGER requires a base table"));
    };
    let mut table_ref = crate::binder::query_node::build::base_table(base.qualified_name.clone());
    let bound_table = bind_table_ref(scope, &mut table_ref)?;
    let LogicalKind::Get(get) = &bound_table.plan.kind else {
        return Err(Error::binder(
            "CREATE TRIGGER requires a base table, not a view or subquery",
        ));
    };
    let Some(table) = get.table.clone() else {
        return Err(Error::binder("CREATE TRIGGER requires a base table"));
    };
    let (catalog, schema) = get.table_schema.clone().unwrap_or_default();
    let EntryKind::Table(definition) = &table.kind else {
        return Err(Error::binder("CREATE TRIGGER requires a base table"));
    };
    // Dropping the trigger's table does not need CASCADE; a body that reads the table adds
    // the flags that block altering it.
    let mut dependencies = DependencySet::from_list(&info.dependencies);
    dependencies.add(lookup_dependency(
        EntryLookup {
            catalog: catalog.clone(),
            schema: schema.clone(),
            entry: Arc::clone(&table),
        },
        LogicalDependency::NO_FLAGS,
    ));
    info.catalog = catalog.clone();
    info.schema = schema.clone();
    info.temporary = table.temporary;
    bind_create_schema(scope, info)?;

    // Databases of older storage versions cannot store triggers.
    if let Some(found) = scope.context.catalog(&info.catalog)
        && !info.temporary
        && let Some(version) = found.storage_version()
        && version < roastedduck_serde::StorageVersion::V2_0_0
    {
        return Err(Error::binder(
            "CREATE TRIGGER is only supported for storage versions v2.0.0 and higher.\nUse an in-memory \
             database, ATTACH with (STORAGE_VERSION v2.0.0)",
        ));
    }

    let CreateInfoKind::Trigger(trigger) = &info.kind else {
        return Err(Error::internal("expected a trigger"));
    };
    if trigger.timing == TriggerTiming::InsteadOf {
        return Err(Error::not_implemented("INSTEAD OF triggers are not yet supported"));
    }
    // The columns of UPDATE OF exist.
    if trigger.event_type == TriggerEventType::UpdateEvent {
        for column in &trigger.columns {
            if definition.column(column).is_none() {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Column {} does not exist in table {}",
                    quoted(column),
                    quoted(table.name())
                )));
            }
        }
    }
    let referencing = !trigger.referencing_new_table.is_empty() || !trigger.referencing_old_table.is_empty();
    let row = trigger.for_each == TriggerForEach::Row;
    if row && referencing {
        return Err(Error::binder("REFERENCING is not valid for FOR EACH ROW triggers"));
    }
    if row && trigger.timing != TriggerTiming::After {
        return Err(Error::not_implemented("BEFORE FOR EACH ROW triggers are not yet supported"));
    }
    if row && trigger.event_type == TriggerEventType::UpdateEvent {
        return Err(Error::not_implemented("UPDATE FOR EACH ROW triggers are not yet supported"));
    }
    if referencing && trigger.timing != TriggerTiming::After {
        return Err(Error::binder("Transition tables can only be specified for AFTER triggers"));
    }
    if referencing && !trigger.columns.is_empty() {
        return Err(Error::binder("UPDATE OF is not valid with transition tables"));
    }
    if !trigger.referencing_old_table.is_empty() && trigger.event_type == TriggerEventType::InsertEvent {
        return Err(Error::binder(
            "REFERENCING OLD TABLE AS is not valid for AFTER INSERT triggers",
        ));
    }
    if !trigger.referencing_new_table.is_empty() && trigger.event_type == TriggerEventType::DeleteEvent {
        return Err(Error::binder(
            "REFERENCING NEW TABLE AS is not valid for AFTER DELETE triggers",
        ));
    }
    // Statement and row triggers expand differently and do not compose: an event of a
    // table has one kind or the other. `OR REPLACE` of a trigger of the other kind replaces
    // it, so nothing is mixed.
    let opposite = if row { TriggerForEach::Statement } else { TriggerForEach::Row };
    let replace = info.on_conflict == OnCreateConflict::ReplaceOnConflict;
    let catalog_entry = scope
        .context
        .catalog(&info.catalog)
        .ok_or_else(|| Error::internal("trigger catalog"))?;
    let conflicting = catalog_entry
        .table_triggers(&scope.context.transaction, &info.schema, table.name())
        .into_iter()
        .any(|existing| match &existing.kind {
            EntryKind::Trigger(other) => {
                other.event_type == trigger.event_type
                    && other.for_each == opposite
                    && !(replace && existing.name().eq_ignore_ascii_case(&trigger.trigger_name))
            }
            _ => false,
        });
    if conflicting {
        return Err(Error::not_implemented(
            "Mixing FOR EACH STATEMENT and FOR EACH ROW triggers on the same table is not yet supported",
        ));
    }

    // The body is checked by a binder of its own (own global state), set up as the trigger
    // expansion will be: the table's triggers are expanded already, and a statement on it
    // in the body's trigger chain is a cycle.
    let mut validation = Binder::new(Arc::clone(&scope.context))?;
    validation.with_triggers(|state| {
        state.expanded_tables.push(table.oid);
        state.creation = Some((table.oid, trigger.trigger_name.clone()));
    });
    let mut body = trigger
        .trigger_action
        .as_deref()
        .cloned()
        .ok_or_else(|| Error::internal("trigger without body"))?;
    for alias in [&trigger.referencing_new_table, &trigger.referencing_old_table] {
        if !alias.is_empty() && body.cte_map.map.get(alias).is_none() {
            body.cte_map
                .map
                .insert(alias.clone(), validation_cte(&catalog, &schema, table.name()));
        }
    }
    // Every entry the body resolves is a dependency.
    let previous = scope.context.start_recording_dependencies();
    let bound = if row {
        bind_row_trigger_body(&mut validation, &table, definition, trigger, &mut body)
    } else {
        let mut body_scope = BindScope::root(&mut validation);
        bind_node(&mut body_scope, &mut body).map(|_| ())
    };
    let recorded = scope.context.stop_recording_dependencies(previous);
    bound?;
    for lookup in recorded {
        add_body_dependency(&mut dependencies, &info.catalog, &table, &trigger.trigger_name, lookup)?;
    }
    info.dependencies = dependencies.to_list();
    Ok(LogicalOperator::new(LogicalKind::Create {
        operator_type: crate::LogicalOperatorType::LogicalCreateTrigger,
        info: Box::new(info.clone()),
    }))
}

/// The catalog lookup callback of the trigger's validation binder: an entry of another
/// catalog is refused unless it is a built-in one; any other entry blocks altering it, and
/// dropping it unless it is the trigger's own table.
fn add_body_dependency(
    dependencies: &mut DependencySet,
    catalog: &[u8],
    table: &CatalogEntry,
    trigger_name: &[u8],
    lookup: EntryLookup,
) -> Result<()> {
    if !lookup.catalog.eq_ignore_ascii_case(catalog) {
        if lookup.entry.internal {
            return Ok(());
        }
        return Err(Error::binder(roastedduck_common::byte_format!(
            "Trigger {} cannot reference {} from a different catalog ({})",
            quoted(trigger_name),
            quoted(lookup.entry.name()),
            quoted(&lookup.catalog)
        )));
    }
    if lookup.entry.internal && matches!(lookup.entry.kind, EntryKind::Type(_)) {
        return Ok(());
    }
    let mut flags = LogicalDependency::ALTER_BLOCKING;
    if lookup.entry.oid != table.oid {
        flags |= LogicalDependency::BLOCKING;
    }
    dependencies.add(lookup_dependency(lookup, flags));
    Ok(())
}

/// The validation of a `FOR EACH ROW` body: it is bound below a scope holding the row
/// (`NEW` for an insert, `OLD` for a delete) as a relation of the table's stored columns,
/// and must read it (`SetupRowScope`).
fn bind_row_trigger_body(
    validation: &mut Binder,
    table: &CatalogEntry,
    definition: &roastedduck_catalog::TableEntry,
    trigger: &roastedduck_ast::CreateTriggerInfo,
    body: &mut roastedduck_ast::QueryNode,
) -> Result<()> {
    if definition.has_generated_columns() {
        return Err(Error::not_implemented(
            "FOR EACH ROW triggers on tables with generated columns are not yet supported",
        ));
    }
    if matches!(
        trigger.trigger_action.as_deref().map(|action| &action.kind),
        Some(QueryNodeKind::Update(_))
    ) {
        return Err(Error::not_implemented(
            "UPDATE trigger bodies in FOR EACH ROW triggers are not yet supported",
        ));
    }
    let (names, types): (Vec<ByteString>, Vec<roastedduck_types::LogicalType>) = definition
        .physical_columns()
        .map(|(_, _, column)| (column.name.clone(), column.logical_type.clone()))
        .unzip();
    let index = validation.generate_table_index();
    validation
        .bind_context
        .add_generic_binding(index, row_scope_name(trigger.event_type), names, types)?;
    let mut body_binder = validation.child()?;
    let bound = {
        let mut row_scope = crate::expression_binder::BaseBinder::new(validation, None);
        let mut body_scope = BindScope {
            binder: &mut body_binder,
            outer: Some(&mut row_scope),
        };
        bind_node(&mut body_scope, body)?
    };
    if body_binder.correlated_columns.is_empty() {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "FOR EACH ROW trigger {} on table {} must reference at least one NEW or OLD column in the trigger \
             body (use FOR EACH STATEMENT if row data is not needed)",
            quoted(&trigger.trigger_name),
            quoted(table.name())
        )));
    }
    if bound.plan.contains_operator(crate::LogicalOperatorType::LogicalTrigger) {
        return Err(Error::not_implemented(roastedduck_common::byte_format!(
            "FOR EACH ROW trigger {} on table {} writes to a table that has its own FOR EACH ROW trigger \
             (cascading row triggers are not yet supported)",
            quoted(&trigger.trigger_name),
            quoted(table.name())
        )));
    }
    Ok(())
}

/// `Binder::BindDropTrigger`: the trigger is dropped from its table, which must exist (`IF
/// EXISTS` only covers the trigger, as in Postgres); it lives in the table's schema.
pub(super) fn bind_drop_trigger(scope: &mut BindScope<'_>, drop: &mut DropInfo) -> Result<()> {
    let Some(ExtraDropInfo::Trigger(extra)) = drop.extra_drop_info.as_deref() else {
        return Err(Error::binder("DROP TRIGGER requires an ON clause specifying the table"));
    };
    let Some(base_table) = extra.base_table.as_deref() else {
        return Err(Error::binder("DROP TRIGGER requires an ON clause specifying the table"));
    };
    let TableRefKind::BaseTable(base) = &base_table.kind else {
        return Err(Error::binder("DROP TRIGGER requires an ON clause specifying the table"));
    };
    let name = &base.qualified_name;
    let found = super::table::find_table(scope, name.catalog(), &name.schema_key(), name.name())?;
    drop.catalog = found.catalog;
    drop.schema = found.schema;
    // The trigger's table, by the name it has in the catalog.
    if let Some(extra) = drop.extra_drop_info.as_deref_mut()
        && let ExtraDropInfo::Trigger(extra) = extra
    {
        extra.base_table = Some(Box::new(crate::binder::query_node::build::base_table(
            QualifiedName::from_parts(drop.catalog.clone(), &drop.schema, found.entry.name().clone()),
        )));
    }
    if drop.if_not_found != OnEntryNotFound::ReturnNull {
        drop.if_not_found = OnEntryNotFound::ThrowException;
    }
    Ok(())
}
