//! Results as NumPy arrays, data frames and tensors.

use super::column::{Arrays, ColumnArray};
use super::dtype::{Dtype, Item};
use crate::error::{Result, invalid_input};
use crate::python::{
    NUMPY_MASKED_ARRAY, PANDAS, PANDAS_CATEGORICAL, PANDAS_CATEGORICAL_DTYPE, PANDAS_NA, text,
};
use crate::result::{ClientResult, unique_names};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId as Id, STANDARD_VECTOR_SIZE};

/// Every column of a result on its way into arrays.
pub struct Columns<'a, 'py> {
    arrays: Arrays<'a, 'py>,
    columns: Vec<ColumnArray<'py>>,
}

impl<'a, 'py> Columns<'a, 'py> {
    pub fn new(arrays: Arrays<'a, 'py>, types: &[LogicalType], capacity: usize) -> Result<Self> {
        let columns = types
            .iter()
            .map(|kind| ColumnArray::new(&arrays, kind, capacity))
            .collect::<Result<_>>()?;
        Ok(Self { arrays, columns })
    }

    pub fn append(&mut self, rows: &DataChunk) -> Result<()> {
        for (column, vector) in self.columns.iter_mut().zip(rows.columns()) {
            column.append(&self.arrays, vector, 0, rows.len())?;
        }
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<Bound<'py, PyAny>>> {
        let Self { arrays, columns } = self;
        columns.into_iter().map(|column| column.finish(&arrays)).collect()
    }
}

fn pandas_missing() -> crate::error::Failure {
    invalid_input("'pandas' is required for this operation but it was not installed")
}

/// The pandas type of an ENUM: its values as ordered categories.
pub fn categorical_dtype<'py>(py: Python<'py>, kind: &LogicalType) -> Result<Bound<'py, PyAny>> {
    let class = PANDAS_CATEGORICAL_DTYPE.find(py)?.ok_or_else(pandas_missing)?;
    let categories = PyList::empty(py);
    for value in kind.enum_values().unwrap_or_default() {
        categories.append(text(py, value)?)?;
    }
    Ok(class.call1((categories, true))?)
}

/// The codes of an ENUM column with the pandas type they are codes of.
pub fn categorical<'py>(codes: Bound<'py, PyAny>, dtype: &Bound<'py, PyAny>) -> Result<Bound<'py, PyAny>> {
    let py = codes.py();
    let class = PANDAS_CATEGORICAL.find(py)?.ok_or_else(pandas_missing)?;
    let options = PyDict::new(py);
    options.set_item("dtype", dtype)?;
    Ok(class.call_method("from_codes", (codes,), Some(&options))?)
}

/// The next `vectors` vectors of the result as arrays by column name, or all of them.
fn arrays<'py>(
    py: Python<'py>,
    result: &ClientResult,
    vectors: Option<u64>,
    for_pandas: bool,
) -> Result<Bound<'py, PyDict>> {
    let rows = result
        .engine_result()
        .ok_or_else(|| invalid_input("result closed"))?;
    let types = result.types()?;
    let capacity = if rows.is_retained() {
        py.detach(|| rows.row_count(&crate::connection::check_signals))?
    } else {
        2 * STANDARD_VECTOR_SIZE
    };
    let time_zone = &rows.client_properties().time_zone;
    let mut columns = Columns::new(Arrays::new(py, time_zone, for_pandas)?, &types, capacity)?;
    let fetch = || -> Result<_> {
        let mut left = vectors.unwrap_or(u64::MAX);
        if left > 0
            && let Some(buffered) = result.take_buffered_rows()
        {
            columns.append(&buffered)?;
            left -= 1;
        }
        while left > 0
            && let Some(chunk) = ClientResult::next_chunk(py, &rows)?.filter(|chunk| !chunk.is_empty())
        {
            columns.append(&chunk)?;
            left -= 1;
        }
        let arrays = PyDict::new(py);
        let names = unique_names(&result.names()?);
        for (index, (name, mut array)) in names.iter().zip(columns.finish()?).enumerate() {
            if types[index].id() == Id::Enum {
                let dtype = result.category(py, index, || categorical_dtype(py, &types[index]))?;
                array = categorical(array, &dtype)?;
                if !for_pandas {
                    array = array.call_method0("to_numpy")?;
                }
            }
            arrays.set_item(text(py, name)?, array)?;
        }
        Ok(arrays)
    };
    fetch().map_err(|failure| result.end_with(py, failure))
}

pub fn fetch_numpy<'py>(py: Python<'py>, result: &ClientResult) -> Result<Bound<'py, PyDict>> {
    arrays(py, result, None, false)
}

/// The pandas type whose arrays have a mask, for the arrays NumPy's own type cannot mark NULL in.
fn nullable_dtype<'py>(array: &Bound<'py, PyAny>) -> Result<Bound<'py, PyAny>> {
    let dtype = array.getattr("dtype")?;
    let class = match Dtype::read(&dtype)?.item {
        Item::Bool => "BooleanDtype",
        Item::UInt8 => "UInt8Dtype",
        Item::UInt16 => "UInt16Dtype",
        Item::UInt32 => "UInt32Dtype",
        Item::UInt64 => "UInt64Dtype",
        Item::Int8 => "Int8Dtype",
        Item::Int16 => "Int16Dtype",
        Item::Int32 => "Int32Dtype",
        Item::Int64 => "Int64Dtype",
        _ => return Ok(dtype),
    };
    Ok(PANDAS.get(array.py())?.getattr(class)?.call0()?)
}

/// Puts a new column in the place of one of a data frame, since its type changes.
fn replace_column(
    frame: &Bound<'_, PyAny>,
    index: usize,
    name: &Bound<'_, PyAny>,
    column: Bound<'_, PyAny>,
) -> Result<()> {
    frame.call_method1("pop", (name,))?;
    let options = PyDict::new(frame.py());
    options.set_item("allow_duplicates", false)?;
    frame.call_method("insert", (index, name, column), Some(&options))?;
    Ok(())
}

fn data_frame<'py>(
    arrays: &Bound<'py, PyDict>,
    types: &[LogicalType],
    time_zone: &str,
    date_as_object: bool,
) -> Result<Bound<'py, PyAny>> {
    let py = arrays.py();
    let pandas = PANDAS.find(py)?.ok_or_else(pandas_missing)?;
    for (name, array) in arrays.copy()?.iter() {
        if !NUMPY_MASKED_ARRAY.has_loaded_instance(&array)? {
            continue;
        }
        let options = PyDict::new(py);
        options.set_item("dtype", nullable_dtype(&array)?)?;
        let series = pandas.call_method("Series", (array.getattr("data")?,), Some(&options))?;
        // The method keeps a reference to the column. With ours alone, pandas 3.0 takes it for
        // the temporary of a chained assignment and warns.
        let set = series.getattr("__setitem__")?;
        set.call1((array.getattr("mask")?, PANDAS_NA.get(py)?))?;
        arrays.set_item(name, series)?;
    }
    let frame = pandas
        .getattr("DataFrame")?
        .call_method1("from_dict", (arrays,))?;
    let names = frame.getattr("columns")?;
    for (index, kind) in types.iter().enumerate() {
        let zoned = *kind == LogicalType::TIMESTAMP_TZ;
        let plain_date = date_as_object && *kind == LogicalType::DATE;
        if !zoned && !plain_date {
            continue;
        }
        let name = names.get_item(index)?;
        let times = frame.get_item(&name)?.getattr("dt")?;
        let column = if zoned {
            times
                .call_method1("tz_localize", ("UTC",))?
                .getattr("dt")?
                .call_method1("tz_convert", (time_zone,))?
        } else {
            times.getattr("date")?
        };
        replace_column(&frame, index, &name, column)?;
    }
    Ok(frame)
}

/// The next `vectors` vectors of the result as a data frame, or all of them.
pub fn fetch_data_frame<'py>(
    py: Python<'py>,
    result: &ClientResult,
    vectors: Option<u64>,
    date_as_object: bool,
) -> Result<Bound<'py, PyAny>> {
    let types = result.types()?;
    let time_zone = result
        .engine_result()
        .map_or_else(String::new, |result| result.client_properties().time_zone.clone());
    let arrays = arrays(py, result, vectors, true)?;
    data_frame(&arrays, &types, &time_zone, date_as_object).map_err(|failure| result.end_with(py, failure))
}

fn tensors<'py>(
    py: Python<'py>,
    result: &ClientResult,
    module: &str,
    convert: &str,
) -> Result<Bound<'py, PyDict>> {
    let arrays = arrays(py, result, None, false)?;
    let convert = py.import(module)?.getattr(convert)?;
    for (name, array) in arrays.copy()?.iter() {
        arrays.set_item(name, convert.call1((array,))?)?;
    }
    Ok(arrays)
}

pub fn fetch_torch<'py>(py: Python<'py>, result: &ClientResult) -> Result<Bound<'py, PyDict>> {
    tensors(py, result, "torch", "from_numpy")
}

pub fn fetch_tensorflow<'py>(py: Python<'py>, result: &ClientResult) -> Result<Bound<'py, PyDict>> {
    tensors(py, result, "tensorflow", "convert_to_tensor")
}
