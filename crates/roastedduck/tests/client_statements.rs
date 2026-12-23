//! What a client asks about statements without running them, and the results it keeps.

#![allow(clippy::expect_used, clippy::panic, reason = "a helper that fails its test")]

use roastedduck::progress_bar::{ProgressBarDisplay, ProgressBarDisplays};
use roastedduck::{
    Connection, DataChunk, Database, ErrorKind, FetchStep, FormattedUnit, LogicalType, ParameterValues,
    PendingExecutionResult, QueryResult, Result, ResultFormat, SqlStatement, StatementReturnType, Streaming,
    UnitWriter, Value,
};
use roastedduck_ast::{
    ColumnDataRef, LimitModifier, LimitValueType, ParsedExpression, QueryNodeKind, ResultModifier,
    SqlStatementKind, TableRefKind,
};
use roastedduck_parser::build;
use roastedduck_types::ColumnDataCollection;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn connect() -> Result<Connection> {
    Database::open_in_memory()?.connect()
}

fn parse(connection: &mut Connection, sql: &str) -> Result<SqlStatement> {
    let mut statements = connection.parse_statements(sql.as_bytes(), false)?;
    Ok(statements.next_statement(connection)?.expect("a statement"))
}

fn values(value: Value) -> ParameterValues {
    let mut values = ParameterValues::default();
    values.insert("1", value);
    values
}

#[test]
fn binding_reports_columns_parameters_and_writes_and_runs_nothing() -> Result<()> {
    let mut connection = connect()?;
    connection.query("create table t(i integer)")?;
    let statement = parse(&mut connection, "insert into t select $1::integer")?;
    let signature = connection.bind_statement(statement)?;
    assert_eq!(signature.types, [LogicalType::BIGINT]);
    assert_eq!(signature.properties.return_type, StatementReturnType::ChangedRows);
    assert!(signature.writes);
    assert_eq!(signature.parameters.len(), 1);
    assert_eq!(connection.query("from t")?.row_count(), 0);

    let statement = parse(&mut connection, "select $1 + 1")?;
    let signature = connection.bind_statement_with(statement, &values(Value::double(1.5)))?;
    assert_eq!(signature.types, [LogicalType::DOUBLE]);
    assert!(!signature.writes);
    Ok(())
}

#[test]
fn an_error_of_a_bind_leaves_the_transaction_valid() -> Result<()> {
    let mut connection = connect()?;
    connection.query("begin")?;
    let statement = parse(&mut connection, "select 'x'::integer + missing")?;
    assert_eq!(
        connection.bind_statement(statement).unwrap_err().kind(),
        ErrorKind::Binder
    );
    assert_eq!(
        parse(&mut connection, "selec 1").unwrap_err().kind(),
        ErrorKind::Parser
    );
    assert_eq!(connection.query("select 1")?.row_count(), 1);
    // An error of a statement that was to run aborts it.
    assert!(
        connection
            .parse_statements(b"selec 1", true)?
            .next_statement(&mut connection)
            .is_err()
    );
    assert_eq!(
        connection.query("select 1").unwrap_err().kind(),
        ErrorKind::Transaction
    );
    Ok(())
}

#[test]
fn a_statement_takes_the_values_it_is_submitted_with() -> Result<()> {
    let mut connection = connect()?;
    let sql = "select $1::integer + 1";
    let statement = parse(&mut connection, sql)?;
    let memory = roastedduck::QueryResultMemoryType::InMemory;
    let pending = connection.pending_query_with_values(
        sql,
        statement,
        values(Value::integer(41)),
        Streaming::ReadOnly,
        memory,
    )?;
    let QueryResult::Stream(stream) = connection.execute_pending(&pending)? else {
        panic!("a SELECT streams");
    };
    assert_eq!(connection.materialize(&stream)?.value(0, 0), Value::integer(42));
    Ok(())
}

/// A result the client keeps is complete and in order, however far beyond the streaming
/// buffer it goes, and leaves the connection free.
#[test]
fn a_retained_result_keeps_every_row_in_order() -> Result<()> {
    let mut connection = connect()?;
    connection.query("set threads = 4")?;
    connection.query("set streaming_buffer_size = '10KB'")?;
    connection.query("create table t as select range i from range(1000000)")?;
    for wait_first in [false, true] {
        let sql = "select i from t where i % 2 = 0";
        let statement = parse(&mut connection, sql)?;
        let pending = connection.pending_query(sql, statement, Streaming::ReadOnly)?;
        let run = |connection: &mut Connection, until: &[PendingExecutionResult]| -> Result<()> {
            loop {
                let step = connection.execute_task(&pending)?;
                if until.contains(&step) {
                    return Ok(());
                }
                if step != PendingExecutionResult::ResultNotReady {
                    connection.wait_for_task(&pending)?;
                }
            }
        };
        if wait_first {
            run(&mut connection, &[PendingExecutionResult::ResultReady])?;
        }
        connection.retain_pending(&pending)?;
        run(
            &mut connection,
            &[
                PendingExecutionResult::ResultReady,
                PendingExecutionResult::ExecutionFinished,
            ],
        )?;
        let QueryResult::Materialized(result) = connection.execute_pending(&pending)? else {
            panic!("the result is retained");
        };
        assert_eq!(result.row_count(), 500_000);
        let mut expected = 0;
        for chunk in result.chunks() {
            let chunk = chunk?;
            for row in 0..chunk.len() {
                assert_eq!(chunk.column(0).get_value(row), Value::bigint(expected));
                expected += 2;
            }
        }
        connection.verify_no_open_result()?;
    }
    Ok(())
}

/// Submits `sql` for a client that reads the rows as they come.
fn stream(connection: &mut Connection, sql: &str) -> Result<roastedduck::StreamQueryResult> {
    let statement = parse(connection, sql)?;
    let pending = connection.pending_query(sql, statement, Streaming::ReadOnly)?;
    match connection.execute_pending(&pending)? {
        QueryResult::Stream(stream) => Ok(stream),
        QueryResult::Materialized(_) => panic!("the result streams"),
    }
}

#[test]
fn steps_of_a_fetch_give_every_row_once() -> Result<()> {
    let mut connection = connect()?;
    connection.query("set streaming_buffer_size = '10KB'")?;
    let stream = stream(&mut connection, "select range i from range(100000)")?;
    let mut expected = 0;
    loop {
        match connection.fetch_step(&stream)? {
            FetchStep::NotReady => {}
            FetchStep::Finished => break,
            FetchStep::Formatted(_) => panic!("no format was asked for"),
            FetchStep::Chunk(chunk) => {
                assert_eq!(chunk.column(0).get_value(0), Value::bigint(expected));
                expected += i64::try_from(chunk.len()).expect("a chunk's length");
            }
        }
    }
    assert_eq!(expected, 100_000);
    connection.verify_no_open_result()
}

/// Units of the first column's values, `rows` at a time.
#[derive(Debug)]
struct Units {
    rows: usize,
}

#[derive(Debug)]
struct UnitsOfAThread {
    rows: usize,
    values: Vec<i64>,
}

impl ResultFormat for Units {
    fn writer(&self, types: &[LogicalType]) -> Box<dyn UnitWriter> {
        assert_eq!(types, [LogicalType::BIGINT]);
        Box::new(UnitsOfAThread {
            rows: self.rows,
            values: Vec::new(),
        })
    }
}

impl UnitsOfAThread {
    fn unit(&mut self, rows: usize) -> FormattedUnit {
        let values: Vec<i64> = self.values.drain(..rows).collect();
        FormattedUnit {
            bytes: values.len() * 8,
            payload: Box::new(values),
        }
    }
}

impl UnitWriter for UnitsOfAThread {
    fn append(&mut self, chunk: &DataChunk) -> Result<()> {
        let values = chunk.column(0).unified::<i64>();
        self.values
            .extend((0..chunk.len()).filter_map(|row| values.get(row)));
        Ok(())
    }

    fn next_complete(&mut self) -> Option<FormattedUnit> {
        (self.values.len() >= self.rows).then(|| self.unit(self.rows))
    }

    fn flush(&mut self) -> Result<Option<FormattedUnit>> {
        let rows = self.values.len().min(self.rows);
        Ok((rows > 0).then(|| self.unit(rows)))
    }
}

/// `SELECT *` from rows a client keeps.
fn over_rows(rows: Vec<DataChunk>, modifiers: Vec<ResultModifier>) -> SqlStatement {
    let rows = ColumnDataCollection::new(vec![LogicalType::BIGINT], rows);
    let mut select = build::select_node();
    select.select_list = vec![build::star()];
    select.from_table = Box::new(build::table_ref(TableRefKind::ColumnData(ColumnDataRef {
        expected_names: vec!["i".into()],
        collection: Some(Box::new(rows)),
    })));
    let mut node = build::query_node(QueryNodeKind::Select(Box::new(select)));
    node.modifiers = modifiers;
    SqlStatement::new(SqlStatementKind::Select(build::select_statement(node)))
}

#[test]
fn units_in_the_format_of_a_client_keep_the_order_of_the_rows() -> Result<()> {
    let mut connection = connect()?;
    connection.query("set threads = 4")?;
    connection.query("set streaming_buffer_size = '10KB'")?;
    connection.query("create table t as from range(1000000) t(i)")?;
    let sql = "select i from t where i % 3 <> 0";
    for round in 0..8 {
        let retain = round % 2 == 1;
        // The source of the rows a client keeps finishes together with its last ones.
        let statement = if round < 2 {
            parse(&mut connection, sql)?
        } else {
            over_rows(connection.query(sql)?.collect_chunks()?, Vec::new())
        };
        let format: Arc<dyn ResultFormat> = Arc::new(Units { rows: 1000 });
        let pending = connection.with_result_format(Some(format), |connection| {
            connection.pending_query(sql, statement, Streaming::ReadOnly)
        })?;
        let mut units = Vec::new();
        if retain {
            connection.retain_pending(&pending)?;
        }
        match connection.execute_pending(&pending)? {
            QueryResult::Stream(stream) => loop {
                match connection.fetch_step(&stream)? {
                    FetchStep::NotReady => {}
                    FetchStep::Finished => break,
                    FetchStep::Formatted(unit) => units.push(unit),
                    FetchStep::Chunk(_) => panic!("the rows come in the format"),
                }
            },
            QueryResult::Materialized(result) => {
                assert_eq!(result.row_count(), 0);
                units = pending.take_formatted();
            }
        }
        let mut expected = (0..1_000_000).filter(|i| i % 3 != 0);
        for unit in units {
            let values = unit.payload.downcast::<Vec<i64>>().expect("a unit of the format");
            assert!(!values.is_empty() && values.len() <= 1000);
            for value in *values {
                assert_eq!(Some(value), expected.next());
            }
        }
        assert_eq!(expected.next(), None);
        connection.verify_no_open_result()?;
    }
    Ok(())
}

/// A worker can start after another one ended early because it had all rows of the limit.
#[test]
fn a_limit_over_kept_rows_ends_workers_at_any_time() -> Result<()> {
    let mut connection = connect()?;
    connection.query("set threads = 4")?;
    let rows = connection.query("from range(20000)")?.collect_chunks()?;
    for _ in 0..200 {
        let limit = ResultModifier::Limit(LimitModifier {
            limit: Some(Box::new(ParsedExpression::constant(Value::bigint(50)))),
            offset: None,
            limit_type: LimitValueType::RowCount,
        });
        let statement = over_rows(rows.clone(), vec![limit]);
        let pending = connection.pending_query("", statement, Streaming::ReadOnly)?;
        let QueryResult::Stream(stream) = connection.execute_pending(&pending)? else {
            panic!("the result streams");
        };
        assert_eq!(connection.fetch(&stream)?.map(|chunk| chunk.len()), Some(50));
        assert!(connection.fetch(&stream)?.is_none());
    }
    Ok(())
}

#[test]
fn a_parser_error_aborts_the_transaction_of_an_open_result() -> Result<()> {
    let mut connection = connect()?;
    connection.query("begin")?;
    let stream = stream(&mut connection, "select range i from range(1000000)")?;
    assert!(connection.fetch(&stream)?.is_some());
    assert!(
        connection
            .parse_statements(b"selec 1", true)?
            .next_statement(&mut connection)
            .is_err()
    );
    connection.close_query(stream.id());
    assert_eq!(
        connection.query("select 1").unwrap_err().kind(),
        ErrorKind::Transaction
    );
    connection.query("rollback")?;
    assert_eq!(connection.query("select 1")?.row_count(), 1);
    Ok(())
}

/// A display that counts what it is told.
struct Counted(Arc<[AtomicUsize; 2]>);

impl ProgressBarDisplay for Counted {
    fn update(&mut self, percentage: f64) -> Result<()> {
        assert!(percentage <= 100.0);
        self.0[0].fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.0[1].fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[test]
fn a_client_shows_the_progress_of_its_queries() -> Result<()> {
    let mut connection = connect()?;
    let shown = Arc::<[AtomicUsize; 2]>::default();
    let displayed = Arc::clone(&shown);
    connection.show_query_progress(Some(ProgressBarDisplays::new(move || {
        Box::new(Counted(Arc::clone(&displayed)))
    })))?;
    connection.query("set progress_bar_time = 0")?;
    connection.query("create table t as select range i from range(3000000)")?;
    let sql = "select count(distinct i % 1000003) from t";
    let statement = parse(&mut connection, sql)?;
    let pending = connection.pending_query(sql, statement, Streaming::Off)?;
    while connection.execute_task(&pending)? != PendingExecutionResult::ResultReady {}
    assert!(shown[0].load(Ordering::Relaxed) > 0);
    assert!(shown[1].load(Ordering::Relaxed) > 0);

    connection.disable_query_progress("there is no terminal");
    let error = connection.query("set enable_progress_bar = true").unwrap_err();
    assert!(error.to_string().contains("there is no terminal"));
    Ok(())
}
