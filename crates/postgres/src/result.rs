//! The complete result of a statement, as text (libpq's `PGresult`).
use roastedduck_common::{Error, Result};
use std::ops::Range;

/// The rows a statement returned, in PostgreSQL's text format. All values share one buffer:
/// a catalog has many thousands of short ones.
#[derive(Clone, Debug, Default)]
pub struct TextResult {
    pub columns: Vec<String>,
    /// Whether the statement returns rows at all (`PGRES_TUPLES_OK`).
    pub has_rows: bool,
    /// The tag of a finished command, such as `INSERT 0 3`.
    pub command: String,
    text: String,
    cells: Vec<Option<Range<u32>>>,
    rows: usize,
}

impl TextResult {
    pub fn len(&self) -> usize {
        self.rows
    }
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }
    pub fn get(&self, row: usize, column: usize) -> Option<&str> {
        let cell = self.cells.get(row * self.columns.len() + column)?.as_ref()?;
        self.text.get(cell.start as usize..cell.end as usize)
    }
    /// The number of rows that the command changed, or -1 if its tag has none.
    pub fn affected_rows(&self) -> i64 {
        affected_rows(&self.command)
    }

    /// Appends the row of a `DataRow` message.
    pub(crate) fn push_row(&mut self, mut body: &[u8]) -> Result<()> {
        let count = take_i16(&mut body)?.max(0) as usize;
        for column in 0..self.columns.len() {
            let length = if column < count { take_i32(&mut body)? } else { -1 };
            if length < 0 {
                self.cells.push(None);
                continue;
            }
            let bytes = take(&mut body, length as usize)?;
            let text = std::str::from_utf8(bytes)
                .map_err(|_| Error::invalid_input("Invalid unicode (byte sequence mismatch) detected"))?;
            let start = self.text.len();
            self.text.push_str(text);
            if u32::try_from(self.text.len()).is_err() {
                return Err(Error::out_of_range("Postgres result is larger than 4GB"));
            }
            self.cells.push(Some(start as u32..self.text.len() as u32));
        }
        self.rows += 1;
        Ok(())
    }
}

/// The row count at the end of a command tag (`PQcmdTuples`).
pub(crate) fn affected_rows(command: &str) -> i64 {
    let counted = [
        "INSERT", "UPDATE", "DELETE", "MERGE", "SELECT", "COPY", "MOVE", "FETCH",
    ]
    .iter()
    .any(|name| command.starts_with(name));
    counted
        .then(|| command.rsplit(' ').next()?.parse().ok())
        .flatten()
        .unwrap_or(-1)
}

/// A column of a result, as its `RowDescription` message describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub oid: u32,
    pub modifier: i32,
}

/// What the server knows about a prepared statement.
#[derive(Clone, Debug, Default)]
pub struct Description {
    pub columns: Vec<Column>,
    pub parameters: Vec<u32>,
}

pub(crate) fn columns(mut body: &[u8]) -> Result<Vec<Column>> {
    let count = take_i16(&mut body)?;
    let mut columns = Vec::with_capacity(count.max(0) as usize);
    for _ in 0..count {
        let end = body.iter().position(|byte| *byte == 0).ok_or_else(truncated)?;
        let name = String::from_utf8_lossy(take(&mut body, end)?).into_owned();
        take(&mut body, 1 + 4 + 2)?;
        let oid = take_i32(&mut body)? as u32;
        take(&mut body, 2)?;
        let modifier = take_i32(&mut body)?;
        take(&mut body, 2)?;
        columns.push(Column { name, oid, modifier });
    }
    Ok(columns)
}

pub(crate) fn parameter_types(mut body: &[u8]) -> Result<Vec<u32>> {
    let count = take_i16(&mut body)?;
    (0..count).map(|_| Ok(take_i32(&mut body)? as u32)).collect()
}

pub(crate) fn command_tag(body: &[u8]) -> String {
    String::from_utf8_lossy(body.strip_suffix(&[0]).unwrap_or(body)).into_owned()
}

fn truncated() -> Error {
    Error::internal("PostgreSQL sent a message that is shorter than its content")
}
fn take<'a>(body: &mut &'a [u8], count: usize) -> Result<&'a [u8]> {
    let (bytes, rest) = body.split_at_checked(count).ok_or_else(truncated)?;
    *body = rest;
    Ok(bytes)
}
fn take_i16(body: &mut &[u8]) -> Result<i16> {
    let bytes = take(body, 2)?;
    Ok(i16::from_be_bytes([bytes[0], bytes[1]]))
}
fn take_i32(body: &mut &[u8]) -> Result<i32> {
    let bytes = take(body, 4)?;
    Ok(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_share_one_buffer() {
        let mut result = TextResult {
            columns: vec!["a".into(), "b".into()],
            ..TextResult::default()
        };
        result.push_row(b"\0\x02\0\0\0\x02hi\xff\xff\xff\xff").unwrap();
        result.push_row(b"\0\x02\0\0\0\0\0\0\0\x01x").unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!((result.get(0, 0), result.get(0, 1)), (Some("hi"), None));
        assert_eq!((result.get(1, 0), result.get(1, 1)), (Some(""), Some("x")));
        assert!(result.push_row(b"\0\x02\0\0\0\x09hi").is_err());
    }

    #[test]
    fn only_some_commands_count_rows() {
        assert_eq!(affected_rows("INSERT 0 3"), 3);
        assert_eq!(affected_rows("DELETE 7"), 7);
        assert_eq!(affected_rows("CREATE TABLE"), -1);
        assert_eq!(affected_rows(""), -1);
    }
}
