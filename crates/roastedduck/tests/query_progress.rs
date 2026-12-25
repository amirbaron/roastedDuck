//! Public pending progress follows DuckDB 2.0.1 (scripts/capi-tests/query-progress.py).
use roastedduck::{Connection, Database, Error, PendingExecutionResult, QueryResult, Result, Streaming};

fn connection() -> Result<Connection> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("SET threads=1; SET enable_progress_bar=true; SET enable_progress_bar_print=false")?;
    Ok(connection)
}

fn scalar(connection: &mut Connection, result: QueryResult) -> Result<i64> {
    match result {
        QueryResult::Materialized(result) => result
            .value(0, 0)
            .as_i64()
            .ok_or_else(|| Error::internal("Expected a BIGINT scalar")),
        QueryResult::Stream(stream) => {
            let chunk = connection
                .fetch(&stream)?
                .ok_or_else(|| Error::internal("Missing scalar chunk"))?;
            let value = chunk
                .column(0)
                .get_value(0)
                .as_i64()
                .ok_or_else(|| Error::internal("Expected a streaming BIGINT"))?;
            assert!(connection.fetch(&stream)?.is_none());
            Ok(value)
        }
    }
}

#[test]
fn unsupported_source_reports_zero_only_when_a_stream_is_ready() -> Result<()> {
    for allow_stream in [Streaming::Off, Streaming::ToTheEnd] {
        let mut connection = connection()?;
        let sql = "SELECT 42::BIGINT AS answer";
        let statement = connection.extract_statements(sql)?.remove(0);
        let pending = connection.pending_query(sql, statement, allow_stream)?;
        let client = connection.client_handle();
        assert_eq!(client.query_progress().percentage, 0.0);
        let mut ready = false;
        for _ in 0..100 {
            let state = connection.execute_task(&pending)?;
            let progress = client.query_progress();
            let observable = matches!(
                state,
                PendingExecutionResult::ResultReady | PendingExecutionResult::ExecutionFinished
            );
            let streaming = matches!(allow_stream, Streaming::ToTheEnd);
            assert_eq!(
                progress.percentage,
                if observable && streaming { 0.0 } else { -1.0 }
            );
            assert_eq!(progress.rows_processed, 0);
            assert_eq!(progress.total_rows_to_process, 0);
            if matches!(
                state,
                PendingExecutionResult::ResultReady | PendingExecutionResult::ExecutionFinished
            ) {
                ready = true;
                break;
            }
        }
        assert!(ready, "Bounded constant query must finish");
        let result = connection.execute_pending(&pending)?;
        assert_eq!(scalar(&mut connection, result)?, 42);
        assert_eq!(connection.query("SELECT 43")?.value(0, 0).as_i32(), Some(43));
    }
    Ok(())
}

#[test]
fn pending_progress_counts_the_emitted_aggregate_but_excludes_the_collector() -> Result<()> {
    for allow_stream in [Streaming::Off, Streaming::ToTheEnd] {
        let mut connection = connection()?;
        let sql = "SELECT sum(i % 97)::BIGINT FROM range(1000000)t(i)";
        let statement = connection.extract_statements(sql)?.remove(0);
        let pending = connection.pending_query(sql, statement, allow_stream)?;
        let client = connection.client_handle();
        let mut known_zero = false;
        let mut ready = false;
        for _ in 0..1000 {
            let state = connection.execute_task(&pending)?;
            let progress = client.query_progress();
            known_zero |= progress.percentage == 0.0 && progress.total_rows_to_process > 0;
            if progress.total_rows_to_process > 0 {
                assert_eq!(progress.total_rows_to_process, 1_000_001);
            }
            if matches!(
                state,
                PendingExecutionResult::ResultReady | PendingExecutionResult::ExecutionFinished
            ) {
                ready = true;
                if matches!(allow_stream, Streaming::ToTheEnd) {
                    assert_eq!(progress.percentage, 100.0);
                    assert_eq!(progress.rows_processed, 1_000_001);
                    assert_eq!(progress.total_rows_to_process, 1_000_001);
                } else {
                    assert_eq!(progress.percentage, -1.0);
                    assert_eq!(progress.rows_processed, 0);
                    assert_eq!(progress.total_rows_to_process, 0);
                }
                break;
            }
        }
        assert!(ready, "Bounded range query must finish");
        assert!(
            known_zero,
            "A known source publishes totals before percentage increases"
        );
        let result = connection.execute_pending(&pending)?;
        assert_eq!(scalar(&mut connection, result)?, 47_999_055);
    }
    Ok(())
}

#[test]
fn empty_range_counts_only_the_aggregate_and_close_resets_progress() -> Result<()> {
    let mut connection = connection()?;
    let sql = "SELECT count(*)::BIGINT FROM range(0)";
    let statement = connection.extract_statements(sql)?.remove(0);
    let pending = connection.pending_query(sql, statement, Streaming::ToTheEnd)?;
    let client = connection.client_handle();
    for _ in 0..100 {
        if matches!(
            connection.execute_task(&pending)?,
            PendingExecutionResult::ResultReady | PendingExecutionResult::ExecutionFinished
        ) {
            break;
        }
    }
    let QueryResult::Stream(stream) = connection.execute_pending(&pending)? else {
        return Err(Error::internal("Expected streaming count result"));
    };
    let ready = client.query_progress();
    assert_eq!(ready.percentage, 50.0);
    assert_eq!(ready.rows_processed, 1);
    assert_eq!(ready.total_rows_to_process, 2);
    assert!(connection.fetch(&stream)?.is_some());
    let fetched = client.query_progress();
    assert_eq!(fetched.percentage, 50.0);
    assert_eq!(fetched.rows_processed, 0);
    assert_eq!(fetched.total_rows_to_process, 0);
    connection.close_query(stream.id());
    assert_eq!(client.query_progress().percentage, -1.0);
    let _next = connection.prepare("SELECT 43")?;
    assert_eq!(client.query_progress().percentage, -1.0);
    assert_eq!(connection.query("SELECT 43")?.value(0, 0).as_i32(), Some(43));
    Ok(())
}

#[test]
fn failed_progress_check_does_not_leak_into_the_next_execution() -> Result<()> {
    let mut con = connection()?;
    con.query("SET debug_verify_progress = 'error'")?;
    let sql = "SELECT sum(i) FROM unnest(range(5000)) t(i)";
    for _ in 0..2 {
        let error = con.query(sql).expect_err("multi-chunk UNNEST has no progress");
        assert!(
            error.to_string().contains("UNSUPPORTED_SOURCE [UNNEST]"),
            "{error}"
        );
        con.query("SET debug_verify_progress_ignore=' unsupported_source:unnest '")?;
        assert_eq!(con.query(sql)?.value(0, 0).as_i128(), Some(12_497_500));
        con.query("RESET debug_verify_progress_ignore")?;
        assert_eq!(
            con.query("SELECT sum(i) FROM range(5000) t(i)")?
                .value(0, 0)
                .as_i128(),
            Some(12_497_500)
        );
    }
    Ok(())
}

#[test]
fn streaming_limit_keeps_a_reusable_connection_in_verification_mode() -> Result<()> {
    let mut con = connection()?;
    con.query("SET debug_verify_progress='error'; SET threads=4; SET max_streaming_buffer_size='32KB'")?;
    con.query("CREATE TABLE t AS SELECT i FROM range(300007) r(i)")?;
    for limit in [20000, 300007] {
        let sql = format!("WITH c AS MATERIALIZED (SELECT * FROM t) SELECT i FROM c LIMIT {limit}");
        let statement = con.extract_statements(&sql)?.remove(0);
        let pending = con.pending_query(&sql, statement, Streaming::ToTheEnd)?;
        let QueryResult::Stream(stream) = con.execute_pending(&pending)? else {
            return Err(Error::internal("expected streaming CTE result"));
        };
        let mut rows = 0;
        while let Some(chunk) = con.fetch(&stream)? {
            rows += chunk.len();
        }
        assert_eq!(rows, limit);
    }
    Ok(())
}
