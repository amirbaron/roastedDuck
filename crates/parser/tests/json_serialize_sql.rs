//! `json_serialize_sql` output of DuckDB 1.5.6 for a sample of the sqllogictest corpus
//! (`fixtures/json_serialize_sql.jsonl`: SELECTs, other statements, and one or two
//! statements per distinct parse error): `roastedduck_parser::json::serialize_sql` must
//! reproduce it byte for byte with the legacy parser (`legacy_serialize_sql`). The full
//! comparison is `examples/json_check`.

#![cfg(test)]

use roastedduck_ast::json::JsonSerializeOptions;
use roastedduck_parser::json::legacy_serialize_sql;
use roastedduck_serde::json::{JsonValue, parse_json};

fn string_field(row: &JsonValue, key: &str) -> String {
    match row.get(key) {
        Some(JsonValue::Str(text)) => text.clone(),
        _ => panic!("fixture row without {key}"),
    }
}

/// The options the frozen output was produced with: DuckDB 1.5.6's default storage
/// version, v0.10.2.
fn fixture_options() -> JsonSerializeOptions {
    JsonSerializeOptions {
        compatibility: roastedduck_serde::StorageCompatibility::from_version_name("v0.10.2")
            .expect("v0.10.2 is a known version"),
        ..JsonSerializeOptions::default()
    }
}

/// The frozen output with the messages 2.0 changed in code both parsers share:
/// `ColumnList::AddColumn` names the duplicate column as a quoted identifier.
fn expected_in_2_0(expected: String) -> String {
    const PREFIX: &str = "Column with name ";
    const SUFFIX: &str = " already exists!";
    let Some(start) = expected.find(PREFIX).map(|position| position + PREFIX.len()) else {
        return expected;
    };
    let Some(length) = expected[start..].find(SUFFIX) else {
        return expected;
    };
    let name = &expected[start..start + length];
    format!("{}\\\"{name}\\\"{}", &expected[..start], &expected[start + length..])
}

#[test]
fn reproduces_duckdb_json_serialize_sql() {
    let fixture = include_str!("fixtures/json_serialize_sql.jsonl");
    let mut checked = 0;
    for line in fixture.lines() {
        let row = parse_json(line).expect("fixture line is JSON");
        let sql = string_field(&row, "sql");
        let expected = expected_in_2_0(string_field(&row, "json"));
        assert_eq!(legacy_serialize_sql(&sql, &fixture_options()), expected, "{sql}");
        checked += 1;
    }
    assert!(checked > 300);
}
