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
/// Records C++ DuckDB 2.0.1 does not agree with yet, by kind and name (hex), and why. The
/// test fails when the differing records are not exactly these, so a fix shows up here.
const KNOWN_DIFFERENCES: &[(&str, &str, &str)] = &[
    // 2.0's TUPLE type: a STRUCT whose members are all unnamed is a TUPLE (M4).
    ("0", "", "TUPLE type"),
    ("2", "", "TUPLE type"),
    ("3", "", "TUPLE type"),
    ("4", "", "TUPLE type"),
    // 2.0 binds a UNION cast it cannot do to an error raised when a value is cast, and tries
    // the target's members first (`UnionImpossibleCast`, `BindToUnionMemberCast`; M4).
    ("1", "", "deferred UNION cast error"),
    ("1", "00", "deferred UNION cast error"),
    ("1", "ff", "deferred UNION cast error"),
    ("1", "636166e9", "deferred UNION cast error"),
    ("1", "610062", "deferred UNION cast error"),
    ("1", "53656c656374", "deferred UNION cast error"),
];

/// What roastedDuck gives for the record of `kind` and `name`: "OK", "OK:<value>" or the error.
fn outcome(
    set: &CastFunctionSet,
    kind: &str,
    name: ByteString,
) -> Result<String, Box<dyn std::error::Error>> {
    if kind == "0" || kind == "1" {
        let (source, target) = if kind == "0" {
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
        return Ok(match set.get_cast_function(&source, &target) {
            Ok(_) => "OK".to_owned(),
            Err(error) => hex(&error.to_bytes()),
        });
    }
    let (value, target) = match kind {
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
    Ok(match value.default_cast_as(&target) {
        Ok(value) => format!("OK:{}", hex(value.to_sql_string().as_bytes())),
        Err(error) => hex(&error.to_bytes()),
    })
}

/// C++ DuckDB 2.0.1's outcomes (records written by `tools/cpp-records`, `cast-names`).
#[test]
fn raw_name_cast_outcomes_match_cpp() -> Result<(), Box<dyn std::error::Error>> {
    let set = CastFunctionSet::new();
    let mut count = 0;
    let mut differing = Vec::new();
    for line in include_str!("data/raw_cast_names_2.0.1.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let actual = outcome(&set, fields[0], ByteString::from(decode(fields[1])))?;
        if actual != fields[2] {
            differing.push((fields[0].to_owned(), fields[1].to_owned(), actual));
        }
        count += 1;
    }
    assert_eq!(count, 30);
    let unexpected: Vec<_> = differing
        .iter()
        .filter(|(kind, name, _)| !KNOWN_DIFFERENCES.iter().any(|(k, n, _)| k == kind && n == name))
        .collect();
    assert!(
        unexpected.is_empty(),
        "records that differ from C++ 2.0.1: {unexpected:?}"
    );
    let fixed: Vec<_> = KNOWN_DIFFERENCES
        .iter()
        .filter(|(k, n, _)| !differing.iter().any(|(kind, name, _)| k == kind && n == name))
        .collect();
    assert!(
        fixed.is_empty(),
        "known differences that now match C++ 2.0.1: {fixed:?}"
    );
    Ok(())
}
