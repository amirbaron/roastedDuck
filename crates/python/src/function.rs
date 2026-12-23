//! Native functions as Python objects.
//!
//! Every function is a built-in whose arguments are described by one signature text, the one
//! nanobind prints for the same function of duckdb-python. The text gives the names, the kinds and
//! which arguments may be left out; the function body reads the values, and a value of another type
//! raises the error nanobind raises, with the signature in it.

use crate::error::{Failure, Result};
use pyo3::BoundObject;
use pyo3::PyClass;
use pyo3::exceptions::PyTypeError;
use pyo3::ffi;
use pyo3::impl_::trampoline::{self, MethodDef};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyList, PySequence, PyString, PyTuple};
use std::ffi::{CStr, CString};
use std::fmt::Write as _;

/// The most parameters a function has.
const MAX_PARAMETERS: usize = 16;

/// One native function: what Python is told about it, and the body.
pub trait Native {
    const NAME: &'static CStr;
    /// The parameters and the return type as nanobind prints them.
    const SIGNATURE: &'static str;
    const DOC: &'static str;
    fn signature() -> &'static Signature;
    fn call<'py>(arguments: &Arguments<'_, 'py>) -> Result<Bound<'py, PyAny>>;
}

/// Declares native functions. Each one is a type, because a C function pointer carries no data.
macro_rules! native_functions {
    ($($(#[$attribute:meta])* $name:ident = $python:literal $signature:literal $doc:literal => |$call:ident| $body:expr;)*) => {$(
        $(#[$attribute])*
        #[allow(non_camel_case_types)]
        #[derive(Debug)]
        pub enum $name {}
        impl $crate::function::Native for $name {
            const NAME: &'static std::ffi::CStr = $python;
            const SIGNATURE: &'static str = $signature;
            const DOC: &'static str = $doc;
            fn signature() -> &'static $crate::function::Signature {
                static SIGNATURE: std::sync::OnceLock<$crate::function::Signature> = std::sync::OnceLock::new();
                SIGNATURE.get_or_init(|| $crate::function::Signature::parse($signature))
            }
            fn call<'py>(
                $call: &$crate::function::Arguments<'_, 'py>,
            ) -> $crate::error::Result<pyo3::Bound<'py, pyo3::PyAny>> {
                let body = || -> $crate::error::Result<_> { $body };
                $crate::function::returned($call.py, body()?)
            }
        }
    )*};
}
pub(crate) use native_functions;

pub fn returned<'py, T: IntoPyObject<'py>>(py: Python<'py>, value: T) -> Result<Bound<'py, PyAny>> {
    match value.into_pyobject(py) {
        Ok(value) => Ok(value.into_any().into_bound()),
        Err(error) => Err(Failure::Python(error.into())),
    }
}

/// What a function returns that returns `None`.
pub struct Nothing;

impl<'py> IntoPyObject<'py> for Nothing {
    type Target = PyAny;
    type Output = Bound<'py, PyAny>;
    type Error = std::convert::Infallible;

    fn into_pyobject(self, py: Python<'py>) -> Result<Self::Output, Self::Error> {
        Ok(py.None().into_bound(py))
    }
}

struct Parameter {
    name: String,
    required: bool,
    accepts_none: bool,
}

/// The parameters of a function, read once from its signature text.
pub struct Signature {
    parameters: Vec<Parameter>,
    positional: usize,
    variadic: bool,
}

impl Signature {
    pub fn parse(text: &str) -> Self {
        let mut signature = Self {
            parameters: Vec::new(),
            positional: 0,
            variadic: false,
        };
        let mut keyword_only = false;
        for item in split_parameters(text) {
            match item {
                "self" | "" => {}
                "*" => keyword_only = true,
                "/" => signature
                    .parameters
                    .iter_mut()
                    .for_each(|parameter| parameter.name.clear()),
                _ if item.starts_with('*') => signature.variadic = true,
                _ => {
                    let name = item.split(':').next().unwrap_or(item).trim();
                    signature.positional += usize::from(!keyword_only);
                    signature.parameters.push(Parameter {
                        name: name.to_owned(),
                        required: !item.contains(" = "),
                        accepts_none: item.contains("None"),
                    });
                }
            }
        }
        debug_assert!(signature.parameters.len() <= MAX_PARAMETERS);
        signature
    }

    /// The form `inspect` reads: names and defaults without types.
    fn for_inspect(text: &str) -> String {
        let mut items = Vec::new();
        for item in split_parameters(text) {
            items.push(if item == "self" {
                "$self".to_owned()
            } else {
                let name = item.split(':').next().unwrap_or(item).trim();
                match item.split_once(" = ") {
                    Some((_, default)) => format!("{name}={default}"),
                    None => name.to_owned(),
                }
            });
        }
        format!("({})", items.join(", "))
    }
}

/// The parameters between the parentheses of a signature, split at the commas outside brackets.
fn split_parameters(text: &str) -> Vec<&str> {
    let mut depth = 0;
    let mut start = 1;
    let mut items = Vec::new();
    for (index, character) in text.char_indices() {
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth == 0 {
                    items.push(text[start..index].trim());
                    break;
                }
            }
            ',' if depth == 1 => {
                items.push(text[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    items.retain(|item| !item.is_empty());
    items
}

/// The arguments of one call.
pub struct Arguments<'a, 'py> {
    pub py: Python<'py>,
    this: *mut ffi::PyObject,
    slots: [*mut ffi::PyObject; MAX_PARAMETERS],
    given: &'a [*mut ffi::PyObject],
    names: *mut ffi::PyObject,
    values: &'a [*mut ffi::PyObject],
    describe: fn(&Arguments<'_, '_>) -> Failure,
}

impl<'a, 'py> Arguments<'a, 'py> {
    /// The instance a method is called on.
    pub fn this<T: PyClass<Frozen = pyo3::pyclass::boolean_struct::True> + Sync>(&self) -> &'a T {
        // SAFETY: the method descriptor accepts instances of its class only, and the caller of the
        // built-in holds a reference to the instance for the call.
        unsafe { &*std::ptr::from_ref(self.this_object().cast_unchecked::<T>().get()) }
    }

    pub fn this_object(&self) -> &Bound<'py, PyAny> {
        // SAFETY: as for the arguments below.
        unsafe { Bound::ref_from_ptr(self.py, &self.this) }
    }

    /// Every positional argument of a function that takes any number of them.
    pub fn variadic(&self) -> impl ExactSizeIterator<Item = &Bound<'py, PyAny>> {
        // SAFETY: Python keeps the arguments alive for the call.
        self.given
            .iter()
            .map(|value| unsafe { Bound::ref_from_ptr(self.py, value) })
    }

    /// The argument, or None when it was left out.
    pub fn given(&self, index: usize) -> Option<&Bound<'py, PyAny>> {
        let value = &self.slots[index];
        // SAFETY: Python keeps the arguments alive for the call.
        (!value.is_null()).then(|| unsafe { Bound::ref_from_ptr(self.py, value) })
    }

    /// The argument, unless it was left out or is `None`.
    pub fn some(&self, index: usize) -> Option<&Bound<'py, PyAny>> {
        self.given(index).filter(|value| !value.is_none())
    }

    /// An argument that takes every object.
    pub fn object(&self, index: usize) -> Bound<'py, PyAny> {
        self.given(index)
            .cloned()
            .unwrap_or_else(|| self.py.None().into_bound(self.py))
    }

    pub fn text(&self, index: usize) -> Result<String> {
        self.text_of(self.given(index).ok_or_else(|| self.mismatch())?)
    }

    pub fn text_or(&self, index: usize, default: &str) -> Result<String> {
        match self.given(index) {
            Some(value) => self.text_of(value),
            None => Ok(default.to_owned()),
        }
    }

    pub fn optional_text(&self, index: usize) -> Result<Option<String>> {
        self.some(index).map(|value| self.text_of(value)).transpose()
    }

    fn text_of(&self, value: &Bound<'py, PyAny>) -> Result<String> {
        // A str that UTF-8 cannot encode does not match either.
        match value.cast::<PyString>().map(|value| value.to_str()) {
            Ok(Ok(text)) => Ok(text.to_owned()),
            _ => Err(self.mismatch()),
        }
    }

    pub fn flag(&self, index: usize, default: bool) -> Result<bool> {
        match self.given(index) {
            None => Ok(default),
            Some(value) => match value.cast::<PyBool>() {
                Ok(value) => Ok(value.is_true()),
                Err(_) => Err(self.mismatch()),
            },
        }
    }

    /// An unsigned integer: every object with `__index__` in range.
    pub fn index(&self, index: usize) -> Result<u64> {
        self.integer_of(self.given(index).ok_or_else(|| self.mismatch())?)
    }

    pub fn index_or(&self, index: usize, default: u64) -> Result<u64> {
        self.given(index)
            .map_or(Ok(default), |value| self.integer_of(value))
    }

    pub fn optional_index(&self, index: usize) -> Result<Option<u64>> {
        self.some(index).map(|value| self.integer_of(value)).transpose()
    }

    fn integer_of(&self, value: &Bound<'py, PyAny>) -> Result<u64> {
        // SAFETY: a borrowed object and the attached thread.
        if unsafe { ffi::PyIndex_Check(value.as_ptr()) } == 0 {
            return Err(self.mismatch());
        }
        value.extract::<u64>().map_err(|_| self.mismatch())
    }

    pub fn dict(&self, index: usize) -> Result<Option<Bound<'py, PyDict>>> {
        self.given(index).map(|value| self.checked(value)).transpose()
    }

    pub fn list(&self, index: usize) -> Result<Bound<'py, PyList>> {
        self.checked(self.given(index).ok_or_else(|| self.mismatch())?)
    }

    pub fn optional_list(&self, index: usize) -> Result<Option<Bound<'py, PyList>>> {
        self.some(index).map(|value| self.checked(value)).transpose()
    }

    pub fn sequence(&self, index: usize) -> Result<Bound<'py, PySequence>> {
        let value = self.given(index).ok_or_else(|| self.mismatch())?;
        // The protocol, not `collections.abc.Sequence`: a NumPy array is one too.
        // SAFETY: a borrowed object and the attached thread.
        if unsafe { ffi::PySequence_Check(value.as_ptr()) } == 0 {
            return Err(self.mismatch());
        }
        // SAFETY: checked above.
        Ok(unsafe { value.clone().cast_into_unchecked() })
    }

    /// Each item of a sequence argument as an instance of a class.
    pub fn instances<T: PyClass>(&self, index: usize) -> Result<Vec<Bound<'py, T>>> {
        let mut items = Vec::new();
        for item in self.sequence(index)?.try_iter()? {
            items.push(item?.cast_into::<T>().map_err(|_| self.mismatch())?);
        }
        Ok(items)
    }

    pub fn instance<T: PyClass>(&self, index: usize) -> Result<Bound<'py, T>> {
        self.given(index)
            .and_then(|value| value.cast::<T>().ok())
            .cloned()
            .ok_or_else(|| self.mismatch())
    }

    fn checked<T: pyo3::PyTypeCheck>(&self, value: &Bound<'py, PyAny>) -> Result<Bound<'py, T>> {
        value.cast::<T>().cloned().map_err(|_| self.mismatch())
    }

    /// The error for a call that does not fit the signature.
    pub fn mismatch(&self) -> Failure {
        (self.describe)(self)
    }

    fn describe<F: Native>(&self) -> Failure {
        // SAFETY: Python keeps the arguments alive for the call, and passes the names of the
        // values as a tuple of str.
        let object = |value: &*mut ffi::PyObject| unsafe { Bound::ref_from_ptr(self.py, value) }.clone();
        let this = (!self.this.is_null()).then(|| object(&self.this));
        let names = (!self.values.is_empty()).then(|| object(&self.names));
        let names = names.iter().flat_map(|names| {
            // SAFETY: as above.
            unsafe { names.cast_unchecked::<PyTuple>() }.iter()
        });
        mismatch(
            &F::NAME.to_string_lossy(),
            &[F::SIGNATURE],
            this.into_iter().chain(self.given.iter().map(object)),
            names.zip(self.values.iter().map(object)),
        )
    }
}

/// The error for a call that fits none of a function's signatures.
pub fn mismatch<'py>(
    name: &str,
    signatures: &[impl AsRef<str>],
    given: impl Iterator<Item = Bound<'py, PyAny>>,
    named: impl Iterator<Item = (Bound<'py, PyAny>, Bound<'py, PyAny>)>,
) -> Failure {
    let mut message =
        format!("{name}(): incompatible function arguments. The following argument types are supported:\n");
    for (index, signature) in signatures.iter().enumerate() {
        let _ = writeln!(message, "    {}. {name}{}", index + 1, signature.as_ref());
    }
    let mut types: Vec<_> = given.map(|value| type_name(&value)).collect();
    let named: Vec<_> = named
        .map(|(name, value)| format!("{name}: {}", type_name(&value)))
        .collect();
    if !named.is_empty() {
        types.push(format!("kwargs = {{ {} }}", named.join(", ")));
    }
    let _ = write!(message, "\nInvoked with types: {}", types.join(", "));
    Failure::Python(PyTypeError::new_err(message))
}

/// The name of the value's type, with its module unless the type is built in.
pub fn type_name(value: &Bound<'_, PyAny>) -> String {
    let kind = value.get_type();
    let name = kind
        .name()
        .map_or_else(|_| "object".to_owned(), |name| name.to_string());
    // SAFETY: a live type object.
    let on_heap = unsafe { ffi::PyType_GetFlags(kind.as_type_ptr()) } & ffi::Py_TPFLAGS_HEAPTYPE != 0;
    match kind.module() {
        Ok(module) if on_heap => format!("{module}.{name}"),
        _ => name,
    }
}

/// A function as a method, whose first argument is the instance.
struct Method<F>(F);
/// A function of a module.
struct Free<F>(F);

impl<F: Native> MethodDef<trampoline::fastcall_cfunction_with_keywords::Func> for Method<F> {
    const METH: trampoline::fastcall_cfunction_with_keywords::Func = enter::<F, true>;
}
impl<F: Native> MethodDef<trampoline::fastcall_cfunction_with_keywords::Func> for Free<F> {
    const METH: trampoline::fastcall_cfunction_with_keywords::Func = enter::<F, false>;
}

/// # Safety
/// Called by Python under its calling convention `METH_FASTCALL | METH_KEYWORDS`.
unsafe fn enter<F: Native, const METHOD: bool>(
    py: Python<'_>,
    this: *mut ffi::PyObject,
    arguments: *const *mut ffi::PyObject,
    count: ffi::Py_ssize_t,
    names: *mut ffi::PyObject,
) -> PyResult<*mut ffi::PyObject> {
    let positional = count as usize;
    let named = if names.is_null() {
        0
    } else {
        // SAFETY: a tuple of the keyword names.
        unsafe { ffi::PyTuple_Size(names) as usize }
    };
    let all: &[*mut ffi::PyObject] = if positional + named == 0 {
        &[]
    } else {
        // SAFETY: the positional values and then the keyword values follow each other.
        unsafe { std::slice::from_raw_parts(arguments, positional + named) }
    };
    let (given, values) = all.split_at(positional);
    let mut call = Arguments {
        py,
        this: if METHOD { this } else { std::ptr::null_mut() },
        slots: [std::ptr::null_mut(); MAX_PARAMETERS],
        given,
        names,
        values,
        describe: |call| call.describe::<F>(),
    };
    let signature = F::signature();
    if !assign(&mut call, signature) {
        return Err(call.mismatch().into_python(py));
    }
    F::call(&call)
        .map(pyo3::Bound::into_ptr)
        .map_err(|failure| failure.into_python(py))
}

/// Puts each argument in the slot of its parameter; whether the call fits the signature.
fn assign(call: &mut Arguments<'_, '_>, signature: &Signature) -> bool {
    if !signature.variadic {
        if call.given.len() > signature.positional {
            return false;
        }
        call.slots[..call.given.len()].copy_from_slice(call.given);
    }
    for (index, value) in call.values.iter().enumerate() {
        // SAFETY: the tuple has one str per keyword value and outlives the call.
        let name = unsafe { ffi::PyTuple_GetItem(call.names, index as ffi::Py_ssize_t) };
        // SAFETY: as above.
        let name = unsafe { Bound::ref_from_ptr(call.py, &name) };
        let slot = signature.parameters.iter().position(|parameter| {
            // SAFETY: a str.
            unsafe { name.cast_unchecked::<PyString>() }
                .to_str()
                .is_ok_and(|name| name == parameter.name)
        });
        match slot {
            Some(slot) if call.slots[slot].is_null() => call.slots[slot] = *value,
            _ => return false,
        }
    }
    signature
        .parameters
        .iter()
        .zip(&call.slots)
        .all(|(parameter, value)| {
            if value.is_null() {
                !parameter.required
            } else {
                // SAFETY: always safe to call.
                parameter.accepts_none || *value != unsafe { ffi::Py_None() }
            }
        })
}

/// The definition Python reads for as long as the function lives: once per function, never freed.
fn definition<F: Native>(
    name: &'static CStr,
    function: ffi::PyCFunctionFastWithKeywords,
) -> *mut ffi::PyMethodDef {
    let shown = name.to_string_lossy();
    let mut doc = format!(
        "{shown}{}\n--\n\n{shown}{}",
        Signature::for_inspect(F::SIGNATURE),
        F::SIGNATURE
    );
    if !F::DOC.is_empty() {
        doc.push_str("\n\n");
        doc.push_str(F::DOC);
    }
    let doc = CString::new(doc).unwrap_or_default();
    Box::into_raw(Box::new(ffi::PyMethodDef {
        ml_name: name.as_ptr(),
        ml_meth: ffi::PyMethodDefPointer {
            PyCFunctionFastWithKeywords: function,
        },
        ml_flags: ffi::METH_FASTCALL | ffi::METH_KEYWORDS,
        ml_doc: doc.into_raw(),
    }))
}

/// The classes and modules the functions are put on.
pub trait Target<'py> {
    fn method<F: Native>(&self) -> PyResult<()>;
    fn property<F: Native>(&self) -> PyResult<()>;
}

impl<'py> Target<'py> for Bound<'py, pyo3::types::PyType> {
    fn method<F: Native>(&self) -> PyResult<()> {
        let definition = definition::<F>(F::NAME, trampoline::fastcall_cfunction_with_keywords::<Method<F>>);
        // SAFETY: a type object and a definition that is never freed.
        let method = unsafe {
            Bound::from_owned_ptr_or_err(self.py(), ffi::PyDescr_NewMethod(self.as_type_ptr(), definition))?
        };
        self.setattr(method.getattr("__name__")?.cast_into::<PyString>()?, method)
    }

    fn property<F: Native>(&self) -> PyResult<()> {
        // The getter has no name of its own, so neither has the property in Python's messages.
        let definition = definition::<F>(c"", trampoline::fastcall_cfunction_with_keywords::<Method<F>>);
        let py = self.py();
        // SAFETY: as above.
        let getter = unsafe {
            Bound::from_owned_ptr_or_err(py, ffi::PyDescr_NewMethod(self.as_type_ptr(), definition))?
        };
        let doc = (!F::DOC.is_empty()).then_some(F::DOC);
        let property =
            py.import("builtins")?
                .getattr("property")?
                .call1((getter, py.None(), py.None(), doc))?;
        self.setattr(PyString::from_bytes(py, F::NAME.to_bytes())?, property)
    }
}

/// A function of a module, not put on it.
pub fn builtin<'py, F: Native>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, PyAny>> {
    let definition = definition::<F>(F::NAME, trampoline::fastcall_cfunction_with_keywords::<Free<F>>);
    // SAFETY: a definition that is never freed, no instance, and the module's name.
    unsafe {
        Bound::from_owned_ptr_or_err(
            module.py(),
            ffi::PyCFunction_NewEx(definition, std::ptr::null_mut(), module.name()?.as_ptr()),
        )
    }
}

/// Puts a function on a module.
pub fn add<F: Native>(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.setattr(
        PyString::from_bytes(module.py(), F::NAME.to_bytes())?,
        builtin::<F>(module)?,
    )
}
