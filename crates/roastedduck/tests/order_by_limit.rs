//! `ORDER BY ... LIMIT ... OFFSET` leaves out row groups by their statistics. Deletes and
//! updates leave the statistics wider than the values, and other connections append row groups
//! at any time; neither may lose rows. DuckDB 2.0.1 fails here (`conformance/divergences.md`),
//! so these cannot be sqllogictest regressions.
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use roastedduck::{Config, Connection, Database, Result, Value};

/// A connection to a database whose tables have small row groups.
fn connect(name: &str) -> Result<(Database, Connection)> {
    let path = std::env::temp_dir().join(format!("roastedduck-order-{}-{name}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let database = Database::open(":memory:", &Config::default())?;
    let mut con = database.connect()?;
    con.query(format!("ATTACH '{}' AS d (ROW_GROUP_SIZE 2048)", path.display()))?;
    con.query("USE d")?;
    // The file stays usable, and does not outlive the test.
    #[cfg(unix)]
    let _ = std::fs::remove_file(&path);
    Ok((database, con))
}

fn column(con: &mut Connection, sql: &str) -> Result<Vec<Option<i64>>> {
    let result = con.query(sql)?;
    Ok((0..result.row_count())
        .map(|row| result.value(0, row).as_i64())
        .collect())
}

/// Every way to order `t.id`, with limits and offsets around the row group size, against the
/// sorted column.
fn check_every_order(con: &mut Connection) -> Result<()> {
    let rows = column(con, "SELECT id FROM t")?;
    for order in ["ASC", "DESC"] {
        for nulls in ["FIRST", "LAST"] {
            let mut sorted = rows.clone();
            sorted.sort_by(|a, b| {
                let by_null = a.is_none().cmp(&b.is_none());
                let by_value = if order == "ASC" { a.cmp(b) } else { b.cmp(a) };
                (if nulls == "LAST" {
                    by_null
                } else {
                    by_null.reverse()
                })
                .then(by_value)
            });
            for limit in [1, 2, 3, 2048, 2049] {
                for offset in [0, 1, 2047, 2048, 4096] {
                    let sql = format!(
                        "SELECT id FROM t ORDER BY id {order} NULLS {nulls} LIMIT {limit} OFFSET {offset}"
                    );
                    let expected: Vec<_> = sorted.iter().skip(offset).take(limit).copied().collect();
                    assert!(column(con, &sql)? == expected, "{sql}");
                }
            }
        }
    }
    Ok(())
}

#[test]
fn deleted_and_updated_bounds_do_not_count_as_rows() -> Result<()> {
    let (_database, mut con) = connect("bounds")?;
    let overlapping = "INSERT INTO t SELECT i FROM range(0, 2048) r(i);
         INSERT INTO t SELECT i FROM range(1500, 3548) r(i);
         INSERT INTO t SELECT i FROM range(3000, 5048) r(i);";
    let nullable = "INSERT INTO t SELECT CASE WHEN i % 2 = 0 THEN i END FROM range(0, 2048) r(i);
         INSERT INTO t SELECT CASE WHEN i % 2 = 0 THEN i END FROM range(2048, 4096) r(i);";
    for (rows, change) in [
        (overlapping, "DELETE FROM t WHERE id > 3100 AND rowid >= 4096"),
        (
            overlapping,
            "DELETE FROM t WHERE id < 1700 AND rowid BETWEEN 2048 AND 4095",
        ),
        (
            overlapping,
            "UPDATE t SET id = 0 WHERE id > 1600 AND rowid >= 2048",
        ),
        (
            overlapping,
            "UPDATE t SET id = NULL WHERE id > 1600 AND rowid >= 2048",
        ),
        (nullable, "DELETE FROM t WHERE id IS NOT NULL AND rowid >= 2048"),
        (nullable, "DELETE FROM t WHERE id IS NULL"),
        // Row groups with the same first value.
        (
            "INSERT INTO t SELECT 5 FROM range(4096);
             INSERT INTO t SELECT CASE WHEN i = 0 THEN 4 ELSE 1 END FROM range(2048) r(i);
             INSERT INTO t SELECT CASE WHEN i = 0 THEN 3 ELSE 0 END FROM range(2048) r(i);",
            "SELECT 42",
        ),
    ] {
        con.query("CREATE OR REPLACE TABLE t(id BIGINT)")?;
        con.query(rows)?;
        // As a transaction sees its own change, as others see it, and from the file.
        con.query("BEGIN")?;
        con.query(change)?;
        check_every_order(&mut con)?;
        con.query("COMMIT")?;
        check_every_order(&mut con)?;
        con.query("CHECKPOINT d")?;
        check_every_order(&mut con)?;
    }
    Ok(())
}

/// The newest rows, while another connection appends newer ones.
#[test]
fn appended_row_groups_do_not_end_or_shift_the_scan() -> Result<()> {
    const BATCH: i64 = 3000;
    const OFFSET: i64 = 20_000;
    let (database, mut con) = connect("appends")?;
    con.query("SET threads = 4")?;
    con.query("CREATE TABLE t AS SELECT i AS id FROM range(60000) r(i)")?;
    let newest = AtomicI64::new(59_999);
    let done = AtomicBool::new(false);
    let connect = || -> Result<Connection> {
        let mut con = database.connect()?;
        con.query("USE d")?;
        Ok(con)
    };
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| -> Result<()> {
            let append = || -> Result<()> {
                let mut con = connect()?;
                for _ in 0..500 {
                    let first = newest.load(Ordering::Acquire) + 1;
                    con.query(format!(
                        "INSERT INTO t SELECT i FROM range({first}, {}) r(i)",
                        first + BATCH
                    ))?;
                    newest.store(first + BATCH - 1, Ordering::Release);
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            };
            let result = append();
            done.store(true, Ordering::Release);
            result
        });
        let readers: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(|| -> Result<()> {
                    let mut con = connect()?;
                    while !done.load(Ordering::Acquire) {
                        let committed = newest.load(Ordering::Acquire);
                        let rows = column(&mut con, "SELECT id FROM t ORDER BY id DESC LIMIT 5")?;
                        let first = rows.first().copied().flatten().unwrap_or(-1);
                        assert!(first >= committed, "{rows:?} after {committed}");
                        assert!(rows == (0..5).map(|i| Some(first - i)).collect::<Vec<_>>());

                        con.query("BEGIN")?;
                        // The filter keeps this from being read from the statistics.
                        let last = column(&mut con, "SELECT max(id) FROM t WHERE id % 1 = 0")?;
                        let sql = format!("SELECT id FROM t ORDER BY id DESC LIMIT 1 OFFSET {OFFSET}");
                        let row = column(&mut con, &sql)?;
                        con.query("COMMIT")?;
                        assert_eq!(row, [last[0].map(|last| last - OFFSET)]);
                    }
                    Ok(())
                })
            })
            .collect();
        for reader in readers {
            reader.join().unwrap()?;
        }
        writer.join().unwrap()
    })?;
    assert_eq!(
        con.query("SELECT count(*) = max(id) + 1 FROM t")?.value(0, 0),
        Value::boolean(true)
    );
    Ok(())
}
