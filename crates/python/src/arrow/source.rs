//! A source of Arrow data from `duckdb._sources`: its schema, its streams and what errors call it.

use super::source_call::{ReleaseRoute, SourceCall, route_release};
use crate::error::{Result, explained, invalid_input};
use crate::python;
use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyCapsule, PyList, PyTuple};
use roastedduck_arrow::ffi::{
    ArrowArray, ArrowArrayStream, ArrowArrayWrapper, ArrowSchema, ArrowSchemaWrapper,
};
use roastedduck_arrow::{ArrowTableSchema, populate_arrow_table_schema};
use roastedduck_common::Error;
use std::ffi::{CStr, c_int, c_void};
use std::sync::{Arc, Mutex, PoisonError};

const STREAM_CAPSULE: &CStr = c"arrow_array_stream";
const SCHEMA_CAPSULE: &CStr = c"arrow_schema";
const ARRAY_CAPSULE: &CStr = c"arrow_array";

/// How a source reached the scan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceKind {
    /// `from_arrow`, without a name.
    Nameless,
    /// `register()`, under its view's name.
    Registered,
    /// The replacement scan, under the name of the Python variable.
    Variable,
}

/// The source of one scan. It reaches the scan through the bind input, so no SQL text can name it.
pub struct ArrowSource {
    pub object: Py<PyAny>,
    /// The name the source was registered or found under, or empty.
    name: String,
    kind: SourceKind,
    /// The schema of a source that says its schema is stable.
    schema: Mutex<Option<Arc<SourceSchema>>>,
}

/// The schema of a source as one of a batch.
pub struct SourceSchema {
    pub schema: ArrowSchemaWrapper,
    /// Whether the source has plain values, which are read as a batch of one column.
    pub wrapped: bool,
}

/// What a source answered a request for its data with.
pub struct Exported<'py> {
    pub data: ExportedData<'py>,
    /// Whether it has the requested columns only.
    pub projected: bool,
}

pub enum ExportedData<'py> {
    Stream(Bound<'py, PyAny>),
    Array {
        schema: Bound<'py, PyAny>,
        array: Bound<'py, PyAny>,
    },
}

impl ArrowSource {
    pub fn new(object: Py<PyAny>, name: &str, kind: SourceKind) -> Self {
        Self {
            object,
            name: name.to_owned(),
            kind,
            schema: Mutex::new(None),
        }
    }

    /// What errors call it; `noun` is "object", "source" or "stream".
    pub fn subject(&self, noun: &str) -> String {
        subject(&self.name, self.kind, noun)
    }

    /// What errors call an object before it is a source.
    pub fn describe(name: &str, kind: SourceKind) -> String {
        subject(name, kind, "object")
    }

    /// Asks for the data of `columns`, or of all, without the rows that fail a filter the source
    /// accepted.
    pub fn export<'py>(
        &self,
        py: Python<'py>,
        columns: Option<&[u64]>,
        predicates: impl Iterator<Item = Bound<'py, PyAny>>,
    ) -> Result<Exported<'py>> {
        let columns = columns.map(|columns| PyList::new(py, columns)).transpose()?;
        let predicates = PyTuple::new(py, predicates.collect::<Vec<_>>())?;
        let answer = self
            .object
            .bind(py)
            .call_method1("stream", (columns, predicates))?;
        let pair = answer
            .cast::<PyTuple>()
            .ok()
            .filter(|pair| pair.len() == 2)
            .and_then(|pair| {
                Some((
                    pair.get_item(0).ok()?,
                    pair.get_item(1).ok()?.cast_into::<PyBool>().ok()?,
                ))
            });
        let Some((data, projected)) = pair else {
            return Err(invalid_input(format!(
                "{} answered stream() with something other than a (data, projected) pair",
                self.subject("source")
            )));
        };
        let array = data.cast::<PyTuple>().ok().filter(|pair| pair.len() == 2);
        let data = match array {
            Some(pair) => ExportedData::Array {
                schema: pair.get_item(0)?,
                array: pair.get_item(1)?,
            },
            None => ExportedData::Stream(data),
        };
        Ok(Exported {
            data,
            projected: projected.is_true(),
        })
    }

    /// The schema, read without using up a stream: from a hook of the source, asked once if it says
    /// that its schema is stable, or from a stream that is only borrowed.
    pub fn schema(&self, py: Python<'_>, started_during_exit: bool) -> Result<Arc<SourceSchema>> {
        let kept = self.schema.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(schema) = kept {
            return Ok(schema);
        }
        let what = || format!("reading the schema of {} failed", self.subject("object"));
        explained(py, what, || self.read_schema(py, started_during_exit))
    }

    fn read_schema(&self, py: Python<'_>, started_during_exit: bool) -> Result<Arc<SourceSchema>> {
        let source = self.object.bind(py);
        let subject = self.subject("object");
        let mut from_hook = true;
        // Asked only of a source without the hook: a lazy frame plans its query for it.
        let exporter = || {
            let underlying = source.getattr_opt("obj")?.filter(|object| !object.is_none());
            let schema = underlying
                .map(|object| object.getattr_opt("schema"))
                .transpose()?
                .flatten();
            schema
                .map(|schema| schema.getattr_opt("_export_to_c"))
                .transpose()
        };
        let mut schema = ArrowSchemaWrapper::default();
        if python::has_attribute(source, "__arrow_c_schema__")? {
            let capsule = source.call_method0("__arrow_c_schema__")?;
            schema.arrow_schema = take_schema(&capsule, &subject)?;
        } else if let Some(export) = exporter()?.flatten() {
            export.call1(((&raw mut schema.arrow_schema).addr(),))?;
        } else {
            from_hook = false;
            match self.export(py, None, std::iter::empty())?.data {
                // The array capsule is dropped unread, which releases it.
                ExportedData::Array { schema: capsule, .. } => {
                    schema.arrow_schema = take_schema(&capsule, &subject)?;
                }
                // Only borrowed: a stream the source keeps is still there for the scan.
                ExportedData::Stream(capsule) => {
                    // SAFETY: the capsule of this name holds a stream.
                    let stream = unsafe { &mut *held_stream(&capsule, &subject)? };
                    schema = self.stream_schema(stream)?;
                }
            }
        }
        if schema.arrow_schema.release.is_none() {
            return Err(invalid_input(format!(
                "reading the schema of {subject} failed: it gave a released schema"
            )));
        }
        let route = ReleaseRoute {
            under_gil: true,
            started_during_exit,
        };
        route_release(&mut schema.arrow_schema, route);
        let wrapped = wrap_schema(&mut schema.arrow_schema);
        let result = Arc::new(SourceSchema { schema, wrapped });
        if from_hook
            && source
                .getattr_opt("schema_is_stable")?
                .is_some_and(|stable| is_true(&stable))
        {
            *self.schema.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&result));
        }
        Ok(result)
    }

    /// The schema a stream gives.
    pub fn stream_schema(&self, stream: &mut ArrowArrayStream) -> Result<ArrowSchemaWrapper> {
        let mut schema = ArrowSchemaWrapper::default();
        let get_schema = stream
            .get_schema
            .ok_or_else(|| invalid_input(format!("{} has no get_schema callback", self.subject("stream"))))?;
        // SAFETY: a live stream, used by this thread only while the GIL is held.
        let code = unsafe { get_schema(stream, &raw mut schema.arrow_schema) };
        if code != 0 {
            schema.arrow_schema.release = None;
            return Err(invalid_input(format!(
                "reading the schema of {} failed: {}",
                self.subject("stream"),
                stream_error(stream, code)
            )));
        }
        Ok(schema)
    }

    /// The number of rows, if the source knows it.
    pub fn rows(&self, py: Python<'_>) -> Result<Option<u64>> {
        let what = || format!("counting the rows of {} failed", self.subject("object"));
        explained(py, what, || {
            let rows = self.object.bind(py).call_method0("rows")?;
            if rows.is_instance_of::<PyBool>() || !rows.is_instance_of::<pyo3::types::PyInt>() {
                return Ok(None);
            }
            Ok(rows.extract().ok())
        })
    }

    /// Whether the source asked for the GIL around its stream's callbacks. A producer that runs
    /// Python takes it itself; holding it across a pull deadlocks a producer whose own threads need
    /// Python, such as a reader of a Python file.
    pub fn pulls_under_gil(&self, py: Python<'_>) -> Result<bool> {
        Ok(self
            .object
            .bind(py)
            .getattr_opt("pull_under_gil")?
            .is_some_and(|value| is_true(&value)))
    }
}

fn subject(name: &str, kind: SourceKind, noun: &str) -> String {
    match kind {
        SourceKind::Nameless => "the Arrow source".to_owned(),
        _ if name.is_empty() => "the Arrow source".to_owned(),
        SourceKind::Variable if noun == "stream" => format!("the stream of the Python object '{name}'"),
        SourceKind::Variable => format!("the Python object '{name}'"),
        SourceKind::Registered => format!("the {noun} registered as '{name}'"),
    }
}

fn is_true(value: &Bound<'_, PyAny>) -> bool {
    value.is(&*PyBool::new(value.py(), true))
}

fn stream_error(stream: &mut ArrowArrayStream, code: c_int) -> String {
    // SAFETY: the stream is live; the text is valid until the next call.
    let text = stream.get_last_error.and_then(|get| unsafe {
        let text = get(stream);
        (!text.is_null()).then(|| CStr::from_ptr(text).to_string_lossy().into_owned())
    });
    text.filter(|text| !text.is_empty())
        .unwrap_or_else(|| format!("no error message (error code {code})"))
}

/// What a capsule called `kind` holds.
fn capsule_pointer(capsule: &Bound<'_, PyAny>, kind: &CStr, subject: &str) -> Result<*mut c_void> {
    let py = capsule.py();
    // SAFETY: both take any object; the error they may set is cleared.
    let pointer = unsafe {
        if ffi::PyCapsule_IsValid(capsule.as_ptr(), kind.as_ptr()) == 0 {
            std::ptr::null_mut()
        } else {
            ffi::PyCapsule_GetPointer(capsule.as_ptr(), kind.as_ptr())
        }
    };
    if !pointer.is_null() {
        return Ok(pointer);
    }
    drop(PyErr::take(py));
    let found = if capsule.is_instance_of::<PyCapsule>() {
        // SAFETY: a capsule; its name is a C string or null.
        let name = unsafe { ffi::PyCapsule_GetName(capsule.as_ptr()) };
        if name.is_null() {
            "an unnamed capsule".to_owned()
        } else {
            // SAFETY: as above.
            format!(
                "a '{}' capsule",
                unsafe { CStr::from_ptr(name) }.to_string_lossy()
            )
        }
    } else {
        "something else".to_owned()
    };
    Err(invalid_input(format!(
        "{subject} did not export an '{}' capsule but {found}",
        kind.to_string_lossy()
    )))
}

fn released(kind: &CStr, subject: &str) -> crate::error::Failure {
    invalid_input(format!(
        "the '{}' capsule of {subject} is released already",
        kind.to_string_lossy()
    ))
}

/// The schema a capsule holds, moved out of it.
pub fn take_schema(capsule: &Bound<'_, PyAny>, subject: &str) -> Result<ArrowSchema> {
    let held = capsule_pointer(capsule, SCHEMA_CAPSULE, subject)?.cast::<ArrowSchema>();
    // SAFETY: the capsule of this name holds a schema.
    let held = unsafe { &mut *held };
    if held.release.is_none() {
        return Err(released(SCHEMA_CAPSULE, subject));
    }
    Ok(std::mem::replace(held, ArrowSchema::empty()))
}

/// The array a capsule holds, moved out of it.
pub fn take_array(capsule: &Bound<'_, PyAny>, subject: &str) -> Result<ArrowArrayWrapper> {
    let held = capsule_pointer(capsule, ARRAY_CAPSULE, subject)?.cast::<ArrowArray>();
    // SAFETY: the capsule of this name holds an array.
    let held = unsafe { &mut *held };
    if held.release.is_none() {
        return Err(released(ARRAY_CAPSULE, subject));
    }
    Ok(ArrowArrayWrapper {
        arrow_array: std::mem::replace(held, ArrowArray::empty()),
    })
}

/// The stream a capsule holds, still in it.
pub fn held_stream(capsule: &Bound<'_, PyAny>, subject: &str) -> Result<*mut ArrowArrayStream> {
    let held = capsule_pointer(capsule, STREAM_CAPSULE, subject)?.cast::<ArrowArrayStream>();
    // SAFETY: the capsule of this name holds a stream.
    if unsafe { &*held }.release.is_none() {
        return Err(invalid_input(
            "This ArrowArrayStream has already been consumed and cannot be scanned again.",
        ));
    }
    Ok(held)
}

/// Refuses a bare capsule that holds no stream, or one that was read.
pub fn check_stream_capsule(capsule: &Bound<'_, PyCapsule>) -> Result<()> {
    let name = capsule
        .name()?
        .map(|name| unsafe { name.as_cstr() }.to_string_lossy().into_owned());
    if name.as_deref() != STREAM_CAPSULE.to_str().ok() {
        return Err(invalid_input(format!(
            "Expected a 'arrow_array_stream' PyCapsule, got: {}",
            name.unwrap_or_default()
        )));
    }
    held_stream(capsule.as_any(), "")
        .map(drop)
        .map_err(|_| invalid_input("The ArrowArrayStream was already released"))
}

/// A stream taken from a source.
pub struct SourceStream {
    stream: ArrowArrayStream,
    route: ReleaseRoute,
}

// SAFETY: used by one thread at a time, which is all the interface asks of a consumer.
unsafe impl Send for SourceStream {}

impl SourceStream {
    pub fn take(capsule: &Bound<'_, PyAny>, subject: &str, route: ReleaseRoute) -> Result<Self> {
        // SAFETY: the capsule of this name holds a stream.
        let held = unsafe { &mut *held_stream(capsule, subject)? };
        Ok(Self {
            stream: std::mem::replace(held, ArrowArrayStream::empty()),
            route,
        })
    }

    /// The next array, or `None` at the end; the inner error is the stream's. The array stays where
    /// the producer wrote it.
    pub fn next(&mut self) -> Result<Option<Arc<ArrowArrayWrapper>>, String> {
        let mut owned = Arc::new(ArrowArrayWrapper::default());
        let Some(array) = Arc::get_mut(&mut owned) else {
            return Ok(None);
        };
        let Some(get_next) = self.stream.get_next else {
            return Err("the stream has no get_next callback".to_owned());
        };
        // SAFETY: a live stream used by one thread at a time.
        let code = unsafe { get_next(&raw mut self.stream, &raw mut array.arrow_array) };
        if code != 0 {
            array.arrow_array.release = None;
            return Err(stream_error(&mut self.stream, code));
        }
        if array.arrow_array.release.is_none() {
            return Ok(None);
        }
        route_release(&mut array.arrow_array, self.route);
        Ok(Some(owned))
    }

    /// The schema of the arrays; the inner error is the stream's.
    pub fn schema(&mut self) -> Result<ArrowSchemaWrapper, String> {
        let mut schema = ArrowSchemaWrapper::default();
        let Some(get_schema) = self.stream.get_schema else {
            return Err("the stream has no get_schema callback".to_owned());
        };
        // SAFETY: a live stream used by one thread at a time.
        let code = unsafe { get_schema(&raw mut self.stream, &raw mut schema.arrow_schema) };
        if code != 0 {
            schema.arrow_schema.release = None;
            return Err(stream_error(&mut self.stream, code));
        }
        Ok(schema)
    }

    pub fn begin_call(&self) -> Option<SourceCall> {
        SourceCall::begin(self.route.started_during_exit)
    }

    pub fn pulls_under_gil(&self) -> bool {
        self.route.under_gil
    }
}

impl Drop for SourceStream {
    fn drop(&mut self) {
        if let Some(release) = self.stream.release {
            let stream = &raw mut self.stream;
            // SAFETY: owned by this value and released once.
            self.route.run(|| unsafe { release(stream) });
        }
    }
}

/// A child in a batch made around it.
struct Wrapping<T> {
    child: T,
    /// Points at `child`, as the interface wants an array of pointers.
    children: [*mut T; 1],
}

fn wrap<T>(child: T) -> *mut Wrapping<T> {
    let wrapping = Box::into_raw(Box::new(Wrapping {
        child,
        children: [std::ptr::null_mut()],
    }));
    // SAFETY: just allocated.
    unsafe { (*wrapping).children[0] = &raw mut (*wrapping).child };
    wrapping
}

/// Turns the schema of plain values into that of a batch of one column; false if it is a batch.
pub fn wrap_schema(schema: &mut ArrowSchema) -> bool {
    unsafe extern "C" fn release(schema: *mut ArrowSchema) {
        // SAFETY: called once by the owner of the schema made below.
        unsafe {
            drop(Box::from_raw(
                (*schema).private_data.cast::<Wrapping<OwnedSchema>>(),
            ));
            (*schema).release = None;
        }
    }
    /// The child, whose release goes with it.
    #[repr(transparent)]
    struct OwnedSchema(ArrowSchemaWrapper);
    const { assert!(size_of::<OwnedSchema>() == size_of::<ArrowSchema>()) };

    // SAFETY: a live schema has a format.
    if unsafe { schema.format_str() } == "+s" {
        return false;
    }
    let child = std::mem::replace(schema, ArrowSchema::empty());
    let wrapping = wrap(OwnedSchema(ArrowSchemaWrapper { arrow_schema: child }));
    schema.format = c"+s".as_ptr();
    schema.name = c"".as_ptr();
    schema.n_children = 1;
    // SAFETY: just allocated; the wrapper only holds the schema.
    schema.children = unsafe { (&raw mut (*wrapping).children) }.cast();
    schema.release = Some(release);
    schema.private_data = wrapping.cast();
    true
}

/// Turns an array of plain values into a batch of one column. The array stays where the
/// producer wrote it.
pub fn wrap_array(array: Arc<ArrowArrayWrapper>) -> ArrowArrayWrapper {
    struct Wrapped {
        _values: Arc<ArrowArrayWrapper>,
        /// Points at the values, as the interface wants an array of pointers.
        children: [*const ArrowArray; 1],
    }
    /// A batch without a validity bitmap still declares the buffer.
    struct NoBuffers([*const c_void; 1]);
    // SAFETY: never written.
    unsafe impl Sync for NoBuffers {}
    static NO_BUFFERS: NoBuffers = NoBuffers([std::ptr::null()]);

    unsafe extern "C" fn release(array: *mut ArrowArray) {
        // SAFETY: called once by the owner of the array made below.
        unsafe {
            drop(Box::from_raw((*array).private_data.cast::<Wrapped>()));
            (*array).release = None;
        }
    }

    let length = array.arrow_array.length;
    let wrapped = Box::into_raw(Box::new(Wrapped {
        children: [&raw const array.arrow_array],
        _values: array,
    }));
    let mut batch = ArrowArray::empty();
    batch.length = length;
    batch.n_buffers = 1;
    batch.buffers = NO_BUFFERS.0.as_ptr().cast_mut();
    batch.n_children = 1;
    // SAFETY: just allocated; the consumer of a batch does not change its children.
    batch.children = unsafe { (&raw mut (*wrapped).children) }.cast();
    batch.release = Some(release);
    batch.private_data = wrapped.cast();
    ArrowArrayWrapper { arrow_array: batch }
}

/// The Arrow names of a batch's columns; a missing one is empty.
///
/// # Safety
/// `schema` must follow the C data interface.
pub unsafe fn column_names(schema: &ArrowSchema) -> Vec<roastedduck_common::ByteString> {
    // SAFETY: guaranteed by the caller.
    unsafe { schema.child_schemas().map(|child| child.name_string()).collect() }
}

/// The columns of a batch schema as the engine reads them.
pub fn resolve(schema: &ArrowSchema) -> Result<ArrowTableSchema, Error> {
    let mut table = ArrowTableSchema::default();
    // SAFETY: a batch schema of a producer that follows the C data interface.
    unsafe { populate_arrow_table_schema(&mut table, schema) }?;
    Ok(table)
}
