//! What an appender does after a flush that fails.

use roastedduck::{Appender, Connection, Database};
use roastedduck_common::Result;
use roastedduck_types::Value;

const CHUNK: i32 = 2048;
/// An appender flushes by itself once it holds this many rows.
const AUTOMATIC_FLUSH: i32 = 100 * CHUNK;

fn table_with_a_key() -> Result<Connection> {
    let mut connection = Database::open_in_memory()?.connect()?;
    connection.query("CREATE TABLE t(i INTEGER PRIMARY KEY)")?;
    Ok(connection)
}

fn append(appender: &mut Appender, connection: &mut Connection, value: i32) -> Result<()> {
    appender.append_value(&Value::integer(value))?;
    appender.end_row(connection)
}

fn count(connection: &mut Connection) -> Result<Option<i64>> {
    Ok(connection.query("SELECT count(*) FROM t")?.value(0, 0).as_i64())
}

#[test]
fn a_failed_flush_drops_its_rows() -> Result<()> {
    let mut connection = table_with_a_key()?;
    let mut appender = Appender::new(&mut connection, "", "main", "t")?;
    append(&mut appender, &mut connection, 42)?;
    append(&mut appender, &mut connection, 42)?;
    assert!(appender.flush(&mut connection).is_err());
    assert!(!appender.has_pending_rows());

    append(&mut appender, &mut connection, 7)?;
    appender.close(&mut connection)?;
    assert_eq!(count(&mut connection)?, Some(1));
    Ok(())
}

#[test]
fn an_automatic_flush_that_fails_drops_its_rows_only() -> Result<()> {
    let mut connection = table_with_a_key()?;
    let mut appender = Appender::new(&mut connection, "", "main", "t")?;
    append(&mut appender, &mut connection, 0)?;
    let failures = (0..AUTOMATIC_FLUSH + 9)
        .filter(|&value| append(&mut appender, &mut connection, value).is_err())
        .count();
    assert_eq!(failures, 1);
    appender.close(&mut connection)?;
    assert_eq!(count(&mut connection)?, Some(10));
    Ok(())
}
