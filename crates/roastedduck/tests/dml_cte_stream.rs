//! Results of data-modifying CTEs that the client does not read to the end (M3 part 1 review,
//! B1). A SELECT streams only if it returns rows (DuckDB 2.0.1's `StreamsByDefault`): a body
//! without `RETURNING` makes it return changed rows, so it runs to its end before its result is
//! handed out. A stream closed before its end abandons its statement (`AbortInternal`): the
//! auto-commit transaction is rolled back and an explicit one aborted.
use roastedduck::{Connection, Database, Error, QueryResult, Result, Streaming, Value};

fn connection() -> Result<Connection> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("CREATE TABLE u(i INTEGER); INSERT INTO u VALUES (1), (2), (3)")?;
    Ok(connection)
}

/// Starts `sql` as a pending query whose result streams as `stream` asks.
fn start(connection: &mut Connection, sql: &str, stream: Streaming) -> Result<QueryResult> {
    let statement = roastedduck_parser::parse(sql)?
        .pop()
        .ok_or_else(|| Error::internal("no statement"))?;
    let pending = connection.pending_query(sql, statement, stream)?;
    connection.execute_pending(&pending)
}

/// Fetches `chunks` chunks of a streaming result and closes it before its end; a materialized
/// result is dropped. Returns whether the result streamed.
fn close_after(connection: &mut Connection, result: QueryResult, chunks: usize) -> Result<bool> {
    match result {
        QueryResult::Materialized(_) => Ok(false),
        QueryResult::Stream(stream) => {
            for _ in 0..chunks {
                if connection.fetch(&stream)?.is_none() {
                    break;
                }
            }
            connection.close_query(stream.id());
            Ok(true)
        }
    }
}

fn count_and_sum(connection: &mut Connection) -> Result<(Value, Value)> {
    let result = connection.query("SELECT count(*), sum(i)::BIGINT FROM u")?;
    Ok((result.value(0, 0), result.value(1, 0)))
}

fn state(count: i64, sum: i64) -> (Value, Value) {
    (Value::bigint(count), Value::bigint(sum))
}

#[test]
fn bodies_without_returning_run_to_their_end() -> Result<()> {
    let mut connection = connection()?;
    for (sql, expected) in [
        ("WITH d AS (DELETE FROM u WHERE i = 1) SELECT 'done'", state(2, 5)),
        ("WITH x AS (INSERT INTO u VALUES (10)) SELECT 42", state(3, 15)),
        (
            "WITH x AS (UPDATE u SET i = -i WHERE i = 2) SELECT * FROM range(100000)",
            state(3, 11),
        ),
        (
            "WITH x AS (INSERT INTO u SELECT range FROM range(5000)) SELECT * FROM range(100000)",
            state(5003, 12_497_511),
        ),
    ] {
        let result = start(&mut connection, sql, Streaming::ToTheEnd)?;
        assert!(!close_after(&mut connection, result, 1)?, "{sql} must not stream");
        assert_eq!(count_and_sum(&mut connection)?, expected, "{sql}");
    }
    Ok(())
}

#[test]
fn a_returning_body_streams_and_closing_early_rolls_it_back() -> Result<()> {
    let mut connection = connection()?;
    for sql in [
        "WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT 42",
        "WITH x AS (DELETE FROM u WHERE i = 1 RETURNING *) SELECT i FROM x",
        "WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT * FROM range(100000)",
        // The first body decides, as in C++.
        "WITH a AS (INSERT INTO u VALUES (7) RETURNING *), b AS (DELETE FROM u WHERE i = 2) SELECT 1",
    ] {
        let result = start(&mut connection, sql, Streaming::ToTheEnd)?;
        assert!(close_after(&mut connection, result, 1)?, "{sql} must stream");
        assert_eq!(count_and_sum(&mut connection)?, state(3, 6), "{sql}");
    }
    // Read to its end, the stream commits.
    let result = start(
        &mut connection,
        "WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT 42",
        Streaming::ToTheEnd,
    )?;
    assert!(close_after(&mut connection, result, 2)?);
    assert_eq!(count_and_sum(&mut connection)?, state(4, 13));
    Ok(())
}

#[test]
fn a_new_query_leaves_an_open_writing_stream_intact() -> Result<()> {
    let mut connection = connection()?;
    let result = start(
        &mut connection,
        "WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT * FROM range(100000)",
        Streaming::ToTheEnd,
    )?;
    let QueryResult::Stream(stream) = result else {
        return Err(Error::internal("expected a stream"));
    };
    assert!(connection.fetch(&stream)?.is_some());
    let error = count_and_sum(&mut connection).expect_err("open stream must hold the connection");
    assert_eq!(error.kind(), roastedduck::ErrorKind::ResourceInUse);
    assert!(connection.stream_is_open(&stream));
    assert!(connection.fetch(&stream)?.is_some());
    connection.close_query(stream.id());
    assert!(!connection.stream_is_open(&stream));
    assert_eq!(count_and_sum(&mut connection)?, state(3, 6));
    Ok(())
}

#[test]
fn closing_a_writing_stream_early_aborts_the_explicit_transaction() -> Result<()> {
    let mut connection = connection()?;
    connection.query("BEGIN")?;
    let result = start(
        &mut connection,
        "WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT 42",
        Streaming::ToTheEnd,
    )?;
    assert!(close_after(&mut connection, result, 1)?);
    let error = connection
        .query("SELECT count(*) FROM u")
        .expect_err("the transaction is aborted");
    assert!(
        error
            .to_string()
            .contains("Current transaction is aborted (please ROLLBACK)"),
        "{error}"
    );
    connection.query("ROLLBACK")?;
    assert_eq!(count_and_sum(&mut connection)?, state(3, 6));

    // A stream that writes nothing leaves the transaction usable; a body without RETURNING ran
    // to its end and stays.
    connection.query("BEGIN")?;
    let result = start(
        &mut connection,
        "SELECT * FROM range(100000)",
        Streaming::ToTheEnd,
    )?;
    assert!(close_after(&mut connection, result, 1)?);
    let result = start(
        &mut connection,
        "WITH x AS (INSERT INTO u VALUES (10)) SELECT 42",
        Streaming::ToTheEnd,
    )?;
    assert!(!close_after(&mut connection, result, 1)?);
    connection.query("COMMIT")?;
    assert_eq!(count_and_sum(&mut connection)?, state(4, 16));
    Ok(())
}

#[test]
fn a_client_that_may_stop_streams_only_queries_that_write_nothing() -> Result<()> {
    let mut connection = connection()?;
    let result = start(
        &mut connection,
        "WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT * FROM range(100000)",
        Streaming::ReadOnly,
    )?;
    assert!(!close_after(&mut connection, result, 1)?);
    assert_eq!(count_and_sum(&mut connection)?, state(4, 13));
    let result = start(&mut connection, "SELECT * FROM u", Streaming::ReadOnly)?;
    assert!(close_after(&mut connection, result, 1)?);
    Ok(())
}

#[test]
fn execute_never_streams() -> Result<()> {
    let mut connection = connection()?;
    connection.query("PREPARE p AS WITH x AS (INSERT INTO u VALUES (7) RETURNING *) SELECT 42")?;
    let result = start(&mut connection, "EXECUTE p", Streaming::ToTheEnd)?;
    assert!(!close_after(&mut connection, result, 1)?);
    assert_eq!(count_and_sum(&mut connection)?, state(4, 13));
    // A prepared SELECT is a SELECT.
    let prepared = connection.prepare("WITH x AS (INSERT INTO u VALUES (8) RETURNING *) SELECT 42")?;
    let values = roastedduck_common::CaseInsensitiveMap::<Value>::new();
    let result = connection.execute_prepared(&prepared, &values, Streaming::ToTheEnd)?;
    assert!(close_after(&mut connection, result, 1)?);
    assert_eq!(count_and_sum(&mut connection)?, state(4, 13));
    Ok(())
}

#[test]
fn statement_triggers_follow_their_statement() -> Result<()> {
    let mut connection = connection()?;
    connection.query(
        "CREATE TABLE lg(w VARCHAR); CREATE TABLE tt(i INTEGER); \
         CREATE TRIGGER a_ins AFTER INSERT ON tt INSERT INTO lg VALUES ('ai')",
    )?;
    for sql in [
        "INSERT INTO tt VALUES (5) RETURNING *",
        "WITH x AS (INSERT INTO tt VALUES (6)) SELECT 42",
        "WITH x AS (INSERT INTO tt VALUES (7) RETURNING *) SELECT 42",
    ] {
        let result = start(&mut connection, sql, Streaming::ToTheEnd)?;
        close_after(&mut connection, result, 1)?;
    }
    let result = connection
        .query("SELECT string_agg(i::VARCHAR, ',' ORDER BY i), (SELECT count(*) FROM lg) FROM tt")?;
    assert_eq!(result.value(0, 0), Value::varchar("5,6"));
    assert_eq!(result.value(1, 0), Value::bigint(2));
    Ok(())
}


#[test]
fn completed_pending_writes_survive_connection_reuse() -> Result<()> {
    use roastedduck::PendingExecutionResult;
    let mut connection = connection()?;
    connection.query("SET threads=1")?;
    let sql = "INSERT INTO u VALUES (7) RETURNING i";
    let statement = connection.extract_statements(sql)?.remove(0);
    let pending = connection.pending_query(sql, statement, Streaming::Off)?;
    for _ in 0..1000 {
        if matches!(
            connection.execute_task(&pending)?,
            PendingExecutionResult::ExecutionFinished | PendingExecutionResult::ResultReady
        ) {
            break;
        }
    }
    assert_eq!(count_and_sum(&mut connection)?, state(4, 13));
    let QueryResult::Materialized(result) = connection.execute_pending(&pending)? else {
        return Err(Error::internal("expected collected rows"));
    };
    assert_eq!(result.value(0, 0), Value::integer(7));
    Ok(())
}
