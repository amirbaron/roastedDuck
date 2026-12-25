//! An fsspec file system as a file system of the engine.

use crate::engine::connection::ConnectionState;
use crate::error::{Failure, Result};
use crate::gil;
use crate::python::{self, text};
use pyo3::exceptions::PyNotImplementedError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict};
use roastedduck_common::{ByteString, Error, ErrorKind};
use roastedduck_function::file_system;
use roastedduck_function::registered_files::{FileHandle, FileSystem, OpenFlags};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub struct PythonFileSystem {
    name: String,
    protocols: Vec<String>,
    object: Arc<Py<PyAny>>,
}

struct PythonFile {
    /// Reads and writes move the position of the object, so one thread uses it at a time.
    object: Mutex<Py<PyAny>>,
    file_system: Arc<Py<PyAny>>,
    file_system_name: String,
    path: ByteString,
    opened_during_exit: bool,
    closed: AtomicBool,
}

impl PythonFileSystem {
    pub fn new(protocols: Vec<String>, object: Py<PyAny>) -> Self {
        Self {
            name: protocols.first().cloned().unwrap_or_default(),
            protocols,
            object: Arc::new(object),
        }
    }

    /// Runs Python code for the statement this thread works on.
    fn enter<T>(
        &self,
        work: impl for<'py> FnOnce(&Bound<'py, PyAny>, bool) -> Result<T>,
    ) -> roastedduck_common::Result<T> {
        let state = file_system::opener().map(|client| ConnectionState::of(&client));
        gil::enter_continuing(state.as_deref(), false, |py, during_exit| {
            work(self.object.bind(py), during_exit)
        })
    }

    fn ask(&self, method: &str, path: &[u8]) -> roastedduck_common::Result<bool> {
        self.enter(|object, _| {
            Ok(object
                .call_method1(method, (text(object.py(), path)?,))?
                .extract()?)
        })
    }

    fn run(&self, method: &str, path: &[u8]) -> roastedduck_common::Result<()> {
        self.enter(|object, _| {
            object.call_method1(method, (text(object.py(), path)?,))?;
            Ok(())
        })
    }
}

/// fsspec writes a Windows path as `file://C:/...`, with the drive where a URI has its host, and
/// the engine reads only the standard `file:///C:/...`.
fn with_drive_as_path(mut uri: String) -> String {
    let bytes = uri.as_bytes();
    if uri.starts_with("file://") && bytes.len() >= 9 && bytes[7].is_ascii_alphabetic() && bytes[8] == b':' {
        uri.insert(7, '/');
    }
    uri
}

impl FileSystem for PythonFileSystem {
    fn name(&self) -> &str {
        &self.name
    }

    fn handles(&self, path: &[u8]) -> bool {
        self.protocols.iter().any(|protocol| {
            path.strip_prefix(protocol.as_bytes())
                .is_some_and(|rest| rest.starts_with(b"://"))
        })
    }

    fn open(&self, path: &[u8], write: bool) -> roastedduck_common::Result<Arc<dyn FileHandle>> {
        self.open_with_flags(
            path,
            OpenFlags {
                read: !write,
                write,
                create: write,
                truncate: write,
            },
        )
    }

    fn open_with_flags(
        &self,
        path: &[u8],
        flags: OpenFlags,
    ) -> roastedduck_common::Result<Arc<dyn FileHandle>> {
        self.enter(|object, opened_during_exit| {
            let name = text(object.py(), path)?;
            let mode = match flags {
                OpenFlags { write: false, .. } => "rb",
                OpenFlags {
                    read: true,
                    truncate: true,
                    ..
                } => "wb+",
                OpenFlags { read: true, .. } => "rb+",
                OpenFlags { truncate: true, .. } => "wb",
                // What the file holds has to survive an open that does not truncate it.
                OpenFlags { create, .. } => {
                    if create && !object.call_method1("isfile", (&name,))?.is_truthy()? {
                        "wb"
                    } else {
                        "rb+"
                    }
                }
            };
            let file = object.call_method1("open", (&name, mode))?;
            Ok(Arc::new(PythonFile {
                object: Mutex::new(file.unbind()),
                file_system: Arc::clone(&self.object),
                file_system_name: self.name.clone(),
                path: path.into(),
                opened_during_exit,
                closed: AtomicBool::new(false),
            }) as Arc<dyn FileHandle>)
        })
    }

    fn glob(&self, path: &[u8]) -> roastedduck_common::Result<Vec<ByteString>> {
        if path.is_empty() {
            return Ok(vec![path.into()]);
        }
        self.enter(|object, _| {
            let found = object.call_method1("glob", (text(object.py(), path)?,))?;
            let mut names = Vec::new();
            for item in found.try_iter()? {
                let name = object.call_method1("unstrip_protocol", (item?.str()?,))?;
                names.push(with_drive_as_path(python::to_text(&name)?).into());
            }
            Ok(names)
        })
    }

    fn is_file(&self, path: &[u8]) -> roastedduck_common::Result<bool> {
        self.ask("isfile", path)
    }

    fn is_dir(&self, path: &[u8]) -> roastedduck_common::Result<bool> {
        self.ask("isdir", path)
    }

    fn mkdir(&self, path: &[u8]) -> roastedduck_common::Result<()> {
        self.run("mkdir", path)
    }

    fn remove(&self, path: &[u8]) -> roastedduck_common::Result<()> {
        self.run("rm", path)
    }

    fn rename(&self, source: &[u8], target: &[u8]) -> roastedduck_common::Result<()> {
        self.enter(|object, _| {
            let py = object.py();
            object.call_method1("mv", (text(py, source)?, text(py, target)?))?;
            Ok(())
        })
    }
}

impl std::fmt::Debug for PythonFileSystem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PythonFileSystem")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl PythonFile {
    /// Runs Python code with the object. The mutex is taken before the GIL, which a thread that
    /// holds it can then always get.
    fn enter<T>(
        &self,
        work: impl for<'py> FnOnce(&Bound<'py, PyAny>) -> Result<T>,
    ) -> roastedduck_common::Result<T> {
        let object = self.object.lock().unwrap_or_else(PoisonError::into_inner);
        gil::enter_continuing(None, self.opened_during_exit, |py, _| work(object.bind(py)))
    }
}

/// What `modified()` of a file system that has none says: the engine then has no time to give.
fn modified_failure(name: &str, error: PyErr, py: Python<'_>) -> Failure {
    if !error.is_instance_of::<PyNotImplementedError>(py) {
        return error.into();
    }
    let detail = error
        .value(py)
        .str()
        .ok()
        .and_then(|detail| python::string(&detail).ok())
        .filter(|detail| !detail.is_empty())
        .map(|detail| format!(": {detail}"))
        .unwrap_or_default();
    Error::not_implemented(format!("{name}: modified() is not implemented{detail}")).into()
}

impl FileHandle for PythonFile {
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> roastedduck_common::Result<usize> {
        self.enter(|object| {
            object.call_method1("seek", (offset,))?;
            let data = object.call_method1("read", (buffer.len(),))?;
            let data = match data.cast::<PyBytes>() {
                Ok(data) => data.clone(),
                Err(_) => object
                    .py()
                    .import("builtins")?
                    .getattr("bytes")?
                    .call1((data,))?
                    .cast_into()?,
            };
            // A file object may give more than it was asked for.
            let data = data.as_bytes();
            let count = data.len().min(buffer.len());
            buffer[..count].copy_from_slice(&data[..count]);
            Ok(count)
        })
    }

    fn write_at(&self, offset: u64, buffer: &[u8]) -> roastedduck_common::Result<usize> {
        self.enter(|object| {
            object.call_method1("seek", (offset,))?;
            let written = object.call_method1("write", (PyBytes::new(object.py(), buffer),))?;
            Ok(written.extract()?)
        })
    }

    fn size(&self) -> roastedduck_common::Result<u64> {
        gil::enter_continuing(None, self.opened_during_exit, |py, _| {
            let size = self
                .file_system
                .bind(py)
                .call_method1("size", (text(py, &self.path)?,))?;
            Ok(size.extract()?)
        })
    }

    fn modified(&self) -> roastedduck_common::Result<i64> {
        gil::enter_continuing(None, self.opened_during_exit, |py, _| {
            let modified = self
                .file_system
                .bind(py)
                .call_method1("modified", (text(py, &self.path)?,))
                .map_err(|error| modified_failure(&self.file_system_name, error, py))?;
            let seconds = modified.call_method0("timestamp")?.extract::<f64>()?;
            (seconds as i64).checked_mul(1_000_000).ok_or_else(|| {
                Error::new(
                    ErrorKind::Conversion,
                    "Could not convert Timestamp(S) to Timestamp(US)",
                )
                .into()
            })
        })
    }

    fn flush(&self) -> roastedduck_common::Result<()> {
        self.enter(|object| {
            object.call_method0("flush")?;
            Ok(())
        })
    }

    fn close(&self) -> roastedduck_common::Result<()> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.enter(|object| {
            object.call_method0("close")?;
            Ok(())
        })
    }

    fn truncate(&self, _size: u64) -> roastedduck_common::Result<()> {
        gil::enter_continuing(None, self.opened_during_exit, |py, _| {
            let options = PyDict::new(py);
            options.set_item("truncate", true)?;
            self.file_system
                .bind(py)
                .call_method("touch", (text(py, &self.path)?,), Some(&options))?;
            Ok(())
        })
    }
}

impl Drop for PythonFile {
    fn drop(&mut self) {
        // The engine closes what it finished writing itself, and hears of a failure there.
        let _ = self.close();
    }
}

impl std::fmt::Debug for PythonFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PythonFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}
