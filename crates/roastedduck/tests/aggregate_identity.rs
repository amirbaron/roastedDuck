//! Independent frozen C++ public plans and values: aliases, bind data, filters,
//! DISTINCT, grouped and window aggregates. Identical results alone missed the
//! duplicate states; exact complete physical plans check actual aggregate sharing.
#![allow(
    clippy::unwrap_used,
    reason = "Frozen oracle fixtures and diagnostic assertions"
)]
use roastedduck::{Database, Result};

/// Queries whose physical plan differs from C++ DuckDB 2.0.1's, all of them so far: 2.0.1 keeps
/// constant aggregate arguments (quantiles, separators, bounds) as projected inputs instead of
/// bind data, so equal aggregates with constants are no longer shared, and its plans show the
/// aggregates' estimated cardinality (M6, plan shapes). The test fails when the differing records
/// are not exactly the known ones, so a plan that starts to match shows up here.
const KNOWN_PLAN_DIFFERENCES: &[&str] = &[
    "int_alias",
    "double_alias",
    "decimal_alias",
    "date_alias",
    "bind_data_diff",
    "filter_alias",
    "filter_diff",
    "distinct_alias",
    "distinct_diff",
    "grouped_alias",
    "window_alias",
    "variance_alias",
    "kahan_alias",
    "export_states",
    "ordered_first_alias",
    "ordered_list_alias",
    "ordered_string_alias",
    "min_max_negative",
    "ordered_filter_negative",
    "avg_decimal_alias",
    "string_alias",
    "string_separator_diff",
    "bitstring_duplicate",
    "bitstring_bounds_diff",
    "approx_duplicate",
    "approx_quantile_diff",
    "reservoir_duplicate",
    "reservoir_size_diff",
    "arg_min_alias",
    "arg_max_alias",
    "arg_min_null_policy_diff",
    "quantile_numeric_equivalent",
    "quantile_desc_diff",
    "quantile_list_order_diff",
    "approx_list_duplicate",
    "approx_list_order_diff",
];

/// Queries whose values differ from C++ DuckDB 2.0.1's: the reservoir sample behind
/// `reservoir_quantile` picks other rows (M4).
const KNOWN_VALUE_DIFFERENCES: &[&str] = &["reservoir_duplicate", "reservoir_size_diff"];

/// roastedDuck's own plans of the queries in [`KNOWN_PLAN_DIFFERENCES`], pinned until its
/// plans are 2.0.1's (M6): with every plan known to differ from C++'s, a change in which
/// aggregates roastedDuck shares would otherwise go unnoticed. A plan that changes on purpose
/// is pinned again with `AGGREGATE_IDENTITY_PIN=1`, which rewrites this file.
const PINNED_PLANS: &str = include_str!("data/aggregate_identity_roastedduck_plans.tsv");
const PINNED_PLANS_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/data/aggregate_identity_roastedduck_plans.tsv"
);

#[test]
fn aggregate_sharing_matches_frozen_cpp_plans_and_values() -> Result<()> {
    let pin = std::env::var_os("AGGREGATE_IDENTITY_PIN").is_some();
    let pinned: std::collections::BTreeMap<&str, &str> = PINNED_PLANS
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .collect();
    let mut plans = Vec::new();
    let mut connection = Database::open_in_memory()?.connect()?;
    // C++ DuckDB 2.0.1's values, column names and plans with the `legacy_parser` extension
    // (records written by `tools/cpp-records`, `aggregate-identity`).
    connection.query("LOAD legacy_parser")?;
    connection.query("SET enable_legacy_parser = true")?;
    connection.query("CREATE TABLE src AS SELECT i%3 AS g,i AS v FROM range(20)r(i)")?;
    let mut differences = Vec::new();
    for line in include_str!("data/aggregate_identity_2.0.1.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [name, sql, expected_plan, expected_rows, expected_names] = fields.as_slice() else {
            panic!("invalid aggregate oracle fixture")
        };
        let result = connection.query(*sql)?;
        let rows: Vec<Vec<String>> = (0..result.row_count())
            .map(|row| {
                (0..result.column_count())
                    .map(|column| {
                        let value = result.value(column, row);
                        if value.is_null() {
                            "\0".to_owned()
                        } else {
                            value.to_varchar().unwrap()
                        }
                    })
                    .collect()
            })
            .collect();
        let expected: Vec<Vec<&str>> = expected_rows
            .split('\x1e')
            .map(|row| row.split('\x1f').collect())
            .collect();
        if rows != expected {
            eprintln!("{name} values\nACTUAL {rows:?}\nEXPECTED {expected:?}");
            differences.push(format!("{name} values"));
        }
        let names: Vec<&[u8]> = result
            .names()
            .iter()
            .map(roastedduck_common::ByteString::as_bytes)
            .collect();
        if names
            != expected_names
                .split('\x1f')
                .map(str::as_bytes)
                .collect::<Vec<_>>()
        {
            differences.push(format!("{name} column names"));
        }
        let plan = connection
            .query(format!("EXPLAIN(FORMAT JSON){sql}"))?
            .value(1, 0);
        let text = plan.as_str().unwrap().replace('\'', "''");
        let canonical = connection.query(format!("SELECT json('{text}')"))?.value(0, 0);
        let canonical = canonical.as_str().unwrap();
        if canonical != *expected_plan {
            eprintln!("{name} plan\nACTUAL {canonical}\nEXPECTED {expected_plan}");
            differences.push(format!("{name} plan"));
        }
        if KNOWN_PLAN_DIFFERENCES.contains(name) {
            plans.push(format!("{name}\t{canonical}\n"));
            if !pin && pinned.get(name) != Some(&canonical) {
                eprintln!(
                    "{name} pinned plan\nACTUAL {canonical}\nPINNED {}",
                    pinned.get(name).copied().unwrap_or("(none)")
                );
                differences.push(format!("{name} pinned plan"));
            }
        }
    }
    if pin {
        std::fs::write(PINNED_PLANS_PATH, plans.concat()).unwrap();
    }
    let known: Vec<String> = KNOWN_PLAN_DIFFERENCES
        .iter()
        .map(|name| format!("{name} plan"))
        .chain(
            KNOWN_VALUE_DIFFERENCES
                .iter()
                .map(|name| format!("{name} values")),
        )
        .collect();
    let mut sorted = differences.clone();
    sorted.sort();
    let mut known_sorted = known;
    known_sorted.sort();
    assert_eq!(
        sorted, known_sorted,
        "the records that differ from C++ 2.0.1 changed"
    );
    Ok(())
}
