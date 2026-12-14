//! Compares the PEG parser (`roastedduck_parser::parse_peg_bytes_with_options`, DuckDB
//! 2.0's parser) with the legacy parser (`roastedduck_parser::legacy`, DuckDB 1.5's) on the
//! statement corpus of `tools/corpus` (`statements.jsonl`). Outside the syntax and parse
//! trees 2.0 changed, the two should agree on nearly every statement.
//!
//! ```text
//! cargo run -p roastedduck-parser --example peg_check -- \
//!     target/corpus/statements.jsonl [report-file]
//! ```
//!
//! `PEG_CHECK_FILTER=<text>` checks only the statements containing the text;
//! `PEG_CHECK_NORMALIZE` blanks the fields 2.0 changed on purpose before comparing.
//!
//! Prints the number of statements per outcome and writes a sample of each outcome to
//! the report file (default `target/peg-check/report.txt`).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::panic::{AssertUnwindSafe, catch_unwind};

use roastedduck_ast::SqlStatement;
use roastedduck_common::Result;
use roastedduck_parser::ParserOptions;
use roastedduck_serde::json::{JsonValue, parse_json};

/// The PEG parse as `Parser::ParseQuery` runs it: after replacing Unicode spaces.
fn peg_parse(sql: &str) -> std::result::Result<Result<Vec<SqlStatement>>, String> {
    catch_unwind(AssertUnwindSafe(|| {
        roastedduck_parser::parse_peg_bytes_with_options(sql.as_bytes(), &ParserOptions::default())
    }))
    .map_err(|panic| {
        panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()))
            .unwrap_or_default()
    })
}

/// A short, stable category for an error message.
fn error_category(message: &str) -> String {
    let first_line = message.lines().next().unwrap_or_default();
    // internal errors carry the rules they happened in (ROASTEDDUCK_PEG_TRACE)
    let (text, rules) = match first_line.find(" <") {
        Some(position) => (&first_line[..position], &first_line[position + 1..]),
        None => (first_line, ""),
    };
    let rules: Vec<&str> = rules.split(' ').take(2).collect();
    let trimmed: String = text
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .take(90)
        .collect();
    if rules.iter().all(|rule| rule.is_empty()) {
        return trimmed;
    }
    format!("{} {trimmed}", rules.join(" "))
}

/// The innermost struct and field around the first difference of two renderings.
fn difference_field(expected: &str, actual: &str) -> String {
    let position = expected
        .bytes()
        .zip(actual.bytes())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let before = &expected[..position.min(expected.len())];
    let field = before
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == ':'))
        .rfind(|word| word.len() > 1 && word.ends_with(':'))
        .map_or("", |word| word.trim_end_matches(':'));
    let owner = before
        .rsplit(" { ")
        .nth(1)
        .and_then(|text| text.rsplit(|c: char| !(c.is_alphanumeric() || c == '_')).next())
        .unwrap_or("");
    format!("{owner}.{field}")
}

/// The first place the debug renderings of two parses differ, with some context.
fn first_difference(expected: &str, actual: &str) -> String {
    let position = expected
        .bytes()
        .zip(actual.bytes())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let start = position.saturating_sub(120);
    let window = |text: &str| -> String {
        let end = (position + 160).min(text.len());
        String::from_utf8_lossy(&text.as_bytes()[start.min(text.len())..end]).into_owned()
    };
    format!("  pg : …{}\n  peg: …{}", window(expected), window(actual))
}

/// The debug rendering of the statements' contents, without the query locations (the
/// PEG transformer's differ from the Postgres parser's) and the statement text (the PEG
/// parser's starts at the first token).
fn rendering(statements: &[SqlStatement]) -> String {
    let mut text = String::new();
    for statement in statements {
        let _ = writeln!(text, "{:?} {:?}", statement.named_param_map, statement.kind);
    }
    let marker = "query_location: ";
    let mut result = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(position) = rest.find(marker) {
        result.push_str(&rest[..position + marker.len()]);
        rest = &rest[position + marker.len()..];
        if let Some(after) = rest.strip_prefix("None") {
            rest = after;
        } else if let Some(after) = rest.strip_prefix("Some(") {
            rest = after.trim_start_matches(|c: char| c.is_ascii_digit());
            rest = rest.strip_prefix(')').unwrap_or(rest);
        }
        result.push('_');
    }
    result.push_str(rest);
    if std::env::var_os("PEG_CHECK_NORMALIZE").is_some() {
        result = normalized(&result);
    }
    result
}

/// With `PEG_CHECK_NORMALIZE`, the fields where 2.0 differs from 1.5 on purpose are
/// blanked, so the comparison reaches the differences behind them: the schema of function
/// calls (2.0 leaves constructed functions unqualified) and the format of `COPY` (2.0
/// derives it from the file name).
fn normalized(text: &str) -> String {
    let mut text = text.to_owned();
    for (context, field) in [
        ("FunctionExpression { function_name: ByteString([", "schema: ByteString(["),
        ("is_from: ", "format: ByteString(["),
    ] {
        let mut result = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(position) = rest.find(context) {
            let after_context = position + context.len();
            result.push_str(&rest[..after_context]);
            rest = &rest[after_context..];
            // the field follows the context within the same struct
            let Some(field_position) = rest.find(field).filter(|&p| p < 200) else {
                continue;
            };
            let field_end = field_position + field.len();
            result.push_str(&rest[..field_end]);
            rest = &rest[field_end..];
            let close = rest.find("])").unwrap_or(0);
            rest = &rest[close..];
        }
        result.push_str(rest);
        text = result;
    }
    text
}

/// Which parts of two parses with the same debug rendering differ.
fn equal_rendering_difference(expected: &[SqlStatement], actual: &[SqlStatement]) -> String {
    let mut parts = Vec::new();
    for (expected, actual) in expected.iter().zip(actual) {
        if expected.location != actual.location || expected.length != actual.length {
            parts.push("location/length");
        }
        if expected.query != actual.query {
            parts.push("query");
        }
        if expected.named_param_map != actual.named_param_map {
            parts.push("named_param_map");
        }
        if expected.kind != actual.kind {
            parts.push("kind");
        }
    }
    format!("  parts: {}", parts.join(", "))
}

fn main() -> std::io::Result<()> {
    // The SQL logic test runner runs statements on threads with large stacks too.
    std::thread::Builder::new()
        .stack_size(
            std::env::var("PEG_CHECK_STACK_MB")
                .ok()
                .and_then(|mb| mb.parse::<usize>().ok())
                .unwrap_or(1024)
                << 20,
        )
        .spawn(run)?
        .join()
        .unwrap_or_else(|_| Err(std::io::Error::other("peg_check panicked")))
}

fn run() -> std::io::Result<()> {
    let trace = std::env::var_os("PEG_CHECK_TRACE").is_some();
    let filter = std::env::var("PEG_CHECK_FILTER").ok();
    // With PEG_CHECK_LOCATIONS, parses differing in locations only count as different.
    let locations = std::env::var_os("PEG_CHECK_LOCATIONS").is_some();
    let mut args = std::env::args().skip(1);
    let statements_path = args
        .next()
        .unwrap_or_else(|| "target/corpus/statements.jsonl".to_owned());
    let report_path = args
        .next()
        .unwrap_or_else(|| "target/peg-check/report.txt".to_owned());
    let reader = BufReader::new(std::fs::File::open(&statements_path)?);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut samples: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut total = 0usize;
    for line in reader.lines() {
        let line = line?;
        let Ok(row) = parse_json(&line) else {
            continue;
        };
        let Some(JsonValue::Str(sql)) = row.get("sql") else {
            continue;
        };
        if let Some(filter) = &filter
            && !sql.contains(filter.as_str())
        {
            continue;
        }
        total += 1;
        if trace {
            eprintln!("{total}: {sql}");
        }
        let pg = roastedduck_parser::legacy::parse(sql);
        let peg = peg_parse(sql);
        let (category, detail) = match (pg, peg) {
            (_, Err(panic)) => (format!("PANIC {}", error_category(&panic)), String::new()),
            (Ok(expected), Ok(Ok(actual))) if expected == actual => ("same".to_owned(), String::new()),
            (Ok(expected), Ok(Ok(actual))) => {
                let (expected_text, actual_text) = (rendering(&expected), rendering(&actual));
                let (expected_full, actual_full) = (format!("{expected:?}"), format!("{actual:?}"));
                if expected_text != actual_text {
                    (
                        format!("different: {}", difference_field(&expected_text, &actual_text)),
                        first_difference(&expected_text, &actual_text),
                    )
                } else if expected_full == actual_full {
                    (
                        "different (same rendering)".to_owned(),
                        equal_rendering_difference(&expected, &actual),
                    )
                } else if locations {
                    (
                        "different locations".to_owned(),
                        first_difference(&expected_full, &actual_full),
                    )
                } else {
                    ("same (but locations)".to_owned(), String::new())
                }
            }
            (Ok(_), Ok(Err(error))) => (
                format!("peg error: {}", error_category(&error.to_string())),
                String::new(),
            ),
            (Err(_), Ok(Ok(_))) => ("peg accepts".to_owned(), String::new()),
            (Err(expected), Ok(Err(actual))) => {
                let (expected, actual) = (expected.to_string(), actual.to_string());
                if expected == actual {
                    ("both fail alike".to_owned(), String::new())
                } else {
                    (
                        "both fail differently".to_owned(),
                        format!(
                            "  pg : {}\n  peg: {}",
                            error_category(&expected),
                            error_category(&actual)
                        ),
                    )
                }
            }
        };
        *counts.entry(category.clone()).or_default() += 1;
        let entries = samples.entry(category).or_default();
        if entries.len() < 30 {
            let mut sample = sql.chars().take(400).collect::<String>();
            if !detail.is_empty() {
                sample.push('\n');
                sample.push_str(&detail);
            }
            entries.push(sample);
        }
    }
    let mut ranked: Vec<(&String, &usize)> = counts.iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    println!("{total} statements");
    for (category, count) in ranked.iter().take(60) {
        println!("{count:>7}  {category}");
    }
    let mut report = String::new();
    for (category, count) in &ranked {
        let _ = writeln!(report, "=== {category} ({count})");
        for sample in &samples[*category] {
            let _ = writeln!(report, "{sample}\n");
        }
    }
    if let Some(parent) = std::path::Path::new(&report_path).parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&report_path, report)?;
    println!("samples → {report_path}");
    Ok(())
}
