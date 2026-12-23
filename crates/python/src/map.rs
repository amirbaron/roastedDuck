//! `python_map_function`: a Python function from data frames to data frames, applied to each chunk.
//!
//! The function is called with a frame of no rows when the query is bound, to learn the columns it
//! gives, unless their types were stated.

use crate::engine::connection::ConnectionState;
use crate::error::{Failure, Result, invalid_input, named};
use crate::from_python::Converter;
use crate::gil;
use crate::numpy::Arrays;
use crate::numpy::dtype;
use crate::numpy::result::{Columns, categorical, categorical_dtype};
use crate::python::{DUCKDB_VALUE, NUMPY_MASKED, PANDAS_DATA_FRAME, text};
use crate::replacement_scan::is_arrow_backed;
use crate::scan::declared::{Declared, Refusable};
use crate::scan::frame::{Frame, KnownEnum, names_of, with_bound_names};
use crate::scan::sample_size;
use crate::sqltype;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use roastedduck_arrow::ClientProperties;
use roastedduck_common::{ByteString, Error, ErrorKind};
use roastedduck_function::cast::{CastFunctionSet, CastParameters, cast_vector};
use roastedduck_function::{
    FunctionData, InOutResult, TableFunction, TableFunctionBindInput, TableFunctionBindOutput,
    TableFunctionSet,
};
use roastedduck_planner::context::ClientContext;
use roastedduck_planner::deduplicate_columns;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId as Id, STANDARD_VECTOR_SIZE, Vector};
use std::any::Any;
use std::sync::Arc;

pub const NAME: &str = "python_map_function";

/// The function, and the types of its columns if they were stated.
pub struct MapFunction {
    function: Py<PyAny>,
    schema: Option<Py<PyAny>>,
}

impl MapFunction {
    pub fn new(function: Py<PyAny>, schema: Option<Py<PyAny>>) -> Self {
        Self { function, schema }
    }
}

/// Where the type of an output column came from, which decides how a chunk's column is read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TypeSource {
    /// The schema stated it, so objects are cast into it whatever they are.
    Stated,
    /// The empty frame typed the column, or the input column of its name, of objects too, lent its
    /// type. Objects are read only when they are of its kind: a function that changed what they are
    /// would otherwise see them cast back.
    Inferred,
    /// The input column of its name lent its type, but the function got that input typed, or as the
    /// member values of a UNION, whose tags a frame has no place for. Objects are read as for an
    /// inferred type, and a typed column must have the type or one that widens into it.
    Guessed,
    /// Nothing typed the column, so it may hold only missing values.
    Untyped,
}

/// One bind of the function.
struct BindData {
    map: Arc<MapFunction>,
    state: Arc<ConnectionState>,
    casts: Arc<CastFunctionSet>,
    time_zone: String,
    sample_size: usize,
    input_names: Vec<ByteString>,
    input_types: Vec<LogicalType>,
    /// For each input column that is an ENUM, its pandas type: made once, since it lists every value.
    dtypes: Vec<Option<Py<PyAny>>>,
    enums: Vec<KnownEnum>,
    names: Vec<ByteString>,
    types: Vec<LogicalType>,
    sources: Vec<TypeSource>,
}

impl std::fmt::Debug for BindData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BindData")
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

impl FunctionData for BindData {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

pub fn functions() -> TableFunctionSet {
    let mut function = TableFunction::new(NAME, vec![LogicalType::simple(Id::Table)])
        .with_bind(bind)
        .with_in_out(|data, _, input, output| {
            let data = data
                .and_then(|data| data.as_any().downcast_ref::<BindData>())
                .ok_or_else(|| Error::internal("python_map_function without its bind data"))?;
            if !input.is_empty() {
                *output = gil::enter(Some(&data.state), |py| data.execute(py, input))?;
            }
            Ok(InOutResult::NeedMoreInput)
        });
    function.verify_serialization = false;
    let mut functions = TableFunctionSet::new(NAME);
    functions.add(function);
    functions
}

fn bind(input: &TableFunctionBindInput<'_>) -> Result<TableFunctionBindOutput, Error> {
    let map = input
        .bind_info
        .and_then(|info| info.downcast_ref::<Arc<MapFunction>>())
        .ok_or_else(|| Error::binder("python_map_function requires a callable bind input"))?;
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal("python_map_function bound without a client"))?;
    let client = &context.function_client;
    let state = ConnectionState::of(client);
    let time_zone = client
        .settings()
        .map(|settings| ClientProperties::of(&*settings).time_zone)
        .unwrap_or_default();
    // The frame is keyed by name, so of two input columns of one name the function would get one.
    let mut input_names = input.input_table_names.to_vec();
    deduplicate_columns(&mut input_names);
    let mut data = BindData {
        map: Arc::clone(map),
        state: Arc::clone(&state),
        casts: Arc::clone(&context.casts),
        time_zone,
        sample_size: sample_size(client)?,
        input_names,
        input_types: input.input_table_types.to_vec(),
        dtypes: Vec::new(),
        enums: Vec::new(),
        names: Vec::new(),
        types: Vec::new(),
        sources: Vec::new(),
    };
    gil::enter(Some(&state), |py| {
        data.bind_enums(py)?;
        match &map.schema {
            Some(schema) => data.bind_schema(schema.bind(py)),
            None => data.bind_empty_frame(py),
        }
    })?;
    Ok(TableFunctionBindOutput {
        return_types: data.types.clone(),
        names: data.names.clone(),
        bind_data: Some(Arc::new(data)),
    })
}

impl BindData {
    fn bind_enums(&mut self, py: Python<'_>) -> Result<()> {
        for kind in &self.input_types {
            if kind.id() != Id::Enum {
                self.dtypes.push(None);
                continue;
            }
            let dtype = categorical_dtype(py, kind)?;
            self.enums.push(KnownEnum {
                categories: dtype.getattr("categories")?.unbind(),
                kind: kind.clone(),
            });
            self.dtypes.push(Some(dtype.unbind()));
        }
        Ok(())
    }

    fn bind_schema(&mut self, schema: &Bound<'_, PyAny>) -> Result<()> {
        let Ok(schema) = schema.cast::<PyDict>() else {
            return Err(invalid_input(
                "'schema' should be given as a Dict[str, DuckDBType]",
            ));
        };
        for kind in schema.values() {
            let Some(found) = sqltype::try_resolve(&kind)? else {
                return Err(invalid_input(format!(
                    "'schema' value could not be converted to a DuckDBPyType, got '{}'",
                    kind.get_type().str()?
                )));
            };
            self.types.push(found);
        }
        let names = names_of(schema.keys().as_any())?;
        self.names = names.into_iter().map(ByteString::from).collect();
        self.sources = vec![TypeSource::Stated; self.types.len()];
        Ok(())
    }

    fn bind_empty_frame(&mut self, py: Python<'_>) -> Result<()> {
        let returned = with_bound_names(&self.call(py, None)?)?;
        let frame = Frame::of_pandas(&returned, Vec::new(), &self.enums, self.sample_size)?;
        self.names = frame.names();
        self.types = frame.types();
        for (index, (kind, name)) in self.types.iter_mut().zip(&self.names).enumerate() {
            if kind.id() != Id::SqlNull {
                self.sources.push(TypeSource::Inferred);
                continue;
            }
            // A column of objects has no values yet to type it, so the input column of its name lends
            // its type, unless that is as untyped.
            let is_named = |input: &ByteString| input.eq_ignore_ascii_case(name);
            let input = if self.input_names.get(index).is_some_and(is_named) {
                Some(index)
            } else {
                self.input_names.iter().position(is_named)
            };
            let lent = input
                .map(|input| &self.input_types[input])
                .filter(|kind| kind.id() != Id::SqlNull);
            let Some(lent) = lent else {
                self.sources.push(TypeSource::Untyped);
                continue;
            };
            *kind = lent.clone();
            let has_union = lent.contains_type(|kind| kind.id() == Id::Union);
            self.sources
                .push(if dtype::name_for(lent)? == "object" && !has_union {
                    TypeSource::Inferred
                } else {
                    TypeSource::Guessed
                });
        }
        Ok(())
    }

    /// Calls the function with the rows, or with none.
    fn call<'py>(&self, py: Python<'py>, input: Option<&DataChunk>) -> Result<Bound<'py, PyAny>> {
        let arrays = Arrays::new(py, &self.time_zone, false)?;
        let mut columns = Columns::new(arrays, &self.input_types, input.map_or(0, DataChunk::len))?;
        if let Some(input) = input {
            columns.append(input)?;
        }
        let data = PyDict::new(py);
        for ((column, name), dtype) in columns
            .finish()?
            .into_iter()
            .zip(&self.input_names)
            .zip(&self.dtypes)
        {
            // The codes alone would come back as integers, and a NULL as -1.
            let column = match dtype {
                Some(dtype) => categorical(column, dtype.bind(py))?,
                None => column,
            };
            data.set_item(text(py, name)?, column)?;
        }
        let class = PANDAS_DATA_FRAME.get(py)?;
        let frame = class.call1((data,))?;
        let returned = self.map.function.bind(py).call1((frame,)).map_err(|error| {
            invalid_input(format!("Python error in the map function: {}", named(py, &error)))
        })?;
        // As of a function that changed the frame in place.
        if returned.is_none() {
            return Err(invalid_input("No return value from Python function"));
        }
        if !returned.is_instance(&class)? {
            return Err(invalid_input(format!(
                "Expected the UDF to return an object of type 'pandas.DataFrame', found '{}' instead",
                returned.getattr("__class__")?.str()?
            )));
        }
        if is_arrow_backed(&returned)? {
            return Err(invalid_input(
                "Produced DataFrame has columns that are backed by PyArrow, which is not supported yet in 'map'",
            ));
        }
        Ok(returned)
    }

    fn type_mismatch(&self, returned: &[LogicalType]) -> Failure {
        invalid_input(format!(
            "UDF column type mismatch, expected [{}], got [{}]",
            joined(&self.types),
            joined(returned)
        ))
    }

    fn execute(&self, py: Python<'_>, input: &DataChunk) -> Result<DataChunk> {
        let returned = with_bound_names(&self.call(py, Some(input))?)?;
        let labels = returned
            .getattr("columns")?
            .try_iter()?
            .collect::<PyResult<Vec<_>>>()?;
        if labels.len() != self.types.len() {
            return Err(invalid_input(format!(
                "Expected {} columns from UDF, got {}",
                self.types.len(),
                labels.len()
            )));
        }
        // Every column of objects is declared, so that no sample decides how one is read.
        let declared = self.types.iter().zip(&self.sources).map(|(kind, source)| {
            Some(Declared {
                kind: match source {
                    TypeSource::Untyped => LogicalType::SQLNULL,
                    _ => kind.clone(),
                },
                implied: matches!(source, TypeSource::Inferred | TypeSource::Guessed),
                bits_refused: true,
            })
        });
        let frame = Frame::of_pandas(&returned, declared.collect(), &self.enums, self.sample_size)?;
        let found = frame.types();
        let is_widened: Vec<bool> = found
            .iter()
            .zip(&self.types)
            .zip(&self.sources)
            .map(|((found, kind), source)| {
                *source == TypeSource::Guessed && found != kind && widens_losslessly(found, kind)
            })
            .collect();
        let matches = found.iter().zip(&self.types).zip(&is_widened);
        if !matches
            .clone()
            .all(|((found, kind), widened)| *widened || found == kind)
        {
            return Err(self.type_mismatch(&found));
        }
        if !frame
            .names()
            .iter()
            .zip(&self.names)
            .all(|(found, name)| found.eq_ignore_ascii_case(name))
        {
            return Err(invalid_input(format!(
                "UDF column name mismatch, expected [{}], got [{}]",
                joined_names(&self.names),
                joined_names(&frame.names())
            )));
        }
        if frame.rows > STANDARD_VECTOR_SIZE {
            return Err(invalid_input(format!(
                "UDF returned more than {STANDARD_VECTOR_SIZE} rows, which is not allowed."
            )));
        }
        for ((label, source), name) in labels.iter().zip(&self.sources).zip(&self.names) {
            if *source == TypeSource::Untyped && holds_value(&returned.get_item(label)?)? {
                return Err(invalid_input(format!(
                    "UDF column '{}' has no type: the function returned no values for it at bind time; pass its type with schema=",
                    String::from_utf8_lossy(name)
                )));
            }
        }
        let mut vectors = Vec::with_capacity(found.len());
        for (index, column) in frame.columns.iter().enumerate() {
            if column.kind.id() == Id::SqlNull {
                vectors.push(Vector::constant_null(self.types[index].clone()));
                continue;
            }
            let vector = match column.read(py, &self.casts, 0, frame.rows) {
                Ok(vector) => vector,
                Err(Refusable::Refused(kind)) => {
                    let mut found = found.clone();
                    found[index] = kind;
                    return Err(self.type_mismatch(&found));
                }
                Err(Refusable::Failed(failure)) => {
                    return Err(self.name_column(failure, index, column.is_declared()));
                }
            };
            vectors.push(if is_widened[index] {
                let target = &self.types[index];
                cast_vector(
                    &self.casts,
                    &vector,
                    target,
                    frame.rows,
                    &mut CastParameters::new(),
                )?
            } else {
                vector
            });
        }
        Ok(DataChunk::new(vectors, frame.rows))
    }

    /// The error of a cast names no column. One of Python keeps the traceback it starts with.
    fn name_column(&self, failure: Failure, index: usize, is_declared: bool) -> Failure {
        match failure {
            Failure::Engine(error)
                if is_declared && !matches!(error.kind(), ErrorKind::Invalid | ErrorKind::Interrupt) =>
            {
                let message = format!(
                    "UDF column '{}': {}",
                    String::from_utf8_lossy(&self.names[index]),
                    error.raw_message()
                );
                Error::new(error.kind(), message).into()
            }
            failure => failure,
        }
    }
}

fn joined(items: &[impl std::fmt::Display]) -> String {
    items
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn joined_names(names: &[ByteString]) -> String {
    String::from_utf8_lossy(&ByteString::join(names, ", ")).into_owned()
}

/// Whether a column that nothing typed holds a value: pandas' missing values, the masked constant of
/// NumPy and a `duckdb.Value` of NULL are none.
fn holds_value(column: &Bound<'_, PyAny>) -> Result<bool> {
    let present = column.call_method0("notna")?;
    if !present.call_method0("any")?.is_truthy()? {
        return Ok(false);
    }
    let cells = column
        .get_item(present)?
        .call_method0("tolist")?
        .cast_into::<PyList>()?;
    for cell in cells {
        if NUMPY_MASKED.is(&cell)? {
            continue;
        }
        let is_null = DUCKDB_VALUE.has_loaded_instance(&cell)?
            && Converter::default()
                .value(&cell, &LogicalType::UNKNOWN)?
                .is_null();
        if !is_null {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether an integer type has a sign, and its bytes.
fn integer_width(kind: &LogicalType) -> Option<(bool, u32)> {
    Some(match kind.id() {
        Id::TinyInt => (true, 1),
        Id::SmallInt => (true, 2),
        Id::Integer => (true, 4),
        Id::BigInt => (true, 8),
        Id::HugeInt => (true, 16),
        Id::UTinyInt => (false, 1),
        Id::USmallInt => (false, 2),
        Id::UInteger => (false, 4),
        Id::UBigInt => (false, 8),
        Id::UHugeInt => (false, 16),
        _ => return None,
    })
}

/// Whether every value of one type is a value of the other.
fn widens_losslessly(from: &LogicalType, to: &LogicalType) -> bool {
    if from.id() == Id::Float && to.id() == Id::Double {
        return true;
    }
    match integer_width(from).zip(integer_width(to)) {
        Some(((true, from), (true, to)) | ((false, from), (false, to))) => to >= from,
        Some(((false, from), (true, to))) => to > from,
        _ => false,
    }
}
