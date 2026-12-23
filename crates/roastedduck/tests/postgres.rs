//! Queries that a Postgres server answers in our place: they return what we return ourselves.
//! The test has its own server, and does nothing where there is no Postgres to start one. The
//! comparison with DuckDB's extension is the business of `scripts/postgres-tests`.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use roastedduck::{Connection, Database};

/// Longer than a server needs to start.
const PATIENCE: Duration = Duration::from_secs(60);

/// Values at the limits of their types, and those that the server treats in another way.
const TABLE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, si SMALLINT, i INTEGER, n BIGINT, r REAL, \
     d DOUBLE PRECISION, m NUMERIC(10,2), u NUMERIC, s TEXT, c CHAR(4), dt DATE, ts TIMESTAMP, \
     tm TIME, iv INTERVAL, b BOOLEAN);
 INSERT INTO t VALUES
 (1, 1, 7, 10, 1.5, 2.675, 2.50, 2.5, 'abc', 'a', '2024-02-29', '2024-02-29 12:30:45.123456', '01:02:03', '1 month', true),
 (2, -1, -7, -3, -0.0, -0.0, -1.25, 'NaN', '', '', '1999-12-31', '1969-12-31 23:59:59.9996', '00:00:00', '30 days', false),
 (3, 0, 0, 0, 'NaN', 'NaN', 'NaN', 0, 'Äpfel', 'ä b', '0001-01-01', '0044-03-15 10:00:00 BC', '23:59:59.999999', '1 day', NULL),
 (4, 32767, 2147483647, 5000000000, 'Infinity', 'Infinity', 0, -4, ' a ', 'B', 'infinity', 'infinity', NULL, '-3 hours', true),
 (5, -32768, -2147483647, NULL, '-Infinity', '-Infinity', NULL, NULL, 'a_b', NULL, '-infinity', '-infinity', '12:00:00', NULL, false),
 (6, NULL, NULL, 3, 0.1, 0.1, 99999999.99, 1e20, NULL, 'abcd', NULL, NULL, '12:30:00.5', '1 year', NULL),
 (7, 2, 3, 7, 3, -8.5, 7.00, 7, '100%', 'a', '0044-03-15 BC', '1999-01-01', '06:00:00', '24 hours', true)";

/// Expressions, of which each stands for a rule that the two databases do not share.
const EXPRESSIONS: &[&str] = &[
    // Division has a DOUBLE as its result, with infinities and NaN, or a FLOAT.
    "i / 2",
    "i / si",
    "d / d",
    "i / d",
    "r / n",
    "n % 3",
    "r * 2",
    "d * r",
    // Rounding goes away from zero, after a product that is exact.
    "round(d, 2)",
    "round(d)",
    "round(m, 1)",
    "round(n, -1)",
    "round_even(d, 1)",
    "sqrt(d)",
    "ln(d)",
    "exp(d)",
    "pow(d, -1)",
    "pow(d, 0.5)",
    "sin(d)",
    "sign(d)",
    "sign(i) | 4",
    "gcd(si, n)",
    "greatest(d, r)",
    "least(i, d)",
    "isnan(d)",
    "isfinite(ts)",
    "CAST(d AS FLOAT)",
    "CAST(s || '1' AS VARCHAR)",
    "CAST(b AS BIGINT)",
    // The calendar has a year 0, and a century begins with its first year.
    "year(dt)",
    "decade(ts)",
    "century(dt)",
    "isoyear(dt)",
    "hour(dt)",
    "second(ts)",
    "millisecond(tm)",
    "date_part('epoch', ts)",
    "date_part('decade', dt)",
    "epoch_ms(ts)",
    "date_trunc('century', ts)",
    "date_trunc('month', dt)",
    "date_diff('year', dt, DATE '2024-01-01')",
    "date_diff('decade', dt, DATE '2024-01-01')",
    "date_diff('month', ts, TIMESTAMP '2024-01-01')",
    "last_day(dt)",
    "CAST(dt AS VARCHAR)",
    "CAST(ts AS VARCHAR)",
    "dt + 1",
    "dt - DATE '2000-01-01'",
    "dt + tm",
    "ts + INTERVAL 1 MONTH",
    // Strings are compared by their bytes, and a CHAR has no spaces behind it.
    "s < 'b'",
    "c || '|'",
    "c = 'a'",
    "length(c)",
    "trim(s)",
    "s LIKE 'a\\_b'",
    "s LIKE '%\\%'",
    "unicode(s)",
    "strpos(s, 'b')",
    "substr(s, 2, 1)",
    "concat(s, i)",
    "coalesce(m, 0)",
    "u > 3",
    "m IS NULL",
    "iv = INTERVAL 30 DAY",
    "CASE WHEN i > 0 THEN 'p' WHEN i < 0 THEN 'n' END",
];

const FILTERS: &[&str] = &[
    "d > 1",
    "u IS NULL",
    "u > 3",
    "m IS NULL",
    "m IS NOT NULL AND m <> 0",
    "s IN ('abc', '')",
    "s NOT IN ('abc', NULL)",
    "c = 'a'",
    "dt < DATE '2000-01-01'",
    "ts IS NOT DISTINCT FROM NULL",
    "NOT b",
    "b IS NOT TRUE",
    "r = 0",
    "iv BETWEEN INTERVAL 1 DAY AND INTERVAL 1 MONTH",
    "i IN (SELECT id FROM {} WHERE id > 2)",
    "EXISTS (SELECT 1 FROM {} o WHERE o.id = t.i)",
];

/// Queries whose rows have an order, or of which there is one.
const QUERIES: &[&str] = &[
    "SELECT count(*), count(i), sum(i), avg(i), min(s), max(s), sum(m), avg(m) FROM {}",
    "SELECT stddev(si), stddev_pop(i), var_samp(si), variance(3) FROM {}",
    "SELECT avg(d), max(d), min(r), sum(r) FROM {} WHERE id IN (1, 6, 7)",
    "SELECT sum(i), avg(i), max(s), count(*), bool_and(b), string_agg(s, ',') FROM {} WHERE false",
    "SELECT median(d), quantile_cont(d, 0.75), median(i), quantile_disc(i, 0.5) FROM {}",
    "SELECT median(d) FROM {} WHERE id IN (4, 1)",
    "SELECT corr(1, id), regr_slope(id, 1), regr_count(id, si) FROM {}",
    "SELECT max(b), min(b), bit_or(i), count_if(i > 0), arg_max(s, i) FROM {}",
    "SELECT count_if(b), count_if(i > 100) FROM {} WHERE id > 100",
    "SELECT count_if(b), count_if(NOT b) FROM {} WHERE b IS NULL",
    "SELECT count_if(b), count_if(b) FILTER (WHERE id > 1) FROM {}",
    "SELECT string_agg(s, '-' ORDER BY s DESC), list(i ORDER BY i NULLS FIRST) FROM {}",
    "SELECT array_agg('%'), any_value(NULL) FROM {}",
    "SELECT b, count(*) AS n FROM {} GROUP BY b ORDER BY b",
    "SELECT b, count(*) AS n FROM {} GROUP BY b HAVING count(*) > 2 ORDER BY n DESC, b",
    "SELECT s FROM {} ORDER BY s DESC",
    "SELECT d FROM {} ORDER BY d LIMIT 3",
    "SELECT i FROM {} ORDER BY i DESC NULLS LAST LIMIT 2 OFFSET 1",
    "SELECT DISTINCT b FROM {} ORDER BY b",
    "SELECT i FROM {} UNION SELECT n FROM {} ORDER BY 1",
    "SELECT id, sum(i) OVER (ORDER BY id), lag(s) OVER (ORDER BY id) FROM {} ORDER BY id",
    "SELECT id, row_number() OVER (PARTITION BY b ORDER BY i) FROM {} ORDER BY id",
    "WITH q AS (SELECT i % 3 AS k FROM {}) SELECT k, count(*) FROM q GROUP BY k ORDER BY k",
    "SELECT a.id, b.s FROM {} a LEFT JOIN {} b ON a.i = b.id ORDER BY a.id",
];

/// What the server would answer in another way, so it is not asked.
const LOCAL: &[&str] = &[
    "SELECT greatest(iv, INTERVAL 30 DAY) FROM p.t",
    "SELECT reverse(s) FROM p.t",
    // The server has the C locale, in which only ASCII letters have a case.
    "SELECT lower(s) FROM p.t",
    "SELECT i // 2 FROM p.t",
    "SELECT regexp_matches(s, 'a.*') FROM p.t",
    "SELECT CAST(d AS VARCHAR) FROM p.t",
];

struct Server {
    postgres: Child,
    bin: PathBuf,
    data: PathBuf,
    port: u16,
}

impl Server {
    /// Starts a server for the test `name`, if there is one to start.
    fn start(name: &str) -> Option<Self> {
        let Some(bin) = programs() else {
            eprintln!("skipped: there is no Postgres");
            return None;
        };
        let data = std::env::temp_dir().join(format!("roastedduck-postgres-{name}-{}", std::process::id()));
        let made = Command::new(bin.join("initdb"))
            .args([
                "--username=owner",
                "--auth=trust",
                "--encoding=UTF8",
                "--no-locale",
                "--no-sync",
            ])
            .arg("--pgdata")
            .arg(&data)
            .stdout(Stdio::null())
            .output()
            .unwrap();
        assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
        let port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let postgres = Command::new(bin.join("postgres"))
            .arg("-D")
            .arg(&data)
            .args(["-p", &port.to_string()])
            .args([
                "-c",
                "listen_addresses=127.0.0.1",
                "-c",
                "unix_socket_directories=",
            ])
            .args(["-c", "fsync=off"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Some(Self {
            postgres,
            bin,
            data,
            port,
        })
    }

    /// A database that has the server attached as `p`.
    fn attach(&self) -> Connection {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        run(
            &mut connection,
            "SET memory_limit = '1GB'; SET threads = 4; SET TimeZone = 'UTC'; LOAD postgres_scanner",
        );
        let attach = format!(
            "ATTACH 'host=127.0.0.1 port={} user=owner dbname=postgres' AS p (TYPE postgres)",
            self.port
        );
        let deadline = Instant::now() + PATIENCE;
        while let Err(error) = connection.query(&attach) {
            assert!(Instant::now() < deadline, "{error}");
            std::thread::sleep(Duration::from_millis(50));
        }
        connection
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = Command::new(self.bin.join("pg_ctl"))
            .args(["stop", "--mode=immediate", "--silent", "-D"])
            .arg(&self.data)
            .status();
        let _ = self.postgres.wait();
        let _ = std::fs::remove_dir_all(&self.data);
    }
}

/// Where the programs of Postgres are.
fn programs() -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut directories: Vec<_> = std::env::split_paths(&path).collect();
    // Debian does not put them on the path.
    if let Ok(versions) = std::fs::read_dir("/usr/lib/postgresql") {
        let mut versions: Vec<_> = versions
            .flatten()
            .map(|version| version.path().join("bin"))
            .collect();
        versions.sort();
        directories.extend(versions.into_iter().rev());
    }
    directories.push("/opt/homebrew/bin".into());
    directories
        .into_iter()
        .find(|directory| directory.join("initdb").is_file() && directory.join("postgres").is_file())
}

fn run(connection: &mut Connection, sql: &str) {
    connection
        .query(sql)
        .unwrap_or_else(|error| panic!("{sql}\n{error}"));
}

/// The rows with their values separated by `|`, or the error.
fn rows(connection: &mut Connection, sql: &str) -> Result<Vec<String>, String> {
    let result = connection.query(sql).map_err(|error| error.to_string())?;
    let value = |row, column| match result.value(column, row) {
        value if value.is_null() => "NULL".to_owned(),
        value => value.to_varchar().unwrap(),
    };
    Ok((0..result.row_count())
        .map(|row| {
            let values: Vec<_> = (0..result.column_count())
                .map(|column| value(row, column))
                .collect();
            values.join("|")
        })
        .collect())
}

fn is_pushed(connection: &mut Connection, sql: &str) -> bool {
    let plan = rows(connection, &format!("EXPLAIN {sql}")).unwrap().join("\n");
    plan.contains("Postgres Query")
}

#[test]
fn a_server_answers_as_we_do() {
    let Some(server) = Server::start("answers") else {
        return;
    };
    let mut connection = server.attach();
    let connection = &mut connection;
    for statement in TABLE.split(";\n") {
        run(
            connection,
            &format!("CALL postgres_execute('p', '{}')", statement.replace('\'', "''")),
        );
    }
    run(connection, "CREATE TABLE t AS FROM p.t");

    let expressions = EXPRESSIONS
        .iter()
        .map(|expression| format!("SELECT id, {expression} FROM {{}} ORDER BY id"));
    let filters = FILTERS
        .iter()
        .map(|filter| format!("SELECT count(*), sum(id) FROM {{}} WHERE {filter}"));
    let queries = QUERIES.iter().map(|query| (*query).to_owned());
    let mut differences = Vec::new();
    for query in expressions.chain(filters).chain(queries) {
        let pushed = query.replace("{}", "p.t");
        let expected = rows(connection, &query.replace("{}", "t"));
        let actual = rows(connection, &pushed);
        if !is_pushed(connection, &pushed) {
            differences.push(format!("not pushed: {pushed}"));
        } else if actual != expected || expected.is_err() {
            differences.push(format!("{pushed}\n  there {actual:?}\n  here  {expected:?}"));
        }
    }
    // The filter is a part of a scan if the server does not know the rest of the query.
    for filter in FILTERS.iter().filter(|filter| !filter.contains("SELECT")) {
        let query = |table: &str| format!("SELECT list(i ORDER BY id), mode(1) FROM {table} WHERE {filter}");
        let actual = rows(connection, &query("p.t"));
        let expected = rows(connection, &query("t"));
        if actual != expected {
            differences.push(format!(
                "scan with {filter}\n  there {actual:?}\n  here  {expected:?}"
            ));
        }
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
    for query in LOCAL {
        assert!(!is_pushed(connection, query), "{query}");
    }
}

/// The scans of a transaction share its connection, which has the rows of one statement at a time.
#[test]
fn scans_of_a_transaction_take_turns() {
    let Some(server) = Server::start("scans") else {
        return;
    };
    let mut connection = server.attach();
    let connection = &mut connection;
    run(connection, "SET pg_enable_remote_pushdown = false");
    run(
        connection,
        "BEGIN; CREATE TABLE p.numbers AS SELECT i, i % 7 AS k FROM range(20_000) t(i)",
    );
    let query = "SELECT count(*), sum(a.i + b.i + c.i + d.i) FROM p.numbers a JOIN p.numbers b USING (i) \
                 JOIN p.numbers c USING (i) JOIN p.numbers d USING (i) WHERE a.k < (SELECT max(k) FROM p.numbers)";
    let expected = rows(
        connection,
        "SELECT count(*), sum(4 * i) FROM range(20_000) t(i) WHERE i % 7 < 6",
    );
    for _ in 0..20 {
        assert_eq!(rows(connection, query), expected);
    }
    run(connection, "ROLLBACK");
}

/// DuckDB shows the path as it was given, with the password.
#[test]
fn a_password_is_not_shown() {
    let Some(server) = Server::start("password") else {
        return;
    };
    let mut connection = server.attach();
    let connection = &mut connection;
    let options = format!("host=127.0.0.1 port={} user=owner dbname=postgres", server.port);
    let uri = format!("postgres://owner:secret@127.0.0.1:{}/postgres", server.port);
    run(
        connection,
        &format!("ATTACH '{options} password=''sec ret''' AS a (TYPE postgres)"),
    );
    run(
        connection,
        &format!("ATTACH '{uri}' AS b (TYPE postgres, connect_display 'the server')"),
    );
    let shown = rows(
        connection,
        "SELECT path FROM duckdb_databases() WHERE database_name IN ('a', 'b') ORDER BY ALL",
    );
    let expected = [
        format!("{options} password=redacted"),
        uri.replace("secret", "redacted"),
    ];
    assert_eq!(shown.unwrap(), expected);
    for query in [
        "SELECT d::VARCHAR FROM duckdb_databases() d",
        "PRAGMA database_list",
    ] {
        assert!(
            !rows(connection, query).unwrap().join("\n").contains("sec"),
            "{query}"
        );
    }
    let error = rows(
        connection,
        "ATTACH 'host=127.0.0.1 port=1 password=secret' AS c (TYPE postgres)",
    );
    let error = error.unwrap_err();
    assert!(
        error.contains("\"host=127.0.0.1 port=1 password=redacted\"") && !error.contains("secret"),
        "{error}"
    );
}

/// A `/` that is not encoded, or a scheme that is not known, turns a password into something else.
#[test]
fn an_unclear_password_is_not_shown() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for path in [
        "postgres://u:secret/1@127.0.0.1:1/d",
        "postgres://u:1/secret@127.0.0.1:1/d",
        "postgres://u:1/a?user=secret@127.0.0.1:1/d",
        "POSTGRES://u:secret@127.0.0.1:1/d",
        " postgres://u:secret@127.0.0.1:1/d",
        "postgress://u:secret@127.0.0.1:1/d?sslmode=disable",
        "host=127.0.0.1 port=1 password=a secret",
        "host=127.0.0.1 port=1 password=a secret=1",
    ] {
        let error = rows(&mut connection, &format!("ATTACH '{path}' AS c (TYPE postgres)")).unwrap_err();
        assert!(!error.contains("secret"), "{path}: {error}");
        run(
            &mut connection,
            &format!("CREATE OR REPLACE SECRET s (TYPE postgres, URI '{path}')"),
        );
        let error = rows(&mut connection, "ATTACH '' AS c (TYPE postgres, SECRET s)").unwrap_err();
        assert!(!error.contains("secret"), "secret {path}: {error}");
    }
}

/// The rows of a partitioned table, or of one that others inherit from, are in several tables
/// at the server, and each of them has a first row on its first page.
#[test]
fn rows_of_other_partitions_do_not_change() {
    let Some(server) = Server::start("partitions") else {
        return;
    };
    let mut connection = server.attach();
    let connection = &mut connection;
    run(
        connection,
        "CREATE TABLE ids AS SELECT 1 AS id UNION ALL SELECT 5",
    );
    for setup in [
        "CREATE TABLE e (id INTEGER, k INTEGER, s TEXT) PARTITION BY LIST (k);
         CREATE TABLE e0 PARTITION OF e FOR VALUES IN (0);
         CREATE TABLE e1 PARTITION OF e FOR VALUES IN (1);
         CREATE TABLE e2 PARTITION OF e FOR VALUES IN (2);
         INSERT INTO e SELECT i, i % 3, '-' FROM generate_series(1, 9) i",
        "CREATE TABLE e (id INTEGER, k INTEGER, s TEXT);
         CREATE TABLE e1 () INHERITS (e);
         CREATE TABLE e2 () INHERITS (e);
         INSERT INTO e SELECT i, 0, '-' FROM generate_series(1, 3) i;
         INSERT INTO e1 SELECT i, 1, '-' FROM generate_series(4, 6) i;
         INSERT INTO e2 SELECT i, 2, '-' FROM generate_series(7, 9) i",
    ] {
        for (change, expected) in [
            (
                "UPDATE p.e SET s = 'x' FROM ids WHERE e.id = ids.id",
                "1x 2- 3- 4- 5x 6- 7- 8- 9-",
            ),
            (
                // Some rows move to another partition, where there is one for them.
                "UPDATE p.e SET k = (k + 1) % 3, s = 'x' FROM ids WHERE e.id = ids.id",
                "1x 2- 3- 4- 5x 6- 7- 8- 9-",
            ),
            (
                "DELETE FROM p.e USING ids WHERE e.id = ids.id",
                "2- 3- 4- 6- 7- 8- 9-",
            ),
            (
                "MERGE INTO p.e USING (SELECT unnest([1, 5, 6]) AS id) n ON e.id = n.id \
                 WHEN MATCHED AND e.id = 6 THEN DELETE WHEN MATCHED THEN UPDATE SET s = 'x'",
                "1x 2- 3- 4- 5x 7- 8- 9-",
            ),
            (
                "BEGIN; DELETE FROM p.e USING ids WHERE e.id = ids.id; \
                 UPDATE p.e SET s = 'x' FROM (SELECT unnest([2, 9]) AS id) n WHERE e.id = n.id; COMMIT",
                "2x 3- 4- 6- 7- 8- 9x",
            ),
        ] {
            for statement in ["DROP TABLE IF EXISTS e CASCADE"]
                .into_iter()
                .chain(setup.split(';'))
            {
                let statement = statement.replace('\'', "''");
                run(connection, &format!("CALL postgres_execute('p', '{statement}')"));
            }
            run(connection, "CALL postgres_clear_cache()");
            run(connection, change);
            let left = rows(connection, "SELECT id || s FROM p.e ORDER BY id").unwrap();
            assert_eq!(left.join(" "), expected, "{change}\n{setup}");
        }
    }
}

/// A connection string can name several servers, and which kind of server it wants.
#[test]
fn the_next_host_is_tried() {
    let Some(server) = Server::start("hosts") else {
        return;
    };
    let mut connection = server.attach();
    let connection = &mut connection;
    let hosts = format!(
        "host=127.0.0.1,127.0.0.1 port=1,{} user=owner dbname=postgres",
        server.port
    );
    run(
        connection,
        &format!("ATTACH '{hosts} target_session_attrs=primary' AS a (TYPE postgres)"),
    );
    let answer = rows(
        connection,
        "FROM postgres_query(sql := 'SELECT 42', database := 'a')",
    );
    assert_eq!(answer.unwrap(), ["42"]);
    let error = rows(
        connection,
        &format!("ATTACH '{hosts} target_session_attrs=standby' AS b (TYPE postgres)"),
    );
    let error = error.unwrap_err();
    for reason in [
        "port 1 failed: Connection refused",
        "server is not in hot standby mode",
    ] {
        assert!(error.contains(reason), "{error}");
    }
}
