//! `CREATE SCHEMA`, `CREATE TABLE [AS]`, `CREATE VIEW` and `DROP` (DuckDB's
//! `bind_create.cpp`, `bind_create_table.cpp` and `bind_drop.cpp`).

use std::sync::Arc;

use roastedduck_ast::{
    CatalogEntryInfo, CatalogType as AstCatalogType, ColumnDefinition, CompressionType, Constraint,
    CreateInfo, CreateInfoKind, DependencySet, DropInfo, ForeignKeyConstraint, ForeignKeyType,
    LogicalDependency, LogicalDependencyList, NotNullConstraint, OnEntryNotFound, SchemaKey, TableColumnType,
};
use roastedduck_catalog::{CatalogType, EntryKind, TableEntry};
use roastedduck_common::{ByteString, CaseInsensitiveSet, Error, LogicalIndex, PhysicalIndex, Result};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use super::super::expression::{bind_logical_type, bind_logical_type_in_schema};
use super::super::query_node::bind_node;
use super::super::{BindScope, BoundStatement};
use super::table::{bind_default_value_in, bind_schema_or_catalog, table_of};
use crate::expression_binder::{CheckColumn, ExpressionBinder};
use crate::generated::enums::LogicalOperatorType;
use crate::operator::{BoundCreateTableInfo, LogicalKind, LogicalOperator};
use crate::prepared::StatementReturnType;

fn count_result(plan: LogicalOperator) -> BoundStatement {
    BoundStatement::new(plan, vec!["Count".into()], vec![LogicalType::BIGINT])
}

/// `CREATE ...` (DuckDB's `Binder::Bind(CreateStatement &)`).
pub fn bind_create(scope: &mut BindScope<'_>, info: &mut CreateInfo) -> Result<BoundStatement> {
    if matches!(info.kind, CreateInfoKind::Schema(_)) {
        bind_schema_path(scope, info)?;
    }
    let mut return_type = StatementReturnType::Nothing;
    let plan = match &info.kind {
        CreateInfoKind::Schema(schema) => {
            if !schema.options.is_empty() {
                return Err(Error::catalog(
                    "WITH clause is not supported for schemas in a duckdb catalog",
                ));
            }
            let catalog = bind_catalog(scope, &info.catalog);
            // `PhysicalCreateSchema` and `CatalogSet::CheckCatalogEntryInvariants`.
            if catalog.eq_ignore_ascii_case("system") {
                return Err(Error::binder("Cannot create schema in system catalog"));
            }
            if catalog.eq_ignore_ascii_case(roastedduck_catalog::TEMP_CATALOG)
                && !info
                    .schema
                    .eq_ignore_ascii_case(&roastedduck_ast::SchemaKey::main())
            {
                // `CheckCatalogEntryInvariants`: the schema's own name.
                return Err(Error::invalid_input(roastedduck_common::byte_format!(
                    "Cannot create non-temporary entry \"{}\" in temporary catalog",
                    info.schema.leaf()
                )));
            }
            // The info keeps the catalog as written; an empty one is the default catalog.
            LogicalOperator::new(LogicalKind::Create {
                operator_type: LogicalOperatorType::LogicalCreateSchema,
                info: Box::new(info.clone()),
            })
        }
        CreateInfoKind::View(_) => {
            bind_create_schema(scope, info)?;
            bind_create_view_info(scope, info)?;
            LogicalOperator::new(LogicalKind::Create {
                operator_type: LogicalOperatorType::LogicalCreateView,
                info: Box::new(info.clone()),
            })
        }
        CreateInfoKind::Sequence(_) => {
            bind_create_schema(scope, info)?;
            LogicalOperator::new(LogicalKind::Create {
                operator_type: LogicalOperatorType::LogicalCreateSequence,
                info: Box::new(info.clone()),
            })
        }
        CreateInfoKind::Index(_) => super::create_index::bind_create_index(scope, info)?,
        CreateInfoKind::Table(table) => {
            let (bound, query) = bind_create_table_info(scope, info.clone())?;
            if !table.partition_keys.is_empty() {
                return Err(Error::catalog(
                    "PARTITIONED BY is not supported for tables in a duckdb catalog",
                ));
            }
            if !table.sort_keys.is_empty() {
                return Err(Error::catalog(
                    "SORTED BY is not supported for tables in a duckdb catalog",
                ));
            }
            if !table.options.is_empty() {
                return Err(Error::catalog(
                    "WITH clause is not supported for tables in a duckdb catalog",
                ));
            }
            let mut plan = LogicalOperator::new(LogicalKind::CreateTable(Box::new(bound)));
            if let Some(query) = query {
                return_type = StatementReturnType::ChangedRows;
                plan.add_child(query);
            }
            plan
        }
        CreateInfoKind::Type(_) => bind_create_type(scope, info)?,
        CreateInfoKind::Macro(_) | CreateInfoKind::TableMacro(_) => {
            super::create_macro::bind_create_function_info(scope, info)?;
            LogicalOperator::new(LogicalKind::Create {
                operator_type: LogicalOperatorType::LogicalCreateMacro,
                info: Box::new(info.clone()),
            })
        }
        CreateInfoKind::Trigger(_) => super::create_trigger::bind_create_trigger(scope, info)?,
        CreateInfoKind::Secret(secret) => {
            let input = bind_create_secret(scope, secret, info.on_conflict)?;
            scope.with_properties(|properties| properties.return_type = StatementReturnType::QueryResult);
            return Ok(BoundStatement::new(
                LogicalOperator::new(LogicalKind::CreateSecret(Box::new(input))),
                vec!["Success".into()],
                vec![LogicalType::BOOLEAN],
            ));
        }
    };
    scope.with_properties(|properties| properties.return_type = return_type);
    Ok(count_result(plan))
}

/// Evaluates one expression of `CREATE SECRET` (DuckDB binds them with a
/// `ConstantBinder` and executes them).
fn evaluate_secret_expression(
    scope: &mut BindScope<'_>,
    expression: &roastedduck_ast::ParsedExpression,
) -> Result<Value> {
    let mut copy = expression.clone();
    if crate::expression_binder::parsed_has_parameter(&mut copy) {
        return Err(Error::invalid_input(
            "Create Secret expressions can not have parameters!",
        ));
    }
    let bound = {
        let (inner, outer) = scope.split();
        let mut binder = crate::expression_binder::ConstantBinder::new(inner, outer, "Secret Parameter");
        binder.bind(&mut copy, false)?
    };
    scope.context.evaluator.evaluate_scalar(&bound)
}

/// The `SECRET_ENTRY` case of DuckDB's `Binder::Bind(CreateStatement &)`: the type,
/// provider, scope and options are evaluated; the secret manager checks them.
fn bind_create_secret(
    scope: &mut BindScope<'_>,
    info: &roastedduck_ast::CreateSecretInfo,
    on_conflict: roastedduck_ast::OnCreateConflict,
) -> Result<crate::operator::CreateSecretInput> {
    if info.storage_type.eq_ignore_ascii_case(b"transaction") {
        return Err(Error::binder(
            "Transaction-scoped secrets cannot be created through SQL",
        ));
    }
    let mut lowered = |expression: Option<&roastedduck_ast::ParsedExpression>| -> Result<String> {
        match expression {
            Some(expression) => Ok(evaluate_secret_expression(scope, expression)?
                .to_varchar()?
                .to_lowercase()),
            None => Ok(String::new()),
        }
    };
    let provider = lowered(info.provider.as_deref())?;
    let secret_type = lowered(info.secret_type.as_deref())?;
    let mut scope_strings = Vec::new();
    if let Some(expression) = &info.scope {
        let value = evaluate_secret_expression(scope, expression)?;
        let ty = value.logical_type().clone();
        if ty == LogicalType::VARCHAR {
            scope_strings.push(value.to_varchar()?);
        } else if ty.id() == LogicalTypeId::List && ty.child_type() == Some(&LogicalType::VARCHAR) {
            for item in value.children().unwrap_or_default() {
                scope_strings.push(item.to_varchar()?);
            }
        } else if ty.is_struct() {
            for child in value.children().unwrap_or_default() {
                if *child.logical_type() != LogicalType::VARCHAR {
                    return Err(Error::invalid_input(
                        "Invalid input to scope parameter of create secret: only struct of VARCHARs is allowed",
                    ));
                }
                scope_strings.push(child.to_varchar()?);
            }
        } else {
            return Err(Error::invalid_input(
                "Create Secret scope must be of type VARCHAR or LIST(VARCHAR)",
            ));
        }
    }
    let mut options = Vec::with_capacity(info.options.len());
    for (name, expression) in info.options.iter() {
        options.push((name.to_owned(), evaluate_secret_expression(scope, expression)?));
    }
    Ok(crate::operator::CreateSecretInput {
        secret_type,
        provider,
        storage: info.storage_type.clone(),
        name: info.name.clone(),
        scope: scope_strings,
        options,
        on_conflict,
        persist_type: info.persist_type,
    })
}

/// `CREATE TYPE` (the `TYPE_ENTRY` case of DuckDB's `Binder::Bind(CreateStatement &)`):
/// binds the aliased type, or plans the query of `AS ENUM (SELECT ...)` whose distinct
/// values become the enum's members.
fn bind_create_type(scope: &mut BindScope<'_>, info: &mut CreateInfo) -> Result<LogicalOperator> {
    bind_create_schema(scope, info)?;
    let CreateInfoKind::Type(create_type) = &mut info.kind else {
        return Err(Error::internal("expected a type"));
    };
    let query = if let Some(mut query) = create_type.query.take() {
        // `Bind(*create_type_info.query)`: the statement's own query level, so a
        // data-modifying CTE is at the top level.
        let mut child = scope.binder.child()?;
        let bound = bind_node(&mut BindScope::root(&mut child), &mut query.node)?;
        let [sql_type] = bound.types.as_slice() else {
            return Err(Error::binder("The query must return a single column"));
        };
        let mut plan = bound.plan;
        if sql_type.id() != LogicalTypeId::Varchar {
            // Cast the values to VARCHAR in a projection.
            let binding = plan
                .column_bindings()
                .first()
                .copied()
                .ok_or_else(|| Error::internal("query without columns"))?;
            let reference =
                crate::expression::Expression::column_ref(String::new(), sql_type.clone(), binding, 0);
            let cast = crate::function_binder::add_cast_to_type(
                &scope.context,
                reference,
                &LogicalType::VARCHAR,
                false,
            )?;
            plan = LogicalOperator::projection(scope.binder.generate_table_index(), vec![cast], plan);
        }
        Some(plan)
    } else {
        // The type depends on the types binding it looks up (`dependency_callback`).
        let previous = scope.context.start_recording_dependencies();
        let bound = bind_logical_type(&scope.context, &create_type.logical_type);
        let recorded = scope.context.stop_recording_dependencies(previous);
        create_type.logical_type = bound?;
        add_recorded_dependencies(&mut info.dependencies, recorded, &info.catalog, info.temporary);
        None
    };
    let mut plan = LogicalOperator::new(LogicalKind::Create {
        operator_type: LogicalOperatorType::LogicalCreateType,
        info: Box::new(info.clone()),
    });
    if let Some(query) = query {
        plan.add_child(query);
    }
    Ok(plan)
}

/// `Binder::BindCreateSchema`: the dotted name of `CREATE SCHEMA` (`ResolveCatalog`). The
/// leading part is a catalog when it names a database; otherwise every part names a schema
/// in the catalog holding the first one, and the last is the new schema, nested in the
/// others. The parents are looked up when the schema is created
/// (`DuckCatalog::CreateSchemaInternal`). A nested schema needs storage version v2.0.0 in a
/// database file.
fn bind_schema_path(scope: &BindScope<'_>, info: &mut CreateInfo) -> Result<()> {
    if info.temporary {
        // Otherwise the schema would land in (and be persisted to) the default catalog.
        return Err(Error::binder("Temporary schemas are not supported"));
    }
    if info.catalog.is_empty() && !info.schema.is_nested() {
        // `CREATE SCHEMA s`: a lone name is the schema, in the default catalog.
        return Ok(());
    }
    let (catalog, schema) = scope.context.resolve_qualification(&info.catalog, &info.schema);
    if schema.is_nested()
        && let Some(found) = scope.context.catalog(&catalog)
        && let Some(version) = found.storage_version()
        && version < roastedduck_serde::StorageVersion::V2_0_0
    {
        return Err(Error::binder(
            "Nested schemas are only supported for storage versions v2.0.0 and higher.\nUse an in-memory database, \
             or ATTACH with (STORAGE_VERSION 'v2.0.0')",
        ));
    }
    info.catalog = catalog;
    info.schema = schema;
    Ok(())
}

fn bind_catalog(scope: &BindScope<'_>, catalog: impl AsRef<[u8]>) -> ByteString {
    let catalog = catalog.as_ref();
    match scope.context.catalog(catalog.as_ref()) {
        Some(found) if !catalog.as_ref().is_empty() => ByteString::from(found.name().as_ref()),
        _ => scope.context.default_catalog(),
    }
}

/// Resolves the catalog and schema an entry is created in, which must exist
/// (`Binder::SearchSchema`, `BindSchema` and `BindCreateSchema`). The schema can be nested
/// (`s1.s2.name`, `catalog.s1.s2.name`): `info.schema` becomes its schema key, spelled as
/// its schemas were created.
pub fn bind_create_schema(scope: &BindScope<'_>, info: &mut CreateInfo) -> Result<()> {
    let (catalog, schema) = bind_schema_or_catalog(scope, &info.catalog, &info.schema)?;
    let (mut catalog, mut schema) = scope.context.resolve_qualification(&catalog, &schema);
    // `Binder::SearchSchema`: temporary entries go to the connection's `temp` catalog
    // (without one, to the default database).
    let has_temp = scope.context.catalog(roastedduck_catalog::TEMP_CATALOG).is_some();
    if catalog.is_empty() && info.temporary && has_temp {
        catalog = roastedduck_catalog::TEMP_CATALOG.into();
    }
    if !has_temp && catalog.eq_ignore_ascii_case(roastedduck_catalog::TEMP_CATALOG) {
        catalog.clear();
    }
    match (catalog.is_empty(), schema.is_empty()) {
        (true, true) => {
            catalog = scope.context.default_catalog();
            schema = scope.context.default_schema();
        }
        (false, true) => schema = scope.context.default_schema_for(&catalog),
        (true, false) => catalog = scope.context.default_catalog_for(&schema),
        (false, false) => {}
    }
    if has_temp {
        let is_temp = catalog.eq_ignore_ascii_case(roastedduck_catalog::TEMP_CATALOG);
        if !info.temporary && is_temp {
            return Err(Error::parser(
                "Only TEMPORARY table names can use the \"temp\" catalog",
            ));
        }
        if info.temporary && !is_temp {
            return Err(Error::parser(
                "TEMPORARY table names can *only* use the \"temp\" catalog",
            ));
        }
    }
    let Some(found) = scope.context.catalog(&catalog) else {
        // The search path's database is gone (detached, or its ATTACH rolled back).
        return Err(Error::catalog(roastedduck_common::byte_format!(
            "Catalog with name {catalog} does not exist!"
        )));
    };
    if found.name().eq_ignore_ascii_case(b"system") {
        return Err(Error::binder("Cannot create entry in system catalog"));
    }
    let schema = if schema.is_nested() {
        // `Catalog::GetSchema` with a schema path: the first missing schema is the error.
        match found.schema_path_entries(&scope.context.transaction, &schema) {
            Ok(entries) => {
                let names: Vec<ByteString> = entries.iter().map(|entry| entry.name().clone()).collect();
                SchemaKey::from_path(&names)
            }
            Err(missing) => {
                let missing = schema.path().swap_remove(missing);
                return Err(Error::catalog(roastedduck_common::byte_format!(
                    "Schema with name {missing} does not exist!"
                )));
            }
        }
    } else {
        let Some(schema_entry) = found.lookup_schema(
            &scope.context.function_client,
            &scope.context.transaction,
            &schema,
        )?
        else {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "Schema with name {} does not exist!",
                schema.leaf()
            )));
        };
        SchemaKey::new(schema_entry.name())
    };
    info.catalog = found.name().as_ref().into();
    info.schema = schema;
    Ok(())
}

/// `Binder::BindCreateViewInfo`: binds the view's query for its names and types.
fn bind_create_view_info(scope: &mut BindScope<'_>, info: &mut CreateInfo) -> Result<()> {
    let CreateInfoKind::View(view) = &mut info.kind else {
        return Err(Error::internal("expected a view"));
    };
    // A secure view cannot be stored in older storage formats: its creation is refused
    // rather than the view silently becoming a regular one at the next checkpoint.
    if view.security_type == roastedduck_ast::ViewSecurityType::SecureView
        && !info.temporary
        && let Some(found) = scope.context.catalog(&info.catalog)
        && let Some(version) = found.storage_version()
        && version < roastedduck_serde::StorageVersion::V2_0_0
    {
        return Err(Error::binder(
            "CREATE SECURE VIEW is only supported for storage versions v2.0.0 and higher.\nUse an in-memory \
             database, or ATTACH with (STORAGE_VERSION v2.0.0)",
        ));
    }
    // References to the view's own catalog resolve through the view's search path anyway:
    // the qualifier goes, so the view keeps working when its database is attached under
    // another alias (2.0.1 `BindCreateViewInfo`, before the deferred-binding check).
    if !info.catalog.is_empty() {
        crate::remote_pushdown::strip_catalog::strip_query(&mut view.query.node, &info.catalog);
    }
    // `WITH (DEFER_BINDING)`: the query is bound when the view is read
    // (`CreateViewBindingMode::SKIP_BINDING`).
    if view.defer_binding {
        return Ok(());
    }
    // A data-modifying CTE would run every time the view is read.
    for (_, cte) in view.query.node.cte_map.map.iter() {
        match cte.query_node.kind {
            roastedduck_ast::QueryNodeKind::Insert(_)
            | roastedduck_ast::QueryNodeKind::Update(_)
            | roastedduck_ast::QueryNodeKind::Delete(_) => {
                return Err(Error::binder(
                    "DML statements (INSERT/UPDATE/DELETE) are not allowed as CTE bodies inside a VIEW",
                ));
            }
            roastedduck_ast::QueryNodeKind::Copy(_) => {
                return Err(Error::binder("COPY statements are not allowed as CTE bodies inside a VIEW"));
            }
            _ => {}
        }
    }
    let record = scope.context.config.enable_view_dependencies;
    let previous = record.then(|| scope.context.start_recording_dependencies());
    let bound = bind_view_query(&scope.context, &view.query, &view.aliases, &info.catalog, &info.schema);
    if let Some(previous) = previous {
        let recorded = scope.context.stop_recording_dependencies(previous);
        add_recorded_dependencies(&mut info.dependencies, recorded, &info.catalog, info.temporary);
    }
    let bound = bound?;
    view.types = bound.types;
    view.names = bound.names;
    Ok(())
}

/// `Binder::BindView`: the columns the query of a view of `schema` returns.
fn bind_view_query(
    context: &crate::ClientContext,
    query: &roastedduck_ast::SelectStatement,
    aliases: &[ByteString],
    catalog: &[u8],
    schema: &roastedduck_ast::SchemaKey,
) -> Result<roastedduck_catalog::ViewColumnInfo> {
    let mut query = query.clone();
    let mut binder = super::super::Binder::new(Arc::new(context.with_view_search_path(catalog, schema)))?;
    binder.can_contain_nulls = true;
    let bound = bind_node(&mut BindScope::root(&mut binder), &mut query.node)?;
    if aliases.len() > bound.names.len() {
        return Err(Error::binder("More VIEW aliases than columns in query result"));
    }
    Ok(roastedduck_catalog::ViewColumnInfo {
        types: bound.types,
        names: bound.names,
    })
}

/// Binds the view `entry` of `schema` and keeps its columns (`ViewCatalogEntry::BindView`).
pub fn bind_view(
    context: &crate::ClientContext,
    entry: &roastedduck_catalog::CatalogEntry,
    view: &roastedduck_catalog::ViewEntry,
    catalog: &[u8],
    schema: &roastedduck_ast::SchemaKey,
) -> Result<Arc<roastedduck_catalog::ViewColumnInfo>> {
    roastedduck_common::stack::grow_to(entry.stack_size(), || {
        view.columns.bind(entry.name(), || {
            bind_view_query(context, &view.query, &view.aliases, catalog, schema)
        })
    })
}

/// Adds the dependencies the catalog lookups in `recorded` give an entry created in
/// `catalog` (DuckDB's catalog lookup callbacks, each lookup an `AddDependency`): entries
/// of other catalogs and internal types are no dependencies. Temporary entries belong to
/// DuckDB's `temp` catalog, so a temporary entry only depends on temporary entries and
/// vice versa.
pub(crate) fn add_recorded_dependencies(
    dependencies: &mut LogicalDependencyList,
    recorded: Vec<crate::context::EntryLookup>,
    catalog: impl AsRef<[u8]>,
    temporary: bool,
) {
    let catalog = catalog.as_ref();
    let mut set = DependencySet::from_list(dependencies);
    for lookup in recorded {
        if !lookup.catalog.eq_ignore_ascii_case(catalog)
            || lookup.entry.temporary != temporary
            || (lookup.entry.internal && matches!(lookup.entry.kind, EntryKind::Type(_)))
        {
            continue;
        }
        set.add(lookup_dependency(lookup, LogicalDependency::BLOCKING));
    }
    *dependencies = set.to_list();
}

/// The dependency on the entry a lookup found (`LogicalDependency(CatalogEntry &)`).
pub(crate) fn lookup_dependency(lookup: crate::context::EntryLookup, flags: u8) -> LogicalDependency {
    LogicalDependency {
        entry: CatalogEntryInfo {
            catalog_type: lookup.entry.dependency_type(),
            schema: lookup.schema,
            name: lookup.entry.name().to_owned(),
            table: ByteString::new(),
        },
        catalog: lookup.catalog,
        flags,
    }
}

/// The dependency of an entry created in the schema with key `schema` of `catalog` on that
/// schema (`AddDependency(schema)`); `catalog` and `schema` are the bound, canonical names.
pub(crate) fn schema_dependency(catalog: impl AsRef<[u8]>, schema: &SchemaKey) -> LogicalDependency {
    LogicalDependency::on_entry(
        catalog.as_ref(),
        roastedduck_ast::CatalogType::SchemaEntry,
        schema.parent().unwrap_or_default(),
        schema.leaf(),
    )
}

/// A column definition with `name` and `ty`.
fn column(name: impl Into<roastedduck_common::ByteString>, ty: LogicalType) -> ColumnDefinition {
    ColumnDefinition {
        name: name.into(),
        logical_type: ty,
        expression: None,
        category: TableColumnType::Standard,
        compression_type: CompressionType::CompressionAuto,
        comment: Value::null(LogicalType::SQLNULL),
        tags: roastedduck_common::CaseInsensitiveMap::default(),
    }
}

/// Adds `definition`, renaming it like DuckDB's `ColumnList` with duplicates allowed
/// (`a`, `a_1`, ...).
fn push_deduplicated(
    columns: &mut Vec<ColumnDefinition>,
    names: &mut CaseInsensitiveSet<ByteString>,
    mut definition: ColumnDefinition,
) {
    let base = definition.name.clone();
    let mut index = 1;
    while names.contains(&definition.name) {
        definition.name = base.clone();
        definition
            .name
            .push_bytes(roastedduck_common::byte_format!("_{index}"));
        index += 1;
    }
    names.insert(definition.name.clone());
    columns.push(definition);
}

/// `Binder::BindCreateTableInfo`: binds the column types, constraints and defaults (or the
/// query of `CREATE TABLE AS`). Returns the bound info and the query's plan.
pub fn bind_create_table_info(
    scope: &mut BindScope<'_>,
    mut info: CreateInfo,
) -> Result<(BoundCreateTableInfo, Option<LogicalOperator>)> {
    bind_create_schema(scope, &mut info)?;
    let catalog = info.catalog.clone();
    let schema = info.schema.clone();
    // The table depends on its schema first, then on what binding its definition looks
    // up (`CREATE TABLE AS` looks up nothing for it).
    let mut dependencies = DependencySet::default();
    dependencies.add(schema_dependency(&catalog, &schema));
    info.dependencies = dependencies.to_list();
    let CreateInfoKind::Table(table) = &mut info.kind else {
        return Err(Error::internal("expected a table"));
    };
    let mut query_plan = None;
    if let Some(mut query) = table.query.take() {
        // `Bind(*base.query)`: the statement's own query level, so a data-modifying CTE is
        // at the top level.
        let mut child = scope.binder.child()?;
        let bound = bind_node(&mut BindScope::root(&mut child), &mut query.node)?;
        let mut target: Vec<ByteString> = table.columns.columns.iter().map(|c| c.name.clone()).collect();
        if target.len() > bound.types.len() {
            return Err(Error::binder(
                "Target table has more column names than query result.",
            ));
        }
        for name in bound.names.iter().skip(target.len()) {
            target.push(name.clone());
        }
        let mut columns = Vec::with_capacity(target.len());
        let mut names = CaseInsensitiveSet::default();
        for (name, ty) in target.into_iter().zip(&bound.types) {
            push_deduplicated(
                &mut columns,
                &mut names,
                column(name, bind_logical_type(&scope.context, ty)?),
            );
        }
        table.columns.columns = columns;
        query_plan = Some(bound.plan);
    } else {
        let previous = scope.context.start_recording_dependencies();
        let result = bind_table_definition(scope, &catalog, &schema, table, true);
        let recorded = scope.context.stop_recording_dependencies(previous);
        add_recorded_dependencies(&mut info.dependencies, recorded, &catalog, info.temporary);
        result?;
    }
    if !table
        .columns
        .columns
        .iter()
        .any(|c| c.category != TableColumnType::Generated)
    {
        return Err(Error::binder(
            "Creating a table without physical (non-generated) columns is not supported",
        ));
    }
    Ok((
        BoundCreateTableInfo {
            catalog,
            schema,
            info,
        },
        query_plan,
    ))
}

/// `VerifyCompressionType`: every `USING COMPRESSION` must name a codec that can be
/// written with the database's storage version and that supports the column's type.
fn verify_compression_types(
    storage_version: Option<roastedduck_serde::StorageVersion>,
    columns: &[ColumnDefinition],
) -> Result<()> {
    use roastedduck_storage::compression::{
        CompressionAvailability, CompressionType as Storage, compression_type_is_available,
        has_compression_function,
    };
    for column in columns {
        let compression = Storage::from_u8(column.compression_type as u8).unwrap_or(Storage::Auto);
        if column.category == TableColumnType::Generated && compression != Storage::Auto {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Can't set a compression type on generated column {}, generated columns are not stored",
                super::create_trigger::quoted(&column.name)
            )));
        }
        match compression_type_is_available(compression, storage_version) {
            CompressionAvailability::Available => {}
            CompressionAvailability::Deprecated => {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Can't compress using user-provided compression type '{compression}', that type is deprecated \
                     and only has decompress support"
                )));
            }
            CompressionAvailability::NotAvailableYet => {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Can't compress using user-provided compression type '{compression}', that type is not \
                     available yet"
                )));
            }
        }
        if compression == Storage::Auto {
            continue;
        }
        let physical = column.logical_type.physical_type();
        if !has_compression_function(compression, physical) {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Can't compress column \"{}\" with type '{}' (physical: {}) using compression type '{compression}'",
                column.name,
                column.logical_type,
                physical.name()
            )));
        }
    }
    Ok(())
}

/// Binds the column types, generated columns, constraints and defaults of a `CREATE
/// TABLE` without a query.
fn bind_table_definition(
    scope: &mut BindScope<'_>,
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    table: &mut roastedduck_ast::CreateTableInfo,
    bind_defaults: bool,
) -> Result<()> {
    let catalog = catalog.as_ref();
    for column in &mut table.columns.columns {
        if column.logical_type.id() != roastedduck_types::LogicalTypeId::Any {
            column.logical_type =
                bind_logical_type_in_schema(&scope.context, &column.logical_type, catalog, schema)?;
        }
    }
    let storage_version = scope
        .context
        .catalog(catalog)
        .and_then(|catalog| catalog.storage_version());
    verify_compression_types(storage_version, &table.columns.columns)?;
    bind_generated_columns(scope, &table.table, &mut table.columns.columns)?;
    bind_create_table_constraints(
        scope,
        &table.table,
        catalog,
        schema,
        &mut table.columns.columns,
        &mut table.constraints,
    )?;
    if any_constraint_references_generated_column(&table.columns.columns, &table.constraints) {
        return Err(Error::binder(
            "Constraints on generated columns are not supported yet",
        ));
    }
    // `BindNewConstraints` binds the CHECK expressions first.
    let check_columns = generated_check_columns(&table.columns.columns);
    for constraint in &table.constraints {
        if let Constraint::Check(check) = constraint {
            let mut expression = (*check.expression).clone();
            let mut binder = scope.binder.child()?;
            crate::expression_binder::CheckBinder::new(&mut binder, None, &table.table, &check_columns)
                .bind(&mut expression, true)?;
        }
    }
    bind_new_constraints(&table.table, &table.columns.columns, &mut table.constraints)?;
    if !bind_defaults {
        return Ok(());
    }
    // Validate the default values (`BindDefaultValues`); names resolve in the table's
    // catalog and schema.
    let path = (ByteString::from(catalog), schema.clone());
    for column in &table.columns.columns {
        if column.category != TableColumnType::Generated {
            bind_default_value_in(
                scope,
                column.expression.as_deref(),
                &column.logical_type,
                Some(&path),
            )?;
        }
    }
    Ok(())
}

/// Binds the types and constraints of a table that `catalog` only describes, because it is
/// stored somewhere else (`Binder::BindCreateTableInfo` with `AlterBindMode::SKIP_BINDING`).
/// Its defaults stay unbound until something uses them.
pub fn bind_remote_table(
    context: &Arc<crate::ClientContext>,
    catalog: &[u8],
    schema: &SchemaKey,
    table: &mut roastedduck_ast::CreateTableInfo,
) -> Result<()> {
    let mut binder = super::super::Binder::new(Arc::clone(context))?;
    bind_table_definition(&mut BindScope::root(&mut binder), catalog, schema, table, false)
}

/// The dependencies table `name` (of `schema` in `catalog`, defined as `table`) stores
/// after an `ALTER` binds it again (`Binder::BindCreateTableInfo` of the table's
/// `GetInfo()`, whose column types and foreign keys are bound already): its schema, then
/// the entries its generated columns, CHECK constraints and, unless `skip_defaults`
/// (`AlterBindMode::SKIP_BINDING`, an `ALTER` replayed from the WAL), its defaults look up.
/// With `referenced` the tables its foreign keys reference are added last
/// (`SetAlterDependencies`).
#[allow(clippy::too_many_arguments, reason = "the table and how to bind it")]
pub fn rebound_table_dependencies(
    scope: &mut BindScope<'_>,
    catalog: &[u8],
    schema: &roastedduck_ast::SchemaKey,
    name: &[u8],
    table: &TableEntry,
    temporary: bool,
    skip_defaults: bool,
    referenced: bool,
) -> Result<Vec<LogicalDependency>> {
    let mut definition = roastedduck_catalog::checkpoint::table_definition(name, table);
    let mut dependencies = DependencySet::default();
    dependencies.add(schema_dependency(catalog, schema));
    let mut dependencies = dependencies.to_list();
    let previous = scope.context.start_recording_dependencies();
    let result = bind_table_definition(scope, catalog, schema, &mut definition, !skip_defaults);
    let recorded = scope.context.stop_recording_dependencies(previous);
    result?;
    add_recorded_dependencies(&mut dependencies, recorded, catalog, temporary);
    if referenced {
        let mut set = DependencySet::from_list(&dependencies);
        let found = scope.context.catalog(catalog);
        for constraint in &table.constraints {
            let Constraint::ForeignKey(fk) = constraint else {
                continue;
            };
            if fk.fk_type != ForeignKeyType::FkTypeForeignKeyTable {
                continue;
            }
            if let Some(parent) = found.and_then(|found| {
                found.get_entry(&scope.context.transaction, CatalogType::Table, schema, &fk.table)
            }) {
                set.add(LogicalDependency::on_entry(
                    catalog,
                    AstCatalogType::TableEntry,
                    schema.clone(),
                    parent.name().clone(),
                ));
            }
        }
        dependencies = set.to_list();
    }
    Ok(dependencies.set)
}

/// [`rebound_table_dependencies`] with a binder of its own, for the catalog changes that
/// bind a table again outside a statement's binding (the referenced table of a dropped
/// foreign key, `DropForeignKeyConstraint`).
#[allow(clippy::too_many_arguments, reason = "the table and how to bind it")]
pub fn rebind_table_dependencies(
    context: &Arc<crate::context::ClientContext>,
    catalog: &[u8],
    schema: &roastedduck_ast::SchemaKey,
    name: &[u8],
    table: &TableEntry,
    temporary: bool,
    skip_defaults: bool,
    referenced: bool,
) -> Result<Vec<LogicalDependency>> {
    let mut binder = super::super::Binder::new(Arc::clone(context))?;
    let mut scope = BindScope {
        binder: &mut binder,
        outer: None,
    };
    rebound_table_dependencies(
        &mut scope,
        catalog,
        schema,
        name,
        table,
        temporary,
        skip_defaults,
        referenced,
    )
}

/// The names of the columns `expression` references (`ColumnDefinition::
/// GetListOfDependencies`); lambdas are rejected.
fn referenced_columns(
    expression: &roastedduck_ast::ParsedExpression,
    out: &mut Vec<ByteString>,
) -> Result<()> {
    struct Collect<'a>(&'a mut Vec<ByteString>, bool);
    impl roastedduck_ast::visit::VisitorMut for Collect<'_> {
        fn visit_expression(&mut self, expression: &mut roastedduck_ast::ParsedExpression) {
            if let roastedduck_ast::ParsedExpressionKind::Lambda(_) = &expression.kind {
                self.1 = true;
            }
            if let roastedduck_ast::ParsedExpressionKind::ColumnRef(column) = &expression.kind
                && let Some(name) = column.column_names.last()
                && !self.0.iter().any(|seen| seen.eq_ignore_ascii_case(name))
            {
                self.0.push(name.clone());
            }
            roastedduck_ast::visit::walk_expression(self, expression);
        }
    }
    let mut copy = expression.clone();
    let mut collect = Collect(out, false);
    roastedduck_ast::visit::VisitorMut::visit_expression(&mut collect, &mut copy);
    if collect.1 {
        return Err(Error::not_implemented(
            "Lambda functions are currently not supported in generated columns.",
        ));
    }
    Ok(())
}

/// Depth-first visit of the generated columns for their bind order; a column seen again
/// while its dependencies are visited is a cycle.
fn visit_generated(
    column: usize,
    columns: &[ColumnDefinition],
    dependencies: &[Vec<usize>],
    state: &mut [u8],
    order: &mut Vec<usize>,
) -> Result<()> {
    match state[column] {
        2 => return Ok(()),
        1 => {
            return Err(Error::invalid_input(
                "Circular dependency encountered when resolving generated column expressions",
            ));
        }
        _ => {}
    }
    state[column] = 1;
    for &dependency in &dependencies[column] {
        if columns[dependency].category == TableColumnType::Generated {
            visit_generated(dependency, columns, dependencies, state, order)?;
        }
    }
    state[column] = 2;
    order.push(column);
    Ok(())
}

/// `Binder::BindGeneratedColumns`: checks the columns generated expressions reference,
/// rejects circular dependencies, and binds the expressions in dependency order; a
/// generated column without a type takes its expression's type (wrapped in a cast).
fn bind_generated_columns(
    scope: &mut BindScope<'_>,
    table: impl AsRef<[u8]>,
    columns: &mut [ColumnDefinition],
) -> Result<()> {
    let table = table.as_ref();
    let count = columns.len();
    let mut dependencies: Vec<Vec<usize>> = vec![Vec::new(); count];
    for (index, column) in columns.iter().enumerate() {
        if column.category != TableColumnType::Generated {
            continue;
        }
        let Some(expression) = &column.expression else {
            continue;
        };
        let mut names = Vec::new();
        referenced_columns(expression, &mut names)?;
        for name in names {
            let Some(dependency) = columns.iter().position(|c| c.name.eq_ignore_ascii_case(&name)) else {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Column \"{name}\" referenced by generated column does not exist"
                )));
            };
            dependencies[index].push(dependency);
        }
    }
    // Order the generated columns so that every column comes after the generated
    // columns it references (`ColumnDependencyManager::GetBindOrder`).
    let mut state = vec![0u8; count];
    let mut order = Vec::with_capacity(count);
    for index in 0..count {
        if columns[index].category == TableColumnType::Generated {
            visit_generated(index, columns, &dependencies, &mut state, &mut order)?;
        }
    }
    for index in order {
        let check_columns = generated_check_columns(columns);
        let Some(mut expression) = columns[index].expression.as_deref().cloned() else {
            continue;
        };
        let bound = {
            let mut binder = scope.binder.child()?;
            let mut generated_binder =
                crate::expression_binder::CheckBinder::generated(&mut binder, None, table, &check_columns);
            generated_binder.bind(&mut expression, true)?
        };
        if bound.has_subquery() {
            return Err(Error::new_bytes(
                roastedduck_common::ErrorKind::Binder,
                [
                    "Failed to bind generated column '".as_bytes(),
                    columns[index].name.as_bytes(),
                    "' because the expression contains a subquery".as_bytes(),
                ]
                .concat(),
            ));
        }
        let column = &mut columns[index];
        if column.logical_type.id() == roastedduck_types::LogicalTypeId::Any {
            // `ColumnDefinition::ChangeGeneratedExpressionType`.
            column.logical_type = bound.return_type.clone();
            if let Some(expression) = column.expression.take() {
                column.expression = Some(Box::new(roastedduck_ast::ParsedExpression::cast(
                    *expression,
                    &bound.return_type,
                )));
            }
        }
    }
    Ok(())
}

/// The columns of a table being created, as generated expressions see them.
fn generated_check_columns(columns: &[ColumnDefinition]) -> Vec<CheckColumn> {
    let mut physical = 0;
    columns
        .iter()
        .map(|column| {
            let generated = column.category == TableColumnType::Generated;
            let index = if generated {
                None
            } else {
                physical += 1;
                Some(physical - 1)
            };
            CheckColumn {
                name: column.name.clone(),
                logical_type: column.logical_type.clone(),
                physical: index,
                generated: if generated {
                    column.expression.as_deref().cloned()
                } else {
                    None
                },
            }
        })
        .collect()
}

/// `AnyConstraintReferencesGeneratedColumn`.
fn any_constraint_references_generated_column(
    columns: &[ColumnDefinition],
    constraints: &[Constraint],
) -> bool {
    let generated = |name: &[u8]| {
        columns
            .iter()
            .any(|c| c.category == TableColumnType::Generated && c.name.eq_ignore_ascii_case(name))
    };
    let generated_index = |index: u64| {
        usize::try_from(index)
            .ok()
            .and_then(|index| columns.get(index))
            .is_some_and(|c| c.category == TableColumnType::Generated)
    };
    if !columns.iter().any(|c| c.category == TableColumnType::Generated) {
        return false;
    }
    constraints.iter().any(|constraint| match constraint {
        Constraint::Check(check) => {
            let mut names = Vec::new();
            // Lambdas in CHECK constraints are rejected by the CHECK binder instead.
            let _ = referenced_columns(&check.expression, &mut names);
            names.iter().any(|name| generated(name))
        }
        Constraint::NotNull(not_null) => generated_index(not_null.index.0),
        Constraint::Unique(unique) => {
            if unique.index.0 == u64::MAX {
                unique.columns.iter().any(|name| generated(name))
            } else {
                generated_index(unique.index.0)
            }
        }
        Constraint::ForeignKey(fk) => fk.fk_columns.iter().any(|name| generated(name)),
    })
}

/// The physical index of each column of a column list (`None` for generated columns).
fn physical_index(columns: &[ColumnDefinition], logical: usize) -> Option<usize> {
    if columns.get(logical)?.category == TableColumnType::Generated {
        return None;
    }
    Some(
        columns[..logical]
            .iter()
            .filter(|c| c.category != TableColumnType::Generated)
            .count(),
    )
}

/// `Binder::BindNewConstraints`: a PRIMARY KEY makes its columns NOT NULL.
fn bind_new_constraints(
    table: impl AsRef<[u8]>,
    columns: &[ColumnDefinition],
    constraints: &mut Vec<Constraint>,
) -> Result<()> {
    let table = table.as_ref();
    let mut primary_keys: Option<Vec<usize>> = None;
    let mut not_null = Vec::new();
    for constraint in constraints.iter() {
        match constraint {
            Constraint::NotNull(constraint) => not_null.push(constraint.index.0 as usize),
            Constraint::Unique(unique) if unique.is_primary_key => {
                if primary_keys.is_some() {
                    return Err(Error::parser(roastedduck_common::byte_format!(
                        "table \"{table}\" has more than one primary key"
                    )));
                }
                let keys = if unique.index.0 == u64::MAX {
                    let mut keys = Vec::new();
                    for name in &unique.columns {
                        let Some(index) = columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
                        else {
                            return Err(Error::catalog(roastedduck_common::byte_format!(
                                "table \"{table}\" does not have a column named \"{name}\""
                            )));
                        };
                        if columns[index].category == TableColumnType::Generated {
                            return Err(super::table::generated_key_error(
                                unique.is_primary_key,
                                &columns[index].name,
                            ));
                        }
                        if keys.contains(&index) {
                            return Err(Error::parser(roastedduck_common::byte_format!(
                                "column \"{name}\" appears twice in primary key constraint"
                            )));
                        }
                        keys.push(index);
                    }
                    keys
                } else {
                    vec![unique.index.0 as usize]
                };
                primary_keys = Some(keys);
            }
            // `BindForeignKey`, in constraint order with the UNIQUE checks.
            Constraint::ForeignKey(fk) => {
                let duplicate = |names: &[ByteString]| {
                    names
                        .iter()
                        .enumerate()
                        .any(|(i, name)| names[..i].iter().any(|other| other.eq_ignore_ascii_case(name)))
                };
                if duplicate(&fk.pk_columns) {
                    return Err(Error::parser(
                        "duplicate primary key referenced in FOREIGN KEY constraint",
                    ));
                }
                if duplicate(&fk.fk_columns) {
                    return Err(Error::parser("duplicate key specified in FOREIGN KEY constraint"));
                }
            }
            Constraint::Unique(unique) if unique.index.0 == u64::MAX => {
                let mut seen = Vec::new();
                for name in &unique.columns {
                    let Some(index) = columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)) else {
                        return Err(Error::catalog(roastedduck_common::byte_format!(
                            "table \"{table}\" does not have a column named \"{name}\""
                        )));
                    };
                    if seen.contains(&index) {
                        return Err(Error::parser(roastedduck_common::byte_format!(
                            "column \"{name}\" appears twice in primary key constraint"
                        )));
                    }
                    seen.push(index);
                }
            }
            _ => {}
        }
    }
    if let Some(keys) = primary_keys {
        for logical in keys {
            if !not_null.contains(&logical) {
                constraints.push(Constraint::NotNull(NotNullConstraint {
                    index: LogicalIndex(logical as u64),
                }));
            }
        }
    }
    Ok(())
}

/// The key column names of a UNIQUE constraint.
fn unique_names(columns: &[ColumnDefinition], unique: &roastedduck_ast::UniqueConstraint) -> Vec<ByteString> {
    if unique.index.0 == u64::MAX {
        unique.columns.clone()
    } else {
        columns
            .get(unique.index.0 as usize)
            .map(|c| vec![c.name.clone()])
            .unwrap_or_default()
    }
}

/// `FindMatchingPrimaryKeyColumns`.
fn find_matching_primary_key_columns(
    columns: &[ColumnDefinition],
    constraints: &[Constraint],
    fk: &mut ForeignKeyConstraint,
) -> Result<()> {
    let find_primary_key = fk.pk_columns.is_empty();
    let mut found_constraint = false;
    for constraint in constraints {
        let Constraint::Unique(unique) = constraint else {
            continue;
        };
        if find_primary_key && !unique.is_primary_key {
            continue;
        }
        found_constraint = true;
        let pk_names = unique_names(columns, unique);
        if find_primary_key {
            if pk_names.len() != fk.fk_columns.len() {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Failed to create foreign key: number of referencing ({}) and referenced columns ({}) differ",
                    ByteString::join(&fk.fk_columns, ","),
                    ByteString::join(&pk_names, ",")
                )));
            }
            fk.pk_columns = pk_names;
            return Ok(());
        }
        if pk_names.len() != fk.fk_columns.len() {
            continue;
        }
        if fk
            .pk_columns
            .iter()
            .zip(&pk_names)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return Ok(());
        }
    }
    if !found_constraint {
        let search = if find_primary_key {
            "primary key"
        } else {
            "primary key or unique constraint"
        };
        return Err(Error::binder(roastedduck_common::byte_format!(
            "Failed to create foreign key: there is no {search} for referenced table \"{}\"",
            fk.table
        )));
    }
    for name in &fk.pk_columns {
        if !columns.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Failed to create foreign key: referenced table \"{}\" does not have a column named \"{name}\"",
                fk.table
            )));
        }
    }
    Err(Error::binder(roastedduck_common::byte_format!(
        "Failed to create foreign key: referenced table \"{}\" does not have a primary key or unique constraint on the columns {}",
        fk.table,
        ByteString::join(&fk.pk_columns, ",")
    )))
}

/// `FindForeignKeyIndexes`.
fn find_foreign_key_indexes(
    columns: &[ColumnDefinition],
    names: &[ByteString],
) -> Result<Vec<PhysicalIndex>> {
    let mut indexes = Vec::with_capacity(names.len());
    for name in names {
        let Some(logical) = columns.iter().position(|c| c.name.eq_ignore_ascii_case(name)) else {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "column \"{name}\" named in key does not exist"
            )));
        };
        let Some(physical) = physical_index(columns, logical) else {
            return Err(Error::new_bytes(
                roastedduck_common::ErrorKind::Binder,
                [
                    "Failed to create foreign key: referenced column \"".as_bytes(),
                    columns[logical].name.as_bytes(),
                    "\" is a generated column".as_bytes(),
                ]
                .concat(),
            ));
        };
        indexes.push(PhysicalIndex(physical as u64));
    }
    Ok(indexes)
}

fn physical_column(columns: &[ColumnDefinition], physical: usize) -> Option<&ColumnDefinition> {
    columns
        .iter()
        .filter(|c| c.category != TableColumnType::Generated)
        .nth(physical)
}

/// `CheckForeignKeyTypes`.
fn check_foreign_key_types(
    pk_columns: &[ColumnDefinition],
    fk_columns: &[ColumnDefinition],
    fk: &ForeignKeyConstraint,
) -> Result<()> {
    for (pk, fk_key) in fk.pk_keys.iter().zip(&fk.fk_keys) {
        let (Some(pk_col), Some(fk_col)) = (
            physical_column(pk_columns, pk.0 as usize),
            physical_column(fk_columns, fk_key.0 as usize),
        ) else {
            continue;
        };
        if pk_col.logical_type != fk_col.logical_type {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Failed to create foreign key: incompatible types between column \"{}\" (\"{}\") and column \"{}\" (\"{}\")",
                pk_col.name,
                pk_col.logical_type,
                fk_col.name,
                fk_col.logical_type
            )));
        }
    }
    Ok(())
}

/// The column definitions of an existing table entry.
fn entry_column_definitions(table: &TableEntry) -> Vec<ColumnDefinition> {
    table
        .columns
        .iter()
        .map(|c| {
            let mut definition = column(c.name.clone(), c.logical_type.clone());
            if c.generated.is_some() {
                definition.category = TableColumnType::Generated;
            }
            definition
        })
        .collect()
}

/// `BindCreateTableConstraints`: resolves the referenced columns of foreign keys.
fn bind_create_table_constraints(
    scope: &BindScope<'_>,
    table_name: impl AsRef<[u8]>,
    catalog: impl AsRef<[u8]>,
    schema: &SchemaKey,
    columns: &mut [ColumnDefinition],
    constraints: &mut [Constraint],
) -> Result<()> {
    let catalog = catalog.as_ref();
    let table_name = table_name.as_ref();
    let own_constraints = constraints.to_vec();
    for constraint in constraints.iter_mut() {
        let Constraint::ForeignKey(fk) = constraint else {
            continue;
        };
        if fk.fk_type != ForeignKeyType::FkTypeForeignKeyTable {
            continue;
        }
        if !fk.pk_keys.is_empty() && !fk.fk_keys.is_empty() {
            return Ok(());
        }
        fk.fk_keys = find_foreign_key_indexes(columns, &fk.fk_columns)?;
        // The referenced table is resolved in the catalog and schema of the table being
        // created, not through the search path: its qualification, when it has one, is
        // resolved by `ResolveCatalog` (without a default catalog), and the parts it leaves
        // out are the new table's (`bind_create_table.cpp:566-603`).
        let reference = if !fk.referenced_table.path.is_empty() {
            fk.referenced_table.clone()
        } else if fk.schema.is_empty() || fk.schema.eq_ignore_ascii_case(schema.leaf()) {
            roastedduck_ast::QualifiedName::new(fk.table.clone())
        } else {
            roastedduck_ast::QualifiedName::from_parts("", &SchemaKey::new(&fk.schema), fk.table.clone())
        };
        let qualification = &reference.path[..reference.path.len().saturating_sub(1)];
        let (reference_catalog, reference_path): (ByteString, &[ByteString]) = match qualification {
            [] => (ByteString::new(), &[]),
            [only] => {
                let (resolved, _) = scope.context.bind_schema_or_catalog(b"", &SchemaKey::new(only))?;
                if resolved.is_empty() {
                    (ByteString::new(), qualification)
                } else {
                    (resolved, &[])
                }
            }
            [first, rest @ ..] if scope.context.is_database(first) => (first.clone(), rest),
            _ => (ByteString::new(), qualification),
        };
        let fk_catalog = if reference_catalog.is_empty() {
            ByteString::from(catalog)
        } else {
            reference_catalog
        };
        let fk_schema = if reference_path.is_empty() {
            schema.clone()
        } else {
            SchemaKey::from_path(reference_path)
        };
        // The self-reference.
        if fk_catalog.eq_ignore_ascii_case(catalog)
            && fk_schema.eq_ignore_ascii_case(schema)
            && fk.table.eq_ignore_ascii_case(table_name)
        {
            fk.fk_type = ForeignKeyType::FkTypeSelfReferenceTable;
            fk.referenced_table =
                roastedduck_ast::QualifiedName::from_qualification(schema.path(), fk.table.clone());
            find_matching_primary_key_columns(columns, &own_constraints, fk)?;
            fk.pk_keys = find_foreign_key_indexes(columns, &fk.pk_columns)?;
            check_foreign_key_types(columns, columns, fk)?;
            continue;
        }
        let found = scope
            .context
            .get_entry(&fk_catalog, &fk_schema, CatalogType::Table, &fk.table, false)?
            .ok_or_else(|| Error::internal("foreign key table lookup"))?;
        let EntryKind::Table(pk_table) = &found.entry.kind else {
            return Err(Error::binder("cannot reference a VIEW with a FOREIGN KEY"));
        };
        fk.schema = found.schema.leaf();
        if !found.schema.eq_ignore_ascii_case(schema) || !found.catalog.eq_ignore_ascii_case(catalog) {
            return Err(Error::binder(
                "Creating foreign keys across different schemas or catalogs is not supported",
            ));
        }
        fk.referenced_table =
            roastedduck_ast::QualifiedName::from_qualification(schema.path(), fk.table.clone());
        let pk_columns = entry_column_definitions(pk_table);
        find_matching_primary_key_columns(&pk_columns, &pk_table.constraints, fk)?;
        fk.pk_keys = find_foreign_key_indexes(&pk_columns, &fk.pk_columns)?;
        check_foreign_key_types(&pk_columns, columns, fk)?;
        if let Some(storage) = &pk_table.storage {
            let keys: Vec<usize> = fk.pk_keys.iter().map(|k| k.0 as usize).collect();
            if storage
                .indexes()
                .find_foreign_key_index(
                    &keys,
                    roastedduck_storage::index::table_index_list::ForeignKeyType::PrimaryKeyTable,
                )
                .is_none()
            {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Failed to create foreign key on {}({}): no UNIQUE or PRIMARY KEY constraint present on these columns",
                    found.entry.name(),
                    ByteString::join(&fk.pk_columns, ",")
                )));
            }
        }
    }
    Ok(())
}

/// `DROP ...` (DuckDB's `Binder::Bind(DropStatement &)`).
pub fn bind_drop(scope: &mut BindScope<'_>, drop: &mut DropInfo) -> Result<BoundStatement> {
    scope.with_properties(|properties| properties.return_type = StatementReturnType::Nothing);
    if drop.catalog_type == AstCatalogType::SecretEntry {
        // `DROP SECRET` is executed by the secret manager (`PhysicalDrop`).
        return Ok(BoundStatement::new(
            LogicalOperator::new(LogicalKind::Drop(Box::new(drop.clone()))),
            vec!["Success".into()],
            vec![LogicalType::BOOLEAN],
        ));
    }
    if drop.catalog_type == AstCatalogType::TriggerEntry {
        super::create_trigger::bind_drop_trigger(scope, drop)?;
        return Ok(BoundStatement::new(
            LogicalOperator::new(LogicalKind::Drop(Box::new(drop.clone()))),
            vec!["Success".into()],
            vec![LogicalType::BOOLEAN],
        ));
    }
    let ty = match drop.catalog_type {
        AstCatalogType::SchemaEntry => None,
        AstCatalogType::TableEntry => Some(CatalogType::Table),
        AstCatalogType::ViewEntry => Some(CatalogType::View),
        AstCatalogType::SequenceEntry => Some(CatalogType::Sequence),
        AstCatalogType::MacroEntry => Some(CatalogType::Macro),
        AstCatalogType::TableMacroEntry => Some(CatalogType::TableMacro),
        AstCatalogType::IndexEntry => Some(CatalogType::Index),
        AstCatalogType::TypeEntry => Some(CatalogType::Type),
        other => {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Unknown catalog type for drop statement: '{}'",
                other.name()
            )));
        }
    };
    if let Some(ty) = ty {
        let (catalog, schema) = bind_schema_or_catalog(scope, &drop.catalog, &drop.schema)?;
        let if_exists = drop.if_not_found == OnEntryNotFound::ReturnNull;
        let mut found = scope.context.get_entry(&catalog, &schema, ty, &drop.name, true)?;
        if found.is_none() && ty == CatalogType::Macro {
            // `DROP MACRO` also drops table macros.
            found = scope
                .context
                .get_entry(&catalog, &schema, CatalogType::TableMacro, &drop.name, true)?;
            if found.is_some() {
                drop.catalog_type = AstCatalogType::TableMacroEntry;
            }
        }
        if found.is_none() && !if_exists {
            found = scope
                .context
                .get_entry(&catalog, &schema, ty, &drop.name, false)?;
        }
        if let Some(found) = found {
            if found.entry.internal {
                return Err(Error::catalog(roastedduck_common::byte_format!(
                    "Cannot drop internal catalog entry \"{}\"!",
                    found.entry.name()
                )));
            }
            drop.catalog = found.catalog;
            drop.schema = found.schema;
        } else {
            // Not found (`IF EXISTS`): the names stay as written.
            drop.catalog = catalog;
            drop.schema = schema;
        }
    } else {
        bind_drop_schema(scope, drop)?;
    }
    let plan = LogicalOperator::new(LogicalKind::Drop(Box::new(drop.clone())));
    Ok(BoundStatement::new(
        plan,
        vec!["Success".into()],
        vec![LogicalType::BOOLEAN],
    ))
}

/// The dotted name of `DROP SCHEMA` (`Binder::Bind(DropStatement &)`: `ResolveCatalog`, then
/// `Catalog::DropEntry` walking the schema path). A lone qualifier is the catalog when it
/// names an attached database rather than a schema (`BindSchemaOrCatalog`, ambiguous when it
/// names both); of several, the first is when it names a database. Otherwise the path starts
/// in the catalog holding its first schema (the default catalog for an unqualified name),
/// and the parts before the dropped schema are its parents. `drop.schema` becomes the key of
/// the parent (empty for a top-level schema) and `drop.name` the dropped schema's own name;
/// the drop reports the first schema of the path that is missing.
fn bind_drop_schema(scope: &BindScope<'_>, drop: &mut DropInfo) -> Result<()> {
    // The whole path: a deep one is kept in `qualified_name`, a flat one in its parts.
    let mut path: Vec<ByteString> = if drop.qualified_name.path.is_empty() {
        std::iter::once(drop.catalog.clone())
            .chain(drop.schema.path())
            .chain(std::iter::once(drop.name.clone()))
            .filter(|part| !part.is_empty())
            .collect()
    } else {
        std::mem::take(&mut drop.qualified_name.path)
    };
    if path.is_empty() {
        return Err(Error::internal("DROP SCHEMA without a name"));
    }
    // `ResolveCatalog`: a lone qualifier is the catalog when it names a database (`temp`
    // and `system` included) and the schemas it could also name do not exist, which is
    // ambiguous otherwise (`BindSchemaOrCatalog`); of several, the first is the catalog
    // when it names a database.
    let leading_is_catalog = match path.len() {
        1 => false,
        2 => !scope
            .context
            .bind_schema_or_catalog(b"", &SchemaKey::new(&path[0]))?
            .0
            .is_empty(),
        _ => scope.context.is_database(&path[0]),
    };
    drop.catalog = if leading_is_catalog {
        path.remove(0)
    } else if path.len() > 1 {
        scope.context.catalog_of_schema(&path[0])
    } else {
        scope.context.default_catalog()
    };
    // The dropped schema by its own name in its parent (the empty key: the catalog).
    drop.name = path
        .pop()
        .ok_or_else(|| Error::internal("DROP SCHEMA without a name"))?;
    drop.schema = SchemaKey::from_path(&path);
    Ok(())
}

/// Whether the logical type is fully bound.
#[allow(dead_code, reason = "kept for parity with DuckDB's debug check")]
fn is_bound(ty: &LogicalType) -> bool {
    ty.id() != LogicalTypeId::Unbound
}

/// The table entry of a found catalog entry, for DML on it.
#[allow(dead_code, reason = "shared helper")]
pub fn table_entry(entry: &roastedduck_catalog::CatalogEntry) -> Result<&TableEntry> {
    table_of(entry)
}

#[cfg(test)]
mod deduplicated_column_tests {
    use super::*;

    #[test]
    fn ctas_names_keep_existing_suffix_and_ascii_case_rules() {
        let mut columns = Vec::new();
        let mut names = CaseInsensitiveSet::default();
        for name in ["x", "X", "x_1", "x", "X_2"] {
            push_deduplicated(&mut columns, &mut names, column(name, LogicalType::INTEGER));
        }
        let actual: Vec<_> = columns.iter().map(|column| column.name.as_bytes()).collect();
        assert_eq!(actual, [b"x".as_slice(), b"X_1", b"x_1_1", b"x_2", b"X_2_1"]);
    }
}
