//! The connection the functions of the module use when none is given.

use super::PyConnection;
use crate::error::Result;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use roastedduck_common::{Error, ErrorKind};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The mutex guards single reads and swaps only: opening or dropping a connection lets go of the
/// GIL and can run Python code that asks for the default connection again.
pub struct DefaultConnection {
    connection: Option<Py<PyConnection>>,
    /// Set by the module's cleanup. Nothing would close a connection opened after it, so none is
    /// opened or kept once the interpreter is finalizing.
    released: bool,
}

static HOLDER: Mutex<DefaultConnection> = Mutex::new(DefaultConnection {
    connection: None,
    released: false,
});

fn holder() -> MutexGuard<'static, DefaultConnection> {
    HOLDER.lock().unwrap_or_else(PoisonError::into_inner)
}

impl DefaultConnection {
    fn open<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyConnection>> {
        self.connection
            .as_ref()
            .map(|connection| connection.bind(py).clone())
            .filter(|connection| !connection.get().is_closed())
    }

    pub fn set(connection: Bound<'_, PyConnection>) {
        let py = connection.py();
        let released = holder().released;
        if released && is_finalizing(py) {
            return;
        }
        let replaced = holder().connection.replace(connection.unbind());
        drop(replaced);
    }

    pub fn release() {
        let connection = {
            let mut holder = holder();
            holder.released = true;
            holder.connection.take()
        };
        drop(connection);
    }
}

/// The default connection, opened when there is none or it was closed.
pub fn default(py: Python<'_>) -> Result<Bound<'_, PyConnection>> {
    let released = {
        let holder = holder();
        if let Some(connection) = holder.open(py) {
            return Ok(connection);
        }
        holder.released
    };
    if released && is_finalizing(py) {
        return Err(Error::new(
            ErrorKind::Connection,
            "the default connection is not available during interpreter shutdown",
        )
        .into());
    }
    let opened = super::connect(py, ":memory:", false, &PyDict::new(py))?;
    let (connection, replaced) = {
        let mut holder = holder();
        if let Some(connection) = holder.open(py) {
            (connection, None)
        } else {
            let replaced = holder.connection.replace(opened.clone().unbind());
            (opened, replaced)
        }
    };
    drop(replaced);
    Ok(connection)
}

/// Without `sys` the interpreter is finalizing.
fn is_finalizing(py: Python<'_>) -> bool {
    py.import("sys")
        .and_then(|sys| sys.call_method0("is_finalizing")?.is_truthy())
        .unwrap_or(true)
}
