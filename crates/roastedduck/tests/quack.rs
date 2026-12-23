//! The Quack protocol between databases of this process: queries, attached servers, inserts,
//! `CONNECT`, and a server under attack or shut down in the middle of its work. The interplay
//! with DuckDB's own client and server is the business of `scripts/quack-interop.py`.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use roastedduck::{Connection, Database, QueryResult, StreamQueryResult, Streaming};
use roastedduck_quack::http::client::{Endpoint, HttpClient, Limits};
use roastedduck_quack::message::{ConnectionRequest, FetchRequest, PrepareRequest, Request, Response};
use roastedduck_quack::uri::QuackUri;

const TOKEN: &str = "a token for tests";

/// Longer than anything here takes unless it hangs.
const PATIENCE: Duration = Duration::from_secs(30);

/// A server with the table `numbers`, and a client that attached it as `q`.
struct Pair {
    server: Connection,
    client: Connection,
    uri: QuackUri,
}

impl Pair {
    fn new() -> Self {
        let mut server = connection();
        run(
            &mut server,
            "CREATE TABLE numbers AS SELECT i, 'number ' || i AS s FROM range(300000) r(i)",
        );
        let uri = serve(&mut server);
        let mut client = connection();
        run(
            &mut client,
            &format!("ATTACH '{}' AS q (TOKEN '{TOKEN}')", uri.uri()),
        );
        Self { server, client, uri }
    }

    /// Waits until the server knows `count` connections.
    fn wait_for_connections(&mut self, count: &str) {
        let deadline = Instant::now() + PATIENCE;
        while rows(
            &mut self.server,
            "SELECT count(*) FROM quack_active_connections()",
        ) != [count]
        {
            assert!(Instant::now() < deadline, "the server keeps its connections");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn connection() -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    run(
        &mut connection,
        "SET memory_limit = '1GB'; SET threads = 4; LOAD quack",
    );
    connection
}

fn serve(server: &mut Connection) -> QuackUri {
    let address = rows(
        server,
        &format!("SELECT listen_uri FROM quack_serve('quack:127.0.0.1:0', token := '{TOKEN}')"),
    );
    QuackUri::parse(&address[0], false).unwrap()
}

fn run(connection: &mut Connection, sql: &str) {
    if let Err(error) = connection.query(sql) {
        panic!("{sql}: {error}");
    }
}

/// The result's rows, their values separated by `|`.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection
        .query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| match result.value(column, row) {
                    value if value.is_null() => "NULL".to_owned(),
                    value => value.to_varchar().unwrap(),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

fn error(connection: &mut Connection, sql: &str) -> String {
    match connection.query(sql) {
        Ok(_) => panic!("{sql} did not fail"),
        Err(error) => error.to_string(),
    }
}

/// Starts a query whose rows are taken with [`Connection::fetch`].
fn stream(connection: &mut Connection, sql: &str) -> StreamQueryResult {
    let statement = roastedduck_parser::parse(sql).unwrap().remove(0);
    let pending = connection
        .pending_query(sql, statement, Streaming::ToTheEnd)
        .unwrap();
    match connection.execute_pending(&pending).unwrap() {
        QueryResult::Stream(stream) => stream,
        QueryResult::Materialized(_) => panic!("{sql} does not stream"),
    }
}

/// Fails if `work` takes so long that it must hang.
fn within_patience<T>(what: &str, work: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let result = work();
    assert!(started.elapsed() < PATIENCE, "{what} took too long");
    result
}

/// A client that sends what it likes.
struct Raw {
    http: HttpClient,
    id: String,
}

impl Raw {
    fn new(uri: &QuackUri) -> Self {
        Self {
            http: HttpClient::new(Arc::new(Endpoint {
                uri: uri.clone(),
                tls: None,
                proxy: None,
                headers: Vec::new(),
            })),
            id: String::new(),
        }
    }

    fn connected(uri: &QuackUri) -> Self {
        let mut client = Self::new(uri);
        let request = ConnectionRequest::new(TOKEN.into(), "raw client".into(), "test".into(), 60);
        let message = Request::Connect(request).encode("", None).unwrap();
        let answer = client.post(&message).unwrap();
        let (header, response) = Response::decode(&answer).unwrap();
        assert!(matches!(response, Response::Connected(_)), "{response:?}");
        client.id = header.connection_id;
        client
    }

    fn post(&mut self, message: &[u8]) -> Result<Vec<u8>, roastedduck::Error> {
        self.http.post(
            message,
            Limits {
                is_repeatable: true,
                timeout: PATIENCE,
                is_cancelled: &|| false,
                observer: None,
            },
        )
    }

    fn send(&mut self, request: &Request) -> Response {
        let answer = self.post(&request.encode(&self.id, None).unwrap()).unwrap();
        Response::decode(&answer).unwrap().1
    }
}

fn prepare(sql: &str, query_uuid: i128) -> Request {
    Request::Prepare(PrepareRequest {
        sql: sql.into(),
        query_uuid,
        inline_rows: None,
    })
}

#[test]
fn queries_and_an_attached_catalog() {
    let mut pair = Pair::new();
    let uri = pair.uri.uri().to_owned();
    assert_eq!(
        rows(
            &mut pair.client,
            &format!("FROM quack_query('{uri}', 'SELECT 42, NULL, [1, 2]', token := '{TOKEN}')")
        ),
        ["42|NULL|[1, 2]"]
    );
    run(
        &mut pair.server,
        "CREATE SCHEMA other; CREATE TABLE other.\"odd name\"(id INTEGER PRIMARY KEY, name VARCHAR DEFAULT 'none')",
    );
    run(&mut pair.client, "CALL quack_clear_cache()");
    run(&mut pair.client, "CREATE TABLE here AS SELECT 7 AS id");
    // The local table keeps the query from going to the server as a whole.
    assert_eq!(
        rows(
            &mut pair.client,
            "SELECT s, count(*) OVER () FROM q.numbers JOIN here ON i = id"
        ),
        ["number 7|1"]
    );
    run(
        &mut pair.client,
        "INSERT INTO q.other.\"odd name\" (id) SELECT id FROM here",
    );
    assert_eq!(
        rows(&mut pair.client, "SELECT o.* FROM q.other.\"odd name\" o, here"),
        ["7|none"]
    );
    assert_eq!(
        rows(
            &mut pair.client,
            "UPDATE q.other.\"odd name\" SET name = 'changed' RETURNING name"
        ),
        ["changed"]
    );
    run(
        &mut pair.client,
        "CREATE TABLE q.made AS SELECT id, range AS r FROM here, range(200000)",
    );
    assert_eq!(
        rows(&mut pair.server, "SELECT count(*), sum(r) FROM made"),
        ["200000|19999900000"]
    );
    run(&mut pair.client, "DETACH q");
    pair.wait_for_connections("0");
}

#[test]
fn transactions_end_on_both_sides() {
    let mut pair = Pair::new();
    run(&mut pair.server, "CREATE TABLE t(i INTEGER PRIMARY KEY)");
    run(&mut pair.client, "CALL quack_clear_cache()");
    run(
        &mut pair.client,
        "BEGIN; INSERT INTO q.t VALUES (1); CREATE TABLE q.u(i INTEGER)",
    );
    assert_eq!(rows(&mut pair.server, "SELECT count(*) FROM t"), ["0"]);
    run(&mut pair.client, "ROLLBACK");
    assert!(error(&mut pair.client, "FROM q.u").contains("does not exist"));
    run(&mut pair.client, "BEGIN; INSERT INTO q.t VALUES (1)");
    run(&mut pair.server, "INSERT INTO t VALUES (2)");
    run(&mut pair.client, "COMMIT");
    assert_eq!(rows(&mut pair.client, "FROM q.t ORDER BY i"), ["1", "2"]);
}

#[test]
fn a_connected_session() {
    let mut pair = Pair::new();
    run(&mut pair.client, "CONNECT q");
    run(&mut pair.client, "SET VARIABLE there = 1");
    assert_eq!(rows(&mut pair.client, "SELECT getvariable('there')"), ["1"]);
    let message = error(&mut pair.client, "SELECT nothing");
    assert!(message.contains("Referenced column \"nothing\""), "{message}");
    run(&mut pair.client, "DISCONNECT");
    assert_eq!(rows(&mut pair.client, "SELECT getvariable('there')"), ["NULL"]);
}

#[test]
fn a_client_asks_the_access_settings_before_every_request() {
    let mut pair = Pair::new();
    let uri = pair.uri.uri().to_owned();
    let url = format!("{}/quack", pair.uri.http());
    let denied = format!("Permission Error: Cannot access \"{url}\" - file system operations are disabled");
    let query = format!("FROM quack_query('{uri}', 'SELECT 1', token := '{TOKEN}')");
    let attach = format!("ATTACH '{uri}' AS other (TOKEN '{TOKEN}')");
    let lock = "SET enable_external_access = false";
    // Also with a server that was attached before.
    run(&mut pair.client, lock);
    for sql in [
        "INSERT INTO q.numbers VALUES (-1, 'no')",
        "FROM quack_query_by_name('q', 'SELECT 1')",
        &query,
        &attach,
        &format!("CONNECT '{uri}' (TOKEN '{TOKEN}')"),
    ] {
        let error = error(&mut pair.client, sql);
        assert!(error.contains(&denied), "{sql}: {error}");
    }
    assert_eq!(rows(&mut pair.server, "SELECT count(*) FROM numbers"), ["300000"]);
    for (option, address, is_allowed) in [
        ("allowed_paths", url.as_str(), true),
        ("allowed_directories", &pair.uri.http(), true),
        ("allowed_paths", &uri, false),
        ("allowed_paths", "http://localhost:1/quack", false),
    ] {
        let mut client = connection();
        run(
            &mut client,
            &format!("SET allow_persistent_secrets = false; SET {option} = ['{address}']; {lock}"),
        );
        for sql in [&query, &attach] {
            assert_eq!(client.query(sql).is_ok(), is_allowed, "{option} {address}: {sql}");
        }
    }
}

#[test]
fn the_token_and_the_callbacks_decide() {
    let mut pair = Pair::new();
    let uri = pair.uri.uri().to_owned();
    for token in ["a token for test", "a token for tests ", "another"] {
        let message = error(
            &mut pair.client,
            &format!("FROM quack_query('{uri}', 'SELECT 1', token := '{token}')"),
        );
        assert!(message.contains("Authentication failed"), "{message}");
        assert!(!message.contains(TOKEN));
    }
    run(
        &mut pair.server,
        "CREATE MACRO only_reads(connection, query) AS query NOT ILIKE '%drop%';
         SET GLOBAL quack_authorization_function = 'only_reads'",
    );
    assert_eq!(
        rows(&mut pair.client, "SELECT count(*) FROM q.numbers"),
        ["300000"]
    );
    let message = error(&mut pair.client, "DROP TABLE q.numbers");
    assert!(message.contains("uthoriz"), "{message}");
    run(
        &mut pair.server,
        "CREATE MACRO broken(connection, query) AS error('broken');
         SET GLOBAL quack_authorization_function = 'broken'",
    );
    error(&mut pair.client, "SELECT count(*) FROM q.numbers");
    assert_eq!(rows(&mut pair.server, "SELECT count(*) FROM numbers"), ["300000"]);
}

#[test]
fn damaged_messages_are_answered_with_errors() {
    let mut pair = Pair::new();
    let mut raw = Raw::connected(&pair.uri);
    let prepared = prepare("SELECT 1", 5).encode(&raw.id, Some(3)).unwrap();
    let fetch = Request::Fetch(FetchRequest {
        query_uuid: 5,
        batch_index: 1,
        ack_index: 0,
    })
    .encode(&raw.id, Some(3))
    .unwrap();
    for message in [&prepared, &fetch] {
        for length in 0..message.len() {
            let answer = raw.post(&message[..length]).unwrap();
            let (_, response) = Response::decode(&answer).unwrap();
            assert!(matches!(response, Response::Error(_)), "{length}: {response:?}");
        }
        for position in 0..message.len() {
            for flip in [1, 0x80, 0xff] {
                let mut damaged = message.clone();
                damaged[position] ^= flip;
                // Some of them still mean something, such as another text.
                let answer = raw.post(&damaged).unwrap();
                Response::decode(&answer).unwrap();
            }
        }
    }
    // Lengths and counts that nobody could have sent.
    for front in [40, 60] {
        let mut damaged = prepared[..front.min(prepared.len())].to_vec();
        damaged.extend([0xff; 12]);
        Response::decode(&raw.post(&damaged).unwrap()).unwrap();
    }
    assert_eq!(
        rows(&mut pair.client, "SELECT count(*) FROM q.numbers"),
        ["300000"]
    );
}

#[test]
fn strangers_get_nothing() {
    let pair = Pair::new();
    let mut stranger = Raw::new(&pair.uri);
    for id in ["", "0123456789ABCDEF0123456789ABCDEF", "'; DROP TABLE numbers"] {
        stranger.id = id.to_owned();
        for request in [
            prepare("SELECT 1", 1),
            Request::Heartbeat,
            Request::Disconnect,
            Request::Cancel { query_uuid: 0 },
        ] {
            assert!(matches!(stranger.send(&request), Response::Error(_)), "{id}");
        }
    }
    // A stranger may not even send much.
    let mut socket = TcpStream::connect((pair.uri.host(), pair.uri.port())).unwrap();
    socket.set_read_timeout(Some(PATIENCE)).unwrap();
    let _ = socket.write_all(b"POST /quack HTTP/1.1\r\nContent-Length: 104857600\r\n\r\n");
    let _ = socket.write_all(&vec![0; 3 << 20]);
    let mut answer = [0; 16];
    let length = socket.read(&mut answer).unwrap();
    let answer = std::str::from_utf8(&answer[..length]).unwrap();
    assert!(
        answer.starts_with("HTTP/1.1 413") || answer.starts_with("HTTP/1.1 400"),
        "{answer}"
    );
}

#[test]
fn a_vanished_client_leaves_nothing_behind() {
    let mut pair = Pair::new();
    run(&mut pair.client, "DETACH q");
    pair.wait_for_connections("0");
    let mut raw = Raw::connected(&pair.uri);
    let request = ConnectionRequest::new(TOKEN.into(), "raw client".into(), "test".into(), 3);
    let answer = raw
        .post(&Request::Connect(request).encode("", None).unwrap())
        .unwrap();
    raw.id = Response::decode(&answer).unwrap().0.connection_id;
    let response = raw.send(&prepare("SELECT i, s FROM numbers, range(1000)", 9));
    assert!(matches!(response, Response::Prepared(_)), "{response:?}");
    // It never says good-bye. The second of its two sessions said that it is dead when nothing
    // is heard of it for three seconds.
    drop(raw);
    pair.wait_for_connections("1");
}

#[test]
fn an_interrupt_ends_the_query_at_the_server() {
    let mut pair = Pair::new();
    let uri = pair.uri.uri().to_owned();
    for sql in [
        // The server has no first row yet.
        format!(
            "FROM quack_query('{uri}', 'SELECT sum(a.i * b.i) FROM numbers a, numbers b', token := '{TOKEN}')"
        ),
        "SELECT sum(a.i * b.i) FROM q.numbers a, q.numbers b".to_owned(),
    ] {
        let handle = pair.client.client_handle();
        let interrupter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            handle.interrupt();
        });
        let message = within_patience("an interrupted query", || error(&mut pair.client, &sql));
        assert!(message.contains("Interrupted"), "{message}");
        interrupter.join().unwrap();
        let deadline = Instant::now() + PATIENCE;
        while rows(
            &mut pair.server,
            "SELECT count(*) FROM quack_active_connections() WHERE state = 'active'",
        ) != ["0"]
        {
            assert!(Instant::now() < deadline, "the server goes on with {sql}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    assert_eq!(
        rows(&mut pair.client, "SELECT count(*) FROM q.numbers"),
        ["300000"]
    );
}

#[test]
fn waiting_for_rows_reacts_to_an_interrupt() {
    let mut pair = Pair::new();
    // Every task of the client's query waits for threads that fetch, and these for up to ten
    // minutes.
    run(
        &mut pair.client,
        "SET disabled_optimizers = 'remote_pushdown'; SET quack_debug_fetch_delay_ms = 600000",
    );
    let handle = pair.client.client_handle();
    let interrupter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        handle.interrupt();
    });
    let started = Instant::now();
    let message = error(&mut pair.client, "SELECT count(DISTINCT s) FROM q.numbers");
    assert!(message.contains("Interrupted"), "{message}");
    assert!(started.elapsed() < Duration::from_secs(10));
    interrupter.join().unwrap();
}

#[test]
fn a_server_that_never_answers_keeps_nobody() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let is_done = Arc::new(AtomicBool::new(false));
    let silent = std::thread::spawn({
        let is_done = Arc::clone(&is_done);
        move || {
            let mut sockets = Vec::new();
            for socket in listener.incoming() {
                if is_done.load(Ordering::SeqCst) {
                    break;
                }
                sockets.push(socket);
            }
        }
    });
    let mut client = connection();
    let handle = client.client_handle();
    let interrupter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        handle.interrupt();
    });
    let message = within_patience("an interrupted ATTACH", || {
        error(
            &mut client,
            &format!("ATTACH 'quack:{address}' AS q (TOKEN '{TOKEN}')"),
        )
    });
    assert!(message.contains("Interrupted"), "{message}");
    interrupter.join().unwrap();
    within_patience("closing the client", || drop(client));
    is_done.store(true, Ordering::SeqCst);
    TcpStream::connect(address).unwrap();
    silent.join().unwrap();
}

#[test]
fn stopping_a_server_ends_its_results() {
    let mut pair = Pair::new();
    let sql = "SELECT i, s FROM q.numbers, range(1000)";
    let result = stream(&mut pair.client, sql);
    assert!(pair.client.fetch(&result).unwrap().is_some());
    let stop = format!("CALL quack_stop('{}')", pair.uri.uri());
    within_patience("stopping", || run(&mut pair.server, &stop));
    let message = within_patience("the last rows", || {
        loop {
            match pair.client.fetch(&result) {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the result is complete"),
                Err(error) => break error.to_string(),
            }
        }
    });
    assert!(!message.is_empty());
    // The address is free again.
    let serve = format!("CALL quack_serve('{}', token := '{TOKEN}')", pair.uri.uri());
    run(&mut pair.server, &serve);
}

#[test]
fn stopping_a_server_ends_an_insert() {
    let mut pair = Pair::new();
    run(&mut pair.server, "CREATE TABLE target(i BIGINT, s VARCHAR)");
    run(&mut pair.client, "CALL quack_clear_cache()");
    let mut client = pair.client;
    let inserting = std::thread::spawn(move || {
        let message = error(
            &mut client,
            "INSERT INTO q.target SELECT i, repeat('x', 100) FROM range(1000000000) r(i)",
        );
        drop(client);
        message
    });
    std::thread::sleep(Duration::from_millis(500));
    let stop = format!("CALL quack_stop('{}')", pair.uri.uri());
    within_patience("stopping", || run(&mut pair.server, &stop));
    within_patience("the insert", || inserting.join().unwrap());
    // Nothing of the statement stays.
    let deadline = Instant::now() + PATIENCE;
    while rows(
        &mut pair.server,
        "SELECT count(*) FROM quack_active_connections()",
    ) != ["0"]
    {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(rows(&mut pair.server, "SELECT count(*) FROM target"), ["0"]);
}

#[test]
fn a_database_closes_while_it_serves() {
    for sql in [
        "SELECT i, s FROM q.numbers, range(1000)",
        "SELECT sum(a.i * b.i) FROM q.numbers a, q.numbers b",
    ] {
        let Pair {
            server, mut client, ..
        } = Pair::new();
        let asking = std::thread::spawn(move || {
            let result = client.query(sql).map(drop).map_err(|error| error.to_string());
            drop(client);
            result
        });
        std::thread::sleep(Duration::from_millis(300));
        within_patience("closing the server", || drop(server));
        assert!(within_patience("the client", || asking.join().unwrap()).is_err());
    }
}

#[test]
fn a_client_closes_with_a_result_half_read() {
    let mut pair = Pair::new();
    let result = stream(&mut pair.client, "SELECT i, s FROM q.numbers, range(1000)");
    assert!(pair.client.fetch(&result).unwrap().is_some());
    within_patience("closing the client", || drop(pair.client));
    pair.client = connection();
    pair.wait_for_connections("0");
}

#[test]
fn many_batches_are_on_their_way_at_a_time() {
    let mut pair = Pair::new();
    run(&mut pair.server, "SET GLOBAL quack_target_batch_bytes = 65536");
    // About forty batches or more, each of which takes a tenth of a second on average.
    run(
        &mut pair.client,
        "SET disabled_optimizers = 'remote_pushdown'; SET quack_debug_fetch_delay_ms = 200",
    );
    let started = Instant::now();
    assert_eq!(
        rows(&mut pair.client, "SELECT count(DISTINCT s) FROM q.numbers"),
        ["300000"]
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}
