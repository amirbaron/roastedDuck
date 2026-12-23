//! What the module's classes have in common.

use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::PyType;

/// What pickling or copying an object without a Python state raises.
pub fn cannot_pickle(object: &Bound<'_, PyAny>) -> PyErr {
    let class = object.get_type();
    match (class.module(), class.name()) {
        (Ok(module), Ok(name)) => PyTypeError::new_err(format!("cannot pickle '{module}.{name}' object")),
        (Err(error), _) | (_, Err(error)) => error,
    }
}

/// Gives a class no constructor and no pickling: only the module itself makes its objects.
macro_rules! opaque_class {
    ($class:ident, $name:literal) => {
        #[pymethods]
        impl $class {
            #[new]
            #[pyo3(signature = (*_arguments, **_options))]
            fn refuse_construction(
                _arguments: &Bound<'_, PyAny>,
                _options: Option<&Bound<'_, PyAny>>,
            ) -> PyResult<Self> {
                Err(pyo3::exceptions::PyTypeError::new_err(concat!(
                    "_duckdb.",
                    $name,
                    ": no constructor defined!"
                )))
            }

            fn __reduce_ex__(slf: &Bound<'_, Self>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
                Err($crate::class::cannot_pickle(slf))
            }
        }
    };
}
pub(crate) use opaque_class;

/// Puts a class on a module. `PyO3`'s own `add` would also list it in an `__all__`, and the classes
/// have no documentation of their own.
pub fn add(module: &Bound<'_, PyModule>, class: &Bound<'_, PyType>) -> PyResult<()> {
    class.setattr("__doc__", module.py().None())?;
    module.setattr(class.name()?, class)
}

/// Puts a module inside another one, where `import` finds it too.
pub fn add_submodule(module: &Bound<'_, PyModule>, inner: &Bound<'_, PyModule>) -> PyResult<()> {
    let path = inner.name()?;
    let path = path.to_str()?;
    let name = path.rsplit('.').next().unwrap_or(path);
    module.setattr(name, inner)?;
    module
        .py()
        .import("sys")?
        .getattr("modules")?
        .set_item(path, inner)
}
