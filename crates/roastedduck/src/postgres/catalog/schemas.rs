//! The schemas of an attached database (`postgres_schema_set.cpp`). One round trip reads
//! everything that they have; what is in a schema becomes entries when it is used.
use roastedduck_ast::SchemaKey;
use roastedduck_catalog::{CatalogEntry, CatalogName, EntryKind, IndexEntry, SchemaEntry};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_postgres::TextResult;
use roastedduck_postgres::types::TypeOptions;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use super::names::Names;
use super::tables::TableSet;
use super::user_types::{TypeRows, TypeSet};
use super::{PgCatalog, queries, settings};
use crate::postgres::transaction::PgTransaction;

/// Some rows of a result.
#[derive(Clone, Debug)]
pub(super) struct Slice {
    result: Arc<TextResult>,
    range: Range<usize>,
}

impl Slice {
    pub fn all(result: TextResult) -> Self {
        let range = 0..result.len();
        Self {
            result: Arc::new(result),
            range,
        }
    }

    /// The rows of each schema: they are in the order of `schemas` and start with its key.
    fn by_schema(schemas: &TextResult, result: TextResult) -> Vec<Self> {
        let result = Arc::new(result);
        let mut position = 0;
        (0..schemas.len())
            .map(|schema| {
                let start = position;
                while position < result.len() && result.get(position, 0) == schemas.get(schema, 0) {
                    position += 1;
                }
                Self {
                    result: result.clone(),
                    range: start..position,
                }
            })
            .collect()
    }

    pub fn range(&self) -> Range<usize> {
        self.range.clone()
    }
    pub fn get(&self, row: usize, column: usize) -> Option<&str> {
        self.result.get(row, column)
    }
    pub fn text(&self, row: usize, column: usize) -> &str {
        self.get(row, column).unwrap_or_default()
    }
    pub fn number(&self, row: usize, column: usize) -> i64 {
        self.text(row, column).parse().unwrap_or(0)
    }
}

#[derive(Debug)]
pub(super) struct Schema {
    pub name: String,
    pub entry: Arc<CatalogEntry>,
    pub tables: Arc<TableSet>,
    pub types: TypeSet,
    pub indexes: Mutex<Names<Arc<CatalogEntry>>>,
}

impl Schema {
    fn new(
        catalog: &PgCatalog,
        name: &str,
        tables: Option<(u64, Slice)>,
        types: Option<TypeRows>,
    ) -> Result<Self> {
        let native = catalog.native()?;
        let catalog_name =
            CatalogName::with_oid_allocator(ByteString::from(native.name().as_ref()), native.oid_allocator());
        let mut entry = native.new_entry(
            name,
            EntryKind::Schema(SchemaEntry::new(&catalog_name, &SchemaKey::new(name))),
        );
        entry.internal = name == "information_schema" || name.starts_with("pg_");
        Ok(Self {
            name: name.to_owned(),
            tables: Arc::new(TableSet::new(name, entry.internal, tables)),
            types: TypeSet::new(types),
            indexes: Mutex::default(),
            entry: Arc::new(entry),
        })
    }

    pub fn with_indexes<T>(&self, call: impl FnOnce(&mut Names<Arc<CatalogEntry>>) -> T) -> T {
        call(&mut self.indexes.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn add_index(&self, catalog: &PgCatalog, index: IndexEntry) -> Result<Arc<CatalogEntry>> {
        let name = super::utf8(&index.info.name)?.to_owned();
        let mut entry = catalog
            .native()?
            .new_entry(name.as_str(), EntryKind::Index(index));
        entry.internal = self.entry.internal;
        let entry = Arc::new(entry);
        self.with_indexes(|indexes| indexes.insert(name, entry.clone()));
        Ok(entry)
    }
}

#[derive(Debug, Default)]
struct State {
    entries: Names<Arc<Schema>>,
    /// The settings under which the schemas were read, which decide the types of their
    /// columns. Another client can have others.
    loaded: Option<(TypeOptions, bool)>,
}

#[derive(Debug, Default)]
pub(super) struct SchemaSet(Mutex<State>);

impl SchemaSet {
    /// Calls `call` with the schemas, which nobody else uses in the meantime.
    fn with<T>(
        &self,
        catalog: &PgCatalog,
        pg: &PgTransaction,
        call: impl FnOnce(&mut Names<Arc<Schema>>) -> T,
    ) -> Result<T> {
        let client = pg.client();
        let settings = (settings::type_options(client), settings::standard_catalog(client));
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if state.loaded != Some(settings) {
            state.loaded = None;
            state.entries.clear();
            for schema in read(catalog, pg, settings.1)? {
                state.entries.insert(schema.name.clone(), Arc::new(schema));
            }
            state.loaded = Some(settings);
        }
        Ok(call(&mut state.entries))
    }

    pub fn get(&self, catalog: &PgCatalog, pg: &PgTransaction, name: &str) -> Result<Option<Arc<Schema>>> {
        self.with(catalog, pg, |schemas| schemas.get(name).cloned())
    }

    pub fn all(&self, catalog: &PgCatalog, pg: &PgTransaction) -> Result<Vec<Arc<Schema>>> {
        self.with(catalog, pg, |schemas| schemas.values().cloned().collect())
    }

    /// Adds the schema that a `CREATE SCHEMA` made.
    pub fn create(&self, catalog: &PgCatalog, pg: &PgTransaction, name: &str) -> Result<Arc<Schema>> {
        let schema = Arc::new(Schema::new(catalog, name, None, None)?);
        self.with(catalog, pg, |schemas| {
            schemas.insert(name.to_owned(), schema.clone());
        })?;
        Ok(schema)
    }

    /// A schema that was read before.
    pub fn known(&self, name: &str) -> Option<Arc<Schema>> {
        let state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.entries.get(name).cloned()
    }

    pub fn forget(&self, name: &str) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.entries.remove(name);
    }

    pub fn clear(&self) {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        state.loaded = None;
        state.entries.clear();
    }
}

fn read(catalog: &PgCatalog, pg: &PgTransaction, standard: bool) -> Result<Vec<Schema>> {
    let sql = if standard {
        queries::standard_catalog(&catalog.schemas_to_load)
    } else {
        queries::catalog(catalog.version, &catalog.schemas_to_load)
    };
    let mut results = pg.queries(&sql)?.into_iter();
    let mut next = || {
        results
            .next()
            .ok_or_else(|| Error::internal("The server did not answer every query of the catalog"))
    };
    let schemas = next()?;
    let mut slices = || next().map(|result| Slice::by_schema(&schemas, result).into_iter());
    let (mut tables, mut enums, mut composites, mut indexes) = (slices()?, slices()?, slices()?, slices()?);
    // The standard's view of the schemas has no OID.
    let name = usize::from(!standard);
    let mut loaded = Vec::with_capacity(schemas.len());
    for row in 0..schemas.len() {
        let types = enums
            .next()
            .zip(composites.next())
            .map(|(enums, composites)| TypeRows { enums, composites });
        let tables = tables.next().map(|tables| (pg.id(), tables));
        let schema = Schema::new(catalog, schemas.get(row, name).unwrap_or_default(), tables, types)?;
        if let Some(rows) = indexes.next() {
            for row in rows.range() {
                let index = super::ddl::named_index(&schema.name, rows.text(row, 1), rows.text(row, 2));
                schema.add_index(catalog, index)?;
            }
        }
        loaded.push(schema);
    }
    Ok(loaded)
}
