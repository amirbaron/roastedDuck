//! The HTTP side of a client: one connection to a server, kept open between messages.

use std::fmt;
use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use openssl::ssl::{ErrorCode, HandshakeError, Ssl, SslConnector, SslMethod, SslVerifyMode};
use openssl::x509::X509VerifyResult;
use roastedduck_common::{Error, ErrorKind, Result};

use super::{CONTENT_TYPE, Channel, Framing, Head, Patience, Socket, invalid};
use crate::keys;
use crate::uri::{QuackUri, normalize_fingerprint};

/// How often a waiting request looks whether it was cancelled or is out of time.
const WAIT_SLICE: Duration = Duration::from_millis(100);

/// The longest time before its end at which an idle connection is not used any more. A message that
/// meets the end of its connection on the way may or may not have been read.
const IDLE_MARGIN: Duration = Duration::from_secs(1);

/// The waits before a message goes again to a server that has too many connections.
const RETRY_WAITS: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(400),
    Duration::from_millis(1600),
];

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

/// The answer to a request.
struct Answer {
    status: u16,
    head: Head,
    /// Whether the connection may be used for another request.
    keep_alive: bool,
    body: Vec<u8>,
}

impl Answer {
    /// Whether the server, or a proxy before it, says that it has no room for the message now. That
    /// is no promise: a proxy may say so after the server got the message.
    const fn is_refusal(&self) -> bool {
        matches!(self.status, 429 | 503)
    }

    fn reason(&self) -> &str {
        self.head.first_line.splitn(3, ' ').nth(2).unwrap_or_default()
    }

    /// How long the server lets the connection be idle, if it tells.
    fn idle_limit(&self) -> Option<Duration> {
        let mut parameters = self.head.values("keep-alive").flat_map(|value| value.split(','));
        let seconds = parameters.find_map(|parameter| parameter.trim().strip_prefix("timeout="))?;
        seconds.parse().ok().map(Duration::from_secs)
    }
}

/// What can go wrong with a request.
#[derive(Clone, Copy)]
enum Problem {
    UnknownHost,
    UnknownProxy,
    Connect,
    Handshake,
    Certificate,
    Timeout,
    Send,
    Receive,
    /// The server closed the connection without an answer.
    NoAnswer,
    PartialAnswer,
    /// The answer is not HTTP.
    BadAnswer,
}

impl Problem {
    fn of(error: &io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut => Self::Timeout,
            io::ErrorKind::WriteZero | io::ErrorKind::BrokenPipe => Self::Send,
            io::ErrorKind::UnexpectedEof => Self::PartialAnswer,
            io::ErrorKind::InvalidData => Self::BadAnswer,
            _ => Self::Receive,
        }
    }

    /// The words of curl, which DuckDB's httpfs uses.
    const fn httpfs(self) -> &'static str {
        match self {
            Self::UnknownHost => "Could not resolve hostname",
            Self::UnknownProxy => "Could not resolve proxy name",
            Self::Connect => "Could not connect to server",
            Self::Handshake => "SSL connect error",
            Self::Certificate => "SSL peer certificate or SSH remote key was not OK",
            Self::Timeout => "Timeout was reached",
            Self::Send => "Failed sending data to the peer",
            Self::Receive => "Failure when receiving data from the peer",
            Self::NoAnswer => "Server returned nothing (no headers, no data)",
            Self::PartialAnswer => "Transferred a partial file",
            Self::BadAnswer => "Weird server reply",
        }
    }

    /// The words of httplib, which DuckDB uses for a pinned certificate.
    const fn pinned(self) -> &'static str {
        match self {
            Self::UnknownHost | Self::UnknownProxy | Self::Connect => "Could not establish connection",
            Self::Handshake => "SSL connection failed",
            Self::Certificate => "SSL server verification failed",
            Self::Send => "Failed to write connection",
            Self::Timeout | Self::Receive | Self::NoAnswer | Self::PartialAnswer | Self::BadAnswer => {
                "Failed to read connection"
            }
        }
    }
}

/// Why a request has no answer.
enum Failure {
    /// The server closed the connection before the first byte of an answer, as it does with a
    /// connection above its limit.
    Unanswered {
        error: Error,
        /// Whether some of the message went out. The server may have acted on it then, whatever
        /// happened to the connection.
        was_sent: bool,
    },
    Other(Error),
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Other(error)
    }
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

/// How long a request may take, and who looks at it.
#[derive(Clone, Copy)]
pub struct Limits<'a> {
    pub timeout: Duration,
    /// Whether it makes no difference if the server gets the message twice. Any other is sent once.
    pub is_repeatable: bool,
    /// Whether the query that waits for the request was cancelled.
    pub is_cancelled: &'a dyn Fn() -> bool,
    /// Told about every request that went out, for a log.
    pub observer: Option<&'a dyn Fn(Observed<'_>)>,
}

impl fmt::Debug for Limits<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Limits({:?})", self.timeout)
    }
}

/// A request that went out, and the head of its answer.
#[derive(Debug)]
pub struct Observed<'a> {
    pub started: SystemTime,
    pub clock: Instant,
    pub answer: Result<&'a AnswerHead, &'a Error>,
}

/// The head of an answer.
#[derive(Debug)]
pub struct AnswerHead {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
}

/// A connection that waits for the next message.
#[derive(Debug)]
struct IdleChannel {
    channel: Channel,
    /// When to stop using it, if the server said when it closes it.
    use_until: Option<Instant>,
}

impl IdleChannel {
    fn new(channel: Channel, limit: Option<Duration>) -> Self {
        // The server's clock started a moment ago.
        let time = limit.map(|limit| limit.saturating_sub(IDLE_MARGIN.min(limit / 2)));
        Self {
            channel,
            use_until: time.and_then(|time| Instant::now().checked_add(time)),
        }
    }

    /// The connection, if a message will still find it open.
    fn usable(self) -> Option<Channel> {
        let is_over = self.use_until.is_some_and(|end| Instant::now() >= end);
        (!is_over && is_open(&self.channel)).then_some(self.channel)
    }
}

/// Sends messages to one server, one at a time.
#[derive(Debug)]
pub struct HttpClient {
    endpoint: Arc<Endpoint>,
    idle: Option<IdleChannel>,
}

impl HttpClient {
    pub const fn new(endpoint: Arc<Endpoint>) -> Self {
        Self { endpoint, idle: None }
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Sends a message and returns the answer.
    ///
    /// If the server says that it has no room, or closes the connection without a word, a message is
    /// sent again only if it may arrive twice, or if none of it went out. Curl, which DuckDB uses,
    /// also sends the others again over a connection that was in use before, although the server may
    /// have acted on them.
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
        let mut waits = RETRY_WAITS.into_iter();
        loop {
            let started = (SystemTime::now(), Instant::now());
            let answer = self.try_post(message, limits.timeout, &patience);
            observe(started, answer.as_ref(), limits);
            let may_repeat = match &answer {
                Ok(answer) => limits.is_repeatable && answer.is_refusal(),
                Err(Failure::Unanswered { was_sent, .. }) => limits.is_repeatable || !was_sent,
                Err(Failure::Other(_)) => false,
            };
            if let Some(wait) = waits.next().filter(|_| may_repeat) {
                self.pause(wait, &patience)?;
                continue;
            }
            return match answer {
                Ok(answer) => self.check_status(answer),
                Err(Failure::Unanswered { error, .. } | Failure::Other(error)) => Err(error),
            };
        }
    }

    fn try_post(
        &mut self,
        message: &[u8],
        timeout: Duration,
        patience: Patience<'_>,
    ) -> Result<Answer, Failure> {
        let mut channel = match self.idle.take().and_then(IdleChannel::usable) {
            Some(channel) => channel,
            None => self.connect(timeout, patience)?,
        };
        let answer = self.exchange(&mut channel, message, patience)?;
        if answer.keep_alive {
            self.idle = Some(IdleChannel::new(channel, answer.idle_limit()));
        }
        Ok(answer)
    }

    fn check_status(&self, answer: Answer) -> Result<Vec<u8>> {
        if answer.status == 200 {
            return Ok(answer.body);
        }
        let (status, url) = (answer.status, self.url());
        Err(failed(if self.is_pinned() {
            format!("HTTP {status} for HTTP POST to '{url}'")
        } else if matches!(status, 408 | 418 | 429 | 500..600) && !matches!(status, 501 | 505 | 511) {
            // The statuses after which httpfs tries again (`HTTPUtil::IsRetryableStatus`).
            format!("HTTP Error: Request returned HTTP {status} for HTTP POST to '{url}'")
        } else {
            answer.reason().to_owned()
        }))
    }

    /// Waits before another try.
    fn pause(&self, wait: Duration, patience: Patience<'_>) -> Result<()> {
        let end = Instant::now() + wait;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(WAIT_SLICE));
            patience().map_err(|error| self.transport_error(&error, Problem::NoAnswer))?;
        }
    }

    fn url(&self) -> String {
        format!("{}/quack", self.endpoint.uri.http())
    }

    /// Whether the client trusts one certificate only, for which DuckDB has another HTTP client
    /// with other messages (`PinnedHttpsQuackClient`).
    fn is_pinned(&self) -> bool {
        self.endpoint.uri.ssl() && self.endpoint.uri.fingerprint().is_some()
    }

    fn problem(&self, problem: Problem) -> Error {
        let (kind, reason) = if self.is_pinned() {
            ("", problem.pinned())
        } else {
            ("IO Error: ", problem.httpfs())
        };
        failed(format!("{kind}{reason} error for HTTP POST to '{}'", self.url()))
    }

    /// `otherwise` is the problem unless the query was cancelled or the time is over.
    fn transport_error(&self, error: &io::Error, otherwise: Problem) -> Error {
        match error.kind() {
            io::ErrorKind::Interrupted => Error::new(ErrorKind::Interrupt, "Interrupted!"),
            io::ErrorKind::TimedOut => self.problem(Problem::Timeout),
            _ => self.problem(otherwise),
        }
    }

    fn connect(&self, timeout: Duration, patience: Patience<'_>) -> Result<Channel, Failure> {
        let uri = &self.endpoint.uri;
        let connecting = |error: io::Error| self.transport_error(&error, Problem::Connect);
        let proxy = self.endpoint.proxy.as_ref();
        let (host, port) = proxy.map_or((uri.host(), uri.port()), |proxy| {
            (proxy.host.as_str(), proxy.port)
        });
        let addresses = (host, port).to_socket_addrs().map_err(|_| {
            self.problem(if proxy.is_some() {
                Problem::UnknownProxy
            } else {
                Problem::UnknownHost
            })
        })?;
        let tcp = connect_tcp(addresses, timeout.min(CONNECT_TIMEOUT)).map_err(connecting)?;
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
            return Err(Error::internal("Quack: the connection is encrypted already").into());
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
                    let error = self.handshake_error(failure.ssl().verify_result());
                    let is_closed = failure.error().io_error().is_some_and(is_closed)
                        || failure.error().code() == ErrorCode::ZERO_RETURN;
                    return Err(if is_closed {
                        Failure::Unanswered {
                            error,
                            was_sent: false,
                        }
                    } else {
                        Failure::Other(error)
                    });
                }
                Err(HandshakeError::SetupFailure(_)) => {
                    return Err(self.handshake_error(X509VerifyResult::OK).into());
                }
            }
        }
    }

    fn handshake_error(&self, result: X509VerifyResult) -> Error {
        if result == X509VerifyResult::OK {
            return self.problem(Problem::Handshake);
        }
        if self.is_pinned() {
            return failed(format!(
                "the certificate presented by {} does not match the pinned ssl_fingerprint",
                self.endpoint.uri.http()
            ));
        }
        self.problem(Problem::Certificate)
    }

    /// Sends one request and reads its answer.
    fn exchange(
        &self,
        channel: &mut Channel,
        message: &[u8],
        patience: Patience<'_>,
    ) -> Result<Answer, Failure> {
        let broken = |error: io::Error| self.transport_error(&error, Problem::of(&error));
        let unanswered = || Failure::Unanswered {
            error: self.problem(Problem::NoAnswer),
            was_sent: true,
        };
        let head = self.request_head(message.len());
        let sent = channel.send(&head, message, patience);
        match sent {
            // A server may refuse a message that it does not read to its end.
            Err(error) if !is_closed(&error) => return Err(broken(error).into()),
            _ => {}
        }
        match channel.fill(patience) {
            Ok(0) => return Err(unanswered()),
            Err(error) if is_closed(&error) => return Err(unanswered()),
            Err(error) => return Err(broken(error).into()),
            Ok(_) => {}
        }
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
        let keep_alive = framing != Framing::UntilClose
            && head.first_line.starts_with("HTTP/1.1")
            && !head.has_word("connection", "close");
        Ok(Answer {
            status,
            head,
            keep_alive,
            body,
        })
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
fn connect_tcp(addresses: impl Iterator<Item = SocketAddr>, timeout: Duration) -> io::Result<TcpStream> {
    let mut result = Err(io::ErrorKind::NotFound.into());
    for address in addresses {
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

/// Whether an error means that the other side closed the connection.
fn is_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::WriteZero
    )
}

/// Tells the observer of a request what came of it.
fn observe(started: (SystemTime, Instant), answer: Result<&Answer, &Failure>, limits: Limits<'_>) {
    let Some(observer) = limits.observer else {
        return;
    };
    let head = answer.map(|answer| AnswerHead {
        status: answer.status,
        reason: answer.reason().to_owned(),
        headers: answer.head.headers.clone(),
    });
    observer(Observed {
        started: started.0,
        clock: started.1,
        answer: head.as_ref().map_err(|failure| match failure {
            Failure::Unanswered { error, .. } | Failure::Other(error) => error,
        }),
    });
}

fn failed(reason: impl fmt::Display) -> Error {
    Error::new(ErrorKind::Io, format!("Failed to send message: {reason}"))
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
