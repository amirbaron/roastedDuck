//! Raw parser/`current_query` kernel outcomes from C++ DuckDB 2.0.1 (records written by
//! `tools/cpp-records`, `current-query`).
#[path = "../examples/native_current_query.rs"]
#[allow(dead_code, reason = "reuse oracle comparator")]
mod codec;
#[test]
fn current_query_matches_cpp_native_source() {
    let failures: Vec<String> = include_str!("data/native_current_query_2.0.1.tsv")
        .lines()
        .filter_map(|line| codec::compare(line).err())
        .map(|error| String::from_utf8_lossy(error.raw_message_bytes()).into_owned())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
