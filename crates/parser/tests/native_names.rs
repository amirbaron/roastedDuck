//! Frozen C++ parser AST bytes and original SQL rendering, including Unicode names (the
//! renderings follow DuckDB 2.0.1, which prints built-in type names unquoted).
use roastedduck_ast::SqlStatementKind;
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
#[test]
fn parsed_name_wires_and_sql_match_cpp() -> Result<(), Box<dyn std::error::Error>> {
    let mut count = 0;
    let mut failures = Vec::new();
    for line in include_str!("fixtures/native_names_1.5.6.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let bytes = decode(fields[1]);
        let statements = roastedduck_parser::legacy::parse(std::str::from_utf8(&bytes)?)?;
        let [statement] = statements.as_slice() else {
            return Err("expected one statement".into());
        };
        let SqlStatementKind::Select(select) = &statement.kind else {
            return Err("expected SELECT".into());
        };
        let mut writer = BinarySerializer::new(SerializationOptions {
            // The frozen C++ records are DuckDB 1.5.6's default: storage version v0.10.2.
            compatibility: roastedduck_serde::StorageCompatibility::from_index(
                roastedduck_serde::StorageVersion::V0_10_2,
            ),
            ..SerializationOptions::default()
        });
        writer.begin();
        (&mut writer as &mut dyn Serializer).write_property(100, "payload", select)?;
        writer.end();
        assert_eq!(writer.bytes(), decode(fields[2]));
        let sql = select.to_sql_bytes();
        if sql.as_bytes() != decode(fields[3]) {
            let hex: String = sql
                .as_bytes()
                .iter()
                .flat_map(|&byte| {
                    [
                        b"0123456789abcdef"[usize::from(byte >> 4)],
                        b"0123456789abcdef"[usize::from(byte & 15)],
                    ]
                })
                .map(char::from)
                .collect();
            failures.push(format!("SQL of {}: {hex}", fields[1]));
        }
        count += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(count, 8);
    Ok(())
}
