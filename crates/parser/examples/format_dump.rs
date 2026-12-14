//! Writes `roastedduck_parser::peg::sql_formatter::format_sql` of every statement of a
//! `tools/corpus` statements file, one `{"id": ..., "out": ...}` line each, for comparing
//! the pretty-printer with DuckDB's `duckdb_format_sql`.
//!
//! ```text
//! cargo run -p roastedduck-parser --example format_dump -- statements.jsonl out.jsonl \
//!     [indent_size inline_threshold upper|lower|preserve]
//! ```

use std::fs::File;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, BufWriter, Write};

use roastedduck_parser::peg::sql_formatter::{FormatterConfig, KeywordCase, format_sql};
use roastedduck_serde::json::{JsonValue, parse_json};

fn json_string(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(quoted, "\\u{:04x}", c as u32);
            }
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(statements_path), Some(out_path)) = (args.first(), args.get(1)) else {
        return Err("usage: format_dump statements.jsonl out.jsonl [indent threshold case]".into());
    };
    let mut config = FormatterConfig::default();
    if let Some(indent) = args.get(2) {
        config.indent_size = indent.parse()?;
    }
    if let Some(threshold) = args.get(3) {
        config.inline_threshold = threshold.parse()?;
    }
    if let Some(case) = args.get(4) {
        config.keyword_case = match case.as_str() {
            "lower" => KeywordCase::Lower,
            "preserve" => KeywordCase::Preserve,
            _ => KeywordCase::Upper,
        };
    }
    let mut out = BufWriter::new(File::create(out_path)?);
    for line in BufReader::new(File::open(statements_path)?).lines() {
        let row = parse_json(&line?)?;
        let (Some(JsonValue::UInt(id)), Some(JsonValue::Str(sql))) = (row.get("id"), row.get("sql")) else {
            continue;
        };
        writeln!(out, "{{\"id\": {id}, \"out\": {}}}", json_string(&format_sql(sql, &config)))?;
    }
    Ok(())
}
