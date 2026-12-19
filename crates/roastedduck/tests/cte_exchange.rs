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
