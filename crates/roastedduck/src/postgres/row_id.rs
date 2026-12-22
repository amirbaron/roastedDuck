//! The rows that an UPDATE or DELETE changes. The server tells them apart by table and `ctid`: a
//! partitioned table, or one that others inherit from, has rows of several tables, and the
//! `ctid` is unique only within each. DuckDB's extension has the `ctid` alone, and changes
//! rows of other partitions as well.
//!
//! A row id has the position in the page in its lowest 16 bits, then the page in 32 bits, and
//! above them the number of the table among those that the statement has read.
use roastedduck_common::{Error, Result};
use roastedduck_types::{DataChunk, Vector};
use std::sync::{Mutex, PoisonError};

const TABLE_SHIFT: u32 = 48;
const PAGE_SHIFT: u32 = 16;

/// The object ids of the tables that hold the rows of one relation.
#[derive(Debug, Default)]
pub(super) struct RowTables(Mutex<Vec<i64>>);

impl RowTables {
    fn number(tables: &mut Vec<i64>, oid: i64) -> Result<i64> {
        let number = tables.iter().position(|table| *table == oid).unwrap_or_else(|| {
            tables.push(oid);
            tables.len() - 1
        });
        i16::try_from(number)
            .map(i64::from)
            .map_err(|_| Error::invalid_input("Postgres mutation of a table with more than 32768 partitions"))
    }

    /// Adds the table of each row, which is in the last column, to the `ctid` in `column`.
    pub fn complete(&self, chunk: DataChunk, column: usize) -> Result<DataChunk> {
        let count = chunk.len();
        let mut columns = chunk.into_columns();
        let missing = || Error::internal("Postgres scan without row identity");
        let oids = columns.pop().ok_or_else(missing)?;
        let ids = columns.get_mut(column).ok_or_else(missing)?;
        let mut completed = Vector::flat(roastedduck_types::LogicalType::BIGINT, count);
        {
            let (oids, ids) = (oids.unified::<i64>(), ids.unified::<i64>());
            let mut tables = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let mut last = None;
            for (row, target) in completed.values_mut::<i64>()[..count].iter_mut().enumerate() {
                let oid = oids.get(row).ok_or_else(missing)?;
                let number = match last {
                    Some((table, number)) if table == oid => number,
                    _ => Self::number(&mut tables, oid)?,
                };
                last = Some((oid, number));
                *target = ids.get(row).ok_or_else(missing)? | number << TABLE_SHIFT;
            }
        }
        *ids = completed;
        Ok(DataChunk::new(columns, count))
    }

    /// The table and the `ctid` of each row, as the server writes them.
    pub fn rows(&self, ids: &Vector, count: usize) -> Result<Vec<(i64, String)>> {
        let ids = ids.unified::<i64>();
        let tables = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        (0..count)
            .map(|row| {
                let id = ids
                    .get(row)
                    .ok_or_else(|| Error::invalid_input("Postgres mutation requires a non-NULL CTID"))?;
                let table = usize::try_from(id >> TABLE_SHIFT)
                    .ok()
                    .and_then(|number| tables.get(number))
                    .ok_or_else(|| Error::internal("Postgres mutation of a row that was not read"))?;
                let page = id >> PAGE_SHIFT & 0xFFFF_FFFF;
                Ok((*table, format!("'({page},{})'", id & 0xFFFF)))
            })
            .collect()
    }
}
