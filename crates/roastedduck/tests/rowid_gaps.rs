//! Row-id gaps (DuckDB 2.0.1): from storage version v2.0.0 on, a checkpoint drops a
//! fully deleted row group and the rows after it keep their row ids; the table stores the
//! row id the next append gets. Older storage versions number the row ids densely.
//! `scripts/storage-tests/cross_engine_v2.py` (gap cases) checks the same files against
//! C++ DuckDB 2.0.1 in both directions.
#![allow(clippy::unwrap_used)]

use roastedduck::{Config, Connection, Database};

/// The rows of a row group.
const ROW_GROUP: u64 = 122_880;

fn temp_path(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("roastedduck-rowid-gaps-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.db"));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}.wal", path.display()));
    path.to_string_lossy().into_owned()
}

fn open(path: &str) -> (Database, Connection) {
    let database = Database::open(path, &Config::default()).unwrap();
    let connection = database.connect().unwrap();
    (database, connection)
}

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap();
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    let value = result.value(column, row);
                    if value.is_null() {
                        "NULL".to_owned()
                    } else {
                        value.to_varchar().unwrap()
                    }
                })
                .collect()
        })
        .collect()
}

fn strings(values: &[&[&str]]) -> Vec<Vec<String>> {
    values
        .iter()
        .map(|row| row.iter().map(|value| (*value).to_owned()).collect())
        .collect()
}

/// A table of 300,000 rows (`j = i * 10`) whose first row group is deleted and
/// checkpointed away.
fn leading_gap(con: &mut Connection, table: &str) {
    con.query(table).unwrap();
    con.query("INSERT INTO t SELECT range, range * 10 FROM range(300000)")
        .unwrap();
    con.query("CHECKPOINT").unwrap();
    con.query(format!("DELETE FROM t WHERE i < {ROW_GROUP}")).unwrap();
    con.query("CHECKPOINT").unwrap();
}

#[test]
fn a_leading_gap_keeps_the_row_ids_after_it() {
    let path = temp_path("leading");
    {
        let (_database, mut con) = open(&path);
        leading_gap(&mut con, "CREATE TABLE t(i INTEGER PRIMARY KEY, j INTEGER)");
    }
    let (database, mut con) = open(&path);
    assert_eq!(
        rows(&mut con, "SELECT min(rowid), max(rowid), count(*) FROM t"),
        strings(&[&["122880", "299999", "177120"]])
    );
    // An index lookup and a filter find the row with its own values.
    assert_eq!(
        rows(&mut con, "SELECT rowid, i, j FROM t WHERE i = 130000"),
        strings(&[&["130000", "130000", "1300000"]])
    );
    assert_eq!(
        rows(&mut con, "SELECT rowid, i FROM t WHERE i = 200000"),
        strings(&[&["200000", "200000"]])
    );
    // There is no row in the gap.
    assert_eq!(
        rows(&mut con, "SELECT count(*) FROM t WHERE rowid < 122880"),
        strings(&[&["0"]])
    );
    assert_eq!(
        rows(&mut con, "SELECT i FROM t WHERE rowid IN (0, 122880) ORDER BY rowid"),
        strings(&[&["122880"]])
    );
    // Updates and deletes address the right rows.
    con.query("UPDATE t SET j = -1 WHERE i = 140000").unwrap();
    con.query("DELETE FROM t WHERE i = 150000").unwrap();
    assert_eq!(
        rows(&mut con, "SELECT i, j FROM t WHERE i IN (140000, 150000, 262880) ORDER BY i"),
        strings(&[&["140000", "-1"], &["262880", "2628800"]])
    );
    // Appends continue after the last row id, and the gap survives another checkpoint.
    con.query("INSERT INTO t VALUES (1, 10)").unwrap();
    assert_eq!(
        rows(&mut con, "SELECT rowid FROM t WHERE i = 1"),
        strings(&[&["300000"]])
    );
    con.query("CHECKPOINT").unwrap();
    drop(con);
    drop(database);
    let (_database, mut con) = open(&path);
    assert_eq!(
        rows(&mut con, "SELECT min(rowid), max(rowid), count(*) FROM t"),
        strings(&[&["122880", "300000", "177120"]])
    );
    assert_eq!(
        rows(&mut con, "SELECT rowid, j FROM t WHERE i IN (1, 140000) ORDER BY i"),
        strings(&[&["300000", "10"], &["140000", "-1"]])
    );
}

#[test]
fn wal_deletes_and_updates_address_row_ids_after_a_gap() {
    let path = temp_path("wal");
    {
        let (_database, mut con) = open(&path);
        leading_gap(&mut con, "CREATE TABLE t(i INTEGER, j INTEGER)");
        con.query("PRAGMA disable_checkpoint_on_shutdown").unwrap();
        con.query("SET checkpoint_threshold = '1TB'").unwrap();
        con.query("DELETE FROM t WHERE i = 130000").unwrap();
        con.query("UPDATE t SET j = -1 WHERE i = 140000").unwrap();
        con.query("INSERT INTO t VALUES (3, 30)").unwrap();
    }
    assert!(std::fs::metadata(format!("{path}.wal")).is_ok_and(|m| m.len() > 0));
    let (_database, mut con) = open(&path);
    assert_eq!(
        rows(
            &mut con,
            "SELECT rowid, i, j FROM t WHERE i IN (3, 130000, 140000, 252880, 262880) ORDER BY i"
        ),
        strings(&[
            &["300000", "3", "30"],
            &["140000", "140000", "-1"],
            &["252880", "252880", "2528800"],
            &["262880", "262880", "2628800"],
        ])
    );
    assert_eq!(rows(&mut con, "SELECT count(*) FROM t"), strings(&[&["177120"]]));
}

#[test]
fn older_storage_versions_number_row_ids_densely() {
    let path = temp_path("dense");
    let old_path = format!("{path}.v150.db");
    let _ = std::fs::remove_file(&old_path);
    let (_database, mut con) = open(&path);
    con.query(format!("ATTACH '{old_path}' AS old (STORAGE_VERSION 'v1.5.0')"))
        .unwrap();
    // Without indexes the row ids after the dropped row group move down.
    con.query("CREATE TABLE old.t(i INTEGER, j INTEGER)").unwrap();
    // An index keeps the row ids, so the deleted row group stays.
    con.query("CREATE TABLE old.u(i INTEGER PRIMARY KEY)").unwrap();
    for table in ["old.t(i, j) SELECT range, range * 10", "old.u SELECT range"] {
        con.query(format!("INSERT INTO {table} FROM range(300000)")).unwrap();
    }
    con.query("CHECKPOINT old").unwrap();
    con.query(format!("DELETE FROM old.t WHERE i < {ROW_GROUP}")).unwrap();
    con.query(format!("DELETE FROM old.u WHERE i < {ROW_GROUP}")).unwrap();
    con.query("CHECKPOINT old").unwrap();
    let check = |con: &mut Connection| {
        assert_eq!(
            rows(con, "SELECT min(rowid), max(rowid), count(*) FROM old.t"),
            strings(&[&["0", "177119", "177120"]])
        );
        assert_eq!(
            rows(con, "SELECT rowid, j FROM old.t WHERE i = 130000"),
            strings(&[&["7120", "1300000"]])
        );
        assert_eq!(
            rows(con, "SELECT min(rowid), max(rowid), count(*) FROM old.u"),
            strings(&[&["122880", "299999", "177120"]])
        );
    };
    check(&mut con);
    con.query("DETACH old").unwrap();
    con.query(format!("ATTACH '{old_path}' AS old")).unwrap();
    check(&mut con);
}
