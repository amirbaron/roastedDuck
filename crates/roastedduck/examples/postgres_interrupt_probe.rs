//! API interruption while a real PostgreSQL server is inside `pg_sleep`.
use roastedduck_postgres::{Driver, Session, config::Parameters};
use std::time::{Duration, Instant};

const SLEEPING: &str = "SELECT count(*) FROM pg_stat_activity \
     WHERE application_name = 'roastedduck-scan-interrupt' AND wait_event = 'PgSleep'";

/// The first row of a query, its values separated by `|`.
fn first_row(session: &Session, sql: &str) -> roastedduck_common::Result<String> {
    let result = session.query(sql, None)?;
    let values = (0..result.columns.len()).map(|column| result.get(0, column).unwrap_or("NULL"));
    Ok(values.collect::<Vec<_>>().join("|"))
}

/// Waits until `count` statements sleep.
fn wait_for_sleeping(observer: &Session, count: &str, patience: Duration) -> Result<bool, String> {
    let deadline = Instant::now() + patience;
    while first_row(observer, SLEEPING).map_err(|error| error.to_string())? != count {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(true)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "attached".into());
    let driver = Driver::new()?;
    let observer = driver.connect(&Parameters::parse("dbname=postgresscanner")?)?;
    let mut config = roastedduck::Config::default();
    if let Ok(directory) = std::env::var("ROASTEDDUCK_TEST_SECRET_DIRECTORY") {
        config = config.with_option("secret_directory", roastedduck::Value::varchar(directory));
    }
    let database = roastedduck::Database::open(":memory:", &config)?;
    let mut connection = database.connect()?;
    connection.query("LOAD postgres")?;
    connection.query(
        "ATTACH 'dbname=postgresscanner application_name=roastedduck-scan-interrupt' AS p(TYPE postgres)",
    )?;
    let handle = connection.client_handle();
    std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
        let watcher = scope.spawn(move || {
            let is_sleeping = wait_for_sleeping(&observer, "1", Duration::from_secs(10));
            handle.interrupt();
            if !is_sleeping? {
                return Err("PostgreSQL scan never entered pg_sleep".to_owned());
            }
            if !wait_for_sleeping(&observer, "0", Duration::from_secs(5))? {
                return Err("PostgreSQL query kept sleeping after interruption".to_owned());
            }
            Ok::<_, String>(())
        });
        let sql = match mode.as_str() {
            "query" => "SELECT * FROM postgres_query('p', 'SELECT * FROM slow_scan')",
            "attached" => "SELECT * FROM p.slow_scan",
            "insert" => "INSERT INTO p.slow_insert VALUES (1)",
            "update" => "UPDATE p.slow_mutation SET value=2 WHERE id=1",
            "delete" => "DELETE FROM p.slow_mutation WHERE id=1",
            "merge" => {
                "MERGE INTO p.slow_mutation t USING (VALUES(1,2)) s(id,value) USING(id) WHEN MATCHED THEN UPDATE SET value=s.value"
            }
            _ => return Err("unknown interrupt probe mode".into()),
        };
        let error = connection
            .query(sql)
            .err()
            .ok_or("query succeeded despite interruption")?;
        watcher.join().map_err(|_| "interrupt watcher panicked")??;
        if error.kind() != roastedduck_common::ErrorKind::Interrupt {
            return Err(format!("wrong error kind: {error}").into());
        }
        connection.query("SELECT 42")?;
        let check = driver.connect(&Parameters::parse("dbname=postgresscanner")?)?;
        if mode == "insert" && first_row(&check, "SELECT count(*) FROM slow_insert")? != "0" {
            return Err("cancelled COPY committed a row".into());
        }
        if first_row(&check, "SELECT id, value FROM slow_mutation")? != "1|1" {
            return Err("cancelled mutation changed the persisted row".into());
        }
        let open = "SELECT count(*) FROM pg_stat_activity \
             WHERE application_name = 'roastedduck-scan-interrupt' AND state LIKE 'idle in transaction%'";
        if first_row(&check, open)? != "0" {
            return Err("interruption left an open remote transaction".into());
        }
        println!("interrupt-ok");
        Ok(())
    })
}
