//! The HTTP side of a client: one connection to a server, kept open between messages.

use std::fmt;
use std::io;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use openssl::ssl::{HandshakeError, Ssl, SslConnector, SslMethod, SslVerifyMode};
use openssl::x509::X509VerifyResult;
use roastedduck_common::{Error, ErrorKind, Result};

use super::{CONTENT_TYPE, Channel, Framing, Head, Patience, Socket, invalid};
use crate::keys;
use crate::uri::{QuackUri, normalize_fingerprint};

/// How often a waiting request looks whether it was cancelled or is out of time.
const WAIT_SLICE: Duration = Duration::from_millis(100);

/// How long to try to reach a server.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Prepares the TLS session with a host: which certificates to trust, and how to check them.
pub type TlsSetup = Arc<dyn Fn(&str) -> Result<Ssl> + Send + Sync>;

/// Trusts the certificate with one fingerprint and no other. A certificate that a server
/// signed itself cannot pass the usual checks, so these are off (`PinnedHttpsQuackClient`).
pub fn pinned_tls(fingerprint: &str) -> Result<TlsSetup> {
    let failed = |error: openssl::error::ErrorStack| {
        Error::new(ErrorKind::Io, format!("Failed to set up TLS: {error}"))
    };
    let expected = normalize_fingerprint(fingerprint)?;
    let mut builder = SslConnector::builder(SslMethod::tls_client()).map_err(failed)?;
    builder.set_verify_callback(SslVerifyMode::PEER, move |_, context| {
        // Called for each certificate of the chain; the server's own is at depth 0.
        let matches = context
            .chain()
            .and_then(|chain| chain.get(0))
            .is_some_and(|certificate| {
                keys::fingerprint(certificate)
                    .and_then(|actual| normalize_fingerprint(&actual))
                    .is_ok_and(|actual| actual == expected)
            });
        context.set_error(if matches {
            X509VerifyResult::OK
        } else {
            X509VerifyResult::APPLICATION_VERIFICATION
        });
        matches
    });
    let connector = builder.build();
    Ok(Arc::new(move |host| {
        let mut configuration = connector.configure().map_err(failed)?;
        configuration.set_verify_hostname(false);
        configuration.into_ssl(host).map_err(failed)
    }))
}

/// A proxy to reach servers through.
#[derive(Clone)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    /// The `Proxy-Authorization` header.
    pub authorization: Option<String>,
}

impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not the credentials.
        write!(f, "Proxy({}:{})", self.host, self.port)
    }
}

/// Where a server is, and what every request to it needs.
#[derive(Clone)]
pub struct Endpoint {
    pub uri: QuackUri,
    /// Set for HTTPS.
    pub tls: Option<TlsSetup>,
    pub proxy: Option<Proxy>,
    /// Headers of every request (`EXTRA_HTTP_HEADERS` of the secret).
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The headers may hold credentials.
        f.debug_struct("Endpoint")
            .field("uri", &self.uri)
            .field("proxy", &self.proxy)
            .finish_non_exhaustive()
    }
}

/// How long a request may take.
#[derive(Clone, Copy)]
pub struct Limits<'a> {
    pub timeout: Duration,
    /// Whether the query that waits for the request was cancelled.
    pub is_cancelled: &'a dyn Fn() -> bool,
}

impl fmt::Debug for Limits<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Limits({:?})", self.timeout)
    }
}

/// Sends messages to one server, one at a time.
#[derive(Debug)]
pub struct HttpClient {
    endpoint: Arc<Endpoint>,
    channel: Option<Channel>,
}

impl HttpClient {
    pub const fn new(endpoint: Arc<Endpoint>) -> Self {
        Self {
            endpoint,
            channel: None,
        }
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Sends a message and returns the answer.
    ///
    /// A message is never sent twice: a server that was reached may have acted on it. A
    /// connection the server closed while it was idle is noticed before it is used.
    pub fn post(&mut self, message: &[u8], limits: Limits<'_>) -> Result<Vec<u8>> {
        let deadline = Instant::now().checked_add(limits.timeout);
        let patience = || {
            if (limits.is_cancelled)() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(())
        };
        let mut channel = match self.channel.take().filter(is_open) {
            Some(channel) => channel,
            None => self.connect(limits.timeout, &patience)?,
        };
        let (keep_alive, body) = self.exchange(&mut channel, message, &patience)?;
        if keep_alive {
            self.channel = Some(channel);
        }
        Ok(body)
    }

    fn url(&self) -> String {
        format!("{}/quack", self.endpoint.uri.http())
    }

    fn failed(&self, reason: impl fmt::Display) -> Error {
        Error::new(
            ErrorKind::Io,
            format!(
                "Failed to send message: {reason} error for HTTP POST to '{}'",
                self.url()
            ),
        )
    }

    fn transport_error(&self, error: &io::Error, connecting: bool) -> Error {
        match error.kind() {
            io::ErrorKind::Interrupted => Error::new(ErrorKind::Interrupt, "Interrupted!"),
            _ if connecting => self.failed("Could not establish connection"),
            io::ErrorKind::TimedOut => self.failed("Timeout"),
            io::ErrorKind::WriteZero | io::ErrorKind::BrokenPipe => self.failed("Failed to write connection"),
            _ => self.failed("Failed to read connection"),
        }
    }

    fn connect(&self, timeout: Duration, patience: Patience<'_>) -> Result<Channel> {
        let uri = &self.endpoint.uri;
        let connecting = |error: io::Error| self.transport_error(&error, true);
        let proxy = self.endpoint.proxy.as_ref();
        let (host, port) = proxy.map_or((uri.host(), uri.port()), |proxy| {
            (proxy.host.as_str(), proxy.port)
        });
        let tcp = connect_tcp(host, port, timeout.min(CONNECT_TIMEOUT)).map_err(connecting)?;
        let options = tcp
            .set_nodelay(true)
            .and_then(|()| tcp.set_read_timeout(Some(WAIT_SLICE)))
            .and_then(|()| tcp.set_write_timeout(Some(WAIT_SLICE)));
        options.map_err(connecting)?;
        let Some(tls) = &self.endpoint.tls else {
            return Ok(Channel::new(Socket::Plain(tcp)));
        };
        let mut channel = Channel::new(Socket::Plain(tcp));
        if let Some(proxy) = proxy {
            open_tunnel(&mut channel, uri, proxy, patience).map_err(connecting)?;
        }
        let Socket::Plain(tcp) = channel.socket else {
            return Err(Error::internal("Quack: the connection is encrypted already"));
        };
        let mut handshake = tls(uri.host())?.connect(tcp);
        loop {
            match handshake {
                Ok(stream) => return Ok(Channel::new(Socket::Tls(Box::new(stream)))),
                Err(HandshakeError::WouldBlock(unfinished)) => {
                    patience().map_err(connecting)?;
                    handshake = unfinished.handshake();
                }
                Err(HandshakeError::Failure(failure)) => {
                    return Err(self.handshake_error(failure.ssl().verify_result()));
                }
                Err(HandshakeError::SetupFailure(_)) => {
                    return Err(self.handshake_error(X509VerifyResult::OK));
                }
            }
        }
    }

    fn handshake_error(&self, result: X509VerifyResult) -> Error {
        if result == X509VerifyResult::OK {
            return self.failed("SSL connection");
        }
        if self.endpoint.uri.fingerprint().is_some() {
            return Error::new(
                ErrorKind::Io,
                format!(
                    "Failed to send message: the certificate presented by {} does not match the pinned \
                     ssl_fingerprint",
                    self.endpoint.uri.http()
                ),
            );
        }
        self.failed("SSL server verification failed")
    }

    /// Sends one request and reads its answer. Returns whether the connection may be used
    /// for another.
    fn exchange(
        &self,
        channel: &mut Channel,
        message: &[u8],
        patience: Patience<'_>,
    ) -> Result<(bool, Vec<u8>)> {
        let broken = |error: io::Error| self.transport_error(&error, false);
        let head = self.request_head(message.len());
        channel.send(&head, message, patience).map_err(broken)?;
        let (status, head) = loop {
            let head = channel.read_head(patience).map_err(broken)?;
            let status = status_code(&head).map_err(broken)?;
            // An interim response announces another one.
            if !(100..200).contains(&status) {
                break (status, head);
            }
        };
        let framing = head.framing().map_err(broken)?.unwrap_or(Framing::UntilClose);
        let body = channel
            .read_body(framing, &mut |_, _| Ok(()), patience)
            .map_err(broken)?;
        if status != 200 {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "Failed to send message: HTTP {status} for HTTP POST to '{}'",
                    self.url()
                ),
            ));
        }
        let keep_alive = framing != Framing::UntilClose
            && head.first_line.starts_with("HTTP/1.1")
            && !head.has_word("connection", "close");
        Ok((keep_alive, body))
    }

    fn request_head(&self, length: usize) -> String {
        let endpoint = &self.endpoint;
        let forward = endpoint.proxy.as_ref().filter(|_| endpoint.tls.is_none());
        // A proxy that is not a tunnel needs the whole address.
        let target = if forward.is_some() {
            self.url()
        } else {
            "/quack".to_owned()
        };
        let mut head = format!(
            "POST {target} HTTP/1.1\r\nHost: {}\r\nAccept: */*\r\nContent-Length: {length}\r\nContent-Type: \
             {CONTENT_TYPE}\r\n",
            endpoint.uri.authority()
        );
        if let Some(authorization) = forward.and_then(|proxy| proxy.authorization.as_ref()) {
            push_header(&mut head, "Proxy-Authorization", authorization);
        }
        for (name, value) in &endpoint.headers {
            push_header(&mut head, name, value);
        }
        head.push_str("\r\n");
        head
    }
}

/// Adds a header, without the line ends that would start another.
fn push_header(head: &mut String, name: &str, value: &str) {
    let clean = |text: &str| text.replace(['\r', '\n'], "");
    head.push_str(&clean(name));
    head.push_str(": ");
    head.push_str(&clean(value));
    head.push_str("\r\n");
}

fn status_code(head: &Head) -> io::Result<u16> {
    let status = head.first_line.split(' ').nth(1);
    status
        .and_then(|status| status.parse().ok())
        .ok_or_else(|| invalid("the response has no status"))
}

/// Connects to the first address of the host that answers.
fn connect_tcp(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let mut result = Err(io::ErrorKind::NotFound.into());
    for address in (host, port).to_socket_addrs()? {
        result = TcpStream::connect_timeout(&address, timeout);
        if result.is_ok() {
            break;
        }
    }
    result
}

/// Asks a proxy for a tunnel to the server (`CONNECT`).
fn open_tunnel(
    channel: &mut Channel,
    uri: &QuackUri,
    proxy: &Proxy,
    patience: Patience<'_>,
) -> io::Result<()> {
    let authority = uri.authority();
    let mut head = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(authorization) = &proxy.authorization {
        push_header(&mut head, "Proxy-Authorization", authorization);
    }
    head.push_str("\r\n");
    channel.send(&head, &[], patience)?;
    let response = channel.read_head(patience)?;
    if !(200..300).contains(&status_code(&response)?) || !channel.buffered().is_empty() {
        return Err(invalid("the proxy opened no tunnel"));
    }
    Ok(())
}

/// Whether an idle connection can still be used: nothing to read means that it is neither
/// closed nor out of step.
fn is_open(channel: &Channel) -> bool {
    let tcp = channel.socket.tcp();
    if !channel.buffered().is_empty() || tcp.set_nonblocking(true).is_err() {
        return false;
    }
    let idle = matches!(tcp.peek(&mut [0]), Err(error) if error.kind() == io::ErrorKind::WouldBlock);
    tcp.set_nonblocking(false).is_ok() && idle
}
