//! The logs of requests and of remote files.
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use roastedduck_common::Result;
use roastedduck_function::external_file_cache::Freshness;
use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope, LogTypeInfo};
use roastedduck_function::registered_files::FileHandle;
use roastedduck_types::{LogicalType, Timestamp, Value};
use std::io::Read;

#[derive(Debug)]
struct FileLog(roastedduck_function::logging::FileSystemLogger);
impl Drop for FileLog {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[derive(Debug)]
struct LoggedFile {
    inner: Arc<dyn FileHandle>,
    log: Arc<FileLog>,
}

pub(super) fn logged_file(
    inner: Arc<dyn FileHandle>,
    name: &'static str,
    path: &[u8],
) -> Arc<dyn FileHandle> {
    let Some(log) = roastedduck_function::logging::FileSystemLogger::open_for_system(
        roastedduck_function::file_system::opener().as_deref(),
        path,
        name,
    ) else {
        return inner;
    };
    Arc::new(LoggedFile {
        inner,
        log: Arc::new(FileLog(log)),
    })
}

impl FileHandle for LoggedFile {
    fn network_throughput(&self) -> Option<(f64, f64)> {
        self.inner.network_throughput()
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let count = self.inner.read_at(offset, buffer)?;
        self.log.0.read(count as u64, offset);
        Ok(count)
    }
    fn read_stream(&self) -> Result<Option<Box<dyn Read + Send>>> {
        Ok(self.inner.read_stream()?.map(|reader| {
            Box::new(LoggedStream {
                reader,
                log: Arc::clone(&self.log),
                position: 0,
            }) as Box<dyn Read + Send>
        }))
    }
    fn write_at(&self, offset: u64, buffer: &[u8]) -> Result<usize> {
        let count = self.inner.write_at(offset, buffer)?;
        self.log.0.write(count as u64, offset);
        Ok(count)
    }
    fn size(&self) -> Result<u64> {
        self.inner.size()
    }
    fn modified(&self) -> Result<i64> {
        self.inner.modified()
    }
    fn version_tag(&self) -> Result<String> {
        self.inner.version_tag()
    }
    fn freshness(&self) -> Option<Freshness> {
        self.inner.freshness()
    }
    fn flush(&self) -> Result<()> {
        self.inner.flush()
    }
    fn abort_write(&self) -> Result<()> {
        self.inner.abort_write()
    }

    fn close(&self) -> Result<()> {
        self.inner.close()
    }
    fn sync(&self) -> Result<()> {
        self.inner.sync()
    }
    fn truncate(&self, size: u64) -> Result<()> {
        self.inner.truncate(size)
    }
}

struct LoggedStream {
    reader: Box<dyn Read + Send>,
    log: Arc<FileLog>,
    position: u64,
}
impl Read for LoggedStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.log.0.read(count as u64, self.position);
        self.position += count as u64;
        Ok(count)
    }
}

// DuckDB 2.0.1 permits different protocol headers on each side of a
// request. Preserve spelling, and redact unknown values by default.
const REQUEST_HEADERS: &[&str] = &[
    "accept",
    "accept-charset",
    "accept-encoding",
    "accept-language",
    "connection",
    "content-encoding",
    "content-language",
    "content-length",
    "content-type",
    "date",
    "expect",
    "if-modified-since",
    "if-unmodified-since",
    "max-forwards",
    "range",
    "te",
    "trailer",
    "upgrade",
    "user-agent",
    "cache-control",
    "transfer-encoding",
    "x-amz-date",
    "x-amz-request-payer",
    "x-amz-server-side-encryption",
    "x-amz-target",
];

const RESPONSE_HEADERS: &[&str] = &[
    "accept",
    "accept-encoding",
    "accept-ranges",
    "allow",
    "connection",
    "content-encoding",
    "content-language",
    "content-length",
    "content-range",
    "content-type",
    "date",
    "last-modified",
    "retry-after",
    "server",
    "trailer",
    "upgrade",
    "vary",
    "age",
    "cache-control",
    "expires",
    "transfer-encoding",
    "x-amz-bucket-region",
    "x-amz-server-side-encryption",
];

fn redact_url(url: &str) -> String {
    let host_start = url
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .find("://")
        .map_or(0, |i| i + 3);
    let authority = url[host_start..]
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let mut result = url[..host_start].to_owned();
    if let Some((_, host)) = authority.rsplit_once('@') {
        result.push_str("redacted@");
        result.push_str(host);
    } else {
        result.push_str(authority);
    }
    let path = &url[host_start + authority.len()..];
    if let Some(i) = path.find(['?', '#']) {
        result.push_str(&path[..=i]);
        result.push_str("redacted");
    } else {
        result.push_str(path);
    }
    result
}

/// A request as it went out.
#[derive(Clone, Copy)]
pub struct Sent<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub body_length: usize,
    pub started: SystemTime,
    pub elapsed: Duration,
}

impl std::fmt::Debug for Sent<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sent")
            .field("method", &self.method)
            .finish_non_exhaustive()
    }
}

/// What came of a request.
#[derive(Clone, Copy)]
pub enum Reply<'a> {
    Answer {
        status: u16,
        reason: &'a str,
        headers: &'a [(String, Vec<u8>)],
    },
    /// No answer, and why.
    Failure(&'a str),
}

impl std::fmt::Debug for Reply<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answer { status, .. } => f.debug_tuple("Answer").field(status).finish(),
            Self::Failure(_) => f.write_str("Failure"),
        }
    }
}

/// The log type of the events of connections (`HTTPFSInfoLogType`).
pub fn log_type() -> LogTypeInfo {
    LogTypeInfo {
        name: "HTTPFSInfo".into(),
        level: LogLevel::Info,
        structured_type: None,
    }
}

/// Logs a warning for the client whose query the thread works on.
pub(crate) fn warn(message: &str) -> Result<()> {
    HttpLogger::current().map_or(Ok(()), |logger| logger.warning(message))
}

#[derive(Clone, Debug)]
pub struct HttpLogger {
    client: Arc<dyn ClientLogger>,
    redact: bool,
    azure_redaction: Option<(Vec<String>, Vec<String>)>,
}

impl HttpLogger {
    /// `DUCKDB_LOG_WARNING` on the handle's logger.
    pub(super) fn warning(&self, message: &str) -> roastedduck_common::Result<()> {
        if self
            .client
            .should_log(LogScope::Connection, "", LogLevel::Warning)
        {
            self.client
                .write_log(LogScope::Connection, "", LogLevel::Warning, message)?;
        }
        Ok(())
    }

    /// That of the client whose query the thread works on.
    pub fn current() -> Option<Self> {
        Self::of(&*roastedduck_function::file_system::opener()?)
    }

    pub fn of(client: &roastedduck_function::FunctionClient) -> Option<Self> {
        Some(Self {
            redact: client
                .settings()
                .and_then(|settings| settings.current_setting("redact_http_logs").ok())
                .and_then(|value| value.as_bool())
                .unwrap_or(true),
            client: client.logger()?,
            azure_redaction: None,
        })
    }

    pub(super) fn azure(query_params: Vec<String>, headers: Vec<String>) -> Option<Self> {
        let mut logger = Self::current()?;
        logger.azure_redaction = Some((query_params, headers));
        Some(logger)
    }

    fn header(&self, name: &str, value: &str, allowed: &[&str]) -> (Value, Value) {
        if let Some((_, redact)) = &self.azure_redaction {
            let name = name.to_ascii_lowercase();
            let value = if redact.contains(&name) { "REDACTED" } else { value };
            (Value::varchar(name), Value::varchar(value))
        } else {
            // The key that S3 encrypts an object with is a secret even in a full log.
            let secret = name.eq_ignore_ascii_case("x-amz-server-side-encryption-customer-key");
            let keep = !secret && !self.redact
                || allowed.iter().any(|key| key.eq_ignore_ascii_case(name));
            (
                Value::varchar(name),
                Value::varchar(if keep { value } else { "redacted" }),
            )
        }
    }

    fn url(&self, url: &str) -> String {
        let Some((redact, _)) = &self.azure_redaction else {
            return if self.redact { redact_url(url) } else { url.into() };
        };
        if redact.is_empty() {
            return url.into();
        }
        let Some((base, query)) = url.split_once('?') else {
            return url.into();
        };
        let query = query
            .split('&')
            .filter(|s| !s.is_empty())
            .map(|field| {
                if let Some((name, _)) = field.split_once('=')
                    && redact.iter().any(|s| s == name)
                {
                    format!("{name}=REDACTED")
                } else {
                    field.into()
                }
            })
            .collect::<Vec<String>>()
            .join("&");
        format!("{base}?{query}")
    }

    pub fn should_record(&self) -> bool {
        self.client
            .should_log(LogScope::Connection, "HTTP", LogLevel::Debug)
    }

    /// Logs a request and its answer (`HTTPUtil::LogRequest`).
    pub fn record(&self, sent: &Sent<'_>, reply: Reply<'_>) {
        if !self.should_record() {
            return;
        }
        let (method, url, body_length) = (sent.method, sent.url, sent.body_length);
        let (status, reason, headers, failed) = match reply {
            Reply::Answer { status, reason, headers } => {
                let status = ureq::http::StatusCode::from_u16(status)
                    .map_or_else(|_| status.to_string(), status_name);
                let headers = headers
                    .iter()
                    .map(|(name, value)| self.header(name, &String::from_utf8_lossy(value), RESPONSE_HEADERS))
                    .collect();
                (status, reason.to_owned(), headers, false)
            }
            Reply::Failure(reason) => ("INVALID".to_owned(), reason.to_owned(), Vec::new(), true),
        };
        let elapsed = sent.elapsed;
        let micros = elapsed.as_micros().min(i64::MAX as u128) as i64;
        let map = |entries: Vec<(Value, Value)>| {
            // HTTPHeaders::Insert uses a case-insensitive map and keeps the
            // first value. HTTP responses may repeat a header (e.g. Vary).
            let mut names = std::collections::HashSet::new();
            let entries = entries
                .into_iter()
                .filter(|(name, _)| names.insert(name.to_varchar().unwrap_or_default().to_ascii_lowercase()))
                .collect();
            Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, entries)
        };
        let logged_url = self.url(url);
        // Some transport errors include the full target. Keep the same
        // redaction on the copy of the URL in an error message.
        let reason = if failed && logged_url != url {
            reason.replace(url, &logged_url)
        } else {
            reason
        };
        let started = Timestamp(
            sent.started
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_micros()
                .min(i64::MAX as u128) as i64,
        );
        let request_headers = map(sent
            .headers
            .iter()
            .map(|(name, value)| self.header(name, value, REQUEST_HEADERS))
            .collect());
        let mut request_fields = vec![
            ("type".into(), Value::varchar(method)),
            ("url".into(), Value::varchar(logged_url)),
        ];
        // The Azure extension writes its own entries, with fewer fields in another order.
        if self.azure_redaction.is_some() {
            request_fields.extend([
                ("start_time".into(), Value::timestamp_tz(started)),
                ("duration_ms".into(), Value::bigint(micros / 1000)),
                ("headers".into(), request_headers),
            ]);
        } else {
            let body_length = match body_length {
                0 => Value::null(LogicalType::UBIGINT),
                length => Value::ubigint(length as u64),
            };
            request_fields.extend([
                ("headers".into(), request_headers),
                ("start_time".into(), Value::timestamp(started)),
                ("duration_ms".into(), Value::bigint(micros / 1000)),
                ("duration_us".into(), Value::bigint(micros)),
                ("request_body_length".into(), body_length),
            ]);
        }
        let request = Value::struct_value(request_fields);
        let response = if failed && self.azure_redaction.is_some() {
            Value::null(LogicalType::SQLNULL)
        } else {
            Value::struct_value(vec![
                ("status".into(), Value::varchar(status)),
                ("reason".into(), Value::varchar(reason)),
                ("headers".into(), map(headers)),
            ])
        };
        if let Ok(message) =
            Value::struct_value(vec![("request".into(), request), ("response".into(), response)])
                .to_varchar_bytes()
        {
            let _ = self
                .client
                .write_log_bytes(LogScope::Connection, "HTTP", LogLevel::Debug, &message);
        }
    }
}

fn status_name(status: ureq::http::StatusCode) -> String {
    // HTTPStatusCode public enum names, with a numeric fallback.
    match status.as_u16() {
        100 => "Continue_100",
        101 => "SwitchingProtocol_101",
        102 => "Processing_102",
        103 => "EarlyHints_103",
        200 => "OK_200",
        201 => "Created_201",
        202 => "Accepted_202",
        203 => "NonAuthoritativeInformation_203",
        204 => "NoContent_204",
        205 => "ResetContent_205",
        206 => "PartialContent_206",
        207 => "MultiStatus_207",
        208 => "AlreadyReported_208",
        226 => "IMUsed_226",
        300 => "MultipleChoices_300",
        301 => "MovedPermanently_301",
        302 => "Found_302",
        303 => "SeeOther_303",
        304 => "NotModified_304",
        305 => "UseProxy_305",
        306 => "unused_306",
        307 => "TemporaryRedirect_307",
        308 => "PermanentRedirect_308",
        400 => "BadRequest_400",
        401 => "Unauthorized_401",
        402 => "PaymentRequired_402",
        403 => "Forbidden_403",
        404 => "NotFound_404",
        405 => "MethodNotAllowed_405",
        406 => "NotAcceptable_406",
        407 => "ProxyAuthenticationRequired_407",
        408 => "RequestTimeout_408",
        409 => "Conflict_409",
        410 => "Gone_410",
        411 => "LengthRequired_411",
        412 => "PreconditionFailed_412",
        413 => "PayloadTooLarge_413",
        414 => "UriTooLong_414",
        415 => "UnsupportedMediaType_415",
        416 => "RangeNotSatisfiable_416",
        417 => "ExpectationFailed_417",
        418 => "ImATeapot_418",
        421 => "MisdirectedRequest_421",
        422 => "UnprocessableContent_422",
        423 => "Locked_423",
        424 => "FailedDependency_424",
        425 => "TooEarly_425",
        426 => "UpgradeRequired_426",
        428 => "PreconditionRequired_428",
        429 => "TooManyRequests_429",
        431 => "RequestHeaderFieldsTooLarge_431",
        451 => "UnavailableForLegalReasons_451",
        500 => "InternalServerError_500",
        501 => "NotImplemented_501",
        502 => "BadGateway_502",
        503 => "ServiceUnavailable_503",
        504 => "GatewayTimeout_504",
        505 => "HttpVersionNotSupported_505",
        506 => "VariantAlsoNegotiates_506",
        507 => "InsufficientStorage_507",
        508 => "LoopDetected_508",
        510 => "NotExtended_510",
        511 => "NetworkAuthenticationRequired_511",
        _ => return status.as_u16().to_string(),
    }
    .to_owned()
}


#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct Capture {
        redact: bool,
        count: std::sync::atomic::AtomicUsize,
    }

    impl ClientLogger for Capture {
        fn should_log(&self, _: LogScope, _: &str, _: LogLevel) -> bool {
            true
        }

        fn write_log_bytes(&self, _: LogScope, kind: &str, _: LogLevel, message: &[u8]) -> Result<()> {
            assert_eq!(kind, "HTTP");
            let message = String::from_utf8_lossy(message);
            assert!(message.contains("safe-protocol-value"));
            assert!(message.contains("duration_us"));
            assert_eq!(message.contains("sensitive-"), !self.redact);
            assert_eq!(message.contains("redacted"), self.redact);
            self.count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }

        fn lookup_log_type(&self, _: &str) -> Option<roastedduck_function::logging::LogTypeInfo> {
            None
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[test]
    fn installer_redacts_unknown_headers_redirects_and_error_targets() {
        let url = "http://sensitive-user@example.test/path?key=sensitive-query";
        for redact in [true, false] {
            let capture = Arc::new(Capture {
                redact,
                count: std::sync::atomic::AtomicUsize::new(0),
            });
            let logger = HttpLogger {
                client: capture.clone(),
                redact,
                azure_redaction: None,
            };
            let headers = [
                ("CoOkIe".to_owned(), "sensitive-cookie".to_owned()),
                ("X-Private".to_owned(), "sensitive-extra".to_owned()),
                ("aCCept".to_owned(), "safe-protocol-value".to_owned()),
            ];
            let sent = Sent {
                method: "GET",
                url,
                headers: &headers,
                body_length: 0,
                started: SystemTime::now(),
                elapsed: Duration::ZERO,
            };
            let answer = Reply::Answer {
                status: 302,
                reason: "Found",
                headers: &[
                    (
                        "Location".to_owned(),
                        b"https://sensitive-redirect.example".to_vec(),
                    ),
                    ("Set-Cookie".to_owned(), b"sensitive-cookie".to_vec()),
                ],
            };
            logger.record(&sent, answer);
            logger.record(&sent, Reply::Failure(&format!("failed: {url}")));
            assert_eq!(capture.count.load(std::sync::atomic::Ordering::Relaxed), 2);
        }
    }

    #[test]
    fn url_redaction_distinguishes_authority_path_and_query() {
        for (input, expected) in [
            (
                "https://user:pass@host.test:88/a@b",
                "https://redacted@host.test:88/a@b",
            ),
            (
                "https://user@other@host.test/a?key=name@other#fragment",
                "https://redacted@host.test/a?redacted",
            ),
            (
                "https://host.test/path#fragment?query",
                "https://host.test/path#redacted",
            ),
            (
                "host.test/path?url=https://example.test",
                "host.test/path?redacted",
            ),
            ("https://host.test/a@b", "https://host.test/a@b"),
            ("https://host.test?", "https://host.test?redacted"),
        ] {
            assert_eq!(redact_url(input), expected);
        }
    }
}
