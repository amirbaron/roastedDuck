//! The field layout that query results and binary COPY data share: each row is a field
//! count followed by the length and the bytes of every field.
use roastedduck_common::{Error, ErrorKind, Result};

/// The first bytes of binary COPY data, up to its flags and extension area.
const COPY_SIGNATURE: &[u8] = b"PGCOPY\n\xff\r\n\0";
const COPY_HEADER_BYTES: usize = COPY_SIGNATURE.len() + 8;

/// Where a field's bytes are; NULL has a negative length.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Field {
    pub(crate) start: usize,
    pub(crate) length: i32,
}

/// The fields of some rows, found in one pass so that they can be decoded by column.
#[derive(Debug, Default)]
pub struct RowFields {
    fields: Vec<Field>,
    columns: usize,
}

/// The rows of a [`RowFields`] with the bytes that they are in.
#[derive(Clone, Copy, Debug)]
pub struct Batch<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) fields: &'a [Field],
    pub(crate) columns: usize,
}

impl<'a> Batch<'a> {
    pub fn rows(&self) -> usize {
        self.fields.len().checked_div(self.columns).unwrap_or(0)
    }
    pub fn get(&self, row: usize, column: usize) -> Option<&'a [u8]> {
        let field = self.fields[row * self.columns + column];
        (field.length >= 0).then(|| &self.bytes[field.start..field.start + field.length as usize])
    }
}

/// How much of the data [`RowFields::split`] used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Split {
    /// It stopped at this position: the rows are complete, or the data ends within a row.
    At(usize),
    /// It found the trailer that ends COPY data.
    End,
}

impl RowFields {
    /// Forgets the rows and expects ones of `columns` fields.
    pub fn reset(&mut self, columns: usize) {
        self.fields.clear();
        self.columns = columns;
    }
    pub fn rows(&self) -> usize {
        self.fields.len().checked_div(self.columns).unwrap_or(0)
    }
    pub fn batch<'a>(&'a self, bytes: &'a [u8]) -> Batch<'a> {
        Batch {
            bytes,
            fields: &self.fields,
            columns: self.columns,
        }
    }

    /// Finds the fields of the rows from `position`, until there are `limit` rows.
    pub fn split(&mut self, bytes: &[u8], mut position: usize, limit: usize) -> Result<Split> {
        while self.rows() < limit && position < bytes.len() {
            let row = position;
            let Some(count) = bytes.get(position..position + 2) else {
                return Ok(Split::At(row));
            };
            let count = i16::from_be_bytes([count[0], count[1]]);
            if count <= 0 {
                return Ok(Split::End);
            }
            if count as usize != self.columns {
                return Err(Error::invalid_input(format!(
                    "Postgres binary reader - expected {} field(s) per row, got {count}",
                    self.columns
                )));
            }
            position += 2;
            let complete = self.fields.len();
            for _ in 0..count {
                let length = bytes
                    .get(position..position + 4)
                    .map(|length| i32::from_be_bytes([length[0], length[1], length[2], length[3]]));
                let end = length.map(|length| position + 4 + length.max(0) as usize);
                let (Some(length), Some(end)) = (length, end.filter(|end| *end <= bytes.len())) else {
                    self.fields.truncate(complete);
                    return Ok(Split::At(row));
                };
                self.fields.push(Field {
                    start: position + 4,
                    length,
                });
                position = end;
            }
        }
        Ok(Split::At(position))
    }
}

/// Checks the header of binary COPY data and returns its length.
pub fn check_header(bytes: &[u8]) -> Result<usize> {
    if bytes.len() < COPY_HEADER_BYTES {
        return Err(io("Unable to read binary COPY data, invalid header"));
    }
    if !bytes.starts_with(COPY_SIGNATURE) {
        return Err(io("Expected Postgres binary COPY header, got something else"));
    }
    Ok(COPY_HEADER_BYTES)
}

fn io(message: &'static str) -> Error {
    Error::new(ErrorKind::Io, message)
}

/// The error of a value or row that claims to be longer than its data.
pub(crate) fn out_of_buffer(function: &str) -> Error {
    Error::new(
        ErrorKind::Io,
        format!("Postgres binary reader - out of buffer in {function}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_split_into_fields() {
        let bytes = b"\0\x02\0\0\0\x01a\xff\xff\xff\xff\0\x02\0\0\0\0\0\0\0\x02bc\0\x02\0\0\0\x09";
        let mut fields = RowFields::default();
        fields.reset(2);
        // The third row is not complete.
        assert_eq!(fields.split(bytes, 0, 10).unwrap(), Split::At(23));
        let batch = fields.batch(bytes);
        assert_eq!(batch.rows(), 2);
        assert_eq!((batch.get(0, 0), batch.get(0, 1)), (Some(&b"a"[..]), None));
        assert_eq!(
            (batch.get(1, 0), batch.get(1, 1)),
            (Some(&b""[..]), Some(&b"bc"[..]))
        );
        fields.reset(2);
        assert_eq!(fields.split(bytes, 0, 1).unwrap(), Split::At(11));
        assert_eq!(fields.split(b"\xff\xff", 0, 2).unwrap(), Split::End);
        fields.reset(3);
        assert!(fields.split(bytes, 0, 1).is_err());
    }

    #[test]
    fn copy_data_has_a_header() {
        assert_eq!(
            check_header(b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0\0\x01").unwrap(),
            19
        );
        assert!(check_header(b"PGCOPY\n\xff\r\n\0").is_err());
        assert!(check_header(&[0; 19]).is_err());
    }
}
