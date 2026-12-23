//! The items of one-dimensional NumPy arrays, read without the GIL.

use super::column::{make_null, missing_rows};
use crate::error::Result;
use crate::numpy::array::data_of;
use crate::python::NUMPY;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use roastedduck_types::ValidityMask;

/// An array whose items lie a fixed number of whole, aligned items apart.
#[derive(Debug)]
pub struct Items {
    /// Keeps the memory.
    _array: Py<PyAny>,
    data: *const u8,
    /// How many items lie between one row and the next, at least one.
    stride: usize,
}

// SAFETY: the memory belongs to the array, which this keeps, and is only read. Python code that
// writes to it meanwhile races with the scan, as it does with NumPy's own loops.
unsafe impl Send for Items {}
// SAFETY: as above.
unsafe impl Sync for Items {}

impl Items {
    pub fn of(array: Bound<'_, PyAny>) -> Result<Self> {
        let width: isize = array.getattr("dtype")?.getattr("itemsize")?.extract()?;
        let stride_of = |array: &Bound<'_, PyAny>| -> Result<isize> {
            Ok(array.getattr("strides")?.get_item(0)?.extract()?)
        };
        let stride = stride_of(&array)?;
        // The scan steps forward through whole aligned items, which a reversed view or a packed
        // field of a structured array lacks.
        let steps = width > 0 && stride >= 0 && stride % width == 0;
        let array = if steps && array.getattr("flags")?.getattr("aligned")?.is_truthy()? {
            array
        } else {
            let options = PyDict::new(array.py());
            options.set_item("requirements", "CA")?;
            NUMPY
                .get(array.py())?
                .call_method("require", (&array,), Some(&options))?
        };
        let stride = stride_of(&array)?;
        Ok(Self {
            // SAFETY: the callers checked that it is an array.
            data: unsafe { data_of(&array) },
            // NumPy calls an array of one item contiguous whatever its stride.
            stride: if stride < 0 {
                1
            } else {
                (stride / width.max(1)) as usize
            },
            _array: array.unbind(),
        })
    }

    /// # Safety
    /// `T` must be the type of the items, and the array must have the row.
    #[inline]
    pub unsafe fn get<T: Copy>(&self, row: usize) -> T {
        // SAFETY: guaranteed by the caller; the items are aligned.
        unsafe { self.data.cast::<T>().add(self.stride * row).read() }
    }

    /// Copies the rows from `start` on.
    ///
    /// # Safety
    /// `T` must be the type of the items, and the array must have the rows.
    pub unsafe fn copy_to<T: Copy>(&self, start: usize, target: &mut [T]) {
        if self.stride == 1 {
            // SAFETY: guaranteed by the caller.
            unsafe {
                let source = self.data.cast::<T>().add(start);
                source.copy_to_nonoverlapping(target.as_mut_ptr(), target.len());
            }
            return;
        }
        for (row, slot) in target.iter_mut().enumerate() {
            // SAFETY: guaranteed by the caller.
            *slot = unsafe { self.get(start + row) };
        }
    }

    /// The object of a row; None for an empty slot, which only a masked row has.
    ///
    /// # Safety
    /// The items must be objects, and the array must have the row.
    pub unsafe fn object<'py>(&self, py: Python<'py>, row: usize) -> Option<Bound<'py, PyAny>> {
        // SAFETY: guaranteed by the caller.
        unsafe { Bound::from_borrowed_ptr_or_opt(py, self.get::<*mut ffi::PyObject>(row)) }
    }
}

/// Which rows of a column are missing whatever their item says.
#[derive(Debug)]
pub struct Mask(Items);

impl Mask {
    /// Takes the array of a mask, which need not hold plain bools.
    pub fn array_of<'py>(mask: &Bound<'py, PyAny>) -> Result<Bound<'py, PyAny>> {
        let options = PyDict::new(mask.py());
        options.set_item("dtype", "bool")?;
        Ok(NUMPY
            .get(mask.py())?
            .call_method("ascontiguousarray", (mask,), Some(&options))?)
    }

    /// `array` is what [`Self::array_of`] gave.
    pub fn new(array: Bound<'_, PyAny>) -> Result<Self> {
        Items::of(array).map(Self)
    }

    /// # Safety
    /// The column must have the row.
    #[inline]
    pub unsafe fn is_masked(&self, row: usize) -> bool {
        // A byte, because NumPy takes any other than zero for true.
        // SAFETY: guaranteed by the caller.
        unsafe { self.0.get::<u8>(row) != 0 }
    }

    /// Makes the masked ones of the rows from `start` on NULL.
    ///
    /// # Safety
    /// The column must have the rows.
    pub unsafe fn apply(&self, start: usize, count: usize, validity: &mut ValidityMask) {
        // SAFETY: guaranteed by the caller; the array is contiguous.
        let bytes = unsafe { std::slice::from_raw_parts(self.0.data.add(start), count) };
        make_null(validity, count, missing_rows(bytes, |byte| *byte != 0));
    }
}
