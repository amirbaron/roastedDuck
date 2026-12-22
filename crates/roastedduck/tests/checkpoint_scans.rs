//! A checkpoint that merges row groups must not change what a running scan reads.
use roastedduck::{Connection, Database, Error, QueryResult, Result, StreamQueryResult, Streaming};

const ROW_GROUPS: u64 = 10;
const ROW_GROUP_SIZE: u64 = 122_880;

fn stream(connection: &mut Connection, query: &str) -> Result<StreamQueryResult> {
    let statement = roastedduck_parser::parse(query)?
        .pop()
        .ok_or_else(|| Error::internal("Missing SELECT"))?;
    let pending = connection.pending_query(query, statement, Streaming::ToTheEnd)?;
    match connection.execute_pending(&pending)? {
        QueryResult::Stream(stream) => Ok(stream),
        QueryResult::Materialized(_) => Err(Error::internal("Expected a streaming result")),
    }
}

/// Reads the start of the table `db.t`, whose row groups are mostly deleted, checkpoints on
/// another connection, which merges them, and reads on.
fn reads_every_row_across_a_checkpoint(database: &Database) -> Result<()> {
    let mut reader = database.connect()?;
    let mut writer = database.connect()?;
    reader.query("SET threads=1")?;
    reader.query("SET streaming_buffer_size='1KB'")?;
    let rows = ROW_GROUPS * ROW_GROUP_SIZE;
    writer.query(&format!("CREATE TABLE db.t AS SELECT i, 's' || i AS s FROM range({rows}) t(i)"))?;
    writer.query("CHECKPOINT db")?;
    writer.query("DELETE FROM db.t WHERE i % 8 <> 0")?;
    // Lets the committed delete be cleaned up, so that the checkpoint may vacuum.
    writer.query("SELECT 42")?;

    let result = stream(&mut reader, "SELECT i, s FROM db.t")?;
    let mut seen = Vec::new();
    let mut checkpointed = false;
    while let Some(chunk) = reader.fetch(&result)? {
        for row in 0..chunk.len() {
            seen.push(chunk.column(0).get_value(row).as_i64());
        }
        if !checkpointed {
            writer.query("CHECKPOINT db")?;
            checkpointed = true;
        }
    }
    let expected: Vec<Option<i64>> = (0..rows as i64).step_by(8).map(Some).collect();
    assert_eq!(seen.len(), expected.len());
    assert!(seen == expected);

    // The checkpoint merged the row groups: otherwise this tests nothing.
    let groups = writer
        .query("SELECT count(DISTINCT row_group_id)::INTEGER FROM pragma_storage_info('db.t')")?
        .value(0, 0)
        .as_i32();
    assert!(groups < Some(ROW_GROUPS as i32), "{groups:?} row groups");
    assert_eq!(
        writer.query("SELECT count(*)::INTEGER FROM db.t")?.value(0, 0).as_i32(),
        Some(expected.len() as i32)
    );
    Ok(())
}

fn on_file(storage_version: &str) -> Result<()> {
    let directory = std::env::temp_dir().join(format!(
        "roastedduck-checkpoint-scans-{}-{storage_version}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).map_err(|error| Error::internal(error.to_string()))?;
    let path = directory.join("scan.db");
    let database = Database::open_in_memory()?;
    database.connect()?.query(&format!(
        "ATTACH '{}' AS db (STORAGE_VERSION '{storage_version}')",
        path.display()
    ))?;
    reads_every_row_across_a_checkpoint(&database)?;
    drop(database);
    let _ = std::fs::remove_dir_all(&directory);
    Ok(())
}

#[test]
fn scan_of_a_file_with_dense_row_ids() -> Result<()> {
    on_file("v1.0.0")
}

#[test]
fn scan_of_a_file_with_row_id_gaps() -> Result<()> {
    on_file("v2.0.0")
}

#[test]
fn scan_of_an_in_memory_database() -> Result<()> {
    let database = Database::open_in_memory()?;
    database.connect()?.query("ATTACH ':memory:' AS db")?;
    reads_every_row_across_a_checkpoint(&database)
}
