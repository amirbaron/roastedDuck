//! The HTTP server and client against each other, and the server against peers that do not
//! behave.

use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use roastedduck_quack::http::client::{Endpoint, HttpClient, Limits, pinned_tls};
use roastedduck_quack::http::server::{HttpServer, Options, Reply, Service};
use roastedduck_quack::keys;
use roastedduck_quack::uri::QuackUri;

/// Answers with the message itself. `wait` answers when the server is released.
#[derive(Default)]
struct Echo {
    released: AtomicBool,
}

impl Service for Echo {
    fn admits(&self, front: &[u8]) -> bool {
        front.starts_with(b"known")
    }

    fn handle(&self, message: &[u8], client: IpAddr) -> Reply {
        assert!(client.is_loopback());
        while message == b"wait" && !self.released.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_ne!(message, b"panic", "asked to");
        Reply::Owned(message.to_vec())
    }
}

const LIMITS: Limits<'_> = Limits {
    timeout: Duration::from_secs(20),
    is_repeatable: true,
    is_cancelled: &|| false,
    observer: None,
};

fn options() -> Options {
    Options {
        max_connections: 4,
        keep_alive: Duration::from_secs(20),
        max_message_bytes: 40 << 20,
        tls: None,
    }
}

fn start(options: Options) -> (Arc<HttpServer>, Arc<Echo>, QuackUri) {
    let service = Arc::new(Echo::default());
    let uri = QuackUri::parse("quack:127.0.0.1:0", options.tls.is_some()).unwrap();
    let server = HttpServer::start(&uri, options, Arc::clone(&service) as Arc<dyn Service>).unwrap();
    let uri = uri.with_port(server.port());
    (Arc::new(server), service, uri)
}

fn client(uri: &QuackUri) -> HttpClient {
    HttpClient::new(Arc::new(Endpoint {
        uri: uri.clone(),
        tls: uri
            .fingerprint()
            .map(|fingerprint| pinned_tls(fingerprint).unwrap()),
        proxy: None,
        headers: vec![("X-Extra".into(), "yes\r\nX-Injected: no".into())],
    }))
}

/// Sends raw bytes and returns everything the server answers until it closes.
fn raw(uri: &QuackUri, request: &[u8]) -> String {
    let mut stream = TcpStream::connect((uri.host(), uri.port())).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    // The server may close before it has read everything.
    let _ = stream.write_all(request);
    let mut answer = Vec::new();
    let _ = stream.read_to_end(&mut answer);
    String::from_utf8_lossy(&answer).into_owned()
}

#[test]
fn messages_come_back_over_one_connection() {
    let (server, _, uri) = start(Options {
        max_connections: 1,
        ..options()
    });
    let mut client = client(&uri);
    let mut large = b"known".to_vec();
    large.resize(33 << 20, 7);
    for message in [b"a".as_slice(), b"", &large, b"b"] {
        // A second connection would be refused.
        assert!(client.post(message, LIMITS).unwrap() == message);
    }
    server.close();
    assert!(client.post(b"a", LIMITS).is_err());
}

#[test]
fn a_client_tries_again_while_the_server_is_full() {
    let (server, _, uri) = start(Options {
        max_connections: 1,
        ..options()
    });
    let mut first = client(&uri);
    first.post(b"a", LIMITS).unwrap();
    let second = std::thread::spawn({
        let uri = uri.clone();
        move || client(&uri).post(b"b", LIMITS)
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(!second.is_finished());
    drop(first);
    assert_eq!(second.join().unwrap().unwrap(), b"b");
    server.close();
}

#[test]
fn only_a_repeatable_message_goes_again_without_an_answer() {
    for (is_repeatable, expected) in [(true, 4), (false, 1)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let uri = QuackUri::parse(&format!("quack:{}", listener.local_addr().unwrap()), false).unwrap();
        // Reads each message, and then closes the connection as if it had crashed.
        let received = std::thread::spawn(move || {
            let mut received = 0;
            loop {
                let mut stream = listener.accept().unwrap().0;
                let mut start = [0; 4];
                stream.read_exact(&mut start).unwrap();
                if &start == b"stop" {
                    return received;
                }
                received += 1;
            }
        });
        let limits = Limits {
            is_repeatable,
            ..LIMITS
        };
        let error = client(&uri).post(b"a", limits).unwrap_err();
        assert!(error.raw_message().contains("Server returned nothing"), "{error}");
        let mut stop = TcpStream::connect((uri.host(), uri.port())).unwrap();
        stop.write_all(b"stop").unwrap();
        assert_eq!(received.join().unwrap(), expected);
    }
}

#[test]
fn pages_for_browsers() {
    let (server, _, uri) = start(options());
    let get = raw(&uri, b"GET / HTTP/1.1\r\nConnection: close\r\n\r\n");
    assert!(get.starts_with("HTTP/1.1 200 OK\r\n") && get.contains("This is a DuckDB Quack RPC endpoint."));
    let preflight = raw(&uri, b"OPTIONS /quack HTTP/1.1\r\nConnection: close\r\n\r\n");
    assert!(preflight.starts_with("HTTP/1.1 204 ") && preflight.contains("Access-Control-Allow-Headers: *"));
    assert!(raw(&uri, b"GET /x HTTP/1.0\r\n\r\n").starts_with("HTTP/1.1 404 "));
    let chunked = raw(
        &uri,
        b"POST /quack HTTP/1.1\r\nConnection: close\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n",
    );
    assert!(chunked.ends_with("\r\n\r\nabcde"), "{chunked}");
    server.close();
}

#[test]
fn bad_requests_are_refused() {
    let (server, _, uri) = start(options());
    for request in [
        "nonsense\r\n\r\n",
        "POST /quack HTTP/1.1\r\nno colon\r\n\r\n",
        "POST /quack HTTP/1.1\r\nContent-Length: -1\r\n\r\n",
        "POST /quack HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab",
        "POST /quack HTTP/1.1\r\nContent-Length: 1\r\nTransfer-Encoding: chunked\r\n\r\n",
        "POST /quack HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
    ] {
        assert!(
            raw(&uri, request.as_bytes()).starts_with("HTTP/1.1 400 "),
            "{request}"
        );
    }
    let endless = format!("GET / HTTP/1.1\r\nX: {}", "x".repeat(200_000));
    assert!(raw(&uri, endless.as_bytes()).starts_with("HTTP/1.1 400 "));
    // Nobody the server knows may send this much, and nobody at all more than the limit.
    for (length, front) in [(2 << 20, "other"), (50 << 20, "known")] {
        let mut request =
            format!("POST /quack HTTP/1.1\r\nContent-Length: {length}\r\n\r\n{front}").into_bytes();
        request.resize(request.len() + (2 << 20), b'x');
        assert!(raw(&uri, &request).starts_with("HTTP/1.1 413 "), "{length}");
    }
    // The server is still well.
    assert_eq!(client(&uri).post(b"a", LIMITS).unwrap(), b"a");
    server.close();
}

#[test]
fn vanished_and_failing_requests_free_their_connection() {
    let (server, _, uri) = start(options());
    for request in [
        "",
        "POST /quack HTTP/1.1\r\n",
        "POST /quack HTTP/1.1\r\nContent-Length: 9\r\n\r\nabc",
    ] {
        for _ in 0..8 {
            let mut stream = TcpStream::connect((uri.host(), uri.port())).unwrap();
            stream.write_all(request.as_bytes()).unwrap();
        }
    }
    for _ in 0..8 {
        let _ = client(&uri).post(b"panic", LIMITS);
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while client(&uri).post(b"a", LIMITS).is_err() {
        assert!(Instant::now() < deadline, "the connections are still in use");
    }
    server.close();
}

#[test]
fn stopping_ends_idle_connections_and_lets_requests_finish() {
    let (server, service, uri) = start(options());
    let mut idle = client(&uri);
    idle.post(b"a", LIMITS).unwrap();
    let working = std::thread::spawn({
        let mut client = client(&uri);
        move || client.post(b"wait", LIMITS)
    });
    std::thread::sleep(Duration::from_millis(100));
    server.stop();
    server.stop();
    service.released.store(true, Ordering::SeqCst);
    server.close();
    assert_eq!(working.join().unwrap().unwrap(), b"wait");
    assert!(idle.post(b"a", LIMITS).is_err());
}

#[test]
fn a_waiting_client_can_be_cancelled_and_runs_out_of_time() {
    let (server, service, uri) = start(options());
    let started = Instant::now();
    let cancelled = Limits {
        is_cancelled: &|| started.elapsed() > Duration::from_millis(50),
        observer: None,
        ..LIMITS
    };
    let error = client(&uri).post(b"wait", cancelled).unwrap_err();
    assert_eq!(error.to_string(), "INTERRUPT Error: Interrupted!");
    let hurried = Limits {
        timeout: Duration::from_millis(50),
        ..LIMITS
    };
    let error = client(&uri).post(b"wait", hurried).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Timeout was reached error for HTTP POST"),
        "{error}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    service.released.store(true, Ordering::SeqCst);
    server.close();
}

#[test]
fn https_trusts_the_pinned_certificate_only() {
    let directory = std::env::temp_dir().join(format!("quack-keys-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let (certificate, key) = (directory.join("server.pem"), directory.join("private_key.pem"));
    keys::generate_key_pair(&certificate, &key, 30).unwrap();
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&key).unwrap().permissions()) & 0o777,
        0o600
    );
    let (server, _, mut uri) = start(Options {
        tls: Some((certificate.clone(), key.clone())),
        ..options()
    });
    uri.set_fingerprint(&keys::file_fingerprint(&certificate).unwrap())
        .unwrap();
    let mut trusting = client(&uri);
    let mut large = b"known".to_vec();
    large.resize(3 << 20, 7);
    for message in [b"a".as_slice(), &large, b"b"] {
        assert!(trusting.post(message, LIMITS).unwrap() == message);
    }
    uri.set_fingerprint(&"0".repeat(64)).unwrap();
    let error = client(&uri).post(b"a", LIMITS).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("does not match the pinned ssl_fingerprint"),
        "{error}"
    );
    // Plain HTTP on a TLS port fails, and hangs neither side.
    assert_eq!(raw(&uri, b"GET / HTTP/1.1\r\n\r\n"), "");
    server.close();
    std::fs::remove_dir_all(&directory).unwrap();
}
