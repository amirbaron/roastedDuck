//! Plans produced and deserialized independently by tools/plan-oracle.
#![allow(clippy::expect_used)]

use roastedduck_function::cast::CastFunctionSet;
use roastedduck_planner::{logical_plan_verifier, plan_serialization::deserialize_plan};
use roastedduck_serde::{SerializationOptions, binary::BinarySerializer};

fn decode(line: &str) -> Vec<u8> {
    assert_eq!(line.len() % 2, 0);
    (0..line.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&line[i..i + 2], 16).expect("hex byte"))
        .collect()
}

const FIXTURES: &str = include_str!("plans/duckdb-2.0.1.hex");
const QUERIES: &str = include_str!("plans/cases.sql");

fn cast_fixture() -> Vec<u8> {
    QUERIES
        .lines()
        .zip(FIXTURES.lines())
        .find_map(|(sql, hex)| (sql == "SELECT CAST(1 AS BIGINT)").then(|| decode(hex)))
        .expect("explicit cast fixture")
}

#[test]
fn cpp_plan_bytes_round_trip() {
    compare_plans(QUERIES, FIXTURES);
}

#[test]
fn projected_cpp_plan_bytes_round_trip() {
    compare_plans(
        include_str!("plans/projected.sql"),
        include_str!("plans/projected-2.0.1.hex"),
    );
}

fn compare_plans(cases: &str, fixtures: &str) {
    assert_eq!(cases.lines().count(), fixtures.lines().count());
    let casts = CastFunctionSet::new();
    let mut failures = Vec::new();
    for (query, line) in cases.lines().zip(fixtures.lines()) {
        let bytes = decode(line);
        let result = deserialize_plan(&bytes, &casts).and_then(|mut plan| {
            logical_plan_verifier::verify(&mut plan, true)?;
            BinarySerializer::serialize(&plan, SerializationOptions::default())
        });
        match result {
            Err(error) => failures.push(format!("{query}: {error}")),
            Ok(encoded) if encoded != bytes => {
                let at = encoded.iter().zip(&bytes).take_while(|(a, b)| a == b).count();
                let first = |data: &[u8]| format!("{:02x?}", &data[at..data.len().min(at + 14)]);
                failures.push(format!(
                    "{query} byte {at}: C++ {} Rust {}",
                    first(&bytes),
                    first(&encoded)
                ));
            }
            _ => {}
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn rejects_partial_or_concatenated_plans() {
    let casts = CastFunctionSet::new();
    let mut bytes = decode(FIXTURES.lines().next().unwrap());
    for end in 0..bytes.len() {
        assert!(deserialize_plan(&bytes[..end], &casts).is_err(), "end {end}");
    }
    bytes.push(0);
    assert!(deserialize_plan(&bytes, &casts).is_err());
}

#[test]
fn old_storage_target_uses_legacy_cast_and_omits_range_length() {
    use roastedduck_serde::{StorageCompatibility, StorageVersion};

    let bytes = cast_fixture();
    let casts = CastFunctionSet::new();
    let plan = deserialize_plan(&bytes, &casts).unwrap();
    let options = SerializationOptions {
        compatibility: StorageCompatibility::from_index(StorageVersion::V1_5_0),
        ..SerializationOptions::default()
    };
    let legacy = BinarySerializer::serialize(&plan, options.clone()).unwrap();
    assert_ne!(legacy, bytes);
    let restored = deserialize_plan(&legacy, &casts).unwrap();
    assert_eq!(restored.types, plan.types);
    assert_eq!(restored.expressions[0].query_location_length, 0);
    assert!(plan.expressions[0].query_location_length > 0);
    assert_eq!(BinarySerializer::serialize(&restored, options).unwrap(), legacy);
}

#[test]
fn refuses_to_discard_unknown_function_data() {
    let bytes = cast_fixture();
    let pos = bytes.windows(6).position(|s| s == b"__cast").unwrap();
    let mut altered = bytes;
    altered[pos..pos + 6].copy_from_slice(b"absent");
    let error = deserialize_plan(&altered, &CastFunctionSet::new()).unwrap_err();
    assert_eq!(error.kind(), roastedduck_common::ErrorKind::NotImplemented);
}
