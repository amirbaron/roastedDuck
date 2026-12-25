//! Parameter values as `execute()` takes them: a list for `?` and `$1`, a dict for `$name`.

use crate::error::{Result, invalid_input};
use crate::from_python::Converter;
use crate::python;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use roastedduck::ParameterValues;
use roastedduck_types::{LogicalType, Value};

/// A Python value as a parameter: a NaN stays one.
pub fn value(object: &Bound<'_, PyAny>) -> Result<Value> {
    Converter {
        cast: None,
        nan_as_null: false,
    }
    .value(object, &LogicalType::UNKNOWN)
}

/// Whether any parameter was given. An object without a length, a generator for one, cannot be
/// asked without using it up, and counts as given.
pub fn is_given(parameters: Option<&Bound<'_, PyAny>>) -> Result<bool> {
    let Some(parameters) = parameters else {
        return Ok(false);
    };
    let class = parameters.get_type();
    // SAFETY: a type object and slot numbers of the stable ABI.
    let has_length = unsafe {
        !ffi::PyType_GetSlot(class.as_type_ptr(), ffi::Py_sq_length).is_null()
            || !ffi::PyType_GetSlot(class.as_type_ptr(), ffi::Py_mp_length).is_null()
    };
    Ok(!has_length || parameters.len()? > 0)
}

/// The values by name, unnamed ones by their position. `expected` is the number of parameters of
/// a prepared statement, which a list has to match.
pub fn parameter_values(
    parameters: Option<&Bound<'_, PyAny>>,
    expected: Option<usize>,
) -> Result<ParameterValues> {
    let mut values = ParameterValues::default();
    let Some(parameters) = parameters else {
        return match expected {
            Some(expected) if expected > 0 => Err(none_supplied(expected)),
            _ => Ok(values),
        };
    };
    if python::is_list_like(parameters)? {
        if let Some(expected) = expected {
            let given = parameters.len()?;
            if given == 0 && expected > 0 {
                return Err(none_supplied(expected));
            }
            if given != expected {
                return Err(invalid_input(format!(
                    "Prepared statement needs {expected} parameters, {given} given"
                )));
            }
        }
        // The length is asked first, as the official client does: an iterator has none.
        parameters.len()?;
        for (index, parameter) in parameters.try_iter()?.enumerate() {
            values.insert((index + 1).to_string(), value(&parameter?)?);
        }
    } else if python::is_dict_like(parameters) {
        for (name, parameter) in parameters.cast::<PyDict>()?.iter() {
            values.insert(python::to_text(&name)?, value(&parameter)?);
        }
    } else {
        return Err(invalid_input(
            "Prepared parameters can only be passed as a list or a dictionary",
        ));
    }
    Ok(values)
}

fn none_supplied(expected: usize) -> crate::error::Failure {
    invalid_input(format!("Expected {expected} parameters, but none were supplied"))
}
