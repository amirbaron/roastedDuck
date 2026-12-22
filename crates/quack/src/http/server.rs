//! The HTTP side of a server (`HttpQuackServer`).
//!
//! Each connection has a thread for as long as it is open. A client keeps its connections,
//! so a fixed number of threads would be used up by idle ones; instead there are as many as
//! connections, up to a limit above which new ones are closed at once.

use std::collections::HashMap;
use std::io::{self, Read as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use openssl::ssl::{HandshakeError, SslAcceptor, SslFiletype, SslMethod};
use roastedduck_common::{Error, ErrorKind, Result};

use super::{CONTENT_TYPE, Channel, Framing, INITIAL_BODY_BYTES, Socket};
use crate::message::MessageBytes;
use crate::uri::QuackUri;

/// How long a peer may take for the next bytes of a request it has started, or to take the
/// next bytes of a response.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long, and how much, to read from a client that is told that its request is refused,
/// so that it gets to read the answer.
const LINGER_TIMEOUT: Duration = Duration::from_secs(1);
const LINGER_BYTES: u64 = 16 * 1024 * 1024;

const WELCOME: &str = "This is a DuckDB Quack RPC endpoint. Use ATTACH 'quack:...' to connect here.\n";

/// Answers the messages of clients.
pub trait Service: Send + Sync + 'static {
    /// Whether a message that starts with `front` may be large. A message is not read
    /// further if not, so that a peer without a connection cannot make the server hold it.
    fn admits(&self, front: &[u8]) -> bool;

    fn handle(&self, message: &[u8], client: IpAddr) -> Reply;
}

/// The bytes of an answer.
#[derive(Debug)]
pub enum Reply {
    Owned(Vec<u8>),
    /// A batch the server keeps, in case the client asks for it again.
    Shared(Arc<MessageBytes>),
}

impl Reply {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned(bytes) => bytes,
            Self::Shared(bytes) => bytes.as_slice(),
        }
    }
}

/// How to run a server.
#[derive(Clone, Debug)]
pub struct Options {
    /// The connections open at a time.
    pub max_connections: u64,
    /// How long a connection may be idle.
    pub keep_alive: Duration,
    /// The longest message.
    pub max_message_bytes: u64,
    /// The PEM files of the certificate and its key, for HTTPS.
    pub tls: Option<(PathBuf, PathBuf)>,
}

/// A server that listens.
#[derive(Debug)]
pub struct HttpServer {
    shared: Arc<Shared>,
    address: SocketAddr,
    listener: Mutex<Option<JoinHandle<()>>>,
}

struct Shared {
    service: Arc<dyn Service>,
    options: Options,
    acceptor: Option<SslAcceptor>,
    stopping: AtomicBool,
    connections: Mutex<Connections>,
    closed: Condvar,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("options", &self.options)
            .field("stopping", &self.stopping)
            .finish_non_exhaustive()
    }
}

/// The open connections, to end the waits of their threads when the server stops.
#[derive(Default)]
struct Connections {
    next_id: u64,
    open: HashMap<u64, TcpStream>,
}

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message.into())
}

fn tls_acceptor(certificate_file: &PathBuf, key_file: &PathBuf) -> Result<SslAcceptor> {
    let build = || {
        let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls_server())?;
        builder.set_certificate_chain_file(certificate_file)?;
        builder.set_private_key_file(key_file, SslFiletype::PEM)?;
        builder.check_private_key()?;
        Ok(builder.build())
    };
    build().map_err(|_: openssl::error::ErrorStack| {
        io_error(format!(
            "Failed to set up TLS for the DuckDB Quack RPC server from certificate {} and key {}",
            certificate_file.display(),
            key_file.display()
        ))
    })
}

impl HttpServer {
    /// Listens at the host and port of `uri`, any free port if that is 0.
    pub fn start(uri: &QuackUri, options: Options, service: Arc<dyn Service>) -> Result<Self> {
        let acceptor = match &options.tls {
            Some((certificate_file, key_file)) => Some(tls_acceptor(certificate_file, key_file)?),
            None => None,
        };
        let bound = TcpListener::bind((uri.host(), uri.port()))
            .and_then(|listener| Ok((listener.local_addr()?, listener)));
        let (address, listener) = bound.map_err(|_| {
            io_error(format!(
                "Failed to bind DuckDB Quack RPC server to {} (address in use, permission denied, or invalid \
                 host/port)",
                uri.http()
            ))
        })?;
        let shared = Arc::new(Shared {
            service,
            options,
            acceptor,
            stopping: AtomicBool::new(false),
            connections: Mutex::default(),
            closed: Condvar::new(),
        });
        let thread = spawn("quack-listen", {
            let shared = Arc::clone(&shared);
            move || shared.listen(&listener)
        })
        .map_err(|error| io_error(format!("Failed to start the DuckDB Quack RPC server: {error}")))?;
        Ok(Self {
            shared,
            address,
            listener: Mutex::new(Some(thread)),
        })
    }

    pub const fn port(&self) -> u16 {
        self.address.port()
    }

    /// Stops accepting connections. Idle ones close now, the others after the request they
    /// are working on. Does not wait, so that a request may stop its own server.
    pub fn stop(&self) {
        if self.shared.stopping.swap(true, Ordering::SeqCst) {
            return;
        }
        // The listener waits in accept: a connection wakes it.
        let host = match self.address.ip() {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            ip => ip,
        };
        let _ = TcpStream::connect_timeout(&SocketAddr::new(host, self.port()), LINGER_TIMEOUT);
        for stream in self.shared.lock().open.values() {
            // The thread's next read finds the end of the connection; it can still write.
            let _ = stream.shutdown(Shutdown::Read);
        }
    }

    /// Stops, and waits for the requests that are worked on, but not longer than `patience`.
    /// Not for a thread of the server itself.
    pub fn drain(&self, patience: Duration) {
        self.stop();
        let connections = self.shared.lock();
        // What the wait ended with makes no difference: `close` is next.
        let _ = self
            .shared
            .closed
            .wait_timeout_while(connections, patience, |connections| !connections.open.is_empty());
    }

    /// Stops, and waits until every thread of the server is done. Not for a thread of the
    /// server itself.
    pub fn close(&self) {
        self.stop();
        let listener = self
            .listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(thread) = listener {
            let _ = thread.join();
        }
        let connections = self.shared.lock();
        let _closed = self
            .shared
            .closed
            .wait_while(connections, |connections| !connections.open.is_empty())
            .unwrap_or_else(PoisonError::into_inner);
    }
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) -> io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name(name.to_owned()).spawn(body)
}

/// Takes a connection off the list when its thread ends, however it ends.
struct OpenConnection {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for OpenConnection {
    fn drop(&mut self) {
        self.shared.lock().open.remove(&self.id);
        self.shared.closed.notify_all();
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Connections> {
        self.connections.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn listen(self: Arc<Self>, listener: &TcpListener) {
        loop {
            let accepted = listener.accept();
            if self.is_stopping() {
                return;
            }
            match accepted {
                Ok((stream, peer)) => self.open(stream, peer.ip()),
                // Such as too many open files: give the others time to close.
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// Gives a connection its thread, or closes it if there are too many.
    fn open(self: &Arc<Self>, stream: TcpStream, peer: IpAddr) {
        let Ok(handle) = stream.try_clone() else {
            return;
        };
        let mut connections = self.lock();
        if connections.open.len() as u64 >= self.options.max_connections {
            return;
        }
        let id = connections.next_id;
        connections.next_id += 1;
        connections.open.insert(id, handle);
        drop(connections);
        let connection = OpenConnection {
            shared: Arc::clone(self),
            id,
        };
        // Without a thread the closure is dropped, and closes the connection.
        let _ = spawn("quack-connection", move || {
            let _ = connection.shared.serve(stream, peer);
        });
    }

    /// Answers the requests of one connection until it ends.
    fn serve(&self, stream: TcpStream, peer: IpAddr) -> io::Result<()> {
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
        stream.set_write_timeout(Some(REQUEST_TIMEOUT))?;
        let socket = match &self.acceptor {
            Some(acceptor) => match acceptor.accept(stream) {
                Ok(stream) => Socket::Tls(Box::new(stream)),
                Err(HandshakeError::SetupFailure(_)) => return Err(io::ErrorKind::Other.into()),
                Err(_) => return Err(io::ErrorKind::ConnectionAborted.into()),
            },
            None => Socket::Plain(stream),
        };
        let mut channel = Channel::new(socket);
        let patience = || Err(io::ErrorKind::TimedOut.into());
        while !self.is_stopping() {
            if channel.buffered().is_empty() {
                let tcp = channel.socket.tcp();
                tcp.set_read_timeout(Some(self.options.keep_alive))?;
                if channel.fill(&patience)? == 0 {
                    break;
                }
                channel.socket.tcp().set_read_timeout(Some(REQUEST_TIMEOUT))?;
            }
            if !self.answer(&mut channel, peer)? {
                break;
            }
        }
        channel.close();
        Ok(())
    }

    /// Answers one request; returns whether the connection stays open.
    fn answer(&self, channel: &mut Channel, peer: IpAddr) -> io::Result<bool> {
        let patience = || Err(io::ErrorKind::TimedOut.into());
        let head = match channel.read_head(&patience) {
            Ok(head) => head,
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return refuse(channel, "400 Bad Request");
            }
            Err(error) => return Err(error),
        };
        let mut words = head.first_line.split(' ');
        let (Some(method), Some(target), Some(version), None) =
            (words.next(), words.next(), words.next(), words.next())
        else {
            return refuse(channel, "400 Bad Request");
        };
        let Ok(framing) = head.framing() else {
            return refuse(channel, "400 Bad Request");
        };
        if head
            .header("expect")
            .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
        {
            channel.send("HTTP/1.1 100 Continue\r\n\r\n", &[], &patience)?;
        }
        let body = match self.read_request_body(channel, framing) {
            Ok(body) => body,
            Err(error) if error.kind() == io::ErrorKind::FileTooLarge => {
                return refuse(channel, "413 Payload Too Large");
            }
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return refuse(channel, "400 Bad Request");
            }
            Err(error) => return Err(error),
        };
        let path = target.split('?').next().unwrap_or_default();
        let (response, reply) = match (method, path) {
            ("POST", "/quack") => (
                ResponseHead::new("200 OK")
                    .header("Access-Control-Allow-Origin", "*")
                    .header("Content-Type", CONTENT_TYPE),
                self.service.handle(&body, peer),
            ),
            ("OPTIONS", "/quack") => (
                ResponseHead::new("204 No Content")
                    .header("Access-Control-Allow-Origin", "*")
                    .header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
                    .header("Access-Control-Allow-Headers", "*"),
                Reply::Owned(Vec::new()),
            ),
            ("GET" | "HEAD", "/") => (
                ResponseHead::new("200 OK").header("Content-Type", "text/plain"),
                Reply::Owned(WELCOME.into()),
            ),
            _ => (ResponseHead::new("404 Not Found"), Reply::Owned(Vec::new())),
        };
        let keep_alive =
            version == "HTTP/1.1" && !head.has_word("connection", "close") && !self.is_stopping();
        let bytes = reply.as_slice();
        let text = response.finish(bytes.len(), keep_alive.then_some(self.options.keep_alive));
        channel.send(&text, if method == "HEAD" { &[] } else { bytes }, &patience)?;
        Ok(keep_alive)
    }

    fn read_request_body(&self, channel: &mut Channel, framing: Option<Framing>) -> io::Result<Vec<u8>> {
        let Some(framing) = framing else {
            return Ok(Vec::new());
        };
        let mut admitted = false;
        let mut limit = |front: &[u8], length: u64| {
            if length > INITIAL_BODY_BYTES {
                admitted = admitted || self.service.admits(front);
                if !admitted || length > self.options.max_message_bytes {
                    return Err(io::ErrorKind::FileTooLarge.into());
                }
            }
            Ok(())
        };
        channel.read_body(framing, &mut limit, &|| Err(io::ErrorKind::TimedOut.into()))
    }
}

/// The status and the headers of a response.
struct ResponseHead(String);

impl ResponseHead {
    fn new(status: &str) -> Self {
        Self(format!("HTTP/1.1 {status}\r\n"))
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        self.0.push_str(name);
        self.0.push_str(": ");
        self.0.push_str(value);
        self.0.push_str("\r\n");
        self
    }

    /// `keep_alive` is how long the connection stays open for the next request, if it does.
    fn finish(self, length: usize, keep_alive: Option<Duration>) -> String {
        let head = self.header("Content-Length", &length.to_string());
        let mut head = match keep_alive {
            Some(timeout) => head.header("Keep-Alive", &format!("timeout={}", timeout.as_secs())),
            None => head.header("Connection", "close"),
        };
        head.0.push_str("\r\n");
        head.0
    }
}

/// Answers a request that was not read to its end, and closes the connection.
fn refuse(channel: &mut Channel, status: &str) -> io::Result<bool> {
    let head = ResponseHead::new(status).finish(0, None);
    channel.send(&head, &[], &|| Err(io::ErrorKind::TimedOut.into()))?;
    let tcp = channel.socket.tcp();
    tcp.shutdown(Shutdown::Write)?;
    // Closing with unread bytes would reset the connection, and the answer be lost.
    tcp.set_read_timeout(Some(LINGER_TIMEOUT))?;
    io::copy(&mut tcp.take(LINGER_BYTES), &mut io::sink())?;
    Ok(false)
}
