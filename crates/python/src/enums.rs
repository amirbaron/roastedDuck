//! The enumerations of the module, which are plain `enum.Enum` classes, and arguments that take
//! a member, its name or its number.

use crate::error::Result;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::sync::PyOnceLock;
use pyo3::types::{PyDict, PyInt, PyList, PyString};

/// The classes by their names: code that runs while the interpreter exits can no longer import.
static CLASSES: PyOnceLock<Py<PyDict>> = PyOnceLock::new();

fn classes(py: Python<'_>) -> PyResult<&Bound<'_, PyDict>> {
    CLASSES
        .get_or_try_init(py, || Ok(PyDict::new(py).unbind()))
        .map(|classes| classes.bind(py))
}

/// A member of an enumeration as a caller wrote it.
pub enum Choice {
    Number(i64),
    Name(String),
}

/// Reads an argument that takes a member of the enumeration; None for any other object.
pub fn read(value: &Bound<'_, PyAny>, class: &str) -> Result<Option<Choice>> {
    let class = classes(value.py())?.as_any().get_item(class)?;
    if value.is_instance(&class)? {
        return Ok(value.getattr("value")?.extract().ok().map(Choice::Number));
    }
    if let Ok(name) = value.cast::<PyString>() {
        return Ok(name.to_str().ok().map(|name| Choice::Name(name.to_owned())));
    }
    if value.is_instance_of::<PyInt>() {
        return Ok(value.extract().ok().map(Choice::Number));
    }
    Ok(None)
}

/// The member of an enumeration with this number.
pub fn member<'py>(py: Python<'py>, class: &str, number: i64) -> PyResult<Bound<'py, PyAny>> {
    let members = classes(py)?.as_any().get_item(class)?;
    members.call1((number,)).map_err(|error| {
        if error.is_instance_of::<PyValueError>(py) {
            PyValueError::new_err(format!("{number} is not a valid {class}."))
        } else {
            error
        }
    })
}

/// Adds an enumeration and its members to a module.
pub fn add(module: &Bound<'_, PyModule>, name: &str, members: &[(&str, i64)]) -> PyResult<()> {
    let py = module.py();
    let options = PyDict::new(py);
    options.set_item("module", module.name()?)?;
    let class = py
        .import("enum")?
        .getattr("Enum")?
        .call((name, PyList::new(py, members)?), Some(&options))?;
    class.setattr("__doc__", py.None())?;
    // Both show the member as `Class.MEMBER`, whichever text the running Python would choose.
    let text = py.import("enum")?.getattr("Enum")?.getattr("__str__")?;
    class.setattr("__str__", &text)?;
    class.setattr("__repr__", text)?;
    for (name, _) in members {
        let member = class.getattr(*name)?;
        member.setattr("__name__", name)?;
        module.setattr(*name, member)?;
    }
    classes(py)?.set_item(name, &class)?;
    module.setattr(name, class)
}
