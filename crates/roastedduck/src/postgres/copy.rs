//! Rows for `COPY ... FROM STDIN` (`postgres_copy_to.cpp`).
use roastedduck_common::{Error, Result};
use roastedduck_function::FunctionClient;
use roastedduck_function::cast::{CastFunctionSet, CastParameters, cast_vector};
use roastedduck_postgres::encode::{self, COPY_FOOTER, COPY_HEADER, TEXT_FOOTER, quote_nested};
use roastedduck_types::{ListEntry, LogicalType, LogicalTypeId as L, StringT, Vector};
use std::ops::Range;

use super::connection::CopyIn;
use super::{identifier, settings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CopyFormat {
    Binary,
    Text,
}

/// Turns rows into the data of a COPY.
#[derive(Debug)]
pub(super) struct CopyRows {
    format: CopyFormat,
    /// What NUL bytes are written as, which the server cannot store.
    null_replacement: Option<String>,
    buffer: Vec<u8>,
}

impl CopyRows {
    pub fn new(format: CopyFormat, client: &FunctionClient) -> Result<Self> {
        Ok(Self {
            format,
            null_replacement: settings::text(client, "pg_null_byte_replacement")?,
            buffer: Vec::new(),
        })
    }

    /// The statement that takes values for `columns` of `relation`, or for all of them.
    pub fn statement(&self, relation: &str, columns: &[&str]) -> CopyIn {
        let columns = if columns.is_empty() {
            String::new()
        } else {
            let names: Vec<_> = columns.iter().map(|name| identifier(name)).collect();
            format!("({}) ", names.join(", "))
        };
        let (format, header, footer) = match self.format {
            CopyFormat::Binary => ("BINARY", COPY_HEADER, COPY_FOOTER),
            CopyFormat::Text => ("TEXT, NULL '\u{8}'", b"".as_slice(), TEXT_FOOTER),
        };
        CopyIn {
            sql: format!("COPY {relation} {columns}FROM STDIN (FORMAT {format})"),
            header,
            footer,
        }
    }

    /// The columns in the form that [`Self::encode`] takes.
    pub fn prepare(&self, columns: &[&Vector], count: usize) -> Result<Vec<Vector>> {
        columns
            .iter()
            .map(|column| match self.format {
                CopyFormat::Binary => Ok((*column).clone()),
                CopyFormat::Text => to_text(column, count),
            })
            .collect()
    }

    /// The rows of prepared columns as data.
    pub fn encode(&mut self, columns: &[&Vector], rows: Range<usize>) -> Result<&[u8]> {
        let null_replacement = self.null_replacement.as_deref().map(str::as_bytes);
        self.buffer.clear();
        match self.format {
            CopyFormat::Binary => encode::append_rows(columns, rows, null_replacement, &mut self.buffer)?,
            CopyFormat::Text => encode::append_text_rows(columns, rows, null_replacement, &mut self.buffer)?,
        }
        Ok(&self.buffer)
    }
}

/// The values as the server reads them (`CastToPostgresVarchar`).
fn to_text(source: &Vector, count: usize) -> Result<Vector> {
    let ty = source.logical_type();
    match ty.id() {
        L::Varchar => Ok(source.clone()),
        L::List => lists(source, count),
        L::Struct => structs(source, count),
        L::Blob => Ok(blobs(source, count)),
        _ => cast_vector(
            &CastFunctionSet::new(),
            source,
            &LogicalType::VARCHAR,
            count,
            &mut CastParameters::default(),
        ),
    }
}

/// Appends one element or field; a list within a list is a dimension and has no quotes.
fn append(values: &Vector, row: usize, null: &[u8], is_dimension: bool, output: &mut Vec<u8>) {
    if values.is_null(row) {
        output.extend_from_slice(null);
    } else if is_dimension {
        output.extend_from_slice(values.string_bytes(row));
    } else {
        quote_nested(values.string_bytes(row), output);
    }
}

fn lists(source: &Vector, count: usize) -> Result<Vector> {
    let (child, size) = source
        .list_child()
        .ok_or_else(|| Error::internal("Postgres list without child values"))?;
    let is_dimension = child.logical_type().id() == L::List;
    let elements = to_text(child, size)?;
    let entries = source.unified::<ListEntry>();
    let mut target = Vector::flat(LogicalType::VARCHAR, count);
    let mut text = Vec::new();
    for row in 0..count {
        let Some(entry) = entries.get(row) else {
            target.set_null(row);
            continue;
        };
        text.clear();
        text.push(b'{');
        for index in 0..entry.length {
            if index > 0 {
                text.push(b',');
            }
            append(
                &elements,
                (entry.offset + index) as usize,
                b"NULL",
                is_dimension,
                &mut text,
            );
        }
        text.push(b'}');
        super::text::set_text(&mut target, row, Some(&text));
    }
    Ok(target)
}

fn structs(source: &Vector, count: usize) -> Result<Vector> {
    let source = source.flattened(count);
    let fields = source
        .struct_children()
        .unwrap_or_default()
        .iter()
        .map(|field| to_text(field, count))
        .collect::<Result<Vec<_>>>()?;
    let mut target = Vector::flat(LogicalType::VARCHAR, count);
    let mut text = Vec::new();
    for row in 0..count {
        if source.is_null(row) {
            target.set_null(row);
            continue;
        }
        text.clear();
        text.push(b'(');
        for (index, field) in fields.iter().enumerate() {
            if index > 0 {
                text.push(b',');
            }
            append(field, row, b"", false, &mut text);
        }
        text.push(b')');
        super::text::set_text(&mut target, row, Some(&text));
    }
    Ok(target)
}

fn blobs(source: &Vector, count: usize) -> Vector {
    let values = source.unified::<StringT>();
    let mut target = Vector::flat(LogicalType::VARCHAR, count);
    let mut text = Vec::new();
    for row in 0..count {
        match values.get(row) {
            None => target.set_null(row),
            Some(value) => {
                text.clear();
                text.extend_from_slice(b"\\x");
                hex(source.string_value(&value), &mut text);
                super::text::set_text(&mut target, row, Some(&text));
            }
        }
    }
    target
}

pub(super) fn hex(bytes: &[u8], output: &mut Vec<u8>) {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    for byte in bytes {
        output.push(DIGITS[usize::from(byte >> 4)]);
        output.push(DIGITS[usize::from(byte & 15)]);
    }
}
