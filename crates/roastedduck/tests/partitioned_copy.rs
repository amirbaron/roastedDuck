//! `COPY ... TO` with `PARTITION_BY`: how its threads work together.
#![allow(clippy::unwrap_used)]

use roastedduck::{Config, Database};

/// A flush needs the rows of every thread, also of one that is blocked in its source: here in
/// a hash join that spilled, which waits for the threads that wait for the flush. (DuckDB
/// 2.0.1 hangs.)
#[test]
fn a_flush_does_not_wait_for_a_thread_blocked_in_its_source() {
    let directory = std::env::temp_dir().join(format!("roastedduck-partitioned-copy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let database = Database::open(":memory:", &Config::default()).unwrap();
    let mut con = database.connect().unwrap();
    con.query(
        "CREATE TABLE big AS SELECT i, i % 3 AS s, repeat('z', (i % 40)::INT) AS pay FROM range(1000000) r(i)",
    )
    .unwrap();
    for setting in [
        "threads = 4",
        "preserve_insertion_order = false",
        "partitioned_write_flush_threshold = 1",
        "debug_force_external = true",
        "memory_limit = '100MB'",
    ] {
        con.query(format!("SET {setting}")).unwrap();
    }
    con.query(format!(
        "SET temp_directory = '{}'",
        directory.join("spill").display()
    ))
    .unwrap();
    for round in 0..3 {
        let target = directory.join(format!("out{round}"));
        con.query(format!(
            "COPY (WITH c AS MATERIALIZED (FROM big) SELECT c.* FROM c JOIN (SELECT i AS j FROM c) q ON c.i = q.j) TO '{}'
             (FORMAT csv, HEADER, PARTITION_BY (s))",
            target.display()
        ))
        .unwrap();
        let result = con
            .query(format!(
                "SELECT count(*) = 1000000 AND count(DISTINCT i) = 1000000 AND sum(length(pay)) = 19500000
                 FROM read_csv('{}/**/*.csv', hive_partitioning = true)",
                target.display()
            ))
            .unwrap();
        assert_eq!(result.value(0, 0).to_varchar().unwrap(), "true");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}
