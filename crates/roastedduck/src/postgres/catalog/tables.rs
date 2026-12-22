//! The tables and views of a schema (`postgres_table_set.cpp`).
use roastedduck_ast::{CompressionType, Constraint, NotNullConstraint, UniqueConstraint};
use roastedduck_catalog::{CatalogEntry, EntryKind, TableColumn, TableEntry};
use roastedduck_common::{ByteString, Error, LogicalIndex, Result};
use roastedduck_function::FunctionClient;
use roastedduck_postgres::TextResult;
use roastedduck_postgres::types::{TypeName, catalog_name};
use roastedduck_types::Value;
use std::collections::HashMap;
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::names::Names;
use super::schemas::Slice;
use super::table::{ColumnDefault, PgColumn, PgTable};
use super::{PgCatalog, queries, settings};
use crate::postgres::transaction::PgTransaction;
use crate::postgres::{identifier, literal};

#[derive(Debug, Default)]
struct State {
    entries: Names<Arc<CatalogEntry>>,
    loaded: bool,
    /// What the server said about the tables together with the schemas, and the transaction
    /// in which it did.
    rows: Option<(u64, Slice)>,
    /// The state of the server that the entries show, if a transaction that read or made
    /// them has committed.
    signature: Option<String>,
}

#[derive(Debug)]
pub(crate) struct TableSet {
    schema: String,
    internal: bool,
    /// Held while the entries are loaded, which takes requests to the server.
    load: Mutex<()>,
    state: Mutex<State>,
}

impl TableSet {
    /// A set for the `rows` that the server has sent, or for a schema that is new and empty.
    pub(super) fn new(schema: &str, internal: bool, rows: Option<(u64, Slice)>) -> Self {
        Self {
            schema: schema.to_owned(),
            internal,
            load: Mutex::default(),
            state: Mutex::new(State {
                loaded: rows.is_none(),
                rows,
                ..State::default()
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn load_guard(&self) -> MutexGuard<'_, ()> {
        self.load.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The entries, after they were loaded if they were not or if the server's have changed.
    fn loaded(self: &Arc<Self>, catalog: &PgCatalog, pg: &PgTransaction) -> Result<MutexGuard<'_, State>> {
        loop {
            self.ensure_loaded(catalog, pg)?;
            let state = self.state();
            if state.loaded {
                return Ok(state);
            }
        }
    }

    fn ensure_loaded(self: &Arc<Self>, catalog: &PgCatalog, pg: &PgTransaction) -> Result<()> {
        let staleness = self.staleness_query(pg.client())?;
        let mut current = None;
        if self.state().loaded {
            let Some(query) = &staleness else {
                return Ok(());
            };
            // Without the lock: others need not wait for the answer.
            current = Some(signature(&catalog.query_apart(pg.client(), query)?)?);
        }
        let _guard = self.load_guard();
        {
            let mut state = self.state();
            if state.loaded {
                let Some(current) = current else {
                    // Another thread was faster.
                    return Ok(());
                };
                if state.signature.as_ref() == Some(&current) || pg.staged_signature(self) == Some(current) {
                    return Ok(());
                }
                state.entries.clear();
                state.loaded = false;
                state.signature = None;
            }
        }
        let rows = self.state().rows.clone();
        let rows = match rows {
            // Rows from another transaction can be of another time than the signature.
            Some((transaction, rows)) if staleness.is_none() || transaction == pg.id() => rows,
            _ => Slice::all(pg.query(&self.query(catalog, pg.client(), None))?),
        };
        let entries = self.read(catalog, pg, &rows)?;
        self.stage_signature(pg)?;
        let mut state = self.state();
        for (name, entry) in entries {
            state.entries.insert(name, entry);
        }
        state.rows = None;
        state.loaded = true;
        Ok(())
    }

    pub(super) fn get(
        self: &Arc<Self>,
        catalog: &PgCatalog,
        pg: &PgTransaction,
        name: &str,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        if let Some(entry) = self.loaded(catalog, pg)?.entries.get(name) {
            return Ok(Some(entry.clone()));
        }
        // The table can be newer than the entries.
        let _guard = self.load_guard();
        self.reload(catalog, pg, name)
    }

    pub(super) fn all(
        self: &Arc<Self>,
        catalog: &PgCatalog,
        pg: &PgTransaction,
    ) -> Result<Vec<Arc<CatalogEntry>>> {
        Ok(self.loaded(catalog, pg)?.entries.values().cloned().collect())
    }

    /// Reads one table from the server.
    pub(super) fn reload(
        self: &Arc<Self>,
        catalog: &PgCatalog,
        pg: &PgTransaction,
        name: &str,
    ) -> Result<Option<Arc<CatalogEntry>>> {
        let rows = Slice::all(pg.query(&self.query(catalog, pg.client(), Some(name)))?);
        let Some((name, entry)) = self.read(catalog, pg, &rows)?.pop() else {
            return Ok(None);
        };
        self.state().entries.insert(name, entry.clone());
        self.stage_signature(pg)?;
        Ok(Some(entry))
    }

    /// Adds the table that a `CREATE TABLE` made.
    pub(super) fn create(
        self: &Arc<Self>,
        pg: &PgTransaction,
        name: &str,
        mut entry: CatalogEntry,
    ) -> Result<Arc<CatalogEntry>> {
        entry.internal = self.internal;
        let entry = Arc::new(entry);
        self.state().entries.insert(name.to_owned(), entry.clone());
        self.stage_signature(pg)?;
        Ok(entry)
    }

    pub(super) fn dropped(self: &Arc<Self>, pg: &PgTransaction, name: &str) -> Result<()> {
        self.forget(name);
        self.stage_signature(pg)
    }

    pub(super) fn forget(&self, name: &str) {
        self.state().entries.remove(name);
    }

    pub(super) fn clear(&self) {
        let _guard = self.load_guard();
        let mut state = self.state();
        state.entries.clear();
        state.loaded = false;
        state.signature = None;
    }

    pub(crate) fn set_signature(&self, signature: String) {
        self.state().signature = Some(signature);
    }

    fn query(&self, catalog: &PgCatalog, client: &FunctionClient, table: Option<&str>) -> String {
        let schemas = std::slice::from_ref(&self.schema);
        if settings::standard_catalog(client) {
            queries::standard_tables(schemas, table)
        } else {
            queries::tables(catalog.version, schemas, table)
        }
    }

    /// The query whose result changes with the tables, if they are to be checked at all.
    fn staleness_query(&self, client: &FunctionClient) -> Result<Option<String>> {
        if !settings::flag(
            client,
            "pg_staleness_query_enabled",
            !settings::standard_catalog(client),
        ) {
            return Ok(None);
        }
        let custom = settings::text(client, "pg_staleness_query")?.filter(|query| !query.is_empty());
        if custom.as_ref().is_some_and(|query| !query.contains("${SCHEMA}")) {
            return Err(Error::invalid_input(
                "pg_staleness_query must contain a ${SCHEMA} placeholder",
            ));
        }
        let query = custom.as_deref().unwrap_or(queries::STALENESS);
        Ok(Some(query.replace("${SCHEMA}", &literal(&self.schema))))
    }

    /// Notes the state of the server that this transaction sees. The entries show it from now
    /// on, for others once the transaction has committed.
    fn stage_signature(self: &Arc<Self>, pg: &PgTransaction) -> Result<()> {
        if let Some(query) = self.staleness_query(pg.client())? {
            pg.stage_signature(self.clone(), signature(&pg.query(&query)?)?);
        }
        Ok(())
    }

    fn read(
        &self,
        catalog: &PgCatalog,
        pg: &PgTransaction,
        rows: &Slice,
    ) -> Result<Vec<(String, Arc<CatalogEntry>)>> {
        let mut tables: Vec<Table> = Vec::new();
        for row in rows.range() {
            let name = rows.text(row, 1);
            if tables.last().is_none_or(|table| table.name != name) {
                tables.push(Table {
                    name: name.to_owned(),
                    pages: rows.number(row, 2),
                    comment: comment(rows, row, 14),
                    ..Table::default()
                });
            }
            if let Some(table) = tables.last_mut() {
                if rows.get(row, 3).is_none() {
                    table.add_constraint(rows, row);
                } else {
                    table.add_column(catalog, pg, rows, row)?;
                }
            }
        }
        tables
            .into_iter()
            .map(|table| {
                let name = table.name.clone();
                let mut entry = table.finish(catalog, &self.schema)?;
                entry.internal = self.internal;
                Ok((name, Arc::new(entry)))
            })
            .collect()
    }
}

fn comment(rows: &Slice, row: usize, column: usize) -> Value {
    rows.get(row, column).map_or_else(
        || Value::null(roastedduck_types::LogicalType::SQLNULL),
        Value::varchar,
    )
}

fn signature(result: &TextResult) -> Result<String> {
    if result.columns.len() < 3 {
        return Err(Error::invalid_input(format!(
            "pg_staleness_query must return at least 3 columns (identity, name, revision marker), got {}",
            result.columns.len()
        )));
    }
    let mut signature = String::new();
    for row in 0..result.len() {
        for (column, end) in ['\0', '\0', '\u{1}'].into_iter().enumerate() {
            signature.push_str(result.get(row, column).unwrap_or_default());
            signature.push(end);
        }
    }
    Ok(signature)
}

/// A table while its rows are read (`PostgresTableInfo`).
#[derive(Default)]
struct Table {
    name: String,
    pages: i64,
    comment: Value,
    columns: Vec<PgColumn>,
    comments: Vec<Value>,
    not_null: Vec<usize>,
    /// The columns by the number that constraints refer to them with.
    numbers: HashMap<i64, usize>,
    /// The columns of each constraint, and whether it is the primary key.
    unique: Vec<(Vec<usize>, bool)>,
}

impl Table {
    fn add_column(
        &mut self,
        catalog: &PgCatalog,
        pg: &PgTransaction,
        rows: &Slice,
        row: usize,
    ) -> Result<()> {
        let ty = TypeName {
            name: catalog_name(rows.text(row, 4)).to_owned(),
            schema: rows.text(row, 12).to_owned(),
            modifier: rows.number(row, 5),
            dimensions: rows.number(row, 6).max(0) as usize,
            redshift: catalog.version.redshift(),
        };
        let (logical_type, postgres) = catalog.column_type(pg, &ty)?;
        let qualifier = if ty.schema.is_empty() {
            String::new()
        } else {
            format!("{}.", identifier(&ty.schema))
        };
        let index = self.columns.len();
        self.columns.push(PgColumn {
            name: rows.text(row, 3).to_owned(),
            logical_type,
            postgres,
            type_name: Some(format!("{qualifier}{}", identifier(&ty.name))),
            default: match rows.get(row, 15) {
                None => ColumnDefault::None,
                Some("g") => ColumnDefault::Generated,
                Some(_) => ColumnDefault::Value,
            },
        });
        self.comments.push(match rows.get(row, 13) {
            Some("") => Value::null(roastedduck_types::LogicalType::SQLNULL),
            _ => comment(rows, row, 13),
        });
        if rows.get(row, 7).is_some() {
            self.numbers.insert(rows.number(row, 7), index);
        }
        if rows.text(row, 8) == "t" {
            self.not_null.push(index);
        }
        Ok(())
    }

    fn add_constraint(&mut self, rows: &Slice, row: usize) {
        let key = rows.text(row, 11);
        let columns = key
            .strip_prefix('{')
            .and_then(|key| key.strip_suffix('}'))
            .and_then(|key| {
                key.split(',')
                    .map(|number| self.numbers.get(&number.parse().ok()?).copied())
                    .collect::<Option<Vec<_>>>()
            });
        // Of a column that is not here nothing can be said.
        if let Some(columns) = columns {
            self.unique.push((columns, rows.text(row, 10) == "p"));
        }
    }

    fn finish(self, catalog: &PgCatalog, schema: &str) -> Result<CatalogEntry> {
        // Names that differ in case only are one name here. The server gets its own.
        let mut names = self
            .columns
            .iter()
            .map(|column| ByteString::from(column.name.as_str()))
            .collect::<Vec<_>>();
        roastedduck_planner::deduplicate_columns(&mut names);
        let mut constraints = Vec::with_capacity(self.not_null.len() + self.unique.len());
        for index in &self.not_null {
            constraints.push(Constraint::NotNull(NotNullConstraint {
                index: LogicalIndex(*index as u64),
            }));
        }
        for (columns, is_primary_key) in self.unique {
            constraints.push(Constraint::Unique(UniqueConstraint {
                is_primary_key,
                index: LogicalIndex(u64::MAX),
                columns: columns.into_iter().map(|index| names[index].clone()).collect(),
            }));
        }
        let columns = names
            .into_iter()
            .zip(&self.columns)
            .zip(self.comments)
            .map(|((name, column), comment)| TableColumn {
                name,
                logical_type: column.logical_type.clone(),
                default_value: None,
                generated: None,
                comment,
                compression_type: CompressionType::CompressionAuto,
            })
            .collect();
        let backend = PgTable {
            catalog: catalog.own.clone(),
            schema: schema.to_owned(),
            name: self.name.clone(),
            columns: self.columns,
            pages: Arc::new(AtomicI64::new(self.pages)),
        };
        let table = TableEntry {
            columns,
            not_null_columns: self.not_null,
            constraints,
            backend: Some(Arc::new(backend)),
            ..TableEntry::default()
        };
        let mut entry = catalog.native()?.new_entry(self.name, EntryKind::Table(table));
        entry.comment = self.comment;
        Ok(entry)
    }
}
