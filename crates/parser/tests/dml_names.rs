//! C++ DuckDB 2.0.1 INSERT renderings, JOIN USING and COPY wires of raw names, with the
//! `legacy_parser` extension (records written by `tools/cpp-records`, `dml-names`).
#[path = "../examples/support/dml_names.rs"]
mod dml_names;
#[test]
fn native_statement_names_match_cpp() {
    let mut count = 0;
    let mut failures = Vec::new();
    for line in include_str!("fixtures/dml_names_2.0.1.tsv").lines() {
        if let Err(error) = dml_names::compare(line) {
            failures.push(String::from_utf8_lossy(error.raw_message_bytes()).into_owned());
        }
        count += 1;
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    assert_eq!(count, 24);
}
