//! Exact C++ outcomes for JSON function/cast name validation and output (recorded with 1.5.6;
//! a struct whose only member name is empty is a TUPLE in 2.0.1, which is a JSON array).
#[path = "../examples/native_names.rs"]
#[allow(dead_code, reason = "reuse the oracle CLI comparison routine")]
mod codec;
#[test]
fn native_json_names_match_cpp() {
    for line in include_str!("data/native_names_1.5.6.tsv").lines() {
        codec::compare(line).unwrap();
    }
}
