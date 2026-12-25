//! The locks that keep other processes off a database file (`TryAcquireFileLock`).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::path::{Path, PathBuf};
use std::process::Command;

use roastedduck::{Config, Database, Value};

const CHILD_FILE: &str = "ROASTEDDUCK_FILE_LOCKS_FILE";
const CHILD_SQL: &str = "ROASTEDDUCK_FILE_LOCKS_SQL";

fn config(read_only: bool) -> Config {
    let mode = if read_only { "read_only" } else { "automatic" };
    let mut config = Config::default();
    config
        .set_option_by_name("access_mode", Value::varchar(mode))
        .unwrap();
    config
}

/// Opens `file` and runs `sql` in another process: this test binary, which runs only [`child`].
/// Returns the error.
fn in_another_process(file: &Path, read_only: bool, sql: &str) -> Option<String> {
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["child", "--exact", "--nocapture", "--ignored"])
        .env(CHILD_FILE, file)
        .env(CHILD_SQL, format!("{read_only}:{sql}"))
        .output()
        .unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{text}");
    let (_, result) = text.split_once("result: ").unwrap();
    let result = result.split(" :end").next().unwrap();
    (result != "ok").then(|| result.to_owned())
}

#[test]
#[ignore = "runs in the other process of the tests here"]
fn child() {
    let file = PathBuf::from(std::env::var_os(CHILD_FILE).unwrap());
    let arguments = std::env::var(CHILD_SQL).unwrap();
    let (read_only, sql) = arguments.split_once(':').unwrap();
    let result = Database::open(file.to_str().unwrap(), &config(read_only == "true"))
        .and_then(|database| database.connect()?.query(sql).map(|_| ()));
    match result {
        Ok(()) => println!("result: ok :end"),
        Err(error) => println!("result: {error} :end"),
    }
}

/// A directory of its own for `test`.
fn directory(test: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("roastedduck-locks-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn assert_locked(error: Option<String>, holder_reads: bool) {
    let error = error.expect("the file is locked");
    let pid = std::process::id();
    assert!(error.contains("IO Error: Could not set lock on file"), "{error}");
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert!(error.contains(&format!("(PID {pid})")), "{error}");
    assert_eq!(
        error.contains("open this database in read-only mode"),
        holder_reads,
        "{error}"
    );
}

#[test]
fn a_database_open_for_writing_is_refused_to_other_processes() {
    let directory = directory("write");
    for io_mode in ["BUFFERED_IO", "MMAP"] {
        let file = directory.join(io_mode);
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        let options = if io_mode == "MMAP" {
            ", MMAP_RESERVE_SIZE '16MB'"
        } else {
            ""
        };
        let attach = format!("ATTACH '{}' AS d (IO_MODE '{io_mode}'{options})", file.display());
        connection.query(&attach).unwrap();
        connection.query("CREATE TABLE d.t AS SELECT 1 i").unwrap();
        assert_locked(
            in_another_process(&file, false, "INSERT INTO t VALUES (2)"),
            false,
        );
        assert_locked(in_another_process(&file, true, "FROM t"), false);

        // The lock survives what this process does with the file.
        let again = format!("ATTACH '{}' AS e", file.display());
        let error = connection.query(&again).unwrap_err().to_string();
        assert!(error.contains("Unique file handle conflict"), "{error}");
        connection.query("CHECKPOINT d").unwrap();
        assert_locked(
            in_another_process(&file, false, "INSERT INTO t VALUES (2)"),
            false,
        );

        connection.query("DETACH d").unwrap();
        assert_eq!(in_another_process(&file, false, "INSERT INTO t VALUES (2)"), None);
        connection.query(&attach).unwrap();
        let result = connection.query("SELECT count(*) FROM d.t").unwrap();
        assert_eq!(result.value(0, 0).to_varchar().unwrap(), "2");
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn a_database_open_for_reading_is_refused_to_writers_only() {
    let directory = directory("read");
    let file = directory.join("a.db");
    assert_eq!(
        in_another_process(&file, false, "CREATE TABLE t AS SELECT 1 i"),
        None
    );
    let database = Database::open(file.to_str().unwrap(), &config(true)).unwrap();
    assert_eq!(in_another_process(&file, true, "FROM t"), None);
    assert_locked(in_another_process(&file, false, "INSERT INTO t VALUES (2)"), true);
    drop(database);
    assert_eq!(in_another_process(&file, false, "INSERT INTO t VALUES (2)"), None);
    std::fs::remove_dir_all(directory).unwrap();
}

/// Connections that attach a file at the same time look at its first bytes, which must not take the
/// lock from the one that has it already.
#[test]
fn a_database_attached_by_several_connections_is_locked() {
    let directory = directory("race");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for round in 0..20 {
        let file = directory.join(format!("{round}.db"));
        let attach = format!("ATTACH IF NOT EXISTS '{}' AS d{round}", file.display());
        connection.query(&attach).unwrap();
        connection
            .query(format!("CREATE TABLE d{round}.t AS SELECT 1 i"))
            .unwrap();
        connection.query(format!("DETACH d{round}")).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let mut connection = database.connect().unwrap();
                    for _ in 0..20 {
                        // The others may have it, or be detaching it.
                        let _ = connection.query(&attach);
                        let _ = connection.query(format!("DETACH d{round}"));
                    }
                    let _ = connection.query(&attach);
                });
            }
        });
        let _ = connection.query(&attach);
        connection.query(format!("FROM d{round}.t")).unwrap();
        assert_locked(in_another_process(&file, true, "FROM t"), false);
    }
    std::fs::remove_dir_all(directory).unwrap();
}

/// Handles whose closing is put off are used again.
#[test]
fn reading_a_locked_file_does_not_use_up_descriptors() {
    let directory = directory("handles");
    let file = directory.join("a.db");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let path = file.display();
    for sql in [
        format!("ATTACH '{path}' AS a"),
        "CREATE TABLE a.t AS SELECT 1 i".to_owned(),
        "DETACH a".to_owned(),
        format!("ATTACH '{path}' AS a (READ_ONLY)"),
    ] {
        connection.query(&sql).unwrap();
    }
    let descriptors = || std::fs::read_dir("/dev/fd").unwrap().count();
    let mut read = || {
        for _ in 0..50 {
            connection
                .query(format!("ATTACH '{path}' AS b (READ_ONLY)"))
                .unwrap();
            connection.query("DETACH b").unwrap();
            connection.query(format!("FROM read_duckdb('{path}')")).unwrap();
        }
    };
    read();
    let before = descriptors();
    read();
    // The other tests open files, too.
    assert!(descriptors() < before + 40);
    std::fs::remove_dir_all(directory).unwrap();
}

/// A `COPY` to a file that another process still writes does not empty it.
#[test]
fn a_file_being_written_keeps_its_content() {
    use roastedduck_common::file_lock::{FileLock, lock_file};
    let directory = directory("copy");
    for format in ["csv", "parquet"] {
        let file = directory.join(format);
        std::fs::write(&file, "content").unwrap();
        let writing = std::fs::File::options().append(true).open(&file).unwrap();
        lock_file(&writing, file.as_os_str().as_encoded_bytes(), FileLock::Write).unwrap();
        let copy = format!(
            "COPY (SELECT 1) TO '{}' (FORMAT {format}, USE_TMP_FILE false)",
            file.display()
        );
        assert_locked(in_another_process(Path::new(":memory:"), false, &copy), false);
        assert_eq!(std::fs::read(&file).unwrap(), b"content");
        drop(writing);
        assert_eq!(in_another_process(Path::new(":memory:"), false, &copy), None);
    }
    // DuckDB writes this format without a lock.
    let file = directory.join("blob");
    let writing = std::fs::File::create(&file).unwrap();
    lock_file(&writing, file.as_os_str().as_encoded_bytes(), FileLock::Write).unwrap();
    let copy = format!(
        "COPY (SELECT 'x'::BLOB) TO '{}' (FORMAT blob, USE_TMP_FILE false)",
        file.display()
    );
    assert_eq!(in_another_process(Path::new(":memory:"), false, &copy), None);
    assert_eq!(std::fs::read(&file).unwrap(), b"x");
    std::fs::remove_dir_all(directory).unwrap();
}
