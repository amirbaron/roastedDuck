//! Statement verification as DuckDB 2.0.1 does it (`debug_verify_statement`): the statement
//! is replaced by its verified form and runs once, also through the pending-query entry;
//! 1.5.6's verification pragmas no longer have any effect.
use roastedduck::{Database, ErrorKind, Result, Streaming, Value};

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
    // As in DuckDB 2.0.1's sql_export/statement_verification.test,
    // an empty enum has no SQL constructor. Strict export must reject
    // the statement before its volatile expression runs.
    connection.query("CREATE TYPE empty_status AS ENUM ()")?;
    connection.query("SET SESSION debug_verify_statement = 'EXPLAIN_SQL_STRICT'")?;
    let sql = "SELECT nextval('s') AS x, NULL::empty_status";
    let statement = roastedduck_parser::parse(sql)?.remove(0);
    let error = connection
        .pending_query(sql, statement, Streaming::Off)
        .expect_err("strict verification must reject an unrepresentable statement");
    assert_eq!(error.kind(), ErrorKind::NotImplemented);
    assert!(error.to_string().contains("no SQL constructor"), "{error}");
    connection.query("RESET SESSION debug_verify_statement")?;
    assert!(connection.query("SELECT currval('s')").is_err());
    connection.query("SET SESSION debug_verify_statement = 'EXPLAIN_SQL'")?;
    let statement = roastedduck_parser::parse(sql)?.remove(0);
    let pending = connection.pending_query(sql, statement, Streaming::Off)?;
    let roastedduck::QueryResult::Materialized(result) = connection.execute_pending(&pending)? else {
        panic!("streaming was disabled");
    };
    assert_eq!(result.value(0, 0), Value::bigint(1));
    assert!(result.value(1, 0).is_null());
    Ok(())
}

/// `debug_verify_vector` re-encodes vectors as DuckDB 2.0.1 does (`ExpressionExecutor::Verify`
/// and `PhysicalVerifyVector`): the rows stay the same in every mode.
#[test]
fn vector_verification_changes_the_vectors_not_the_rows() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    let query = "SELECT i, i % 3 AS m, i // 7 AS run, [i, i + 1, NULL] AS l, {'a': i, 'b': [i]} AS s, \
                 CASE WHEN i % 2 = 0 THEN NULL ELSE i::VARCHAR END AS v FROM range(3000) t(i) ORDER BY i";
    let rows = |result: &roastedduck::MaterializedResult| -> Vec<Vec<Value>> {
        (0..result.row_count())
            .map(|row| (0..6).map(|column| result.value(column, row)).collect())
            .collect()
    };
    let expected = rows(&connection.query(query)?);
    for mode in [
        "dictionary_expression",
        "dictionary_operator",
        "constant_operator",
        "sequence_operator",
        "nested_shuffle",
        "variant_vector",
        "shredded_vector",
    ] {
        connection.query(format!("SET debug_verify_vector = '{mode}'"))?;
        assert_eq!(rows(&connection.query(query)?), expected, "{mode}");
    }
    // Every flat expression result is a dictionary vector.
    connection.query("SET debug_verify_vector = 'dictionary_expression'")?;
    assert_eq!(
        connection
            .query("SELECT vector_type(i + 1) FROM range(3) t(i)")?
            .value(0, 0),
        Value::varchar("DICTIONARY_VECTOR")
    );
    connection.query("RESET debug_verify_vector")?;
    assert_eq!(
        connection
            .query("SELECT vector_type(i + 1) FROM range(3) t(i)")?
            .value(0, 0),
        Value::varchar("FLAT_VECTOR")
    );
    Ok(())
}

/// Exercise both the startup and SET paths. A list is not eligible for the
/// ordinary typed cast, so its representation shows whether DebugShred ran.
#[test]
fn variant_verification_modes_are_scoped() -> Result<()> {
    for mode in ["variant_vector", "shredded_vector"] {
        let config = roastedduck::Config::default().with_option("debug_verify_vector", Value::varchar(mode));
        let database = Database::open(":memory:", &config)?;
        let mut connection = database.connect()?;
        let query =
            "SELECT vector_type([i]::VARIANT), vector_type(42), [i]::VARIANT::INT[] FROM range(3)t(i)";
        let expected = if mode == "shredded_vector" {
            "SHREDDED_VECTOR"
        } else {
            "FLAT_VECTOR"
        };
        for scope in [None, Some("GLOBAL "), Some("SESSION "), Some("")] {
            if let Some(scope) = scope {
                connection.query(format!("SET {scope}debug_verify_vector = '{mode}'"))?;
            }
            let values = connection.query(query)?;
            assert_eq!(values.value(0, 0), Value::varchar(expected), "{mode} {scope:?}");
            assert_eq!(values.value(1, 0), Value::varchar("CONSTANT_VECTOR"));
            assert_eq!(values.value(2, 2).to_varchar()?, "[2]");
        }
        connection.query("RESET debug_verify_vector")?;
        connection.query("SET debug_verify_vector = 'none'")?;
        // A SESSION value still wins over the default (GLOBAL) scope.
        assert_eq!(connection.query(query)?.value(0, 0), Value::varchar(expected));
        connection.query("RESET SESSION debug_verify_vector")?;
        assert_eq!(
            connection.query(query)?.value(0, 0),
            Value::varchar("FLAT_VECTOR")
        );
    }
    // Their default values are accepted, and `debug_verify_blocks` is performed (M5).
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query("SET debug_verify_blocks = true")?;
    connection.query("SET debug_verify_blocks = false")?;
    connection.query("SET debug_verify_vector = 'none'")?;
    Ok(())
}

/// `reparse_statement` renders `SET` and `RESET` too (`SetVariableStatement::ToString`), so
/// the session can change settings, and leave the mode, while it verifies.
#[test]
fn set_and_reset_are_reparsed() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut connection = database.connect()?;
    connection.query("SET debug_verify_statement = 'reparse_statement'")?;
    connection.query("SET threads = 2")?;
    connection.query("SET SESSION default_order = 'DESC'")?;
    connection.query("RESET SESSION default_order")?;
    connection.query("SET VARIABLE answer = 42")?;
    assert_eq!(
        connection.query("SELECT getvariable('answer')")?.value(0, 0),
        Value::integer(42)
    );
    connection.query("RESET threads")?;
    connection.query("SET debug_verify_statement = 'none'")?;
    assert_eq!(
        connection
            .query("SELECT current_setting('debug_verify_statement')")?
            .value(0, 0),
        Value::varchar("none")
    );
    connection.query("SET debug_verify_statement = 'reparse_statement'")?;
    connection.query("RESET debug_verify_statement")?;
    Ok(())
}

#[test]
fn verification_is_session_local_and_survives_session_restore() -> Result<()> {
    let database = Database::open_in_memory()?;
    let mut first = database.connect()?;
    first.query("CREATE TYPE empty_status AS ENUM ()")?;
    first.query("SET SESSION debug_verify_statement = 'EXPLAIN_SQL_STRICT'")?;
    let snapshot = first.session_snapshot();
    let mut second = database.connect()?;
    second.query("CREATE SEQUENCE s")?;
    assert_eq!(second.query("SELECT nextval('s')")?.value(0, 0), Value::bigint(1));
    second.restore_session(snapshot)?;
    assert_eq!(
        second
            .query("SELECT nextval('s'), NULL::empty_status")
            .expect_err("restored strict verification must run")
            .kind(),
        ErrorKind::NotImplemented
    );
    second.query("RESET SESSION debug_verify_statement")?;
    assert_eq!(second.query("SELECT currval('s')")?.value(0, 0), Value::bigint(1));
    Ok(())
}
