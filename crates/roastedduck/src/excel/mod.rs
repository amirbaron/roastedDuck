//! Bundled Excel SQL functions and Office Open XML workbook I/O.

mod append;
mod number_format;
mod package;
mod read;
mod sheet;
mod write;
mod xml;

use number_format::NumberFormat;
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
    // Most queries use one format for all rows.
    let mut parsed: Option<(Vec<u8>, NumberFormat)> = None;
    binary::<f64, Str, StrOut>(input, output, |number, code, out| {
        let unformattable = |_| Error::invalid_input("Unexpected result for number format");
        if parsed.as_ref().is_none_or(|(parsed, _)| parsed != code) {
            let format = NumberFormat::parse(code).map_err(unformattable)?;
            parsed = Some((code.to_vec(), format));
        }
        if let Some((_, format)) = &parsed {
            let text = format.format(number).map_err(unformattable)?;
            // A long format can end within a character.
            out.extend_from_slice(String::from_utf8_lossy(&text).as_bytes());
        }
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
