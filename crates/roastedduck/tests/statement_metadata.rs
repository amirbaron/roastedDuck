//! Metadata/client statement operations must preserve native execution and transactions.
use roastedduck::{Database, Error, ErrorKind, QueryResult, Result, Streaming};
use roastedduck_ast::StatementType;
use roastedduck_common::ByteString;

#[test]
fn table_names_and_loading_preserve_active_stream() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    let sql = "SELECT i FROM range(10001) t(i)";
    let statement = connection.extract_statements(sql)?.remove(0);
    let pending = connection.pending_query(sql, statement, Streaming::ToTheEnd)?;
    let QueryResult::Stream(stream) = connection.execute_pending(&pending)? else {
        return Err(Error::internal("Expected stream"));
    };
    let first = connection
        .fetch(&stream)?
        .ok_or_else(|| Error::internal("Missing first batch"))?;
    let mut count = first.len();
    let mut sum: i64 = (0..first.len())
        .filter_map(|row| first.column(0).get_value(row).as_i64())
        .sum();
    assert_eq!(
        connection
            .table_names("SELECT * FROM absent_table", false)?
            .into_iter()
            .collect::<Vec<_>>(),
        vec![ByteString::from("absent_table")]
    );
    assert!(connection.table_names("PRAGMA version", false)?.is_empty());
    assert!(connection.table_names("SELECT 1;SELECT 2", false).is_err());
    connection.load_extension("core_functions")?;
    while let Some(chunk) = connection.fetch(&stream)? {
        count += chunk.len();
        sum += (0..chunk.len())
            .filter_map(|row| chunk.column(0).get_value(row).as_i64())
            .sum::<i64>();
    }
    assert_eq!((count, sum), (10001, 50_005_000));
    Ok(())
}
#[test]
fn table_names_preserve_explicit_transaction_and_rollback() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("CREATE TABLE t(i INTEGER)")?;
    connection.query("BEGIN")?;
    connection.query("INSERT INTO t VALUES(42)")?;
    assert_eq!(connection.table_names("SELECT * FROM t", false)?.len(), 1);
    assert!(connection.table_names("SELECT FROM", false).is_err());
    assert_eq!(
        connection.query("SELECT i FROM t")?.value(0, 0).as_i32(),
        Some(42)
    );
    connection.query("ROLLBACK")?;
    assert_eq!(connection.query("FROM t")?.row_count(), 0);
    Ok(())
}
#[test]
fn owned_pragma_statement_uses_native_preprocessor() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    let parsed = connection.extract_statements("PRAGMA version")?;
    assert_eq!(parsed[0].statement_type(), StatementType::PragmaStatement);
    let written = parsed
        .into_iter()
        .next()
        .ok_or_else(|| Error::internal("no statement"))?;
    let expanded = connection.expand_to_single(written.clone())?;
    assert_eq!(expanded.statement_type(), StatementType::SelectStatement);
    let result = connection.execute_statement("PRAGMA version", written)?;
    assert_eq!(result.statement_type(), StatementType::SelectStatement);
    assert_eq!(result.value(0, 0).as_str(), Some("v2.0.1"));
    Ok(())
}
#[test]
fn direct_load_obeys_external_access_setting() -> Result<()> {
    let mut config = roastedduck::Config::default();
    config.set_option_by_name("enable_external_access", roastedduck::Value::boolean(false))?;
    let mut connection = Database::open(":memory:", &config)?.connect()?;
    connection.load_extension("core_functions")?;
    let error = connection
        .load_extension("/not-present/native-extension.duckdb_extension")
        .err()
        .ok_or_else(|| Error::internal("Loading a file must be denied"))?;
    assert_eq!(error.kind(), ErrorKind::Permission);
    Ok(())
}

#[test]
fn query_parser_settings_apply_to_subsequent_statements() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    let result = connection.query(
        "SET integer_division=true; SET preserve_identifier_case=false;
         SELECT 2/4 AS MyColumn, ';' AS Semi;",
    )?;
    assert_eq!(result.names()[0].as_bytes(), b"mycolumn");
    assert_eq!(result.value(0, 0).to_varchar()?, "0");
    assert_eq!(result.value(1, 0).to_varchar()?, ";");
    let result = connection.query("RESET integer_division; SELECT 2/4")?;
    assert_eq!(result.value(0, 0).to_varchar()?, "0.5");
    Ok(())
}

#[test]
fn parse_failure_belongs_to_the_transaction_at_the_cursor() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    let mut batch = connection.iterate_statements(b"BEGIN; SELECT FROM;")?;
    let begin = batch.next_statement(&mut connection)?.unwrap();
    connection.execute_statement(begin.query.clone(), begin)?;
    assert!(batch.next_statement(&mut connection).is_err());
    assert!(connection.query("SELECT 1").is_err());
    connection.query("ROLLBACK")?;
    connection.query("BEGIN")?;
    assert!(batch.next_statement(&mut connection)?.is_none());
    connection.query("SELECT 1")?;
    connection.query("ROLLBACK")?;
    Ok(())
}

#[test]
fn submitted_stream_exposes_schema_before_a_runtime_error() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    let sql = "SELECT CAST('bad' AS INTEGER) AS v";
    let statement = connection.extract_statements(sql)?.remove(0);
    let pending = connection.pending_query(sql, statement, Streaming::ReadOnly)?;
    let QueryResult::Stream(stream) = connection.submit_pending(&pending)? else {
        return Err(Error::internal("Expected a read-only stream"));
    };
    assert_eq!(stream.names()[0].as_bytes(), b"v");
    let failure = connection.fetch(&stream).unwrap_err();
    assert_eq!(failure.kind(), ErrorKind::Conversion);
    assert!(!connection.stream_is_open(&stream));
    assert_eq!(connection.query("SELECT 1")?.row_count(), 1);
    Ok(())
}
