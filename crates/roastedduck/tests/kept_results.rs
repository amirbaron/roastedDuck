//! What stays behind after a query: results that are held must not hold the blocks of the
//! tables they were read from, and spilled files belong to the process that wrote them.

use std::process::{Command, Stdio};

use roastedduck::{Config, Database, MaterializedResult};

fn main_directory(name: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!("roastedduck-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir(&path).unwrap();
    path
}

fn text(result: &MaterializedResult, column: usize, row: usize) -> String {
    result.value(column, row).to_varchar().unwrap()
}

#[test]
fn a_held_result_does_not_hold_table_blocks() {
    let directory = main_directory("held-result");
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(&format!(
            "SET threads = 2; SET memory_limit = '100MB'; SET temp_directory = '{}'",
            directory.join("spill").display()
        ))
        .unwrap();
    connection
        .query("CREATE TABLE t AS SELECT hash(i) a, hash(i) || '-' || i s FROM range(3000000) r(i)")
        .unwrap();
    let held = connection.query("SELECT * FROM t").unwrap();
    let groups = connection
        .query("SELECT count(*) FROM (SELECT a FROM t GROUP BY a)")
        .unwrap();
    assert_eq!(text(&groups, 0, 0), "3000000");
    let row = 2_999_999;
    assert_eq!(text(&held, 1, row), format!("{}-{row}", text(&held, 0, row)));
    drop((held, groups, connection));
    std::fs::remove_dir_all(&directory).unwrap();
}

const CHILD_DIRECTORY: &str = "ROASTEDDUCK_TEST_SPILL_DIRECTORY";

/// Sorts more than fits in memory in `directory`, `rounds` times.
fn spill(directory: &str, rounds: usize) {
    for _ in 0..rounds {
        let mut connection = Database::open(":memory:", &Config::default())
            .unwrap()
            .connect()
            .unwrap();
        connection
            .query(&format!(
                "SET threads = 2; SET memory_limit = '30MB'; SET temp_directory = '{directory}'"
            ))
            .unwrap();
        let result = connection
            .query(
                "SELECT count(*), sum(i) FROM (SELECT hash(i) h, i FROM range(2000000) t(i) ORDER BY h OFFSET 0)",
            )
            .unwrap();
        assert_eq!(text(&result, 1, 0), "1999999000000");
    }
}

#[test]
fn processes_share_a_temporary_directory() {
    if let Ok(directory) = std::env::var(CHILD_DIRECTORY) {
        return spill(&directory, 4);
    }
    let directory = main_directory("shared-spill");
    let spill_directory = directory.join("spill");
    let spill_directory = spill_directory.to_str().unwrap();
    let mut children: Vec<_> = (0..3)
        .map(|_| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "processes_share_a_temporary_directory"])
                .env(CHILD_DIRECTORY, spill_directory)
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    spill(spill_directory, 4);
    let succeeded = children.iter_mut().all(|child| child.wait().unwrap().success());
    // Whoever created the directory may have left it to the others.
    let left = std::fs::read_dir(spill_directory).map_or(0, Iterator::count);
    std::fs::remove_dir_all(&directory).unwrap();
    assert!(succeeded, "a process sharing the directory failed");
    assert_eq!(left, 0, "files stay behind");
}
