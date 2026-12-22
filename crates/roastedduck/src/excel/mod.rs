//! Bundled Excel SQL functions and Office Open XML workbook I/O.

mod append;
mod package;
mod read;
mod sheet;
mod write;
mod xml;

use roastedduck_catalog::Catalog;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::registered_files;
use roastedduck_function::{FunctionState, ScalarFunction, ScalarFunctionSet};
use roastedduck_functions::scalar::executor::{Str, StrOut, binary};
use roastedduck_types::{DataChunk, LogicalType, Vector};

const MAX_ROWS: usize = 1_048_576;
const MAX_COLUMNS: usize = 16_384;
/// The days from the start of Excel's dates to 1970.
const EXCEL_EPOCH: i64 = 25_569;
const SECONDS_PER_DAY: i64 = 86_400;

/// The name of a column (`A`, `B`, ...), which count from 1.
fn column_name(mut column: usize) -> String {
    let mut letters = Vec::new();
    while column > 0 {
        letters.push(char::from(b'A' + ((column - 1) % 26) as u8));
        column = (column - 1) / 26;
    }
    letters.into_iter().rev().collect()
}

fn error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message.into())
}

/// The cause of a failed read or write, as the file system reported it.
fn io_error(error: &std::io::Error) -> Error {
    registered_files::callback_error(error)
        .unwrap_or_else(|| Error::new(ErrorKind::Io, roastedduck_common::os_error_text(error)))
}

fn excel_text(input: &DataChunk, _: &mut FunctionState, output: &mut Vector) -> Result<()> {
    binary::<f64, Str, StrOut>(input, output, |number, format, out| {
        if format.len() > 4096 {
            return Err(Error::invalid_input("Excel number format exceeds 4096 bytes"));
        }
        let format = std::str::from_utf8(format).map_err(|error| Error::invalid_input(error.to_string()))?;
        // A malformed user-supplied format must stay a SQL error, including
        // formats that the formatter rejects through an internal assertion.
        let result = std::panic::catch_unwind(|| ssf_rs::format_str(format, number))
            .map_err(|_| Error::invalid_input("Invalid Excel number format"))?
            .map_err(|error| Error::invalid_input(format!("Invalid Excel format: {error}")))?;
        out.extend_from_slice(result.as_bytes());
        Ok(true)
    })
}

pub(crate) fn register(catalog: &Catalog) -> Result<()> {
    for name in ["excel_text", "text"] {
        let mut functions = ScalarFunctionSet::new(name);
        functions.add(ScalarFunction::new(
            name,
            vec![LogicalType::DOUBLE, LogicalType::VARCHAR],
            LogicalType::VARCHAR,
            excel_text,
        ));
        catalog.register_scalar_functions(functions)?;
    }
    catalog.register_table_functions(read::table_function())?;
    catalog.register_copy_function(write::copy_function())
}
