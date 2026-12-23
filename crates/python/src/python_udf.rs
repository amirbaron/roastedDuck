//! Scalar functions written in Python.

mod arrow;
mod native;

use crate::engine::connection::{ConnectionState, Session};
use crate::error::{Failure, Result, invalid_input, named};
use crate::gil;
use crate::python::NUMPY;
use crate::sqltype;
use pyo3::exceptions::{PyException, PyMemoryError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use roastedduck_arrow::ClientProperties;
use roastedduck_common::{Error, ErrorKind};
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_function::{
    BindInput, FunctionData, NullHandling, ScalarFunction, ScalarFunctionSet, Stability, Variadic,
};
use roastedduck_planner::context::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, Vector, VectorKind};
use std::any::Any;
use std::sync::Arc;

/// What `create_function` was given.
#[allow(clippy::struct_excessive_bools, reason = "the arguments of `create_function`")]
pub struct Declaration<'py> {
    pub name: String,
    pub parameters: Option<Bound<'py, PyAny>>,
    pub return_type: Option<Bound<'py, PyAny>>,
    /// Whether the function takes and gives whole columns as Arrow data.
    pub arrow: bool,
    pub special_nulls: bool,
    /// Whether a row for which the function raises is NULL.
    pub return_null: bool,
    pub side_effects: bool,
    pub function: Bound<'py, PyAny>,
}

/// The function, and what to do with its NULLs and exceptions.
struct Udf {
    function: Py<PyAny>,
    return_type: LogicalType,
    special_nulls: bool,
    return_null: bool,
}

const UNEXPECTED_NULL: &str = "
The returned result contained NULL values, but the 'null_handling' was set to DEFAULT.
If you want more control over NULL values then 'null_handling' should be set to SPECIAL.

With DEFAULT all rows containing NULL have been filtered from the UDFs input.
Those rows are automatically set to NULL in the final result.
The UDF is not expected to return NULL values.
\t";

impl Udf {
    /// Whether the exception makes the result NULL. An exit, an interrupt and a lack of memory
    /// always reach the caller.
    fn forgive(&self, py: Python<'_>, error: &PyErr) -> Result<()> {
        let is_forgiven = self.return_null
            && error.is_instance_of::<PyException>(py)
            && !error.is_instance_of::<PyMemoryError>(py);
        if is_forgiven {
            return Ok(());
        }
        Err(invalid_input(format!(
            "Python exception occurred while executing the UDF: {}",
            named(py, error)
        )))
    }
}

/// What a query's call of the function knows of the connection.
struct Call {
    state: Arc<ConnectionState>,
    properties: ClientProperties,
    casts: Arc<CastFunctionSet>,
}

impl std::fmt::Debug for Call {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Call")
            .field("properties", &self.properties)
            .finish_non_exhaustive()
    }
}

impl FunctionData for Call {
    fn as_any(&self) -> &dyn Any {
        self
    }

    /// Two calls in one query differ only in their arguments.
    fn equals(&self, other: &dyn FunctionData) -> bool {
        other.as_any().is::<Self>()
    }
}

#[allow(clippy::unnecessary_wraps, reason = "the signature of scalar functions")]
fn bind(input: &BindInput<'_>) -> Result<Option<Arc<dyn FunctionData>>, Error> {
    let context = input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>());
    Ok(Some(Arc::new(Call {
        state: ConnectionState::of(input.client),
        properties: input
            .client
            .settings()
            .map(|settings| ClientProperties::of(&*settings))
            .unwrap_or_default(),
        casts: context.map_or_else(
            || Arc::new(CastFunctionSet::new()),
            |context| Arc::clone(&context.casts),
        ),
    })))
}

/// The type an annotation stands for. Annotations need not be types, so one that is none is
/// ignored; a failure of the connection, an interrupt or an exit is not.
fn annotated(annotation: &Bound<'_, PyAny>, session: &Arc<Session>) -> Result<Option<LogicalType>> {
    match sqltype::resolve(annotation, Some(session)) {
        Ok(kind) => Ok(Some(kind)),
        Err(Failure::Python(error)) if !error.is_instance_of::<PyException>(annotation.py()) => {
            Err(error.into())
        }
        Err(Failure::Engine(error))
            if matches!(
                error.kind(),
                ErrorKind::ResourceInUse | ErrorKind::Connection | ErrorKind::Transaction
            ) =>
        {
            Err(error.into())
        }
        Err(_) => Ok(None),
    }
}

struct Signature {
    parameters: Vec<LogicalType>,
    varargs: Option<LogicalType>,
    return_type: Option<LogicalType>,
}

impl Signature {
    fn of(function: &Bound<'_, PyAny>, session: &Arc<Session>) -> Result<Self> {
        let py = function.py();
        let inspect = py.import("inspect")?;
        let options = PyDict::new(py);
        options.set_item("eval_str", true)?;
        let signature = inspect.call_method("signature", (function,), Some(&options))?;
        let empty = inspect.getattr("Signature")?.getattr("empty")?;
        let type_of = |annotation: Bound<'_, PyAny>| {
            if annotation.is(&empty) {
                return Ok(None);
            }
            annotated(&annotation, session)
        };
        let annotation = signature.getattr("return_annotation")?;
        let return_type = if annotation.is_none() {
            None
        } else {
            type_of(annotation)?
        };
        let mut parameters = Vec::new();
        let mut varargs = None;
        for parameter in signature
            .getattr("parameters")?
            .call_method0("values")?
            .try_iter()?
        {
            let parameter = parameter?;
            let kind = type_of(parameter.getattr("annotation")?)?;
            if kind.is_none()
                && parameter.getattr("kind")?.getattr("name")?.extract::<String>()? == "VAR_POSITIONAL"
            {
                varargs = Some(LogicalType::ANY);
            }
            parameters.push(kind.unwrap_or(LogicalType::ANY));
        }
        Ok(Self {
            parameters,
            varargs,
            return_type,
        })
    }

    fn override_parameters(&mut self, given: &Bound<'_, PyAny>, session: &Arc<Session>) -> Result<()> {
        let Ok(given) = given.cast::<PyList>() else {
            return Err(invalid_input(
                "Either leave 'parameters' empty, or provide a list of DuckDBPyType objects",
            ));
        };
        if given.len() != self.parameters.len() {
            return Err(invalid_input(format!(
                "{} types provided, but the provided function takes {} parameters",
                given.len(),
                self.parameters.len()
            )));
        }
        for (parameter, kind) in self.parameters.iter_mut().zip(given) {
            *parameter = sqltype::resolve(&kind, Some(session))?;
        }
        Ok(())
    }
}

/// NumPy's C interface crashes when a thread of the engine is the first to import it.
fn import_numpy(py: Python<'_>) -> Result<()> {
    if NUMPY.find(py)?.is_none() {
        return Err(invalid_input(
            "'numpy' is required for this operation, but it wasn't installed",
        ));
    }
    if py.import("numpy._core.multiarray").is_err() {
        py.import("numpy.core.multiarray")?;
    }
    Ok(())
}

pub fn build(declaration: &Declaration<'_>, session: &Arc<Session>) -> Result<ScalarFunctionSet> {
    let mut signature = Signature::of(&declaration.function, session)?;
    if let Some(parameters) = &declaration.parameters {
        signature.override_parameters(parameters, session)?;
    }
    if let Some(kind) = &declaration.return_type {
        signature.return_type = Some(sqltype::resolve(kind, Some(session))?);
    }
    let return_type = signature
        .return_type
        .ok_or_else(|| invalid_input("Could not infer the return type, please set it explicitly"))?;
    import_numpy(declaration.function.py())?;

    let udf = Udf {
        function: declaration.function.clone().unbind(),
        return_type: return_type.clone(),
        special_nulls: declaration.special_nulls,
        return_null: declaration.return_null,
    };
    let execute: fn(Python<'_>, &Udf, &Call, &DataChunk) -> Result<Vector> = if declaration.arrow {
        arrow::execute
    } else {
        native::execute
    };
    let name = declaration.name.as_str();
    let mut function = ScalarFunction::new(
        name,
        signature.parameters,
        return_type,
        move |input, state, output| {
            let call = state
                .bind_data
                .as_ref()
                .and_then(|data| data.as_any().downcast_ref::<Call>())
                .ok_or_else(|| Error::internal("a Python function without its bind data"))?;
            *output = gil::enter(Some(&call.state), |py| execute(py, &udf, call, input))?;
            Ok(())
        },
    );
    function.bind = Some(Arc::new(|_, input| bind(input)));
    function.varargs = signature.varargs;
    function.variadic = Variadic::Both;
    function.stability = if declaration.side_effects {
        Stability::Volatile
    } else {
        Stability::Consistent
    };
    function.null_handling = if declaration.special_nulls {
        NullHandling::Special
    } else {
        NullHandling::Default
    };
    // The function can raise, and what it gives may not convert.
    function.set_fallible();
    let mut set = ScalarFunctionSet::new(name);
    set.add(function);
    Ok(set)
}

/// The rows without a NULL argument.
fn complete_rows(input: &DataChunk) -> Vec<u32> {
    let mut rows: Vec<_> = (0..input.len() as u32).collect();
    // A sequence has no NULLs, and no mask that says so.
    for column in input
        .columns()
        .iter()
        .filter(|column| column.kind() != VectorKind::Sequence)
    {
        let (slots, validity) = (column.sel(), column.validity());
        if !validity.is_all_valid() {
            rows.retain(|&row| validity.is_valid(slots.slot(row as usize)));
        }
    }
    rows
}
