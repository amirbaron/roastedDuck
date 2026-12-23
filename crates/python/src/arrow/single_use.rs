//! pyarrow readers, which hand out their batches once however many streams they export.

use super::consumed_readers;
use crate::error::{Result, invalid_input};
use crate::python;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyString, PyTuple, PyType};

const CONSUMED: &str = "This RecordBatchReader has already been consumed and cannot be scanned again. A RecordBatchReader can be read only once; to scan its data more than once, read it into a table first, for example with read_all().";

fn is_single_use(object: &Bound<'_, PyAny>) -> Result<bool> {
    let py = object.py();
    if python::is_loaded(py, "pyarrow")?
        && let Some(class) = python::ARROW_RECORD_BATCH_READER.find(py)?
        && let Ok(class) = class.cast::<PyType>()
    {
        // The type itself is asked: `isinstance` trusts what `__class__` says.
        // SAFETY: both are types.
        return Ok(
            unsafe { ffi::PyType_IsSubtype(object.get_type().as_type_ptr(), class.as_type_ptr()) } != 0,
        );
    }
    Ok(derives_from_reader(&object.get_type()))
}

/// The fallback for a reader whose pyarrow left `sys.modules`: whether an ancestor is pyarrow's own
/// class. It walks the bases, not `__mro__`, which a metaclass can replace.
fn derives_from_reader(class: &Bound<'_, PyType>) -> bool {
    let mut pending = vec![class.clone()];
    let mut seen = Vec::new();
    while let Some(class) = pending.pop() {
        if seen.contains(&class.as_ptr()) {
            continue;
        }
        seen.push(class.as_ptr());
        if is_reader_class(&class) {
            return true;
        }
        // SAFETY: a borrowed reference or null for every type.
        let bases = unsafe {
            Bound::from_borrowed_ptr_or_opt(
                class.py(),
                ffi::PyType_GetSlot(class.as_type_ptr(), ffi::Py_tp_bases).cast(),
            )
        };
        if let Some(bases) = bases.and_then(|bases| bases.cast_into::<PyTuple>().ok()) {
            pending.extend(bases.iter().filter_map(|base| base.cast_into::<PyType>().ok()));
        }
    }
    false
}

/// A Python class can forge its names, so only a class of an extension module counts.
fn is_reader_class(class: &Bound<'_, PyType>) -> bool {
    // SAFETY: reads the flags of a type.
    if unsafe { ffi::PyType_GetFlags(class.as_type_ptr()) } & ffi::Py_TPFLAGS_HEAPTYPE != 0 {
        return false;
    }
    let is = |text: PyResult<Bound<'_, PyString>>, expected: &str| {
        text.is_ok_and(|text| text.to_string_lossy() == expected)
    };
    is(class.name(), "RecordBatchReader") && is(class.module(), "pyarrow.lib")
}

/// The record of a single-use reader as used up, taken back unless it is kept.
pub struct ConsumedMark<'py> {
    entry: Option<(Bound<'py, PyDict>, Bound<'py, PyAny>)>,
}

impl<'py> ConsumedMark<'py> {
    /// Fails for a reader that is used up; records nothing for an object that is no such reader.
    pub fn new(reader: &Bound<'py, PyAny>) -> Result<Self> {
        if !is_single_use(reader)? {
            return Ok(Self { entry: None });
        }
        let py = reader.py();
        let readers = consumed_readers(py);
        let key = (reader.as_ptr() as usize).into_pyobject(py)?.into_any();
        // The entry leaves with the reader, before its address can be another object's.
        let forget = py
            .import("functools")?
            .getattr("partial")?
            .call1((readers.getattr("pop")?, &key))?;
        // SAFETY: a new reference, or null with an exception set.
        let entry = unsafe {
            Bound::from_owned_ptr_or_err(py, ffi::PyWeakref_NewRef(reader.as_ptr(), forget.as_ptr()))
        }?;
        // One call tests and records at once.
        let recorded = readers.call_method1("setdefault", (&key, &entry))?;
        if !recorded.is(&entry) {
            return Err(invalid_input(CONSUMED));
        }
        Ok(Self {
            entry: Some((readers.clone(), key)),
        })
    }

    pub fn keep(mut self) {
        self.entry = None;
    }
}

impl Drop for ConsumedMark<'_> {
    fn drop(&mut self) {
        if let Some((readers, key)) = self.entry.take() {
            // Gone already when the reader is.
            let _ = readers.del_item(key);
        }
    }
}
