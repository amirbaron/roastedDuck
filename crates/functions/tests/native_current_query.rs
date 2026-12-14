//! Raw parser/`current_query` kernel outcomes from C++ DuckDB 1.5.6, updated where the
//! 2.0.1 parser differs (it checks the query is UTF-8 and reads a NUL inside a comment).
#[path = "../examples/native_current_query.rs"]
#[allow(dead_code, reason = "reuse oracle comparator")]
mod codec;
#[test]
fn current_query_matches_cpp_native_source() {
    let failures: Vec<String> = include_str!("data/native_current_query_1.5.6.tsv")
        .lines()
        .filter_map(|line| codec::compare(line).err())
        .map(|error| String::from_utf8_lossy(error.raw_message_bytes()).into_owned())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
