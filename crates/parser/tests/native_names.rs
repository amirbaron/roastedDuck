//! Frozen C++ DuckDB 2.0.1 parse trees (binary wire at v0.10.2) and SQL renderings of
//! SELECTs with Unicode names, from the default PEG parser and from the `legacy_parser`
//! extension (records written by `tools/cpp-records`, `select peg` and `select legacy`).
use roastedduck_ast::{SqlStatement, SqlStatementKind};
use roastedduck_common::Result;
use roastedduck_serde::binary::BinarySerializer;
use roastedduck_serde::{SerializationOptions, Serializer};

fn decode(hex: &str) -> Vec<u8> {
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digit = |b| match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                _ => unreachable!(),
            };
            digit(pair[0]) * 16 + digit(pair[1])
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|&byte| {
            [
                b"0123456789abcdef"[usize::from(byte >> 4)],
                b"0123456789abcdef"[usize::from(byte & 15)],
            ]
        })
        .map(char::from)
        .collect()
}

/// The records `parse` does not reproduce: each is a SELECT whose wire and SQL rendering
/// must equal C++'s.
fn differences(records: &str, parse: fn(&str) -> Result<Vec<SqlStatement>>) -> (usize, Vec<String>) {
    let mut count = 0;
    let mut failures = Vec::new();
    for line in records.lines() {
        count += 1;
        let fields: Vec<_> = line.split('\t').collect();
        let bytes = decode(fields[1]);
        let statements = match std::str::from_utf8(&bytes).map(parse) {
            Ok(Ok(statements)) => statements,
            other => {
                failures.push(format!("{}: does not parse: {other:?}", fields[1]));
                continue;
            }
        };
        let [statement] = statements.as_slice() else {
            failures.push(format!("{}: not one statement", fields[1]));
            continue;
        };
        let SqlStatementKind::Select(select) = &statement.kind else {
            failures.push(format!("{}: not a SELECT", fields[1]));
            continue;
        };
        let mut writer = BinarySerializer::new(SerializationOptions {
            // The records are written at storage version v0.10.2.
            compatibility: roastedduck_serde::StorageCompatibility::from_index(
                roastedduck_serde::StorageVersion::V0_10_2,
            ),
            ..SerializationOptions::default()
        });
        writer.begin();
        if let Err(error) = (&mut writer as &mut dyn Serializer).write_property(100, "payload", select) {
            failures.push(format!("{}: {error}", fields[1]));
            continue;
        }
        writer.end();
        if writer.bytes() != decode(fields[2]).as_slice() {
            failures.push(format!("wire of {}: {}", fields[1], hex(writer.bytes())));
        }
        let sql = select.to_sql_bytes();
        if sql.as_bytes() != decode(fields[3]) {
            failures.push(format!("SQL of {}: {}", fields[1], hex(sql.as_bytes())));
        }
    }
    (count, failures)
}

#[test]
fn legacy_parser_name_wires_and_sql_match_cpp() {
    let (count, failures) = differences(
        include_str!("fixtures/native_names_2.0.1.tsv"),
        roastedduck_parser::legacy::parse,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(count, 8);
}

#[test]
fn peg_parser_name_wires_and_sql_match_cpp() {
    let (count, failures) = differences(
        include_str!("fixtures/native_names_peg_2.0.1.tsv"),
        roastedduck_parser::parse,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(count, 8);
}
