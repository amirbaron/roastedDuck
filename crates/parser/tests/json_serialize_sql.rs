//! `json_serialize_sql` output of DuckDB 1.5.6 for a sample of the sqllogictest corpus
//! (`fixtures/json_serialize_sql.jsonl`: SELECTs, other statements, and one or two
//! statements per distinct parse error): `roastedduck_parser::json::serialize_sql` must
//! reproduce it byte for byte with the legacy parser (`legacy_serialize_sql`). The full
//! comparison is `examples/json_check`.

#![cfg(test)]

use roastedduck_ast::json::JsonSerializeOptions;
use roastedduck_parser::json::legacy_serialize_sql;
use roastedduck_serde::json::{JsonValue, parse_json, write_json};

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

/// The frozen output with what 2.0 changed in code both parsers share:
/// `ColumnList::AddColumn` names the duplicate column as a quoted identifier, and
/// `LimitModifier` and `SampleOptions` write their 2.0 `limit_type` and `sample_rate` at
/// every storage version (with their defaults, `ROW_COUNT` and -1).
fn expected_in_2_0(expected: String) -> String {
    const PREFIX: &str = "Column with name ";
    const SUFFIX: &str = " already exists!";
    let expected = with_2_0_properties(expected);
    let Some(start) = expected.find(PREFIX).map(|position| position + PREFIX.len()) else {
        return expected;
    };
    let Some(length) = expected[start..].find(SUFFIX) else {
        return expected;
    };
    let name = &expected[start..start + length];
    format!(
        "{}\\\"{name}\\\"{}",
        &expected[..start],
        &expected[start + length..]
    )
}

/// Statements whose 2.0 output differs from the frozen one beyond `expected_in_2_0`.
const CHANGED_IN_2_0: &[(&str, &str)] = &[
    (
        // 2.0 writes a cast's target before v2.0.0 through `UnboundType::TryDefaultBind`, whose
        // ARRAY constructor rejects the size (1.5 kept the unbound type and failed to write it)
        "SELECT ([1,2,3]::INTEGER[3])::INTEGER[0];",
        r#"{"error":true,"error_type":"binder","error_message":"ARRAY type size must be at least 1"}"#,
    ),
    (
        // the 2.0.1 `legacy_parser` extension lowercases COPY option names
        // (`transform_copy.cpp`), as the PEG parser does
        "COPY test4 (a,c) FROM '{TEMP_DIR}/test4.csv' (FORMAT 'some_other_copy_function', FORMAT 'csv');",
        r#"{"error":true,"error_type":"parser","error_message":"Unexpected duplicate option \"format\""}"#,
    ),
    (
        "COPY test4 (a,c) FROM '{TEMP_DIR}/test4.csv' (FORMAT 'csv', FORMAT );",
        r#"{"error":true,"error_type":"parser","error_message":"Unexpected duplicate option \"format\""}"#,
    ),
];

fn with_2_0_properties(expected: String) -> String {
    fn add(value: &mut JsonValue) {
        match value {
            JsonValue::Object(entries) => {
                for (_, child) in entries.iter_mut() {
                    add(child);
                }
                let has =
                    |entries: &[(String, JsonValue)], key: &str| entries.iter().any(|(name, _)| name == key);
                if entries.iter().any(|(name, value)| {
                    name == "type" && matches!(value, JsonValue::Str(t) if t == "LIMIT_MODIFIER")
                }) {
                    entries.push(("limit_type".to_owned(), JsonValue::Str("ROW_COUNT".to_owned())));
                }
                if has(entries, "sample_size") && has(entries, "seed") && !has(entries, "sample_rate") {
                    entries.push(("sample_rate".to_owned(), JsonValue::Real(-1.0)));
                }
            }
            JsonValue::Array(items) => items.iter_mut().for_each(add),
            _ => {}
        }
    }
    if !expected.contains("\"LIMIT_MODIFIER\"") && !expected.contains("\"seed\"") {
        return expected;
    }
    let mut value = parse_json(&expected).expect("fixture JSON");
    add(&mut value);
    write_json(&value, false)
}

#[test]
fn reproduces_duckdb_json_serialize_sql() {
    let fixture = include_str!("fixtures/json_serialize_sql.jsonl");
    let mut checked = 0;
    let mut failures = Vec::new();
    for line in fixture.lines() {
        let row = parse_json(line).expect("fixture line is JSON");
        let sql = string_field(&row, "sql");
        let expected = CHANGED_IN_2_0
            .iter()
            .find(|(changed, _)| *changed == sql)
            .map_or_else(
                || expected_in_2_0(string_field(&row, "json")),
                |(_, json)| (*json).to_owned(),
            );
        let actual = legacy_serialize_sql(&sql, &fixture_options());
        if actual != expected {
            let at = actual
                .bytes()
                .zip(expected.bytes())
                .take_while(|(a, b)| a == b)
                .count();
            failures.push(format!(
                "{sql}\n  actual   {}\n  expected {}",
                &actual[at.saturating_sub(80)..(at + 80).min(actual.len())],
                &expected[at.saturating_sub(80)..(at + 80).min(expected.len())]
            ));
        }
        checked += 1;
    }
    assert!(
        failures.is_empty(),
        "{} of {checked} differ:\n{}",
        failures.len(),
        failures.join("\n")
    );
    assert!(checked > 300);
}
