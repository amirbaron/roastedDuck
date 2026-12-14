//! `json_serialize_sql` output of DuckDB 2.0.1 for statements covering most parse-tree
//! node kinds (`tests/fixtures/json_serialize_sql.jsonl`): reading it and writing it back
//! must reproduce DuckDB's text exactly, with every option set, and so must a trip
//! through the binary format. The output of DuckDB 1.5.6 for the same statements
//! (`json_serialize_sql_1.5.6.jsonl`) must still read (`json_deserialize_sql`).

#![cfg(test)]

use roastedduck_ast::SelectStatement;
use roastedduck_ast::json::{JsonSerializeOptions, deserialize_statements, serialize_statements};
use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
use roastedduck_serde::json::{JsonOptions, JsonValue, parse_json};
use roastedduck_serde::{SerializationOptions, StorageCompatibility};

struct Fixture {
    sql: String,
    json: String,
    json_skip: String,
    json_pretty: Option<String>,
}

fn string_field(row: &JsonValue, key: &str) -> Option<String> {
    match row.get(key) {
        Some(JsonValue::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn fixtures(text: &str) -> Vec<Fixture> {
    text.lines()
        .map(|line| {
            let row = parse_json(line).expect("fixture line is JSON");
            Fixture {
                sql: string_field(&row, "sql").expect("sql"),
                json: string_field(&row, "json").expect("json"),
                json_skip: string_field(&row, "json_skip").expect("json_skip"),
                json_pretty: string_field(&row, "json_pretty"),
            }
        })
        .collect()
}

/// The options the frozen output was produced with: `json_serialize_sql`'s defaults
/// (DuckDB 2.0.1's default storage version, v2.0.0).
fn fixture_options() -> JsonSerializeOptions {
    JsonSerializeOptions::default()
}

fn binary_round_trip(
    statements: &[SelectStatement],
    compatibility: StorageCompatibility,
) -> Vec<SelectStatement> {
    let options = SerializationOptions {
        compatibility,
        ..SerializationOptions::default()
    };
    statements
        .iter()
        .map(|statement| {
            let bytes = BinarySerializer::serialize(statement, options.clone()).expect("serializes");
            BinaryDeserializer::deserialize(&bytes).expect("deserializes")
        })
        .collect()
}

#[test]
fn reproduces_duckdb_json_exactly() {
    let skip = JsonSerializeOptions {
        json: JsonOptions {
            skip_null: true,
            skip_empty: true,
            skip_default: true,
        },
        ..fixture_options()
    };
    let pretty = JsonSerializeOptions {
        format: true,
        ..fixture_options()
    };
    for fixture in fixtures(include_str!("fixtures/json_serialize_sql.jsonl")) {
        let statements =
            deserialize_statements(&fixture.json).unwrap_or_else(|e| panic!("{}: {e}", fixture.sql));
        let default = serialize_statements(&statements, &fixture_options()).expect("serializes");
        assert_eq!(default, fixture.json, "{}", fixture.sql);
        let reduced = serialize_statements(&statements, &skip).expect("serializes");
        assert_eq!(reduced, fixture.json_skip, "{}", fixture.sql);
        if let Some(expected) = &fixture.json_pretty {
            let formatted = serialize_statements(&statements, &pretty).expect("serializes");
            assert_eq!(&formatted, expected, "{}", fixture.sql);
        }
        for compatibility in [StorageCompatibility::default(), StorageCompatibility::latest()] {
            let read = binary_round_trip(&statements, compatibility);
            let again = serialize_statements(&read, &fixture_options()).expect("serializes");
            assert_eq!(again, fixture.json, "binary round trip of {}", fixture.sql);
        }
    }
}

/// DuckDB 1.5.6's output reads into the same statements DuckDB 2.0.1 parses, up to what
/// the 1.5 format does not keep (literal text, query location lengths, ...): writing what
/// was read at v1.5.0 and reading that again is stable.
#[test]
fn reads_duckdb_1_5_json() {
    let legacy = JsonSerializeOptions {
        compatibility: StorageCompatibility::from_version_name("v1.5.0").expect("v1.5.0 is a known version"),
        ..JsonSerializeOptions::default()
    };
    for fixture in fixtures(include_str!("fixtures/json_serialize_sql_1.5.6.jsonl")) {
        let statements =
            deserialize_statements(&fixture.json).unwrap_or_else(|e| panic!("{}: {e}", fixture.sql));
        let written = serialize_statements(&statements, &legacy).expect("serializes");
        let again = deserialize_statements(&written).unwrap_or_else(|e| panic!("{}: {e}", fixture.sql));
        assert_eq!(
            serialize_statements(&again, &legacy).expect("serializes"),
            written,
            "{}",
            fixture.sql
        );
    }
}

#[test]
fn reports_errors_like_json_deserialize_sql() {
    let error = deserialize_statements("{").unwrap_err();
    assert_eq!(error.to_string(), "Parser Error: Could not parse json");
    let error =
        deserialize_statements(r#"{"error":true,"error_type":"parser","error_message":"oops"}"#).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Parser Error: Error parsing json: parser: oops"
    );
    let error = deserialize_statements(r#"{"error":false,"statements":[]}"#).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Parser Error: Error parsing json: no statements"
    );
    let error = deserialize_statements(r#"{"error":false,"statements":[{"node":{"type":"SELECT_NODE"}}]}"#)
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        r#"Parser Error: Expected but did not find property 'cte_map' in json object: '{"type":"SELECT_NODE"}'"#
    );
}
