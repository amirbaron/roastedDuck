//! DuckDB's shell agent mode. Command-line choices take precedence over the
//! environment. A format flag suppresses only automatic detection.

use crate::state::{RenderMode, ShellState};

const MARKERS: &[(&str, Option<&str>)] = &[
    ("AI_AGENT", None),
    ("AGENT", None),
    ("CLAUDECODE", Some("claude-code")),
    ("CODEX_CI", Some("codex")),
    ("CODEX_SANDBOX", Some("codex")),
    ("CODEX_THREAD_ID", Some("codex")),
    ("CURSOR_AGENT", Some("cursor")),
    ("GEMINI_CLI", Some("gemini-cli")),
    ("COPILOT_AGENT", Some("github-copilot")),
    ("COPILOT_CLI", Some("github-copilot")),
    ("COPILOT_AGENT_SESSION_ID", Some("github-copilot")),
];

const MAX_ROWS: usize = 1000;
const MAX_BYTES: usize = 10_000;
const MAX_CELL: usize = 500;

#[derive(Debug, Default)]
pub struct AgentMode {
    pub requested: Option<bool>,
    pub format_flag: bool,
    pub active: bool,
    marker: Option<&'static str>,
    name: String,
    from_env: bool,
    pub max_bytes: usize,
    pub max_cell: usize,
}

impl AgentMode {
    pub fn display_name(&self) -> &str {
        if !self.active {
            "off"
        } else if self.name.is_empty() {
            "on"
        } else {
            &self.name
        }
    }
}

impl ShellState {
    pub fn detect_agent(&mut self) {
        if self.agent.requested.is_none()
            && let Ok(value) = std::env::var("DUCKDB_AGENT_MODE")
        {
            self.agent.requested = match value.to_ascii_lowercase().as_str() {
                "1" | "on" | "true" | "yes" => Some(true),
                "0" | "off" | "false" | "no" => Some(false),
                "" | "auto" => None,
                _ => {
                    self.print_err(format!(
                        "warning: ignoring DUCKDB_AGENT_MODE={value} (expected 1, 0 or auto)\n"
                    ));
                    None
                }
            };
            self.agent.from_env = self.agent.requested.is_some();
        }
        for &(variable, name) in MARKERS {
            if let Some(value) = std::env::var_os(variable).filter(|value| !value.is_empty()) {
                self.agent.name = name.map_or_else(|| value.to_string_lossy().into_owned(), str::to_owned);
                self.agent.marker = Some(variable);
                break;
            }
        }
        self.agent.active = self
            .agent
            .requested
            .unwrap_or(!self.agent.format_flag && !self.stdout_is_console && self.agent.marker.is_some());
        if self.agent.active {
            self.mode = RenderMode::Markdown;
            self.c_mode = self.mode;
            self.max_rows = MAX_ROWS;
            self.agent.max_bytes = MAX_BYTES;
            self.agent.max_cell = MAX_CELL;
        }
    }

    pub fn agent_preamble(&self) {
        if self.agent.requested.is_none()
            && let Some(marker) = self.agent.marker
        {
            self.print_err(format!(
                "duckdb agent mode on: {marker} is set and stdout is not a terminal; -no-agent turns it off, .help agent explains the output\n"
            ));
        } else {
            let source = if self.agent.from_env {
                "DUCKDB_AGENT_MODE is set"
            } else {
                "-agent"
            };
            self.print_err(format!(
                "duckdb agent mode on ({source}); .help agent explains the output\n"
            ));
        }
    }

    pub fn agent_help(&self) {
        let (rows, bytes, cell) = if self.agent.active {
            (self.max_rows, self.agent.max_bytes, self.agent.max_cell)
        } else {
            (MAX_ROWS, MAX_BYTES, MAX_CELL)
        };
        self.print(format!(
            "agent mode: {}\n\
             output: markdown tables; a result of up to {rows} rows and {bytes} bytes is rendered whole, a larger one as its \
             first and last rows with the count (.maxrows N, .maxbytes N; -1 / 0 = all); cells are cut at {cell} chars \
             (.maxcellwidth N); the footer has the row count and, when the whole result was read, an \
             order-independent hash of it; errors are JSON on stderr; a query that reads over 1000000 rows gets an \
             estimate line and progress lines on stderr\n\
             tips: SET max_execution_time=<ms> bounds a query; DESCRIBE <query> gives the result columns \
             without running it; SUMMARIZE <table>; .tables; duckdb_functions() has descriptions and examples\n\
             switches: -agent / -no-agent force the mode, and so does DUCKDB_AGENT_MODE=1 / 0 in the environment \
             (the flags win); an output mode flag (-csv, -json, ...) leaves it off; .startup_text none in \
             ~/.duckdbrc hides the startup line\n",
            self.agent.display_name()
        ));
    }

    pub fn exit_hint(&self, rc: i32) {
        if rc != 0 && !self.stdout_is_console && self.agent.requested.is_none() && self.agent.marker.is_none()
        {
            self.print_err("hint: -agent renders errors as JSON and results compactly for AI coding agents (duckdb -help lists all options)\n");
        }
    }
}

/// Shell errors are plain text. The database already provides a JSON object
/// when errors_as_json is enabled. Its message includes the candidate list.
pub fn json_error(text: &[u8]) -> Vec<u8> {
    // Errors rethrown across a statement boundary can carry a type prefix
    // in front of the serialized exception.
    let json = if text.first() == Some(&b'{') {
        text
    } else {
        text.windows(9)
            .position(|part| part == b" Error: {")
            .map_or(text, |pos| &text[pos + 8..])
    };
    if json.first() == Some(&b'{')
        && let Ok(mut fields) = serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(json)
        && fields.contains_key("exception_type")
        && fields.contains_key("exception_message")
    {
        if fields.remove("candidates").is_some() {
            let mut result = Vec::from(b"{".as_slice());
            for key in ["exception_type", "exception_message"].into_iter().chain(
                fields
                    .keys()
                    .map(String::as_str)
                    .filter(|k| !matches!(*k, "exception_type" | "exception_message")),
            ) {
                if let Some(value) = fields.get(key) {
                    if result.len() > 1 {
                        result.push(b',');
                    }
                    result.extend_from_slice(roastedduck_common::string_util::json_quote(key).as_bytes());
                    result.push(b':');
                    result.extend_from_slice(value.to_string().as_bytes());
                }
            }
            result.push(b'}');
            return result;
        }
        return json.to_vec();
    }
    roastedduck_common::Error::invalid_input(text.trim_ascii_end())
        .into_json()
        .to_bytes()
}

/// DuckDB's PrintQueryEstimate. Planning errors belong to normal execution.
/// No query is executed to obtain an estimate.
pub fn estimate(
    state: &ShellState,
    conn: &mut roastedduck::Connection,
    statement: &roastedduck::SqlStatement,
) {
    use roastedduck::StatementType as S;
    use roastedduck_planner::LogicalKind;
    let kind = statement.statement_type();
    if !matches!(
        kind,
        S::SelectStatement
            | S::InsertStatement
            | S::UpdateStatement
            | S::DeleteStatement
            | S::CreateStatement
            | S::CopyStatement
    ) {
        return;
    }
    let Ok(mut plan) = conn.logical_plan(&statement.query, statement.clone()) else {
        return;
    };
    let mut scans = Vec::new();
    let mut pending = vec![&mut plan];
    while let Some(op) = pending.pop() {
        if let LogicalKind::Get(get) = &op.kind {
            let name = get.table.as_ref().map_or_else(
                || get.function.name.to_ascii_lowercase(),
                |table| String::from_utf8_lossy(table.name().as_bytes()).into_owned(),
            );
            scans.push((name, op.estimate_cardinality()));
        }
        pending.extend(op.children.iter_mut().rev());
    }
    let total = scans.iter().fold(0u64, |n, (_, count)| n.saturating_add(*count));
    if total < 1_000_000 {
        return;
    }
    scans.sort_by_key(|(_, rows)| std::cmp::Reverse(*rows));
    let mut items: Vec<_> = scans
        .iter()
        .take(5)
        .map(|(name, n)| format!("{name} ~{n}"))
        .collect();
    if scans.len() > 5 {
        items.push(format!("{} more", scans.len() - 5));
    }
    let mut line = format!("estimate: ~{total} rows read ({})", items.join(", "));
    if kind == S::SelectStatement {
        line.push_str(&format!(", ~{} rows returned", plan.estimate_cardinality()));
    }
    state.print_err(format!("{line}\n"));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_preserve_metadata_and_remove_redundant_candidates() {
        let input = br#"{"exception_type":"Binder","exception_message":"x","candidates":"y","position":"7"}"#;
        assert_eq!(
            json_error(input),
            br#"{"exception_type":"Binder","exception_message":"x","position":"7"}"#
        );
        let plain = json_error(b"Unknown Command Error: nonsense\n");
        assert_eq!(
            plain,
            br#"{"exception_type":"Invalid Input","exception_message":"Unknown Command Error: nonsense"}"#
        );
    }
}
