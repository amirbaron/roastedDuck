//! Table functions over the state of the database, whose rows are collected when their scan
//! starts (the `Init` callback of DuckDB's system table functions). Binding one costs next
//! to nothing, which matters because every statement that lists the views binds all of them.
//!
//! `duckdb_tables()`, `duckdb_views()` and `duckdb_columns()` also take the filters on the
//! columns that identify an entry, so that a lookup of one table does not visit the others
//! (DuckDB 2.0.1's `SystemCatalogScanner`).

use std::any::Any;
use std::sync::Arc;

use roastedduck_ast::SchemaKey;
use roastedduck_catalog::{Catalog, CatalogEntry, CatalogType};
use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::{
    FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput, TableFunctionSet,
    TableScanState,
};
use roastedduck_planner::ClientContext;
use roastedduck_storage::table_filter::{TableFilter, TableFilterSet};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

/// The output columns of a catalog function: names and types.
pub(crate) type Columns = &'static [(&'static str, fn() -> LogicalType)];

/// Computes the rows of a call.
type RowSource =
    Arc<dyn Fn(&ClientContext, &IdentityFilters, &mut ScanCounts) -> Result<Vec<Vec<Value>>> + Send + Sync>;

/// A bound call of a catalog function. It lives as long as the plan of one execution: a
/// prepared statement binds its calls again.
#[derive(Clone)]
struct CatalogCall {
    name: &'static str,
    context: Arc<ClientContext>,
    types: Arc<[LogicalType]>,
    source: RowSource,
    filters: IdentityFilters,
}

impl std::fmt::Debug for CatalogCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogCall")
            .field("name", &self.name)
            .field("filters", &self.filters)
            .finish_non_exhaustive()
    }
}

impl FunctionData for CatalogCall {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Rows that are computed, by a scan ([`CatalogCall`]) or when the call was bound.
#[derive(Debug)]
pub(crate) struct Rows {
    pub types: Vec<LogicalType>,
    pub rows: Vec<Vec<Value>>,
}

impl FunctionData for Rows {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl Rows {
    /// Fills `chunk` with the rows from `position` on; `false` after the last ones.
    pub fn scan(&self, position: &mut u64, chunk: &mut DataChunk) -> Result<bool> {
        let start = usize::try_from(*position)
            .unwrap_or(usize::MAX)
            .min(self.rows.len());
        let end = (start + STANDARD_VECTOR_SIZE).min(self.rows.len());
        let mut columns: Vec<Vector> = self
            .types
            .iter()
            .map(|ty| Vector::flat(ty.clone(), (end - start).max(1)))
            .collect();
        for (row_index, row) in self.rows[start..end].iter().enumerate() {
            for (column, value) in columns.iter_mut().zip(row) {
                column.set_value(row_index, value)?;
            }
        }
        *chunk = DataChunk::new(columns, end - start);
        *position = end as u64;
        Ok(end < self.rows.len())
    }
}

/// The scan of a function whose rows are computed when it is bound ([`Rows`]).
pub(crate) fn scan_bound_rows(
    bind_data: Option<&dyn FunctionData>,
    _: &[u64],
    state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    bind_data
        .and_then(|data| data.as_any().downcast_ref::<Rows>())
        .ok_or_else(|| Error::internal("catalog function without rows"))?
        .scan(&mut state.position, chunk)
}

/// The binder's client context of a table function call.
pub(crate) fn client_context<'a>(input: &TableFunctionBindInput<'a>) -> Result<&'a ClientContext> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("catalog function bound without a client context"))
}

/// A table function without arguments whose `columns` are filled by `rows` when its scan
/// starts.
pub(crate) fn rows_function(
    name: &'static str,
    columns: Columns,
    rows: impl Fn(&ClientContext) -> Result<Vec<Vec<Value>>> + Send + Sync + 'static,
) -> TableFunctionSet {
    function_set(catalog_function(
        name,
        columns,
        Arc::new(move |context, _, _| rows(context)),
    ))
}

/// A function over the entries of every schema that takes filters on its identity columns,
/// which are its first six (`SystemCatalogScanner::RegisterPushdown`).
pub(crate) fn entry_rows_function(
    name: &'static str,
    columns: Columns,
    rows: fn(&ClientContext, &IdentityFilters, &mut ScanCounts) -> Result<Vec<Vec<Value>>>,
) -> TableFunctionSet {
    let mut function = catalog_function(name, columns, Arc::new(rows));
    function.filter_pushdown = true;
    // The scan evaluates a filter on the names of all catalogs, schemas and entries, also of
    // those the function does not return: a filter that throws on one of them would raise an
    // error that a filter on the rows does not.
    function.filter_support = Some(Arc::new(|_, column, filter| {
        column < IDENTITY_COLUMNS
            && filter
                .downcast_ref::<TableFilter>()
                .is_some_and(|filter| !filter.can_throw())
    }));
    function.pushdown_filters = Some(Arc::new(|bind_data, column_ids, filters| {
        let filters = filters
            .downcast_ref::<TableFilterSet>()
            .ok_or_else(|| Error::internal("catalog scan without table filters"))?;
        let mut call = catalog_call(Some(bind_data))?.clone();
        call.filters = IdentityFilters::new(column_ids, filters);
        Ok(Arc::new(call))
    }));
    function.dynamic_to_string = Some(Arc::new(|_, state| {
        let counts = state
            .local
            .as_ref()
            .and_then(|scan| scan.downcast_ref::<CatalogScan>())
            .map_or_else(ScanCounts::default, |scan| scan.counts);
        counts.extra_info()
    }));
    function_set(function)
}

fn function_set(function: TableFunction) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(Arc::clone(&function.name));
    set.add(function);
    set
}

/// The rows of a scan that started.
struct CatalogScan {
    rows: Rows,
    counts: ScanCounts,
}

fn catalog_call(bind_data: Option<&dyn FunctionData>) -> Result<&CatalogCall> {
    bind_data
        .and_then(|data| data.as_any().downcast_ref::<CatalogCall>())
        .ok_or_else(|| Error::internal("catalog function without bind data"))
}

fn catalog_function(name: &'static str, columns: Columns, source: RowSource) -> TableFunction {
    TableFunction::new(name, Vec::new())
        .with_bind(move |input| {
            Ok(bind_call(
                name,
                columns,
                client_context(input)?,
                Arc::clone(&source),
            ))
        })
        .with_scan(scan_rows)
}

/// The binding of a call whose `columns` are filled by `rows` when its scan ([`scan_rows`])
/// starts.
pub(crate) fn bind_rows(
    name: &'static str,
    columns: Columns,
    context: &ClientContext,
    rows: impl Fn(&ClientContext) -> Result<Vec<Vec<Value>>> + Send + Sync + 'static,
) -> TableFunctionBindOutput {
    bind_call(
        name,
        columns,
        context,
        Arc::new(move |context, _, _| rows(context)),
    )
}

fn bind_call(
    name: &'static str,
    columns: Columns,
    context: &ClientContext,
    source: RowSource,
) -> TableFunctionBindOutput {
    let types: Vec<LogicalType> = columns.iter().map(|(_, ty)| ty()).collect();
    TableFunctionBindOutput {
        return_types: types.clone(),
        names: columns.iter().map(|(name, _)| (*name).into()).collect(),
        bind_data: Some(Arc::new(CatalogCall {
            name,
            context: Arc::new(context.clone()),
            types: types.into(),
            source,
            filters: IdentityFilters::default(),
        })),
    }
}

/// The scan of a call bound by [`bind_rows`], which computes its rows first.
pub(crate) fn scan_rows(
    bind_data: Option<&dyn FunctionData>,
    _: &[u64],
    state: &mut TableScanState,
    chunk: &mut DataChunk,
) -> Result<bool> {
    if state.local.is_none() {
        let call = catalog_call(bind_data)?;
        let mut counts = ScanCounts::default();
        let rows = (call.source)(&call.context, &call.filters, &mut counts)?;
        let types = call.types.to_vec();
        state.local = Some(Box::new(CatalogScan {
            rows: Rows { types, rows },
            counts,
        }));
    }
    let rows = &state
        .local
        .as_ref()
        .and_then(|scan| scan.downcast_ref::<CatalogScan>())
        .ok_or_else(|| Error::internal("catalog scan without rows"))?
        .rows;
    let more = rows.scan(&mut state.position, chunk)?;
    state.progress = Some((state.position, rows.rows.len() as u64));
    Ok(more)
}

/// The columns that identify an entry: `database_name`, `database_oid`, `schema_name`,
/// `schema_oid`, then the entry's name and oid.
const IDENTITY_COLUMNS: usize = 6;

/// The filters pushed into a scan, by identity column.
#[derive(Clone, Debug, Default)]
pub(crate) struct IdentityFilters([Option<TableFilter>; IDENTITY_COLUMNS]);

impl IdentityFilters {
    /// The filters on identity columns among those of a scan of `column_ids`. Others only
    /// come from joins, which check their rows again.
    fn new(column_ids: &[u64], filters: &TableFilterSet) -> Self {
        let mut result = Self::default();
        for (&position, filter) in &filters.filters {
            let slot = column_ids
                .get(position)
                .and_then(|&column| usize::try_from(column).ok())
                .and_then(|column| result.0.get_mut(column));
            if let Some(slot) = slot {
                *slot = Some(filter.clone());
            }
        }
        result
    }

    fn catalog(&self) -> [Option<&TableFilter>; 2] {
        [self.0[0].as_ref(), self.0[1].as_ref()]
    }

    fn schema(&self) -> [Option<&TableFilter>; 2] {
        [self.0[2].as_ref(), self.0[3].as_ref()]
    }

    fn entry(&self) -> [Option<&TableFilter>; 2] {
        [self.0[4].as_ref(), self.0[5].as_ref()]
    }

    /// Without a filter on a catalog or a schema, all of them are listed uncounted.
    fn selects_schemas(&self) -> bool {
        self.0[..4].iter().any(Option::is_some)
    }
}

/// How many of the listed items the filters accepted.
#[derive(Clone, Copy, Debug, Default)]
struct Count {
    scanned: usize,
    total: usize,
}

/// What a scan visited (DuckDB's `SystemCatalogScannerStats`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ScanCounts {
    catalogs: Count,
    schemas: Count,
    entries: Count,
}

impl ScanCounts {
    /// What `EXPLAIN ANALYZE` shows (`SystemCatalogScanner::ReportMetrics`).
    fn extra_info(&self) -> Vec<(ByteString, ByteString)> {
        [
            ("Catalogs Scanned", self.catalogs),
            ("Schemas Scanned", self.schemas),
            ("Entries Scanned", self.entries),
        ]
        .map(|(name, count)| (name.into(), format!("{}/{}", count.scanned, count.total).into()))
        .into()
    }
}

/// Keeps the items whose name and oid pass their filters, and counts them.
fn select<T>(
    items: &mut Vec<T>,
    [name_filter, oid_filter]: [Option<&TableFilter>; 2],
    count: &mut Count,
    identity: impl Fn(&T) -> (ByteString, u64),
) -> Result<()> {
    count.total += items.len();
    if let Some(filter) = name_filter {
        retain(items, filter, &LogicalType::VARCHAR, |item| {
            Value::try_varchar(&identity(item).0)
        })?;
    }
    if let Some(filter) = oid_filter {
        retain(items, filter, &LogicalType::BIGINT, |item| {
            Ok(oid_value(identity(item).1))
        })?;
    }
    count.scanned += items.len();
    Ok(())
}

/// Keeps the items whose `value` of type `ty` passes `filter`.
fn retain<T>(
    items: &mut Vec<T>,
    filter: &TableFilter,
    ty: &LogicalType,
    value: impl Fn(&T) -> Result<Value>,
) -> Result<()> {
    let mut passed = vec![false; items.len()];
    for (batch, passed) in items
        .chunks(STANDARD_VECTOR_SIZE)
        .zip(passed.chunks_mut(STANDARD_VECTOR_SIZE))
    {
        let mut vector = Vector::flat(ty.clone(), batch.len());
        for (row, item) in batch.iter().enumerate() {
            vector.set_value(row, &value(item)?)?;
        }
        let mut selection: Vec<u32> = (0..).take(batch.len()).collect();
        filter.select(&vector, batch.len(), &mut selection)?;
        for row in selection {
            passed[row as usize] = true;
        }
    }
    let mut passed = passed.into_iter();
    items.retain(|_| passed.next().unwrap_or(false));
    Ok(())
}

/// An oid column's value.
pub(crate) fn oid_value(oid: u64) -> Value {
    Value::bigint(i64::try_from(oid).unwrap_or(i64::MAX))
}

/// The visible catalogs, sorted by name, without hidden ones.
pub(crate) fn visible_catalogs(context: &ClientContext) -> Vec<&Arc<Catalog>> {
    let mut catalogs: Vec<&Arc<Catalog>> = context
        .catalogs
        .iter()
        .filter(|catalog| !catalog.attach_info().is_some_and(|info| info.hidden))
        .collect();
    catalogs.sort_by_key(|catalog| catalog.name().to_ascii_lowercase());
    catalogs
}

/// A schema of [`schemas`]: its catalog, the key that names it to the catalog, and its entry,
/// whose name is the schema's own (the `schema_name` columns).
pub(crate) type SchemaRow<'a> = (&'a Arc<Catalog>, SchemaKey, Arc<CatalogEntry>);

/// Every schema visible to the transaction, each followed by the schemas nested in it
/// (`Catalog::GetAllSchemas`).
pub(crate) fn schemas(context: &ClientContext) -> Result<Vec<SchemaRow<'_>>> {
    selected_schemas(context, &IdentityFilters::default(), &mut ScanCounts::default())
}

/// The schemas that pass the filters, in the order of [`schemas`]
/// (`SystemCatalogScanner::GetSchemas`).
fn selected_schemas<'a>(
    context: &'a ClientContext,
    filters: &IdentityFilters,
    counts: &mut ScanCounts,
) -> Result<Vec<SchemaRow<'a>>> {
    let mut catalogs = visible_catalogs(context);
    let mut uncounted = ScanCounts::default();
    let counts = if filters.selects_schemas() {
        counts
    } else {
        &mut uncounted
    };
    select(
        &mut catalogs,
        filters.catalog(),
        &mut counts.catalogs,
        |catalog| (catalog.name().as_ref().into(), catalog.oid()),
    )?;
    let mut result = Vec::new();
    for catalog in catalogs {
        if !context.start_transaction(catalog)? {
            continue;
        }
        let mut schemas = catalog.scan_schemas(&context.function_client, &context.transaction)?;
        select(
            &mut schemas,
            filters.schema(),
            &mut counts.schemas,
            |(_, schema)| (schema.name().into(), schema.oid),
        )?;
        result.extend(schemas.into_iter().map(|(key, schema)| (catalog, key, schema)));
    }
    Ok(result)
}

/// Calls `visit` with the tables and views that pass the filters, schema by schema
/// (`SystemCatalogScanner::GetEntries`).
pub(crate) fn for_each_table_or_view<'a>(
    context: &'a ClientContext,
    filters: &IdentityFilters,
    counts: &mut ScanCounts,
    mut visit: impl FnMut(&'a Arc<Catalog>, &SchemaKey, &CatalogEntry, &CatalogEntry) -> Result<()>,
) -> Result<()> {
    for (catalog, key, schema) in selected_schemas(context, filters, counts)? {
        let mut entries = catalog.scan_entries(
            &context.function_client,
            &context.transaction,
            CatalogType::Table,
            &key,
        )?;
        select(&mut entries, filters.entry(), &mut counts.entries, |entry| {
            (entry.name().into(), entry.oid)
        })?;
        for entry in &entries {
            visit(catalog, &key, &schema, entry)?;
        }
    }
    Ok(())
}
