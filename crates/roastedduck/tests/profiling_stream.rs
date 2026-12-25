//! Profiling must finish real streaming counters without collecting the output again.
use roastedduck::{
    Connection, Database, Error, ProfileResult, ProfileValue, QueryResult, Result, StreamQueryResult,
    Streaming,
};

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

/// The operator called `name` at or below the listed operators.
fn find_operator<'a>(operators: &'a ProfileResult, name: &str) -> Option<&'a ProfileResult> {
    let ProfileResult::List(operators) = operators else {
        return None;
    };
    operators.iter().find_map(|operator| match operator.get("name") {
        Some(ProfileResult::Value(ProfileValue::Text(text))) if text.as_bytes() == name.as_bytes() => {
            Some(operator)
        }
        _ => operator
            .get("children")
            .and_then(|children| find_operator(children, name)),
    })
}

#[test]
fn exhausted_stream_flushes_rows_bytes_and_scan_metrics() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("SET threads=1")?;
    connection.enable_profiling();
    let result = stream(&mut connection, "SELECT i FROM range(10001) t(i)")?;
    let mut rows = 0;
    while let Some(chunk) = connection.fetch(&result)? {
        rows += chunk.len();
    }
    assert_eq!(rows, 10001);
    let profile = connection
        .profiling_result()
        .ok_or_else(|| Error::internal("Missing profile"))?;
    let scan = profile
        .get("operator")
        .and_then(|operators| find_operator(operators, "RANGE"))
        .ok_or_else(|| Error::internal("Missing scan"))?;
    let metric = |name: &str| match scan.get(name) {
        Some(ProfileResult::Value(value)) => Some(value.clone()),
        _ => None,
    };
    assert_eq!(metric("intermediate_rows"), Some(ProfileValue::UInt(10001)));
    assert_eq!(metric("intermediate_size_bytes"), Some(ProfileValue::UInt(80008)));
    connection.disable_profiling();
    assert!(
        connection
            .profiling_information("json")?
            .as_ref()
            .windows(8)
            .any(|v| v == b"disabled")
    );
    Ok(())
}

#[test]
fn closing_unread_stream_allows_another_query() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("SET threads=1")?;
    connection.enable_profiling();
    let result = stream(&mut connection, "SELECT i FROM range(100000000) t(i)")?;
    let chunk = connection
        .fetch(&result)?
        .ok_or_else(|| Error::internal("Missing first chunk"))?;
    assert!(chunk.len() <= 2048);
    connection.close_query(result.id());
    connection.disable_profiling();
    assert_eq!(connection.query("SELECT 42")?.value(0, 0).as_i32(), Some(42));
    Ok(())
}
