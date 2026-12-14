//! Deeply nested statements end in DuckDB's `max_expression_depth` error, never in a
//! stack overflow, whatever the nesting form; tests run on 2 MiB test threads.
#![allow(clippy::unwrap_used)]

use roastedduck_parser::peg::{STACK_PER_PARSE_LEVEL, statement_tree_depths};
use roastedduck_parser::{ParserOptions, parse};

const DEPTH_ERROR: &str = "Max expression depth limit of 1000 exceeded";

fn case_nest(levels: usize) -> String {
    format!(
        "SELECT {}1{};",
        "CASE WHEN true THEN ".repeat(levels),
        " END".repeat(levels)
    )
}

#[test]
fn nesting_without_brackets_hits_the_depth_limit() {
    // The reviewer's case30k.sql: 720 KB of nested CASE without a bracket.
    for (name, query) in [
        ("case", case_nest(30_000)),
        ("not", format!("SELECT {}true;", "NOT ".repeat(100_000))),
        ("minus", format!("SELECT {}1;", "- ".repeat(100_000))),
        ("cast", format!("SELECT 1{};", "::INT".repeat(100_000))),
        ("parens", format!("SELECT {}1{};", "(".repeat(100_000), ")".repeat(100_000))),
        ("subquery", format!("SELECT {}1{};", "(SELECT ".repeat(20_000), ")".repeat(20_000))),
    ] {
        let error = parse(&query).unwrap_err().to_string();
        assert!(error.contains(DEPTH_ERROR), "{name}: {error}");
    }
}

#[test]
fn nesting_within_the_limit_parses_on_a_small_stack() {
    // Deeper than a test thread's 2 MiB hold: transformed on a stack of its own.
    let query = case_nest(900);
    let depth = statement_tree_depths(&query, &ParserOptions::default()).unwrap()[0];
    assert!(depth * STACK_PER_PARSE_LEVEL > 2 * 1024 * 1024);
    let statements = parse(&query).unwrap();
    assert_eq!(statements.len(), 1);
    assert_eq!(statements[0].depth.parse_tree, depth);
    // The CASEs and the select list entry around them.
    assert_eq!(statements[0].depth.expressions, 901);
}

#[test]
fn ordinary_statements_parse_on_the_callers_stack() {
    // TPC-H's queries transform on a 512 KiB stack.
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tpch/queries");
    let mut deepest = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let query = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        for depth in statement_tree_depths(&query, &ParserOptions::default()).unwrap() {
            deepest = deepest.max(depth);
        }
    }
    assert!(
        deepest > 0 && deepest * STACK_PER_PARSE_LEVEL <= 512 * 1024,
        "deepest TPC-H statement: {deepest}"
    );
}
