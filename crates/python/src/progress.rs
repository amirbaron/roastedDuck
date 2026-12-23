//! The progress bar of an interactive session: the engine's own in a terminal, a widget in a
//! notebook.

use crate::engine::connection::{ConnectionState, Session};
use crate::error::Result;
use crate::gil;
use crate::python::{IPYTHON_DISPLAY, IPYWIDGETS_FLOAT_PROGRESS};
use pyo3::prelude::*;
use pyo3::types::PyDict;
use roastedduck::progress_bar::{ProgressBarDisplay, ProgressBarDisplays};
use roastedduck_common::Error;
use std::sync::Arc;

pub fn enable(py: Python<'_>, session: &Session, is_jupyter: bool) -> Result<()> {
    let has_widgets = is_jupyter && IPYWIDGETS_FLOAT_PROGRESS.find(py)?.is_some();
    let state = Arc::clone(session.state());
    py.detach(|| {
        session.with(|connection| {
            if !is_jupyter {
                return connection.show_query_progress(None);
            }
            if !has_widgets {
                connection.disable_query_progress(
                    "required package 'ipywidgets' is missing, which is needed to render progress bars in Jupyter",
                );
                return Ok(());
            }
            connection.show_query_progress(Some(ProgressBarDisplays::new(move || {
                Box::new(Widget {
                    state: Arc::clone(&state),
                    bar: None,
                })
            })))
        })
    })?;
    Ok(())
}

/// A progress bar in the output of a notebook's cell, made when it is first shown.
struct Widget {
    state: Arc<ConnectionState>,
    bar: Option<Py<PyAny>>,
}

impl ProgressBarDisplay for Widget {
    fn update(&mut self, percentage: f64) -> Result<(), Error> {
        let Self { state, bar } = self;
        gil::enter(Some(state), |py| {
            let bar = match bar {
                Some(bar) => bar,
                None => bar.insert(display(py)?),
            };
            bar.setattr(py, "value", percentage)?;
            Ok(())
        })
    }

    fn finish(&mut self) -> Result<(), Error> {
        self.update(100.0)
    }
}

fn display(py: Python<'_>) -> Result<Py<PyAny>> {
    let style = PyDict::new(py);
    style.set_item("bar_color", "black")?;
    let options = PyDict::new(py);
    options.set_item("min", 0)?;
    options.set_item("max", 100)?;
    options.set_item("style", style)?;
    let bar = IPYWIDGETS_FLOAT_PROGRESS.get(py)?.call((), Some(&options))?;
    bar.getattr("layout")?.setattr("width", "auto")?;
    IPYTHON_DISPLAY.get(py)?.call1((&bar,))?;
    Ok(bar.unbind())
}
