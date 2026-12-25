//! Sources that work in stages (range joins, `ASOF` joins, windows) under a streamed result
//! with a small buffer: a task that holds rows for the reader must not keep the others from
//! giving their thread back, or nobody is left to read.
use roastedduck::{Connection, Database, Error, QueryResult, Result, Streaming};

/// Reads all rows of `sql` through a streamed result.
fn streamed_rows(connection: &mut Connection, sql: &str) -> Result<usize> {
    let statement = roastedduck_parser::parse(sql)?
        .pop()
        .ok_or_else(|| Error::internal("missing SELECT"))?;
    let pending = connection.pending_query(sql, statement, Streaming::ToTheEnd)?;
    let QueryResult::Stream(stream) = connection.execute_pending(&pending)? else {
        return Err(Error::internal("expected a streaming result"));
    };
    let mut rows = 0;
    while let Some(chunk) = connection.fetch(&stream)? {
        rows += chunk.len();
    }
    Ok(rows)
}

fn check(sql: &str) -> Result<()> {
    for threads in [2, 4, 8] {
        let mut connection = Database::open_in_memory()?.connect()?;
        connection.query("SET preserve_insertion_order = false")?;
        connection.query(format!(
            "SET threads = {threads}; SET streaming_buffer_size = '1KB'"
        ))?;
        connection.query("CREATE TABLE a AS SELECT i, hash(i) % 200 AS n FROM range(60_000) t(i)")?;
        connection.query("CREATE TABLE b AS SELECT i, i % 200 AS n FROM range(20_000) t(i)")?;
        let count = connection.query(format!("SELECT count(*) FROM ({sql})"))?;
        let expected = count.value(0, 0).as_i64();
        for _ in 0..20 {
            assert_eq!(Some(streamed_rows(&mut connection, sql)? as i64), expected);
        }
    }
    Ok(())
}

#[test]
fn range_join() -> Result<()> {
    check("SELECT a.i, b.i FROM a JOIN b ON a.i > b.i AND a.n < b.n AND b.i < 30 WHERE hash(a.i) % 100 = 1")
}

#[test]
fn full_range_join() -> Result<()> {
    check("SELECT a.i, b.i FROM a FULL JOIN b ON a.i > b.i * 20 AND a.n < b.n - 197")
}

#[test]
fn asof_join() -> Result<()> {
    check("SELECT a.i, b.i FROM a ASOF FULL JOIN b ON a.n = b.n AND a.i >= b.i + 30_000")
}

#[test]
fn window() -> Result<()> {
    check("SELECT i, sum(i) OVER (PARTITION BY n % 5 ORDER BY i) FROM a")
}
