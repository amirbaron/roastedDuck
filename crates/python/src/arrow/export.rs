//! Results as pyarrow tables and readers, and as Arrow streams for any other consumer.

use crate::connection::check_signals;
use crate::engine::result::{Format, StatementResult};
use crate::error::{Failure, Result, invalid_input};
use crate::gil;
use crate::result::{ClientResult, unique_names};
use pyo3::exceptions::PyRuntimeError;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::PyList;
use roastedduck_arrow::ffi::{
    ArrowArray, ArrowArrayStream, ArrowArrayStreamWrapper, ArrowSchema, ArrowSchemaWrapper,
};
use roastedduck_common::{ByteString, Error};
use std::ffi::{CStr, CString, c_char, c_int};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

const CAPSULE_NAME: &CStr = c"arrow_array_stream";

const EINVAL: c_int = 22;
const EIO: c_int = 5;

/// A pyarrow schema, which takes the contents of `schema` over.
pub fn to_pyarrow_schema<'py>(py: Python<'py>, schema: &mut ArrowSchemaWrapper) -> Result<Bound<'py, PyAny>> {
    let class = py.import("pyarrow")?.getattr("lib")?.getattr("Schema")?;
    Ok(class.call_method1("_import_from_c", ((&raw mut schema.arrow_schema).addr(),))?)
}

/// Every remaining row as a pyarrow Table.
pub fn table<'py>(py: Python<'py>, result: &ClientResult, unique: bool) -> Result<Bound<'py, PyAny>> {
    let source = arrow_result(result)?;
    let mut names = result.names()?;
    if unique {
        names = unique_names(&names);
    }
    // DuckDB makes the schema in a transaction of the connection.
    py.detach(|| source.require_transaction())?;
    let schema = to_pyarrow_schema(py, &mut source.arrow_schema(&names)?)?;
    let arrays = py.detach(|| -> Result<Vec<_>> {
        let mut arrays = Vec::new();
        while let Some(array) = source.fetch_array(&check_signals)? {
            arrays.push(array);
        }
        Ok(arrays)
    })?;
    let library = py.import("pyarrow")?.getattr("lib")?;
    let import = library.getattr("RecordBatch")?.getattr("_import_from_c")?;
    let batches = PyList::empty(py);
    for mut array in arrays {
        batches.append(import.call1(((&raw mut array.arrow_array).addr(), &schema))?)?;
    }
    Ok(library
        .getattr("Table")?
        .call_method1("from_batches", (batches, schema))?)
}

fn arrow_result(result: &ClientResult) -> Result<Arc<StatementResult>> {
    let source = result
        .engine_result()
        .ok_or_else(|| invalid_input("There is no query result"))?;
    if source.format() == Format::Chunks {
        return Err(Error::internal("Arrow fetched from a result not submitted in the Arrow format").into());
    }
    Ok(source)
}

pub fn check_batch_size(rows: u64) -> Result<()> {
    if rows == 0 {
        return Err(Failure::Python(PyRuntimeError::new_err(
            "Approximate Batch Size of Record Batch MUST be higher than 0",
        )));
    }
    Ok(())
}

/// A pyarrow `RecordBatchReader` over the remaining rows.
pub fn reader<'py>(py: Python<'py>, result: &ClientResult) -> Result<Bound<'py, PyAny>> {
    arrow_result(result)?;
    let class = py
        .import("pyarrow")?
        .getattr("lib")?
        .getattr("RecordBatchReader")?;
    let mut stream = ArrowArrayStreamWrapper {
        arrow_array_stream: stream(result)?,
    };
    Ok(class.call_method1("_import_from_c", ((&raw mut stream.arrow_array_stream).addr(),))?)
}

/// An `arrow_array_stream` `PyCapsule` over the remaining rows.
pub fn capsule<'py>(py: Python<'py>, result: &ClientResult) -> Result<Bound<'py, PyAny>> {
    arrow_result(result)?;
    let stream = Box::into_raw(Box::new(stream(result)?));
    // SAFETY: a boxed stream, which the destructor frees, and a static name.
    let capsule = unsafe { ffi::PyCapsule_New(stream.cast(), CAPSULE_NAME.as_ptr(), Some(free_capsule)) };
    if capsule.is_null() {
        // SAFETY: made above, and no capsule owns it.
        drop(unsafe { release_boxed(stream) });
    }
    // SAFETY: a new reference, or null with an exception set.
    Ok(unsafe { Bound::from_owned_ptr_or_err(py, capsule)? })
}

unsafe extern "C" fn free_capsule(capsule: *mut ffi::PyObject) {
    // SAFETY: called once for a capsule made with this name.
    let stream = unsafe { ffi::PyCapsule_GetPointer(capsule, CAPSULE_NAME.as_ptr()) };
    if !stream.is_null() {
        // SAFETY: the capsule owned the box.
        drop(unsafe { release_boxed(stream.cast()) });
    }
}

/// # Safety
/// `stream` must be a box nothing else owns. A consumer may have moved the contents out.
unsafe fn release_boxed(stream: *mut ArrowArrayStream) -> ArrowArrayStreamWrapper {
    ArrowArrayStreamWrapper {
        // SAFETY: guaranteed by the caller.
        arrow_array_stream: *unsafe { Box::from_raw(stream) },
    }
}

/// What a stream reads: the result, which it owns, under the names Python was given.
struct StreamState {
    result: Arc<StatementResult>,
    names: Vec<ByteString>,
    last_error: CString,
}

/// The rows of the result as an Arrow stream, which owns the result from then on.
fn stream(result: &ClientResult) -> Result<ArrowArrayStream> {
    let names = result.names()?;
    if result.renames() {
        gil::without(|| result.open()?.require_transaction())?;
    }
    let state = StreamState {
        result: result.release_engine_result()?,
        names,
        last_error: CString::default(),
    };
    Ok(ArrowArrayStream {
        get_schema: Some(get_schema),
        get_next: Some(get_next),
        get_last_error: Some(get_last_error),
        release: Some(release),
        private_data: Box::into_raw(Box::new(state)).cast(),
    })
}

/// Runs one callback of a stream without the GIL: it may wait for a task of the query that needs
/// Python, and the consumer calls with or without the GIL. Failures and panics become the return
/// code and the stream's last error.
///
/// # Safety
/// `stream` must be a stream made here that its consumer uses from one thread at a time.
unsafe fn callback(
    stream: *mut ArrowArrayStream,
    work: impl FnOnce(&StreamState) -> Result<()> + Send,
) -> c_int {
    // SAFETY: guaranteed by the caller.
    let Some(state) = (unsafe { (*stream).private_data.cast::<StreamState>().as_mut() }) else {
        return EINVAL;
    };
    let outcome = catch_unwind(AssertUnwindSafe(|| gil::without(|| work(state))));
    let message = match outcome {
        Ok(Ok(())) => return 0,
        Ok(Err(Failure::Engine(error))) => error.to_string(),
        Ok(Err(Failure::Python(error))) => error.to_string(),
        Err(_) => "arrow stream: an internal error occurred".to_owned(),
    };
    state.last_error = CString::new(message.replace('\0', "\\0")).unwrap_or_default();
    EIO
}

unsafe extern "C" fn get_schema(stream: *mut ArrowArrayStream, out: *mut ArrowSchema) -> c_int {
    let out = out.expose_provenance();
    // SAFETY: the consumer follows the C stream interface.
    unsafe {
        callback(stream, |state| {
            let mut schema = state.result.arrow_schema(&state.names)?;
            let schema = std::mem::replace(&mut schema.arrow_schema, ArrowSchema::empty());
            std::ptr::with_exposed_provenance_mut::<ArrowSchema>(out).write(schema);
            Ok(())
        })
    }
}

unsafe extern "C" fn get_next(stream: *mut ArrowArrayStream, out: *mut ArrowArray) -> c_int {
    let out = out.expose_provenance();
    // SAFETY: the consumer follows the C stream interface.
    unsafe {
        callback(stream, |state| {
            // The consumer drives the stream and owns interruption, so no signal is checked here.
            let array = state.result.fetch_array(&|| Ok(()))?;
            // A released array says that the stream ended.
            let array = array.map_or_else(ArrowArray::empty, |mut array| {
                std::mem::replace(&mut array.arrow_array, ArrowArray::empty())
            });
            std::ptr::with_exposed_provenance_mut::<ArrowArray>(out).write(array);
            Ok(())
        })
    }
}

unsafe extern "C" fn get_last_error(stream: *mut ArrowArrayStream) -> *const c_char {
    // SAFETY: the consumer follows the C stream interface.
    match unsafe { (*stream).private_data.cast::<StreamState>().as_ref() } {
        Some(state) if !state.last_error.is_empty() => state.last_error.as_ptr(),
        Some(_) => std::ptr::null(),
        None => c"arrow stream was released".as_ptr(),
    }
}

unsafe extern "C" fn release(stream: *mut ArrowArrayStream) {
    // SAFETY: the consumer releases a live stream once.
    let state = unsafe {
        (*stream).release = None;
        std::mem::replace(&mut (*stream).private_data, std::ptr::null_mut()).cast::<StreamState>()
    };
    if !state.is_null() {
        // SAFETY: made by `stream`, and only here freed.
        let state = unsafe { Box::from_raw(state) };
        state.result.close();
    }
}
