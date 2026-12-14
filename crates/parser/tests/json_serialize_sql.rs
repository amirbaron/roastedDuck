//! `json_serialize_sql` of C++ DuckDB 2.0.1 with its `legacy_parser` extension, for a sample of
//! the sqllogictest corpus (SELECTs, other statements, and one or two statements per distinct
//! parse error): `fixtures/json_serialize_sql_2.0.1.tsv` holds each statement (hex) and the
//! JSON, written by `tools/cpp-records` (`json-serialize-sql`, storage compatibility v0.10.2).
//! `roastedduck_parser::json::legacy_serialize_sql` must reproduce it byte for byte, except:
//!
//! - 2.0.1 errors carry the error's source range (`location`), and their extra fields
//!   (`location`, `position`, `error_subtype`) in another order than roastedDuck's, whose
//!   errors have no source ranges yet (M2): an error is compared without those fields when it
//!   differs only there.
//! - [`KNOWN_DIFFERENCES`]: statements the 2.0.1 legacy parser handles differently from
//!   roastedDuck's 1.5.6 one, asserted exactly, so a fix shows up here.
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

/// `json` without an error's source range fields.
fn without_source_range(json: &str) -> String {
    let mut result = json.to_owned();
    for field in [",\"location\":\"", ",\"position\":\"", ",\"error_subtype\":\""] {
        while let Some(start) = result.find(field) {
            let value = start + field.len();
            let Some(length) = result[value..].find('"') else {
                break;
            };
            result.replace_range(start..value + length + 1, "");
        }
    }
    result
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
    for line in fixture.lines() {
        let (sql, expected) = line.split_once('\t').expect("statement and JSON");
        let sql = unhex(sql);
        let actual = legacy_serialize_sql(&sql, &fixture_options());
        checked += 1;
        if actual == expected {
            continue;
        }
        if expected.starts_with("{\"error\":true")
            && without_source_range(expected) == without_source_range(&actual)
        {
            source_ranges += 1;
            continue;
        }
        differing.push(sql.clone());
        if !KNOWN_DIFFERENCES.contains(&sql.as_str()) {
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
}
