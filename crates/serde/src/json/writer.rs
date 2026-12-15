//! Text output identical to yyjson's writer with DuckDB's flags
//! (`YYJSON_WRITE_ALLOW_INF_AND_NAN`, optionally `YYJSON_WRITE_PRETTY`).

use roastedduck_common::{Error, Result};
use std::fmt::Write as _;

use super::JsonValue;

/// Renders `value` compactly (`{"a":1}`) or pretty-printed with four-space indentation.
pub fn write_json(value: &JsonValue, pretty: bool) -> String {
    // The native yyjson writer returns no text on failure. Preserve that legacy
    // interface; callers that need to distinguish failure use try_write_json.
    try_write_json(value, pretty).unwrap_or_default()
}

/// Writes JSON with an explicit failure when a document string is not UTF-8.
pub fn try_write_json(value: &JsonValue, pretty: bool) -> Result<String> {
    let mut out = String::new();
    write_value(&mut out, value, pretty, 0)?;
    Ok(out)
}

fn write_value(out: &mut String, value: &JsonValue, pretty: bool, depth: usize) -> Result<()> {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::UInt(v) => {
            let _ = write!(out, "{v}");
        }
        JsonValue::SInt(v) => {
            let _ = write!(out, "{v}");
        }
        JsonValue::Real(v) => write_f64(out, *v),
        JsonValue::Raw(raw) => out.push_str(raw),
        JsonValue::Str(s) => write_string(out, s),
        JsonValue::ByteStr(s) => {
            let text = s.to_str().map_err(|_| {
                Error::serialization(
                    "Failed to serialize json, perhaps the query contains invalid utf8 characters?",
                )
            })?;
            write_string(out, text);
        }
        JsonValue::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return Ok(());
            }
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline_indent(out, pretty, depth + 1);
                write_value(out, item, pretty, depth + 1)?;
            }
            newline_indent(out, pretty, depth);
            out.push(']');
        }
        JsonValue::Object(entries) => {
            if entries.is_empty() {
                out.push_str("{}");
                return Ok(());
            }
            out.push('{');
            for (i, (key, item)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                newline_indent(out, pretty, depth + 1);
                write_string(out, key);
                out.push(':');
                if pretty {
                    out.push(' ');
                }
                write_value(out, item, pretty, depth + 1)?;
            }
            newline_indent(out, pretty, depth);
            out.push('}');
        }
    }
    Ok(())
}

fn newline_indent(out: &mut String, pretty: bool, depth: usize) {
    if pretty {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', depth * 4));
    }
}

/// Escapes like yyjson without `ESCAPE_UNICODE`/`ESCAPE_SLASHES`: `"`, `\` and control
/// characters are escaped (`\b \t \n \f \r`, otherwise `\u00XX`); everything else is copied.
fn write_string(out: &mut String, s: &str) {
    out.push('"');
    let mut start = 0;
    for (i, byte) in s.bytes().enumerate() {
        let escape = match byte {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0x08 => "\\b",
            b'\t' => "\\t",
            b'\n' => "\\n",
            0x0C => "\\f",
            b'\r' => "\\r",
            0..0x20 => "",
            _ => continue,
        };
        out.push_str(&s[start..i]);
        if escape.is_empty() {
            let _ = write!(out, "\\u{byte:04X}");
        } else {
            out.push_str(escape);
        }
        start = i + 1;
    }
    out.push_str(&s[start..]);
    out.push('"');
}

/// Formats a double like yyjson (see [`roastedduck_common::json_number::write_f64`]).
pub use roastedduck_common::json_number::write_f64;

#[cfg(test)]
mod tests {
    use super::*;

    fn f(v: f64) -> String {
        let mut out = String::new();
        write_f64(&mut out, v);
        out
    }

    #[test]
    fn doubles_match_yyjson() {
        assert_eq!(f(1.0), "1.0");
        assert_eq!(f(1.5), "1.5");
        assert_eq!(f(-0.0), "-0.0");
        assert_eq!(f(0.1), "0.1");
        assert_eq!(f(1e300), "1e300");
        assert_eq!(f(1.5e300), "1.5e300");
        assert_eq!(f(1e20), "100000000000000000000.0");
        assert_eq!(f(1e21), "1e21");
        assert_eq!(f(1e-6), "0.000001");
        assert_eq!(f(1e-7), "1e-7");
        assert_eq!(f(123.456), "123.456");
        assert_eq!(f(5e-324), "5e-324");
        assert_eq!(f(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(f(f64::from(0.1f32)), "0.10000000149011612");
    }

    #[test]
    fn strings_escape_like_yyjson() {
        let mut out = String::new();
        write_string(&mut out, "a\"b\\c\n\u{1}\u{7f}é/");
        assert_eq!(out, "\"a\\\"b\\\\c\\n\\u0001\u{7f}é/\"");
    }

    #[test]
    fn pretty_layout() {
        let value = JsonValue::Object(vec![
            (
                "a".into(),
                JsonValue::Array(vec![JsonValue::UInt(1), JsonValue::SInt(-2)]),
            ),
            ("b".into(), JsonValue::Array(vec![])),
            ("c".into(), JsonValue::Object(vec![])),
        ]);
        assert_eq!(write_json(&value, false), r#"{"a":[1,-2],"b":[],"c":{}}"#);
        assert_eq!(
            write_json(&value, true),
            "{\n    \"a\": [\n        1,\n        -2\n    ],\n    \"b\": [],\n    \"c\": {}\n}"
        );
    }
}
