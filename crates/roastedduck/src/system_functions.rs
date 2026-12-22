//! Catalog table functions (DuckDB's `function/table/system`): `duckdb_databases()`,
//! `duckdb_schemas()`, `duckdb_tables()`, `duckdb_views()`, `duckdb_indexes()`,
//! `duckdb_sequences()` and `duckdb_columns()`, plus `current_database()` and
//! `current_schema()`. Their rows are collected from the binder's client context when the
//! call is bound.

#![allow(
    clippy::unnecessary_wraps,
    reason = "the row builders share one fallible signature"
)]

use std::any::Any;
use std::sync::Arc;

use roastedduck_ast::{
    ColumnDefinition, ColumnList, CreateInfo, CreateInfoKind, CreateTableInfo,
    LogicalDependencyList, OnCreateConflict, TableColumnType,
};
use roastedduck_catalog::{Catalog, CatalogEntry, EntryKind, SchemaEntry, TableEntry};
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_common::profiling::LiveValue;
use roastedduck_function::cast::ValueCast;
use roastedduck_function::{
    FunctionData, FunctionState, PragmaFunction, PragmaFunctionSet, ScalarFunction, ScalarFunctionSet,
    Stability, TableFunction, TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet,
};
use roastedduck_planner::{ClientContext, bind_view};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

/// The output columns of a catalog function: names and types.
pub(crate) type Columns = &'static [(&'static str, fn() -> LogicalType)];

/// The rows of a call, computed at bind time.
#[derive(Debug)]
struct Rows {
    types: Vec<LogicalType>,
    rows: Vec<Vec<Value>>,
}

impl FunctionData for Rows {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The binder's client context of a table function call.
fn client_context<'a>(input: &TableFunctionBindInput<'a>) -> Result<&'a ClientContext> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("catalog function bound without a client context"))
}

/// A table function without arguments whose `columns` are filled by `rows`.
fn rows_function(
    name: &'static str,
    columns: Columns,
    rows: fn(&ClientContext) -> Result<Vec<Vec<Value>>>,
) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(name);
    set.add(
        TableFunction::new(name, Vec::new())
            .with_bind(move |input| {
                let context = client_context(input)?;
                let types: Vec<LogicalType> = columns.iter().map(|(_, ty)| ty()).collect();
                let rows = rows(context)?;
                Ok(TableFunctionBindOutput {
                    return_types: types.clone(),
                    names: columns.iter().map(|(name, _)| (*name).into()).collect(),
                    bind_data: Some(Arc::new(Rows { types, rows })),
                })
            })
            .with_scan(rows_scan),
    );
    set
}

/// The rows of a call that DuckDB computes when its scan starts (an `Init` callback): they are
/// computed at bind time, but an error computing them is the scan's, raised once the statement
/// bound (so a binder error comes first, and the error has no query location).
#[derive(Debug)]
struct InitRows {
    rows: Rows,
    error: Option<Error>,
}

impl FunctionData for InitRows {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A table function without arguments whose `columns` are filled by `rows` when the scan
/// starts ([`InitRows`]).
pub(crate) fn init_rows_function(
    name: &'static str,
    columns: Columns,
    rows: impl Fn(&ClientContext) -> Result<Vec<Vec<Value>>> + Send + Sync + 'static,
) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(name);
    set.add(
        TableFunction::new(name, Vec::new())
            .with_bind(move |input| {
                let context = client_context(input)?;
                let types: Vec<LogicalType> = columns.iter().map(|(_, ty)| ty()).collect();
                let (rows, error) = match rows(context) {
                    Ok(rows) => (rows, None),
                    Err(error) => (Vec::new(), Some(error)),
                };
                Ok(TableFunctionBindOutput {
                    return_types: types.clone(),
                    names: columns.iter().map(|(name, _)| (*name).into()).collect(),
                    bind_data: Some(Arc::new(InitRows {
                        rows: Rows { types, rows },
                        error,
                    })),
                })
            })
            .with_scan(|bind_data, column_ids, state, chunk| {
                let data = bind_data
                    .and_then(|data| data.as_any().downcast_ref::<InitRows>())
                    .ok_or_else(|| Error::internal("catalog function without rows"))?;
                if let Some(error) = &data.error {
                    return Err(error.clone());
                }
                rows_scan(Some(&data.rows), column_ids, state, chunk)
            }),
    );
    set
}

/// The scan of a function whose rows are computed at bind time ([`Rows`]).
fn rows_scan(
    bind_data: Option<&dyn roastedduck_function::FunctionData>,
    _: &[u64],
    state: &mut roastedduck_function::TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<Rows>())
        .ok_or_else(|| Error::internal("catalog function without rows"))?;
    let start = usize::try_from(state.position)
        .unwrap_or(usize::MAX)
        .min(data.rows.len());
    let end = (start + STANDARD_VECTOR_SIZE).min(data.rows.len());
    let mut columns: Vec<Vector> = data
        .types
        .iter()
        .map(|ty| Vector::flat(ty.clone(), (end - start).max(1)))
        .collect();
    for (row_index, row) in data.rows[start..end].iter().enumerate() {
        for (column, value) in columns.iter_mut().zip(row) {
            column.set_value(row_index, value)?;
        }
    }
    *chunk = DataChunk::new(columns, end - start);
    state.position = end as u64;
    state.progress = Some((state.position, data.rows.len() as u64));
    Ok(end < data.rows.len())
}

fn varchar() -> LogicalType {
    LogicalType::VARCHAR
}
fn bigint() -> LogicalType {
    LogicalType::BIGINT
}
fn integer() -> LogicalType {
    LogicalType::INTEGER
}
fn boolean() -> LogicalType {
    LogicalType::BOOLEAN
}
fn string_map() -> LogicalType {
    LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR)
}

fn text(value: impl Into<ByteString>) -> Result<Value> {
    let bytes = value.into();
    Value::try_varchar(&bytes)
}

/// NULL for an empty text.
fn optional_text(value: &[u8]) -> Result<Value> {
    if value.is_empty() {
        Ok(null_text())
    } else {
        text(value)
    }
}

fn null_text() -> Value {
    Value::null(LogicalType::VARCHAR)
}

/// A `comment` column value: NULL without a comment.
fn comment_text(comment: &Value) -> Result<Value> {
    if comment.is_null() {
        return Ok(null_text());
    }
    if comment.logical_type().id() == LogicalTypeId::Varchar {
        return Ok(comment.clone());
    }
    text(comment.to_varchar_bytes()?)
}

fn oid(value: u64) -> Value {
    Value::bigint(i64::try_from(value).unwrap_or(i64::MAX))
}

fn count(value: usize) -> Value {
    Value::bigint(i64::try_from(value).unwrap_or(i64::MAX))
}

fn empty_map() -> Value {
    Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, Vec::new())
}

/// A `MAP(VARCHAR, VARCHAR)` of `entries`.
fn text_map<K: AsRef<[u8]>, V: AsRef<[u8]>>(entries: &[(K, V)]) -> Result<Value> {
    let mut values = Vec::with_capacity(entries.len());
    for (key, value) in entries {
        values.push((text(key.as_ref())?, text(value.as_ref())?));
    }
    Ok(Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, values))
}

/// The visible catalogs, sorted by name, without hidden ones.
fn visible_catalogs(context: &ClientContext) -> Vec<&Arc<Catalog>> {
    let mut catalogs: Vec<&Arc<Catalog>> = context
        .catalogs
        .iter()
        .filter(|catalog| !catalog.attach_info().is_some_and(|info| info.hidden))
        .collect();
    catalogs.sort_by_key(|catalog| catalog.name().to_ascii_lowercase());
    catalogs
}

/// Every `(catalog, schema key, schema entry)` visible to the transaction: each schema
/// followed by the schemas nested in it (`Catalog::ScanSchemas`). The key names the schema
/// to the catalog; the entry's name is the schema's own (the `schema_name` columns).
/// A schema of [`schemas`]: its catalog, its schema key and its entry.
type SchemaRow<'a> = (&'a Arc<Catalog>, roastedduck_ast::SchemaKey, Arc<CatalogEntry>);

fn schemas(context: &ClientContext) -> Result<Vec<SchemaRow<'_>>> {
    let mut result = Vec::new();
    for catalog in visible_catalogs(context) {
        for (key, schema) in catalog.scan_schemas(&context.function_client, &context.transaction)? {
            result.push((catalog, key, schema));
        }
    }
    Ok(result)
}

fn schema_contents(schema: &CatalogEntry) -> Option<&SchemaEntry> {
    match &schema.kind {
        EntryKind::Schema(contents) => Some(contents),
        _ => None,
    }
}

const DATABASE_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("path", varchar),
    ("comment", varchar),
    ("tags", string_map),
    ("internal", boolean),
    ("type", varchar),
    ("readonly", boolean),
    ("encrypted", boolean),
    ("cipher", varchar),
    ("options", string_map),
];

/// `duckdb_databases()`.
fn database_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows: Vec<(ByteString, Vec<Value>)> = Vec::new();
    for catalog in visible_catalogs(context) {
        let info = catalog.attach_info();
        let internal = info.is_none();
        let path = info
            .filter(|info| !info.path.is_empty() || catalog.backend().is_some())
            .map_or_else(|| Ok(null_text()), |info| text(info.path.clone()))?;
        rows.push((
            catalog.name().to_ascii_lowercase().into(),
            vec![
                text(&*catalog.name())?,
                oid(catalog.oid()),
                path,
                null_text(),
                info.map_or_else(|| Ok(empty_map()), |info| text_map(&info.tags))?,
                Value::boolean(internal),
                text(catalog.catalog_type())?,
                Value::boolean(info.is_some_and(|info| info.read_only)),
                Value::boolean(info.is_some_and(|info| info.cipher.is_some())),
                info.and_then(|info| info.cipher.as_ref())
                    .map_or_else(|| Ok(null_text()), |cipher| text(cipher.clone()))?,
                info.map_or_else(|| Ok(empty_map()), |info| text_map(&info.options))?,
            ],
        ));
    }
    // `DatabaseManager::GetDatabases`: the attached databases, then `system` and `temp`.
    let rank = |name: &[u8]| match name {
        b"system" => 1,
        b"temp" => 2,
        _ => 0,
    };
    rows.sort_by(|a, b| (rank(&a.0), &a.0).cmp(&(rank(&b.0), &b.0)));
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

const SCHEMA_COLUMNS: Columns = &[
    ("oid", bigint),
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("comment", varchar),
    ("tags", string_map),
    ("internal", boolean),
    ("sql", varchar),
    ("parent_schema", varchar),
    ("parent_schema_oid", bigint),
];

/// `duckdb_schemas()`.
fn schema_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows: Vec<(ByteString, ByteString, Vec<Value>)> = Vec::new();
    for (catalog, schema_key, schema) in schemas(context)? {
        let catalog_name = catalog.name();
        // A nested schema names its parent (`GetParentSchema`).
        let parent = schema_key
            .parent()
            .and_then(|parent| catalog.schema(&context.transaction, &parent));
        rows.push((
            catalog_name.to_ascii_lowercase().into(),
            schema.name().to_ascii_lowercase(),
            vec![
                oid(schema.oid),
                text(&*catalog_name)?,
                oid(catalog.oid()),
                text(schema.name())?,
                null_text(),
                empty_map(),
                Value::boolean(schema.internal),
                null_text(),
                parent
                    .as_ref()
                    .map_or_else(|| Ok(null_text()), |parent| text(parent.name()))?,
                parent
                    .as_ref()
                    .map_or_else(|| Value::null(LogicalType::BIGINT), |parent| oid(parent.oid)),
            ],
        ));
    }
    rows.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    Ok(rows.into_iter().map(|(_, _, row)| row).collect())
}

/// The `CreateInfo` of a table entry (`TableCatalogEntry::GetInfo`).
fn table_create_info(
    catalog: impl AsRef<[u8]>,
    schema: &roastedduck_ast::SchemaKey,
    entry: &CatalogEntry,
    table: &TableEntry,
) -> CreateInfo {
    let columns = table
        .columns
        .iter()
        .map(|column| {
            let (expression, category) = match (&column.generated, &column.default_value) {
                (Some(generated), _) => (Some(Box::new(generated.clone())), TableColumnType::Generated),
                (None, default) => (default.clone().map(Box::new), TableColumnType::Standard),
            };
            ColumnDefinition {
                name: column.name.clone(),
                logical_type: column.logical_type.clone(),
                expression,
                category,
                compression_type: column.compression_type,
                comment: column.comment.clone(),
                tags: roastedduck_common::CaseInsensitiveMap::default(),
            }
        })
        .collect();
    base_info(
        catalog,
        schema,
        entry.temporary,
        CreateInfoKind::Table(Box::new(CreateTableInfo {
            table: entry.name().to_owned(),
            columns: ColumnList { columns },
            constraints: table.constraints.clone(),
            query: None,
            partition_keys: Vec::new(),
            sort_keys: Vec::new(),
            options: CaseInsensitiveMap::default(),
        })),
    )
}

fn base_info(
    catalog: impl AsRef<[u8]>,
    schema: &roastedduck_ast::SchemaKey,
    temporary: bool,
    kind: CreateInfoKind,
) -> CreateInfo {
    CreateInfo {
        catalog: catalog.as_ref().into(),
        schema: schema.clone(),
        temporary,
        internal: false,
        on_conflict: OnCreateConflict::ErrorOnConflict,
        sql: String::new().into(),
        comment: Value::default(),
        tags: CaseInsensitiveMap::default(),
        dependencies: LogicalDependencyList::default(),
        kind,
        extension_name: roastedduck_common::ByteString::new(),
    }
}

const TABLE_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("table_name", varchar),
    ("table_oid", bigint),
    ("comment", varchar),
    ("tags", string_map),
    ("internal", boolean),
    ("temporary", boolean),
    ("has_primary_key", boolean),
    ("estimated_size", bigint),
    ("column_count", bigint),
    ("index_count", bigint),
    ("check_constraint_count", bigint),
    ("sql", varchar),
];

/// `duckdb_tables()`.
fn table_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for (catalog, schema_key, schema) in schemas(context)? {
        for entry in catalog.scan_entries(
            &context.function_client,
            &context.transaction,
            roastedduck_catalog::CatalogType::Table,
            &schema_key,
        )? {
            let EntryKind::Table(table) = &entry.kind else {
                continue;
            };
            let has_primary_key = table
                .constraints
                .iter()
                .any(|constraint| matches!(constraint, roastedduck_ast::Constraint::Unique(unique) if unique.is_primary_key));
            let (estimated_size, index_count) = table.storage.as_ref().map_or((0, 0), |storage| {
                (storage.total_rows(), storage.info().indexes().len())
            });
            let checks = table
                .constraints
                .iter()
                .filter(|constraint| matches!(constraint, roastedduck_ast::Constraint::Check(_)))
                .count();
            // The entry's `CreateInfo` copies its trees, which are rendered and dropped: on
            // the stack that takes.
            let row = roastedduck_common::stack::grow_to(entry.stack_size(), || -> Result<Vec<Value>> {
                let info = table_create_info("", &schema_key, &entry, table);
                Ok(vec![
                    text(&*catalog.name())?,
                    oid(catalog.oid()),
                    text(schema.name())?,
                    oid(schema.oid),
                    text(entry.name())?,
                    oid(entry.oid),
                    comment_text(&entry.comment)?,
                    empty_map(),
                    Value::boolean(entry.internal),
                    Value::boolean(entry.temporary),
                    Value::boolean(has_primary_key),
                    Value::bigint(i64::try_from(estimated_size).unwrap_or(i64::MAX)),
                    count(table.columns.len()),
                    count(index_count),
                    count(checks),
                    info.to_sql().map_or_else(|| Ok(null_text()), text)?,
                ])
            })?;
            rows.push(row);
        }
    }
    Ok(rows)
}

const VIEW_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("view_name", varchar),
    ("view_oid", bigint),
    ("comment", varchar),
    ("tags", string_map),
    ("internal", boolean),
    ("temporary", boolean),
    ("column_count", bigint),
    ("sql", varchar),
    ("is_bound", boolean),
];

/// `duckdb_views()`.
fn view_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for (catalog, schema_key, schema) in schemas(context)? {
        for entry in catalog.scan_entries(
            &context.function_client,
            &context.transaction,
            roastedduck_catalog::CatalogType::Table,
            &schema_key,
        )? {
            let EntryKind::View(view) = &entry.kind else {
                continue;
            };
            let columns = view.columns.get();
            // The entry's `CreateInfo` copies its trees, which are rendered and dropped: on
            // the stack that takes.
            let row = roastedduck_common::stack::grow_to(entry.stack_size(), || -> Result<Vec<Value>> {
                let info = base_info(
                    "",
                    &schema_key,
                    entry.temporary,
                    CreateInfoKind::View(Box::new(view.create_info(entry.name().to_owned()))),
                );
                Ok(vec![
                    text(&*catalog.name())?,
                    oid(catalog.oid()),
                    text(schema.name())?,
                    oid(schema.oid),
                    text(entry.name())?,
                    oid(entry.oid),
                    comment_text(&entry.comment)?,
                    empty_map(),
                    Value::boolean(entry.internal),
                    Value::boolean(entry.temporary),
                    columns
                        .as_ref()
                        .map_or_else(|| Value::null(LogicalType::BIGINT), |columns| count(columns.types.len())),
                    // `ViewCatalogEntry::ToSQL`: empty for a view stored without its statement
                    if view.sql.is_empty() {
                        text("")?
                    } else {
                        info.to_sql().map_or_else(|| Ok(null_text()), text)?
                    },
                    Value::boolean(columns.is_some()),
                ])
            })?;
            rows.push(row);
        }
    }
    Ok(rows)
}

const TRIGGER_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("trigger_name", varchar),
    ("trigger_oid", bigint),
    ("table_name", varchar),
    ("action_timing", varchar),
    ("event_manipulation", varchar),
    ("columns", varchar_list),
    ("for_each", varchar),
    ("comment", varchar),
    ("tags", string_map),
    ("temporary", boolean),
    ("sql", varchar),
];

/// `duckdb_triggers()` (`duckdb_triggers.cpp`): the triggers of every table, table by
/// table.
fn trigger_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for (catalog, schema_key, schema) in schemas(context)? {
        for table in catalog.scan_entries(
            &context.function_client,
            &context.transaction,
            roastedduck_catalog::CatalogType::Table,
            &schema_key,
        )? {
            if !matches!(table.kind, EntryKind::Table(_)) {
                continue;
            }
            for entry in catalog.table_triggers(&context.transaction, &schema_key, table.name()) {
                let EntryKind::Trigger(trigger) = &entry.kind else {
                    continue;
                };
                let row = roastedduck_common::stack::grow_to(entry.stack_size(), || -> Result<Vec<Value>> {
                    Ok(vec![
                        text(&*catalog.name())?,
                        oid(catalog.oid()),
                        text(schema.name())?,
                        oid(schema.oid),
                        text(entry.name())?,
                        oid(entry.oid),
                        text(entry.trigger_table().cloned().unwrap_or_default())?,
                        text(trigger.timing.name())?,
                        text(trigger.event_type.name())?,
                        Value::list(
                            LogicalType::VARCHAR,
                            trigger
                                .columns
                                .iter()
                                .map(|column| Value::try_varchar(column))
                                .collect::<Result<_>>()?,
                        ),
                        text(trigger.for_each.name())?,
                        comment_text(&entry.comment)?,
                        empty_map(),
                        Value::boolean(entry.temporary),
                        text(roastedduck_ast::trigger_entry_sql(entry.name(), trigger))?,
                    ])
                })?;
                rows.push(row);
            }
        }
    }
    Ok(rows)
}

const INDEX_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("index_name", varchar),
    ("index_oid", bigint),
    ("table_name", varchar),
    ("table_oid", bigint),
    ("comment", varchar),
    ("tags", string_map),
    ("is_unique", boolean),
    ("is_primary", boolean),
    ("expressions", varchar),
    ("sql", varchar),
];

/// `duckdb_indexes()`.
fn index_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for (catalog, schema_key, schema) in schemas(context)? {
        for entry in catalog.scan_entries(
            &context.function_client,
            &context.transaction,
            roastedduck_catalog::CatalogType::Index,
            &schema_key,
        )? {
            let EntryKind::Index(index) = &entry.kind else {
                continue;
            };
            let table_oid = catalog
                .lookup_entry(
                    &context.function_client,
                    &context.transaction,
                    roastedduck_catalog::CatalogType::Table,
                    &schema_key,
                    &index.info.table,
                )?
                .map_or_else(|| Value::null(LogicalType::BIGINT), |table| oid(table.oid));
            let constraint = index.info.constraint_type;
            let expressions = roastedduck_ast::index_expressions_to_sql(&index.info);
            // The entry's `CreateInfo` copies its trees, which are rendered and dropped: on
            // the stack that takes.
            let row = roastedduck_common::stack::grow_to(entry.stack_size(), || -> Result<Vec<Value>> {
                let info = base_info(
                    "",
                    &index.schema,
                    entry.temporary,
                    CreateInfoKind::Index(Box::new(index.info.clone())),
                );
                Ok(vec![
                    text(&*catalog.name())?,
                    oid(catalog.oid()),
                    text(schema.name())?,
                    oid(schema.oid),
                    text(entry.name())?,
                    oid(entry.oid),
                    text(index.info.table.clone())?,
                    table_oid,
                    comment_text(&entry.comment)?,
                    empty_map(),
                    Value::boolean(matches!(
                        constraint,
                        roastedduck_ast::IndexConstraintType::Unique
                            | roastedduck_ast::IndexConstraintType::Primary
                    )),
                    Value::boolean(constraint == roastedduck_ast::IndexConstraintType::Primary),
                    // `GetIndexExpressions(index).ToString()`: the VARCHAR list's text.
                    text(
                        Value::list(
                            LogicalType::VARCHAR,
                            expressions
                                .iter()
                                .map(|expression| Value::try_varchar(expression))
                                .collect::<Result<_>>()?,
                        )
                        .to_varchar()?,
                    )?,
                    info.to_sql().map_or_else(|| Ok(null_text()), text)?,
                ])
            })?;
            rows.push(row);
        }
    }
    Ok(rows)
}

const SEQUENCE_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("sequence_name", varchar),
    ("sequence_oid", bigint),
    ("comment", varchar),
    ("tags", string_map),
    ("temporary", boolean),
    ("start_value", bigint),
    ("min_value", bigint),
    ("max_value", bigint),
    ("increment_by", bigint),
    ("cycle", boolean),
    ("last_value", bigint),
    ("sql", varchar),
];

/// `duckdb_sequences()`.
fn sequence_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for (catalog, schema_key, schema) in schemas(context)? {
        for entry in catalog.scan_entries(
            &context.function_client,
            &context.transaction,
            roastedduck_catalog::CatalogType::Sequence,
            &schema_key,
        )? {
            let EntryKind::Sequence(sequence) = &entry.kind else {
                continue;
            };
            let data = sequence.data();
            let sql = roastedduck_ast::sequence_to_sql(&roastedduck_ast::CreateSequenceInfo {
                name: entry.name().to_owned(),
                usage_count: data.usage_count,
                increment: data.increment,
                min_value: data.min_value,
                max_value: data.max_value,
                start_value: data.counter,
                cycle: data.cycle,
                last_value: None,
            });
            rows.push(vec![
                text(&*catalog.name())?,
                oid(catalog.oid()),
                text(schema.name())?,
                oid(schema.oid),
                text(entry.name())?,
                oid(entry.oid),
                comment_text(&entry.comment)?,
                empty_map(),
                Value::boolean(entry.temporary),
                Value::bigint(data.start_value),
                Value::bigint(data.min_value),
                Value::bigint(data.max_value),
                Value::bigint(data.increment),
                Value::boolean(data.cycle),
                match data.last_value {
                    Some(last_value) if data.usage_count > 0 => Value::bigint(last_value),
                    _ => Value::null(LogicalType::BIGINT),
                },
                text(sql)?,
            ]);
        }
    }
    Ok(rows)
}

const COLUMN_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("table_name", varchar),
    ("table_oid", bigint),
    ("column_name", varchar),
    ("column_index", integer),
    ("comment", varchar),
    ("internal", boolean),
    ("column_default", varchar),
    ("is_nullable", boolean),
    ("data_type", varchar),
    ("data_type_id", bigint),
    ("character_maximum_length", integer),
    ("numeric_precision", integer),
    ("numeric_precision_radix", integer),
    ("numeric_scale", integer),
    ("tags", string_map),
    ("is_generated", boolean),
    ("generation_expression", varchar),
];

/// `numeric_precision`, `numeric_precision_radix` and `numeric_scale` of a type.
fn numeric_properties(ty: &LogicalType) -> [Value; 3] {
    let binary = |bits: i32| [Value::integer(bits), Value::integer(2), Value::integer(0)];
    match ty.id() {
        LogicalTypeId::Decimal => {
            let (width, scale) = ty.decimal_properties().unwrap_or((18, 3));
            [
                Value::integer(i32::from(width)),
                Value::integer(10),
                Value::integer(i32::from(scale)),
            ]
        }
        LogicalTypeId::HugeInt => binary(128),
        LogicalTypeId::BigInt => binary(64),
        LogicalTypeId::Integer => binary(32),
        LogicalTypeId::SmallInt => binary(16),
        LogicalTypeId::TinyInt => binary(8),
        LogicalTypeId::Float => binary(24),
        LogicalTypeId::Double => binary(53),
        _ => [
            Value::null(LogicalType::INTEGER),
            Value::null(LogicalType::INTEGER),
            Value::null(LogicalType::INTEGER),
        ],
    }
}

/// One `duckdb_columns()` row.
#[allow(clippy::too_many_arguments, reason = "one argument per output group")]
fn column_row(
    catalog: &Catalog,
    schema: &CatalogEntry,
    entry: &CatalogEntry,
    index: usize,
    name: &[u8],
    ty: &LogicalType,
    default: Option<ByteString>,
    generated: bool,
    nullable: bool,
    comment: &Value,
) -> Result<Vec<Value>> {
    let [precision, radix, scale] = numeric_properties(ty);
    let default = default.map_or_else(|| Ok(null_text()), text)?;
    Ok(vec![
        text(&*catalog.name())?,
        oid(catalog.oid()),
        text(schema.name())?,
        oid(schema.oid),
        text(entry.name())?,
        oid(entry.oid),
        text(name)?,
        Value::integer(i32::try_from(index + 1).unwrap_or(i32::MAX)),
        comment_text(comment)?,
        Value::boolean(entry.internal),
        default.clone(),
        Value::boolean(nullable),
        text(ty.to_bytes())?,
        Value::bigint(i64::from(ty.id() as u8)),
        Value::null(LogicalType::INTEGER),
        precision,
        radix,
        scale,
        empty_map(),
        Value::boolean(generated),
        if generated { default } else { null_text() },
    ])
}

/// The row of a view that is not bound: only its identity is known.
fn unbound_view_row(catalog: &Catalog, schema: &CatalogEntry, entry: &CatalogEntry) -> Result<Vec<Value>> {
    let mut row = column_row(
        catalog,
        schema,
        entry,
        0,
        entry.name(),
        &LogicalType::SQLNULL,
        None,
        false,
        true,
        &Value::default(),
    )?;
    for (value, (name, ty)) in row.iter_mut().zip(COLUMN_COLUMNS) {
        if matches!(*name, "column_name" | "data_type" | "data_type_id") {
            *value = Value::null(ty());
        }
    }
    Ok(row)
}

/// `duckdb_columns()`: the columns of every table and view.
fn column_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for (catalog, schema_key, schema) in schemas(context)? {
        for entry in catalog.scan_entries(
            &context.function_client,
            &context.transaction,
            roastedduck_catalog::CatalogType::Table,
            &schema_key,
        )? {
            match &entry.kind {
                EntryKind::Table(table) => {
                    for (index, column) in table.columns.iter().enumerate() {
                        let nullable = !table.not_null_columns.contains(&index);
                        let default = column
                            .generated
                            .as_ref()
                            .or(column.default_value.as_ref())
                            .map(roastedduck_ast::ParsedExpression::to_sql_bytes);
                        rows.push(column_row(
                            catalog,
                            &schema,
                            &entry,
                            index,
                            &column.name,
                            &column.logical_type,
                            default,
                            column.generated.is_some(),
                            nullable,
                            &column.comment,
                        )?);
                    }
                }
                EntryKind::View(view) => {
                    // `ViewColumnHelper`: a view that cannot be bound has one placeholder column.
                    let found = (catalog.name(), &schema_key);
                    let columns = match view.columns.get() {
                        Some(columns) => Some(columns),
                        None => bind_view(context, &entry, view, &found.0, found.1).ok(),
                    };
                    let Some(columns) = columns else {
                        rows.push(unbound_view_row(catalog, &schema, &entry)?);
                        continue;
                    };
                    let mut names = columns.names.clone();
                    roastedduck_planner::deduplicate_columns(&mut names);
                    for (index, (ty, name)) in columns.types.iter().zip(&names).enumerate() {
                        let name = view.aliases.get(index).unwrap_or(name);
                        let comment = view
                            .column_comments
                            .get(&columns.names[index])
                            .cloned()
                            .unwrap_or_default();
                        rows.push(column_row(
                            catalog, &schema, &entry, index, name, ty, None, false, true, &comment,
                        )?);
                    }
                }
                _ => {}
            }
        }
    }
    Ok(rows)
}

/// Registers the default views in the system catalog.
pub(crate) fn register_default_views(system: &Catalog) -> Result<()> {
    for (schema, name, sql) in crate::default_views::DEFAULT_VIEWS {
        let mut statements = roastedduck_parser::parse(sql)?;
        let Some(statement) = statements.pop() else {
            continue;
        };
        let roastedduck_ast::SqlStatementKind::Select(select) = statement.kind else {
            return Err(Error::internal("default view is not a SELECT"));
        };
        system.register_default_entry(
            schema,
            *name,
            EntryKind::View(
                roastedduck_catalog::ViewEntry {
                    query: select,
                    aliases: Vec::new(),
                    columns: roastedduck_catalog::ViewColumns::default(),
                    column_comments: roastedduck_common::OrderedMap::default(),
                    sql: roastedduck_common::ByteString::from(*sql),
                    depth: roastedduck_ast::StatementDepth::default(),
                    security_type: roastedduck_ast::ViewSecurityType::RegularView,
                }
                .measured(),
            ),
        );
    }
    Ok(())
}

/// One overload of a default macro (`DefaultFunctionGenerator::CreateInternalMacroInfo`
/// and its table counterpart): the parameters as column references, the defaults and
/// the parsed body.
fn default_macro_function(
    default: &crate::default_functions::DefaultMacro,
    table: bool,
) -> Result<roastedduck_ast::MacroFunction> {
    let kind = if table {
        let mut statements = roastedduck_parser::parse(default.body)?;
        let Some(roastedduck_ast::SqlStatementKind::Select(select)) = statements.pop().map(|s| s.kind) else {
            return Err(Error::internal("default table macro is not a SELECT"));
        };
        roastedduck_ast::MacroFunctionKind::Table(roastedduck_ast::TableMacroFunction {
            query_node: select.node,
        })
    } else {
        let mut expressions = roastedduck_parser::parse_expression_list(
            default.body,
            &roastedduck_parser::ParserOptions::default(),
        )?;
        let (Some(expression), true) = (expressions.pop(), expressions.is_empty()) else {
            return Err(Error::internal("Expected a single expression"));
        };
        roastedduck_ast::MacroFunctionKind::Scalar(roastedduck_ast::ScalarMacroFunction {
            expression: Box::new(expression),
        })
    };
    let mut parameters: Vec<roastedduck_ast::ParsedExpression> = default
        .parameters
        .iter()
        .map(|name| roastedduck_ast::ParsedExpression::column_ref([*name]))
        .collect();
    let mut default_parameters = CaseInsensitiveMap::default();
    for (name, value) in default.named_parameters {
        let mut expressions =
            roastedduck_parser::parse_expression_list(value, &roastedduck_parser::ParserOptions::default())?;
        let (Some(expression), true) = (expressions.pop(), expressions.is_empty()) else {
            return Err(Error::internal("Expected a single expression"));
        };
        parameters.push(roastedduck_ast::ParsedExpression::column_ref([*name]));
        default_parameters.insert(*name, expression);
    }
    let types = vec![LogicalType::UNKNOWN; parameters.len()];
    Ok(roastedduck_ast::MacroFunction {
        parameters,
        default_parameters,
        types,
        kind,
    })
}

/// Registers the default scalar and table macros in the system catalog (DuckDB's
/// `DefaultFunctionGenerator` and `DefaultTableFunctionGenerator`, created eagerly).
/// Consecutive entries with the same schema and name are the overloads of one macro.
pub(crate) fn register_default_macros(system: &Catalog) -> Result<()> {
    use crate::default_functions::{DEFAULT_MACROS, DEFAULT_TABLE_MACROS};
    for (defaults, table) in [(DEFAULT_MACROS, false), (DEFAULT_TABLE_MACROS, true)] {
        let mut index = 0;
        while index < defaults.len() {
            let first = &defaults[index];
            let mut macros = Vec::new();
            while index < defaults.len()
                && defaults[index].schema == first.schema
                && defaults[index].name == first.name
            {
                macros.push(default_macro_function(&defaults[index], table)?);
                index += 1;
            }
            let entry = roastedduck_catalog::MacroEntry::new(macros);
            let kind = if table {
                EntryKind::TableMacro(entry)
            } else {
                EntryKind::Macro(entry)
            };
            system.register_default_entry(first.schema, first.name, kind);
        }
    }
    Ok(())
}

/// The `JSON` type and the macros of the json extension (`JSON_MACROS`), internal like
/// DuckDB's (`JsonExtension::Load`).
pub(crate) fn register_json_macros(system: &Catalog) -> Result<()> {
    let json_type = roastedduck_catalog::TypeEntry {
        user_type: roastedduck_json::json_type(),
    };
    let mut entry = system.new_entry(roastedduck_json::JSON_TYPE_NAME, EntryKind::Type(json_type));
    entry.internal = true;
    system.create_entry_committed(&roastedduck_ast::SchemaKey::main(), entry)?;
    for overloads in roastedduck_json::JSON_MACROS.chunk_by(|left, right| left.name == right.name) {
        let mut macros = Vec::with_capacity(overloads.len());
        for overload in overloads {
            let default = crate::default_functions::DefaultMacro {
                schema: "main",
                name: overload.name,
                parameters: overload.parameters,
                named_parameters: &[],
                body: overload.body,
            };
            let mut function = default_macro_function(&default, false)?;
            function.types[..overload.types.len()].clone_from_slice(overload.types);
            macros.push(function);
        }
        let entry = roastedduck_catalog::MacroEntry::new(macros);
        let mut entry = system.new_entry(overloads[0].name, EntryKind::Macro(entry));
        entry.internal = true;
        system.create_entry_committed(&roastedduck_ast::SchemaKey::main(), entry)?;
    }
    Ok(())
}

/// `duckdb_views()`, which pushes projections down (`DuckDBViewsFun::RegisterFunction`);
/// its scan fills every column.
fn views_function() -> TableFunctionSet {
    let mut set = rows_function("duckdb_views", VIEW_COLUMNS, view_rows);
    for function in &mut set.functions {
        function.projection_pushdown = true;
    }
    set
}

/// The catalog table functions.
pub(crate) fn catalog_table_functions() -> Vec<TableFunctionSet> {
    vec![
        rows_function("duckdb_databases", DATABASE_COLUMNS, database_rows),
        rows_function("duckdb_schemas", SCHEMA_COLUMNS, schema_rows),
        rows_function("duckdb_tables", TABLE_COLUMNS, table_rows),
        views_function(),
        rows_function("duckdb_indexes", INDEX_COLUMNS, index_rows),
        rows_function("duckdb_triggers", TRIGGER_COLUMNS, trigger_rows),
        rows_function("duckdb_sequences", SEQUENCE_COLUMNS, sequence_rows),
        rows_function("duckdb_columns", COLUMN_COLUMNS, column_rows),
        rows_function("duckdb_memory", MEMORY_COLUMNS, memory_rows),
        rows_function("duckdb_eviction_queues", EVICTION_QUEUE_COLUMNS, eviction_queue_rows),
        rows_function(
            "duckdb_external_file_cache",
            EXTERNAL_FILE_CACHE_COLUMNS,
            external_file_cache_rows,
        ),
        rows_function("duckdb_constraints", CONSTRAINT_COLUMNS, constraint_rows),
        rows_function("duckdb_functions", FUNCTION_COLUMNS, function_rows),
        rows_function("duckdb_keywords", KEYWORD_COLUMNS, keyword_rows),
        settings_function(),
        rows_function("duckdb_optimizers", OPTIMIZER_COLUMNS, optimizer_rows),
        rows_function("duckdb_available_metrics", METRIC_COLUMNS, metric_rows),
        rows_function(
            "duckdb_approx_database_count",
            DATABASE_COUNT_COLUMNS,
            database_count_rows,
        ),
        rows_function(
            "duckdb_connection_count",
            CONNECTION_COUNT_COLUMNS,
            connection_count_rows,
        ),
        rows_function(
            "duckdb_live_query_metrics",
            LIVE_QUERY_METRIC_COLUMNS,
            live_query_metrics_rows,
        ),
        rows_function("pragma_collations", COLLATION_COLUMNS, collation_rows),
        rows_function("duckdb_variables", VARIABLE_COLUMNS, variable_rows),
        rows_function(
            "duckdb_prepared_statements",
            PREPARED_STATEMENT_COLUMNS,
            prepared_statement_rows,
        ),
        rows_function(
            "duckdb_temporary_files",
            TEMPORARY_FILE_COLUMNS,
            temporary_file_rows,
        ),
        rows_function("duckdb_dependencies", DEPENDENCY_COLUMNS, dependency_rows),
        // DuckDB 2.0.1's `duckdb_dialects()`: the installed dialect extensions (none).
        rows_function("duckdb_dialects", &[("dialect_name", varchar)], |_| Ok(Vec::new())),
        rows_function("duckdb_types", TYPE_COLUMNS, type_rows),
        secrets_function(),
        which_secret_function(),
        rows_function("duckdb_secret_types", SECRET_TYPE_COLUMNS, secret_type_rows),
        rows_function(
            "duckdb_secret_type_parameters",
            &[
                ("type", varchar),
                ("provider", varchar),
                ("name", varchar),
                ("parameter_type", varchar),
                ("description", varchar),
            ],
            secret_parameter_rows,
        ),
        rows_function(
            "duckdb_coordinate_systems",
            COORDINATE_SYSTEM_COLUMNS,
            coordinate_system_rows,
        ),
        table_sample_function(),
        seq_scan_function(),
    ]
}

fn secret_parameter_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    secret_manager(context)?
        .parameters()
        .into_iter()
        .map(|parameter| {
            Ok(vec![
                text(parameter.kind)?,
                text(parameter.provider)?,
                text(parameter.name)?,
                text(parameter.ty.to_string())?,
                Value::null(LogicalType::VARCHAR),
            ])
        })
        .collect()
}

const SECRET_TYPE_COLUMNS: Columns = &[
    ("type", varchar),
    ("default_provider", varchar),
    ("extension", varchar),
];

/// `duckdb_secret_types()` (`DuckDBSecretTypesFunction`): the secret types of the secret
/// manager (`AllSecretTypes`).
fn secret_type_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    secret_manager(context)?
        .secret_types()
        .iter()
        .map(|secret_type| {
            Ok(vec![
                text(secret_type.name)?,
                text(secret_type.default_provider)?,
                text(secret_type.extension)?,
            ])
        })
        .collect::<Result<_>>()
}

const COORDINATE_SYSTEM_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("crs_oid", bigint),
    ("crs_name", varchar),
    ("auth_name", varchar),
    ("auth_code", varchar),
    ("projjson", varchar),
    ("wkt2_2019", varchar),
];

/// The object ids of the default coordinate systems of a database, given when they are
/// first listed (DuckDB's `DefaultCoordinateSystemGenerator` creates their entries then).
struct CoordinateSystemOids(Vec<u64>);

/// `duckdb_coordinate_systems()` (`DuckDBCoordinateSystemsFunction`): the coordinate
/// systems of `system.main`, by name (the catalog set's order).
fn coordinate_system_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    use roastedduck_types::geometry::DEFAULT_COORDINATE_SYSTEMS;
    const KEY: &str = "duckdb_coordinate_systems_oids";
    let Some((system, _, main)) = schemas(context)?.into_iter().find(|(catalog, _, schema)| {
        catalog.name().eq_ignore_ascii_case(b"system") && schema.name() == roastedduck_catalog::DEFAULT_SCHEMA
    }) else {
        return Ok(Vec::new());
    };
    let new_oids = || {
        Arc::new(CoordinateSystemOids(
            DEFAULT_COORDINATE_SYSTEMS
                .iter()
                .map(|_| system.oid_allocator().next_oid())
                .collect(),
        ))
    };
    let oids = if let Some(cache) = context.function_client.object_cache() {
        cache.get::<CoordinateSystemOids>(KEY).unwrap_or_else(|| {
            let oids = new_oids();
            cache.put(KEY.to_owned(), Arc::clone(&oids));
            oids
        })
    } else {
        new_oids()
    };
    let mut systems: Vec<_> = DEFAULT_COORDINATE_SYSTEMS.iter().zip(&oids.0).collect();
    systems.sort_by_key(|(crs, _)| crs.name);
    systems
        .into_iter()
        .map(|(crs, crs_oid)| {
            Ok(vec![
                text(&*system.name())?,
                oid(system.oid()),
                text(main.name())?,
                oid(main.oid),
                oid(*crs_oid),
                text(crs.name)?,
                text(crs.auth_name)?,
                text(crs.auth_code)?,
                text(crs.projjson)?,
                text(crs.wkt2_2019)?,
            ])
        })
        .collect::<Result<_>>()
}

/// `duckdb_table_sample(table)` (`DuckDBTableSampleFunction`): the reservoir sample of a
/// table, with the table's columns. DuckDB 1.5's tables keep no sample
/// (`RowGroupCollection::GetSample` returns none), so it has no rows.
fn table_sample_function() -> TableFunctionSet {
    let function = TableFunction::new("duckdb_table_sample", vec![LogicalType::VARCHAR])
        .with_bind(|input| {
            let context = client_context(input)?;
            // `GetValue<string>`: a NULL argument reads as the name "NULL".
            let name = match input.inputs.first() {
                Some(value) if !value.is_null() => value.to_varchar()?,
                _ => "NULL".to_owned(),
            };
            let (catalog, schema, table) = crate::sequence::parse_qualified_name(&name)?;
            let (catalog, schema) = context.bind_schema_or_catalog(&catalog, &schema)?;
            let found = context
                .get_entry(
                    &catalog,
                    &schema,
                    roastedduck_catalog::CatalogType::Table,
                    &table,
                    false,
                )?
                .ok_or_else(|| {
                    Error::catalog(roastedduck_common::byte_format!(
                        "Table with name {table} does not exist!"
                    ))
                })?;
            let EntryKind::Table(entry) = &found.entry.kind else {
                return Err(Error::catalog(roastedduck_common::byte_format!(
                    "{table} is not an table"
                )));
            };
            let types: Vec<LogicalType> = entry
                .columns
                .iter()
                .map(|column| column.logical_type.clone())
                .collect();
            Ok(TableFunctionBindOutput {
                return_types: types.clone(),
                names: entry.columns.iter().map(|column| column.name.clone()).collect(),
                bind_data: Some(Arc::new(Rows {
                    types,
                    rows: Vec::new(),
                })),
            })
        })
        .with_scan(|bind_data, _, state, chunk| scan_rows(bind_data, state, chunk));
    let mut set = TableFunctionSet::new("duckdb_table_sample");
    set.add(function);
    set
}

/// `seq_scan` (`TableScanFunction`): the table scan as the catalog lists it. Table scans
/// are planned from the table; called directly it fails as it does in DuckDB, which has
/// no bind function for it.
fn seq_scan_function() -> TableFunctionSet {
    let function = TableFunction::new("seq_scan", Vec::new()).with_bind(|_| {
        Err(Error::invalid_input(
            "Cannot call function \"seq_scan\" directly - it has no bind function",
        ))
    });
    let mut set = TableFunctionSet::new("seq_scan");
    set.add(function);
    set
}

/// A constant VARCHAR computed from the client context when bound.
#[derive(Debug)]
struct ConstantText(ByteString);

impl FunctionData for ConstantText {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A function without arguments returning `value(context)`.
fn context_function(name: &'static str, value: fn(&ClientContext) -> ByteString) -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        name,
        Vec::new(),
        LogicalType::VARCHAR,
        |_: &DataChunk, state: &mut FunctionState, result: &mut Vector| {
            let text = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<ConstantText>())
                .map(|text| text.0.clone())
                .ok_or_else(|| Error::internal("context function without bind data"))?;
            *result = Vector::constant(&Value::try_varchar(&text)?)?;
            Ok(())
        },
    )
    .with_bind(move |_, input| {
        let context = input
            .binder
            .and_then(|binder| binder.downcast_ref::<ClientContext>())
            .ok_or_else(|| Error::internal("context function bound without a client context"))?;
        Ok(Some(
            Arc::new(ConstantText(value(context))) as Arc<dyn FunctionData>
        ))
    });
    function.stability = Stability::ConsistentWithinQuery;
    let mut set = ScalarFunctionSet::new(name);
    set.add(function);
    set
}

/// The value of a `SET VARIABLE` variable, read when `getvariable` is bound.
#[derive(Debug)]
struct VariableValue(Value);

impl FunctionData for VariableValue {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// The type a `make_type` call names.
#[derive(Debug)]
struct MadeType(LogicalType);

impl FunctionData for MadeType {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `make_type(name, [parameters...])` (DuckDB's `MakeTypeFun`): the constant TYPE of the
/// type `name` with the (named) parameters, bound like a type in SQL text.
fn make_type_function() -> ScalarFunctionSet {
    use roastedduck_types::{TypeInfo, TypeParameter, TypeParameterValue, UnboundTypeInfo};
    let mut function = ScalarFunction::new(
        "make_type",
        vec![LogicalType::VARCHAR],
        LogicalType::simple(LogicalTypeId::Type),
        |_: &DataChunk, _: &mut FunctionState, _: &mut Vector| {
            Err(Error::invalid_input(
                "make_type function can only be used in constant expressions",
            ))
        },
    )
    .with_bind(|_, input| {
        // `BindMakeTypeFunctionExpression`.
        let mut arguments = Vec::with_capacity(input.constants.len());
        for (index, constant) in input.constants.iter().enumerate() {
            let Some(value) = constant else {
                return Err(Error::binder(
                    "make_type function arguments must be constant expressions",
                ));
            };
            arguments.push((
                input.aliases.get(index).cloned().unwrap_or_default(),
                value.clone(),
            ));
        }
        let Some((_, name)) = arguments.first() else {
            return Err(Error::binder("make_type function requires at least one argument"));
        };
        // An untyped NULL is cast to the VARCHAR `NULL`, which names a type.
        if !matches!(name.logical_type().id(), LogicalTypeId::Varchar | LogicalTypeId::SqlNull) {
            return Err(Error::binder(
                "make_type function first argument must be the type name as VARCHAR",
            ));
        }
        let (catalog, schema, name) = crate::sequence::try_parse_qualified_name(&name.to_varchar()?)?;
        let parameters = arguments[1..]
            .iter()
            .map(|(alias, value)| TypeParameter {
                name: alias.clone(),
                value: TypeParameterValue::Constant(value.clone()),
                query_location: None,
                query_location_length: 0,
            })
            .collect();
        let unbound = LogicalType::with_info(
            LogicalTypeId::Unbound,
            TypeInfo::Unbound(UnboundTypeInfo {
                catalog,
                schema,
                name,
                parameters,
                query_location: None,
                query_location_length: 0,
            }),
        );
        let context = input
            .binder
            .and_then(|binder| binder.downcast_ref::<ClientContext>())
            .ok_or_else(|| Error::internal("make_type bound without a client context"))?;
        let bound = roastedduck_planner::bind_logical_type(context, &unbound)?;
        Ok(Some(Arc::new(MadeType(bound)) as Arc<dyn FunctionData>))
    })
    .with_bind_expression(|data, _| {
        data.and_then(|data| data.as_any().downcast_ref::<MadeType>())
            .map(|made| Value::type_value(made.0.clone()))
    });
    function.varargs = Some(LogicalType::ANY);
    function.variadic = roastedduck_function::Variadic::Both;
    function.null_handling = roastedduck_function::NullHandling::Special;
    let mut set = ScalarFunctionSet::new("make_type");
    set.add(function);
    set
}

/// `getvariable(name)` (DuckDB's `GetVariableFun`): replaced by the variable's value,
/// a constant of the value's type, when bound.
fn getvariable_function() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "getvariable",
        vec![LogicalType::VARCHAR],
        LogicalType::ANY,
        |_: &DataChunk, _: &mut FunctionState, _: &mut Vector| {
            Err(Error::internal("getvariable is replaced by its value when bound"))
        },
    )
    .with_bind(|function, input| {
        let name = input.required_constant("getvariable", 0, "variable_name")?;
        let context = input
            .binder
            .and_then(|binder| binder.downcast_ref::<ClientContext>())
            .ok_or_else(|| Error::internal("getvariable bound without a client context"))?;
        let value = if name.is_null() {
            Value::null(LogicalType::SQLNULL)
        } else {
            context
                .user_variables
                .get(&name.to_varchar()?)
                .cloned()
                .unwrap_or_else(|| Value::null(LogicalType::SQLNULL))
        };
        function.return_type = value.logical_type().clone();
        Ok(Some(Arc::new(VariableValue(value)) as Arc<dyn FunctionData>))
    })
    .with_bind_expression(|data, _| {
        data.and_then(|data| data.as_any().downcast_ref::<VariableValue>())
            .map(|variable| variable.0.clone())
    });
    function.stability = Stability::ConsistentWithinQuery;
    let mut set = ScalarFunctionSet::new("getvariable");
    set.add(function);
    set
}

/// The values of `current_schemas(include_implicit)`, computed when it is bound
/// (`CurrentSchemasBindData`).
#[derive(Debug)]
struct CurrentSchemas(Value);

impl FunctionData for CurrentSchemas {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `current_schemas(include_implicit)` (`CurrentSchemasBind`): the schema of each entry of the
/// search path as it was set (`CatalogSearchPath::GetSetPaths`), or of the whole search path
/// (`Get`: `temp.main`, the set entries, the default schema, `system.main` and
/// `system.pg_catalog`), each by `CatalogSearchEntry::GetSchemaName` (a nested schema by its
/// path).
fn current_schemas_function() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "current_schemas",
        vec![LogicalType::BOOLEAN],
        LogicalType::list(LogicalType::VARCHAR),
        |_: &DataChunk, state: &mut FunctionState, result: &mut Vector| {
            let value = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<CurrentSchemas>())
                .map(|schemas| schemas.0.clone())
                .ok_or_else(|| Error::internal("current_schemas without bind data"))?;
            *result = Vector::constant(&value)?;
            Ok(())
        },
    )
    .with_bind(|_, input| {
        if input.argument_types[0] != LogicalType::BOOLEAN {
            return Err(Error::binder("current_schemas requires a boolean input"));
        }
        let include_implicit = input.required_constant("current_schemas", 0, "include_implicit")?;
        let context = input
            .binder
            .and_then(|binder| binder.downcast_ref::<ClientContext>())
            .ok_or_else(|| Error::internal("current_schemas bound without a client context"))?;
        let value = match include_implicit.as_bool() {
            None => Value::null(LogicalType::list(LogicalType::VARCHAR)),
            Some(include_implicit) => {
                let set = context.raw_search_path.iter().map(|(_, schema)| schema.display());
                let names: Vec<ByteString> = if include_implicit {
                    std::iter::once(ByteString::from("main"))
                        .chain(set)
                        .chain(["main", "main", "pg_catalog"].map(ByteString::from))
                        .collect()
                } else {
                    set.collect()
                };
                Value::list(
                    LogicalType::VARCHAR,
                    names
                        .iter()
                        .map(|name| Value::try_varchar(name))
                        .collect::<Result<_>>()?,
                )
            }
        };
        Ok(Some(Arc::new(CurrentSchemas(value)) as Arc<dyn FunctionData>))
    });
    function.stability = Stability::ConsistentWithinQuery;
    let mut set = ScalarFunctionSet::new("current_schemas");
    set.add(function);
    set
}

/// `current_database()`, `current_schema()`, `current_schemas()`, `in_search_path()`,
/// `getvariable()` and `make_type()`.
pub(crate) fn context_scalar_functions() -> Vec<ScalarFunctionSet> {
    vec![
        context_function(
            "current_database",
            roastedduck_planner::ClientContext::default_catalog,
        ),
        // `CatalogSearchEntry::GetSchemaName`: a nested schema by its path.
        context_function("current_schema", |context| context.default_schema().display()),
        current_schemas_function(),
        in_search_path_function(),
        getvariable_function(),
        make_type_function(),
    ]
}

/// Emits pre-computed rows (the scan of every catalog function).
fn scan_rows(
    bind_data: Option<&dyn FunctionData>,
    state: &mut roastedduck_function::TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<Rows>())
        .ok_or_else(|| Error::internal("catalog function without rows"))?;
    scan_row_values(data, &mut state.position, chunk)
}

fn scan_row_values(data: &Rows, position: &mut u64, chunk: &mut DataChunk) -> Result<bool> {
    let start = usize::try_from(*position)
        .unwrap_or(usize::MAX)
        .min(data.rows.len());
    let end = (start + STANDARD_VECTOR_SIZE).min(data.rows.len());
    let mut columns: Vec<Vector> = data
        .types
        .iter()
        .map(|ty| Vector::flat(ty.clone(), (end - start).max(1)))
        .collect();
    for (row_index, row) in data.rows[start..end].iter().enumerate() {
        for (column, value) in columns.iter_mut().zip(row) {
            column.set_value(row_index, value)?;
        }
    }
    *chunk = DataChunk::new(columns, end - start);
    *position = end as u64;
    Ok(end < data.rows.len())
}

/// A table function of one VARCHAR argument whose `columns` are filled by `rows`.
fn rows_function_with_name(
    name: &'static str,
    columns: Columns,
    rows: fn(&ClientContext, &str) -> Result<Vec<Vec<Value>>>,
) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(name);
    set.add(
        TableFunction::new(name, vec![LogicalType::VARCHAR])
            .with_bind(move |input| {
                let context = client_context(input)?;
                let argument = input
                    .inputs
                    .first()
                    .filter(|value| !value.is_null())
                    .map(Value::to_varchar)
                    .transpose()?
                    .unwrap_or_default();
                let types: Vec<LogicalType> = columns.iter().map(|(_, ty)| ty()).collect();
                let rows = rows(context, &argument)?;
                Ok(TableFunctionBindOutput {
                    return_types: types.clone(),
                    names: columns.iter().map(|(name, _)| (*name).into()).collect(),
                    bind_data: Some(Arc::new(Rows { types, rows })),
                })
            })
            .with_scan(|bind_data, _, state, chunk| scan_rows(bind_data, state, chunk)),
    );
    set
}

const TABLE_INFO_COLUMNS: Columns = &[
    ("cid", integer),
    ("name", varchar),
    ("type", varchar),
    ("notnull", boolean),
    ("dflt_value", varchar),
    ("pk", boolean),
];

/// `pragma_table_info(name)` (`PragmaTableInfoFunction`): the columns of a table or view.
fn table_info_rows(context: &ClientContext, name: &str) -> Result<Vec<Vec<Value>>> {
    // `QualifiedName::TryParse` (2.0.1 `PragmaTableInfoBind`).
    let (catalog, schema, table) = crate::sequence::try_parse_qualified_name(name)?;
    let (catalog, schema) = context.bind_schema_or_catalog(&catalog, &schema)?;
    let found = context
        .get_entry(
            &catalog,
            &schema,
            roastedduck_catalog::CatalogType::Table,
            &table,
            false,
        )?
        .ok_or_else(|| {
            Error::catalog(roastedduck_common::byte_format!(
                "Table with name {table} does not exist!"
            ))
        })?;
    let mut rows = Vec::new();
    match &found.entry.kind {
        EntryKind::Table(entry) => {
            for (index, column) in entry.columns.iter().enumerate() {
                let pk = entry.constraints.iter().any(|constraint| match constraint {
                    roastedduck_ast::Constraint::Unique(unique) if unique.is_primary_key => {
                        if unique.index.0 == u64::MAX {
                            unique
                                .columns
                                .iter()
                                .any(|c| c.eq_ignore_ascii_case(&column.name))
                        } else {
                            unique.index.0 == index as u64
                        }
                    }
                    _ => false,
                });
                let default = column
                    .generated
                    .as_ref()
                    .or(column.default_value.as_ref())
                    .map_or_else(|| Ok(null_text()), |expression| text(expression.to_sql_bytes()))?;
                rows.push(vec![
                    Value::integer(i32::try_from(index).unwrap_or(i32::MAX)),
                    text(column.name.clone())?,
                    text(column.logical_type.to_string())?,
                    Value::boolean(entry.not_null_columns.contains(&index)),
                    default,
                    Value::boolean(pk),
                ]);
            }
        }
        EntryKind::View(view) => {
            // Bound again, so the names and types are up to date.
            let columns = bind_view(context, &found.entry, view, &found.catalog, &found.schema)?;
            for (index, (ty, name)) in columns.types.iter().zip(&columns.names).enumerate() {
                let name = view.aliases.get(index).unwrap_or(name).clone();
                rows.push(vec![
                    Value::integer(i32::try_from(index).unwrap_or(i32::MAX)),
                    text(name)?,
                    text(ty.to_string())?,
                    Value::boolean(false),
                    null_text(),
                    Value::boolean(false),
                ]);
            }
        }
        _ => {}
    }
    Ok(rows)
}

const SHOW_COLUMNS: Columns = &[
    ("column_name", varchar),
    ("column_type", varchar),
    ("null", varchar),
    ("key", varchar),
    ("default", varchar),
    ("extra", varchar),
];

/// `pragma_show(name)` (`PragmaTableInfoFunction` with `PragmaShowHelper`): the columns of
/// a table or view in the form of DESCRIBE.
fn show_rows(context: &ClientContext, name: &str) -> Result<Vec<Vec<Value>>> {
    // `QualifiedName::TryParse` (2.0.1 `PragmaTableInfoBind`).
    let (catalog, schema, table) = crate::sequence::try_parse_qualified_name(name)?;
    let (catalog, schema) = context.bind_schema_or_catalog(&catalog, &schema)?;
    let found = context
        .get_entry(
            &catalog,
            &schema,
            roastedduck_catalog::CatalogType::Table,
            &table,
            false,
        )?
        .ok_or_else(|| {
            Error::catalog(roastedduck_common::byte_format!(
                "Table with name {table} does not exist!"
            ))
        })?;
    let mut rows = Vec::new();
    match &found.entry.kind {
        EntryKind::Table(entry) => {
            for (index, column) in entry.columns.iter().enumerate() {
                // `ColumnConstraintInfo`.
                let (mut pk, mut unique) = (false, false);
                for constraint in &entry.constraints {
                    let roastedduck_ast::Constraint::Unique(constraint) = constraint else {
                        continue;
                    };
                    let covers = if constraint.index.0 == u64::MAX {
                        constraint
                            .columns
                            .iter()
                            .any(|c| c.eq_ignore_ascii_case(&column.name))
                    } else {
                        constraint.index.0 == index as u64
                    };
                    if covers {
                        if constraint.is_primary_key {
                            pk = true;
                        } else {
                            unique = true;
                        }
                    }
                }
                let default = column
                    .generated
                    .as_ref()
                    .or(column.default_value.as_ref())
                    .map_or_else(|| Ok(null_text()), |expression| text(expression.to_sql_bytes()))?;
                let key = if pk {
                    text("PRI")?
                } else if unique {
                    text("UNI")?
                } else {
                    null_text()
                };
                rows.push(vec![
                    text(column.name.clone())?,
                    text(column.logical_type.to_string())?,
                    text(if entry.not_null_columns.contains(&index) {
                        "NO"
                    } else {
                        "YES"
                    })?,
                    key,
                    default,
                    null_text(),
                ]);
            }
        }
        EntryKind::View(view) => {
            // Bound again, so the names and types are up to date.
            let columns = bind_view(context, &found.entry, view, &found.catalog, &found.schema)?;
            for (index, (ty, name)) in columns.types.iter().zip(&columns.names).enumerate() {
                let name = view.aliases.get(index).unwrap_or(name).clone();
                rows.push(vec![
                    text(name)?,
                    text(ty.to_string())?,
                    text("YES")?,
                    null_text(),
                    null_text(),
                    null_text(),
                ]);
            }
        }
        _ => {}
    }
    Ok(rows)
}

const VERSION_COLUMNS: Columns = &[
    ("library_version", varchar),
    ("source_id", varchar),
    ("codename", varchar),
];

/// `pragma_version()` (`PragmaVersionFunction`): the library version, source id and
/// release codename (`DuckDB::ReleaseCodename`).
fn version_rows(_: &ClientContext) -> Result<Vec<Vec<Value>>> {
    use crate::Database;
    Ok(vec![vec![
        text(Database::library_version())?,
        text(Database::source_id())?,
        text(Database::release_codename())?,
    ]])
}

const EXTENSIONS_COLUMNS: Columns = &[
    ("extension_name", varchar),
    ("loaded", boolean),
    ("installed", boolean),
    ("install_path", varchar),
    ("description", varchar),
    ("aliases", varchar_list),
    ("extension_version", varchar),
    ("install_mode", varchar),
    ("installed_from", varchar),
    ("signature_key_fingerprint", varchar),
];

const GRAMMAR_COLUMNS: Columns = &[("name", varchar), ("description", varchar), ("active", boolean)];

fn shell_grammar_registered(context: &ClientContext) -> bool {
    context.function_client.object_cache()
        .and_then(|cache| cache.get::<crate::database::ClientExtensions>(crate::database::CLIENT_EXTENSIONS_KEY))
        .is_some_and(|ext| ext.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter().any(|(name, _)| name == "shell"))
}

fn grammar_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    if !shell_grammar_registered(context) {
        return Ok(Vec::new());
    }
    let active = context.function_client.settings()
        .and_then(|settings| settings.current_setting("active_grammar_extensions").ok())
        .as_ref().is_some_and(crate::settings::shell_grammar_active);
    Ok(vec![vec![
        Value::varchar("shell"),
        Value::varchar("Run a bare expression list or table name as a statement (CLI shorthand)"),
        Value::boolean(active),
    ]])
}

#[derive(Debug)]
struct GrammarCall(Arc<roastedduck_function::FunctionClient>);

impl FunctionData for GrammarCall {
    fn as_any(&self) -> &dyn Any { self }
}

fn grammar_function(name: &'static str, active: bool) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(name);
    let function = TableFunction::new(name, vec![LogicalType::VARCHAR])
        .with_bind(|input| {
            let context = client_context(input)?;
            if let Some(settings) = context.function_client.settings() {
                settings.check_lock("active_grammar_extensions")?;
            }
            let grammar = input.inputs.first().and_then(Value::as_str).ok_or_else(|| {
                Error::invalid_input("The name of the grammar extension cannot be NULL")
            })?;
            if !grammar.eq_ignore_ascii_case("shell") || !shell_grammar_registered(context) {
                return Err(Error::invalid_input(format!("Grammar extension \"{grammar}\" does not exist")));
            }
            Ok(TableFunctionBindOutput {
                names: vec!["Success".into()],
                return_types: vec![LogicalType::BOOLEAN],
                bind_data: Some(Arc::new(GrammarCall(Arc::clone(&context.function_client)))),
            })
        })
        .with_scan(move |data, _, state, chunk| {
            let call = data.and_then(|data| data.as_any().downcast_ref::<GrammarCall>())
                .ok_or_else(|| Error::internal("grammar call without client"))?;
            *chunk = DataChunk::with_types(&[LogicalType::BOOLEAN], 0);
            if state.position == 0 {
                state.position = 1;
                call.0.push_client_request(roastedduck_function::ClientRequest::SetShellGrammar { active });
            }
            Ok(false)
        });
    set.add(function);
    set
}

/// `duckdb_extensions()`.
fn extensions_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let cache = context.function_client.object_cache();
    let settings = context.function_client.settings();
    let config = crate::extensions::ExtensionConfig::from_settings(|name| {
        settings.as_ref()?.current_setting(name).ok()
    });
    let client_extensions = cache
        .as_deref()
        .and_then(|cache| {
            cache.get::<crate::database::ClientExtensions>(crate::database::CLIENT_EXTENSIONS_KEY)
        })
        .map(|extensions| {
            extensions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
        .unwrap_or_default();
    crate::extensions::extension_rows(
        &config,
        |name| {
            cache
                .as_deref()
                .is_none_or(|cache| crate::database::static_extension_loaded(cache, name))
        },
        &client_extensions,
        &cache
            .as_deref()
            .and_then(|cache| {
                cache.get::<crate::external_extensions::ExternalExtensionState>(
                    crate::external_extensions::EXTERNAL_EXTENSIONS_KEY,
                )
            })
            .map(|state| state.records())
            .unwrap_or_default(),
    )
}

const PLATFORM_COLUMNS: Columns = &[("platform", varchar)];

/// `pragma_platform()`.
fn platform_rows(_: &ClientContext) -> Result<Vec<Vec<Value>>> {
    Ok(vec![vec![text(crate::extensions::platform())?]])
}

const USER_AGENT_COLUMNS: Columns = &[("user_agent", varchar)];

/// `pragma_user_agent()` (`DBConfig::UserAgent`): `duckdb/<version>(<platform>)` followed
/// by the `duckdb_api` and `custom_user_agent` settings.
fn user_agent_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut user_agent = format!(
        "duckdb/{}({})",
        roastedduck_storage::storage_info::LIBRARY_VERSION,
        crate::extensions::platform()
    );
    let setting = |name: &str| {
        context
            .function_client
            .settings()
            .and_then(|settings| settings.current_setting(name).ok())
            .filter(|value| !value.is_null())
            .and_then(|value| value.to_varchar().ok())
            .unwrap_or_default()
    };
    for name in ["duckdb_api", "custom_user_agent"] {
        let value = setting(name);
        if !value.is_empty() {
            user_agent.push(' ');
            user_agent.push_str(&value);
        }
    }
    Ok(vec![vec![text(user_agent)?]])
}

const DATABASE_SIZE_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_size", varchar),
    ("block_size", bigint),
    ("total_blocks", bigint),
    ("used_blocks", bigint),
    ("free_blocks", bigint),
    ("wal_size", varchar),
    ("memory_usage", varchar),
    ("memory_limit", varchar),
];

/// `pragma_database_size()` (`PragmaDatabaseSizeFunction`).
fn database_size_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for catalog in &context.catalogs {
        if catalog.attach_info().is_none_or(|info| info.hidden) {
            continue;
        }
        let Ok(io) = catalog.io() else {
            continue;
        };
        let block_manager = io.block_manager();
        let (block_size, total, free) = if block_manager.in_memory() {
            (0, 0, 0)
        } else {
            (
                block_manager.block_alloc_size() as u64,
                block_manager.total_blocks(),
                block_manager.free_blocks(),
            )
        };
        let wal_size = catalog.wal().map_or(0, |wal| wal.size());
        let buffer_manager = io.buffer_manager();
        let limit = buffer_manager.max_memory();
        rows.push(vec![
            text(&*catalog.name())?,
            text(roastedduck_buffer::format_bytes(total * block_size))?,
            Value::bigint(i64::try_from(block_size).unwrap_or(i64::MAX)),
            Value::bigint(i64::try_from(total).unwrap_or(i64::MAX)),
            Value::bigint(i64::try_from(total - free.min(total)).unwrap_or(i64::MAX)),
            Value::bigint(i64::try_from(free).unwrap_or(i64::MAX)),
            text(roastedduck_buffer::format_bytes(wal_size))?,
            text(roastedduck_buffer::format_bytes(buffer_manager.used_memory()))?,
            if limit == u64::MAX {
                text("Unlimited")?
            } else {
                text(roastedduck_buffer::format_bytes(limit))?
            },
        ]);
    }
    Ok(rows)
}

const MEMORY_COLUMNS: Columns = &[
    ("tag", varchar),
    ("memory_usage_bytes", bigint),
    ("temporary_storage_bytes", bigint),
];

/// `duckdb_memory()` (`DuckDBMemoryFunction`): memory and spilled bytes per memory tag,
/// clamped to 0 beyond BIGINT (`ClampReportedMemory`).
fn memory_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let Some(io) = context.catalogs.iter().find_map(|catalog| catalog.io().ok()) else {
        return Ok(Vec::new());
    };
    let clamp = |bytes: u64| Value::bigint(i64::try_from(bytes).unwrap_or(0));
    io.buffer_manager()
        .memory_usage_info()
        .into_iter()
        .map(|info| {
            Ok(vec![
                text(info.tag.name())?,
                clamp(info.size),
                clamp(info.evicted_data),
            ])
        })
        .collect::<Result<_>>()
}

const EVICTION_QUEUE_COLUMNS: Columns = &[
    ("queue_index", bigint),
    ("queue_type", varchar),
    ("approximate_size", bigint),
    ("dead_nodes", bigint),
    ("total_insertions", bigint),
];

/// DuckDB 2.0.1's `duckdb_eviction_queues()` (`DuckDBEvictionQueuesFunction`): per
/// eviction queue of the buffer pool its type, size, dead nodes and insertions.
fn eviction_queue_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let Some(io) = context.catalogs.iter().find_map(|catalog| catalog.io().ok()) else {
        return Ok(Vec::new());
    };
    #[allow(clippy::cast_possible_wrap, reason = "UnsafeNumericCast<int64_t>")]
    let bigint = |value: u64| Value::bigint(value as i64);
    io.buffer_manager()
        .pool()
        .eviction_queue_info()
        .into_iter()
        .map(|(index, queue_type, size, dead, insertions)| {
            Ok(vec![
                bigint(index),
                text(queue_type)?,
                bigint(size),
                bigint(dead),
                bigint(insertions),
            ])
        })
        .collect::<Result<_>>()
}

const EXTERNAL_FILE_CACHE_COLUMNS: Columns = &[
    ("path", varchar),
    ("nr_bytes", bigint),
    ("location", bigint),
    ("loaded", boolean),
    ("spilled", boolean),
];

/// `duckdb_external_file_cache()` (`DuckDBExternalFileCacheFunction`): the cached ranges
/// of external files and whether they are in memory.
fn external_file_cache_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let Some(cache) = context.function_client.external_file_cache() else {
        return Ok(Vec::new());
    };
    let bigint = |value: u64| Value::bigint(i64::try_from(value).unwrap_or(i64::MAX));
    cache
        .cached_file_information()
        .into_iter()
        .map(|entry| {
            Ok(vec![
                text(entry.path)?,
                bigint(entry.nr_bytes),
                bigint(entry.location),
                Value::boolean(entry.loaded),
                Value::boolean(entry.spilled),
            ])
        })
        .collect::<Result<_>>()
}

/// `duckdb_temporary_files()` (`DuckDBTemporaryFilesFunction`): the files of the
/// temporary directory and their sizes.
fn temporary_file_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let Some(io) = context.catalogs.iter().find_map(|catalog| catalog.io().ok()) else {
        return Ok(Vec::new());
    };
    io.buffer_manager()
        .temporary_files()
        .into_iter()
        .map(|file| {
            Ok(vec![
                text(&file.path)?,
                Value::bigint(i64::try_from(file.size).unwrap_or(i64::MAX)),
            ])
        })
        .collect::<Result<_>>()
}

fn bigint_list() -> LogicalType {
    LogicalType::list(LogicalType::BIGINT)
}

fn varchar_list() -> LogicalType {
    LogicalType::list(LogicalType::VARCHAR)
}

/// `duckdb_settings(debug := ..., deprecated := ..., include_all := ...)`
/// (`DuckDBSettingsFunction`): every option with its current value, by default those that
/// are neither debug nor deprecated options.
fn settings_function() -> TableFunctionSet {
    use roastedduck_function::cast::ValueCast;
    let mut function = TableFunction::new("duckdb_settings", Vec::new())
        .with_bind(|input| {
            let context = client_context(input)?;
            let flag = |name: &str| -> Result<Option<bool>> {
                match input
                    .named_parameters
                    .iter()
                    .find(|(key, _)| key.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
                {
                    Some((_, value)) if value.is_null() => Err(Error::invalid_input(format!(
                        "Cannot use NULL as argument for {name}"
                    ))),
                    Some((_, value)) => Ok(Some(value.as_bool().unwrap_or(false))),
                    None => Ok(None),
                }
            };
            let debug = flag("debug")?;
            let deprecated = flag("deprecated")?;
            let include_all = flag("include_all")?.unwrap_or(false);
            if include_all && (debug.is_some() || deprecated.is_some()) {
                return Err(Error::invalid_input(
                    "Cannot combine include_all := true with the debug or deprecated filters",
                ));
            }
            let (debug, deprecated) = (debug.unwrap_or(false), deprecated.unwrap_or(false));
            let mut settings: Vec<_> = context
                .function_client
                .settings()
                .map(|settings| settings.settings())
                .unwrap_or_default()
                .into_iter()
                .filter(|setting| include_all || (setting.debug == debug && setting.deprecated == deprecated))
                .collect();
            // `DuckDBSettingValue::operator<`: identifiers compare case-insensitively.
            settings.sort_by(|left, right| {
                left.name
                    .to_ascii_uppercase()
                    .cmp(&right.name.to_ascii_uppercase())
                    .then_with(|| left.name.cmp(&right.name))
            });
            let types = vec![
                LogicalType::VARCHAR,
                LogicalType::VARCHAR,
                LogicalType::VARCHAR,
                LogicalType::VARCHAR,
                LogicalType::VARCHAR,
                varchar_list(),
                LogicalType::variant(),
            ];
            let rows = settings
                .into_iter()
                .map(|setting| {
                    let value = if setting.value.is_null() {
                        null_text()
                    } else {
                        setting.value.default_cast_as(&LogicalType::VARCHAR)?
                    };
                    Ok(vec![
                        text(setting.name)?,
                        value,
                        text(setting.description)?,
                        text(setting.input_type)?,
                        text(if setting.global { "GLOBAL" } else { "LOCAL" })?,
                        Value::list(
                            LogicalType::VARCHAR,
                            setting.aliases.into_iter().map(text).collect::<Result<_>>()?,
                        ),
                        setting.value.default_cast_as(&LogicalType::variant())?,
                    ])
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(TableFunctionBindOutput {
                return_types: types.clone(),
                names: ["name", "value", "description", "input_type", "scope", "aliases", "typed_value"]
                    .map(ByteString::from)
                    .to_vec(),
                bind_data: Some(Arc::new(Rows { types, rows })),
            })
        })
        .with_scan(rows_scan);
    function.named_parameters = vec![
        ("debug".to_owned(), LogicalType::BOOLEAN),
        ("deprecated".to_owned(), LogicalType::BOOLEAN),
        ("include_all".to_owned(), LogicalType::BOOLEAN),
    ];
    let mut set = TableFunctionSet::new("duckdb_settings");
    set.add(function);
    set
}

const KEYWORD_COLUMNS: Columns = &[("keyword_name", varchar), ("keyword_category", varchar)];

/// `duckdb_keywords()` (`DuckDBKeywordsFunction`): the grammar's keywords.
fn keyword_rows(_: &ClientContext) -> Result<Vec<Vec<Value>>> {
    roastedduck_parser::keyword_list()
        .iter()
        .map(|(name, category)| Ok(vec![text(name.as_str())?, text(*category)?]))
        .collect::<Result<_>>()
}

const METRIC_COLUMNS: Columns = &[
    ("metric_name", varchar),
    ("metric_type", varchar),
    ("description", varchar),
    ("unit", varchar),
];

/// `duckdb_available_metrics()` (`DuckDBMetricsFunction`): the profiler's metrics.
fn metric_rows(_: &ClientContext) -> Result<Vec<Vec<Value>>> {
    crate::available_metrics::AVAILABLE_METRICS
        .iter()
        .map(|(name, metric_type, description, unit)| {
            Ok(vec![text(*name)?, text(*metric_type)?, text(*description)?, text(*unit)?])
        })
        .collect()
}

const OPTIMIZER_COLUMNS: Columns = &[("name", varchar)];

/// `duckdb_optimizers()`: the optimizer names (`ListAllOptimizers`).
fn optimizer_rows(_: &ClientContext) -> Result<Vec<Vec<Value>>> {
    roastedduck_optimizer::OptimizerType::ALL
        .iter()
        .map(|optimizer| Ok(vec![text(optimizer.name())?]))
        .collect::<Result<_>>()
}

fn ubigint() -> LogicalType {
    LogicalType::UBIGINT
}

const DATABASE_COUNT_COLUMNS: Columns = &[("approx_count", ubigint)];

const CONNECTION_COUNT_COLUMNS: Columns = &[("count", ubigint)];

const LIVE_QUERY_METRIC_COLUMNS: Columns = &[
    ("connection_id", ubigint),
    ("metric_name", varchar),
    ("metric_value", LogicalType::variant),
];

const COLLATION_COLUMNS: Columns = &[("collname", varchar)];

const VARIABLE_COLUMNS: Columns = &[("name", varchar), ("value", varchar), ("type", varchar)];

/// `duckdb_variables()`: the `SET VARIABLE` values of the connection.
fn variable_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    context
        .user_variables
        .iter()
        .map(|(name, value)| {
            Ok(vec![
                text(name)?,
                text(value.to_varchar()?)?,
                text(value.logical_type().to_string())?,
            ])
        })
        .collect()
}

const PREPARED_STATEMENT_COLUMNS: Columns = &[
    ("name", varchar),
    ("statement", varchar),
    ("parameter_types", varchar_list),
    ("result_types", varchar_list),
];

/// `duckdb_prepared_statements()`: the prepared statements of the connection with their
/// parameter types (UNKNOWN until executed) and result types (when planned).
fn prepared_statement_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    use roastedduck_planner::StatementReturnType;
    let names = |types: Vec<String>| {
        Value::list(
            LogicalType::VARCHAR,
            types.into_iter().map(Value::varchar).collect(),
        )
    };
    let null_list = || Value::null(varchar_list());
    context
        .prepared_statements
        .iter()
        .map(|(name, prepared)| {
            let statement = &prepared.unbound_statement;
            let sql = crate::database::verification::statement_to_sql(statement).unwrap_or_else(|| statement.query.clone());
            let parameters = if statement.named_param_map.is_empty() {
                null_list()
            } else {
                names(vec!["UNKNOWN".to_owned(); prepared.properties.parameter_count])
            };
            let results = match prepared.properties.return_type {
                StatementReturnType::QueryResult
                    if prepared.properties.bound_all_parameters
                        && !prepared.properties.always_require_rebind =>
                {
                    names(prepared.types.iter().map(ToString::to_string).collect())
                }
                StatementReturnType::ChangedRows => names(vec!["BIGINT".to_owned()]),
                _ => null_list(),
            };
            Ok(vec![text(name)?, text(sql)?, parameters, results])
        })
        .collect::<Result<_>>()
}

const TEMPORARY_FILE_COLUMNS: Columns = &[("path", varchar), ("size", bigint)];

const DEPENDENCY_COLUMNS: Columns = &[
    ("classid", bigint),
    ("objid", bigint),
    ("objsubid", integer),
    ("refclassid", bigint),
    ("refobjid", bigint),
    ("refobjsubid", integer),
    ("deptype", varchar),
];

/// `duckdb_dependencies()`: for every entry of the default catalog that depends on
/// another, the depended-on entry (`objid`) and the dependent (`refobjid`)
/// (`DependencyManager::Scan`).
fn dependency_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut entries = Vec::new();
    if let Some(catalog) = context.catalogs.first() {
        for (schema_key, schema) in catalog.schema_tree(&context.transaction) {
            let Some(contents) = schema_contents(&schema) else {
                continue;
            };
            for set in [
                &contents.tables,
                &contents.functions,
                &contents.table_functions,
                &contents.sequences,
                &contents.types,
                &contents.indexes,
            ] {
                for entry in set.scan(&context.transaction) {
                    entries.push((schema_key.clone(), entry));
                }
            }
        }
    }
    let row = |object: u64, dependent: u64, kind: &str| {
        Ok(vec![
            Value::bigint(0),
            Value::bigint(object as i64),
            Value::integer(0),
            Value::bigint(0),
            Value::bigint(dependent as i64),
            Value::integer(0),
            text(kind)?,
        ])
    };
    let mut rows = Vec::new();
    for (_, dependent) in &entries {
        for dependency in &dependent.dependencies {
            if let Some((_, object)) = entries
                .iter()
                .find(|(schema, entry)| entry.is_described_by(schema, &dependency.entry))
            {
                // `n` for a blocking dependency, `a` for one that is dropped along.
                let kind = if dependency.flags & roastedduck_ast::LogicalDependency::BLOCKING != 0 {
                    "n"
                } else {
                    "a"
                };
                rows.push(row(object.oid, dependent.oid, kind)?);
            }
        }
        // An ownership is a link whose subject is the owned entry and whose dependent is the
        // owner (`AddOwnership`), so the owned entry is the object and the owner depends on
        // it.
        if let Some(owner) = &dependent.owned_by
            && let Some((_, owner)) = entries
                .iter()
                .find(|(schema, entry)| entry.is_described_by(schema, owner))
        {
            rows.push(row(dependent.oid, owner.oid, "a")?);
        }
    }
    Ok(rows)
}

/// `pragma_collations()`: the builtin collations (`PragmaCollations`; the ICU collations
/// come with the ICU extension).
fn collation_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let mut names: Vec<ByteString> = Vec::new();
    if let Some(system) = context.catalog("system")
        && let Some(schema) = system.schema(&context.transaction, &roastedduck_ast::SchemaKey::main())
        && let Some(schema) = schema.as_schema()
    {
        names.extend(
            schema
                .collations
                .scan(&context.transaction)
                .iter()
                .map(|entry| entry.name().to_owned()),
        );
    }
    names.sort();
    names.into_iter().map(|name| Ok(vec![text(name)?])).collect()
}

/// `duckdb_connection_count()`: the number of open connections
/// (`ConnectionManager::GetConnectionCount`).
fn connection_count_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let connections = context.function_client.connections();
    let count = connections.map_or(1, |connections| connections.count());
    Ok(vec![vec![Value::ubigint(count)]])
}

/// `duckdb_live_query_metrics()`: the live metrics of every open connection, by name.
fn live_query_metrics_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let Some(connections) = context.function_client.connections() else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    for (id, metrics) in connections.live_metrics() {
        for (name, value) in metrics.by_name() {
            let value = match value {
                LiveValue::Count(count) => Value::ubigint(count),
                LiveValue::Seconds(seconds) => Value::double(seconds),
            };
            rows.push(vec![
                Value::ubigint(id),
                Value::varchar(name),
                value.default_cast_as(&LogicalType::variant())?,
            ]);
        }
    }
    Ok(rows)
}

/// `duckdb_approx_database_count()`: the number of attached database files
/// (`DatabasePathManager::ApproxDatabaseCount`; in-memory databases have no path).
fn database_count_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let count = context
        .catalogs
        .iter()
        .filter(|catalog| {
            catalog
                .attach_info()
                .is_some_and(|info| !info.path.is_empty() && info.path != ":memory:")
        })
        .count();
    Ok(vec![vec![Value::ubigint(count as u64)]])
}

const FUNCTION_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", varchar),
    ("schema_name", varchar),
    ("function_name", varchar),
    ("alias_of", varchar),
    ("function_type", varchar),
    ("description", varchar),
    ("comment", varchar),
    ("tags", string_map),
    ("return_type", varchar),
    ("parameters", varchar_list),
    ("parameter_types", varchar_list),
    ("varargs", varchar),
    ("macro_definition", varchar),
    ("has_side_effects", boolean),
    ("internal", boolean),
    ("extension_name", varchar),
    ("function_oid", bigint),
    ("examples", varchar_list),
    ("stability", varchar),
    ("categories", varchar_list),
];

/// One overload as `duckdb_functions()` lists it (the `*Extractor` structs of DuckDB's
/// `duckdb_functions.cpp`).
struct FunctionRow {
    function_type: &'static str,
    return_type: Value,
    parameters: Vec<ByteString>,
    /// `None` for untyped macro parameters (NULL).
    parameter_types: Vec<Option<ByteString>>,
    varargs: Value,
    macro_definition: Value,
    has_side_effects: Value,
    stability: Value,
    /// The matching `FunctionDescription` (description, examples, categories).
    description: Option<roastedduck_function::function_descriptions::FunctionDescription>,
}

/// The names and types of the parameters of a table function or pragma overload, in the order
/// of its signature: the ones that accept a position, the keyword-only ones and the options.
fn constant_call_parameters(
    name: &str,
    kind: &str,
    arguments: &[LogicalType],
    keyword_only: &[roastedduck_function::KeywordParameter],
    options: &[(String, LogicalType)],
) -> (Vec<ByteString>, Vec<Option<ByteString>>) {
    let signature =
        roastedduck_function::function_descriptions::signature_parameters(name.as_bytes(), kind, arguments)
            .unwrap_or_default();
    let positional = arguments.iter().enumerate().map(|(index, ty)| {
        let name = signature.get(index).and_then(|parameter| parameter.name);
        let name = name.map_or_else(|| format!("col{index}").into(), ByteString::from);
        (name, Some(ty.to_bytes()))
    });
    let keywords = keyword_only
        .iter()
        .map(|parameter| (parameter.name.into(), Some(parameter.ty.to_bytes())));
    let options = options
        .iter()
        .map(|(name, ty)| (name.as_str().into(), Some(ty.to_bytes())));
    positional.chain(keywords).chain(options).unzip()
}

/// `GetFunctionDescriptionIndex` and `GetParameterNames`: the description of a built-in
/// overload with `arguments`, and its parameter names (`col<i>` beyond the described ones).
fn describe_overload(
    info: Option<&roastedduck_function::function_descriptions::FunctionInfo>,
    signature: Option<(&str, &str)>,
    arguments: &[LogicalType],
) -> (
    Vec<ByteString>,
    Option<roastedduck_function::function_descriptions::FunctionDescription>,
) {
    let description = info.and_then(|info| {
        roastedduck_function::function_descriptions::description_index(&info.descriptions, arguments)
            .map(|index| info.descriptions[index].clone())
    });
    if let Some((name, kind)) = signature
        && let Some(parameters) =
            roastedduck_function::function_descriptions::signature_parameters(name.as_bytes(), kind, arguments)
    {
        let names = parameters
            .iter()
            .enumerate()
            .map(|(index, parameter)| match parameter.name {
                Some(name) => name.into(),
                None => format!("col{index}").into(),
            })
            .collect();
        return (names, description);
    }
    let parameters = match &description {
        Some(description) if !description.parameter_names.is_empty() => (0..arguments.len())
            .map(|index| {
                description
                    .parameter_names
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| format!("col{index}"))
                    .into()
            })
            .collect(),
        _ => positional_names(arguments.len()),
    };
    (parameters, description)
}

/// `FunctionStabilityToValue`.
fn stability_value(stability: roastedduck_function::Stability) -> Result<Value> {
    text(match stability {
        roastedduck_function::Stability::Volatile => "VOLATILE",
        roastedduck_function::Stability::ConsistentWithinQuery => "CONSISTENT_WITHIN_QUERY",
        roastedduck_function::Stability::Consistent => "CONSISTENT",
    })
}

/// `col0, col1, ...`: the parameter names of built-in functions.
fn positional_names(count: usize) -> Vec<ByteString> {
    (0..count).map(|index| format!("col{index}").into()).collect()
}

/// The rows of a macro's overloads (`MacroExtractor` / `TableMacroExtractor`).
fn macro_rows(entry: &roastedduck_catalog::MacroEntry, table: bool) -> Result<Vec<FunctionRow>> {
    entry
        .macros
        .iter()
        .map(|function| {
            let parameters: Vec<ByteString> = function
                .parameters
                .iter()
                .map(|parameter| match &parameter.kind {
                    roastedduck_ast::ParsedExpressionKind::ColumnRef(column) => {
                        column.column_names.last().cloned().unwrap_or_default()
                    }
                    _ => parameter.to_sql_bytes(),
                })
                .collect();
            let parameter_types = (0..parameters.len())
                .map(|index| match function.types.get(index) {
                    Some(ty) if ty.id() != LogicalTypeId::Unknown => Some(ty.to_bytes()),
                    _ => None,
                })
                .collect();
            let macro_definition = match &function.kind {
                roastedduck_ast::MacroFunctionKind::Scalar(scalar) => text(scalar.expression.to_sql_bytes())?,
                roastedduck_ast::MacroFunctionKind::Table(table) => text(table.query_node.to_sql_bytes())?,
            };
            Ok(FunctionRow {
                function_type: if table { "table_macro" } else { "macro" },
                return_type: null_text(),
                parameters,
                parameter_types,
                varargs: null_text(),
                macro_definition,
                has_side_effects: Value::null(LogicalType::BOOLEAN),
                stability: null_text(),
                description: None,
            })
        })
        .collect()
}

/// The rows of one catalog entry, one per overload; `info` describes a built-in function.
fn entry_function_rows(
    entry: &CatalogEntry,
    info: Option<&roastedduck_function::function_descriptions::FunctionInfo>,
) -> Result<Vec<FunctionRow>> {
    let entry_name = String::from_utf8_lossy(entry.name().as_bytes()).into_owned();
    let builtin = entry.internal;
    let varargs =
        |varargs: Option<&LogicalType>| varargs.map_or_else(|| Ok(null_text()), |ty| text(ty.to_bytes()));
    match &entry.kind {
        EntryKind::ScalarFunction(set) => set
            .functions
            .iter()
            .map(|function| {
                let signature = builtin.then_some((entry_name.as_str(), "scalar"));
                let (parameters, description) = describe_overload(info, signature, &function.arguments);
                Ok(FunctionRow {
                    function_type: "scalar",
                    return_type: text(function.return_type.to_bytes())?,
                    parameters,
                    parameter_types: function.arguments.iter().map(|ty| Some(ty.to_bytes())).collect(),
                    varargs: varargs(function.varargs.as_ref())?,
                    macro_definition: null_text(),
                    has_side_effects: Value::boolean(
                        function.stability == roastedduck_function::Stability::Volatile,
                    ),
                    stability: stability_value(function.stability)?,
                    description,
                })
            })
            .collect(),
        EntryKind::AggregateFunction(set) => set
            .functions
            .iter()
            .map(|function| {
                let signature = builtin.then_some((entry_name.as_str(), "aggregate"));
                let (parameters, description) = describe_overload(info, signature, &function.arguments);
                Ok(FunctionRow {
                    function_type: "aggregate",
                    return_type: text(function.return_type.to_bytes())?,
                    parameters,
                    parameter_types: function.arguments.iter().map(|ty| Some(ty.to_bytes())).collect(),
                    varargs: varargs(function.varargs.as_ref())?,
                    macro_definition: null_text(),
                    has_side_effects: Value::boolean(false),
                    stability: stability_value(roastedduck_function::Stability::Consistent)?,
                    description,
                })
            })
            .collect(),
        EntryKind::TableFunction(set) => set
            .functions
            .iter()
            .map(|function| {
                let (parameters, parameter_types) = constant_call_parameters(
                    entry_name.as_str(),
                    "table",
                    &function.arguments,
                    &function.keyword_only,
                    &function.named_parameters,
                );
                Ok(FunctionRow {
                    function_type: "table",
                    return_type: null_text(),
                    parameters,
                    parameter_types,
                    varargs: varargs(function.varargs.as_ref())?,
                    macro_definition: null_text(),
                    has_side_effects: Value::null(LogicalType::BOOLEAN),
                    stability: null_text(),
                    description: None,
                })
            })
            .collect(),
        EntryKind::PragmaFunction(set) => set
            .functions
            .iter()
            .map(|function| {
                // `PragmaFunctionExtractor`.
                let (parameters, parameter_types) = constant_call_parameters(
                    entry_name.as_str(),
                    "pragma",
                    &function.arguments,
                    &[],
                    &function.named_parameters,
                );
                Ok(FunctionRow {
                    function_type: "pragma",
                    return_type: null_text(),
                    parameters,
                    parameter_types,
                    varargs: varargs(function.varargs.as_ref())?,
                    macro_definition: null_text(),
                    has_side_effects: Value::null(LogicalType::BOOLEAN),
                    stability: null_text(),
                    description: None,
                })
            })
            .collect(),
        EntryKind::WindowFunction(function) => Ok(vec![FunctionRow {
            function_type: "window",
            return_type: text(function.return_type.logical_type().to_bytes())?,
            parameters: function.parameters.iter().map(|(name, _)| (*name).into()).collect(),
            parameter_types: function
                .parameters
                .iter()
                .map(|(_, ty)| Some(ty.logical_type().to_bytes()))
                .collect(),
            varargs: null_text(),
            macro_definition: null_text(),
            has_side_effects: Value::boolean(false),
            stability: stability_value(roastedduck_function::Stability::Consistent)?,
            description: Some(roastedduck_function::function_descriptions::FunctionDescription {
                description: function.description.to_owned(),
                examples: function.examples.iter().map(|&text| text.to_owned()).collect(),
                categories: function.categories.iter().map(|&text| text.to_owned()).collect(),
                ..Default::default()
            }),
        }]),
        EntryKind::Macro(macro_entry) => macro_rows(macro_entry, false),
        EntryKind::TableMacro(macro_entry) => macro_rows(macro_entry, true),
        _ => Ok(Vec::new()),
    }
}

/// `duckdb_functions()` (`DuckDBFunctionsFunction`): every function overload of every
/// schema.
fn function_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    let list = |values: Vec<ByteString>| -> Result<Value> {
        Ok(Value::list(
            LogicalType::VARCHAR,
            values.into_iter().map(text).collect::<Result<_>>()?,
        ))
    };
    let mut rows = Vec::new();
    let mut push = |catalog_name: &[u8],
                    catalog_oid: u64,
                    schema_name: &[u8],
                    name: &[u8],
                    alias_of: Option<&[u8]>,
                    internal: bool,
                    extension_name: &[u8],
                    function_oid: u64,
                    comment: &Value,
                    row: FunctionRow|
     -> Result<()> {
        let description = row.description.unwrap_or_default();
        rows.push(vec![
            text(catalog_name)?,
            text(catalog_oid.to_string())?,
            text(schema_name)?,
            text(name)?,
            alias_of
                .filter(|alias_of| *alias_of != name)
                .map_or_else(|| Ok(null_text()), text)?,
            text(row.function_type)?,
            if description.description.is_empty() {
                null_text()
            } else {
                text(description.description)?
            },
            comment_text(comment)?,
            empty_map(),
            row.return_type,
            list(row.parameters)?,
            Value::list(
                LogicalType::VARCHAR,
                row.parameter_types
                    .into_iter()
                    .map(|ty| ty.map_or_else(|| Ok(null_text()), text))
                    .collect::<Result<_>>()?,
            ),
            row.varargs,
            row.macro_definition,
            row.has_side_effects,
            Value::boolean(internal),
            optional_text(extension_name)?,
            oid(function_oid),
            list(description.examples.into_iter().map(Into::into).collect())?,
            row.stability,
            list(description.categories.into_iter().map(Into::into).collect())?,
        ]);
        Ok(())
    };
    for (catalog, _, schema) in schemas(context)? {
        let Some(contents) = schema_contents(&schema) else {
            continue;
        };
        let mut entries = contents.functions.scan(&context.transaction);
        entries.extend(contents.table_functions.scan(&context.transaction));
        entries.extend(contents.pragma_functions.scan(&context.transaction));
        // `std::sort` by DuckDB's `CatalogType` value; a stable sort keeps the scan order.
        entries.sort_by_key(|entry| match entry.catalog_type() {
            roastedduck_catalog::CatalogType::TableFunction => 25,
            roastedduck_catalog::CatalogType::ScalarFunction => 26,
            roastedduck_catalog::CatalogType::AggregateFunction => 27,
            roastedduck_catalog::CatalogType::PragmaFunction => 28,
            roastedduck_catalog::CatalogType::Macro => 30,
            roastedduck_catalog::CatalogType::TableMacro => 31,
            roastedduck_catalog::CatalogType::WindowFunction => 32,
            _ => 99,
        });
        for entry in entries {
            // Built-in scalar and aggregate functions carry their function list entry.
            let info = (entry.internal
                && matches!(
                    entry.kind,
                    EntryKind::ScalarFunction(_) | EntryKind::AggregateFunction(_)
                ))
            .then(|| roastedduck_function::function_descriptions::function_info(entry.name()))
            .flatten();
            for row in entry_function_rows(&entry, info.as_ref())? {
                push(
                    &catalog.name(),
                    catalog.oid(),
                    schema.name(),
                    entry.name(),
                    match &entry.kind {
                        EntryKind::WindowFunction(function) => function.alias_of.map(str::as_bytes),
                        _ => info
                            .as_ref()
                            .filter(|_| !overloaded_by_an_extension(entry.name().as_bytes()))
                            .map(|info| info.alias_of.as_bytes()),
                    },
                    entry.internal,
                    &entry.extension_name,
                    entry.oid,
                    &entry.comment,
                    row,
                )?;
            }
        }
    }
    Ok(rows)
}

/// Aliases to which an extension built into DuckDB adds overloads when it loads (ICU, and
/// the core functions for `&&`): the altered catalog entry no longer names the function it
/// is an alias of (`ScalarFunctionCatalogEntry::AlterEntry`).
fn overloaded_by_an_extension(name: &[u8]) -> bool {
    matches!(name, b"&&" | b"datediff" | b"datepart" | b"datesub" | b"datetrunc")
}

const TYPE_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("type_oid", bigint),
    ("type_name", varchar),
    ("type_size", bigint),
    ("logical_type", varchar),
    ("type_category", varchar),
    ("comment", varchar),
    ("tags", string_map),
    ("internal", boolean),
    ("extension_name", varchar),
    ("labels", varchar_list),
    ("parameters", varchar_list),
    ("parameter_types", varchar_list),
    ("varargs", varchar),
];

/// The `type_category` of `duckdb_types()`.
fn type_category(id: LogicalTypeId) -> Option<&'static str> {
    use LogicalTypeId as L;
    Some(match id {
        L::TinyInt
        | L::SmallInt
        | L::Integer
        | L::BigInt
        | L::Decimal
        | L::Float
        | L::Double
        | L::UTinyInt
        | L::USmallInt
        | L::UInteger
        | L::UBigInt
        | L::HugeInt
        | L::UHugeInt => "NUMERIC",
        L::Date
        | L::Time
        | L::TimeNs
        | L::TimestampSec
        | L::TimestampMs
        | L::Timestamp
        | L::TimestampNs
        | L::Interval
        | L::TimeTz
        | L::TimestampTz
        | L::TimestampTzNs => "DATETIME",
        L::Char | L::Varchar => "STRING",
        L::Boolean => "BOOLEAN",
        L::Struct | L::List | L::Array | L::Map | L::Union => "COMPOSITE",
        L::Variant => "VARIANT",
        _ => return None,
    })
}

/// `duckdb_types()`: the builtin types of every catalog's `main` schema (DuckDB's
/// `DefaultTypeGenerator` entries) and the user types, by name within each schema. A
/// builtin type's oid is its type id, listed once.
fn type_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    struct TypeRow {
        name: ByteString,
        ty: LogicalType,
        internal: bool,
        extension_name: ByteString,
        oid: u64,
        comment: Value,
    }
    let mut rows = Vec::new();
    let mut seen_oids = std::collections::HashSet::new();
    for (catalog, schema_key, schema) in schemas(context)? {
        let mut types: Vec<TypeRow> = Vec::new();
        for entry in catalog.scan_entries(
            &context.function_client,
            &context.transaction,
            roastedduck_catalog::CatalogType::Type,
            &schema_key,
        )? {
            if let EntryKind::Type(ty) = &entry.kind {
                types.push(TypeRow {
                    name: entry.name().to_owned(),
                    ty: ty.user_type.clone(),
                    internal: entry.internal,
                    extension_name: entry.extension_name.clone(),
                    oid: if entry.internal {
                        u64::from(ty.user_type.id() as u8)
                    } else {
                        entry.oid
                    },
                    comment: entry.comment.clone(),
                });
            }
        }
        // The catalog orders entries by their upper-cased names.
        types.sort_by_cached_key(|row| row.name.iter().map(u8::to_ascii_uppercase).collect::<Vec<_>>());
        for row in types {
            let physical = row.ty.physical_type();
            let size = if physical == roastedduck_types::PhysicalType::Invalid {
                Value::null(LogicalType::BIGINT)
            } else {
                count(physical.size())
            };
            let labels = row.ty.enum_values().map_or_else(
                || Ok(Value::null(LogicalType::list(LogicalType::VARCHAR))),
                |values| {
                    Ok(Value::list(
                        LogicalType::VARCHAR,
                        values.iter().map(text).collect::<Result<_>>()?,
                    ))
                },
            )?;
            // One row per way to write the type; a type without modifiers has one.
            let mut signatures = if row.internal {
                roastedduck_types::builtin_type_signatures(&row.name)
            } else {
                Vec::new()
            };
            if signatures.is_empty() {
                signatures.push(roastedduck_types::TypeSignature {
                    parameters: Vec::new(),
                    varargs: None,
                });
            }
            for signature in signatures {
                let type_oid = if seen_oids.insert(row.oid) {
                    oid(row.oid)
                } else {
                    Value::null(LogicalType::BIGINT)
                };
                let texts = |values: Result<Vec<Value>>| -> Result<Value> {
                    Ok(Value::list(LogicalType::VARCHAR, values?))
                };
                rows.push(vec![
                    text(&*catalog.name())?,
                    oid(catalog.oid()),
                    text(schema.name())?,
                    oid(schema.oid),
                    type_oid,
                    text(&row.name)?,
                    size.clone(),
                    text(row.ty.id().name())?,
                    type_category(row.ty.id()).map_or_else(|| Ok(null_text()), text)?,
                    comment_text(&row.comment)?,
                    empty_map(),
                    Value::boolean(row.internal),
                    optional_text(&row.extension_name)?,
                    labels.clone(),
                    texts(signature.parameters.iter().map(|(name, _)| text(*name)).collect())?,
                    texts(
                        signature
                            .parameters
                            .iter()
                            .map(|(_, ty)| text(ty.to_bytes()))
                            .collect(),
                    )?,
                    signature
                        .varargs
                        .map_or_else(|| Ok(null_text()), |ty| text(ty.to_bytes()))?,
                ]);
            }
        }
    }
    Ok(rows)
}

/// The secret manager of the database a call is bound in.
fn secret_manager(context: &ClientContext) -> Result<&crate::secrets::SecretManager> {
    crate::database::instance_state(context)
        .map(|state| state.secrets.as_ref())
        .map_err(|_| Error::internal("secret functions bound without a secret manager"))
}

const SECRET_COLUMNS: Columns = &[
    ("name", varchar),
    ("type", varchar),
    ("provider", varchar),
    ("persistent", boolean),
    ("storage", varchar),
    ("scope", varchar_list),
    ("secret_string", varchar),
];

#[derive(Debug)]
struct SecretsData {
    manager: Arc<crate::secrets::SecretManager>,
    client: Arc<roastedduck_function::FunctionClient>,
    redact: bool,
}
impl FunctionData for SecretsData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `duckdb_secrets(redact := true)` (`DuckDBSecretsFunction`).
fn secrets_function() -> TableFunctionSet {
    let mut function = TableFunction::new("duckdb_secrets", Vec::new()).with_bind(|input| {
        let context = client_context(input)?;
        let mut redact = true;
        for (name, value) in input.named_parameters {
            if name.eq_ignore_ascii_case("redact") {
                if value.is_null() {
                    return Err(Error::invalid_input("Cannot use NULL as argument for redact"));
                }
                redact = value.as_bool().unwrap_or(true);
            }
        }
        let allow_unredacted = context.config.allow_unredacted_secrets;
        if !redact && !allow_unredacted {
            return Err(Error::invalid_input("Displaying unredacted secrets is disabled"));
        }
        let types: Vec<LogicalType> = SECRET_COLUMNS.iter().map(|(_, ty)| ty()).collect();
        Ok(TableFunctionBindOutput {
            return_types: types.clone(),
            names: SECRET_COLUMNS.iter().map(|(name, _)| (*name).into()).collect(),
            bind_data: Some(Arc::new(SecretsData {
                manager: Arc::clone(&crate::database::instance_state(context)?.secrets),
                client: Arc::clone(&context.function_client),
                redact,
            })),
        })
    });
    function.named_parameters = vec![("redact".to_owned(), LogicalType::BOOLEAN)];
    let function = function.with_scan(|bind_data, _, state, chunk| {
        let data = bind_data
            .and_then(|data| data.as_any().downcast_ref::<SecretsData>())
            .ok_or_else(|| Error::internal("secret scan without bind data"))?;
        if state.local.is_none() {
            let transaction = data
                .client
                .active_transaction()
                .and_then(|transaction| transaction.downcast::<roastedduck_storage::Transaction>().ok());
            let mut rows = Vec::new();
            for entry in data.manager.all_secrets_in(transaction.as_deref())? {
                let secret = &entry.secret;
                rows.push(vec![
                    text(&secret.name)?,
                    text(&secret.secret_type)?,
                    text(&secret.provider)?,
                    Value::boolean(entry.persistent),
                    text(&entry.storage)?,
                    Value::list(
                        LogicalType::VARCHAR,
                        secret.scope.iter().map(text).collect::<Result<_>>()?,
                    ),
                    text(secret.to_display_string(data.redact)?)?,
                ]);
            }
            state.local = Some(Box::new(Rows {
                types: SECRET_COLUMNS.iter().map(|(_, ty)| ty()).collect(),
                rows,
            }));
        }
        let rows = state
            .local
            .as_ref()
            .and_then(|data| data.downcast_ref::<Rows>())
            .ok_or_else(|| Error::internal("secret scan without rows"))?;
        scan_row_values(rows, &mut state.position, chunk)
    });
    let mut set = TableFunctionSet::new("duckdb_secrets");
    set.add(function);
    set
}

/// `which_secret(path, type)` (`WhichSecretFunction`): the secret a file would use.
fn which_secret_function() -> TableFunctionSet {
    const COLUMNS: Columns = &[("name", varchar), ("persistent", varchar), ("storage", varchar)];
    let function = TableFunction::new("which_secret", vec![LogicalType::VARCHAR, LogicalType::VARCHAR])
        .with_bind(|input| {
            let context = client_context(input)?;
            let argument = |index: usize| -> Result<String> {
                input
                    .inputs
                    .get(index)
                    .filter(|value| !value.is_null())
                    .map(Value::to_varchar)
                    .transpose()
                    .map(Option::unwrap_or_default)
            };
            let path = argument(0)?;
            let secret_type = argument(1)?;
            let mut rows = Vec::new();
            if let Some(entry) = secret_manager(context)?.lookup_secret(&path, &secret_type)? {
                rows.push(vec![
                    text(&entry.secret.name)?,
                    text(if entry.persistent {
                        "PERSISTENT"
                    } else {
                        "TEMPORARY"
                    })?,
                    text(&entry.storage)?,
                ]);
            }
            let types: Vec<LogicalType> = COLUMNS.iter().map(|(_, ty)| ty()).collect();
            Ok(TableFunctionBindOutput {
                return_types: types.clone(),
                names: COLUMNS.iter().map(|(name, _)| (*name).into()).collect(),
                bind_data: Some(Arc::new(Rows { types, rows })),
            })
        })
        .with_scan(|bind_data, _, state, chunk| scan_rows(bind_data, state, chunk));
    let mut set = TableFunctionSet::new("which_secret");
    set.add(function);
    set
}

const CONSTRAINT_COLUMNS: Columns = &[
    ("database_name", varchar),
    ("database_oid", bigint),
    ("schema_name", varchar),
    ("schema_oid", bigint),
    ("table_name", varchar),
    ("table_oid", bigint),
    ("constraint_index", bigint),
    ("constraint_type", varchar),
    ("constraint_text", varchar),
    ("expression", varchar),
    ("constraint_column_indexes", bigint_list),
    ("constraint_column_names", varchar_list),
    ("constraint_name", varchar),
    ("referenced_table", varchar),
    ("referenced_column_names", varchar_list),
];

/// The column names a CHECK expression references (`ExtractReferencedColumns`).
struct ColumnNames<'a> {
    table: &'a [u8],
    names: Vec<ByteString>,
}

impl roastedduck_ast::visit::VisitorMut for ColumnNames<'_> {
    fn visit_expression(&mut self, expression: &mut roastedduck_ast::ParsedExpression) {
        use roastedduck_ast::{LambdaSyntaxType, ParsedExpressionKind};
        match &expression.kind {
            // CHECK disallows column captures in lambdas. The arrow form
            // can be a JSON operator, so still visit both of its operands.
            ParsedExpressionKind::Lambda(lambda) if lambda.syntax_type == LambdaSyntaxType::LambdaKeyword => {
            }
            ParsedExpressionKind::ColumnRef(column) => {
                let position = column.column_name_index(self.table);
                self.names.extend(column.column_names.get(position).cloned());
            }
            _ => roastedduck_ast::visit::walk_expression(self, expression),
        }
    }
}

/// `duckdb_constraints()` (`DuckDBConstraintsFunction`): the constraints of every table,
/// tables ordered by name within each schema.
fn constraint_rows(context: &ClientContext) -> Result<Vec<Vec<Value>>> {
    use roastedduck_ast::Constraint;
    let mut rows = Vec::new();
    let mut constraint_index = 0i64;
    let list = |ty: LogicalType, values: Vec<Value>| Value::list(ty, values);
    for (catalog, schema_key, schema) in schemas(context)? {
        let mut tables: Vec<_> = catalog
            .scan_entries(
                &context.function_client,
                &context.transaction,
                roastedduck_catalog::CatalogType::Table,
                &schema_key,
            )?
            .into_iter()
            .filter(|entry| matches!(entry.kind, EntryKind::Table(_)))
            .collect();
        tables.sort_by(|left, right| left.name().cmp(right.name()));
        for entry in tables {
            let EntryKind::Table(table) = &entry.kind else {
                continue;
            };
            let column_index = |name: &[u8]| {
                table
                    .columns
                    .iter()
                    .position(|column| column.name.eq_ignore_ascii_case(name))
                    .ok_or_else(|| {
                        Error::internal(roastedduck_common::byte_format!(
                            "Column with name {} does not exist",
                            name
                        ))
                    })
            };
            for constraint in &table.constraints {
                // `GetExtraConstraintInfo`.
                let mut indexes: Vec<usize> = Vec::new();
                let mut names: Vec<ByteString> = Vec::new();
                let mut referenced_table = ByteString::new();
                let mut referenced_columns: Vec<ByteString> = Vec::new();
                let (constraint_type, suffix) = match constraint {
                    Constraint::Check(check) => {
                        let mut visitor = ColumnNames { table: entry.name(), names: Vec::new() };
                        let mut expression = (*check.expression).clone();
                        roastedduck_ast::visit::VisitorMut::visit_expression(&mut visitor, &mut expression);
                        names = visitor.names;
                        ("CHECK", "check")
                    }
                    Constraint::NotNull(not_null) => {
                        indexes.push(usize::try_from(not_null.index.0).unwrap_or(usize::MAX));
                        ("NOT NULL", "not_null")
                    }
                    Constraint::Unique(unique) => {
                        if unique.index.0 == u64::MAX {
                            names.clone_from(&unique.columns);
                        } else {
                            indexes.push(usize::try_from(unique.index.0).unwrap_or(usize::MAX));
                        }
                        if unique.is_primary_key {
                            ("PRIMARY KEY", "pkey")
                        } else {
                            ("UNIQUE", "key")
                        }
                    }
                    Constraint::ForeignKey(fk) => {
                        if fk.fk_type == roastedduck_ast::ForeignKeyType::FkTypePrimaryKeyTable {
                            // Covered by the PRIMARY KEY and UNIQUE entries.
                            continue;
                        }
                        referenced_columns.clone_from(&fk.pk_columns);
                        referenced_table.clone_from(&fk.table);
                        names.clone_from(&fk.fk_columns);
                        ("FOREIGN KEY", "fkey")
                    }
                };
                if indexes.is_empty() {
                    indexes = names
                        .iter()
                        .map(|name| column_index(name))
                        .collect::<Result<_>>()?;
                } else {
                    names = indexes
                        .iter()
                        .map(|&index| {
                            table
                                .columns
                                .get(index)
                                .map(|column| column.name.clone())
                                .unwrap_or_default()
                        })
                        .collect();
                }
                // `GetConstraintName`.
                let mut constraint_name = entry.name().to_owned();
                constraint_name.push(b'_');
                for column in names.iter().chain(&referenced_columns) {
                    for byte in column.iter() {
                        constraint_name.push(byte.to_ascii_lowercase());
                    }
                    constraint_name.push(b'_');
                }
                constraint_name.push_bytes(suffix.as_bytes());
                let expression = match constraint {
                    Constraint::Check(check) => text(check.expression.to_sql_bytes())?,
                    _ => null_text(),
                };
                rows.push(vec![
                    text(&*catalog.name())?,
                    oid(catalog.oid()),
                    text(schema.name())?,
                    oid(schema.oid),
                    text(entry.name())?,
                    oid(entry.oid),
                    Value::bigint(constraint_index),
                    text(constraint_type)?,
                    text(constraint.to_sql())?,
                    expression,
                    list(LogicalType::BIGINT, indexes.into_iter().map(count).collect()),
                    list(
                        LogicalType::VARCHAR,
                        names.into_iter().map(text).collect::<Result<_>>()?,
                    ),
                    text(constraint_name)?,
                    if referenced_table.is_empty() {
                        null_text()
                    } else {
                        text(referenced_table)?
                    },
                    list(
                        LogicalType::VARCHAR,
                        referenced_columns.into_iter().map(text).collect::<Result<_>>()?,
                    ),
                ]);
                constraint_index += 1;
            }
        }
    }
    Ok(rows)
}

const STORAGE_INFO_COLUMNS: Columns = &[
    ("row_group_id", bigint),
    ("column_name", varchar),
    ("column_id", bigint),
    ("column_path", varchar),
    ("segment_id", bigint),
    ("segment_type", varchar),
    ("start", bigint),
    ("count", bigint),
    ("compression", varchar),
    ("stats", LogicalType::variant),
    ("has_updates", boolean),
    ("persistent", boolean),
    ("block_id", bigint),
    ("block_offset", bigint),
    // Only with `include_segment_info` (2.0.1 `PragmaStorageInfoBind`).
    ("segment_info", varchar),
    ("additional_block_ids", bigint_list),
];

/// `pragma_storage_info(name, include_segment_info := ..., loaded_segments_only := ...)`
/// (2.0.1 `PragmaStorageInfoBind` / `PragmaStorageInfoFunction`): every segment of a
/// table; the `segment_info` column only with `include_segment_info`.
fn storage_info_function() -> TableFunctionSet {
    let mut function = TableFunction::new("pragma_storage_info", vec![LogicalType::VARCHAR]).with_bind(|input| {
        let context = client_context(input)?;
        let mut options = roastedduck_storage::table::ColumnSegmentInfoScanOptions::default();
        for (name, value) in input.named_parameters {
            let flag = if name.eq_ignore_ascii_case("include_segment_info") {
                &mut options.include_segment_info
            } else if name.eq_ignore_ascii_case("loaded_segments_only") {
                &mut options.loaded_segments_only
            } else {
                continue;
            };
            if value.is_null() {
                return Err(Error::invalid_input(format!(
                    "Cannot use NULL as argument for {}",
                    String::from_utf8_lossy(name.as_ref())
                )));
            }
            *flag = value.as_bool().unwrap_or(false);
        }
        let argument = input
            .inputs
            .first()
            .filter(|value| !value.is_null())
            .map(Value::to_varchar)
            .transpose()?
            .unwrap_or_default();
        let columns: Vec<_> = STORAGE_INFO_COLUMNS
            .iter()
            .filter(|(name, _)| options.include_segment_info || *name != "segment_info")
            .collect();
        let mut rows = storage_info_rows(context, &argument, options)?;
        if !options.include_segment_info {
            let position = STORAGE_INFO_COLUMNS
                .iter()
                .position(|(name, _)| *name == "segment_info")
                .unwrap_or_default();
            for row in &mut rows {
                row.remove(position);
            }
        }
        let types: Vec<LogicalType> = columns.iter().map(|(_, ty)| ty()).collect();
        Ok(TableFunctionBindOutput {
            return_types: types.clone(),
            names: columns.iter().map(|(name, _)| (*name).into()).collect(),
            bind_data: Some(Arc::new(Rows { types, rows })),
        })
    });
    function.named_parameters = vec![
        ("include_segment_info".to_owned(), LogicalType::BOOLEAN),
        ("loaded_segments_only".to_owned(), LogicalType::BOOLEAN),
    ];
    let mut set = TableFunctionSet::new("pragma_storage_info");
    set.add(function.with_scan(|bind_data, _, state, chunk| scan_rows(bind_data, state, chunk)));
    set
}

/// The rows of `pragma_storage_info(name)`, with every column of [`STORAGE_INFO_COLUMNS`].
fn storage_info_rows(
    context: &ClientContext,
    name: &str,
    options: roastedduck_storage::table::ColumnSegmentInfoScanOptions,
) -> Result<Vec<Vec<Value>>> {
    // `QualifiedName::TryParse` (2.0.1 `PragmaStorageInfoBind`).
    let (catalog, schema, table) = crate::sequence::try_parse_qualified_name(name)?;
    let (catalog, schema) = context.bind_schema_or_catalog(&catalog, &schema)?;
    let found = context
        .get_entry(
            &catalog,
            &schema,
            roastedduck_catalog::CatalogType::Table,
            &table,
            false,
        )?
        .ok_or_else(|| {
            Error::catalog(roastedduck_common::byte_format!(
                "Table with name {table} does not exist!"
            ))
        })?;
    let EntryKind::Table(entry) = &found.entry.kind else {
        // `Catalog::GetEntry<TableCatalogEntry>`.
        return Err(Error::catalog(roastedduck_common::byte_format!(
            "{table} is not an table"
        )));
    };
    let Some(storage) = &entry.storage else {
        return Ok(Vec::new());
    };
    let big = |value: u64| Value::bigint(i64::try_from(value).unwrap_or(i64::MAX));
    let mut rows = Vec::new();
    for info in storage.row_groups().column_segment_info(options)? {
        let column_name = entry
            .physical_to_logical(usize::try_from(info.column_id).unwrap_or(usize::MAX))
            .and_then(|logical| entry.columns.get(logical))
            .map(|column| column.name.clone())
            .unwrap_or_default();
        let (block_id, block_offset, additional) = if info.persistent {
            (
                Value::bigint(info.block_id),
                big(info.block_offset),
                Value::list(
                    LogicalType::BIGINT,
                    info.additional_blocks
                        .iter()
                        .map(|&block| Value::bigint(block))
                        .collect(),
                ),
            )
        } else {
            (
                Value::null(LogicalType::BIGINT),
                Value::null(LogicalType::BIGINT),
                Value::null(bigint_list()),
            )
        };
        rows.push(vec![
            big(info.row_group_index),
            text(column_name)?,
            big(info.column_id),
            text(info.column_path)?,
            big(info.segment_idx),
            text(info.segment_type)?,
            big(info.segment_start),
            big(info.segment_count),
            text(info.compression_type)?,
            // 2.0.1: the `ToStruct()` statistics as a VARIANT.
            roastedduck_types::variant::encode_value(&info.segment_stats)?
                .unwrap_or_else(|| Value::null(LogicalType::variant())),
            Value::boolean(info.has_updates),
            Value::boolean(info.persistent),
            block_id,
            block_offset,
            text(info.segment_info)?,
            additional,
        ]);
    }
    Ok(rows)
}

const METADATA_INFO_COLUMNS: Columns = &[
    ("block_id", bigint),
    ("total_blocks", bigint),
    ("free_blocks", bigint),
    ("free_list", bigint_list),
];

/// The rows of `pragma_metadata_info` for the catalog called `name`
/// (`PragmaMetadataInfoFunction`).
fn metadata_info_rows(context: &ClientContext, name: &[u8]) -> Result<Vec<Vec<Value>>> {
    let catalog = context.catalog(name).ok_or_else(|| {
        Error::binder(roastedduck_common::byte_format!(
            "Catalog \"{name}\" does not exist!"
        ))
    })?;
    if catalog.attach_info().is_none() {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "Database \"{name}\" does not have storage"
        )));
    }
    let as_bigint = |value: u64| Value::bigint(i64::try_from(value).unwrap_or(i64::MAX));
    Ok(catalog
        .metadata_info()
        .into_iter()
        .map(|block| {
            vec![
                Value::bigint(block.block_id),
                as_bigint(block.total_blocks),
                as_bigint(block.free_list.len() as u64),
                Value::list(
                    LogicalType::BIGINT,
                    block.free_list.into_iter().map(as_bigint).collect(),
                ),
            ]
        })
        .collect())
}

/// `pragma_metadata_info([database])`: the metadata blocks of the default or the given
/// database (`PragmaMetadataInfoBind`).
fn metadata_info_functions() -> TableFunctionSet {
    let name = "pragma_metadata_info";
    let mut set = rows_function(name, METADATA_INFO_COLUMNS, |context| {
        metadata_info_rows(context, &context.default_catalog())
    });
    set.add(
        TableFunction::new(name, vec![LogicalType::VARCHAR])
            .with_bind(move |input| {
                let context = client_context(input)?;
                let database = match input.inputs.first() {
                    Some(value) if value.is_null() => {
                        return Err(Error::binder(
                            "Database argument for pragma_metadata_info cannot be NULL",
                        ));
                    }
                    Some(value) => value.to_varchar_bytes()?,
                    None => context.default_catalog(),
                };
                let types: Vec<LogicalType> = METADATA_INFO_COLUMNS.iter().map(|(_, ty)| ty()).collect();
                let rows = metadata_info_rows(context, &database)?;
                Ok(TableFunctionBindOutput {
                    return_types: types.clone(),
                    names: METADATA_INFO_COLUMNS
                        .iter()
                        .map(|(name, _)| (*name).into())
                        .collect(),
                    bind_data: Some(Arc::new(Rows { types, rows })),
                })
            })
            .with_scan(|bind_data, _, state, chunk| scan_rows(bind_data, state, chunk)),
    );
    set
}

/// The `pragma_*` table functions.
pub(crate) fn pragma_table_functions() -> Vec<TableFunctionSet> {
    vec![
        rows_function_with_name("pragma_table_info", TABLE_INFO_COLUMNS, table_info_rows),
        storage_info_function(),
        rows_function("pragma_database_size", DATABASE_SIZE_COLUMNS, database_size_rows),
        metadata_info_functions(),
        rows_function_with_name("pragma_show", SHOW_COLUMNS, show_rows),
        rows_function("pragma_version", VERSION_COLUMNS, version_rows),
        rows_function("pragma_platform", PLATFORM_COLUMNS, platform_rows),
        rows_function("pragma_user_agent", USER_AGENT_COLUMNS, user_agent_rows),
        init_rows_function("duckdb_extensions", EXTENSIONS_COLUMNS, extensions_rows),
        init_rows_function("duckdb_grammar_extensions", GRAMMAR_COLUMNS, grammar_rows),
        grammar_function("add_grammar_extension", true),
        grammar_function("remove_grammar_extension", false),
    ]
}

/// The search path entries of the calling connection.
#[derive(Debug)]
struct SearchPath(Vec<(ByteString, roastedduck_ast::SchemaKey)>);

impl FunctionData for SearchPath {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// `in_search_path(database, schema)`: whether the pair is on the connection's search path.
fn in_search_path_function() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "in_search_path",
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
        LogicalType::BOOLEAN,
        |args: &DataChunk, state: &mut FunctionState, result: &mut Vector| {
            let path = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<SearchPath>())
                .ok_or_else(|| Error::internal("in_search_path without bind data"))?;
            let count = args.len();
            let databases = args.column(0).flattened(count);
            let schemas = args.column(1).flattened(count);
            let mut output = Vector::flat(LogicalType::BOOLEAN, count.max(1));
            for row in 0..count {
                let database = databases.get_value(row);
                let schema = schemas.get_value(row);
                let value = if database.is_null() || schema.is_null() {
                    Value::null(LogicalType::BOOLEAN)
                } else {
                    let database = database.to_varchar_bytes()?;
                    let schema = schema.to_varchar_bytes()?;
                    // `SchemaInSearchPath` compares `GetSchemaName()`: a nested schema by its
                    // path, written as a qualified name.
                    Value::boolean(path.0.iter().any(|(c, s)| {
                        c.eq_ignore_ascii_case(&database) && s.display().eq_ignore_ascii_case(&schema)
                    }))
                };
                output.set_value(row, &value)?;
            }
            *result = output;
            Ok(())
        },
    )
    .with_bind(|_, input| {
        let context = input
            .binder
            .and_then(|binder| binder.downcast_ref::<ClientContext>())
            .ok_or_else(|| Error::internal("in_search_path bound without a client context"))?;
        Ok(Some(
            Arc::new(SearchPath(context.full_search_path())) as Arc<dyn FunctionData>
        ))
    });
    function.stability = Stability::ConsistentWithinQuery;
    let mut set = ScalarFunctionSet::new("in_search_path");
    set.add(function);
    set
}

/// The built-in pragmas (DuckDB's `PragmaFunctions::RegisterFunction` and
/// `PragmaQueries::RegisterFunction`); extensions add their own.
pub(crate) fn builtin_pragma_functions() -> Vec<PragmaFunctionSet> {
    let varchar = || LogicalType::VARCHAR;
    let statements = [
        "enable_profile",
        "enable_profiling",
        "disable_profile",
        "disable_profiling",
        "enable_verification",
        "disable_verification",
        "verify_parallelism",
        "disable_verify_parallelism",
        "enable_object_cache",
        "disable_object_cache",
        "enable_optimizer",
        "disable_optimizer",
        "force_checkpoint",
        "enable_progress_bar",
        "disable_progress_bar",
        "enable_print_progress_bar",
        "disable_print_progress_bar",
        "enable_checkpoint_on_shutdown",
        "disable_checkpoint_on_shutdown",
    ];
    // `PragmaQueries::RegisterFunction`: pragmas that stand for a query.
    let query_statements = [
        "show_tables",
        "show_tables_expanded",
        "show_databases",
        "database_list",
        "collations",
        "version",
        "extension_versions",
        "platform",
        "database_size",
        "functions",
        "user_agent",
    ];
    let query_calls = [
        PragmaFunction::call("table_info", vec![varchar()]),
        PragmaFunction::call("storage_info", vec![varchar()]),
        PragmaFunction::call("metadata_info", Vec::new()),
        PragmaFunction::call("show", vec![varchar()]),
        PragmaFunction::call("import_database", vec![varchar()]),
        PragmaFunction::call("copy_database", vec![varchar(), varchar()]),
    ];
    statements
        .into_iter()
        .map(PragmaFunction::statement)
        .chain(
            query_statements
                .into_iter()
                .map(PragmaFunction::statement)
                .chain(query_calls)
                .map(PragmaFunction::with_query),
        )
        .map(PragmaFunctionSet::single)
        .collect()
}

/// The SQL a `PRAGMA` stands for (DuckDB's `PragmaQueries`), if it is one.
pub(crate) fn pragma_query(name: impl AsRef<[u8]>, parameters: &[Value]) -> Result<Option<String>> {
    let name = name.as_ref();
    let first = || -> Result<String> {
        parameters
            .first()
            .map(Value::to_varchar)
            .transpose()?
            .ok_or_else(|| {
                Error::invalid_input(roastedduck_common::byte_format!(
                    "PRAGMA {name} requires an argument"
                ))
            })
    };
    let quoted = |text: &str| format!("'{}'", text.replace('\'', "''"));
    Ok(Some(match name.to_ascii_lowercase().as_slice() {
        b"table_info" => format!("SELECT * FROM pragma_table_info({});", quoted(&first()?)),
        b"storage_info" => format!("SELECT * FROM pragma_storage_info({});", quoted(&first()?)),
        b"show_tables_expanded" => roastedduck_planner::SHOW_TABLES_EXPANDED.to_owned(),
        // `PragmaShowTables`: the statement itself (2.0.1 filters by schema object ids).
        b"show_tables" => "SHOW TABLES".to_owned(),
        b"show_databases" => {
            "SELECT database_name FROM duckdb_databases() WHERE NOT internal ORDER BY database_name;"
                .to_owned()
        }
        b"database_list" => "SELECT * FROM pragma_database_list;".to_owned(),
        b"database_size" => "SELECT * FROM pragma_database_size();".to_owned(),
        b"metadata_info" => "SELECT * FROM pragma_metadata_info();".to_owned(),
        b"collations" => "SELECT * FROM pragma_collations() ORDER BY 1".to_owned(),
        b"show" => format!("SELECT * FROM pragma_show({});", quoted(&first()?)),
        b"json_execute_serialized_sql" => {
            if parameters.first().is_some_and(Value::is_null) {
                return Err(Error::binder(
                    "json_execute_serialized_sql cannot execute NULL plan",
                ));
            }
            roastedduck_json::execute_serialized_sql_pragma(&first()?)?
        }
        b"enable_progress_bar" => "SET enable_progress_bar=true".to_owned(),
        b"disable_progress_bar" => "SET enable_progress_bar=false".to_owned(),
        b"enable_print_progress_bar" => "SET enable_progress_bar_print=true".to_owned(),
        b"disable_print_progress_bar" => "SET enable_progress_bar_print=false".to_owned(),
        b"enable_optimizer" => "SET SESSION enable_optimizer=true".to_owned(),
        b"disable_optimizer" => "SET SESSION enable_optimizer=false".to_owned(),
        b"version" => "SELECT * FROM pragma_version();".to_owned(),
        b"platform" => "SELECT * FROM pragma_platform();".to_owned(),
        b"extension_versions" => {
            "select extension_name, extension_version, install_mode, installed_from from \
                                 duckdb_extensions() where installed"
                .to_owned()
        }
        b"user_agent" => "SELECT * FROM pragma_user_agent()".to_owned(),
        b"functions" => {
            "SELECT function_name AS name, upper(function_type) AS type, parameter_types AS parameters, \
                        varargs, return_type, has_side_effects AS side_effects FROM duckdb_functions() WHERE \
                        function_type IN ('scalar', 'aggregate') ORDER BY 1;"
                .to_owned()
        }
        b"copy_database" => {
            let second = parameters
                .get(1)
                .map(Value::to_varchar)
                .transpose()?
                .ok_or_else(|| Error::invalid_input("PRAGMA copy_database requires two arguments"))?;
            let copy = format!(
                "COPY FROM DATABASE {} TO {}",
                roastedduck_ast::keyword::write_optionally_quoted(&first()?),
                roastedduck_ast::keyword::write_optionally_quoted(&second)
            );
            format!("{copy} (SCHEMA);\n{copy} (DATA);")
        }
        _ => return Ok(None),
    }))
}

#[cfg(test)]
mod error_mode_tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{EntryKind, LogicalType, schema_contents, schemas};

    /// Every scalar and aggregate overload of C++ DuckDB 2.0.1's catalog with its error mode
    /// (`kind schema name parameters varargs return fallible|-`), written by
    /// `scripts/function-error-modes/errmodes.cpp`.
    const DUCKDB_ERROR_MODES: &str = include_str!("../tests/fixtures/function_error_modes_2.0.1.tsv");

    fn signature(
        arguments: &[LogicalType],
        varargs: Option<&LogicalType>,
        return_type: &LogicalType,
    ) -> String {
        let text = |ty: &LogicalType| String::from_utf8_lossy(&ty.to_bytes()).into_owned();
        let parameters: Vec<String> = arguments.iter().map(text).collect();
        format!(
            "{}\t{}\t{}",
            parameters.join(","),
            varargs.map(text).unwrap_or_default(),
            text(return_type)
        )
    }

    /// Each overload as `(key, fallible)`, the key being the fixture's line without the mode.
    fn roastedduck_error_modes() -> Vec<(String, bool)> {
        let database = crate::Database::open_in_memory().expect("open");
        let mut connection = database.connect().expect("connect");
        connection.query("LOAD json").expect("load json");
        connection.query("LOAD icu").expect("load icu");
        connection.with_client_context(|context| {
            let mut lines = Vec::new();
            for (_, _, schema) in schemas(context).expect("schemas") {
                let Some(contents) = schema_contents(&schema) else {
                    continue;
                };
                let schema_name = String::from_utf8_lossy(schema.name()).into_owned();
                for entry in contents.functions.scan(&context.transaction) {
                    let name = String::from_utf8_lossy(entry.name()).into_owned();
                    match &entry.kind {
                        EntryKind::ScalarFunction(set) => {
                            for function in &set.functions {
                                let key = format!(
                                    "scalar\t{schema_name}\t{name}\t{}",
                                    signature(
                                        &function.arguments,
                                        function.varargs.as_ref(),
                                        &function.return_type
                                    )
                                );
                                lines.push((key, function.can_throw()));
                            }
                        }
                        EntryKind::AggregateFunction(set) => {
                            for function in &set.functions {
                                let key = format!(
                                    "aggregate\t{schema_name}\t{name}\t{}",
                                    signature(
                                        &function.arguments,
                                        function.varargs.as_ref(),
                                        &function.return_type
                                    )
                                );
                                lines.push((key, function.can_throw()));
                            }
                        }
                        _ => {}
                    }
                }
            }
            lines
        })
    }

    /// `BoundCastExpression::CastCanThrow` of C++ DuckDB 2.0.1 for every ordered pair of 52
    /// types (`source target throws|-`), from `scripts/function-error-modes/errmodes.cpp casts`.
    const DUCKDB_CAST_CAN_THROW: &str = include_str!("../tests/fixtures/cast_can_throw_2.0.1.tsv");

    /// Whether a cast can throw decides whether the filter holding it may enter a secure
    /// view: the rules agree with DuckDB 2.0.1's for every pair of types of the fixture.
    #[test]
    fn cast_can_throw_matches_duckdb() {
        let database = crate::Database::open_in_memory().expect("open");
        let mut connection = database.connect().expect("connect");
        connection.query("LOAD json").expect("load json");
        let mismatches = connection.with_client_context(|context| {
            let mut mismatches = Vec::new();
            for line in DUCKDB_CAST_CAN_THROW.lines() {
                let mut fields = line.split('\t');
                let (Some(source), Some(target), Some(expected)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    panic!("fixture line {line}");
                };
                let parse = |text: &str| {
                    roastedduck_csv::read_csv::transform_string_to_logical_type(context, text)
                        .unwrap_or_else(|error| panic!("type {text}: {error}"))
                };
                let can_throw =
                    roastedduck_function::cast::cast_can_throw(&parse(source), &parse(target), false);
                if can_throw != (expected == "throws") {
                    mismatches.push(format!("{source} -> {target}: roastedDuck {can_throw}"));
                }
            }
            mismatches
        });
        assert!(
            mismatches.is_empty(),
            "{} casts differ:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }

    /// Every overload roastedDuck shares with DuckDB 2.0.1 has its error mode
    /// (`SetFallible`), which decides where the optimizer may move a filter: a secure view's
    /// hidden rows must never reach a fallible filter. `ROASTEDDUCK_DUMP_ERROR_MODES=<path>`
    /// writes roastedDuck's own list.
    #[test]
    fn overload_error_modes_match_duckdb() {
        let mut expected: BTreeMap<&str, BTreeSet<bool>> = BTreeMap::new();
        // By `kind schema name`: the modes of all of the name's overloads, for overloads
        // whose signature roastedDuck spells differently (`ANY[]` for `T[]`, ...).
        let mut by_name: BTreeMap<String, BTreeSet<bool>> = BTreeMap::new();
        for line in DUCKDB_ERROR_MODES.lines() {
            let (key, mode) = line.rsplit_once('\t').expect("fixture line");
            expected.entry(key).or_default().insert(mode == "fallible");
            by_name
                .entry(key.splitn(4, '\t').take(3).collect::<Vec<_>>().join("\t"))
                .or_default()
                .insert(mode == "fallible");
        }
        let actual = roastedduck_error_modes();
        if let Ok(path) = std::env::var("ROASTEDDUCK_DUMP_ERROR_MODES") {
            let mut text: Vec<String> = actual
                .iter()
                .map(|(key, fallible)| format!("{key}\t{}", if *fallible { "fallible" } else { "-" }))
                .collect();
            text.sort();
            text.dedup();
            std::fs::write(path, text.join("\n") + "\n").expect("dump");
        }
        let mut mismatches = Vec::new();
        let mut shared = 0;
        for (key, fallible) in &actual {
            let name = key.splitn(4, '\t').take(3).collect::<Vec<_>>().join("\t");
            let modes = expected
                .get(key.as_str())
                .inspect(|_| shared += 1)
                .or_else(|| by_name.get(&name).filter(|modes| modes.len() == 1));
            if let Some(modes) = modes
                && !modes.contains(fallible)
            {
                mismatches.push(format!(
                    "{key}: roastedDuck {}",
                    if *fallible { "fallible" } else { "infallible" }
                ));
            }
        }
        assert!(shared > 2_400, "only {shared} overloads matched the fixture");
        assert!(
            mismatches.is_empty(),
            "{} error modes differ:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }
}
