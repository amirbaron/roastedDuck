//! A materialised CTE's working table is buffer-managed (DuckDB 2.0.1's `PhysicalCTE` keeps it in
//! a `ColumnDataCollection`): it counts against `memory_limit` and spills to the temporary
//! directory, so the process stays near the limit however large the CTE. The decorrelated
//! plans of the delim-join CTE rewriter send every delim join's outer side through it.
//!
//! Each workload runs in a child process (this test binary, re-run on one test), which reports
//! its own peak resident set size; the parent checks it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::process::Command;

use roastedduck::{Database, Value};

/// The child's marker and the workload it runs.
const CHILD: &str = "ROASTEDDUCK_CTE_MEMORY_CHILD";
const LIMIT_MIB: u64 = 256;

/// The peak resident set size of this process, in bytes (`getrusage`).
fn peak_rss() -> u64 {
    // SAFETY: `usage` is a valid out-pointer for the duration of the call.
    let usage = unsafe {
        let mut usage = std::mem::zeroed::<libc::rusage>();
        assert_eq!(libc::getrusage(libc::RUSAGE_SELF, &raw mut usage), 0);
        usage
    };
    let maxrss = u64::try_from(usage.ru_maxrss).unwrap();
    // macOS reports bytes, Linux KiB.
    if cfg!(target_os = "macos") {
        maxrss
    } else {
        maxrss * 1024
    }
}

/// Runs `workload` in a child process; returns its peak resident set size in bytes.
fn child_peak_rss(test: &str, workload: &str) -> u64 {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, workload)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "child failed:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The test harness prints the test's name on the same line.
    stdout
        .split("PEAK_RSS=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("child reported no peak RSS:\n{stdout}"))
        .parse()
        .unwrap()
}

/// The child: runs `workload`'s queries under the memory limit, checks the answers, reports
/// its peak RSS.
fn run_child(workload: &str) {
    let directory = std::env::temp_dir().join(format!("roastedduck-cte-memory-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let database = Database::open(
        directory.join("cte.db").to_string_lossy().as_bytes(),
        &roastedduck::Config::default(),
    )
    .unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(format!(
            "SET memory_limit = '{LIMIT_MIB}MB'; SET threads = 4; SET temp_directory = '{}'; \
             SET max_temp_directory_size = '8GB'",
            directory.join("spill").display()
        ))
        .unwrap();
    let (query, expected) = match workload {
        // About 1.3 GB of rows, read twice.
        "materialized" => (
            "WITH c AS MATERIALIZED (SELECT range AS i, repeat('x', 100) || range::VARCHAR AS s FROM range(10000000)) \
             SELECT (SELECT count(*) FROM c), (SELECT max(length(s)) FROM c), 0",
            [Value::bigint(10_000_000), Value::bigint(107), Value::integer(0)],
        ),
        // A subquery correlated on columns of two outer tables (the review's TPC-H `ctemem3` shape):
        // the delim-join CTE rewriter materialises the outer side, rows of about 400 bytes.
        "decorrelated" => {
            connection
                .query(
                    "CREATE TABLE l AS SELECT range AS k, range % 50000 AS p, (range // 50000) % 20 AS q, \
                     range % 250000 AS o, repeat('c', 200) || range::VARCHAR AS comment FROM range(1000000); \
                     CREATE TABLE o AS SELECT range AS o, range % 2500 AS d, repeat('o', 200) || range::VARCHAR \
                     AS comment FROM range(250000); CHECKPOINT",
                )
                .unwrap();
            (
                "SELECT count(*), max(length(l.comment)), max(length(o.comment)) FROM l, o WHERE l.o = o.o AND \
                 l.q > (SELECT avg(l2.q) FROM l l2 WHERE l2.p = l.p AND l2.k % 2500 < o.d + 300)",
                [Value::bigint(500_000), Value::bigint(206), Value::bigint(206)],
            )
        }
        other => panic!("unknown workload {other}"),
    };
    let result = connection.query(query).unwrap();
    assert_eq!(
        [result.value(0, 0), result.value(1, 0), result.value(2, 0)],
        expected
    );
    drop(result);
    drop(connection);
    drop(database);
    let _ = std::fs::remove_dir_all(&directory);
    println!("PEAK_RSS={}", peak_rss());
}

fn check(test: &str, workload: &str) {
    if let Ok(workload) = std::env::var(CHILD) {
        run_child(&workload);
        return;
    }
    let peak = child_peak_rss(test, workload);
    let mib = peak / (1024 * 1024);
    // The working table alone is several times the limit; the process stays within a small
    // factor of it (the limit covers buffer-managed memory, not the binary, threads' stacks
    // and allocator slack).
    assert!(
        mib < 2 * LIMIT_MIB + 128,
        "{workload}: peak RSS {mib} MiB under memory_limit = {LIMIT_MIB}MB"
    );
}

#[test]
fn materialized_cte_spills_under_the_memory_limit() {
    check("materialized_cte_spills_under_the_memory_limit", "materialized");
}

#[test]
fn decorrelated_outer_side_spills_under_the_memory_limit() {
    check(
        "decorrelated_outer_side_spills_under_the_memory_limit",
        "decorrelated",
    );
}
