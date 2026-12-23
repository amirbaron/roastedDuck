//! The memory of NumPy arrays.

use crate::error::Result;
use pyo3::ffi;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::PyDict;

/// The start of every `ndarray`, which NumPy keeps as part of its C interface.
#[repr(C)]
struct Head {
    object: ffi::PyObject,
    data: *mut u8,
}

/// The address of the first item of an array. Reading the field costs nothing, where every
/// attribute that tells it builds an object.
///
/// # Safety
/// The object must be an `ndarray`.
pub unsafe fn data_of(array: &Bound<'_, PyAny>) -> *mut u8 {
    // SAFETY: guaranteed by the caller.
    unsafe { (*array.as_ptr().cast::<Head>()).data }
}

/// An array this module allocated and fills: of one dimension, contiguous, and not seen by
/// anything else until it is handed over.
pub struct NewArray<'py> {
    object: Bound<'py, PyAny>,
    data: *mut u8,
    length: usize,
}

impl<'py> NewArray<'py> {
    /// `empty` is `numpy.empty`.
    pub fn new(empty: &Bound<'py, PyAny>, length: usize, dtype: &Bound<'py, PyAny>) -> Result<Self> {
        let object = empty.call1((length, dtype))?;
        // SAFETY: what `numpy.empty` returns.
        let data = unsafe { data_of(&object) };
        Ok(Self { object, data, length })
    }

    pub fn length(&self) -> usize {
        self.length
    }

    pub fn resize(&mut self, length: usize) -> Result<()> {
        if length == self.length {
            return Ok(());
        }
        let py = self.object.py();
        let options = PyDict::new(py);
        options.set_item(intern!(py, "refcheck"), false)?;
        self.object
            .call_method(intern!(py, "resize"), (length,), Some(&options))?;
        // SAFETY: still the array, whose memory moved.
        self.data = unsafe { data_of(&self.object) };
        self.length = length;
        Ok(())
    }

    /// The items `start..start + count`, for an array whose items are `T`.
    ///
    /// # Safety
    /// `T` must be the type of the items.
    pub unsafe fn items<T>(&mut self, start: usize, count: usize) -> &mut [std::mem::MaybeUninit<T>] {
        assert!(start + count <= self.length, "an array is too short for its rows");
        debug_assert!(self.data.cast::<T>().is_aligned());
        // SAFETY: within the array, which nothing else reads or writes.
        unsafe {
            std::slice::from_raw_parts_mut(self.data.cast::<std::mem::MaybeUninit<T>>().add(start), count)
        }
    }

    /// Stores an object in an array of dtype `object`.
    ///
    /// # Safety
    /// The dtype must be `object`.
    pub unsafe fn store(&mut self, index: usize, value: Bound<'py, PyAny>) {
        assert!(index < self.length, "an array is too short for its rows");
        // SAFETY: a slot of the array holds a reference it owns, or null, and NumPy aligns its slots.
        #[allow(clippy::cast_ptr_alignment, reason = "the array's own objects")]
        unsafe {
            let slot = self.data.cast::<*mut ffi::PyObject>().add(index);
            let replaced = std::ptr::replace(slot, value.into_ptr());
            ffi::Py_XDECREF(replaced);
        }
    }

    pub fn into_object(self) -> Bound<'py, PyAny> {
        self.object
    }
}
