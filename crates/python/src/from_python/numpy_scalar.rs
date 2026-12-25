//! NumPy scalars, and arrays of no dimensions, as the Python values they stand for.

use crate::error::Result;
use crate::python;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyFloat, PyInt, PyString};

pub enum Plain<'py> {
    Object(Bound<'py, PyAny>),
    /// A datetime64 finer than a microsecond, which no Python value holds, as nanoseconds since
    /// the epoch.
    Nanoseconds(i64),
}

/// Decided from the object's type, which runs no code of the object's.
fn is_scalar(object: &Bound<'_, PyAny>) -> Result<bool> {
    if python::NUMPY_GENERIC.has_loaded_instance(object)? {
        return Ok(true);
    }
    // A subclass is not taken: `numpy.ma.masked` and a masked array of no dimensions carry a
    // payload under their mask.
    match python::NUMPY_NDARRAY.find_loaded(object.py())? {
        Some(class) if object.get_type().is(&class) => Ok(object.getattr("ndim")?.extract::<usize>()? == 0),
        _ => Ok(false),
    }
}

/// The scalar through one step of `item()`: a long double, whose `item()` is a NumPy scalar
/// again, comes back as it is for the conversion to refuse. Any other object comes back as it is.
pub fn plain<'py>(object: &Bound<'py, PyAny>) -> Result<Plain<'py>> {
    // NumPy's float, str and bytes scalars are a float, str and bytes the conversion reads as
    // they are, where `item()` would drop the trailing NUL characters of a str or bytes.
    if object.is_none()
        || object.is_instance_of::<PyInt>()
        || object.is_instance_of::<PyFloat>()
        || object.is_instance_of::<PyString>()
        || object.is_instance_of::<PyBytes>()
        || !is_scalar(object)?
    {
        return Ok(Plain::Object(object.clone()));
    }
    let dtype = object.getattr("dtype")?;
    let kind = dtype.getattr("kind")?.extract::<String>()?;
    let item = match kind.as_str() {
        "M" if is_finer_than_micros(&dtype)? => {
            let nanos = object
                .call_method1("astype", ("datetime64[ns]",))?
                .call_method0("item")?;
            return Ok(if nanos.is_none() {
                Plain::Object(nanos)
            } else {
                Plain::Nanoseconds(nanos.extract()?)
            });
        }
        // `item()` gives an integer at these units.
        "m" if is_finer_than_micros(&dtype)? => object
            .call_method1("astype", ("timedelta64[us]",))?
            .call_method0("item")?,
        _ => object.call_method0("item")?,
    };
    Ok(Plain::Object(if is_scalar(&item)? {
        object.clone()
    } else {
        item
    }))
}

/// A `datetime` or a `timedelta` holds no unit finer than a microsecond.
fn is_finer_than_micros(dtype: &Bound<'_, PyAny>) -> Result<bool> {
    let code = dtype.getattr("str")?.extract::<String>()?;
    Ok(["ns]", "ps]", "fs]", "as]"]
        .iter()
        .any(|unit| code.ends_with(unit)))
}
