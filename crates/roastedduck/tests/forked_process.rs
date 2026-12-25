//! A process forked from one with a database draws other random values than its parent (DuckDB's
//! `test_random_after_clone.cpp`), unless `setseed` gave both the same seed.
#![cfg(unix)]
#![allow(clippy::unwrap_used, reason = "tests")]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::FromRawFd;

use roastedduck::{Config, Connection, Database, Value};

const QUERIES: [&str; 5] = [
    "SELECT random()::VARCHAR",
    "SELECT uuid()::VARCHAR",
    "SELECT list(i ORDER BY i)::VARCHAR FROM (SELECT * FROM range(100000) t(i) USING SAMPLE 50 ROWS)",
    "SELECT list(i ORDER BY i)::VARCHAR FROM (SELECT * FROM range(100000) t(i) USING SAMPLE 1% (bernoulli))",
    "SELECT uuidv7()::VARCHAR",
];

fn values(connection: &mut Connection, setup: Option<&str>) -> Vec<String> {
    if let Some(setup) = setup {
        connection.query(setup).unwrap();
    }
    let mut value = |sql: &&str| {
        let result = connection.query(*sql).unwrap();
        result.value(0, 0).to_varchar().unwrap()
    };
    QUERIES.iter().map(&mut value).collect()
}

/// What [`values`] returns in a process forked from this one.
fn values_in_fork(connection: &mut Connection, setup: Option<&str>) -> Vec<String> {
    let mut ends = [0; 2];
    // SAFETY: the call writes two descriptors, which only the two files below own.
    assert_eq!(unsafe { libc::pipe(ends.as_mut_ptr()) }, 0);
    // SAFETY: see above.
    let (mut reader, mut writer) = unsafe { (File::from_raw_fd(ends[0]), File::from_raw_fd(ends[1])) };
    // SAFETY: the child uses the connection, whose database has no other threads, and exits
    // without returning to the test harness.
    let child = unsafe { libc::fork() };
    if child == 0 {
        // SAFETY: a child that hangs is ended.
        unsafe { libc::alarm(30) };
        let values = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| values(connection, setup)));
        let written = values.is_ok_and(|values| writer.write_all(values.join("\n").as_bytes()).is_ok());
        // SAFETY: ends the child at once.
        unsafe { libc::_exit(i32::from(!written)) };
    }
    drop(writer);
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    let mut status = 0;
    // SAFETY: the child is this process's own.
    assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);
    assert_eq!(status, 0);
    text.split('\n').map(str::to_owned).collect()
}

#[test]
fn random_values_differ_unless_seeded() {
    let mut config = Config::default();
    config.set_option_by_name("threads", Value::varchar("1")).unwrap();
    let database = Database::open("", &config).unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SELECT 42").unwrap();

    let forked = values_in_fork(&mut connection, None);
    let own = values(&mut connection, None);
    for ((forked, own), query) in forked.iter().zip(&own).zip(QUERIES) {
        assert_ne!(forked, own, "{query}");
    }

    let seed = Some("SELECT setseed(0.42)");
    let forked = values_in_fork(&mut connection, seed);
    let own = values(&mut connection, seed);
    // `setseed` does not reach a Bernoulli sample, and `uuidv7` has the time in it.
    assert_eq!(forked[..3], own[..3]);
}
