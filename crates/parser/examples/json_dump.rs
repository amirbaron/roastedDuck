//! Writes `roastedduck_parser::json::serialize_sql` (default options) of every statement of
//! a `tools/corpus` statements file, one `{"id": ..., "json": ...}` line each, for comparing
//! the parse trees with another engine's `json_serialize_sql` output.
//!
//! ```text
//! cargo run --release -p roastedduck-parser --example json_dump -- statements.jsonl out.jsonl
//! ```

use std::fs::File;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, BufWriter, Write};

use roastedduck_ast::json::JsonSerializeOptions;
use roastedduck_parser::json::serialize_sql;
use roastedduck_serde::json::{JsonValue, parse_json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (Some(statements_path), Some(out_path)) = (args.first(), args.get(1)) else {
        return Err("usage: json_dump statements.jsonl out.jsonl".into());
    };
    let options = JsonSerializeOptions::default();
    let mut out = BufWriter::new(File::create(out_path)?);
    for line in BufReader::new(File::open(statements_path)?).lines() {
        let row = parse_json(&line?)?;
        let (Some(JsonValue::UInt(id)), Some(JsonValue::Str(sql))) = (row.get("id"), row.get("sql")) else {
            continue;
        };
        let json = serialize_sql(sql, &options);
        let mut quoted = String::new();
        quoted.push('"');
        for c in json.chars() {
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
        writeln!(out, "{{\"id\": {id}, \"json\": {quoted}}}")?;
    }
    Ok(())
}
