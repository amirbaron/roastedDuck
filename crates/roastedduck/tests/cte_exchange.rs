//! Stream a materialized CTE through a result buffer much smaller than the input.
//! Closing or failing a reader must release any producer waiting for buffer space.
use roastedduck::{Connection, Database, Error, QueryResult, Result, StreamQueryResult, Streaming};

const ROWS: i64 = 100_003;
const INPUT: &str = "WITH d AS MATERIALIZED (SELECT i FROM range(100003) t(i)) SELECT i FROM d";

fn stream(connection: &mut Connection, sql: &str) -> Result<StreamQueryResult> {
    let statement = roastedduck_parser::parse(sql)?
        .pop()
        .ok_or_else(|| Error::internal("missing SELECT"))?;
    let pending = connection.pending_query(sql, statement, Streaming::ToTheEnd)?;
    match connection.execute_pending(&pending)? {
        QueryResult::Stream(stream) => Ok(stream),
        QueryResult::Materialized(_) => Err(Error::internal("expected a streaming result")),
    }
}

fn connection(threads: usize) -> Result<Connection> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query(&format!(
        "SET threads={threads}; SET max_streaming_buffer_size='32KB'"
    ))?;
    Ok(con)
}

fn read_all(con: &mut Connection) -> Result<()> {
    let stream = stream(con, INPUT)?;
    let mut next = 0;
    while let Some(chunk) = con.fetch(&stream)? {
        for row in 0..chunk.len() {
            assert_eq!(chunk.column(0).get_value(row).as_i64(), Some(next));
            next += 1;
        }
    }
    assert_eq!(next, ROWS);
    Ok(())
}

#[test]
fn close_unread_or_partially_read_then_resume_on_same_connection() -> Result<()> {
    for threads in [1, 4] {
        let mut con = connection(threads)?;
        for chunks in [0, 1, 7] {
            let stream = stream(&mut con, INPUT)?;
            for _ in 0..chunks {
                assert!(con.fetch(&stream)?.is_some());
            }
            con.close_query(stream.id());
            read_all(&mut con)?;
        }
    }
    Ok(())
}

#[test]
fn producer_and_reader_errors_leave_the_connection_reusable() -> Result<()> {
    for threads in [1, 4] {
        let mut con = connection(threads)?;
        for sql in [
            "WITH d AS MATERIALIZED (SELECT CASE WHEN i=90000 THEN error('cte failure') ELSE i END AS v
                FROM range(100003) t(i)) SELECT v FROM d",
            "WITH d AS MATERIALIZED (SELECT i FROM range(100003) t(i))
                SELECT CASE WHEN i=90000 THEN error('cte failure') ELSE i END FROM d",
        ] {
            let result = stream(&mut con, sql).and_then(|stream| {
                while con.fetch(&stream)?.is_some() {}
                Ok(())
            });
            let error = result.expect_err("stream should propagate the error");
            assert!(error.to_string().contains("cte failure"), "{error}");
            read_all(&mut con)?;
        }
    }
    Ok(())
}

#[test]
fn interrupt_ordered_union_then_drain_another_query() -> Result<()> {
    for threads in [1, 4] {
        let mut con = connection(threads)?;
        con.query("CREATE TABLE items AS SELECT i FROM range(500003) r(i)")?;
        let sql = "WITH d AS MATERIALIZED (
                       SELECT i FROM items UNION ALL SELECT i+500003 FROM items
                   ) SELECT i FROM d";
        let result = stream(&mut con, sql)?;
        let first = con.fetch(&result)?.expect("first batch");
        assert_eq!(first.column(0).get_value(0).as_i64(), Some(0));
        con.client_handle().interrupt();
        let error = loop {
            match con.fetch(&result) {
                Err(error) => break error,
                Ok(None) => panic!("interrupted stream unexpectedly drained"),
                Ok(Some(_)) => {}
            }
        };
        assert!(error.to_string().contains("Interrupted"), "{error}");
        read_all(&mut con)?;
    }
    Ok(())
}

#[test]
fn sparse_ordered_batches_and_early_limits_survive_reexecution() -> Result<()> {
    let mut con = connection(4)?;
    con.query("PRAGMA verify_parallelism; CREATE TABLE items AS SELECT i FROM range(500003) r(i)")?;
    for limit in [1_i64, 2047, 122881, 500004, 1, 500004] {
        con.query(&format!(
            "CREATE OR REPLACE TABLE retained AS
             WITH source AS MATERIALIZED (
                SELECT i FROM items UNION ALL SELECT i+500003 FROM items
             ), filtered AS MATERIALIZED (
                SELECT i FROM source WHERE i%2=0
             )
             SELECT i FROM filtered LIMIT {limit}"
        ))?;
        let result = con.query("SELECT count(*),count(*) FILTER (WHERE i != 2 * rowid) FROM retained")?;
        assert_eq!(result.value(0, 0).as_i64(), Some(limit.min(500003)));
        assert_eq!(result.value(1, 0).as_i64(), Some(0));
    }
    Ok(())
}
