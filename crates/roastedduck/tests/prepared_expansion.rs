//! DuckDB 2.0 prepares the statement as written and expands it at execution.
use roastedduck::{Database, Error, PendingExecutionResult, QueryResult, Result, Streaming, Value};
use roastedduck_ast::{SqlStatement, SqlStatementKind, StatementType};
use roastedduck_common::CaseInsensitiveMap;

#[test]
fn pivot_rebinds_its_columns_each_time() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE sales(y INTEGER, amount INTEGER); INSERT INTO sales VALUES (2023, 5)")?;
    let sql = "PIVOT sales ON y USING sum(amount)";
    let mut written = con.extract_statements_to_run(sql.as_bytes())?;
    assert_eq!(written.len(), 1);
    let prepared = con.prepare_statement(written.remove(0))?;
    assert_eq!(prepared.statement_type(), StatementType::MultiStatement);
    assert_eq!(prepared.names(), &["unknown"]);
    let values: CaseInsensitiveMap<Value> = CaseInsensitiveMap::new();
    for count in [1, 2] {
        let QueryResult::Materialized(result) =
            con.execute_prepared(&prepared, &values, Streaming::ToTheEnd)?
        else {
            return Err(Error::internal("expanded PIVOT unexpectedly streamed"));
        };
        assert_eq!(result.statement_type(), StatementType::MultiStatement);
        assert_eq!(result.column_count(), count);
        assert_eq!(result.names()[0], "2023");
        if count == 1 {
            con.query("INSERT INTO sales VALUES (2024, 7)")?;
        } else {
            assert_eq!(result.names()[1], "2024");
            assert_eq!(result.value(1, 0).to_varchar()?, "7");
        }
    }
    Ok(())
}

#[test]
fn failure_and_abandonment_roll_back_earlier_steps() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("SET threads=1; CREATE TABLE t(i INT)")?;
    let values: CaseInsensitiveMap<Value> = CaseInsensitiveMap::new();
    for fail in [true, false] {
        let last = if fail {
            "SELECT * FROM missing_table"
        } else {
            "SELECT i FROM range(100000) r(i)"
        };
        let steps = con.extract_statements(&format!("INSERT INTO t VALUES (7); {last}"))?;
        let prepared = con.prepare_statement(SqlStatement::new(SqlStatementKind::Multi(steps)))?;
        let pending = con.pending_prepared(&prepared, &values, Streaming::Off)?;
        if fail {
            let err = con
                .execute_pending(&pending)
                .expect_err("binding the second statement must fail");
            assert!(err.to_string().contains("missing_table"));
        } else {
            let state = con.execute_task(&pending)?;
            assert!(!matches!(
                state,
                PendingExecutionResult::ResultReady | PendingExecutionResult::ExecutionFinished
            ));
            con.close_query(pending.id());
        }
        assert_eq!(con.query("FROM t")?.row_count(), 0);
    }
    Ok(())
}
