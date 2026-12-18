//! DuckDB's index_key debug function. Resolve a real index at bind time,
//! cast to its key types and use the storage engine's ART encoder.
use std::any::Any;
use std::sync::Arc;

use roastedduck_ast::SchemaKey;
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_execution::operators::{IndexBindIntent, bind_table_indexes_with_intent};
use roastedduck_function::{BindInput, FunctionData, FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_planner::ClientContext;
use roastedduck_storage::index::art::generate_keys;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

#[derive(Debug)]
struct IndexKeyData {
    width: usize,
}

impl FunctionData for IndexKeyData {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn requires_rebind(&self) -> bool {
        // A prepared call must resolve the index again after DROP INDEX
        // or DETACH, even if its arguments do not reference the table.
        true
    }
}

struct Path {
    catalog: ByteString,
    schema: ByteString,
    table: ByteString,
}

impl Path {
    fn parse(value: &Value) -> Result<Self> {
        if value.is_null() {
            return Err(Error::binder("index_key: path parameter cannot be NULL"));
        }
        let mut path = Self {
            catalog: ByteString::new(),
            schema: "main".into(),
            table: ByteString::new(),
        };
        let fields = value
            .logical_type()
            .struct_children()
            .ok_or_else(|| Error::binder("index_key: expected a STRUCT path"))?;
        for ((name, _), value) in fields.iter().zip(value.children().unwrap_or_default()) {
            let slot = match name.to_ascii_lowercase().as_bytes() {
                b"catalog" => &mut path.catalog,
                b"schema" => &mut path.schema,
                b"table" => &mut path.table,
                _ => {
                    return Err(Error::binder(byte_format!(
                        "index_key: unknown field \"{name}\" in path"
                    )));
                }
            };
            if value.is_null() {
                return Err(Error::binder(byte_format!(
                    "index_key: path field \"{name}\" cannot be NULL"
                )));
            }
            if value.logical_type().id() != LogicalTypeId::Varchar {
                return Err(Error::binder(byte_format!(
                    "index_key: path field \"{name}\" must be VARCHAR"
                )));
            }
            *slot = value.to_varchar_bytes()?;
            if slot.is_empty() {
                return Err(Error::binder(byte_format!(
                    "index_key: path field \"{name}\" cannot be empty"
                )));
            }
        }
        if path.table.is_empty() {
            return Err(Error::binder("index_key: path must contain a 'table' field"));
        }
        Ok(path)
    }

    fn display(&self) -> ByteString {
        let mut parts = Vec::new();
        if !self.catalog.is_empty() {
            parts.push(self.catalog.clone());
        }
        if self.schema != "main" {
            parts.push(self.schema.clone());
        }
        parts.push(self.table.clone());
        ByteString::join(&parts, b".")
    }
}

fn bind(function: &mut ScalarFunction, input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>> {
    if input.argument_types.len() < 2 {
        return Err(Error::binder("index_key: requires at least two arguments - path (STRUCT), index_name"));
    }
    let constant = |index: usize, argument: &str| {
        input
            .constants
            .get(index)
            .and_then(Option::as_ref)
            .ok_or_else(|| {
                Error::binder(format!(
                    "The \"{argument}\" argument in function \"index_key\" must be a constant expression"
                ))
            })
    };
    let path = Path::parse(constant(0, "path")?)?;
    let name = constant(1, "name")?.to_varchar_bytes()?;
    let context = input
        .client
        .transaction_context()
        .and_then(|ctx| ctx.downcast::<ClientContext>().ok())
        .ok_or_else(|| Error::internal("index_key without an active transaction"))?;
    let found = context
        .get_named_entry(
            &path.catalog,
            &SchemaKey::new(&path.schema),
            CatalogType::Table,
            &path.table,
            false,
        )?
        .ok_or_else(|| Error::internal("index_key lookup returned no table"))?;
    let qualified = path.display();
    let EntryKind::Table(table) = &found.entry.kind else {
        return Err(Error::catalog(byte_format!("{qualified} is not an table")));
    };
    let storage = table.storage.as_ref().ok_or_else(|| {
        Error::binder(byte_format!(
            "index_key: table '{qualified}' is not a DuckDB table"
        ))
    })?;
    bind_table_indexes_with_intent(&context, &found.entry, IndexBindIntent::Read)?;
    let indexes = storage.indexes().entries();
    let index = indexes
        .iter()
        .find(|entry| entry.name().eq_ignore_ascii_case(&name))
        .ok_or_else(|| {
            let message = if indexes.is_empty() {
                ByteString::from("No indexes found on this table.")
            } else {
                let names: Vec<_> = indexes.iter().map(|index| index.name().clone()).collect();
                byte_format!("Available indexes: {}", ByteString::join(&names, b", "))
            };
            Error::catalog(byte_format!(
                "index_key: index \"{name}\" was not found on table {qualified}. {message}"
            ))
        })?;
    let state = index.lock();
    if let Some(secondary) = state.index.as_secondary() {
        return Err(Error::not_implemented(format!(
            "index_key: index type '{}' is not yet supported (only ART indexes are supported)",
            secondary.type_name()
        )));
    }
    let types = state.index.key_types();
    let count = input.argument_types.len() - 2;
    if types.len() != count {
        return Err(Error::binder(byte_format!(
            "index_key: index '{name}' expects {} key column(s), but {count} argument(s) provided",
            types.len()
        )));
    }
    function.arguments = input.argument_types[..2].to_vec();
    function.arguments.extend_from_slice(types);
    Ok(Some(Arc::new(IndexKeyData { width: count })))
}

fn execute(args: &DataChunk, state: &mut FunctionState, result: &mut Vector) -> Result<()> {
    let data = state
        .bind_data
        .as_ref()
        .and_then(|d| d.as_any().downcast_ref::<IndexKeyData>())
        .ok_or_else(|| Error::internal("index_key without bind data"))?;
    let columns = args
        .columns()
        .get(2..2 + data.width)
        .ok_or_else(|| Error::internal("invalid index_key input width"))?;
    let keys = generate_keys(&DataChunk::new(columns.to_vec(), args.len()))?;
    let mut output = Vector::flat(LogicalType::BLOB, keys.len());
    for (row, key) in keys.iter().enumerate() {
        let value = match key {
            Some(bytes) if !bytes.is_empty() => Value::blob(bytes),
            _ => Value::null(LogicalType::BLOB),
        };
        output.set_value(row, &value)?;
    }
    if keys.len() == 1 {
        output.make_constant();
    }
    *result = output;
    Ok(())
}

pub(crate) fn functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "index_key",
        vec![LogicalType::simple(LogicalTypeId::Struct), LogicalType::VARCHAR],
        LogicalType::BLOB,
        execute,
    )
    .with_bind(bind);
    function.varargs = Some(LogicalType::ANY);
    let mut result = ScalarFunctionSet::new("index_key");
    result.add(function);
    result
}
