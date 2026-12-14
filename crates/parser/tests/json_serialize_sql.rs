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
//! - [`KNOWN_DIFFERENCES`]: statements the 2.0.1 legacy parser handles differently from
//!   roastedDuck's 1.5.6 one. roastedDuck's output for each is pinned in
//!   `fixtures/json_serialize_sql_known_roastedduck.tsv`, so any change of it, a fix
//!   included, fails here until it is pinned again on purpose
//!   (`JSON_SERIALIZE_SQL_PIN=1 cargo test -p roastedduck-parser --test json_serialize_sql`).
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

/// Statements whose JSON differs from 2.0.1's beyond the error source range (M2, the
/// 2.0.1 `legacy_parser` extension):
/// - 2.0.1 formats the identifier of these messages as a quoted identifier inside quotes
///   (`Duplicate CTE name ""cte1""`);
/// - 2.0.1 parses data-modifying CTEs, so the statement fails to serialize as not a SELECT
///   instead of failing to parse;
/// - 2.0.1 checks a window function's `EXCLUDE` and argument count when binding, not when
///   parsing, so the statement serializes.
const KNOWN_DIFFERENCES: &[&str] = &[
    "CREATE TABLE unit2 (\n\tprice INTEGER,\n\tamount_sold INTEGER,\n\ttotal_profit INTEGER GENERATED ALWAYS AS (price * amount_sold) VIRTUAL DEFAULT 1\n);",
    "SELECT * EXCLUDE (i) REPLACE (i+100 AS i) FROM integers",
    "with cte1 as (select 42), cte1 as (select 42) select * FROM cte1;",
    "with cte1 as MATERIALIZED (select 42), cte1 as MATERIALIZED (select 42) select * FROM cte1;",
    "SELECT * REPLACE (i+100 AS i, i+200 AS i) FR",
    "SELECT * REPLACE (i+100 AS i, i+200 AS i) FROM integers",
    "INSERT INTO table2 WITH cte AS (INSERT INTO table1 SELECT 1, 2 RETURNING id) SELECT id FROM cte;",
    "INSERT INTO table2 WITH cte AS (INSERT INTO table1 SELECT 1, 2 RETURNING id) SELECT id  cte;",
    "SELECT \n\ti,\n\tlead(i ORDER BY i // 2, i) OVER w AS f,\nFROM range(10) tbl(i)\nWINDOW w AS (\n\t\tORDER BY i // 2\n\t\tROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING \n\t\tEXCLUDE TIES\n\t)\nORDER BY i;",
    "SELECT\n  TeamName,\n  Player,\n  Score,\n  NTILE(1,2,3) OVER (PARTITION BY TeamName ORDER BY Score ASC) AS NTILE\nFROM ScoreBoard s\nORDER BY TeamName, Score;",
    "SELECT\n  TeamName,\n  Player,\n  Score,\n  NTILE(1,2,3) OVER (PARTITION BY TeamName ORDER BY Score ASC) AS NTILE\nFROM ScoreBo",
];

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

/// roastedDuck's pinned output for [`KNOWN_DIFFERENCES`] (hex statement, JSON).
const PINNED_KNOWN: &str = include_str!("fixtures/json_serialize_sql_known_roastedduck.tsv");

fn hex(text: &str) -> String {
    use std::fmt::Write as _;
    text.bytes().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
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
    let mut differing = Vec::new();
    let mut failures = Vec::new();
    let mut known_actual = Vec::new();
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
        differing.push(sql.clone());
        if KNOWN_DIFFERENCES.contains(&sql.as_str()) {
            known_actual.push(format!("{}\t{actual}", hex(&sql)));
        } else {
            failures.push(format!("{sql}\n  actual   {actual}\n  expected {expected}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {checked} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    let mut known: Vec<&str> = KNOWN_DIFFERENCES.to_vec();
    known.sort_unstable();
    differing.sort();
    assert_eq!(differing, known, "the statements that differ from 2.0.1 changed");
    assert_eq!(checked, 316);
    // The errors whose source range alone differs (M2).
    assert_eq!(source_ranges, 43);
    // roastedDuck's own output for the known differences is what was pinned.
    let pinned = known_actual.join("\n") + "\n";
    if std::env::var_os("JSON_SERIALIZE_SQL_PIN").is_some() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/json_serialize_sql_known_roastedduck.tsv"
        );
        std::fs::write(path, &pinned).expect("write the pinned output");
        return;
    }
    let mut expected: Vec<&str> = PINNED_KNOWN.lines().collect();
    let mut actual: Vec<&str> = pinned.lines().collect();
    expected.sort_unstable();
    actual.sort_unstable();
    assert_eq!(
        actual, expected,
        "roastedDuck's output for a known difference changed"
    );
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
