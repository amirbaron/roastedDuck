//! Reparse and execute the exact SQL returned by EXPLAIN. Comparing the
//! printed plan alone cannot detect duplicated defaults or lost predicates.
use roastedduck::{Connection, Database, Result, Value};

fn exported(con: &mut Connection, statement: &str) -> Result<String> {
    let plan = con.query(format!("EXPLAIN (SQL) {statement}"))?;
    assert_eq!(plan.row_count(), 1);
    assert_eq!(plan.value(0, 0), Value::varchar("sql"));
    plan.value(1, 0).to_varchar()
}

#[test]
fn writes_round_trip_without_executing_during_explain() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE SEQUENCE ticket")?;
    con.query(
        "CREATE TABLE target(k INT, label VARCHAR DEFAULT 'initial', n BIGINT DEFAULT nextval('ticket'))",
    )?;
    let insert = exported(
        &mut con,
        "INSERT INTO target(k) VALUES (7) RETURNING k + 1 AS next_k, label, n",
    )?;
    assert_eq!(con.query("FROM target")?.row_count(), 0);
    let row = con.query(insert)?;
    assert_eq!(row.value(0, 0), Value::integer(8));
    assert_eq!(row.value(1, 0), Value::varchar("initial"));
    assert_eq!(row.value(2, 0), Value::bigint(1));
    con.query("INSERT INTO target(k) VALUES (8), (9)")?;

    let update = exported(
        &mut con,
        "UPDATE target SET label = 'changed' WHERE k = 7 RETURNING label",
    )?;
    assert_eq!(
        con.query("SELECT label FROM target WHERE k=7")?.value(0, 0),
        Value::varchar("initial")
    );
    let changed = con.query(update)?;
    assert_eq!(changed.row_count(), 1);
    assert_eq!(changed.value(0, 0), Value::varchar("changed"));

    let delete = exported(
        &mut con,
        "DELETE FROM target WHERE k=8 RETURNING k, rowid>=0 AS real_row",
    )?;
    assert_eq!(con.query("FROM target")?.row_count(), 3);
    let removed = con.query(delete)?;
    assert_eq!(removed.row_count(), 1);
    assert_eq!(removed.value(0, 0), Value::integer(8));
    assert_eq!(removed.value(1, 0), Value::boolean(true));
    assert_eq!(con.query("FROM target")?.row_count(), 2);
    Ok(())
}

#[test]
fn merge_delete_returns_target_columns_in_physical_order() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE TABLE target(label VARCHAR, k INT, generated INT AS (k+1))")?;
    con.query("INSERT INTO target VALUES ('preserved', 1), ('removed', 2)")?;
    con.query("CREATE TABLE incoming AS SELECT 2 AS k")?;
    let merge = exported(
        &mut con,
        "MERGE INTO target USING incoming ON target.k = incoming.k
        WHEN MATCHED THEN DELETE RETURNING merge_action, label, k, generated",
    )?;
    assert_eq!(con.query("FROM target")?.row_count(), 2);
    con.query("SET debug_verify_serializer = true")?;
    let removed = con.query(merge)?;
    assert_eq!(removed.row_count(), 1);
    assert_eq!(removed.value(0, 0), Value::varchar("DELETE"));
    assert_eq!(removed.value(1, 0), Value::varchar("removed"));
    assert_eq!(removed.value(2, 0), Value::integer(2));
    assert_eq!(removed.value(3, 0), Value::integer(3));
    assert_eq!(
        con.query("SELECT label FROM target")?.value(0, 0),
        Value::varchar("preserved")
    );
    Ok(())
}

#[test]
fn nested_limit_subqueries_have_one_producer_each() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query("CREATE SEQUENCE calls")?;
    let sql = exported(
        &mut con,
        "SELECT i FROM (SELECT i FROM range(12) t(i) ORDER BY i
        LIMIT (SELECT nextval('calls')*0+7)) t ORDER BY i
        LIMIT (SELECT nextval('calls')*0+2) OFFSET (SELECT nextval('calls')*0+3)",
    )?;
    let rows = con.query(sql)?;
    assert_eq!(rows.row_count(), 2);
    assert_eq!(rows.value(0, 0), Value::bigint(3));
    assert_eq!(rows.value(0, 1), Value::bigint(4));
    assert_eq!(
        con.query("SELECT currval('calls')")?.value(0, 0),
        Value::bigint(3)
    );
    Ok(())
}

/// The scan reads the fields of a struct as columns, or filters a field of the whole struct.
#[test]
fn filters_on_struct_fields_keep_their_field() -> Result<()> {
    let mut con = Database::open_in_memory()?.connect()?;
    con.query(
        "CREATE TABLE t AS SELECT i AS id, {'x': i, 'y': 's' || i, 'n': {'z': i % 5}} AS st, row(i, 's' || i) AS u
         FROM range(1000) r(i)",
    )?;
    con.query("CREATE VIEW v AS SELECT * FROM t WHERE id > 3")?;
    for statement in [
        "SELECT id FROM t ORDER BY st.x LIMIT 3",
        "SELECT id FROM t WHERE lower(st.y) = 's7'",
        "SELECT st.x FROM v WHERE st.n.z = 2 ORDER BY ALL",
        "SELECT st FROM t WHERE st.x > 990 AND st.n.z > 1 ORDER BY id",
        "SELECT u FROM t WHERE u[1] < 7 ORDER BY id",
    ] {
        let sql = exported(&mut con, statement)?;
        let (expected, rows) = (con.query(statement)?, con.query(sql.as_str())?);
        assert!(expected.row_count() > 0, "{statement}");
        assert_eq!(rows.row_count(), expected.row_count(), "{sql}");
        for row in 0..rows.row_count() {
            assert_eq!(rows.value(0, row), expected.value(0, row), "{sql}");
        }
    }
    Ok(())
}
