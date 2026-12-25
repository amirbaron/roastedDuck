//! Plans and profiles on a terminal and in a browser (DuckDB's
//! `tools/shell/shell_profiler_renderer.cpp`): the formats the shell adds to `EXPLAIN` and
//! `enable_profiling`, and what `.last` and `.web` show of the last profile.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use roastedduck_common::ByteString;
use roastedduck_common::tree_renderer::{PlanPresenter, RenderedText, TreeRenderType};

use crate::highlight::{self, HighlightElementType, ShellHighlight};
use crate::output::{Output, PrintOutput};
use crate::state::{run_system, temp_file_name};

/// The element that colors a piece of a plan (`ToHighlightElement`).
const fn highlight_element(kind: TreeRenderType) -> HighlightElementType {
    match kind {
        TreeRenderType::Layout => HighlightElementType::ExplainLayout,
        TreeRenderType::Header => HighlightElementType::ExplainHeader,
        TreeRenderType::NodeName => HighlightElementType::ExplainOperator,
        TreeRenderType::NodeNameScan => HighlightElementType::ExplainOperatorScan,
        TreeRenderType::NodeNameJoin => HighlightElementType::ExplainOperatorJoin,
        TreeRenderType::NodeNameAggregate => HighlightElementType::ExplainOperatorAggregate,
        TreeRenderType::NodeNameOrder => HighlightElementType::ExplainOperatorOrder,
        TreeRenderType::Key => HighlightElementType::ExplainDetailKey,
        TreeRenderType::Value => HighlightElementType::ExplainDetailValue,
        TreeRenderType::Rows => HighlightElementType::ExplainRows,
        TreeRenderType::TimingLow => HighlightElementType::ExplainTimingLow,
        TreeRenderType::TimingModerate => HighlightElementType::ExplainTimingModerate,
        TreeRenderType::TimingHigh => HighlightElementType::ExplainTimingHigh,
        TreeRenderType::TimingCritical => HighlightElementType::ExplainTimingCritical,
    }
}

/// The text with the codes of its colors (`HighlightStringRenderer`).
pub fn highlighted(text: &RenderedText) -> ByteString {
    let mut out = ByteString::new();
    for (piece, kind) in &text.spans {
        out.push_bytes(highlight::highlighted(piece, highlight_element(*kind)));
    }
    out
}

/// The shell's [`PlanPresenter`], with what the shell needs to know of the last plan. The
/// threads of a query call it, so the shell copies what it depends on into it.
#[derive(Debug)]
pub struct ShellPlanPresenter {
    out: Output,
    safe_mode: AtomicBool,
    stderr_is_console: AtomicBool,
    /// `last_explain_hid_content`: whether the last plan left out operators.
    hid_content: AtomicBool,
    /// `last_explain_width`: the width of the last plan.
    width: AtomicUsize,
}

impl ShellPlanPresenter {
    pub fn new(out: Output) -> Arc<Self> {
        Arc::new(Self {
            out,
            safe_mode: AtomicBool::new(false),
            stderr_is_console: AtomicBool::new(false),
            hid_content: AtomicBool::new(false),
            width: AtomicUsize::new(0),
        })
    }

    /// Takes over the shell's state for the statement about to run.
    pub fn configure(&self, safe_mode: bool, stderr_is_console: bool) {
        self.safe_mode.store(safe_mode, Ordering::Relaxed);
        self.stderr_is_console.store(stderr_is_console, Ordering::Relaxed);
    }

    pub fn hid_content(&self) -> bool {
        self.hid_content.load(Ordering::Relaxed)
    }

    pub fn width(&self) -> usize {
        self.width.load(Ordering::Relaxed)
    }
}

impl PlanPresenter for ShellPlanPresenter {
    fn console_text(&self, plan: &RenderedText) -> ByteString {
        self.hid_content.store(plan.hidden_content, Ordering::Relaxed);
        self.width.store(plan.max_render_width, Ordering::Relaxed);
        highlighted(plan)
    }

    fn print_profile(&self, profile: &RenderedText) {
        if self.stderr_is_console.load(Ordering::Relaxed) {
            self.out.print(PrintOutput::Stderr, highlighted(profile));
        } else {
            self.out.print(PrintOutput::Stderr, profile.to_bytes());
        }
    }

    fn format_sql(&self, sql: &str) -> String {
        use roastedduck_parser::peg::sql_formatter::{FormatterConfig, format_sql};
        format_sql(sql, &FormatterConfig::default())
    }

    /// `WebTreeRenderer::Finish` and `WriteProfileAndOpen`. The file stays for the browser to
    /// load.
    fn open_page(&self, page: &[u8]) {
        if self.safe_mode.load(Ordering::Relaxed) {
            self.out
                .print(PrintOutput::Stderr, "(FORMAT WEB) cannot be used in -safe mode\n");
            return;
        }
        let path = temp_file_name("html");
        if std::fs::write(&path, page).is_err() {
            self.out.print(
                PrintOutput::Stderr,
                format!("Could not write profile to {path}\n"),
            );
            return;
        }
        let opener = if cfg!(target_os = "windows") {
            "start"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let command = format!("{opener} \"{path}\"");
        if run_system(&command) == 0 {
            self.out.print(
                PrintOutput::Stdout,
                format!("Opening query profile in browser: {path}\n"),
            );
        } else {
            self.out.print(
                PrintOutput::Stderr,
                format!("Failed to launch browser ({command})\n"),
            );
        }
    }
}

/// The hint below the profile of `EXPLAIN ANALYZE` in an interactive session.
pub fn print_profile_hint(out: &Output, hid_content: bool) {
    let hint = if hid_content {
        "\ntype .last to show the full tree, .web to open it in a browser\n"
    } else {
        "\ntype .web to open the query profile in a browser\n"
    };
    ShellHighlight::new(out).print_text(hint, PrintOutput::Stdout, HighlightElementType::Footer);
}
