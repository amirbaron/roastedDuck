//! Functions called once for each row.

use super::{Call, UNEXPECTED_NULL, Udf};
use crate::error::{Result, invalid_input};
use crate::from_python::Converter;
use crate::to_python::Reader;
use pyo3::prelude::*;
use pyo3::types::PyTuple;
use roastedduck_types::{DataChunk, Vector};

pub fn execute(py: Python<'_>, udf: &Udf, call: &Call, input: &DataChunk) -> Result<Vector> {
    let count = input.len();
    let reader = Reader::new(py, &call.properties.time_zone);
    let columns = input
        .columns()
        .iter()
        .map(|column| reader.rows(column, 0, count))
        .collect::<Result<Vec<_>>>()?;
    let function = udf.function.bind(py);
    let converter = Converter::default();
    let mut output = Vector::flat(udf.return_type.clone(), count);
    for row in 0..count {
        // With the default handling of NULLs such a row is NULL without a call.
        if !udf.special_nulls && input.columns().iter().any(|column| column.is_null(row)) {
            output.set_null(row);
            continue;
        }
        let arguments = PyTuple::new(py, columns.iter().map(|column| &column[row]))?;
        match function.call1(arguments) {
            Ok(value) if value.is_none() && !udf.special_nulls => return Err(invalid_input(UNEXPECTED_NULL)),
            Ok(value) => converter.write(&value, &mut output, row)?,
            Err(error) => {
                udf.forgive(py, &error)?;
                output.set_null(row);
            }
        }
    }
    Ok(output)
}
