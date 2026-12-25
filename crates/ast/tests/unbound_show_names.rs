//! Frozen C++ records for both unbound-type wire encodings and native SHOW metadata.
#[path = "../examples/unbound_show_names.rs"]
#[allow(dead_code, reason = "reuse the oracle CLI comparison routine")]
mod codec;
#[test]
fn native_unbound_and_show_names_match_cpp() {
    let failures: Vec<String> = include_str!("data/unbound_show_names_2.0.1.tsv")
        .lines()
        .filter_map(|line| codec::compare(line).err())
        .map(|error| String::from_utf8_lossy(error.raw_message_bytes()).into_owned())
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
