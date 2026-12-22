//! Log files, `log_query_path` and profiles are opened through the database's file system.

use std::path::{Path, PathBuf};

use roastedduck::{Connection, Database};
use roastedduck_common::Result;

/// A new directory below the temporary directory, removed when dropped.
struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        std::fs::create_dir(&path).expect("the test directory is new");
        Self(path)
    }

    fn join(&self, name: &str) -> String {
        self.0.join(name).to_str().expect("a UTF-8 path").to_owned()
    }

    fn is_empty(&self) -> bool {
        std::fs::read_dir(&self.0)
            .expect("the test directory")
            .next()
            .is_none()
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn error_of(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} succeeded"),
        Err(error) => error.to_string(),
    }
}

/// A log file that cannot be written fails the statement that enables it and every later one.
#[test]
fn a_forbidden_log_file_fails_every_statement() -> Result<()> {
    let directory = TestDirectory::new("forbidden-log");
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query("SET enable_external_access = false")?;
    let enable = format!(
        "CALL enable_logging('QueryLog', storage='file', storage_path='{}')",
        directory.join("logs")
    );
    for sql in [enable.as_str(), "SELECT 1", "SELECT 2"] {
        let error = error_of(&mut connection, sql);
        assert!(error.contains("Cannot access directory"), "{error}");
        assert!(
            error.contains("file system operations are disabled by configuration"),
            "{error}"
        );
    }
    assert!(directory.is_empty());
    Ok(())
}

/// The file of an active log is opened once: later access settings do not close it.
#[test]
fn an_open_log_file_outlives_the_access_settings() -> Result<()> {
    let directory = TestDirectory::new("open-log");
    let log = directory.join("log.csv");
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query(format!(
        "CALL enable_logging('QueryLog', storage='file', storage_path='{log}')"
    ))?;
    connection.query("SET disabled_filesystems = 'LocalFileSystem'")?;
    connection.query("SELECT 'last'")?;
    let text = std::fs::read_to_string(Path::new(&log)).expect("the log file");
    assert!(text.starts_with("context_id,scope,"), "{text}");
    assert!(text.ends_with(",QueryLog,INFO,SELECT 'last'"), "{text}");
    Ok(())
}

/// A switch from a CSV file to a directory without `normalize` is refused, and the log goes on.
#[test]
fn a_denormalized_log_is_not_moved_to_a_directory() -> Result<()> {
    let directory = TestDirectory::new("moved-log");
    let log = directory.join("log.csv");
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query(format!(
        "CALL enable_logging('QueryLog', storage='file', storage_path='{log}')"
    ))?;
    let error = error_of(
        &mut connection,
        &format!(
            "CALL enable_logging('QueryLog', storage='file', storage_path='{}')",
            directory.join("logs")
        ),
    );
    assert!(error.contains("path wasn't set"), "{error}");
    connection.query("SELECT 'still logged'")?;
    let text = std::fs::read_to_string(Path::new(&log)).expect("the log file");
    assert!(text.contains("SELECT 'still logged'"), "{text}");
    Ok(())
}

#[test]
fn a_forbidden_query_log_is_not_created() -> Result<()> {
    let directory = TestDirectory::new("query-log");
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query("SET enable_external_access = false")?;
    let error = error_of(
        &mut connection,
        &format!("SET log_query_path = '{}'", directory.join("queries.sql")),
    );
    assert!(error.contains("Cannot access file"), "{error}");
    connection.query("SELECT 1")?;
    assert!(directory.is_empty());
    Ok(())
}

#[test]
fn a_forbidden_profile_is_not_written() -> Result<()> {
    for setting in [
        "SET enable_external_access = false",
        "SET disabled_filesystems = 'LocalFileSystem'",
    ] {
        let directory = TestDirectory::new("profile");
        let database = Database::open_in_memory()?;
        let mut connection = database.connect()?;
        let output = format!("SET profiling_output = '{}'", directory.join("profile.json"));
        connection.query("SET enable_profiling = 'no_output'")?;
        connection.query(output)?;
        connection.query(setting)?;
        // Setting the format checks the file system of the output, then the profile is written.
        let error = connection.query("SET enable_profiling = 'json'; SELECT 1").err();
        let error = error.map(|error| error.to_string()).unwrap_or_default();
        assert!(error.contains("disabled by configuration"), "{error}");
        assert!(directory.is_empty());
    }
    Ok(())
}
