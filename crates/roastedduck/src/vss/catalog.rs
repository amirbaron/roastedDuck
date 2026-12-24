//! `PRAGMA hnsw_compact_index` and `pragma_hnsw_index_info()` (`hnsw_index_pragmas.cpp`).

use std::any::Any;
use std::sync::Arc;

use roastedduck_catalog::{CatalogEntry, CatalogType, EntryKind};
use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE, byte_format};
use roastedduck_function::{
    FunctionClient, FunctionData, TableFunction, TableFunctionBindOutput, TableFunctionSet,
};
use roastedduck_planner::ClientContext;
use roastedduck_storage::index::hnsw::{HnswIndex, LevelStats, Metric, Stats};
use roastedduck_storage::index::{IndexEntry, IndexId};
use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

use super::target::{as_hnsw, bind_indexes};

/// The context of the running statement: a prepared one keeps no transaction.
pub(super) fn current_context(client: &FunctionClient) -> Result<Arc<ClientContext>> {
    client
        .transaction_context()
        .and_then(|context| context.downcast::<ClientContext>().ok())
        .ok_or_else(|| Error::internal("VSS execution without an active transaction context"))
}

/// The HNSW index `index` of a table, loaded if it was not yet.
fn find_index(
    context: &Arc<ClientContext>,
    table: &Arc<CatalogEntry>,
    index: &CatalogEntry,
) -> Result<Option<Arc<IndexEntry>>> {
    let EntryKind::Table(contents) = &table.kind else {
        return Err(Error::internal("an HNSW index of something that is not a table"));
    };
    let Some(storage) = &contents.storage else {
        return Ok(None);
    };
    bind_indexes(context, table)?;
    let found = storage.indexes().find_id(IndexId::Catalog(index.oid));
    Ok(found.filter(|entry| as_hnsw(entry.lock().index.as_secondary()).is_some()))
}

pub(crate) fn execute_compact(context: &Arc<ClientContext>, parameters: &[Value]) -> Result<()> {
    let [name] = parameters else {
        return Err(Error::binder("Expected one argument for hnsw_compact_index"));
    };
    if name.logical_type() != &LogicalType::VARCHAR {
        return Err(Error::binder("Expected a string argument for hnsw_compact_index"));
    }
    let name = name.to_varchar()?;
    let (catalog, schema, index_name) = crate::sequence::parse_qualified_name(&name)?;
    let (catalog, schema) = context.bind_schema_or_catalog(&catalog, &schema)?;
    let index = context
        .get_entry(&catalog, &schema, CatalogType::Index, &index_name, false)?
        .ok_or_else(|| Error::internal("index lookup returned no entry"))?;
    let EntryKind::Index(definition) = &index.entry.kind else {
        return Err(Error::internal("index lookup returned another type of entry"));
    };
    let table = context
        .get_entry(
            &index.catalog,
            &definition.schema,
            CatalogType::Table,
            &definition.info.table,
            false,
        )?
        .ok_or_else(|| Error::internal("table lookup returned no entry"))?;
    let entry = find_index(context, &table.entry, &index.entry)?
        .ok_or_else(|| Error::binder(byte_format!("Index {name} not found")))?;
    if let Some(index) = entry.lock().index.as_secondary_mut()
        && let Some(hnsw) = index.as_any_mut().downcast_mut::<HnswIndex>()
    {
        hnsw.compact();
    }
    Ok(())
}

#[derive(Debug)]
struct InfoBindData {
    client: Arc<FunctionClient>,
}

impl FunctionData for InfoBindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[derive(Debug)]
struct InfoRows(Vec<Vec<Value>>);

fn info_rows(context: &Arc<ClientContext>) -> Result<Vec<Vec<Value>>> {
    let mut rows = Vec::new();
    for catalog in &context.catalogs {
        if !context.start_transaction(catalog)? {
            continue;
        }
        for schema in catalog.schemas().scan(&context.transaction) {
            let Some(contents) = schema.as_schema() else {
                continue;
            };
            for index in contents.indexes.scan(&context.transaction) {
                let EntryKind::Index(definition) = &index.kind else {
                    continue;
                };
                if !definition.info.index_type_name.eq_ignore_ascii_case("HNSW") {
                    continue;
                }
                let table = &definition.info.table;
                let table = catalog
                    .get_entry(
                        &context.transaction,
                        CatalogType::Table,
                        &definition.schema,
                        table,
                    )
                    .ok_or_else(|| Error::internal("an HNSW index has no table"))?;
                let entry = find_index(context, &table, &index)?
                    .ok_or_else(|| Error::binder(byte_format!("Index {} not found", index.name())))?;
                let (metric, dimensions, stats) = {
                    let state = entry.lock();
                    let hnsw = as_hnsw(state.index.as_secondary())
                        .ok_or_else(|| Error::internal("an HNSW index changed its type"))?;
                    (hnsw.metric(), hnsw.dimensions(), hnsw.stats())
                };
                let mut row = vec![
                    Value::try_varchar(&catalog.name())?,
                    Value::try_varchar(schema.name())?,
                    Value::try_varchar(index.name())?,
                    Value::try_varchar(table.name())?,
                    Value::varchar(metric_name(metric)),
                    Value::bigint(dimensions as i64),
                ];
                row.extend(graph_info(&stats));
                rows.push(row);
            }
        }
    }
    Ok(rows)
}

const fn metric_name(metric: Metric) -> &'static str {
    match metric {
        Metric::L2Squared => "l2sq",
        Metric::Cosine => "cosine",
        Metric::InnerProduct => "ip",
    }
}

fn graph_info(stats: &Stats) -> [Value; 5] {
    let level = |level: &LevelStats| {
        Value::struct_value(vec![
            ("nodes".into(), Value::bigint(level.nodes as i64)),
            ("edges".into(), Value::bigint(level.edges as i64)),
            ("max_edges".into(), Value::bigint(level.max_edges as i64)),
            (
                "allocated_bytes".into(),
                Value::bigint(level.allocated_bytes as i64),
            ),
        ])
    };
    [
        Value::bigint(stats.count as i64),
        Value::bigint(stats.capacity as i64),
        Value::bigint(stats.memory_usage as i64),
        Value::bigint(stats.max_level as i64),
        Value::list(
            super::metadata::level_type(),
            stats.levels.iter().map(level).collect(),
        ),
    ]
}

pub(super) fn index_info_function() -> TableFunctionSet {
    let function = TableFunction::new("pragma_hnsw_index_info", Vec::new())
        .with_bind(|input| {
            let context = input
                .binder
                .and_then(|binder| binder.downcast_ref::<ClientContext>())
                .ok_or_else(|| Error::internal("HNSW index info bound without client context"))?;
            let (names, return_types) = super::index_info_schema();
            Ok(TableFunctionBindOutput {
                names,
                return_types,
                bind_data: Some(Arc::new(InfoBindData {
                    client: Arc::clone(&context.function_client),
                })),
            })
        })
        .with_scan(|data, _, state, output| {
            let data = data
                .and_then(|data| data.as_any().downcast_ref::<InfoBindData>())
                .ok_or_else(|| Error::internal("HNSW index info scan without bind data"))?;
            if state.local.is_none() {
                state.local = Some(Box::new(InfoRows(info_rows(&current_context(&data.client)?)?)));
            }
            let rows = &state
                .local
                .as_ref()
                .and_then(|local| local.downcast_ref::<InfoRows>())
                .ok_or_else(|| Error::internal("HNSW index info scan lost its cursor"))?
                .0;
            let start = (state.position as usize).min(rows.len());
            let end = (start + STANDARD_VECTOR_SIZE).min(rows.len());
            let (_, types) = super::index_info_schema();
            let mut vectors: Vec<_> = types
                .into_iter()
                .map(|ty| Vector::flat(ty, (end - start).max(1)))
                .collect();
            for (position, row) in rows[start..end].iter().enumerate() {
                for (vector, value) in vectors.iter_mut().zip(row) {
                    vector.set_value(position, value)?;
                }
            }
            *output = DataChunk::new(vectors, end - start);
            state.position = end as u64;
            Ok(end < rows.len())
        });
    let mut set = TableFunctionSet::new("pragma_hnsw_index_info");
    set.add(function);
    set
}
