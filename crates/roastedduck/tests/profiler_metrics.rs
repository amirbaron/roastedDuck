//! The profile's metrics are measured as DuckDB 2.0.1 measures them, or left out: none is
//! a constant standing in for a measurement.
#![allow(clippy::unwrap_used)]

use roastedduck::{Connection, Database, Result};

/// The JSON profile of `sql` with `tracked` metrics.
fn profile(connection: &mut Connection, tracked: &str, sql: &str) -> Result<serde_json::Value> {
    let path = std::env::temp_dir().join(format!(
        "roastedduck-profiler-metrics-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    connection.query("PRAGMA enable_profiling = 'json'")?;
    connection.query(format!("SET profiling_output = '{}'", path.display()))?;
    connection.query(format!("SET tracked_metrics = {tracked}"))?;
    connection.query(sql)?;
    connection.query("PRAGMA disable_profiling")?;
    let json = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).ok();
    Ok(serde_json::from_str(&json).unwrap())
}

/// `system.total_memory_allocated` counts what the query's operators allocate from the
/// buffer manager (`ClientBufferManager::TrackMemoryAllocation`), not the storage's own
/// segments.
#[test]
fn total_memory_allocated_counts_the_operators_allocations() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("SET threads = 4")?;
    let tracked = "['system.total_memory_allocated']";
    let created = profile(
        &mut connection,
        tracked,
        "CREATE TABLE t AS SELECT range AS id, hash(range) AS h FROM range(200000)",
    )?;
    assert_eq!(created["system"]["total_memory_allocated"], 0, "{created}");
    let grouped = profile(
        &mut connection,
        tracked,
        "SELECT id, count(*) FROM t GROUP BY id ORDER BY id LIMIT 3",
    )?;
    let allocated = grouped["system"]["total_memory_allocated"].as_u64().unwrap();
    assert!(allocated >= 256 * 1024, "{grouped}");
    Ok(())
}

/// `system.blocked_thread_time` is the time the query thread waited for one of the query's
/// tasks (`Executor::WaitForTask`).
#[test]
fn blocked_thread_time_is_the_time_spent_waiting() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("SET threads = 4")?;
    let result = profile(
        &mut connection,
        "['system.blocked_thread_time', 'query.total_time']",
        "SELECT count(*) FROM range(20000000) t(i) WHERE i % 7 = 3",
    )?;
    let blocked = result["system"]["blocked_thread_time"].as_f64().unwrap();
    let total = result["query"]["total_time"].as_f64().unwrap();
    assert!((0.0..=total).contains(&blocked), "{result}");
    Ok(())
}

/// `EXPLAIN ANALYZE` in the formats other than text shows each operator's estimated
/// cardinality next to its rows, as C++ 2.0.1 does (`"Estimated Cardinality": "200"`,
/// `est=200`).
#[test]
fn explain_analyze_formats_show_the_estimates() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("CREATE TABLE t AS SELECT range AS i FROM range(1000)")?;
    let plan = |connection: &mut Connection, format: &str| -> Result<String> {
        connection
            .query(format!("EXPLAIN (ANALYZE, FORMAT {format}) SELECT i FROM t WHERE i > 5"))?
            .value(1, 0)
            .to_varchar()
    };
    assert!(plan(&mut connection, "json")?.contains("\"Estimated Cardinality\": \"200\""));
    assert!(plan(&mut connection, "compact")?.contains("TABLE_SCAN (est=200, rows=994"));
    Ok(())
}

/// Optimizer timings are listed for the passes that ran, under their 2.0.1 names; a
/// disabled pass, or one roastedDuck does not have, is left out.
#[test]
fn optimizer_timings_are_listed_for_the_passes_that_ran() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("CREATE TABLE t AS SELECT range AS id FROM range(1000)")?;
    connection.query("SET disabled_optimizers = 'join_order'")?;
    let result = profile(
        &mut connection,
        "['optimizer.*']",
        "SELECT sum(id) FROM t WHERE id % 7 = 1 GROUP BY id % 3",
    )?;
    let optimizer = result["optimizer"].as_object().unwrap();
    assert!(optimizer.contains_key("filter_pushdown"), "{result}");
    assert!(optimizer.contains_key("aggregate_function_rewriter"), "{result}");
    assert!(optimizer.contains_key("regex_range"), "{result}");
    for absent in ["join_order", "compressed_materialization", "materialized_cte"] {
        assert!(!optimizer.contains_key(absent), "{absent}: {result}");
    }
    Ok(())
}
