//! The columns of a data frame, or of a dict of arrays, and their types.

use super::analyze::analyze;
use super::arrow_strings::ArrowStrings;
use super::column::{Cells, CodeWidth, Column};
use super::declared::Declared;
use super::items::{Items, Mask};
use crate::error::{Result, invalid_input};
use crate::numpy::dtype::{Dtype, Item};
use crate::python::{
    NUMPY, NUMPY_MASKED_ARRAY, NUMPY_NDARRAY, PANDAS, PANDAS_ARROW_STRING_ARRAY, PANDAS_STRING_ARRAY,
    has_attribute, string,
};
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString, PyTuple};
use roastedduck_common::{ByteString, Error};
use roastedduck_planner::deduplicate_columns;
use roastedduck_types::LogicalType;

/// The columns of a frame, all of `rows` rows.
#[derive(Debug)]
pub struct Frame {
    pub columns: Vec<Column>,
    pub rows: usize,
}

/// The categories the client made for an ENUM, and that ENUM.
pub struct KnownEnum {
    pub categories: Py<PyAny>,
    pub kind: LogicalType,
}

/// The labels of columns as text, made unique as the names of a result are.
pub fn names_of(labels: &Bound<'_, PyAny>) -> Result<Vec<String>> {
    let mut names = Vec::new();
    for label in labels.try_iter()? {
        names.push(ByteString::from(string(&label?.str()?)?));
    }
    deduplicate_columns(&mut names);
    Ok(names
        .iter()
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect())
}

/// The number of rows of an array that is to be a column.
fn rows_of(name: &str, array: &Bound<'_, PyAny>) -> Result<usize> {
    if !NUMPY_NDARRAY.has_instance(array)? {
        let class = array.get_type().getattr("__name__")?.str()?;
        return Err(invalid_input(format!(
            "Column '{name}' holds a '{class}' where a column holds a numpy.ndarray"
        )));
    }
    let shape = array.getattr("shape")?.cast_into::<PyTuple>()?;
    if shape.len() != 1 {
        return Err(invalid_input(format!(
            "Column '{name}' holds an array of {} dimensions where a column has one",
            shape.len()
        )));
    }
    Ok(shape.get_item(0)?.extract()?)
}

/// The number of rows every column has to have, and what it was counted from.
#[derive(Clone, Copy)]
struct Expected<'a> {
    rows: usize,
    source: &'a str,
}

impl Expected<'_> {
    fn check(self, name: &str, rows: usize) -> Result<()> {
        if rows == self.rows {
            return Ok(());
        }
        Err(invalid_input(format!(
            "Column '{name}' has {rows} rows where {} has {}",
            self.source, self.rows
        )))
    }

    fn check_array(self, name: &str, array: &Bound<'_, PyAny>) -> Result<()> {
        self.check(name, rows_of(name, array)?)
    }
}

/// The codes of a categorical column.
fn codes_of(codes: Bound<'_, PyAny>) -> Result<Cells> {
    let name = codes.getattr("dtype")?.str()?;
    let width = match name.to_str()? {
        "int8" => CodeWidth::One,
        "int16" => CodeWidth::Two,
        "int32" => CodeWidth::Four,
        "int64" => CodeWidth::Eight,
        other => {
            return Err(Error::not_implemented(format!(
                "The Pandas type {other} for categorical types is not implemented yet"
            ))
            .into());
        }
    };
    Ok(Cells::Codes(Items::of(codes)?, width))
}

fn enum_of(values: &Bound<'_, PyAny>) -> Result<LogicalType> {
    let mut names = Vec::new();
    for value in values.try_iter()? {
        // The strings of pandas 3 and NumPy are of classes of their own.
        names.push(ByteString::from(string(&value?.str()?)?));
    }
    Ok(LogicalType::enum_type_bytes(names))
}

/// The type of the objects of a column, and how they are read.
fn objects(
    items: Items,
    mask: Option<&Mask>,
    py: Python<'_>,
    rows: usize,
    sample_size: usize,
) -> Result<(LogicalType, Cells)> {
    let kind = analyze(py, &items, mask, rows, sample_size)?.unwrap_or(LogicalType::VARCHAR);
    let cells = if kind == LogicalType::VARCHAR {
        Cells::Text(items)
    } else {
        Cells::Objects(items)
    };
    Ok((kind, cells))
}

impl Frame {
    /// The columns of a pandas data frame. `declared` has the types of the columns the caller knows,
    /// or is empty; a categorical column of the categories of one of `enums`, that very object, has
    /// that type.
    pub fn of_pandas(
        frame: &Bound<'_, PyAny>,
        declared: Vec<Option<Declared>>,
        enums: &[KnownEnum],
        sample_size: usize,
    ) -> Result<Self> {
        let py = frame.py();
        let labels = frame
            .getattr("columns")?
            .try_iter()?
            .collect::<PyResult<Vec<_>>>()?;
        if labels.is_empty() {
            return Err(invalid_input("Need a DataFrame with at least one column"));
        }
        let rows = frame.getattr("index")?.len()?;
        let names = names_of(PyList::new(py, &labels)?.as_any())?;
        if PANDAS.find(py)?.is_none() {
            return Err(invalid_input(
                "'pandas' is required for this operation, but it wasn't installed",
            ));
        }
        let mut declared = declared.into_iter();
        let mut columns = Vec::with_capacity(labels.len());
        for (label, name) in labels.iter().zip(names) {
            let column = frame.get_item(label)?;
            columns.push(pandas_column(
                &column,
                name,
                rows,
                declared.next().flatten(),
                enums,
                sample_size,
            )?);
        }
        Ok(Self { columns, rows })
    }

    /// The columns of a dict of arrays.
    pub fn of_arrays(arrays: &Bound<'_, PyAny>, sample_size: usize) -> Result<Self> {
        let py = arrays.py();
        let keys = arrays
            .call_method0("keys")?
            .try_iter()?
            .collect::<PyResult<Vec<_>>>()?;
        if keys.is_empty() {
            return Err(invalid_input("Need a DataFrame with at least one column"));
        }
        let names = names_of(PyList::new(py, &keys)?.as_any())?;
        let first = format!("'{}'", names[0]);
        let mut expected: Option<Expected<'_>> = None;
        let mut columns = Vec::with_capacity(keys.len());
        for (key, name) in keys.iter().zip(names) {
            let mut array = arrays.get_item(key)?;
            let mut mask = None;
            if NUMPY_MASKED_ARRAY.has_loaded_instance(&array)? {
                let module = py.import("numpy.ma")?;
                // The mask is no array when no element is masked.
                let found = module.call_method1("getmask", (&array,))?;
                if NUMPY_NDARRAY.has_instance(&found)? {
                    mask = Some(found);
                }
                array = module.call_method1("getdata", (&array,))?;
            }
            // Before any conversion: NumPy below 2 flattens the codes `unique` returns.
            let rows = rows_of(&name, &array)?;
            match expected {
                Some(expected) => expected.check(&name, rows)?,
                None => {
                    expected = Some(Expected { rows, source: &first });
                }
            }
            let source = if columns.is_empty() { "its data" } else { &first };
            columns.push(array_column(
                array,
                mask,
                name,
                Expected { rows, source },
                sample_size,
            )?);
        }
        Ok(Self {
            columns,
            rows: expected.map_or(0, |expected| expected.rows),
        })
    }

    pub fn names(&self) -> Vec<ByteString> {
        self.columns
            .iter()
            .map(|column| column.name.as_str().into())
            .collect()
    }

    pub fn types(&self) -> Vec<LogicalType> {
        self.columns.iter().map(|column| column.kind.clone()).collect()
    }
}

fn pandas_column(
    column: &Bound<'_, PyAny>,
    name: String,
    rows: usize,
    declared: Option<Declared>,
    enums: &[KnownEnum],
    sample_size: usize,
) -> Result<Column> {
    let py = column.py();
    let expected = Expected {
        rows,
        source: "the frame",
    };
    let dtype_object = column.getattr("dtype")?;
    let mut dtype = Dtype::read(&dtype_object)?;
    let array = column.getattr("array")?;
    let mask = match array.getattr_opt("_mask")? {
        Some(mask) => {
            let mask = Mask::array_of(&mask)?;
            expected.check_array(&name, &mask)?;
            Some(Mask::new(mask)?)
        }
        None => None,
    };
    let finish = |name, kind, cells, mask| Column {
        name,
        kind,
        cells,
        mask,
    };
    let data = match dtype.item {
        Item::Category => {
            let codes = || -> Result<Bound<'_, PyAny>> {
                // pandas 3 has the codes as a Series.
                let codes = column
                    .getattr("cat")?
                    .getattr("codes")?
                    .call_method0("to_numpy")?;
                expected.check_array(&name, &codes)?;
                Ok(codes)
            };
            let categories = dtype_object.getattr("categories")?;
            // An index of categories never changes, so the same object still has the values of the
            // ENUM, which are slow to read again.
            if let Some(known) = enums
                .iter()
                .find(|known| known.categories.bind(py).is(&categories))
            {
                let cells = codes_of(codes()?)?;
                return Ok(finish(name, known.kind.clone(), cells, mask));
            }
            let of_strings = Dtype::read(&categories.getattr("dtype")?)?;
            if matches!(of_strings.item, Item::Object | Item::String) {
                let kind = enum_of(&categories)?;
                let cells = codes_of(codes()?)?;
                return Ok(finish(name, kind, cells, mask));
            }
            let data = column.call_method0("to_numpy")?;
            dtype = Dtype::read(&data.getattr("dtype")?)?;
            data
        }
        Item::Float16 => {
            dtype.item = Item::Float32;
            column.call_method1("to_numpy", ("float32",))?
        }
        _ if PANDAS_ARROW_STRING_ARRAY.has_instance(&array)? => {
            if let Some(strings) = ArrowStrings::of(&array, &name, rows)? {
                expected.check(&name, strings.rows())?;
                return Ok(finish(name, LogicalType::VARCHAR, Cells::Arrow(strings), mask));
            }
            // In pandas 2 its `_data` is what pyarrow has, not an array.
            column.call_method0("to_numpy")?
        }
        // `to_numpy` returns this same array, but only after looking for missing values.
        _ if PANDAS_STRING_ARRAY.has_instance(&array)? => array.getattr("_ndarray")?,
        _ if has_attribute(&array, "_data")? => array.getattr("_data")?,
        // Datetimes as integers.
        _ if has_attribute(&array, "asi8")? => array.getattr("asi8")?,
        _ => column.call_method0("to_numpy")?,
    };
    expected.check_array(&name, &data)?;
    let items = Items::of(data)?;
    let (kind, cells) = match (dtype.item, declared) {
        (Item::Object, Some(declared)) => (declared.kind.clone(), Cells::Declared(items, declared)),
        (Item::Object, None) => objects(items, mask.as_ref(), py, rows, sample_size)?,
        (Item::String, _) => (LogicalType::VARCHAR, Cells::Text(items)),
        _ => (dtype.logical_type(), Cells::Plain(items, dtype)),
    };
    Ok(finish(name, kind, cells, mask))
}

fn array_column(
    array: Bound<'_, PyAny>,
    mask: Option<Bound<'_, PyAny>>,
    name: String,
    expected: Expected<'_>,
    sample_size: usize,
) -> Result<Column> {
    let py = array.py();
    let dtype_object = array.getattr("dtype")?;
    let is_text = dtype_object.getattr("char")?.str()?.to_str()? == "U";
    let mut dtype = if is_text {
        Dtype::of(Item::String)
    } else {
        Dtype::read(&dtype_object)?
    };
    // After the dtype was checked: the mask of a structured one is not made of bools.
    let mask = match mask {
        Some(mask) => {
            let mask = Mask::array_of(&mask)?;
            expected.check_array(&name, &mask)?;
            Some(mask)
        }
        None => None,
    };
    let (kind, cells) = match dtype.item {
        Item::String => {
            let numpy = NUMPY.get(py)?;
            let (values, codes) = if let Some(mask) = &mask {
                // Masked rows get the code of NULL, and their values stay out of the ENUM.
                let present = array.get_item(mask.call_method0("__invert__")?)?;
                let values = numpy.call_method1("unique", (present,))?;
                let codes = numpy.call_method1("searchsorted", (&values, &array))?;
                codes.set_item(mask, -1)?;
                (values, codes)
            } else {
                let found = numpy.call_method1("unique", (&array, false, true))?;
                (found.get_item(0)?, found.get_item(1)?)
            };
            (enum_of(&values)?, codes_of(codes)?)
        }
        Item::Float16 => {
            dtype.item = Item::Float32;
            let items = Items::of(array.call_method1("astype", ("float32",))?)?;
            (dtype.logical_type(), Cells::Plain(items, dtype))
        }
        Item::Object => {
            let items = Items::of(array)?;
            let mask = mask.clone().map(Mask::new).transpose()?;
            objects(items, mask.as_ref(), py, expected.rows, sample_size)?
        }
        _ => (dtype.logical_type(), Cells::Plain(Items::of(array)?, dtype)),
    };
    Ok(Column {
        name,
        kind,
        cells,
        mask: mask.map(Mask::new).transpose()?,
    })
}

/// The frame with the names its columns are bound under, itself when it has them already.
pub fn with_bound_names<'py>(frame: &Bound<'py, PyAny>) -> Result<Bound<'py, PyAny>> {
    let labels = frame.getattr("columns")?;
    let names = names_of(&labels)?;
    for (label, name) in labels.try_iter()?.zip(&names) {
        let label = label?;
        let same = label.cast::<PyString>().is_ok_and(|label| label == name.as_str());
        if !same {
            return copy_with_names(frame, &names);
        }
    }
    Ok(frame.clone())
}

/// A shallow copy of the frame with other names. The columns stay the original's.
pub fn copy_with_names<'py>(frame: &Bound<'py, PyAny>, names: &[String]) -> Result<Bound<'py, PyAny>> {
    let copy = frame.call_method1("copy", (false,))?;
    copy.setattr("columns", PyList::new(frame.py(), names)?)?;
    Ok(copy)
}
