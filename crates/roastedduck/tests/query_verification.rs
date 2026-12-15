//! Statement verification as DuckDB 2.0.1 does it (`debug_verify_statement`): the statement
//! is replaced by its verified form and runs once, also through the pending-query entry;
//! 1.5.6's verification pragmas no longer have any effect.
use roastedduck::{Database, ErrorKind, Result, Value};

#[test]
fn verification_pragmas_no_longer_have_any_effect() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query("CREATE SEQUENCE s")?;
    connection.query("PRAGMA enable_verification")?;
    assert_eq!(
        connection.query("SELECT nextval('s') AS x")?.value(0, 0),
        Value::bigint(1)
    );
    connection.query("PRAGMA disable_verification")?;
    assert_eq!(
        connection.query("SELECT currval('s')")?.value(0, 0),
        Value::bigint(1)
    );
    Ok(())
}

#[test]
fn every_verification_runs_the_verified_statement_once() -> Result<()> {
    for (round, mode) in [
        "COPY_STATEMENT",
        "REPARSE_STATEMENT",
        "SERIALIZE_STATEMENT",
        "PREPARED_STATEMENT",
        "EXPLAIN_STATEMENT",
    ]
    .into_iter()
    .enumerate()
    {
        let database = Database::open_in_memory()?;
        let mut connection = database.connect()?;
        connection.query("CREATE SEQUENCE s")?;
        connection.query(format!("SET SESSION debug_verify_statement = '{mode}'"))?;
        // EXPLAIN_STATEMENT explains the statement first (without evaluating nextval), then
        // runs it as it is.
        let result = connection.query("SELECT nextval('s') AS x")?;
        assert_eq!(result.names()[0].as_bytes(), b"x", "{round}");
        assert_eq!(result.value(0, 0), Value::bigint(1), "{mode}");
    }
    Ok(())
}

#[test]
fn pending_queries_are_verified_too() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query("CREATE SEQUENCE s")?;
    // EXPLAIN (SQL) is not ported: the verification refuses instead of running unverified.
    connection.query("SET SESSION debug_verify_statement = 'EXPLAIN_SQL'")?;
    let sql = "SELECT nextval('s') AS x";
    let statement = roastedduck_parser::parse(sql)?.remove(0);
    let error = connection
        .pending_query(sql, statement, false)
        .expect_err("an unsupported verification must not run the statement");
    assert_eq!(error.kind(), ErrorKind::NotImplemented);
    connection.query("RESET SESSION debug_verify_statement")?;
    assert!(connection.query("SELECT currval('s')").is_err());
    Ok(())
}

#[test]
fn verification_is_session_local_and_survives_session_restore() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut first = database.connect()?;
    first.query("SET SESSION debug_verify_statement = 'EXPLAIN_SQL'")?;
    let snapshot = first.session_snapshot();
    let mut second = database.connect()?;
    second.query("CREATE SEQUENCE s")?;
    assert_eq!(second.query("SELECT nextval('s')")?.value(0, 0), Value::bigint(1));
    second.restore_session(snapshot)?;
    assert_eq!(
        second
            .query("SELECT nextval('s')")
            .expect_err("restored verification must run")
            .kind(),
        ErrorKind::NotImplemented
    );
    second.query("RESET SESSION debug_verify_statement")?;
    assert_eq!(second.query("SELECT currval('s')")?.value(0, 0), Value::bigint(1));
    Ok(())
}
