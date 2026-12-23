//! INSERT, UPDATE and DELETE of the server's tables (`postgres_insert.cpp`,
//! `postgres_update.cpp`, `postgres_delete.cpp`).
use roastedduck_catalog::backend::TableMutation;
use roastedduck_common::{Error, Result};
use roastedduck_function::cast::{CastFunctionSet, CastParameters, cast_vector};
use roastedduck_postgres::types::type_sql;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId as L, Vector};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use super::catalog::table::{ColumnDefault, PgColumn, PgTable};
use super::connection::CopyIn;
use super::copy::{self, CopyFormat, CopyRows};
use super::row_id::RowTables;
use super::transaction::PgTransaction;
use super::{identifier, literal_bytes, short_identifier};

/// The columns of the rows that are inserted, which are all of the table's.
#[derive(Debug)]
struct InsertColumns {
    relation: String,
    names: Vec<String>,
    defaults: Vec<ColumnDefault>,
}

impl InsertColumns {
    fn new(table: &PgTable) -> Self {
        Self {
            relation: table.relation(),
            names: table.columns.iter().map(|column| column.name.clone()).collect(),
            defaults: table.columns.iter().map(|column| column.default).collect(),
        }
    }

    fn check(&self, chunk: &DataChunk) -> Result<()> {
        if chunk.column_count() != self.names.len() {
            return Err(Error::internal(format!(
                "PostgresInsert: expected {} input columns, got {}",
                self.names.len(),
                chunk.column_count()
            )));
        }
        for ((name, default), values) in self.names.iter().zip(&self.defaults).zip(chunk.columns()) {
            if *default == ColumnDefault::Generated && (0..chunk.len()).any(|row| !values.is_null(row)) {
                return Err(Error::invalid_input(format!(
                    "Cannot insert into a generated column \"{name}\""
                )));
            }
        }
        Ok(())
    }

    /// Whether the server fills in a value.
    fn uses_default(&self, chunk: &DataChunk, column: usize, row: usize) -> bool {
        match self.defaults[column] {
            ColumnDefault::None => false,
            ColumnDefault::Generated => true,
            ColumnDefault::Value => chunk.column(column).is_null(row),
        }
    }

    /// Inserts rows without a value of their own.
    fn insert_defaults(&self, pg: &PgTransaction, count: usize) -> Result<()> {
        pg.connection()?
            .query(&format!(
                "INSERT INTO {} SELECT FROM generate_series(1, {count})",
                self.relation
            ))
            .map(drop)
    }
}

/// Inserts with `COPY`. It has no way to ask for the default of a single value, so that rows
/// for which the server fills in other columns need another COPY, without these columns.
#[derive(Debug)]
pub(super) struct CopyInsert {
    pg: Arc<PgTransaction>,
    columns: InsertColumns,
    rows: CopyRows,
    /// The COPY for the columns with values.
    copy: Option<(Vec<bool>, CopyIn)>,
    pages: Arc<AtomicI64>,
    count: u64,
}

impl CopyInsert {
    pub fn new(pg: Arc<PgTransaction>, table: &PgTable) -> Result<Self> {
        let format = table.copy_format(pg.client())?;
        Ok(Self {
            columns: InsertColumns::new(table),
            rows: CopyRows::new(format, pg.client())?,
            pg,
            copy: None,
            pages: table.pages.clone(),
            count: 0,
        })
    }

    /// The statement for rows whose `defaults` the server fills in.
    fn statement(&mut self, defaults: &[bool]) -> CopyIn {
        if let Some((known, copy)) = &self.copy
            && known == defaults
        {
            return copy.clone();
        }
        let names: Vec<_> = self
            .columns
            .names
            .iter()
            .zip(defaults)
            .filter(|(_, default)| !**default)
            .map(|(name, _)| name.as_str())
            .collect();
        let copy = self.rows.statement(&self.columns.relation, &names);
        self.copy = Some((defaults.to_vec(), copy.clone()));
        copy
    }
}

impl TableMutation for CopyInsert {
    fn sink(&mut self, chunk: &DataChunk) -> Result<()> {
        self.columns.check(chunk)?;
        let columns: Vec<_> = (0..chunk.column_count()).collect();
        let vectors: Vec<_> = chunk.columns().iter().collect();
        let prepared = self.rows.prepare(&vectors, chunk.len())?;
        let mut start = 0;
        while start < chunk.len() {
            let defaults: Vec<_> = columns
                .iter()
                .map(|column| self.columns.uses_default(chunk, *column, start))
                .collect();
            let same = |row: &usize| {
                columns
                    .iter()
                    .all(|column| self.columns.uses_default(chunk, *column, *row) == defaults[*column])
            };
            let end = if self.columns.defaults.contains(&ColumnDefault::Value) {
                (start + 1..chunk.len())
                    .find(|row| !same(row))
                    .unwrap_or(chunk.len())
            } else {
                chunk.len()
            };
            let values: Vec<_> = prepared
                .iter()
                .zip(&defaults)
                .filter(|(_, default)| !**default)
                .map(|(vector, _)| vector)
                .collect();
            if values.is_empty() {
                self.columns.insert_defaults(&self.pg, end - start)?;
            } else {
                let copy = self.statement(&defaults);
                let rows = self.rows.encode(&values, start..end)?;
                self.pg.connection()?.copy_rows(&copy, rows)?;
            }
            start = end;
        }
        self.count += chunk.len() as u64;
        Ok(())
    }

    fn finish(&mut self) -> Result<u64> {
        self.pg.connection()?.finish_copy()?;
        // About 8 bytes for each value.
        let rows_per_page = (8192 / (self.columns.names.len().max(1) as u64 * 8)).max(1);
        self.pages
            .fetch_add((self.count / rows_per_page) as i64, Ordering::AcqRel);
        Ok(self.count)
    }
}

/// Inserts with `INSERT ... VALUES`, for servers that have no `COPY`.
#[derive(Debug)]
pub(super) struct PlainInsert {
    pg: Arc<PgTransaction>,
    columns: InsertColumns,
    insert: String,
    values: Vec<u8>,
    count: u64,
}

/// From this length on the values go to the server.
const FLUSH_SIZE: usize = 8000;

impl PlainInsert {
    pub fn new(pg: Arc<PgTransaction>, table: &PgTable) -> Self {
        let columns = InsertColumns::new(table);
        let names: Vec<_> = columns
            .names
            .iter()
            .zip(&columns.defaults)
            .filter(|(_, default)| **default != ColumnDefault::Generated)
            .map(|(name, _)| identifier(name))
            .collect();
        Self {
            insert: format!("INSERT INTO {} ({}) VALUES ", columns.relation, names.join(", ")),
            pg,
            columns,
            values: Vec::new(),
            count: 0,
        }
    }

    fn flush(&mut self) -> Result<()> {
        if self.values.is_empty() {
            return Ok(());
        }
        let values = std::str::from_utf8(&self.values)
            .map_err(|_| Error::invalid_input("Invalid UTF-8 in the values of an INSERT into Postgres"))?;
        self.pg.connection()?.query(&format!("{}{values}", self.insert))?;
        self.values.clear();
        Ok(())
    }
}

impl TableMutation for PlainInsert {
    fn sink(&mut self, chunk: &DataChunk) -> Result<()> {
        self.columns.check(chunk)?;
        self.count += chunk.len() as u64;
        if self
            .columns
            .defaults
            .iter()
            .all(|default| *default == ColumnDefault::Generated)
        {
            return self.columns.insert_defaults(&self.pg, chunk.len());
        }
        let columns = chunk
            .columns()
            .iter()
            .map(|values| SqlValues::new(values, chunk.len()))
            .collect::<Result<Vec<_>>>()?;
        for row in 0..chunk.len() {
            self.values
                .extend_from_slice(if self.values.is_empty() { b"(" } else { b", (" });
            let mut first = true;
            for (index, column) in columns.iter().enumerate() {
                if self.columns.defaults[index] == ColumnDefault::Generated {
                    continue;
                }
                if !std::mem::take(&mut first) {
                    self.values.extend_from_slice(b", ");
                }
                if self.columns.uses_default(chunk, index, row) {
                    self.values.extend_from_slice(b"DEFAULT");
                } else {
                    column.append(row, &mut self.values);
                }
            }
            self.values.push(b')');
            if self.values.len() >= FLUSH_SIZE {
                self.flush()?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<u64> {
        self.flush()?;
        Ok(self.count)
    }
}

/// A column whose values are written into a statement.
enum SqlValues {
    Blob(Vector),
    /// Texts, and whether they are the text of a number, which needs no quotes.
    Text(Vector, bool),
}

impl SqlValues {
    fn new(values: &Vector, count: usize) -> Result<Self> {
        let ty = values.logical_type();
        let is_number = match ty.id() {
            L::Blob => return Ok(Self::Blob(values.clone())),
            L::List | L::Struct | L::Array => {
                return Err(Error::invalid_input(format!(
                    "Insertion of '{ty}' columns is not supported with compatibility mode enabled ('pg_use_text_protocol' option)"
                )));
            }
            L::Boolean
            | L::TinyInt
            | L::SmallInt
            | L::Integer
            | L::BigInt
            | L::UTinyInt
            | L::USmallInt
            | L::UInteger
            | L::UBigInt
            | L::Float
            | L::Double => true,
            _ => false,
        };
        let text = cast_vector(
            &CastFunctionSet::new(),
            values,
            &LogicalType::VARCHAR,
            count,
            &mut CastParameters::default(),
        )?;
        Ok(Self::Text(text, is_number))
    }

    fn append(&self, row: usize, output: &mut Vec<u8>) {
        match self {
            Self::Blob(values) | Self::Text(values, _) if values.is_null(row) => {
                output.extend_from_slice(b"NULL");
            }
            Self::Blob(values) => {
                output.extend_from_slice(b"'\\x");
                copy::hex(values.string_bytes(row), output);
                output.extend_from_slice(b"'::BYTEA");
            }
            Self::Text(values, is_number) => {
                let text = values.string_bytes(row);
                // `nan` and `inf` are no numbers in SQL.
                let quoted = !is_number || matches!(text, b"nan" | b"-nan" | b"inf" | b"-inf");
                if quoted {
                    output.extend_from_slice(&literal_bytes(text));
                } else {
                    output.extend_from_slice(text);
                }
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Delete {
    pg: Arc<PgTransaction>,
    relation: String,
    tables: Arc<RowTables>,
    row_id: usize,
    /// The positions of the rows to delete from each table.
    rows: BTreeMap<i64, String>,
    count: u64,
}

/// From this length on the row positions go to the server.
const MAX_ROWS_LENGTH: usize = 3000;

impl Delete {
    pub fn new(pg: Arc<PgTransaction>, table: &PgTable, row_id: usize) -> Self {
        Self {
            tables: pg.row_tables(&table.relation()),
            relation: format!("{}.{}", identifier(&table.schema), short_identifier(&table.name)),
            row_id,
            rows: BTreeMap::new(),
            pg,
            count: 0,
        }
    }

    fn delete(&self, table: i64, rows: &str) -> Result<()> {
        self.pg
            .query(&format!(
                "DELETE FROM {} WHERE ctid IN ({rows}) AND tableoid={table}",
                self.relation
            ))
            .map(drop)
    }
}

impl TableMutation for Delete {
    fn sink(&mut self, chunk: &DataChunk) -> Result<()> {
        for (table, position) in self.tables.rows(chunk.column(self.row_id), chunk.len())? {
            let rows = self.rows.entry(table).or_default();
            if !rows.is_empty() {
                rows.push(',');
            }
            *rows += &position;
            if rows.len() > MAX_ROWS_LENGTH {
                let rows = std::mem::take(rows);
                self.delete(table, &rows)?;
            }
        }
        self.count += chunk.len() as u64;
        Ok(())
    }

    fn finish(&mut self) -> Result<u64> {
        for (table, rows) in std::mem::take(&mut self.rows) {
            if !rows.is_empty() {
                self.delete(table, &rows)?;
            }
        }
        Ok(self.count)
    }
}

/// Sends the new values to a temporary table, from which the server updates its own.
#[derive(Debug)]
pub(super) struct Update {
    pg: Arc<PgTransaction>,
    tables: Arc<RowTables>,
    sql: String,
    copy: CopyIn,
    rows: CopyRows,
    count: u64,
}

impl Update {
    pub fn new(
        pg: Arc<PgTransaction>,
        table: &PgTable,
        columns: &[&PgColumn],
        defaults: &[bool],
    ) -> Result<Self> {
        let mut random = roastedduck_function::random::RandomEngine::default();
        let bits =
            u128::from(random.next_random_integer64()) << 64 | u128::from(random.next_random_integer64());
        let updates = identifier(&format!(
            "update_data_{}",
            roastedduck_types::Uuid::from_u128(bits)
        ));
        let mut definitions = String::new();
        for column in columns {
            // The types that only the server has a name for.
            let is_named = column
                .logical_type
                .contains_type(|ty| matches!(ty.id(), L::Enum | L::Struct));
            let ty = match &column.type_name {
                Some(name) if is_named => name.clone(),
                _ => type_sql(&column.logical_type)?,
            };
            definitions += &format!("{} {ty}, ", identifier(&column.name));
        }
        pg.query(&format!(
            "CREATE LOCAL TEMPORARY TABLE {updates}({definitions}__page_id_string VARCHAR, __page_id_table BIGINT) ON COMMIT DROP;"
        ))?;
        let assignments: Vec<_> = columns
            .iter()
            .zip(defaults)
            .map(|(column, is_default)| {
                let name = identifier(&column.name);
                match column.assignment_type() {
                    _ if *is_default => format!("{name} = DEFAULT"),
                    Some(ty) => format!("{name} = CAST({updates}.{name} AS {ty})"),
                    None => format!("{name} = {updates}.{name}"),
                }
            })
            .collect();
        let rows = CopyRows::new(CopyFormat::Text, pg.client())?;
        Ok(Self {
            sql: format!(
                "UPDATE {} SET {} FROM {updates} WHERE {name}.ctid={updates}.__page_id_string::TID AND {name}.tableoid={updates}.__page_id_table",
                table.relation(),
                assignments.join(", "),
                name = identifier(&table.name)
            ),
            tables: pg.row_tables(&table.relation()),
            copy: rows.statement(&updates, &[]),
            pg,
            rows,
            count: 0,
        })
    }
}

impl TableMutation for Update {
    fn sink(&mut self, chunk: &DataChunk) -> Result<()> {
        let Some((ids, values)) = chunk.columns().split_last() else {
            return Err(Error::internal("UPDATE without row identity"));
        };
        let mut positions = Vector::flat(LogicalType::VARCHAR, chunk.len());
        let mut tables = Vector::flat(LogicalType::VARCHAR, chunk.len());
        for (row, (table, position)) in self.tables.rows(ids, chunk.len())?.iter().enumerate() {
            super::text::set_text(&mut positions, row, Some(position.as_bytes()));
            super::text::set_text(&mut tables, row, Some(table.to_string().as_bytes()));
        }
        let mut prepared = self
            .rows
            .prepare(&values.iter().collect::<Vec<_>>(), chunk.len())?;
        prepared.push(positions);
        prepared.push(tables);
        let rows = self
            .rows
            .encode(&prepared.iter().collect::<Vec<_>>(), 0..chunk.len())?;
        self.pg.connection()?.copy_rows(&self.copy, rows)?;
        self.count += chunk.len() as u64;
        Ok(())
    }

    fn finish(&mut self) -> Result<u64> {
        // Any statement ends the COPY.
        self.pg.query(&self.sql)?;
        Ok(self.count)
    }
}
