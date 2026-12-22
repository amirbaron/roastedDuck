//! HNSW indexes in database files, WALs and transactions. `scripts/vss-compatibility.py` opens the
//! files of each engine in the other.
use roastedduck::{Config, Connection, Database, Error, ErrorKind, Result, Value};

/// A fresh database path in the temporary directory.
fn path(name: &str) -> Result<String> {
    let directory = std::env::temp_dir().join(format!("roastedduck-vss-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
    Ok(directory.join("vectors.db").to_string_lossy().into_owned())
}

fn open(path: &str, options: &[(&str, Value)]) -> Result<Connection> {
    let options = options
        .iter()
        .map(|(name, value)| ((*name).into(), value.clone()))
        .collect();
    let mut connection = Database::open(
        path,
        &Config {
            options,
            ..Config::default()
        },
    )?
    .connect()?;
    connection.query("LOAD vss")?;
    connection.query("SET hnsw_enable_experimental_persistence = true")?;
    Ok(connection)
}

fn rows(connection: &mut Connection, sql: &str) -> Result<Vec<String>> {
    let result = connection.query(sql)?;
    (0..result.row_count())
        .map(|row| {
            let columns: Result<Vec<String>> = (0..result.column_count())
                .map(|column| result.value(column, row).to_varchar())
                .collect();
            Ok(columns?.join("|"))
        })
        .collect()
}

/// The three nearest points, from a plan that has to use the index.
fn nearest(connection: &mut Connection, x: i32) -> Result<Vec<String>> {
    let sql = format!("SELECT id FROM points ORDER BY array_distance(vec, [{x}, 0]::FLOAT[2]) LIMIT 3");
    let plan = connection
        .query(format!("EXPLAIN {sql}"))?
        .value(1, 0)
        .to_varchar()?;
    assert!(plan.contains("Hnsw Index Scan"), "{plan}");
    rows(connection, &sql)
}

/// Points `[2 * id, 0]`, so that every query has one order.
const POINTS: &str = "CREATE TABLE points(id INTEGER, vec FLOAT[2]);
    INSERT INTO points SELECT i, [2 * i, 0]::FLOAT[2] FROM range(3000) r(i)";
const INDEX: &str = "CREATE INDEX points_hnsw ON points USING HNSW(vec)";
/// Removes the rows near 100, adds others, and moves one.
const CHANGES: &str = "DELETE FROM points WHERE id BETWEEN 45 AND 55;
    INSERT INTO points VALUES (9000, [101, 0]), (9001, [103, 0]);
    UPDATE points SET vec = [98, 0] WHERE id = 7";
const CHANGED: [&str; 3] = ["9000", "9001", "7"];

#[test]
fn an_index_in_a_file_needs_the_setting() -> Result<()> {
    let path = path("setting")?;
    let mut connection = open(&path, &[])?;
    connection.query("SET hnsw_enable_experimental_persistence = false")?;
    connection.query(POINTS)?;
    let Err(error) = connection.query(INDEX) else {
        return Err(Error::internal("the index was created"));
    };
    assert_eq!(
        error.to_string(),
        "Binder Error: HNSW indexes can only be created in in-memory databases, or when the configuration \
         option 'hnsw_enable_experimental_persistence' is set to true."
    );
    Ok(())
}

#[test]
fn an_index_survives_a_checkpoint_and_the_wal() -> Result<()> {
    let path = path("restart")?;
    {
        let mut connection = open(&path, &[])?;
        connection.query(POINTS)?;
        connection.query(INDEX)?;
        connection.query("CHECKPOINT")?;
        assert_eq!(nearest(&mut connection, 201)?.len(), 3);
    }
    {
        // The changes stay in the WAL.
        let mut connection = open(&path, &[])?;
        connection.query("PRAGMA disable_checkpoint_on_shutdown")?;
        assert_eq!(nearest(&mut connection, 200)?[0], "100");
        connection.query(CHANGES)?;
        assert_eq!(nearest(&mut connection, 101)?, CHANGED);
    }
    {
        let mut connection = open(&path, &[])?;
        assert_eq!(nearest(&mut connection, 101)?, CHANGED);
        connection.query("PRAGMA hnsw_compact_index('points_hnsw')")?;
        connection.query("CHECKPOINT")?;
    }
    let mut connection = open(&path, &[])?;
    assert_eq!(nearest(&mut connection, 101)?, CHANGED);
    assert_eq!(
        rows(&mut connection, "SELECT count FROM pragma_hnsw_index_info()")?,
        ["2991"]
    );
    Ok(())
}

#[test]
fn a_read_only_database_searches_its_index() -> Result<()> {
    let path = path("read-only")?;
    {
        let mut connection = open(&path, &[])?;
        connection.query(POINTS)?;
        connection.query(INDEX)?;
        connection.query("CHECKPOINT; PRAGMA disable_checkpoint_on_shutdown")?;
        connection.query(CHANGES)?;
    }
    let mut connection = open(&path, &[("access_mode", Value::varchar("read_only"))])?;
    assert_eq!(nearest(&mut connection, 101)?, CHANGED);
    Ok(())
}

/// The extension is not needed to keep an index: only to use it.
#[test]
fn changes_without_the_extension_reach_the_index() -> Result<()> {
    let path = path("unloaded")?;
    {
        let mut connection = open(&path, &[])?;
        connection.query(POINTS)?;
        connection.query(INDEX)?;
    }
    {
        let database = Database::open(
            &path,
            &Config {
                load_extensions: false,
                ..Config::default()
            },
        )?;
        let mut connection = database.connect()?;
        connection.query("CREATE TABLE other(i INTEGER); CHECKPOINT")?;
        assert_eq!(
            rows(&mut connection, "SELECT count(*) FROM points WHERE id < 10")?,
            ["10"]
        );
    }
    let mut connection = open(&path, &[])?;
    assert_eq!(nearest(&mut connection, 200)?[0], "100");
    Ok(())
}

#[test]
fn a_transaction_keeps_seeing_the_rows_that_another_one_removes() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut old = database.connect()?;
    old.query("LOAD vss")?;
    old.query(POINTS)?;
    old.query(INDEX)?;
    let mut new = database.connect()?;
    old.query("BEGIN")?;
    let before = nearest(&mut old, 101)?;
    new.query(CHANGES)?;
    assert_eq!(nearest(&mut new, 101)?, CHANGED);
    assert_eq!(nearest(&mut old, 101)?, before);
    new.query("DELETE FROM points WHERE id < 2000")?;
    assert_eq!(nearest(&mut new, 101)?, ["9000", "9001", "2000"]);
    assert_eq!(nearest(&mut old, 101)?, before);
    old.query("COMMIT")?;
    assert_eq!(nearest(&mut old, 101)?, ["9000", "9001", "2000"]);
    Ok(())
}

#[test]
fn a_rolled_back_change_leaves_the_index_as_it_was() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("LOAD vss")?;
    connection.query(POINTS)?;
    connection.query(INDEX)?;
    let before = nearest(&mut connection, 101)?;
    connection.query("BEGIN")?;
    connection.query(CHANGES)?;
    assert_eq!(nearest(&mut connection, 101)?, CHANGED);
    connection.query("ROLLBACK")?;
    assert_eq!(nearest(&mut connection, 101)?, before);
    assert_eq!(
        rows(&mut connection, "SELECT count FROM pragma_hnsw_index_info()")?,
        ["3000"]
    );
    Ok(())
}

fn count(connection: &mut Connection) -> Result<Vec<String>> {
    rows(connection, "SELECT count FROM pragma_hnsw_index_info()")
}

#[test]
fn an_index_counts_the_rows_with_a_vector() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("LOAD vss")?;
    connection.query("CREATE TABLE points(id INTEGER, vec FLOAT[2])")?;
    connection.query(INDEX)?;
    assert_eq!(count(&mut connection)?, ["0"]);
    assert_eq!(nearest(&mut connection, 1)?, [""; 0]);

    connection.query("INSERT INTO points VALUES (1, NULL), (2, [1, 0])")?;
    assert_eq!(count(&mut connection)?, ["1"]);
    assert_eq!(nearest(&mut connection, 1)?, ["2"]);

    connection.query("BEGIN; DELETE FROM points; ROLLBACK")?;
    assert_eq!(nearest(&mut connection, 1)?, ["2"]);

    connection.query("DELETE FROM points WHERE id = 2")?;
    connection.query("PRAGMA hnsw_compact_index('points_hnsw')")?;
    assert_eq!(count(&mut connection)?, ["0"]);
    assert_eq!(rows(&mut connection, "SELECT id FROM points")?, ["1"]);

    connection.query("INSERT INTO points VALUES (3, [3, 0])")?;
    assert_eq!(nearest(&mut connection, 1)?, ["3"]);
    Ok(())
}

#[test]
fn an_index_is_created_and_dropped_with_its_transaction() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("LOAD vss")?;
    connection.query(POINTS)?;
    connection.query(format!("BEGIN; {INDEX}; ROLLBACK"))?;
    assert_eq!(count(&mut connection)?, [""; 0]);
    connection.query(INDEX)?;
    connection.query("BEGIN; DROP INDEX points_hnsw; ROLLBACK")?;
    assert_eq!(nearest(&mut connection, 200)?[0], "100");
    connection.query("DROP INDEX points_hnsw")?;
    assert_eq!(count(&mut connection)?, [""; 0]);
    connection.query(INDEX)?;
    assert_eq!(nearest(&mut connection, 200)?[0], "100");
    Ok(())
}
