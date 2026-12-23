//! Functions called with whole columns, as Arrow data.

use super::{Call, UNEXPECTED_NULL, Udf, complete_rows};
use crate::arrow::export::to_pyarrow_schema;
use crate::arrow::source::{SourceStream, resolve};
use crate::arrow::source_call::ReleaseRoute;
use crate::engine::exit;
use crate::error::{Result, explained, invalid_input};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple};
use roastedduck_arrow::ffi::{ArrowArrayWrapper, ArrowSchemaWrapper};
use roastedduck_arrow::{ArrowBatchImporter, to_arrow_array, to_arrow_schema};
use roastedduck_common::{ByteString, Error, ErrorKind};
use roastedduck_function::cast::{CastFunctionSet, CastParameters, cast_vector};
use roastedduck_types::kernels::scatter;
use roastedduck_types::vector_ops::copy_rows;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, SelectionVector, Vector};
use std::sync::Arc;

pub fn execute(py: Python<'_>, udf: &Udf, call: &Call, input: &DataChunk) -> Result<Vector> {
    let rows = if udf.special_nulls {
        None
    } else {
        Some(complete_rows(input))
    }
    .filter(|rows| rows.len() < input.len());
    let Some(rows) = rows else {
        return call_function(py, udf, call, input);
    };
    // Rows with a NULL argument never reach the function, and are NULL.
    let complete = DataChunk::new(
        Vector::slice_all(input.columns(), &SelectionVector::new(rows.clone())),
        rows.len(),
    );
    let values = call_function(py, udf, call, &complete)?;
    let mut output = Vector::flat(udf.return_type.clone(), input.len());
    scatter(&values, &mut output, &rows)?;
    let mut rows = rows.into_iter().peekable();
    let nulls: Vec<_> = (0..input.len())
        .filter(|&row| rows.next_if_eq(&(row as u32)).is_none())
        .collect();
    output.set_rows_null(&nulls);
    Ok(output)
}

fn call_function(py: Python<'_>, udf: &Udf, call: &Call, input: &DataChunk) -> Result<Vector> {
    let count = input.len();
    let library = py.import("pyarrow")?.getattr("lib")?;
    let columns = to_table(py, input, call)?.getattr("columns")?;
    let arguments = columns.try_iter()?.collect::<PyResult<Vec<_>>>()?;
    let mut raised = false;
    let returned = match udf.function.bind(py).call1(PyTuple::new(py, arguments)?) {
        Ok(returned) => returned,
        Err(error) => {
            udf.forgive(py, &error)?;
            raised = true;
            library.call_method1("nulls", (count,))?
        }
    };
    let class = library.getattr("Table")?;
    let table = if returned.is_instance(&class)? {
        returned
    } else {
        let what = || "Could not convert the result into an Arrow Table".to_owned();
        explained(py, what, || {
            let options = PyDict::new(py);
            options.set_item("names", ["c0"])?;
            Ok(class.call_method("from_arrays", ([returned],), Some(&options))?)
        })?
    };
    let what = || "exporting the result of the Arrow function failed".to_owned();
    let stream = explained(py, what, || Ok(table.call_method0("__arrow_c_stream__")?))?;
    let route = ReleaseRoute {
        under_gil: false,
        started_during_exit: exit::exiting(),
    };
    let stream = SourceStream::take(&stream, "the result of the Arrow function", route)?;
    let casts = &call.casts;
    let output = py.detach(|| read_column(stream, &udf.return_type, casts, count))?;
    if !udf.special_nulls && !raised && !output.validity().is_all_valid() {
        return Err(invalid_input(UNEXPECTED_NULL));
    }
    Ok(output)
}

/// The columns as a pyarrow Table with the names c0, c1 and so on.
fn to_table<'py>(py: Python<'py>, input: &DataChunk, call: &Call) -> Result<Bound<'py, PyAny>> {
    let types: Vec<_> = input
        .columns()
        .iter()
        .map(|column| column.logical_type().clone())
        .collect();
    let names: Vec<ByteString> = (0..types.len()).map(|index| format!("c{index}").into()).collect();
    let mut schema = ArrowSchemaWrapper::default();
    to_arrow_schema(&mut schema.arrow_schema, &types, &names, &call.properties)?;
    let schema = to_pyarrow_schema(py, &mut schema)?;
    let mut array = ArrowArrayWrapper {
        arrow_array: to_arrow_array(input, &call.properties)?,
    };
    let library = py.import("pyarrow")?.getattr("lib")?;
    let batch = library
        .getattr("RecordBatch")?
        .call_method1("_import_from_c", ((&raw mut array.arrow_array).addr(), &schema))?;
    Ok(library
        .getattr("Table")?
        .call_method1("from_batches", ([batch], schema))?)
}

/// The one column of the result in the return type of the function.
fn read_column(
    mut stream: SourceStream,
    target: &LogicalType,
    casts: &CastFunctionSet,
    count: usize,
) -> Result<Vector, Error> {
    let schema = stream
        .schema()
        .map_err(|error| Error::invalid_input(format!("arrow_scan: get_schema failed(): {error}")))?;
    let schema = &schema.arrow_schema;
    if schema.release.is_none() {
        return Err(Error::invalid_input("arrow_scan: released schema passed"));
    }
    if schema.n_children < 1 {
        return Err(Error::invalid_input(
            "Provided table/dataframe must have at least one column",
        ));
    }
    let schema = resolve(schema)?;
    let [kind] = schema.types() else {
        return Err(Error::invalid_input(format!(
            "The returned table from a pyarrow scalar udf should only contain one column, found {}",
            schema.types().len()
        )));
    };
    let kind = kind.clone();
    check_extension(&kind, target)?;

    let mut importer = ArrowBatchImporter::new(Arc::new(schema), vec![0]);
    let mut pieces = Vec::new();
    let mut total = 0;
    while let Some(array) = stream
        .next()
        .map_err(|error| Error::invalid_input(format!("arrow_scan: get_next failed(): {error}")))?
    {
        let rows = usize::try_from(array.arrow_array.length).unwrap_or(0);
        // SAFETY: a stream of pyarrow, or of a table of it, follows the C data interface.
        unsafe { importer.check(&array.arrow_array) }?;
        importer.read(array, 0..rows, true);
        while let Some(chunk) = importer.next_chunk()? {
            total += chunk.len();
            if total <= count {
                pieces.push(chunk);
            }
        }
    }
    if total != count {
        return Err(Error::invalid_input(format!(
            "Returned pyarrow table should have {count} tuples, found {total}"
        )));
    }
    let gathered = match pieces.as_slice() {
        [whole] => whole.column(0).clone(),
        pieces => {
            let mut gathered = Vector::flat(kind, count);
            let mut start = 0;
            for piece in pieces {
                copy_rows(piece.column(0), 0, piece.len(), &mut gathered, start)?;
                start += piece.len();
            }
            gathered
        }
    };
    let mut output = cast_vector(casts, &gathered, target, count, &mut CastParameters::new())?;
    output.flatten(count);
    Ok(output)
}

/// Says when the result misses the type because its Arrow extension is not registered.
fn check_extension(found: &LogicalType, target: &LogicalType) -> Result<(), Error> {
    let name = if found == target {
        return Ok(());
    } else if found.id() == LogicalTypeId::Blob && target.id() == LogicalTypeId::Uuid {
        "UUID"
    } else if !found.is_json_type() && target.is_json_type() {
        "JSON"
    } else {
        return Ok(());
    };
    Err(Error::new(
        ErrorKind::InvalidConfiguration,
        format!(
            "Mismatch on return type from Arrow object ({found}) and DuckDB ({target}). It seems that you are using the {name} arrow canonical extension, but the same is not yet registered. Make sure to register it first with e.g., pa.register_extension_type({name}Type()). "
        ),
    ))
}
