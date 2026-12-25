//! Development acceptance of the Rust wire backend against an owned PostgreSQL cluster.
use roastedduck_common::Result as EngineResult;
use roastedduck_postgres::{Driver, Format, Parameter, RowStream, Session, config::Parameters};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

type Rows = Vec<Vec<Option<Vec<u8>>>>;

/// The rows of a stream with `columns` columns.
fn all_rows(mut stream: RowStream, columns: usize) -> EngineResult<Rows> {
    let mut rows = Vec::new();
    loop {
        let count = stream.next_batch(columns, 1, None, |batch| {
            for row in 0..batch.rows() {
                rows.push(
                    (0..columns)
                        .map(|column| batch.get(row, column).map(<[u8]>::to_vec))
                        .collect(),
                );
            }
            Ok(())
        })?;
        if count == 0 {
            return Ok(rows);
        }
    }
}

fn binary(session: &Session, sql: &str, parameters: &[Parameter], columns: usize) -> EngineResult<Rows> {
    all_rows(session.rows(sql, parameters, Format::Binary, None)?, columns)
}

/// A parameter of type INTEGER with these bytes.
fn integer(bytes: &[u8]) -> Parameter {
    Parameter {
        oid: 23,
        bytes: Some(bytes.to_vec()),
        text: false,
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let parameters = Parameters::parse("dbname=postgresscanner")?;
    let driver = Driver::new()?;
    for mode in [
        "disable",
        "allow",
        "prefer",
        "require",
        "verify-ca",
        "verify-full",
    ] {
        let mut options = parameters.clone();
        options.set("sslmode", mode);
        let connected = driver.connect(&options)?;
        let rows = binary(
            &connected,
            "SELECT ssl FROM pg_stat_ssl WHERE pid=pg_backend_pid()",
            &[],
            1,
        )?;
        let expected = u8::from(!matches!(mode, "disable" | "allow"));
        if rows != vec![vec![Some(vec![expected])]] {
            return Err(format!("wrong TLS mode behavior: {mode}").into());
        }
    }
    let mut host = parameters.clone();
    host.set("host", "wrong.invalid");
    host.set("hostaddr", "127.0.0.1");
    host.set("sslmode", "verify-ca");
    driver.connect(&host)?.queries("SELECT 1", None)?;
    host.set("sslmode", "verify-full");
    if driver.connect(&host).is_ok() {
        return Err("verify-full accepted the wrong hostname".into());
    }
    let mut invalid = parameters.clone();
    invalid.set("password", "incorrect-fixture-password");
    if !driver
        .connect(&invalid)
        .is_err_and(|e| e.to_string().contains("password authentication failed"))
    {
        return Err("wrong-password control failed".into());
    }
    let session = Arc::new(driver.connect(&parameters)?);
    let security = binary(
        &session,
        "SELECT current_user::text,current_setting('is_superuser'),ssl FROM pg_stat_ssl WHERE pid=pg_backend_pid()",
        &[],
        3,
    )?;
    if security
        != vec![vec![
            Some(b"postgres".to_vec()),
            Some(b"off".to_vec()),
            Some(vec![1]),
        ]]
    {
        return Err("TLS or test-role privilege mismatch".into());
    }
    let sql = "SELECT 42::int4 AS value, NULL::text AS missing, 12.34::numeric(8,2) AS amount";
    let columns = session.prepare("probe", sql, None)?.columns;
    session.close_statement("probe")?;
    if columns.len() != 3 || columns[0].oid != 23 || columns[2].modifier < 0 {
        return Err("column description mismatch".into());
    }
    let rows = binary(
        &session,
        "SELECT $1::int4, NULL::text",
        &[integer(&42i32.to_be_bytes())],
        2,
    )?;
    if rows != vec![vec![Some(42i32.to_be_bytes().to_vec()), None]] {
        return Err("binary row mismatch".into());
    }
    if !binary(&session, "SELECT $1::int4", &[integer(&42i64.to_be_bytes())], 1)
        .is_err_and(|error| error.to_string().contains("binary data"))
    {
        return Err("server did not reject mismatched binary parameter".into());
    }
    session.queries(
        "BEGIN; CREATE TEMP TABLE wire_probe(value INTEGER, label TEXT);",
        None,
    )?;
    let mut bytes = b"PGCOPY\n\xff\r\n\0".to_vec();
    bytes.extend_from_slice(&[0; 8]);
    for (number, label) in [(1, "first"), (2, "second")] {
        bytes.extend_from_slice(&2i16.to_be_bytes());
        bytes.extend_from_slice(&4i32.to_be_bytes());
        bytes.extend_from_slice(&i32::to_be_bytes(number));
        bytes.extend_from_slice(&(label.len() as i32).to_be_bytes());
        bytes.extend_from_slice(label.as_bytes());
    }
    bytes.extend_from_slice(&(-1i16).to_be_bytes());
    let mut copy = session.copy_in("COPY wire_probe FROM STDIN (FORMAT binary)", None)?;
    copy.write(&bytes, None)?;
    if copy.finish(None)? != 2 {
        return Err("COPY row count mismatch".into());
    }
    let sql = "COPY (SELECT value,label FROM wire_probe ORDER BY value) TO STDOUT (FORMAT binary)";
    let copied = all_rows(session.copy_out(sql, None)?, 2)?;
    let expected = [(1i32, "first"), (2, "second")]
        .map(|(number, label)| vec![Some(number.to_be_bytes().to_vec()), Some(label.into())]);
    if copied != expected {
        return Err("COPY output mismatch".into());
    }
    session.queries("ROLLBACK", None)?;
    if binary(&session, "SELECT to_regclass('pg_temp.wire_probe')", &[], 1)? != vec![vec![None]] {
        return Err("rollback failed".into());
    }
    let active = session.clone();
    let interrupted = Arc::new(AtomicBool::new(false));
    let flag = interrupted.clone();
    let worker = std::thread::spawn(move || active.queries("SELECT pg_sleep(20)", Some(&flag)));
    std::thread::sleep(std::time::Duration::from_millis(150));
    interrupted.store(true, Ordering::Relaxed);
    let canceled = worker.join().map_err(|_| "query thread panicked")?;
    if !canceled.is_err_and(|e| e.kind() == roastedduck_common::ErrorKind::Interrupt) {
        return Err("cancel failed".into());
    }
    if session.query("SELECT 42", None)?.get(0, 0) != Some("42") {
        return Err("the session is of no use after a cancelled query".into());
    }
    let outside = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    outside.block_on(async { session.queries("SELECT 1", None) })?;
    outside.block_on(async {
        let nested = Driver::new()?;
        let client = nested.connect(&parameters)?;
        client.queries("SELECT 1", None)?;
        drop(client);
        drop(nested);
        Ok::<_, roastedduck_common::Error>(())
    })?;
    println!("wire-probe-ok");
    Ok(())
}
