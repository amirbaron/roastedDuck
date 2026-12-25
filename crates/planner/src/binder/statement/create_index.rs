//! `CREATE INDEX` (DuckDB's `INDEX_ENTRY` case of `Binder::Bind(CreateStatement &)` and
//! `IndexBinder::BindCreateIndex`).

use std::sync::Arc;

use roastedduck_ast::{BaseTableRef, CreateIndexInfo, CreateInfo, CreateInfoKind, TableRef, TableRefKind};
use roastedduck_catalog::{CatalogEntry, TableEntry};
use roastedduck_common::{Error, Result};
use roastedduck_types::LogicalType;

use super::super::tableref::bind_table_ref;
use super::super::{BindScope, Binder, Binding, BindingAlias, BindingKind};
use super::table::table_of;
use crate::context::ClientContext;
use crate::expression::{Expression, ExpressionKind};
use crate::expression_binder::{ExpressionBinder, IndexBinder};
use crate::operator::{
    COLUMN_IDENTIFIER_ROW_ID, ColumnIndex, LogicalCreateIndex, LogicalKind, LogicalOperator,
};

/// Check the bound expression on creation and when loading an index.
/// Binding can add a lambda for a collated list or fold a dependency
/// on the current session into a constant.
fn bind_key(
    binder: &mut IndexBinder<'_>,
    parsed: &mut roastedduck_ast::ParsedExpression,
    stored: Option<&[u8]>,
) -> Result<Expression> {
    fn lambda_name(expr: &Expression) -> Option<&[u8]> {
        if let ExpressionKind::Function(call) = &expr.kind
            && (call.function.bind_lambda.is_some() || call.lambda.is_some())
        {
            return Some(&call.function.name);
        }
        expr.children().into_iter().find_map(lambda_name)
    }

    let (expression, session_dependent) =
        crate::function_binder::bind_index_key(|| binder.bind(parsed, true))?;
    let reason = if session_dependent {
        "Index keys cannot contain expressions with side effects. They also cannot depend on settings such as TimeZone.".into()
    } else if let Some(name) = lambda_name(&expression) {
        roastedduck_common::byte_format!(
            "Index keys cannot contain lambda functions such as {}.",
            roastedduck_types::identifier::write_quoted_bytes(name, b'"')
        )
    } else if !expression.is_consistent() {
        "Index keys cannot contain expressions with side effects.".into()
    } else {
        return Ok(expression);
    };
    Err(match stored {
        Some(name) => Error::new_bytes(
            roastedduck_common::ErrorKind::DataCorruption,
            roastedduck_common::byte_format!(
                "Invalid index {}: {reason}",
                roastedduck_types::identifier::write_quoted_bytes(name, b'"')
            ),
        ),
        None => Error::binder(reason),
    })
}

/// Binds `CREATE INDEX`: the indexed table is bound as a base table scan, the key
/// expressions against it, and their column references become references to the
/// table's physical columns.
pub fn bind_create_index(scope: &mut BindScope<'_>, info: &mut CreateInfo) -> Result<LogicalOperator> {
    let CreateInfoKind::Index(index) = &info.kind else {
        return Err(Error::internal("expected CREATE INDEX"));
    };
    let mut table_ref = TableRef {
        external_dependency: roastedduck_ast::ExternalDependency::default(),
        alias: roastedduck_common::ByteString::new(),
        sample: None,
        query_location: None,
        kind: TableRefKind::BaseTable(Box::new(BaseTableRef::new(
            info.catalog.clone(),
            &info.schema,
            index.table.clone(),
        ))),
        query_location_length: 0,
    };
    let mut parsed_expressions = index.parsed_expressions.clone();
    let mut plan = bind_table_ref(scope, &mut table_ref)?.plan;
    let LogicalKind::Get(get) = &mut plan.kind else {
        return Err(Error::binder("can only create an index on a base table"));
    };
    let Some(entry) = get.table.clone() else {
        return Err(Error::binder("can only create an index on a base table"));
    };
    let table = table_of(&entry)?;
    if entry.temporary {
        info.temporary = true;
    }
    // `IndexBinder::BindCreateIndex` records what binding the key expressions looks up.
    let previous = scope.context.start_recording_dependencies();
    let mut expressions = Vec::with_capacity(parsed_expressions.len());
    let mut bound = Ok(());
    for expression in &mut parsed_expressions {
        let (inner, outer) = scope.split();
        let mut binder = IndexBinder::new(inner, outer);
        match bind_key(&mut binder, expression, None) {
            Ok(expression) => expressions.push(expression),
            Err(error) => {
                bound = Err(error);
                break;
            }
        }
    }
    let recorded = scope.context.stop_recording_dependencies(previous);
    bound?;
    // `InitCreateIndexInfo`: the scanned columns are the indexed ones.
    let column_ids: Vec<ColumnIndex> = match &get.shared_column_ids {
        Some(shared) => shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
        None => get.column_ids.clone(),
    };
    let mut physical = Vec::with_capacity(column_ids.len());
    let mut scan_types = Vec::with_capacity(column_ids.len() + 1);
    for column in &column_ids {
        if column.index == COLUMN_IDENTIFIER_ROW_ID {
            return Err(Error::binder("cannot create an index on the rowid"));
        }
        let logical =
            usize::try_from(column.index).map_err(|_| Error::internal("column index out of range"))?;
        physical.push(
            table
                .logical_to_physical(logical)
                .ok_or_else(|| Error::not_implemented("indexes on generated columns"))?,
        );
        scan_types.push(
            table
                .columns
                .get(logical)
                .map(|c| c.logical_type.clone())
                .ok_or_else(|| Error::internal("column index out of range"))?,
        );
    }
    scan_types.push(LogicalType::BIGINT);
    if physical.is_empty() {
        return Err(Error::binder(
            "CREATE INDEX does not refer to any columns in the base table!",
        ));
    }
    // `LogicalCreateIndex` keeps copies of the bound expressions.
    let unbound_expressions = expressions.iter().map(Expression::copy).collect();
    for expression in &mut expressions {
        to_physical_references(expression, get.table_index, &column_ids, table)?;
    }
    let schema = table
        .storage
        .as_ref()
        .map_or_else(roastedduck_ast::SchemaKey::main, |storage| {
            storage.info().schema_name()
        });
    let names = table.columns.iter().map(|column| column.name.clone()).collect();
    // The index lives in the catalog of its table (`old.items` may name a catalog).
    let table_catalog = match &table_ref.kind {
        TableRefKind::BaseTable(base) => scope
            .context
            .get_entry(
                base.catalog_name().clone(),
                &base.schema_name(),
                roastedduck_catalog::CatalogType::Table,
                base.table_name().clone(),
                true,
            )?
            .map(|lookup| (lookup.catalog, lookup.schema)),
        _ => None,
    };
    let mut info = info.clone();
    info.schema = schema;
    if let Some((catalog, resolved_schema)) = table_catalog {
        info.catalog = catalog;
        if table.backend.is_some() {
            info.schema = resolved_schema;
        }
    } else if info.catalog.is_empty() {
        scope.context.default_catalog().clone_into(&mut info.catalog);
    }
    add_index_dependencies(&mut info.dependencies, recorded, &info.catalog, &entry);
    if let CreateInfoKind::Index(index) = &mut info.kind {
        if table.backend.is_some() {
            entry.name().clone_into(&mut index.table);
        }
        index.column_ids = physical.iter().map(|&p| p as u64).collect();
        index.scan_types = scan_types;
        index.names = names;
    }
    // The scan reads the row ids too (`get.AddColumnId(COLUMN_IDENTIFIER_ROW_ID)`).
    get.column_ids = column_ids;
    get.column_ids.push(ColumnIndex::new(COLUMN_IDENTIFIER_ROW_ID));
    get.shared_column_ids = None;
    get.is_create_index = true;
    Ok(LogicalOperator::new(LogicalKind::CreateIndex(Box::new(
        LogicalCreateIndex {
            info,
            table: entry,
            expressions,
            unbound_expressions,
            scan: Box::new(plan),
        },
    ))))
}

/// Adds the dependencies of an index on table `table` of `catalog` that the lookups in
/// `recorded` give (`IndexBinder::BindCreateIndex`'s lookup callback): the table blocks
/// nothing, as an index is dropped along with it; other entries the key expressions use
/// (macros, types) can be neither dropped nor altered while the index exists.
fn add_index_dependencies(
    dependencies: &mut roastedduck_ast::LogicalDependencyList,
    recorded: Vec<crate::context::EntryLookup>,
    catalog: &[u8],
    table: &Arc<CatalogEntry>,
) {
    let mut set = roastedduck_ast::DependencySet::from_list(dependencies);
    for lookup in recorded {
        if !lookup.catalog.eq_ignore_ascii_case(catalog)
            || (lookup.entry.internal && matches!(lookup.entry.kind, roastedduck_catalog::EntryKind::Type(_)))
        {
            continue;
        }
        let flags = if Arc::ptr_eq(&lookup.entry, table) {
            roastedduck_ast::LogicalDependency::NO_FLAGS
        } else {
            roastedduck_ast::LogicalDependency::BLOCKING | roastedduck_ast::LogicalDependency::ALTER_BLOCKING
        };
        set.add(super::create::lookup_dependency(lookup, flags));
    }
    *dependencies = set.to_list();
}

/// Replaces references to the scan's columns by references to the table's physical
/// columns.
fn to_physical_references(
    expression: &mut Expression,
    table_index: u64,
    column_ids: &[ColumnIndex],
    table: &TableEntry,
) -> Result<()> {
    if let ExpressionKind::ColumnRef(column) = &expression.kind {
        if column.binding.table_index != table_index {
            return Err(Error::internal("index expression references another table"));
        }
        let physical = usize::try_from(column.binding.column_index)
            .ok()
            .and_then(|position| column_ids.get(position))
            .and_then(|id| usize::try_from(id.index).ok())
            .and_then(|logical| table.logical_to_physical(logical))
            .ok_or_else(|| Error::internal("index expression column out of range"))?;
        *expression = Expression::reference(
            expression.alias.clone(),
            expression.return_type.clone(),
            physical as u64,
        );
        return Ok(());
    }
    let mut result = Ok(());
    expression.for_each_child_mut(|child| {
        if result.is_ok() {
            result = to_physical_references(child, table_index, column_ids, table);
        }
    });
    result
}

/// Binds the key expressions of an index stored with table `entry` (DuckDB's
/// `TableIndexList::Bind`: the table is added to a fresh binder, then
/// `IndexBinder::BindIndex` binds the parsed expressions). The column references
/// become references to the table's physical columns.
pub fn bind_index_expressions(
    context: Arc<ClientContext>,
    entry: &Arc<CatalogEntry>,
    index: &CreateIndexInfo,
) -> Result<Vec<Expression>> {
    let table = table_of(entry)?;
    let mut binder = Binder::new(context)?;
    let mut scope = BindScope::root(&mut binder);
    let table_index = scope.generate_table_index();
    let types: Vec<LogicalType> = table
        .columns
        .iter()
        .map(|column| column.logical_type.clone())
        .collect();
    let names: Vec<roastedduck_common::ByteString> =
        table.columns.iter().map(|column| column.name.clone()).collect();
    let shared_column_ids = crate::operator::SharedColumnIds::default();
    scope.bind_context.add_binding(Binding::new(
        BindingKind::Table {
            bound_column_ids: Arc::clone(&shared_column_ids),
            entry: Some(Arc::clone(entry)),
            virtual_columns: Vec::new(),
        },
        BindingAlias::new(entry.name()),
        types,
        names,
        table_index,
    )?);
    let mut expressions = Vec::with_capacity(index.parsed_expressions.len());
    for parsed in &index.parsed_expressions {
        let mut parsed = parsed.clone();
        let (inner, outer) = scope.split();
        let mut binder = IndexBinder::new(inner, outer);
        expressions.push(bind_key(&mut binder, &mut parsed, Some(&index.name))?);
    }
    let column_ids = shared_column_ids
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    for expression in &mut expressions {
        to_physical_references(expression, table_index, &column_ids, table)?;
    }
    Ok(expressions)
}
