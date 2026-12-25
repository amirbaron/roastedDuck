//! A connection inserting into an attached database while another one detaches and re-attaches
//! it: every insert that reported success is in the file (M5 part 1 review, B1). The statement
//! keeps the database it bound to until its transaction ends, as DuckDB's `MetaTransaction` does;
//! before, a commit into a database detached meanwhile succeeded and was lost.
#![allow(clippy::unwrap_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use roastedduck::{Config, Database};

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("roastedduck-detach-race-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn count(database: &Database, sql: &str) -> u64 {
    let mut connection = database.connect().unwrap();
    let result = connection.query(sql).unwrap();
    result.value(0, 0).to_varchar().unwrap().parse().unwrap()
}

fn race(setting: &str) {
    let dir = temp_dir(setting);
    let file = dir.join("f.db").to_string_lossy().into_owned();
    let database = Database::open_in_memory().unwrap();
    {
        let mut setup = database.connect().unwrap();
        setup.query("SET threads = 2").unwrap();
        setup.query(format!("ATTACH '{file}' AS a")).unwrap();
        setup.query("CREATE TABLE a.t (n BIGINT, i BIGINT)").unwrap();
    }
    let committed = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let deadline = Instant::now() + Duration::from_millis(1500);
    let inserter = {
        let database = database.clone();
        let committed = Arc::clone(&committed);
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut connection = database.connect().unwrap();
            let mut n = 0;
            while !stop.load(Ordering::Relaxed) {
                if connection
                    .query(format!("INSERT INTO a.t SELECT {n}, i FROM range(100) r(i)"))
                    .is_ok()
                {
                    committed.fetch_add(100, Ordering::Relaxed);
                }
                n += 1;
            }
        })
    };
    let flipper = {
        let database = database.clone();
        let stop = Arc::clone(&stop);
        let file = file.clone();
        let setting = setting.to_owned();
        std::thread::spawn(move || {
            let mut connection = database.connect().unwrap();
            connection
                .query(format!("SET checkpoint_on_detach = '{setting}'"))
                .unwrap();
            while !stop.load(Ordering::Relaxed) {
                let _ = connection.query("DETACH a");
                let _ = connection.query(format!("ATTACH IF NOT EXISTS '{file}' AS a"));
            }
        })
    };
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    stop.store(true, Ordering::Relaxed);
    inserter.join().unwrap();
    flipper.join().unwrap();
    drop(database);
    let committed = committed.load(Ordering::Relaxed);
    assert!(committed > 0, "no insert succeeded");
    let reopened = Database::open(&file, &Config::default()).unwrap();
    assert_eq!(
        count(&reopened, "SELECT count(*) FROM t"),
        committed,
        "checkpoint_on_detach {setting}"
    );
    drop(reopened);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn commits_survive_a_concurrent_detach_without_checkpoint() {
    race("DISABLED");
}

#[test]
fn commits_survive_a_concurrent_detach_with_checkpoint() {
    race("ENABLED");
}
