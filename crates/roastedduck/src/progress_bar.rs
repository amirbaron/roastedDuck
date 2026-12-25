//! Showing the progress of a running query (DuckDB's `common/progress_bar`).

mod format;
mod terminal;

pub use format::{format_eta, format_progress_bar};

use roastedduck_common::Result;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Where the progress of one query is shown (DuckDB's `ProgressBarDisplay`).
pub trait ProgressBarDisplay: Send + Sync {
    fn update(&mut self, percentage: f64) -> Result<()>;
    fn finish(&mut self) -> Result<()>;
}

/// Makes the display of each query that runs long enough to show its progress.
#[derive(Clone)]
pub struct ProgressBarDisplays(Arc<dyn Fn() -> Box<dyn ProgressBarDisplay> + Send + Sync>);

impl ProgressBarDisplays {
    pub fn new(create: impl Fn() -> Box<dyn ProgressBarDisplay> + Send + Sync + 'static) -> Self {
        Self(Arc::new(create))
    }
}

/// The bar on standard output.
impl Default for ProgressBarDisplays {
    fn default() -> Self {
        Self::new(|| Box::new(terminal::TerminalDisplay::new()))
    }
}

impl std::fmt::Debug for ProgressBarDisplays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProgressBarDisplays")
    }
}

/// The shown progress of one query (the printing half of DuckDB's `ProgressBar`).
pub(crate) struct ProgressBar {
    started: Instant,
    show_after: Duration,
    display: Box<dyn ProgressBarDisplay>,
    is_finished: bool,
}

impl ProgressBar {
    pub(crate) fn start(displays: &ProgressBarDisplays, show_after: Duration) -> Self {
        Self {
            started: Instant::now(),
            show_after,
            display: (displays.0)(),
            is_finished: false,
        }
    }

    /// Shows a percentage, which is negative while it is unknown. The caller can see the result of a
    /// `complete` query, so that nothing may be printed later.
    pub(crate) fn update(&mut self, percentage: f64, complete: bool) -> Result<()> {
        if self.is_finished || self.started.elapsed() <= self.show_after {
            return Ok(());
        }
        if complete {
            self.is_finished = true;
            return self.display.finish();
        }
        if percentage > -1.0 {
            self.display.update(percentage)?;
        }
        Ok(())
    }
}

impl std::fmt::Debug for ProgressBar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProgressBar")
            .field("show_after", &self.show_after)
            .field("is_finished", &self.is_finished)
            .finish_non_exhaustive()
    }
}
