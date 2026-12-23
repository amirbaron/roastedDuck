//! The enums and composite types of a schema (`postgres_type_set.cpp`).
use roastedduck_catalog::{CatalogEntry, EntryKind, TypeEntry};
use roastedduck_common::{Error, Result};
use roastedduck_postgres::types::{PostgresType, TypeName, logical_type};
use roastedduck_types::{LogicalType, LogicalTypeId};
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};

use super::names::Names;
use super::schemas::{Schema, Slice};
use super::{PgCatalog, settings};
use crate::postgres::transaction::PgTransaction;

#[derive(Clone, Debug)]
pub(super) struct TypeDef {
    pub entry: Arc<CatalogEntry>,
    pub logical: LogicalType,
    pub postgres: PostgresType,
}

/// What the server said about the types, until they are used.
#[derive(Clone, Debug)]
pub(super) struct TypeRows {
    pub enums: Slice,
    pub composites: Slice,
}

#[derive(Debug, Default)]
struct State {
    entries: Names<TypeDef>,
    rows: Option<TypeRows>,
}

/// The types refer to each other, also from schema to schema. Only one thread at a time
/// turns rows into types ([`PgCatalog::types_lock`]), and what it needs on the way it finds
/// in the sets that it has loaded in part.
#[derive(Debug)]
pub(super) struct TypeSet(Mutex<State>);

impl TypeSet {
    pub fn new(rows: Option<TypeRows>) -> Self {
        Self(Mutex::new(State {
            entries: Names::default(),
            rows,
        }))
    }

    fn with<T>(&self, call: impl FnOnce(&mut State) -> T) -> T {
        call(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn insert(
        &self,
        catalog: &PgCatalog,
        schema: &Schema,
        name: &str,
        ty: LogicalType,
        postgres: PostgresType,
    ) -> Result<Arc<CatalogEntry>> {
        let logical = ty.with_alias(name);
        let mut entry = catalog.native()?.new_entry(
            name,
            EntryKind::Type(TypeEntry {
                user_type: logical.clone(),
            }),
        );
        entry.internal = schema.entry.internal;
        let entry = Arc::new(entry);
        let definition = TypeDef {
            entry: entry.clone(),
            logical,
            postgres,
        };
        self.with(|state| state.entries.insert(name.to_owned(), definition));
        Ok(entry)
    }

    /// Adds the type that a `CREATE TYPE` made.
    pub fn create(
        &self,
        catalog: &PgCatalog,
        schema: &Schema,
        name: &str,
        ty: &LogicalType,
    ) -> Result<Arc<CatalogEntry>> {
        self.insert(catalog, schema, name, ty.clone(), PostgresType::created(ty))
    }

    pub fn forget(&self, name: &str) {
        self.with(|state| state.entries.remove(name));
    }

    fn get(&self, name: &str) -> Option<TypeDef> {
        self.with(|state| state.entries.get(name).cloned())
    }

    /// Turns the rows of the server into types. The caller holds the lock of all types.
    fn load(&self, catalog: &PgCatalog, pg: &PgTransaction, schema: &Schema) -> Result<()> {
        let Some(rows) = self.with(|state| state.rows.take()) else {
            return Ok(());
        };
        let loaded = self
            .load_enums(catalog, schema, &rows.enums)
            .and_then(|()| self.load_composites(catalog, pg, schema, &rows.composites));
        if loaded.is_err() {
            self.with(|state| {
                state.entries.clear();
                state.rows = Some(rows);
            });
        }
        loaded
    }

    fn load_enums(&self, catalog: &PgCatalog, schema: &Schema, rows: &Slice) -> Result<()> {
        for range in groups(rows) {
            let labels = range.clone().map(|row| rows.text(row, 3).to_owned()).collect();
            let postgres = PostgresType {
                oid: rows.number(range.start, 1) as u32,
                ..PostgresType::default()
            };
            let ty = LogicalType::enum_type(labels);
            self.insert(catalog, schema, rows.text(range.start, 2), ty, postgres)?;
        }
        Ok(())
    }

    fn load_composites(
        &self,
        catalog: &PgCatalog,
        pg: &PgTransaction,
        schema: &Schema,
        rows: &Slice,
    ) -> Result<()> {
        let options = settings::type_options(pg.client());
        for range in groups(rows) {
            let mut postgres = PostgresType {
                oid: rows.number(range.start, 1) as u32,
                ..PostgresType::default()
            };
            let mut fields = Vec::with_capacity(range.len());
            for row in range.clone() {
                let ty = TypeName {
                    name: rows.text(row, 4).to_owned(),
                    schema: rows.text(row, 5).to_owned(),
                    ..TypeName::default()
                };
                let (field, field_type) =
                    logical_type(&ty, options, &|schema, name| find(catalog, pg, schema, name))?;
                fields.push((rows.text(row, 3).into(), field));
                postgres.children.push(field_type);
            }
            let ty = LogicalType::struct_type(fields);
            self.insert(catalog, schema, rows.text(range.start, 2), ty, postgres)?;
        }
        Ok(())
    }
}

/// The ranges of rows that describe one type each: those with the same OID.
fn groups(rows: &Slice) -> Vec<Range<usize>> {
    let mut groups: Vec<Range<usize>> = Vec::new();
    for row in rows.range() {
        match groups.last_mut() {
            Some(group) if rows.text(group.start, 1) == rows.text(row, 1) => group.end = row + 1,
            _ => groups.push(row..row + 1),
        }
    }
    groups
}

/// The type `name` as a column of it is read. The caller holds the lock of all types.
fn find(
    catalog: &PgCatalog,
    pg: &PgTransaction,
    schema: &str,
    name: &str,
) -> Result<Option<(LogicalType, PostgresType)>> {
    let Some(schema) = catalog.schemas.get(catalog, pg, schema)? else {
        return Ok(None);
    };
    schema.types.load(catalog, pg, &schema)?;
    let Some(found) = schema.types.get(name) else {
        return Ok(None);
    };
    Ok(Some((without_alias(found.logical)?, found.postgres)))
}

/// A column of a user-defined type does not carry the name of the type.
pub(super) fn without_alias(ty: LogicalType) -> Result<LogicalType> {
    match ty.alias() {
        None => Ok(ty),
        Some(alias) if alias.eq_ignore_ascii_case(b"json") => Ok(ty),
        Some(_) if matches!(ty.id(), LogicalTypeId::Struct | LogicalTypeId::Enum) => Ok(ty.with_alias("")),
        Some(_) => Err(Error::internal("Unsupported logical type for RemoveAlias")),
    }
}

impl PgCatalog {
    fn types_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.types_lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The type of a column that the server describes as `ty`.
    pub(super) fn column_type(
        &self,
        pg: &PgTransaction,
        ty: &TypeName,
    ) -> Result<(LogicalType, PostgresType)> {
        logical_type(ty, settings::type_options(pg.client()), &|schema, name| {
            let _guard = self.types_guard();
            find(self, pg, schema, name)
        })
    }

    pub(super) fn type_entry(
        &self,
        pg: &PgTransaction,
        schema: &Schema,
        name: &str,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        let _guard = self.types_guard();
        schema.types.load(self, pg, schema)?;
        Ok(schema.types.get(name).map(|ty| ty.entry))
    }

    pub(super) fn type_entries(&self, pg: &PgTransaction, schema: &Schema) -> Result<Vec<Arc<CatalogEntry>>> {
        let _guard = self.types_guard();
        schema.types.load(self, pg, schema)?;
        Ok(schema
            .types
            .with(|state| state.entries.values().map(|ty| ty.entry.clone()).collect()))
    }
}
