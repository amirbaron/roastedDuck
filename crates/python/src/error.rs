//! The exception classes, and errors that cross between Python and the engine.

use crate::python::text;
use pyo3::exceptions::PyException;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyInt, PyList, PyString};
use roastedduck_common::{Error as EngineError, ErrorKind};

/// A failure on the way through the client: an exception Python code raised, which reaches the
/// caller as it is, or an error of the engine, which becomes the exception of its class.
#[derive(Debug)]
pub enum Failure {
    Python(PyErr),
    Engine(EngineError),
}

pub type Result<T, E = Failure> = std::result::Result<T, E>;

impl From<PyErr> for Failure {
    fn from(error: PyErr) -> Self {
        Self::Python(error)
    }
}

impl From<EngineError> for Failure {
    fn from(error: EngineError) -> Self {
        Self::Engine(error)
    }
}

impl From<pyo3::CastError<'_, '_>> for Failure {
    fn from(error: pyo3::CastError<'_, '_>) -> Self {
        Self::Python(error.into())
    }
}

impl From<pyo3::CastIntoError<'_>> for Failure {
    fn from(error: pyo3::CastIntoError<'_>) -> Self {
        Self::Python(error.into())
    }
}

impl From<std::convert::Infallible> for Failure {
    fn from(error: std::convert::Infallible) -> Self {
        match error {}
    }
}

impl Failure {
    pub fn into_python(self, py: Python<'_>) -> PyErr {
        match self {
            Self::Python(error) => error,
            Self::Engine(error) => exception(py, &error),
        }
    }

    /// The error a query fails with when this happened inside it. An exception of Python keeps its
    /// traceback as the text of the error.
    pub fn into_engine(self, py: Python<'_>) -> EngineError {
        match self {
            Self::Python(error) => EngineError::new(ErrorKind::Invalid, traceback(py, &error)),
            Self::Engine(error) => error,
        }
    }

    /// The text of the failure, as the engine or Python words it.
    pub fn message(&self, py: Python<'_>) -> String {
        match self {
            Self::Python(error) => traceback(py, error),
            Self::Engine(error) => error.to_string(),
        }
    }
}

pub fn invalid_input(message: impl Into<String>) -> Failure {
    Failure::Engine(EngineError::invalid_input(message.into()))
}

/// An exception as `Type: message`, for errors that say what the client was doing.
pub fn named(py: Python<'_>, error: &PyErr) -> String {
    let class = error
        .get_type(py)
        .name()
        .map_or_else(|_| "Exception".to_owned(), |name| crate::python::escaped(&name));
    match error.value(py).str() {
        Ok(message) => format!("{class}: {}", crate::python::escaped(&message)),
        // The message comes from the exception's own `__str__`, whose failure is not the one to report.
        Err(_) => class,
    }
}

/// Runs Python code whose exceptions fail the query with `<what>: Type: message`.
pub fn explained<T>(
    py: Python<'_>,
    what: impl FnOnce() -> String,
    work: impl FnOnce() -> Result<T>,
) -> Result<T> {
    work().map_err(|failure| match failure {
        Failure::Python(error) => invalid_input(format!("{}: {}", what(), named(py, &error))),
        failure @ Failure::Engine(_) => failure,
    })
}

/// The text of an exception as nanobind gives it in a build for the stable ABI.
pub fn traceback(py: Python<'_>, error: &PyErr) -> String {
    let format = || -> PyResult<String> {
        let lines = py.import("traceback")?.call_method1(
            "format_exception",
            (error.get_type(py), error.value(py), error.traceback(py)),
        )?;
        PyString::new(py, "\n")
            .call_method1("join", (lines.cast_into::<PyList>()?,))?
            .extract()
    };
    format().unwrap_or_else(|_| error.to_string())
}

macro_rules! exceptions {
    ($($name:ident: $base:ty = $python:literal;)*) => {
        $(pyo3::create_exception!(_duckdb, $name, $base);)*

        fn add_classes(module: &Bound<'_, PyModule>) -> PyResult<()> {
            $(module.setattr($python, module.py().get_type::<$name>())?;)*
            Ok(())
        }
    };
}

exceptions! {
    Warning: PyException = "Warning";
    Error: PyException = "Error";
    DatabaseError: Error = "DatabaseError";
    FatalException: DatabaseError = "FatalException";
    InterruptException: DatabaseError = "InterruptException";
    PermissionException: DatabaseError = "PermissionException";
    SequenceException: DatabaseError = "SequenceException";
    DependencyException: DatabaseError = "DependencyException";
    DataError: DatabaseError = "DataError";
    OutOfRangeException: DataError = "OutOfRangeException";
    ConversionException: DataError = "ConversionException";
    TypeMismatchException: DataError = "TypeMismatchException";
    OperationalError: DatabaseError = "OperationalError";
    TransactionException: OperationalError = "TransactionException";
    OutOfMemoryException: OperationalError = "OutOfMemoryException";
    ConnectionException: OperationalError = "ConnectionException";
    ResourceInUseException: OperationalError = "ResourceInUseException";
    IOException: OperationalError = "IOException";
    SerializationException: OperationalError = "SerializationException";
    HTTPException: IOException = "HTTPException";
    IntegrityError: DatabaseError = "IntegrityError";
    ConstraintException: IntegrityError = "ConstraintException";
    InternalError: DatabaseError = "InternalError";
    InternalException: InternalError = "InternalException";
    ProgrammingError: DatabaseError = "ProgrammingError";
    ParserException: ProgrammingError = "ParserException";
    SyntaxException: ProgrammingError = "SyntaxException";
    BinderException: ProgrammingError = "BinderException";
    InvalidInputException: ProgrammingError = "InvalidInputException";
    InvalidTypeException: ProgrammingError = "InvalidTypeException";
    CatalogException: ProgrammingError = "CatalogException";
    NotSupportedError: DatabaseError = "NotSupportedError";
    NotImplementedException: NotSupportedError = "NotImplementedException";
}

/// The class an error of the engine is raised as; `None` for the kinds without one of their own.
fn class_of(py: Python<'_>, kind: ErrorKind) -> Option<Bound<'_, pyo3::types::PyType>> {
    Some(match kind {
        ErrorKind::Http => py.get_type::<HTTPException>(),
        ErrorKind::Catalog => py.get_type::<CatalogException>(),
        ErrorKind::Fatal => py.get_type::<FatalException>(),
        ErrorKind::Interrupt => py.get_type::<InterruptException>(),
        ErrorKind::Permission => py.get_type::<PermissionException>(),
        ErrorKind::Sequence => py.get_type::<SequenceException>(),
        ErrorKind::Dependency => py.get_type::<DependencyException>(),
        ErrorKind::OutOfRange => py.get_type::<OutOfRangeException>(),
        ErrorKind::Conversion => py.get_type::<ConversionException>(),
        ErrorKind::MismatchType => py.get_type::<TypeMismatchException>(),
        ErrorKind::Transaction => py.get_type::<TransactionException>(),
        ErrorKind::OutOfMemory => py.get_type::<OutOfMemoryException>(),
        ErrorKind::Connection => py.get_type::<ConnectionException>(),
        ErrorKind::ResourceInUse => py.get_type::<ResourceInUseException>(),
        ErrorKind::Serialization => py.get_type::<SerializationException>(),
        ErrorKind::Constraint => py.get_type::<ConstraintException>(),
        ErrorKind::Internal => py.get_type::<InternalException>(),
        ErrorKind::Parser => py.get_type::<ParserException>(),
        ErrorKind::Syntax => py.get_type::<SyntaxException>(),
        ErrorKind::Io => py.get_type::<IOException>(),
        ErrorKind::Binder => py.get_type::<BinderException>(),
        ErrorKind::InvalidInput => py.get_type::<InvalidInputException>(),
        ErrorKind::InvalidType => py.get_type::<InvalidTypeException>(),
        ErrorKind::NotImplemented => py.get_type::<NotImplementedException>(),
        _ => return None,
    })
}

/// The exception for an error of the engine.
pub fn exception(py: Python<'_>, error: &EngineError) -> PyErr {
    build_exception(py, error).unwrap_or_else(|error| error)
}

fn build_exception(py: Python<'_>, error: &EngineError) -> PyResult<PyErr> {
    let Some(class) = class_of(py, error.kind()) else {
        return Ok(Error::new_err((text(py, error.raw_message_bytes())?.unbind(),)));
    };
    let mut message = error.to_bytes();
    // An error rendered as JSON has no display prefix of its own.
    if message.first() == Some(&b'{') {
        message = roastedduck_common::byte_format!("{} Error: {}", error.kind().display_name(), &message[..])
            .into_bytes();
    }
    let value = class.call1((text(py, &message)?,))?;
    if error.kind() == ErrorKind::Http {
        http_attributes(py, &value, error)?;
    }
    Ok(PyErr::from_value(value))
}

fn http_attributes(py: Python<'_>, value: &Bound<'_, PyAny>, error: &EngineError) -> PyResult<()> {
    let headers = PyDict::new(py);
    for (key, bytes) in error.extra_info() {
        match key {
            "status_code" => {
                value.setattr("status_code", py.get_type::<PyInt>().call1((text(py, bytes)?,))?)?;
            }
            "response_body" => value.setattr("body", text(py, bytes)?)?,
            "reason" => value.setattr("reason", text(py, bytes)?)?,
            _ => {
                if let Some(name) = key.strip_prefix("header_") {
                    headers.set_item(name, text(py, bytes)?)?;
                }
            }
        }
    }
    value.setattr("headers", headers)
}

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    add_classes(module)?;
    let string = py.get_type::<PyString>();
    let annotations = PyDict::new(py);
    annotations.set_item("status_code", py.get_type::<PyInt>())?;
    annotations.set_item("body", &string)?;
    annotations.set_item("reason", &string)?;
    let headers = py
        .import("typing")?
        .getattr("Dict")?
        .get_item((&string, &string))?;
    annotations.set_item("headers", headers)?;
    let http = py.get_type::<HTTPException>();
    http.setattr("__annotations__", annotations)?;
    http.setattr(
        "__doc__",
        "Thrown when an error occurs in the httpfs extension, or whilst downloading an extension.",
    )
}
