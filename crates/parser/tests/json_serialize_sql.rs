//! `json_serialize_sql` of C++ DuckDB 2.0.1 with its `legacy_parser` extension, for a sample of
//! the sqllogictest corpus (SELECTs, other statements, and one or two statements per distinct
//! parse error): `fixtures/json_serialize_sql_2.0.1.tsv` holds each statement (hex) and the
//! JSON, written by `tools/cpp-records` (`json-serialize-sql`, storage compatibility v0.10.2).
//! `roastedduck_parser::json::legacy_serialize_sql` must reproduce it byte for byte, except:
//!
//! - 2.0.1 errors carry the error's source range (`location`), which roastedDuck's errors do
//!   not have yet (M2), and write their extra fields (`position`, `error_subtype`) in
//!   another order: an error that differs only there is compared field by field without
//!   `location`, every other field (its position and subtype included) equal whatever the
//!   order.
//!
//! The full comparison is `examples/json_check`.

#![cfg(test)]

use roastedduck_ast::json::JsonSerializeOptions;
use roastedduck_parser::json::legacy_serialize_sql;

/// The options the records were written with: storage compatibility v0.10.2.
fn fixture_options() -> JsonSerializeOptions {
    JsonSerializeOptions {
        compatibility: roastedduck_serde::StorageCompatibility::from_version_name("v0.10.2")
            .expect("v0.10.2 is a known version"),
        ..JsonSerializeOptions::default()
    }
}

/// The fields of a flat JSON object (an error: `true` and string values), as written:
/// `None` if `json` is not one.
fn flat_fields(json: &str) -> Option<Vec<(String, String)>> {
    let mut rest = json.strip_prefix('{')?.strip_suffix('}')?;
    let mut fields = Vec::new();
    // A string at the start of `rest`, as written (escapes kept), and what follows it.
    let string = |rest: &str| -> Option<(String, usize)> {
        let body = rest.strip_prefix('"')?;
        let mut escaped = false;
        for (index, character) in body.char_indices() {
            match character {
                '\\' if !escaped => escaped = true,
                '"' if !escaped => return Some((body[..index].to_owned(), index + 2)),
                _ => escaped = false,
            }
        }
        None
    };
    while !rest.is_empty() {
        let (key, used) = string(rest)?;
        rest = rest[used..].strip_prefix(':')?;
        let value = if let Some(after) = rest.strip_prefix("true") {
            rest = after;
            "true".to_owned()
        } else {
            let (value, used) = string(rest)?;
            rest = &rest[used..];
            value
        };
        fields.push((key, value));
        rest = rest.strip_prefix(',').unwrap_or(rest);
    }
    Some(fields)
}

/// Whether the errors `expected` (2.0.1's) and `actual` differ only in 2.0.1's source range
/// (`location`) and the order of their fields: every other field, `position` and
/// `error_subtype` included, is present in both with the same value.
fn same_error_but_source_range(expected: &str, actual: &str) -> bool {
    let fields = |json: &str| {
        flat_fields(json).map(|mut fields| {
            fields.retain(|(key, _)| key != "location");
            fields.sort();
            fields
        })
    };
    expected.starts_with("{\"error\":true")
        && fields(expected).is_some()
        && fields(expected) == fields(actual)
}

fn unhex(hex: &str) -> String {
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex fixture"))
        .collect();
    String::from_utf8(bytes).expect("UTF-8 statement")
}

#[test]
fn reproduces_duckdb_2_0_1_json_serialize_sql() {
    let fixture = include_str!("fixtures/json_serialize_sql_2.0.1.tsv");
    let (mut checked, mut source_ranges) = (0, 0);
    let mut failures = Vec::new();
    for line in fixture.lines() {
        let (sql, expected) = line.split_once('\t').expect("statement and JSON");
        let sql = unhex(sql);
        let actual = legacy_serialize_sql(&sql, &fixture_options());
        checked += 1;
        if actual == expected {
            continue;
        }
        if same_error_but_source_range(expected, &actual) {
            source_ranges += 1;
            continue;
        }
        failures.push(format!("{sql}\n  actual   {actual}\n  expected {expected}"));
    }
    assert!(
        failures.is_empty(),
        "{} of {checked} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert_eq!(checked, 316);
    // The errors whose source range alone differs (M2).
    assert_eq!(source_ranges, 43);
}

/// The comparison of errors keeps every field but the source range.
#[test]
fn errors_differ_only_in_their_source_range() {
    let expected = r#"{"error":true,"error_type":"parser","error_message":"syntax error","location":"7","position":"7","error_subtype":"SYNTAX_ERROR"}"#;
    let reordered = r#"{"error":true,"error_type":"parser","error_message":"syntax error","error_subtype":"SYNTAX_ERROR","position":"7"}"#;
    assert!(same_error_but_source_range(expected, reordered));
    let moved = r#"{"error":true,"error_type":"parser","error_message":"syntax error","error_subtype":"SYNTAX_ERROR","position":"8"}"#;
    assert!(!same_error_but_source_range(expected, moved));
    let other_subtype =
        r#"{"error":true,"error_type":"parser","error_message":"syntax error","position":"7"}"#;
    assert!(!same_error_but_source_range(expected, other_subtype));
    let escaped = r#"{"error":true,"error_type":"parser","error_message":"\"a\", \"b\"","position":"1"}"#;
    assert!(same_error_but_source_range(escaped, escaped));
    assert_eq!(flat_fields(escaped).map(|fields| fields.len()), Some(4));
}
