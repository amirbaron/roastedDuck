//! Sending one request: over a connection of the database, along redirects, and again after
//! failures that may pass (`HTTPUtil::RunRequestWithRetry` and the client of HTTPFS).
use std::io::{self, Read};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime};

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::FunctionClient;
use ureq::http::{HeaderMap, Method, StatusCode};

use crate::body::Body;
use crate::freshness::Exchange;
use crate::logging::{self, HttpLogger, Reply};
use crate::parameters::{Header, Parameters, has_header};
use crate::retry::{Budget, Decision, Quotas};
use crate::transport::{self, Transports};
use crate::{extension_headers, failure_reason, io_error, redirect, s3};

pub(crate) struct Request<'a> {
    pub method: Method,
    pub url: &'a str,
    /// The path that must be allowed when access to files is restricted; `url` if there is none.
    pub access: Option<&'a str>,
    pub headers: Vec<Header>,
    pub body: &'a [u8],
}

impl Request<'_> {
    /// Scheme, host and port: the host whose retries are counted together.
    fn origin(&self) -> &str {
        let authority = self.url.find("://").map_or(0, |scheme| scheme + 3);
        let path = self.url[authority..].find(['/', '?', '#']);
        &self.url[..path.map_or(self.url.len(), |path| authority + path)]
    }
}

/// Why a request has no usable answer.
#[derive(Clone, Debug)]
pub(crate) enum Problem {
    /// The connection failed; the text says how.
    Connection(String),
    /// The receiver refused the response.
    Refused(Error),
    /// The server kept answering with a status that asks to try again.
    Status,
}

#[derive(Debug, Default)]
pub(crate) struct Response {
    /// What was asked for.
    method: Method,
    url: String,
    /// Zero without an answer.
    pub status: u16,
    pub reason: String,
    pub headers: HeaderMap,
    /// The header lines as the server sent them.
    lines: Vec<(String, Vec<u8>)>,
    /// The body, unless the receiver of the request read it.
    pub body: Vec<u8>,
    pub problem: Option<Problem>,
    /// Whether retries stopped because the host keeps failing.
    exhausted_host: Option<String>,
    /// Seconds until the first byte arrived, and until the last.
    pub first_byte: f64,
    pub total: f64,
    /// Bytes of the body.
    pub received: u64,
    pub exchange: Option<Exchange>,
}

impl Response {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name)?.to_str().ok()
    }

    pub(crate) fn number(&self, name: &str) -> Option<u64> {
        self.header(name)?.trim().parse().ok()
    }

    pub(crate) fn succeeded(&self) -> bool {
        self.problem.is_none() && (matches!(self.status, 200..=299 | 304))
    }

    /// `error` with what the server answered (`HTTPException`).
    pub(crate) fn attach_to(&self, error: Error) -> Error {
        let lines = self
            .lines
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_slice()));
        error.with_http_response(self.status, self.body.as_slice(), lines, self.reason.as_str())
    }

    /// Why there is no answer, if the connection failed.
    pub(crate) fn connection_failure(&self) -> Option<String> {
        match &self.problem {
            Some(Problem::Connection(reason)) => Some(format!("{reason}{}", self.quota_note())),
            _ => None,
        }
    }

    fn quota_note(&self) -> String {
        self.exhausted_host.as_ref().map_or_else(String::new, |host| {
            format!(" (retry quota for '{host}' exhausted: requests to this host keep failing)")
        })
    }

    /// The response of a request that succeeded or failed for good, or else the error DuckDB
    /// raises for the request.
    pub(crate) fn or_error(mut self) -> Result<Self> {
        let note = self.quota_note();
        let (method, url) = (&self.method, &self.url);
        match self.problem.take() {
            None => Ok(self),
            Some(Problem::Refused(error)) => Err(error.with_message_suffix(&note)),
            Some(Problem::Connection(reason)) => Err(io_error(format!(
                "{reason} error for HTTP {method} to '{url}'{note}"
            ))),
            Some(Problem::Status) => Err(self.attach_to(Error::new(
                ErrorKind::Http,
                format!(
                    "Request returned HTTP {} for HTTP {method} to '{url}'{note}",
                    self.status
                ),
            ))),
        }
    }
}

/// The error for an answer that says that the request failed (`GetHTTPStatusError`).
pub(crate) fn status_error(
    response: &Response,
    method: &Method,
    operation: &str,
    url: &str,
    details: &str,
) -> Error {
    let reason = StatusCode::from_u16(response.status).map_or("", canonical_reason);
    response.attach_to(Error::new(
        ErrorKind::Http,
        format!(
            "HTTP {method} error {operation} '{url}' (HTTP {} {reason}){details}",
            response.status
        ),
    ))
}

/// Takes the response to a `GET` as it arrives. A successful one has its body in the reader,
/// a failed one has it in the response. It is called again for each attempt.
pub(crate) type Receiver<'a> = dyn FnMut(&Response, &mut dyn Read) -> Result<()> + 'a;

/// Which counters of the query a request belongs to.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Statistics {
    Http,
    /// Azure's, if `azure_http_stats` is on.
    Azure(bool),
}

/// Who sends requests: the client they are counted and logged for, and its connections.
#[derive(Clone, Debug)]
pub(crate) struct Session {
    transports: Arc<Transports>,
    client: Option<Weak<FunctionClient>>,
    pub logger: Option<HttpLogger>,
    pub statistics: Statistics,
}

/// A response whose body is still to be read, or the failure of the connection.
pub(crate) type Raw = std::result::Result<ureq::http::Response<Body>, ureq::Error>;

struct Sent {
    result: Raw,
    /// The headers of the request as they went out.
    headers: Vec<Header>,
    started: SystemTime,
    clock: Instant,
}

impl Session {
    pub(crate) fn current() -> Self {
        Self {
            transports: Transports::current(),
            client: roastedduck_function::file_system::opener()
                .as_ref()
                .map(Arc::downgrade),
            logger: HttpLogger::current(),
            statistics: Statistics::Http,
        }
    }

    /// Closes the idle connections of the database.
    pub(crate) fn invalidate_connections(&self) {
        self.transports.invalidate();
    }

    fn client(&self) -> Option<Arc<FunctionClient>> {
        roastedduck_function::file_system::opener().or_else(|| self.client.as_ref()?.upgrade())
    }

    /// Sends `request` until it has an answer that is worth keeping or `budget` is spent. Only
    /// an error that has nothing to do with the request is returned as one; the caller finds
    /// all others in the response.
    pub(crate) fn send(
        &self,
        parameters: &Parameters,
        request: &Request<'_>,
        budget: &mut Budget,
        mut receiver: Option<&mut Receiver<'_>>,
    ) -> Result<Response> {
        if roastedduck_function::file_system::opener().is_some() {
            roastedduck_function::file_system::verify_can_request(request.access.unwrap_or(request.url))?;
        }
        budget.bind(Quotas::of(request.origin()));
        let mut response = Response::default();
        budget.run(|_| {
            response = self.exchange(parameters, request, receiver.as_deref_mut())?;
            Ok(decide(&request.method, &mut response))
        })?;
        response.method = request.method.clone();
        request.url.clone_into(&mut response.url);
        budget.record(response.succeeded());
        if response.problem.is_some() && budget.quota_exhausted() {
            response.exhausted_host = Some(request.origin().to_owned());
        }
        Ok(response)
    }

    /// One attempt.
    fn exchange(
        &self,
        parameters: &Parameters,
        request: &Request<'_>,
        receiver: Option<&mut Receiver<'_>>,
    ) -> Result<Response> {
        let mut sent = self.dispatch(parameters, request)?;
        let httplib = parameters.route.httplib;
        let mut response = match &mut sent.result {
            Ok(answer) => Response::of(answer, httplib),
            Err(error) => Response {
                problem: Some(Problem::Connection(failure_reason(error, request.url, httplib))),
                ..Response::default()
            },
        };
        response.first_byte = sent.clock.elapsed().as_secs_f64();
        response.exchange = Some(Exchange {
            sent: sent.started,
            received: SystemTime::now(),
        });
        if let Ok(answer) = &mut sent.result {
            let limit = Duration::from_secs(parameters.timeout);
            let mut body = Watched::new(answer.body_mut().as_reader(), limit);
            let mut refusal = Ok(());
            match receiver {
                Some(receiver) if (200..300).contains(&response.status) => {
                    refusal = receiver(&response, &mut body);
                }
                Some(receiver) => {
                    let mut content = Vec::new();
                    let complete = body.read_to_end(&mut content).is_ok();
                    if response.status >= 400 {
                        response.body = content;
                    }
                    if complete {
                        refusal = receiver(&response, &mut io::empty());
                    }
                }
                None if request.method == Method::HEAD => {}
                None => {
                    let _ = body.read_to_end(&mut response.body);
                }
            }
            response.received = body.received;
            if let Some(error) = &body.failure {
                response.problem = Some(Problem::Connection(transfer_failure(error, httplib)));
            } else if let Err(error) = refusal {
                if !matches!(error.kind(), ErrorKind::Io | ErrorKind::Http) {
                    return Err(error);
                }
                response.problem = Some(Problem::Refused(error));
            }
        }
        response.total = sent.clock.elapsed().as_secs_f64();
        if let Some(logger) = &self.logger {
            let reply = match &response.problem {
                Some(Problem::Connection(reason)) => Reply::Failure(reason),
                _ => Reply::Answer {
                    status: response.status,
                    reason: &response.reason,
                    headers: &response.lines,
                },
            };
            logger.record(&logged(request, &sent), reply);
        }
        Ok(response)
    }

    /// Sends `request` until the answer is worth keeping, and returns it with its body unread.
    /// Statuses are the caller's to judge.
    pub(crate) fn call(&self, parameters: &Parameters, request: &Request<'_>) -> Result<Raw> {
        let mut result = Err(ureq::Error::ConnectionFailed);
        Budget::new(parameters.retry).run(|_| {
            let sent = self.dispatch(parameters, request)?;
            self.log(request, &sent);
            let decision = match &sent.result {
                Err(_) => Decision::Transient,
                Ok(answer) => match answer.status().as_u16() {
                    429 | 503 => {
                        let wait = answer.headers().get("retry-after");
                        Decision::Throttled(wait.and_then(|wait| Some(wait.to_str().ok()?.to_owned())))
                    }
                    408 | 418 | 500 | 504 => Decision::Retry,
                    _ => Decision::Finish,
                },
            };
            result = sent.result;
            Ok(decision)
        })?;
        Ok(result)
    }

    fn log(&self, request: &Request<'_>, sent: &Sent) {
        let Some(logger) = &self.logger else {
            return;
        };
        let text;
        let reply = match &sent.result {
            Ok(answer) => Reply::Answer {
                status: answer.status().as_u16(),
                reason: canonical_reason(answer.status()),
                headers: answer
                    .extensions()
                    .get::<ureq_proto::OriginalResponseMetadata>()
                    .map(|metadata| metadata.headers.as_slice())
                    .unwrap_or_default(),
            },
            Err(error) => {
                text = error.to_string();
                Reply::Failure(&text)
            }
        };
        logger.record(&logged(request, sent), reply);
    }

    /// Sends `request` once, along redirects.
    fn dispatch(&self, parameters: &Parameters, request: &Request<'_>) -> Result<Sent> {
        let client = self.client();
        let permit = self.transports.admit(client.as_deref())?;
        let agent = self.transports.agent(&parameters.route, request.url)?;
        let mut headers = request.headers.clone();
        if (!request.body.is_empty() || matches!(request.method, Method::POST | Method::PUT))
            && !has_header(&headers, "Content-Type")
            && matches!(self.statistics, Statistics::Http)
        {
            headers.push(("Content-Type".into(), "application/octet-stream".into()));
        }
        if let Some(client) = &client {
            let (method, length) = (request.method.as_str(), request.body.len() as u64);
            match self.statistics {
                Statistics::Http => client.record_http_request(method, length),
                Statistics::Azure(true) => client.record_azure_http_request(method, length),
                Statistics::Azure(false) => {}
            }
        }
        let started = SystemTime::now();
        let clock = Instant::now();
        let origin = request.origin();
        let (answer, connected) = follow(&agent, parameters, request, &headers);
        if parameters.route.keep && !parameters.route.httplib {
            log_connection(client.as_deref(), origin, connected)?;
        }
        let counts = matches!(self.statistics, Statistics::Http);
        if let (Ok(answer), Some(client), Statistics::Azure(true)) = (&answer, &client, self.statistics)
            && request.method != Method::HEAD
        {
            let length = answer.headers().get("content-length");
            let length = length.and_then(|value| value.to_str().ok()?.parse().ok());
            client.record_azure_http_received(length.unwrap_or(0));
        }
        let counted = client.as_ref().filter(|_| counts);
        Ok(Sent {
            result: answer.map(|answer| answer.map(|body| Body::new(body, counted, permit))),
            headers,
            started,
            clock,
        })
    }
}

fn logged<'a>(request: &'a Request<'_>, sent: &'a Sent) -> logging::Sent<'a> {
    logging::Sent {
        method: request.method.as_str(),
        url: request.url,
        headers: &sent.headers,
        body_length: request.body.len(),
        started: sent.started,
        elapsed: sent.clock.elapsed(),
    }
}

/// `connection_cache_hit` and `connection_cache_miss` (`HTTPFSInfoLogType`).
fn log_connection(client: Option<&FunctionClient>, origin: &str, connected: bool) -> Result<()> {
    use roastedduck_function::logging::{LogLevel, LogScope};
    let Some(logger) = client.and_then(FunctionClient::logger) else {
        return Ok(());
    };
    if !logger.should_log(LogScope::Connection, "HTTPFSInfo", LogLevel::Info) {
        return Ok(());
    }
    let event = if connected {
        "connection_cache_miss"
    } else {
        "connection_cache_hit"
    };
    logger.write_log(
        LogScope::Connection,
        "HTTPFSInfo",
        LogLevel::Info,
        &format!("{{\"type\":\"{event}\",\"host\":\"{origin}\"}}"),
    )
}

/// How many redirects curl follows, and how many the deprecated client does.
const MOST_REDIRECTS: usize = 30;
const MOST_REDIRECTS_HTTPLIB: usize = 20;

/// Sends one request and those its redirects ask for. Also tells whether the first of them
/// opened a connection.
fn follow(
    agent: &ureq::Agent,
    parameters: &Parameters,
    request: &Request<'_>,
    headers: &[Header],
) -> (Answer, bool) {
    let mut connected = None;
    let mut transmit = |method: &Method, url: &str, headers: &[Header], body: &[u8]| {
        let send = || transmit(agent, parameters.timeout, method, url, headers, body);
        let (answer, opened) = transport::observe_connection(send);
        connected.get_or_insert(opened);
        answer
    };
    let answer = follow_with(&mut transmit, parameters, request, headers);
    (answer, connected.unwrap_or(false))
}

type Answer = std::result::Result<ureq::http::Response<ureq::Body>, ureq::Error>;

fn follow_with(
    transmit: &mut dyn FnMut(&Method, &str, &[Header], &[u8]) -> Answer,
    parameters: &Parameters,
    request: &Request<'_>,
    headers: &[Header],
) -> Answer {
    let httplib = parameters.route.httplib;
    let most = if httplib {
        MOST_REDIRECTS_HTTPLIB
    } else {
        MOST_REDIRECTS
    };
    let mut url = std::borrow::Cow::Borrowed(request.url);
    let mut headers = std::borrow::Cow::Borrowed(headers);
    let mut method = request.method.clone();
    let mut body = request.body;
    for _ in 0..=most {
        // DuckDB accepts literal spaces in paths. Escapes stay as they are.
        let answer = transmit(&method, &url.replace(' ', "%20"), &headers, body)?;
        let status = answer.status().as_u16();
        let location = answer
            .headers()
            .get("location")
            .and_then(|location| location.to_str().ok());
        let Some(location) = location.filter(|location| {
            parameters.follows_redirects
                && !location.is_empty()
                && matches!(status, 301 | 302 | 303 | 307 | 308)
        }) else {
            return Ok(answer);
        };
        let next = redirect::resolve(&url, location)
            .map_err(|error| ureq::Error::BadUri(error.raw_message().into_owned()))?;
        if redirect::changes_to_get(status, method.as_str(), httplib) {
            method = Method::GET;
            body = &[];
            headers.to_mut().retain(|(name, _)| {
                !name.eq_ignore_ascii_case("content-length") && !name.eq_ignore_ascii_case("content-type")
            });
        }
        if !redirect::same_origin(&url, &next) {
            headers.to_mut().retain(|(name, _)| !is_credential(name));
        }
        url = next.into();
    }
    Err(ureq::Error::TooManyRedirects)
}

/// Whether a header is only for the host it was meant for. Curl keeps back the first two; the
/// tokens and keys of S3 and GCS are as secret.
fn is_credential(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "authorization" | "cookie")
        || name.starts_with("x-amz-")
        || name.starts_with("x-goog-")
}

fn transmit(
    agent: &ureq::Agent,
    timeout: u64,
    method: &Method,
    url: &str,
    headers: &[Header],
    body: &[u8],
) -> Answer {
    let mut request = ureq::http::Request::builder().method(method).uri(url);
    for (name, value) in headers {
        request = request.header(name.as_str(), value.as_str());
    }
    // As with curl, zero seconds stand for its own limit to connect and for none afterwards.
    let connect = Duration::from_secs(if timeout == 0 { 300 } else { timeout });
    let stall = (timeout != 0).then(|| Duration::from_secs(timeout));
    macro_rules! run {
        ($body:expr) => {{
            let request = agent
                .configure_request(request.body($body)?)
                .timeout_connect(Some(connect))
                .timeout_per_read(stall)
                .timeout_per_write(stall)
                .build();
            agent.run(request)
        }};
    }
    if matches!(*method, Method::POST | Method::PUT | Method::PATCH) {
        run!(body)
    } else {
        run!(())
    }
}

fn canonical_reason(status: StatusCode) -> &'static str {
    status.canonical_reason().unwrap_or_default()
}

/// The reason and the header lines of an answer, as DuckDB's HTTP client hands them over.
pub(crate) fn received<B>(
    answer: &mut ureq::http::Response<B>,
    httplib: bool,
) -> (String, Vec<(String, Vec<u8>)>) {
    let metadata = answer
        .extensions_mut()
        .remove::<ureq_proto::OriginalResponseMetadata>();
    let (reason, lines) = metadata.map_or_else(
        || (String::new(), Vec::new()),
        |metadata| (metadata.reason, metadata.headers),
    );
    // Curl does not hand over the reason of the server.
    let reason = if httplib {
        reason
    } else {
        canonical_reason(answer.status()).to_owned()
    };
    (reason, extension_headers(lines, httplib))
}

impl Response {
    pub(crate) fn of<B>(answer: &mut ureq::http::Response<B>, httplib: bool) -> Self {
        let (reason, lines) = received(answer, httplib);
        Self {
            status: answer.status().as_u16(),
            reason,
            headers: std::mem::take(answer.headers_mut()),
            lines,
            ..Self::default()
        }
    }
}

/// Whether to send the request again, given `response` to the last attempt.
fn decide(method: &Method, response: &mut Response) -> Decision {
    let answered = match &response.problem {
        Some(Problem::Connection(_)) => false,
        // An error that names no status says nothing about the server.
        Some(Problem::Refused(error)) => error.holds_extra_info("status_code"),
        Some(Problem::Status) | None => true,
    };
    if answered && !is_retryable(response.status) && !s3::is_request_timeout(response) {
        return Decision::Finish;
    }
    if answered && response.problem.is_none() {
        response.problem = Some(Problem::Status);
    }
    if *method == Method::POST {
        // It may have been carried out.
        Decision::Finish
    } else if !answered {
        Decision::Transient
    } else if matches!(response.status, 429 | 503) {
        Decision::Throttled(response.header("retry-after").map(str::to_owned))
    } else {
        Decision::Retry
    }
}

/// `IsRetryableStatus`: other server errors speak of the request or the abilities of the
/// server, not of a condition that passes.
fn is_retryable(status: u16) -> bool {
    matches!(status, 408 | 418 | 429) || (500..600).contains(&status) && !matches!(status, 501 | 505 | 511)
}

/// Why the body of a response ended early, in the words of the HTTP client in use.
fn transfer_failure(error: &io::Error, httplib: bool) -> String {
    if httplib {
        return "Failed to read connection".into();
    }
    match error.kind() {
        io::ErrorKind::TimedOut => "Timeout was reached",
        io::ErrorKind::UnexpectedEof => "Transferred a partial file",
        _ => "Failure when receiving data from the peer",
    }
    .into()
}

/// The body of a response, which notes why it ended early and gives up when it hardly moves.
struct Watched<R> {
    inner: R,
    received: u64,
    failure: Option<io::Error>,
    /// `http_timeout`; zero for none.
    limit: Duration,
    /// How long reads have waited, and what they got, since the transfer last was fast enough.
    slow: Duration,
    slow_bytes: u64,
}

impl<R: Read> Watched<R> {
    /// `CURLOPT_LOW_SPEED_LIMIT`: bytes per second.
    const SLOWEST: u64 = 1024;

    fn new(inner: R, limit: Duration) -> Self {
        Self {
            inner,
            received: 0,
            failure: None,
            limit,
            slow: Duration::ZERO,
            slow_bytes: 0,
        }
    }

    fn watch(&mut self, waited: Duration, count: usize) -> io::Result<()> {
        self.slow += waited;
        self.slow_bytes += count as u64;
        if self.slow_bytes >= Self::SLOWEST * self.slow.as_secs().max(1) {
            self.slow = Duration::ZERO;
            self.slow_bytes = 0;
        } else if !self.limit.is_zero() && self.slow >= self.limit {
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
}

impl<R: Read> Read for Watched<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let started = Instant::now();
        let result = self.inner.read(buffer).and_then(|count| {
            self.received += count as u64;
            if count != 0 {
                self.watch(started.elapsed(), count)?;
            }
            Ok(count)
        });
        result.map_err(|error| {
            let kind = error.kind();
            self.failure = Some(error);
            kind.into()
        })
    }
}
