//! Database files: data written by checkpoints is there after reopening.
#![allow(clippy::unwrap_used)]

use roastedduck::{Config, Connection, Database, Streaming};

/// A fresh database path in the temporary directory.
fn temp_path(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("roastedduck-persistence-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("{name}.db"));
    let _ = std::fs::remove_file(&path);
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

#[test]
fn tables_survive_a_restart() {
    let path = temp_path("tables");
    let big = "x".repeat(10_000);
    {
        let (_database, mut con) = open(&path);
        con.query("CREATE TABLE t(i INTEGER PRIMARY KEY, s VARCHAR, d DOUBLE, b BOOLEAN)")
            .unwrap();
        con.query(format!(
            "INSERT INTO t VALUES (1, 'a', 1.5, true), (2, NULL, NULL, false), (3, '{big}', -2.0, NULL)"
        ))
        .unwrap();
        con.query("CREATE SCHEMA s").unwrap();
        con.query("CREATE TABLE s.u(x BIGINT)").unwrap();
        con.query("INSERT INTO s.u SELECT * FROM range(5000)").unwrap();
        con.query("DELETE FROM s.u WHERE x > 10 AND x < 4990").unwrap();
        con.query("CREATE VIEW v AS SELECT i FROM t WHERE i > 1").unwrap();
        con.query("CREATE SEQUENCE seq START 10").unwrap();
        con.query("SELECT nextval('seq')").unwrap();
    }
    {
        let (_database, mut con) = open(&path);
        assert_eq!(
            rows(&mut con, "SELECT i, s IS NULL, d, b FROM t ORDER BY i"),
            vec![
                vec!["1", "false", "1.5", "true"],
                vec!["2", "true", "NULL", "false"],
                vec!["3", "false", "-2.0", "NULL"],
            ]
        );
        assert_eq!(
            rows(&mut con, "SELECT s FROM t WHERE i = 3"),
            vec![vec![big.clone()]]
        );
        let remaining: Vec<Vec<String>> = (0..=10).chain(4990..5000).map(|x| vec![x.to_string()]).collect();
        assert_eq!(rows(&mut con, "SELECT x FROM s.u ORDER BY x"), remaining);
        assert_eq!(
            rows(&mut con, "SELECT * FROM v ORDER BY i"),
            vec![vec!["2"], vec!["3"]]
        );
        assert_eq!(rows(&mut con, "SELECT nextval('seq')"), vec![vec!["11"]]);
        // The primary key is enforced on reloaded data.
        assert!(con.query("INSERT INTO t VALUES (1, 'dup', 0, false)").is_err());
        con.query("INSERT INTO t VALUES (4, 'd', 4.0, true)").unwrap();
        con.query("CHECKPOINT").unwrap();
        con.query("DROP TABLE s.u").unwrap();
    }
    {
        let (_database, mut con) = open(&path);
        assert_eq!(
            rows(&mut con, "SELECT i FROM t ORDER BY i"),
            vec![vec!["1"], vec!["2"], vec!["3"], vec!["4"]]
        );
        assert!(con.query("SELECT * FROM s.u").is_err());
    }
}

/// Opens `path` with checkpoints on shutdown disabled, so changes stay in the WAL.
fn open_without_checkpoint(path: &str) -> (Database, Connection) {
    let (database, mut con) = open(path);
    con.query("PRAGMA disable_checkpoint_on_shutdown").unwrap();
    (database, con)
}

fn wal_size(path: &str) -> u64 {
    std::fs::metadata(format!("{path}.wal")).map_or(0, |m| m.len())
}

#[test]
fn committed_changes_are_replayed_from_the_wal() {
    let path = temp_path("wal-replay");
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        con.query("CREATE SCHEMA s").unwrap();
        con.query("CREATE TABLE s.t(i INTEGER PRIMARY KEY, v VARCHAR, d DOUBLE)")
            .unwrap();
        con.query("INSERT INTO s.t SELECT range, 'value', range FROM range(3000)")
            .unwrap();
        con.query("DELETE FROM s.t WHERE i < 100").unwrap();
        con.query("UPDATE s.t SET v = NULL, d = -1 WHERE i > 2997")
            .unwrap();
        con.query("CREATE VIEW vv AS SELECT i FROM s.t WHERE i > 2997")
            .unwrap();
        con.query("CREATE SEQUENCE seq START 5").unwrap();
        con.query("SELECT nextval('seq')").unwrap();
        con.query("CREATE TABLE u(a INTEGER, b INTEGER)").unwrap();
        con.query("INSERT INTO u VALUES (1, 2), (3, 4)").unwrap();
        con.query("ALTER TABLE u ADD COLUMN c VARCHAR DEFAULT 'x'")
            .unwrap();
        con.query("ALTER TABLE u RENAME COLUMN a TO aa").unwrap();
        con.query("ALTER TABLE u RENAME TO uu").unwrap();
        con.query("CREATE INDEX idx ON uu(b)").unwrap();
        con.query("CREATE TABLE gone(x INTEGER)").unwrap();
        con.query("DROP TABLE gone").unwrap();
        // Uncommitted work never reaches the WAL.
        con.query("BEGIN").unwrap();
        con.query("INSERT INTO uu VALUES (5, 6, 'y')").unwrap();
    }
    assert!(wal_size(&path) > 0);
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        assert_eq!(
            rows(
                &mut con,
                "SELECT i, v, d FROM s.t WHERE i > 2996 OR i < 101 ORDER BY i"
            ),
            vec![
                vec!["100", "value", "100.0"],
                vec!["2997", "value", "2997.0"],
                vec!["2998", "NULL", "-1.0"],
                vec!["2999", "NULL", "-1.0"],
            ]
        );
        assert_eq!(
            rows(&mut con, "SELECT * FROM vv ORDER BY i"),
            vec![vec!["2998"], vec!["2999"]]
        );
        assert_eq!(rows(&mut con, "SELECT nextval('seq')"), vec![vec!["6"]]);
        assert_eq!(
            rows(&mut con, "SELECT * FROM uu ORDER BY aa"),
            vec![vec!["1", "2", "x"], vec!["3", "4", "x"]]
        );
        assert!(con.query("SELECT * FROM gone").is_err());
        assert!(con.query("INSERT INTO s.t VALUES (2999, 'dup', 0)").is_err());
        // More changes go to the replayed WAL.
        con.query("INSERT INTO uu VALUES (7, 8, 'z')").unwrap();
    }
    {
        let (_database, mut con) = open(&path);
        assert_eq!(
            rows(&mut con, "SELECT aa FROM uu ORDER BY aa"),
            vec![vec!["1"], vec!["3"], vec!["7"]]
        );
        assert_eq!(rows(&mut con, "SELECT nextval('seq')"), vec![vec!["7"]]);
    }
    // Closing with a checkpoint removed the WAL.
    assert_eq!(wal_size(&path), 0);
    let (_database, mut con) = open(&path);
    assert_eq!(
        rows(&mut con, "SELECT aa FROM uu ORDER BY aa"),
        vec![vec!["1"], vec!["3"], vec!["7"]]
    );
}

/// `DROP SCHEMA ... CASCADE` drops each entry as `DependencyManager::DropObject` does, so the
/// WAL drops a table's indexes before the table and the replay accepts it (re-review 4, N1:
/// the replay failed with "Index with name ... does not exist!", and the whole database was
/// refused). An owned sequence that is also its owner's default goes after its owner: of the
/// orders C++ writes, the one that replays.
#[test]
fn a_schema_cascade_replays_from_the_wal() {
    let path = temp_path("wal-schema-cascade");
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        con.query("CREATE TABLE orders(id INTEGER)").unwrap();
        con.query("INSERT INTO orders SELECT range FROM range(1000)")
            .unwrap();
        con.query("CHECKPOINT").unwrap();
        for sql in [
            "CREATE SCHEMA staging",
            "CREATE TABLE staging.load(k INTEGER, v VARCHAR)",
            "CREATE INDEX load_k ON staging.load(k)",
            "CREATE UNIQUE INDEX load_v ON staging.load(v)",
            "INSERT INTO staging.load VALUES (1, 'a')",
            "CREATE TABLE staging.p(id INTEGER PRIMARY KEY)",
            "CREATE TABLE staging.c(id INTEGER REFERENCES staging.p(id), k INTEGER)",
            "CREATE INDEX ck ON staging.c(k)",
            "CREATE VIEW staging.v AS SELECT * FROM staging.load",
            "CREATE MACRO staging.m(x) AS x + 1",
            "CREATE MACRO staging.tm() AS TABLE SELECT 1 AS a",
            "CREATE TYPE staging.mood AS ENUM ('a', 'b')",
            "CREATE TABLE feelings(m staging.mood, k INTEGER)",
            "CREATE INDEX feelings_k ON feelings(k)",
            "CREATE SEQUENCE staging.owned",
            "ALTER SEQUENCE staging.owned OWNED BY staging.load",
            "CREATE SEQUENCE staging.serial",
            "CREATE TABLE staging.s(i INTEGER DEFAULT nextval('staging.serial'))",
            "ALTER SEQUENCE staging.serial OWNED BY staging.s",
            "CREATE INDEX si ON staging.s(i)",
            "INSERT INTO staging.s DEFAULT VALUES",
            "DROP SCHEMA staging CASCADE",
            "INSERT INTO orders VALUES (5000)",
        ] {
            con.query(sql).unwrap();
        }
    }
    assert!(wal_size(&path) > 0);
    {
        let (_database, mut con) = open(&path);
        assert_eq!(
            rows(&mut con, "SELECT count(*), sum(id) FROM orders"),
            vec![vec!["1001", "504500"]]
        );
        assert_eq!(
            rows(
                &mut con,
                "SELECT schema_name FROM duckdb_schemas() WHERE database_name = current_database()"
            ),
            vec![vec!["main"]]
        );
        assert_eq!(
            rows(&mut con, "SELECT table_name FROM duckdb_tables()"),
            vec![vec!["orders"]]
        );
        for counted in ["duckdb_indexes()", "duckdb_sequences()"] {
            assert_eq!(
                rows(&mut con, &format!("SELECT count(*) FROM {counted}")),
                vec![vec!["0"]]
            );
        }
    }
    // The replay checkpointed at close; the file reopens.
    assert_eq!(wal_size(&path), 0);
    let (_database, mut con) = open(&path);
    assert_eq!(rows(&mut con, "SELECT count(*) FROM orders"), vec![vec!["1001"]]);
}

#[test]
fn a_torn_wal_tail_is_ignored() {
    let path = temp_path("wal-torn");
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        con.query("CREATE TABLE t(i INTEGER)").unwrap();
        con.query("INSERT INTO t VALUES (1)").unwrap();
    }
    let complete = wal_size(&path);
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        con.query("INSERT INTO t VALUES (2)").unwrap();
    }
    // Cut the last commit in half, as a crash during its write would.
    let full = wal_size(&path);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(format!("{path}.wal"))
        .unwrap();
    file.set_len(complete + (full - complete) / 2).unwrap();
    drop(file);
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        assert_eq!(rows(&mut con, "SELECT i FROM t"), vec![vec!["1"]]);
        // The torn tail is cut off before the next commit is appended.
        con.query("INSERT INTO t VALUES (3)").unwrap();
    }
    let (_database, mut con) = open(&path);
    assert_eq!(
        rows(&mut con, "SELECT i FROM t ORDER BY i"),
        vec![vec!["1"], vec!["3"]]
    );
}

/// Zero bytes after the last commit (a file system that extended the WAL before the data
/// reached it) read as an empty entry: a torn tail, as in DuckDB (`AllocateEntryBuffer`),
/// not a checksum mismatch that refuses the database.
#[test]
fn a_zeroed_wal_tail_is_a_torn_tail() {
    let path = temp_path("wal-zero-tail");
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        con.query("CREATE TABLE t(i INTEGER)").unwrap();
        con.query("INSERT INTO t VALUES (1), (2)").unwrap();
    }
    let complete = wal_size(&path);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(format!("{path}.wal"))
        .unwrap();
    file.set_len(complete + 64).unwrap();
    drop(file);
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        assert_eq!(
            rows(&mut con, "SELECT i FROM t ORDER BY i"),
            vec![vec!["1"], vec!["2"]]
        );
        con.query("INSERT INTO t VALUES (3)").unwrap();
    }
    let (_database, mut con) = open(&path);
    assert_eq!(
        rows(&mut con, "SELECT i FROM t ORDER BY i"),
        vec![vec!["1"], vec!["2"], vec!["3"]]
    );
}

#[test]
fn checkpoint_empties_the_wal() {
    let path = temp_path("wal-checkpoint");
    let (_database, mut con) = open_without_checkpoint(&path);
    con.query("CREATE TABLE t(i INTEGER)").unwrap();
    con.query("INSERT INTO t VALUES (1)").unwrap();
    assert!(wal_size(&path) > 0);
    con.query("CHECKPOINT").unwrap();
    assert_eq!(wal_size(&path), 0);
    con.query("INSERT INTO t VALUES (2)").unwrap();
    assert!(wal_size(&path) > 0);
}

#[test]
fn extension_types_and_defaults_reopen_from_checkpoint_and_wal() {
    for checkpoint in [false, true] {
        let path = temp_path(if checkpoint {
            "extension-checkpoint"
        } else {
            "extension-wal"
        });
        {
            let (_database, mut con) = open_without_checkpoint(&path);
            con.query("CREATE TABLE extensions(i INTEGER CHECK(abs(i)=i), g INTEGER GENERATED ALWAYS AS (abs(i)), s VARCHAR DEFAULT lower('ABC'), j JSON DEFAULT json_object('x',7), t TIMESTAMPTZ)")
                .unwrap();
            con.query("CREATE INDEX extension_abs_idx ON extensions((abs(i)))")
                .unwrap();
            con.query("INSERT INTO extensions(i,t) VALUES (1,TIMESTAMPTZ '2024-01-02 03:04:05+00')")
                .unwrap();
            if checkpoint {
                con.query("CHECKPOINT").unwrap();
            }
        }
        if !checkpoint {
            assert!(wal_size(&path) > 0);
        }
        {
            let (_database, mut con) = open_without_checkpoint(&path);
            assert_eq!(
                rows(
                    &mut con,
                    "SELECT i,g,s,j->>'x',t::VARCHAR FROM extensions WHERE abs(i)=1"
                ),
                vec![vec!["1", "1", "abc", "7", "2024-01-02 03:04:05+00"]]
            );
            assert!(con.query("INSERT INTO extensions(i) VALUES (-1)").is_err());
            con.query("INSERT INTO extensions(i,t) VALUES (2,TIMESTAMPTZ '2024-01-02 03:04:05+00')")
                .unwrap();
            con.query("CHECKPOINT").unwrap();
        }
        let mut config = Config::default();
        config
            .set_option_by_name("access_mode", roastedduck::Value::varchar("read_only"))
            .unwrap();
        let database = Database::open(&path, &config).unwrap();
        let mut con = database.connect().unwrap();
        assert_eq!(
            rows(&mut con, "SELECT count(*),min(j->>'x') FROM extensions"),
            vec![vec!["2", "7"]]
        );
    }
}

#[test]
fn prepared_checkpoint_flushes_wal_and_profiles_actual_storage_work() {
    use roastedduck::{PendingExecutionResult, ProfileResult, ProfileValue, QueryResult, Value};
    use roastedduck_common::CaseInsensitiveMap;

    let path = temp_path("prepared-checkpoint");
    let (_database, mut con) = open_without_checkpoint(&path);
    con.query("CREATE TABLE t(i INTEGER)").unwrap();
    con.query("SET enable_profiling='no_output'; SET profiling_coverage='ALL'")
        .unwrap();
    con.query("SET tracked_metrics = ['storage.checkpoint_latency']")
        .unwrap();
    let prepared = con.prepare("CHECKPOINT").unwrap();
    let values: CaseInsensitiveMap<Value> = CaseInsensitiveMap::new();
    for allow_stream in [Streaming::Off, Streaming::ToTheEnd] {
        con.query("INSERT INTO t VALUES (1)").unwrap();
        assert!(wal_size(&path) > 0);
        let pending = con.pending_prepared(&prepared, &values, allow_stream).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            assert!(
                std::time::Instant::now() < deadline,
                "checkpoint readiness timeout"
            );
            if matches!(
                con.execute_task(&pending).unwrap(),
                PendingExecutionResult::ResultReady | PendingExecutionResult::ExecutionFinished
            ) {
                break;
            }
            std::thread::yield_now();
        }
        assert_eq!(
            wal_size(&path),
            0,
            "ready task must have completed its checkpoint"
        );
        if let QueryResult::Stream(stream) = con.execute_pending(&pending).unwrap() {
            while con.fetch(&stream).unwrap().is_some() {}
        }
        assert_eq!(wal_size(&path), 0, "prepared checkpoint must actually flush");
        let profile = con.profiling_result().expect("checkpoint profile");
        let latency = profile
            .get("storage")
            .and_then(|storage| storage.get("checkpoint_latency"))
            .expect("tracked checkpoint metric");
        assert!(
            matches!(latency, ProfileResult::Value(ProfileValue::Double(seconds)) if *seconds > 0.0),
            "profile must include actual checkpoint work: {latency:?}"
        );
    }
    assert_eq!(rows(&mut con, "SELECT count(*) FROM t"), vec![vec!["2"]]);
}

#[test]
fn prepared_checkpoint_rejects_uncommitted_writes_and_can_be_reused_after_rollback() {
    use roastedduck::{ErrorKind, Value};
    use roastedduck_common::CaseInsensitiveMap;

    let path = temp_path("prepared-checkpoint-rollback");
    let (_database, mut con) = open_without_checkpoint(&path);
    con.query("CREATE TABLE t(i INTEGER)").unwrap();
    let prepared = con.prepare("CHECKPOINT").unwrap();
    let values: CaseInsensitiveMap<Value> = CaseInsensitiveMap::new();
    con.query("BEGIN; INSERT INTO t VALUES (99)").unwrap();
    let error = con
        .execute_prepared(&prepared, &values, Streaming::Off)
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Transaction);
    assert!(error.to_string().contains("transaction local changes"));
    con.query("ROLLBACK").unwrap();
    con.execute_prepared(&prepared, &values, Streaming::Off).unwrap();
    assert_eq!(wal_size(&path), 0);
    assert_eq!(rows(&mut con, "SELECT count(*) FROM t"), vec![vec!["0"]]);
}

/// Writes indexed tables, checkpoints, and checks the indexes after reopening.
fn check_indexes_survive(path: &str, config: &Config) {
    {
        let database = Database::open(path, config).unwrap();
        let mut con = database.connect().unwrap();
        con.query("CREATE TABLE t(i INTEGER PRIMARY KEY, g INTEGER, s VARCHAR)")
            .unwrap();
        con.query("INSERT INTO t SELECT range, range // 7, 'name' || range FROM range(20000)")
            .unwrap();
        con.query("CREATE INDEX idx_g ON t(g)").unwrap();
        con.query("CREATE UNIQUE INDEX idx_s ON t(s)").unwrap();
        con.query("CHECKPOINT").unwrap();
        // The checkpointed indexes keep working in the same session.
        assert!(con.query("INSERT INTO t VALUES (5, 0, 'x')").is_err());
        con.query("INSERT INTO t VALUES (20000, 1, 'extra')").unwrap();
        con.query("DELETE FROM t WHERE i = 7").unwrap();
    }
    let database = Database::open(path, config).unwrap();
    let mut con = database.connect().unwrap();
    assert_eq!(
        rows(&mut con, "SELECT count(*) FROM t WHERE g = 1"),
        vec![vec!["7"]]
    );
    assert_eq!(
        rows(&mut con, "SELECT i FROM t WHERE s = 'name777'"),
        vec![vec!["777"]]
    );
    assert!(con.query("INSERT INTO t VALUES (20000, 0, 'y')").is_err());
    assert!(con.query("INSERT INTO t VALUES (30000, 0, 'name5')").is_err());
    con.query("INSERT INTO t VALUES (7, 1, 'seven')").unwrap();
}

#[test]
fn indexes_survive_a_restart() {
    check_indexes_survive(&temp_path("indexes-v1"), &Config::default());
    let config = Config::default().with_option(
        "storage_compatibility_version",
        roastedduck::Value::varchar("v1.2.0"),
    );
    check_indexes_survive(&temp_path("indexes-v12"), &config);
}

#[test]
fn bulk_inserts_log_their_row_groups() {
    let path = temp_path("optimistic");
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        con.query("SET checkpoint_threshold = '1TB'").unwrap();
        con.query("CREATE TABLE t(i BIGINT, s VARCHAR)").unwrap();
        // The row groups are written to the file while the insert runs; the WAL only
        // records where they are.
        con.query("INSERT INTO t SELECT i, 'row' || i FROM range(1000000) r(i)")
            .unwrap();
        assert!(wal_size(&path) < 64 * 1024);
        con.query("INSERT INTO t VALUES (-1, NULL)").unwrap();
        con.query("DELETE FROM t WHERE i % 100000 = 0").unwrap();
    }
    let check = |con: &mut Connection| {
        assert_eq!(
            rows(con, "SELECT count(*), sum(i), count(s), max(s) FROM t"),
            vec![vec!["999991", "499994999999", "999990", "row999999"]]
        );
    };
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        check(&mut con);
    }
    let (_database, mut con) = open(&path);
    check(&mut con);
    con.query("CHECKPOINT").unwrap();
    check(&mut con);
}

#[test]
fn large_commits_that_checkpoint_skip_the_wal() {
    // A commit that checkpoints and is estimated at `auto_checkpoint_skip_wal_threshold`
    // bytes or more is not logged: when its checkpoint fails, its rows are gone after a
    // restart. Below the threshold they are logged first and replayed.
    for (threshold, expected) in [("100000", "0"), ("9999999999", "100000")] {
        let path = temp_path(&format!("skip-wal-{threshold}"));
        {
            let (_database, mut con) = open_without_checkpoint(&path);
            con.query(format!("SET auto_checkpoint_skip_wal_threshold = {threshold}"))
                .unwrap();
            con.query("CREATE TABLE t(i INTEGER)").unwrap();
            con.query("SET wal_autocheckpoint_entries = 1").unwrap();
            con.query("PRAGMA debug_checkpoint_abort = 'before_header'")
                .unwrap();
            let error = con
                .query("INSERT INTO t SELECT * FROM range(100000)")
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("Checkpoint aborted before header write"),
                "{error}"
            );
        }
        let (_database, mut con) = open_without_checkpoint(&path);
        assert_eq!(rows(&mut con, "SELECT count(*) FROM t"), vec![vec![expected]]);
    }
}

#[test]
fn rolled_back_bulk_inserts_free_their_blocks() {
    let path = temp_path("optimistic-rollback");
    let (_database, mut con) = open(&path);
    con.query("CREATE TABLE t(i BIGINT, s VARCHAR)").unwrap();
    let mut total_blocks = Vec::new();
    for _ in 0..5 {
        con.query("BEGIN").unwrap();
        con.query("INSERT INTO t SELECT i, 'row' || i FROM range(1000000) r(i)")
            .unwrap();
        con.query("ROLLBACK").unwrap();
        total_blocks.push(rows(&mut con, "SELECT total_blocks FROM pragma_database_size()")[0][0].clone());
    }
    // The blocks the first insert wrote are reused by the next ones.
    assert!(
        total_blocks.iter().all(|blocks| *blocks == total_blocks[0]),
        "{total_blocks:?}"
    );
    assert_eq!(rows(&mut con, "SELECT count(*) FROM t"), vec![vec!["0"]]);
}

/// `currval` after reopening: from v2.0.0 on the last value is stored; older storage
/// versions derive it from the counter, unless a cycle wrapped it (then it is undefined,
/// as in DuckDB 2.0.1, instead of an invented one), and an upgrade keeps it undefined.
#[test]
fn sequence_last_values_survive_reopening() {
    let path = temp_path("sequences");
    let old = format!("{path}.v150.db");
    let _ = std::fs::remove_file(&old);
    let (database, mut con) = open(&path);
    let currval = |con: &mut Connection, sequence: &str| {
        con.query(format!("SELECT currval('{sequence}')"))
            .map(|result| result.value(0, 0).to_varchar().unwrap())
            .map_err(|error| error.to_string())
    };
    con.query(format!("ATTACH '{old}' AS old (STORAGE_VERSION 'v1.5.0')"))
        .unwrap();
    con.query("CREATE SEQUENCE seq_cyc START 1 MAXVALUE 2 CYCLE")
        .unwrap();
    con.query("CREATE SEQUENCE old.cyc START 1 MAXVALUE 2 CYCLE")
        .unwrap();
    con.query("CREATE SEQUENCE old.plain START 10 INCREMENT 5")
        .unwrap();
    con.query("CREATE SEQUENCE old.unused").unwrap();
    assert!(
        currval(&mut con, "old.cyc")
            .unwrap_err()
            .contains("is not yet defined")
    );
    // One database per transaction.
    con.query("SELECT nextval('seq_cyc'), nextval('seq_cyc')")
        .unwrap();
    con.query("SELECT nextval('old.cyc'), nextval('old.cyc')")
        .unwrap();
    con.query("SELECT nextval('old.plain'), nextval('old.plain')")
        .unwrap();
    assert_eq!(currval(&mut con, "old.cyc").unwrap(), "2");
    con.query("CHECKPOINT").unwrap();
    con.query("CHECKPOINT old").unwrap();
    con.query("DETACH old").unwrap();
    con.query(format!("ATTACH '{old}' AS old")).unwrap();
    // v1.5.0 stores no last value: the cycled counter (1) gives none, the other one 15.
    let error = currval(&mut con, "old.cyc").unwrap_err();
    assert!(
        error.contains("currval: sequence is not yet defined in this session"),
        "{error}"
    );
    assert_eq!(currval(&mut con, "old.plain").unwrap(), "15");
    assert!(currval(&mut con, "old.unused").is_err());
    // Upgrading to v2.0.0 writes no invented value.
    con.query("DETACH old").unwrap();
    con.query(format!("ATTACH '{old}' AS old (STORAGE_VERSION 'v2.0.0')"))
        .unwrap();
    con.query("CREATE TABLE old.dummy(x INTEGER)").unwrap();
    con.query("CHECKPOINT old").unwrap();
    con.query("DETACH old").unwrap();
    con.query(format!("ATTACH '{old}' AS old")).unwrap();
    assert!(currval(&mut con, "old.cyc").is_err());
    assert_eq!(
        rows(
            &mut con,
            "SELECT sequence_name, last_value FROM duckdb_sequences() WHERE database_name = 'old' ORDER BY 1"
        ),
        vec![vec!["cyc", "NULL"], vec!["plain", "NULL"], vec!["unused", "NULL"]]
    );
    assert_eq!(rows(&mut con, "SELECT nextval('old.cyc')"), vec![vec!["1"]]);
    assert_eq!(currval(&mut con, "old.cyc").unwrap(), "1");
    // From v2.0.0 on the last value is stored, cycled or not.
    drop(con);
    drop(database);
    let (_database, mut con) = open(&path);
    assert_eq!(currval(&mut con, "seq_cyc").unwrap(), "2");
}

/// A transaction that takes several values of a sequence logs its last state, `last_value`
/// included (`PushSequenceUsage`): replaying the WAL gives the session's `currval`, in one
/// statement, over statements of a transaction and across a cycle.
#[test]
fn the_last_value_of_a_sequence_used_twice_survives_wal_replay() {
    let path = temp_path("sequence_twice");
    let currval = |con: &mut Connection| {
        rows(
            con,
            "SELECT currval('c'), currval('q'), currval('r'), \
             (SELECT string_agg(last_value::VARCHAR, ',' ORDER BY sequence_name) FROM duckdb_sequences())",
        )
    };
    let expected = [["1", "8", "5", "1,8,5"]];
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        con.query("CREATE SEQUENCE q START 3; CREATE SEQUENCE r START 3; CREATE SEQUENCE c START 1 MAXVALUE 3 CYCLE")
            .unwrap();
        con.query("CHECKPOINT").unwrap();
        con.query("SELECT nextval('q'), nextval('q')").unwrap();
        con.query("BEGIN").unwrap();
        for _ in 0..3 {
            con.query("SELECT nextval('r')").unwrap();
        }
        con.query("COMMIT").unwrap();
        con.query("SELECT nextval('c') FROM range(4)").unwrap();
        con.query(
            "BEGIN; SELECT nextval('q'); SELECT nextval('q'), nextval('q'); SELECT nextval('q'); COMMIT",
        )
        .unwrap();
        assert_eq!(currval(&mut con), expected);
    }
    let (database, mut con) = open_without_checkpoint(&path);
    assert_eq!(currval(&mut con), expected, "replayed from the WAL");
    con.query("CHECKPOINT").unwrap();
    drop(con);
    drop(database);
    let (_database, mut con) = open(&path);
    assert_eq!(currval(&mut con), expected, "checkpointed after the replay");
}

/// String statistics keep exact or truncated 12-byte bounds and INTERVAL columns have
/// statistics (v2.0.0), or 8-byte bounds and none (v1.5.0): either way, filters pruned by
/// them and min/max answered from them give the values' answers after reopening.
#[test]
fn string_and_interval_statistics_survive_reopening() {
    let path = temp_path("string_interval_stats");
    let files: Vec<String> = ["v200", "v150"]
        .iter()
        .map(|tag| format!("{path}.{tag}.db"))
        .collect();
    for file in &files {
        let _ = std::fs::remove_file(file);
    }
    let (_database, mut con) = open(&path);
    let queries = [
        "SELECT min(s), max(s), min(r), max(r), min(iv), max(iv) FROM db.t",
        "SELECT count(*) FROM db.t WHERE s = 'prefix_42' OR s > 'prefix_9' OR r < 'x1'",
        // The maximum of r is a truncated bound equal to the constant: nothing is pruned.
        "SELECT count(*) FROM db.t WHERE r > 'xxxxxxxxxxxx' OR r = 'xxxxxxxxxxxx'",
        "SELECT count(*) FROM db.t WHERE iv BETWEEN INTERVAL 10 DAYS AND INTERVAL 20 DAYS OR iv > INTERVAL 4990 DAYS",
    ];
    let expected = vec![
        vec![vec![
            "prefix_0",
            "prefix_999",
            "0",
            "xxxxxxxxxxxxxxxxxxx999",
            "00:00:00",
            "4999 days",
        ]],
        vec![vec!["356"]],
        vec![vec!["2000"]],
        vec![vec!["20"]],
    ];
    for (file, version) in files.iter().zip(["v2.0.0", "v1.5.0"]) {
        con.query(format!("ATTACH '{file}' AS db (STORAGE_VERSION '{version}')"))
            .unwrap();
        con.query(
            "CREATE TABLE db.t AS SELECT (i || ' days')::INTERVAL iv, 'prefix_' || i s, repeat('x', i % 20) || i r \
             FROM range(5000) t(i)",
        )
        .unwrap();
        con.query("CHECKPOINT db").unwrap();
        con.query("DETACH db").unwrap();
        con.query(format!("ATTACH '{file}' AS db")).unwrap();
        for (query, expected) in queries.iter().zip(&expected) {
            assert_eq!(&rows(&mut con, query), expected, "{version}: {query}");
        }
        con.query("DETACH db").unwrap();
    }
}

/// DuckDB 2.0.1's dependencies in session, after the WAL is replayed and after the
/// checkpoint is loaded. Adding a foreign key builds its referenced table anew, without
/// stored dependencies (`AddForeignKeyConstraint`): the dependency manager keeps the
/// table's until the file is loaded again. An index never blocks dropping its table.
#[test]
fn dependencies_and_foreign_keys_survive_reopening() {
    let path = temp_path("dependencies");
    let error = |con: &mut Connection, sql: &str| con.query(sql).map(|_| ()).unwrap_err().to_string();
    let setup = [
        "CREATE TYPE mood AS ENUM ('sad', 'ok')",
        "CREATE SEQUENCE seq",
        "CREATE TABLE p (id INTEGER PRIMARY KEY DEFAULT nextval('seq'), m mood)",
        "CREATE TABLE c (pid INTEGER REFERENCES p(id))",
        "CREATE INDEX p_m ON p(m)",
        "CREATE TABLE lone (x INTEGER DEFAULT nextval('seq'))",
        "CREATE INDEX lone_x ON lone(x)",
        "INSERT INTO p (m) VALUES ('ok'), ('sad')",
        "INSERT INTO c VALUES (1)",
    ];
    {
        let (_database, mut con) = open(&path);
        con.query("PRAGMA disable_checkpoint_on_shutdown").unwrap();
        for statement in setup {
            con.query(statement).unwrap();
        }
        let message = error(&mut con, "DROP SEQUENCE seq");
        assert!(
            message.contains("table \"p\" depends on sequence \"seq\""),
            "{message}"
        );
        assert!(
            message.contains("table \"c\" depends on table \"p\""),
            "{message}"
        );
        // The index on `lone` is dropped with it, without CASCADE.
        con.query("BEGIN").unwrap();
        con.query("DROP TABLE lone").unwrap();
        con.query("ROLLBACK").unwrap();
        assert_eq!(
            rows(
                &mut con,
                "SELECT deptype, count(*) FROM duckdb_dependencies() GROUP BY ALL ORDER BY ALL"
            ),
            [["a", "2"], ["n", "4"]]
        );
    }
    // Replaying the WAL creates `p` with its dependencies, then adds the reference of `c`
    // to it twice (the `CREATE` of `c` and the logged `ALTER`), keeping the dependency
    // manager's dependencies of `p`.
    {
        let (_database, mut con) = open(&path);
        let message = error(&mut con, "INSERT INTO c VALUES (99)");
        assert!(message.contains("foreign key constraint"), "{message}");
        let message = error(&mut con, "DELETE FROM p WHERE id = 1");
        assert!(message.contains("foreign key constraint"), "{message}");
        let message = error(&mut con, "DROP SEQUENCE seq");
        assert!(
            message.contains("table \"p\" depends on sequence \"seq\""),
            "{message}"
        );
        con.query("CHECKPOINT").unwrap();
    }
    // Loaded from the checkpoint, `p` has no stored dependencies left: only `lone` keeps
    // the sequence.
    {
        let (_database, mut con) = open(&path);
        let message = error(&mut con, "DROP SEQUENCE seq");
        assert!(
            message.contains("table \"lone\" depends on sequence \"seq\""),
            "{message}"
        );
        assert!(!message.contains("table \"p\""), "{message}");
        con.query("DROP TABLE lone").unwrap();
        con.query("DROP SEQUENCE seq").unwrap();
        let message = error(&mut con, "INSERT INTO c VALUES (99)");
        assert!(message.contains("foreign key constraint"), "{message}");
        // Dropping `c` binds `p` again (`DropForeignKeyConstraint`), defaults included.
        let message = error(&mut con, "DROP TABLE c");
        assert!(
            message.contains("Sequence with name seq does not exist!"),
            "{message}"
        );
    }
}

/// An entry whose dependency another transaction drops (or drops and creates again)
/// before it commits fails to commit, as DuckDB's `VerifyExistence` makes it, instead of
/// committing an index without its table, which no engine could load again.
/// A drop commits only if no other transaction committed an entry depending on the dropped
/// one since the drop started (`VerifyCommitDrop`), judged in the committed view: a third
/// transaction's uncommitted drop of the dependent, rolled back later, does not hide it
/// (re-review 2, R1). Before, the schema, the type and the table were dropped under their
/// dependents, and the type's file could not be opened by C++ 2.0.1.
#[test]
fn drops_do_not_commit_under_dependents_hidden_by_uncommitted_changes() {
    let path = temp_path("drop_commit_race");
    let (database, mut con) = open(&path);
    con.query("CREATE TABLE keep AS SELECT range AS k FROM range(1000)")
        .unwrap();
    let mut creator = database.connect().unwrap();
    let mut dropper = database.connect().unwrap();
    let mut hider = database.connect().unwrap();
    for (setup, drop, create, hide, name) in [
        (
            "CREATE SCHEMA s",
            "DROP SCHEMA s",
            "CREATE TABLE s.t AS SELECT range AS k FROM range(1000)",
            "DROP TABLE s.t",
            "s",
        ),
        (
            "CREATE TYPE mood AS ENUM ('a', 'b')",
            "DROP TYPE mood",
            "CREATE TABLE t2 (x mood)",
            "DROP TABLE t2",
            "mood",
        ),
        (
            "CREATE TABLE tbl (i INTEGER)",
            "DROP TABLE tbl",
            "CREATE INDEX idx ON tbl (i)",
            "DROP INDEX idx",
            "tbl",
        ),
    ] {
        con.query(setup).unwrap();
        dropper.query("BEGIN").unwrap();
        dropper.query(drop).unwrap();
        creator.query(create).unwrap();
        hider.query("BEGIN").unwrap();
        hider.query(hide).unwrap();
        assert_eq!(
            dropper.query("COMMIT").map(|_| ()).unwrap_err().to_string(),
            format!(
                "TransactionContext Error: Failed to commit: Could not commit DROP of \"{name}\" because a dependency was created after the transaction started"
            ),
            "{drop}"
        );
        hider.query("ROLLBACK").unwrap();
    }
    // Writing the links of an altered table again conflicts with dropping one of them.
    hider.query("BEGIN").unwrap();
    hider.query("ALTER TABLE tbl ADD COLUMN j INTEGER").unwrap();
    assert_eq!(
        dropper
            .query("DROP INDEX idx")
            .map(|_| ())
            .unwrap_err()
            .raw_message(),
        r#"Catalog write-write conflict on alter with "Table\0main\0tbl\0Index\0main\0idx""#
    );
    hider.query("COMMIT").unwrap();
    con.query("CHECKPOINT").unwrap();
    drop((creator, dropper, hider, con, database));
    let (_database, mut con) = open(&path);
    assert_eq!(
        rows(
            &mut con,
            "SELECT (SELECT count(*) FROM s.t), (SELECT count(*) FROM t2), (SELECT string_agg(index_name, ',') FROM duckdb_indexes())"
        ),
        [["1000", "0", "idx"]]
    );
}

#[test]
fn entries_whose_dependencies_were_dropped_concurrently_do_not_commit() {
    let path = temp_path("dependency_race");
    let (database, mut con) = open(&path);
    con.query("CREATE TABLE tbl (i INTEGER)").unwrap();
    con.query("CREATE TABLE keep AS SELECT range AS k FROM range(1000)")
        .unwrap();
    let mut other = database.connect().unwrap();
    let commit_error = |con1: &mut Connection, con2: &mut Connection, create: &str, drop: &str| {
        con1.query("BEGIN").unwrap();
        con1.query(create).unwrap();
        con2.query(drop).unwrap();
        con1.query("COMMIT").map(|_| ()).unwrap_err().to_string()
    };
    let deleted = |name: &str| {
        format!(
            "TransactionContext Error: Failed to commit: Could not commit creation of dependency, subject \"{name}\" has been deleted"
        )
    };
    assert_eq!(
        commit_error(
            &mut con,
            &mut other,
            "CREATE INDEX idx1 ON tbl (i)",
            "DROP TABLE tbl"
        ),
        deleted("idx1")
    );
    con.query("CREATE TABLE tbl (i INTEGER)").unwrap();
    assert_eq!(
        commit_error(
            &mut con,
            &mut other,
            "CREATE INDEX idx1 ON tbl (i)",
            "DROP TABLE tbl; CREATE TABLE tbl (i INTEGER)"
        ),
        "TransactionContext Error: Failed to commit: Could not commit creation of dependency, subject \"tbl\" was dropped and re-created by another transaction"
    );
    // Types, sequences and macros of columns, defaults, CHECKs and generated columns.
    for (setup, create, drop, dependent) in [
        (
            "CREATE TYPE mood AS ENUM ('a')",
            "CREATE TABLE t (m mood[])",
            "DROP TYPE mood",
            "t",
        ),
        (
            "CREATE SEQUENCE sq",
            "CREATE TABLE t (i INTEGER DEFAULT nextval('sq'))",
            "DROP SEQUENCE sq",
            "t",
        ),
        (
            "CREATE MACRO m(x) AS x + 1",
            "CREATE TABLE t (i INTEGER CHECK (m(i) > 0))",
            "DROP MACRO m",
            "t",
        ),
        (
            "CREATE MACRO m(x) AS x + 1",
            "CREATE TABLE t (i INTEGER, j INTEGER AS (m(i)))",
            "DROP MACRO m",
            "t",
        ),
        (
            "CREATE MACRO m(x) AS x + 1",
            "CREATE INDEX idx2 ON tbl (m(i))",
            "DROP MACRO m",
            "idx2",
        ),
        (
            "CREATE TYPE mood AS ENUM ('a')",
            "CREATE TYPE st AS STRUCT(a mood)",
            "DROP TYPE mood",
            "st",
        ),
        (
            "CREATE SCHEMA s",
            "CREATE TABLE s.t (i INTEGER)",
            "DROP SCHEMA s",
            "t",
        ),
        (
            "CREATE SEQUENCE sq",
            "ALTER TABLE tbl ADD COLUMN j INTEGER DEFAULT nextval('sq')",
            "DROP SEQUENCE sq",
            "tbl",
        ),
    ] {
        con.query(setup).unwrap();
        assert_eq!(
            commit_error(&mut con, &mut other, create, drop),
            deleted(dependent),
            "{create}"
        );
    }
    // An entry the transaction made itself is no other transaction's to drop.
    con.query("BEGIN").unwrap();
    con.query("CREATE TABLE own (i INTEGER); CREATE INDEX own_i ON own (i)")
        .unwrap();
    con.query("CREATE SEQUENCE own_s; ALTER SEQUENCE own_s OWNED BY own")
        .unwrap();
    con.query("COMMIT").unwrap();
    con.query("CHECKPOINT").unwrap();
    drop(other);
    drop(con);
    drop(database);
    let (_database, mut con) = open(&path);
    assert_eq!(
        rows(
            &mut con,
            "SELECT (SELECT count(*) FROM keep), (SELECT string_agg(index_name, ',' ORDER BY index_name) FROM duckdb_indexes())"
        ),
        [["1000", "own_i"]]
    );
}

/// `debug_checkpoint_abort = 'before_wal_flush'` crashes a commit after its WAL entries and
/// before the `WAL_FLUSH` that commits them; the replay stops at the last `WAL_FLUSH`, so
/// the rows of the crashed commit (here row groups written optimistically) do not survive
/// (`wal_torn_uncommitted_row_group.test`).
#[test]
fn a_commit_without_its_wal_flush_is_not_replayed() {
    let path = temp_path("wal-torn-commit");
    {
        let (_database, mut con) = open_without_checkpoint(&path);
        con.query("SET wal_autocheckpoint = '1TB'").unwrap();
        con.query("CREATE TABLE t (id INT)").unwrap();
        con.query("INSERT INTO t VALUES (1)").unwrap();
        con.query("CHECKPOINT").unwrap();
        con.query("INSERT INTO t SELECT * FROM range(2, 130002)").unwrap();
        con.query("SET debug_checkpoint_abort = 'before_wal_flush'")
            .unwrap();
        let error = con
            .query("INSERT INTO t SELECT * FROM range(200000, 330000)")
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "FATAL Error: Simulated crash before WAL_FLUSH write"
        );
        // The database must be restarted.
        assert!(
            con.query("SELECT 1")
                .unwrap_err()
                .to_string()
                .contains("database has been invalidated because of a previous fatal error")
        );
    }
    let (_database, mut con) = open_without_checkpoint(&path);
    assert_eq!(rows(&mut con, "SELECT count(*) FROM t"), [["130001"]]);
    con.query("INSERT INTO t VALUES (2)").unwrap();
    assert_eq!(rows(&mut con, "SELECT count(*) FROM t"), [["130002"]]);
}

/// Filters and index lookups that leave a few rows read only those of an array.
#[test]
fn a_few_rows_of_arrays_are_the_rows_asked_for() {
    let path = temp_path("arrays");
    let floats = "[CASE WHEN i % 7 = 0 THEN NULL ELSE (i + j) / 4 END FOR j IN range(100)]::FLOAT[100]";
    let columns = format!(
        "CASE WHEN i % 5 = 0 THEN NULL ELSE {floats} END AS floats,
         [[i, i + 1], [i + 2, NULL]]::INTEGER[2][2] AS nested,
         ['a' || i, NULL, 'a long string with the number ' || i]::VARCHAR[3] AS strings,
         [[i], [], [i, i]]::INTEGER[][3] AS lists"
    );
    {
        let (_database, mut con) = open(&path);
        con.query(format!(
            "CREATE TABLE t AS SELECT i, {columns} FROM range(10000) r(i)"
        ))
        .unwrap();
        con.query("CREATE INDEX t_i ON t(i)").unwrap();
    }
    let (_database, mut con) = open(&path);
    for filter in [
        "i = 6001",
        "i IN (0, 1, 2047, 2048, 2049, 4095, 4096, 9999)",
        "i BETWEEN 2040 AND 2060",
        "i % 1000 IN (7, 8, 9, 500)",
        "rowid IN (3, 5000, 5001, 7003)",
    ] {
        let read = rows(&mut con, &format!("SELECT * FROM t WHERE {filter} ORDER BY i"));
        let expected = format!(
            "SELECT i, {columns} FROM range(10000) r(i) WHERE {} ORDER BY i",
            filter.replace("rowid", "i")
        );
        assert_eq!(read, rows(&mut con, &expected), "{filter}");
    }
}

/// The threads of an insert whose order does not matter are left with parts of row groups. They
/// are appended when they are few, and otherwise merged into row groups in parallel.
#[test]
fn a_parallel_insert_keeps_what_its_threads_are_left_with() {
    let path = temp_path("leftovers");
    let (_database, mut con) = open(":memory:");
    con.query("SET threads = 4").unwrap();
    con.query("SET preserve_insertion_order = false").unwrap();
    con.query(format!("ATTACH '{path}' AS db (ROW_GROUP_SIZE 2048)"))
        .unwrap();
    for count in [0, 1, 2047, 2048, 5000, 9000, 60_000] {
        let source = format!("SELECT i, 'row ' || i AS s FROM range({count}) r(i) GROUP BY i");
        con.query(format!("CREATE OR REPLACE TABLE db.t AS {source}"))
            .unwrap();
        con.query("BEGIN").unwrap();
        con.query(format!("INSERT INTO db.t {source}")).unwrap();
        con.query("ROLLBACK").unwrap();
        con.query("DETACH db").unwrap();
        con.query(format!("ATTACH '{path}' AS db")).unwrap();
        let different = "SELECT count(*), count(DISTINCT i), count(*) FILTER (s <> 'row ' || i) FROM db.t";
        assert_eq!(
            rows(&mut con, different),
            [[count.to_string(), count.to_string(), "0".to_owned()]]
        );
    }
}

/// The rows of the last row group of `t`, which is too small to be shredded, that a filter on
/// the VARIANT columns finds.
fn rows_of_the_unshredded_group(con: &mut Connection) -> Vec<Vec<String>> {
    rows(
        con,
        "SELECT (SELECT count(*) FROM t WHERE v.a::BIGINT >= 2200),
                (SELECT count(*) FROM t WHERE s.w::BIGINT >= 2200),
                (SELECT count(*) FROM t WHERE v.a::BIGINT = 2499)",
    )
}

#[test]
fn unshredded_row_groups_count_in_the_statistics_of_a_variant() {
    let path = temp_path("variant-statistics");
    let expected = [["300", "300", "1"]];
    {
        let (_database, mut con) = open(":memory:");
        con.query(format!("ATTACH '{path}' AS g (ROW_GROUP_SIZE 2048)"))
            .unwrap();
        con.query("USE g").unwrap();
        con.query("SET variant_minimum_shredding_size = 1000").unwrap();
        con.query(
            "CREATE TABLE t AS
             SELECT i AS id, {'a': i}::VARIANT AS v, {'w': i::VARIANT} AS s FROM range(2500) r(i)",
        )
        .unwrap();
        con.query("CHECKPOINT g").unwrap();
        assert_eq!(rows_of_the_unshredded_group(&mut con), expected);
    }
    let (_database, mut con) = open(&path);
    assert_eq!(rows_of_the_unshredded_group(&mut con), expected);
}

/// `count(v.a)` may only become `count(*)` if every row group has the field.
#[test]
fn a_field_that_an_unshredded_row_group_lacks_is_not_counted() {
    let path = temp_path("variant-missing-field");
    let (_database, mut con) = open(":memory:");
    con.query(format!("ATTACH '{path}' AS g (ROW_GROUP_SIZE 2048)"))
        .unwrap();
    con.query("USE g").unwrap();
    con.query("SET variant_minimum_shredding_size = 1000").unwrap();
    con.query(
        "CREATE TABLE t AS SELECT CASE WHEN i < 2100 THEN {'a': i}::VARIANT ELSE {'b': i}::VARIANT END AS v
         FROM range(2500) r(i)",
    )
    .unwrap();
    con.query("CHECKPOINT g").unwrap();
    let counts = con
        .query("SELECT count(*), count(v.a), count(v.b) FROM t")
        .unwrap();
    let counts: Vec<_> = (0..3)
        .map(|column| counts.value(column, 0).to_varchar().unwrap())
        .collect();
    assert_eq!(counts, ["2500", "2100", "400"]);
}

#[test]
fn statistics_that_duckdb_wrote_for_some_variant_row_groups_are_not_used() {
    let path = temp_path("variant-statistics-of-duckdb");
    let mut bytes = vec![0; 126_976];
    roastedduck_parquet::compression::decompress(
        roastedduck_parquet::thrift::CompressionCodec::GZIP,
        include_bytes!("fixtures/variant_statistics_2.0.1.db.gz"),
        &mut bytes,
        b"variant_statistics_2.0.1.db.gz",
    )
    .unwrap();
    std::fs::write(&path, bytes).unwrap();
    let (_database, mut con) = open(&path);
    assert_eq!(rows_of_the_unshredded_group(&mut con), [["300", "300", "1"]]);
}
