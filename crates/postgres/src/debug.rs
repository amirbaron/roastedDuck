//! `pg_debug_show_queries` prints every statement that is sent, for all connections of the
//! process. The pool's health checks and resets are not statements of a query.
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
}
pub fn enabled() -> bool {
    ENABLED.load(Ordering::SeqCst)
}
/// Prints a line if statements are shown.
pub fn print(line: &str) {
    if enabled() {
        let _ = writeln!(std::io::stderr().lock(), "{line}");
    }
}
pub(crate) fn query(sql: &str) {
    if enabled() {
        print(&format!("{}\n", sql.split('\0').next().unwrap_or_default()));
    }
}
