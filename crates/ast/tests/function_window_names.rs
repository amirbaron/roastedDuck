//! Frozen C++ metadata wire and SQL for native function/window/collation/LOAD names.
#[path = "../examples/function_window_names.rs"]
#[allow(dead_code, reason = "reuse the oracle CLI comparison routine")]
mod codec;
#[test]
fn native_function_window_names_match_cpp() {
    let failures: Vec<String> = include_str!("data/function_window_names_1.5.6.tsv")
        .lines()
        .filter_map(|line| codec::compare(line).err())
        .map(|error| String::from_utf8_lossy(error.raw_message_bytes()).into_owned())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
