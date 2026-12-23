//! What the relational layer of the package, which is written in Python, asks of a connection.

pub mod check;
pub mod connection;
pub mod inline;
mod literals;
pub mod names;
pub mod source;
pub mod view;

use pyo3::prelude::*;

pub fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    source::register(module)?;
    crate::result::relation::register(module)?;
    literals::register(module)?;
    check::register(module)
}
