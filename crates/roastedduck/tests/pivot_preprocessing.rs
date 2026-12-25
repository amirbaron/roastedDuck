//! Dynamic PIVOTs expose their enum creation and SELECT through the connection preprocessor.
use roastedduck::{Database, ErrorKind, Value};
use roastedduck_ast::{SqlStatementKind, StatementType};
use roastedduck_common::Result;

#[test]
fn dynamic_pivot_preprocessing_matches_text_and_byte_ingress() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query("CREATE TABLE flights(city VARCHAR,carrier VARCHAR);INSERT INTO flights VALUES ('x','A'),('x','B'),('y','A')")?;
    let sql = "PIVOT flights ON carrier USING count(*) GROUP BY city";
    // The PIVOT expands when it is submitted, so extraction yields it as one statement.
    for statements in [
        connection.extract_statements(sql)?,
        connection.extract_statements_bytes(sql.as_bytes())?,
    ] {
        assert_eq!(statements.len(), 1);
        let SqlStatementKind::Multi(steps) = &statements[0].kind else {
            panic!("a PIVOT that reads its values from the data is a multi-statement");
        };
        assert_eq!(steps.len(), 2);
        assert!(matches!(steps[0].kind, SqlStatementKind::Create(_)));
        assert!(matches!(steps[1].kind, SqlStatementKind::Select(_)));
    }
    let result = connection.query(sql)?;
    assert_eq!(result.statement_type(), StatementType::MultiStatement);
    assert_eq!((result.row_count(), result.column_count()), (2, 3));
    assert_eq!(result.names()[1].as_bytes(), b"A");
    assert_eq!(result.names()[2].as_bytes(), b"B");
    Ok(())
}

#[test]
fn dynamic_pivot_preserves_native_identifiers() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    // 2.0 rejects SQL that is not valid UTF-8 (`Parser::NormalizeSQLString`): non-ASCII UTF-8 names
    connection.query(b"CREATE TABLE \"flights-\xC3\xBF\"(\"city-\xC3\xA9\" VARCHAR,carrier VARCHAR);INSERT INTO \"flights-\xC3\xBF\" VALUES ('x','A'),('x','B')")?;
    let sql = b"PIVOT \"flights-\xC3\xBF\" ON carrier USING count(*) GROUP BY \"city-\xC3\xA9\"";
    let result = connection.query(sql)?;
    assert_eq!(result.row_count(), 1);
    assert_eq!(result.names()[0].as_bytes(), b"city-\xC3\xA9");
    assert_eq!(result.value(1, 0).as_i128(), Some(1));
    assert_eq!(result.value(2, 0).as_i128(), Some(1));
    Ok(())
}

/// The enum type and the SELECT run as one query: a failing SELECT leaves no type behind.
#[test]
fn a_failing_pivot_undoes_its_enum_type() -> Result<()> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("CREATE TABLE t(a INTEGER, b VARCHAR); INSERT INTO t VALUES (1, '1'), (2, 'x')")?;
    let types = "SELECT count(*) FROM duckdb_types() WHERE type_name LIKE '%pivot_enum%'";
    let failing = "PIVOT t ON a USING sum(b::INTEGER)";
    let error = connection.query(failing).expect_err("'x' is not a number");
    assert_eq!(error.kind(), ErrorKind::Conversion);
    assert!(connection.is_auto_commit());
    assert_eq!(connection.query(types)?.value(0, 0), Value::bigint(0));
    // The type was written before the SELECT failed: only the end of the transaction undoes
    // it, whatever the policy says about the error.
    connection.query("SET default_transaction_invalidation_policy='SYNTACTIC_ERRORS_DO_NOT_INVALIDATE'")?;
    connection.query("BEGIN")?;
    assert!(connection.query("PIVOT t ON a USING sum(missing)").is_err());
    assert_eq!(
        connection.query("FROM t").expect_err("aborted").kind(),
        ErrorKind::Transaction
    );
    connection.query("ROLLBACK")?;
    assert_eq!(connection.query("FROM t")?.row_count(), 2);
    Ok(())
}
