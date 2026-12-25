//! The shell's extension and log storage (DuckDB's `tools/shell/shell_extension.cpp` and
//! `ShellLogStorage` of `shell_renderer.cpp`): `getenv`, the `_` replacement scan of the
//! last result, `duckdb_api = 'cli'`, and warnings printed as they are logged.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck::{Connection, Database, LogLevel, LogStorage, LogicalType, Result};
use roastedduck_ast::{ColumnDataRef, TableRef, TableRefKind};
use roastedduck_function::{ScalarFunction, ScalarFunctionSet};
use roastedduck_functions::scalar::executor::{Str, StrOut, unary};
use roastedduck_planner::{ReplacementScan, ReplacementScanInput};
use roastedduck_types::ColumnDataCollection;

use crate::highlight::{HighlightElementType, ShellHighlight};
use crate::output::{Output, PrintOutput};
use crate::state::LastResult;

/// `DUCKDB_API_CLI`, the `duckdb_api` of databases the shell opens (set by
/// `ShellExtension::Load`).
pub const DUCKDB_API_CLI: &str = "cli";

/// `ShellExtension::Load`: registers `getenv`, adds the replacement scan of `_` and frees
/// results that are not read. The extension then shows as loaded.
pub fn load_shell_extension(
    db: &Database,
    conn: &mut Connection,
    last_result: &Arc<LastResult>,
) -> Result<()> {
    let getenv = ScalarFunction::new(
        "getenv",
        vec![LogicalType::VARCHAR],
        LogicalType::VARCHAR,
        |args, _state, result| {
            // `GetEnvFunction`: an unset variable is the empty string.
            unary::<Str, StrOut>(args, result, |name, out| {
                if let Some(value) = std::env::var_os(String::from_utf8_lossy(name).as_ref()) {
                    out.extend_from_slice(value.to_string_lossy().as_bytes());
                }
                Ok(true)
            })
        },
    )
    .with_bind(|_function, input| {
        // `GetEnvBind`.
        let external_access = input
            .client
            .settings()
            .and_then(|settings| settings.current_setting("enable_external_access").ok())
            .and_then(|value| value.as_bool())
            .unwrap_or(true);
        if !external_access {
            return Err(roastedduck::Error::new(
                roastedduck::ErrorKind::Permission,
                "getenv is disabled through configuration",
            ));
        }
        Ok(None)
    });
    let mut getenv_set = ScalarFunctionSet::new("getenv");
    getenv_set.add(getenv);
    db.register_extension("shell", || {
        conn.create_scalar_function_set(getenv_set)?;
        conn.create_table_function_set(history_table())
    })?;
    let bound = Arc::clone(last_result);
    conn.set_planner_hook(roastedduck::PlannerHook(Arc::new(move || {
        bound.release_unreferenced();
    })));
    let last_result = Arc::clone(last_result);
    db.add_replacement_scan(ReplacementScan(Arc::new(
        move |input: &ReplacementScanInput<'_>| shell_scan_last_result(input, &last_result),
    )));
    db.set_extension_loaded("shell", "Adds CLI-specific support and functionalities");
    Ok(())
}

/// The line editor records both SQL and dot commands before they execute.
/// History is session-local and stored with CRLF continuation separators.
fn history_table() -> roastedduck_function::TableFunctionSet {
    use crate::linenoise::history;
    use roastedduck_function::{TableFunction, TableFunctionBindOutput, TableFunctionSet};
    use roastedduck_types::{DataChunk, Value, Vector};

    let function = TableFunction::new("shell_history", Vec::new())
        .with_bind(|_| {
            Ok(TableFunctionBindOutput {
                names: vec!["id".into(), "sql".into()],
                return_types: vec![LogicalType::BIGINT, LogicalType::VARCHAR],
                bind_data: None,
            })
        })
        .with_scan(|_, _, state, chunk| {
            let start = state.position as usize;
            let count = history::len()
                .saturating_sub(start)
                .min(roastedduck_common::STANDARD_VECTOR_SIZE);
            let mut ids = Vector::flat(LogicalType::BIGINT, count);
            let mut sql = Vector::flat(LogicalType::VARCHAR, count);
            for row in 0..count {
                let index = start + row;
                let entry = history::entry(index);
                let line = String::from_utf8_lossy(&entry).replace("\r\n", "\n");
                ids.set_value(row, &Value::bigint((index + 1) as i64))?;
                sql.set_value(row, &Value::varchar(line))?;
            }
            state.position += count as u64;
            *chunk = DataChunk::new(vec![ids, sql], count);
            Ok(count == roastedduck_common::STANDARD_VECTOR_SIZE)
        });
    let mut set = TableFunctionSet::new("shell_history");
    set.add(function);
    set
}

/// `ShellScanLastResult`: `FROM _` reads the result of the last query.
fn shell_scan_last_result(
    input: &ReplacementScanInput<'_>,
    last_result: &LastResult,
) -> Result<Option<TableRef>> {
    if input.table_name != b"_" {
        return Ok(None);
    }
    let Some(scanned) = last_result.reference() else {
        return Err(roastedduck::Error::binder(
            "Failed to query last result \"_\": no result available",
        ));
    };
    let result = &scanned.result;
    let collection = ColumnDataCollection::new(result.types().to_vec(), result.collect_chunks()?);
    Ok(Some(roastedduck_parser::build::table_ref(
        TableRefKind::ColumnData(ColumnDataRef {
            expected_names: result.names().to_vec(),
            collection: Some(Box::new(collection)),
        }),
    )))
}

/// Round before choosing units so a carry at a minute or hour rolls over.
fn format_elapsed(micros: u128) -> String {
    let cs = if micros < 3_600_000_000 {
        (micros + 5_000) / 10_000
    } else {
        (micros + 500_000) / 1_000_000 * 100
    };
    match cs {
        0..6_000 => format!("{}.{:02}", cs / 100, cs % 100),
        6_000..360_000 => format!("{}'{:02}.{:02}", cs / 6000, cs / 100 % 60, cs % 100),
        _ => format!("{:02}h{:02}'{:02}", cs / 360_000, cs / 6000 % 60, cs / 100 % 60),
    }
}

/// Preserve non-ASCII bytes. Control characters and whitespace cannot introduce
/// extra terminal lines or escape sequences in compact log messages.
fn compact_message(message: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(message.len());
    let mut space = false;
    for &byte in message {
        if byte <= b' ' || byte == 0x7f {
            space = !result.is_empty();
        } else {
            if space {
                result.push(b' ');
                space = false;
            }
            result.push(byte);
        }
    }
    result
}

/// `ShellLogSink` serializes output and de-duplicates warnings only.
#[derive(Debug)]
struct ShellLogStorage {
    out: Output,
    start: std::time::Instant,
    /// The messages printed so far (`printed_logs`, compared without case).
    printed_logs: Mutex<HashSet<Vec<u8>>>,
}

impl LogStorage for ShellLogStorage {
    fn write_log_entry(&self, _timestamp: i64, level: LogLevel, log_type: &str, message: &[u8]) {
        let element_type = match level {
            LogLevel::Trace => HighlightElementType::LogTrace,
            LogLevel::Debug => HighlightElementType::LogDebug,
            LogLevel::Info => HighlightElementType::LogInfo,
            LogLevel::Warning => HighlightElementType::LogWarning,
            LogLevel::Error | LogLevel::Fatal => HighlightElementType::ErrorToken,
        };
        let mut printed_logs = self.printed_logs.lock().unwrap_or_else(PoisonError::into_inner);
        if level == LogLevel::Warning && !printed_logs.insert(message.to_ascii_lowercase()) {
            return;
        }
        let highlight = ShellHighlight::new(&self.out);
        if matches!(level, LogLevel::Info | LogLevel::Debug | LogLevel::Trace) {
            let prefix = format!("{}:{log_type}", level.name());
            highlight.print_text(&prefix, PrintOutput::Stdout, element_type);
            let spaces = if prefix.len() < 20 { 20 - prefix.len() } else { 2 };
            let elapsed = format_elapsed(self.start.elapsed().as_micros());
            let mut line = format!("{}{elapsed:>8}  ", " ".repeat(spaces)).into_bytes();
            line.extend(compact_message(message));
            line.push(b'\n');
            self.out.print(PrintOutput::Stdout, line);
            return;
        }
        highlight.print_text(&format!("{}:\n", level.name()), PrintOutput::Stdout, element_type);
        highlight.print_bytes(
            &roastedduck_common::byte_format!("{message}\n\n"),
            PrintOutput::Stdout,
            element_type,
        );
    }
}

/// `RegisterShellLogger`: warnings and above go to the shell's output.
pub fn register_shell_logger(db: &Database, out: &Output) -> Result<()> {
    let storage = Arc::new(ShellLogStorage {
        out: out.clone(),
        start: std::time::Instant::now(),
        printed_logs: Mutex::default(),
    });
    db.register_log_storage("shell_log_sink", storage);
    db.set_log_storage("shell_log_sink")?;
    db.set_enable_logging(true);
    db.set_log_level(LogLevel::Warning);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{compact_message, format_elapsed};

    #[test]
    fn log_rounding_promotes_units() {
        assert_eq!(format_elapsed(59_994_999), "59.99");
        assert_eq!(format_elapsed(59_995_000), "1'00.00");
        assert_eq!(format_elapsed(3_599_995_000), "01h00'00");
        assert_eq!(format_elapsed(3_600_500_000), "01h00'01");
    }

    #[test]
    fn compact_logs_stay_on_one_line() {
        assert_eq!(compact_message(b" \tSELECT\r\n 1,\x1b\x7f2; "), b"SELECT 1, 2;");
    }
}
