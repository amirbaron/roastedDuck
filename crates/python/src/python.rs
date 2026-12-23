//! What the client asks of Python objects, and the objects of other packages it looks up.

use crate::error::{Failure, Result, invalid_input, traceback};
use pyo3::exceptions::PyAttributeError;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyBytes, PyDict, PyMapping, PyString};
use roastedduck_common::utf8::invalid_unicode_error;

/// Text of the engine as a `str`. Text that is not UTF-8 raises what Python's own decoder raises,
/// which is also the only check of it: making a `&str` first would read every text twice.
#[inline]
pub fn text<'py>(py: Python<'py>, bytes: &[u8]) -> PyResult<Bound<'py, PyString>> {
    let length = ffi::Py_ssize_t::try_from(bytes.len())?;
    // SAFETY: the bytes are readable for the call, and the result is a new str or an error.
    unsafe {
        let decoded = ffi::PyUnicode_DecodeUTF8(bytes.as_ptr().cast(), length, std::ptr::null());
        Ok(Bound::from_owned_ptr_or_err(py, decoded)?.cast_into_unchecked())
    }
}

/// A VARCHAR as a `str`. The engine refuses one that is not UTF-8, as making a value of it would.
#[inline]
pub fn text_value<'py>(py: Python<'py>, bytes: &[u8]) -> Result<Bound<'py, PyString>> {
    text(py, bytes).map_err(|error| match std::str::from_utf8(bytes) {
        Ok(_) => error.into(),
        Err(_) => invalid_unicode_error(bytes, "value construction").into(),
    })
}

/// The text of a `str` with each lone surrogate, which UTF-8 cannot encode, escaped as Python prints
/// it in a traceback.
pub fn escaped(value: &Bound<'_, PyString>) -> String {
    let escape = || -> PyResult<String> {
        let encoded = value.call_method1("encode", ("utf-8", "backslashreplace"))?;
        Ok(String::from_utf8_lossy(encoded.cast::<PyBytes>()?.as_bytes()).into_owned())
    };
    value
        .to_str()
        .map_or_else(|_| escape().unwrap_or_default(), str::to_owned)
}

/// The text of a `str`. One that UTF-8 cannot encode is refused with its first surrogate named.
pub fn string(value: &Bound<'_, PyString>) -> Result<String> {
    if let Ok(text) = value.to_str() {
        return Ok(text.to_owned());
    }
    Err(unencodable(value)?)
}

fn unencodable(value: &Bound<'_, PyString>) -> Result<Failure> {
    let py = value.py();
    let ord = py.import("builtins")?.getattr("ord")?;
    for (position, character) in value.try_iter()?.enumerate() {
        let code = ord.call1((character?,))?.extract::<u32>()?;
        if (0xD800..=0xDFFF).contains(&code) {
            return Ok(invalid_input(format!(
                "Python Conversion Failure: cannot encode str as UTF-8, surrogate '\\u{code:04x}' at position {position} is not allowed"
            )));
        }
    }
    Ok(invalid_input(
        "Python Conversion Failure: cannot encode str as UTF-8",
    ))
}

/// The text of an object: bytes decoded, a `str` as it is, anything else through `str()`.
pub fn to_text(value: &Bound<'_, PyAny>) -> Result<String> {
    if value.is_instance_of::<PyBytes>() {
        return string(&value.call_method1("decode", ("utf-8",))?.cast_into()?);
    }
    match value.cast::<PyString>() {
        Ok(value) => string(value),
        Err(_) => string(&value.str()?),
    }
}

/// Whether the object has the attribute. Only an `AttributeError` means that it does not.
pub fn has_attribute(value: &Bound<'_, PyAny>, name: &str) -> PyResult<bool> {
    match value.getattr(name) {
        Ok(_) => Ok(true),
        Err(error) if error.is_instance_of::<PyAttributeError>(value.py()) => Ok(false),
        Err(error) => Err(error),
    }
}

pub fn is_dict_like(value: &Bound<'_, PyAny>) -> bool {
    value.is_instance_of::<PyDict>() || value.cast::<PyMapping>().is_ok()
}

pub fn is_list_like(value: &Bound<'_, PyAny>) -> Result<bool> {
    if value.is_instance_of::<PyString>() || value.is_instance_of::<PyBytes>() || is_dict_like(value) {
        return Ok(false);
    }
    COLLECTIONS_ITERABLE.has_instance(value)
}

/// An object of a package, imported when it is first asked for and then kept.
pub struct Import {
    module: &'static str,
    attribute: &'static str,
    /// Whether the package comes with Python, so that failing to import it is an error.
    required: bool,
    object: PyOnceLock<Py<PyAny>>,
}

impl Import {
    const fn required(module: &'static str, attribute: &'static str) -> Self {
        Self {
            module,
            attribute,
            required: true,
            object: PyOnceLock::new(),
        }
    }

    const fn optional(module: &'static str, attribute: &'static str) -> Self {
        Self {
            module,
            attribute,
            required: false,
            object: PyOnceLock::new(),
        }
    }

    /// The object, or None when its package is missing or has no such attribute.
    pub fn find<'py>(&'static self, py: Python<'py>) -> Result<Option<Bound<'py, PyAny>>> {
        if let Some(object) = self.object.get(py) {
            return Ok(Some(object.bind(py).clone()));
        }
        let mut object = match py.import(self.module) {
            Ok(module) => module.into_any(),
            Err(error) if self.required => {
                return Err(invalid_input(format!(
                    "Required module '{}' failed to import, due to the following Python exception:\n{}",
                    self.module,
                    traceback(py, &error)
                )));
            }
            Err(_) => return Ok(None),
        };
        for attribute in self.attribute.split('.').filter(|name| !name.is_empty()) {
            object = match object.getattr(attribute) {
                Ok(value) => value,
                Err(_) => return Ok(None),
            };
        }
        Ok(Some(
            self.object.get_or_init(py, || object.unbind()).bind(py).clone(),
        ))
    }

    /// The object, when something has already imported its package.
    pub fn find_loaded<'py>(&'static self, py: Python<'py>) -> Result<Option<Bound<'py, PyAny>>> {
        if self.object.get(py).is_none() && !is_loaded(py, self.module)? {
            return Ok(None);
        }
        self.find(py)
    }

    pub fn get<'py>(&'static self, py: Python<'py>) -> Result<Bound<'py, PyAny>> {
        if let Some(object) = self.find(py)? {
            return Ok(object);
        }
        // The import or the lookup failed: say why.
        let mut object = py.import(self.module)?.into_any();
        for attribute in self.attribute.split('.').filter(|name| !name.is_empty()) {
            object = object.getattr(attribute)?;
        }
        Ok(object)
    }

    /// Whether the value is an instance of the class; false when the package is missing.
    pub fn has_instance(&'static self, value: &Bound<'_, PyAny>) -> Result<bool> {
        match self.find(value.py())? {
            Some(class) => Ok(value.is_instance(&class)?),
            None => Ok(false),
        }
    }

    /// As `has_instance`, without importing a package nothing has imported: no instance of its
    /// classes can exist then.
    pub fn has_loaded_instance(&'static self, value: &Bound<'_, PyAny>) -> Result<bool> {
        match self.find_loaded(value.py())? {
            Some(class) => Ok(value.is_instance(&class)?),
            None => Ok(false),
        }
    }

    /// Whether the value is this very object.
    pub fn is(&'static self, value: &Bound<'_, PyAny>) -> Result<bool> {
        Ok(self
            .find_loaded(value.py())?
            .is_some_and(|object| object.is(value)))
    }
}

/// Whether something has imported the module.
pub fn is_loaded(py: Python<'_>, module: &str) -> Result<bool> {
    static MODULES: PyOnceLock<Py<PyDict>> = PyOnceLock::new();
    let modules = MODULES.get_or_try_init(py, || -> PyResult<_> {
        Ok(py.import("sys")?.getattr("modules")?.cast_into()?.unbind())
    })?;
    Ok(modules.bind(py).contains(module)?)
}

macro_rules! imports {
    ($($name:ident = $kind:ident $module:literal $attribute:literal;)*) => {
        $(pub static $name: Import = Import::$kind($module, $attribute);)*
    };
}

imports! {
    COLLECTIONS_ITERABLE = required "collections.abc" "Iterable";
    DECIMAL = required "decimal" "Decimal";
    UUID = required "uuid" "UUID";
    DATETIME = required "datetime" "datetime";
    DATE = required "datetime" "date";
    TIME = required "datetime" "time";
    TIMEDELTA = required "datetime" "timedelta";
    TIMEZONE = required "datetime" "timezone";
    UTC = required "datetime" "timezone.utc";
    ZONE_INFO = required "zoneinfo" "ZoneInfo";
    UNION_TYPE = required "types" "UnionType";
    GENERIC_ALIAS = required "types" "GenericAlias";
    TYPING_UNION = required "typing" "Union";
    GET_ORIGIN = required "typing" "get_origin";
    PATH = optional "pathlib" "Path";
    DUCKDB_VALUE = optional "duckdb" "Value";
    MEMORY_FILE_SYSTEM = optional "duckdb.filesystem" "ModifiedMemoryFileSystem";
    NUMPY = optional "numpy" "";
    NUMPY_NDARRAY = optional "numpy" "ndarray";
    NUMPY_DATETIME64 = optional "numpy" "datetime64";
    NUMPY_GENERIC = optional "numpy" "generic";
    NUMPY_MASKED = optional "numpy.ma" "masked";
    NUMPY_MASKED_ARRAY = optional "numpy.ma" "masked_array";
    PANDAS = optional "pandas" "";
    PANDAS_DATA_FRAME = optional "pandas" "DataFrame";
    PANDAS_CATEGORICAL = optional "pandas" "Categorical";
    PANDAS_CATEGORICAL_DTYPE = optional "pandas" "CategoricalDtype";
    PANDAS_SERIES = optional "pandas" "Series";
    PANDAS_NAT = optional "pandas" "NaT";
    PANDAS_NA = optional "pandas" "NA";
    PANDAS_ARROW_DTYPE = optional "pandas" "ArrowDtype";
    PANDAS_ARROW_STRING_ARRAY = optional "pandas" "arrays.ArrowStringArray";
    PANDAS_STRING_ARRAY = optional "pandas" "arrays.StringArray";
    IPYWIDGETS_FLOAT_PROGRESS = optional "ipywidgets" "FloatProgress";
    IPYTHON_DISPLAY = optional "IPython.display" "display";
    POLARS_DATA_FRAME = optional "polars" "DataFrame";
    POLARS_LAZY_FRAME = optional "polars" "LazyFrame";
    ARROW_RECORD_BATCH_READER = optional "pyarrow" "RecordBatchReader";
    ARROW_MESSAGE_READER = optional "pyarrow.ipc" "MessageReader";
    ARROW_DATASET = optional "pyarrow.dataset" "Dataset";
    ARROW_SCANNER = optional "pyarrow.dataset" "Scanner";
}
