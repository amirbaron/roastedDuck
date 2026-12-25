//! Native SQL entry point checked against independent frozen C++ records.
#[path = "../examples/support/error_json.rs"]
mod error_json;
#[path = "../examples/support/native_queries.rs"]
mod queries;
#[path = "../examples/support/native_statements.rs"]
mod statements;

/// The records `compare` rejects, with its reason.
fn failures(records: &str, compare: fn(&str) -> roastedduck_common::Result<()>) -> Vec<String> {
    records
        .lines()
        .filter_map(|line| {
            compare(line).err().map(|error| {
                let key = line.split('\t').nth(1).unwrap_or_default();
                format!("{key}: {}", String::from_utf8_lossy(error.raw_message_bytes()))
            })
        })
        .collect()
}

#[test]
fn raw_select_names_and_errors_match_cpp() {
    let failures = failures(include_str!("fixtures/raw_queries_2.0.1.tsv"), queries::compare);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
#[test]
fn native_statement_codecs_source_and_copy_keys_match_cpp() {
    let failures = failures(
        include_str!("fixtures/raw_statements_2.0.1.tsv"),
        statements::compare,
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
