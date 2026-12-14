//! Native C++ cast outcomes for raw STRUCT/UNION member names.
use roastedduck_common::ByteString;
use roastedduck_function::cast::{CastFunctionSet, ValueCast};
use roastedduck_types::{LogicalType, Value};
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
/// The records are DuckDB 1.5.6's, with the renderings 2.0.1 changed (empty member names
/// print as `""`, `KeywordHelper::RequiresQuotesForPrinting`).
#[test]
fn raw_name_cast_outcomes_match_cpp() -> Result<(), Box<dyn std::error::Error>> {
    let set = CastFunctionSet::new();
    let mut count = 0;
    let mut failures = Vec::new();
    for line in include_str!("data/raw_cast_names_1.5.6.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let name = ByteString::from(decode(fields[1]));
        let error = if fields[0] == "0" || fields[0] == "1" {
            let (source, target) = if fields[0] == "0" {
                (
                    LogicalType::struct_type(vec![(name.clone(), LogicalType::INTEGER)]),
                    LogicalType::struct_type(vec![
                        (name.clone(), LogicalType::INTEGER),
                        (name, LogicalType::INTEGER),
                    ]),
                )
            } else {
                let mut other = name.clone();
                other.push_bytes("_other");
                (
                    LogicalType::union_type(vec![(name, LogicalType::INTEGER)]),
                    LogicalType::union_type(vec![(other, LogicalType::INTEGER)]),
                )
            };
            let Err(error) = set.get_cast_function(&source, &target) else {
                return Err("C++ rejected a cast accepted by Rust".into());
            };
            error
        } else {
            let (value, target) = match fields[0] {
                "2" => (
                    Value::struct_value(vec![(name, Value::integer(42))]),
                    LogicalType::INTEGER,
                ),
                "3" => (
                    Value::varchar("not_a_struct"),
                    LogicalType::struct_type(vec![(name, LogicalType::INTEGER)]),
                ),
                "4" => (
                    Value::struct_value(vec![("existing".into(), Value::integer(42))])
                        .default_cast_as(&LogicalType::variant())?,
                    LogicalType::struct_type(vec![(name, LogicalType::INTEGER)]),
                ),
                _ => return Err("unknown cast case".into()),
            };
            let outcome = value.default_cast_as(&target);
            if let Some(expected) = fields[2].strip_prefix("OK:") {
                let actual = outcome?;
                if actual.to_sql_string().as_bytes() != decode(expected) {
                    failures.push(format!(
                        "LINE {count} FIELD 2: OK:{}",
                        hex(actual.to_sql_string().as_bytes())
                    ));
                }
                count += 1;
                continue;
            }
            let Err(error) = outcome else {
                return Err("C++ rejected a value cast accepted by Rust".into());
            };
            error
        };
        assert_ne!(fields[2], "OK");
        if error.to_bytes() != decode(fields[2]) {
            failures.push(format!("LINE {count} FIELD 2: {}", hex(&error.to_bytes())));
        }
        count += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(count, 30);
    Ok(())
}
