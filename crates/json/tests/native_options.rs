//! JSON option state and exact errors. The records were taken from C++ DuckDB 1.5.6; the COPY
//! flags, the scalar-argument diagnostics and the quoted keys follow what 2.0.1 reports.
#[path = "../examples/native_options.rs"]
#[allow(dead_code, reason = "reuse oracle comparison routine")]
mod codec;
#[test]
fn native_json_options_match_cpp() {
    for line in include_str!("data/native_options_2.0.1.tsv").lines() {
        codec::compare(line).unwrap();
    }
}
