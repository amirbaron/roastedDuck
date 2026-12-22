//! HTTP(S) filesystem transport. Registration is explicit; no query data is cached.
use std::io::{self, Read};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_function::ExtensionOption;
use roastedduck_function::registered_files::{FileHandle, FileSystem, OpenFlags};
use roastedduck_types::{LogicalType, Value};
use ureq::unversioned::transport::{Connector as _, TcpConnector};

pub mod azure;
mod body;
pub mod client_cache;
mod download;
pub mod huggingface;
pub use body::BodyReader;
mod logging;
pub use logging::{HttpLogger, LogResponse};
mod metadata_cache;
mod openssl_tls;
mod proxy;
mod redirect;
pub mod s3;
mod wire_headers;

fn io_error(error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Io, error.to_string())
}

fn unquote_etag(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .unwrap_or(value)
}

/// `RangeRequestNotSupportedException::MESSAGE`.
const RANGE_NOT_SUPPORTED: &str = "Content-Length from server mismatches requested range, server may not support range requests. You can try to resolve this by enabling `SET force_download=true`";

fn header_number<B>(response: &ureq::http::Response<B>, name: &str) -> Option<u64> {
    response.headers().get(name)?.to_str().ok()?.parse().ok()
}

fn finish_range(reader: &mut impl Read) -> Result<()> {
    // Completing the decoder returns its TCP connection to ureq's idle pool.
    // Dropping an exact-length read before EOF would close that connection.
    if reader.read(&mut [0_u8; 1]).map_err(io_error)? != 0 {
        return Err(Error::new(
            ErrorKind::Http,
            "Server sent back more data than expected, `SET force_download=true` might help in this case",
        ));
    }
    Ok(())
}

/// Database-provided HTTP secret selection, shared with the core secret manager.
pub trait ResolveHttpSecret: std::fmt::Debug + Send + Sync {
    fn user_agent(&self) -> String;
    fn resolve(&self, url: &str) -> Result<Option<HttpSecret>>;
}

pub const HTTP_SECRET_RESOLVER_KEY: &str = "roastedduck.http_secret_resolver";

#[derive(Debug)]
pub struct HttpSecretResolver(pub Arc<dyn ResolveHttpSecret>);

#[derive(Clone, Default)]
pub struct HttpSecret {
    pub headers: Vec<(String, String)>,
    pub bearer_token: Option<String>,
    pub verify_ssl: Option<bool>,
    pub proxy: Option<String>,
    pub proxy_user: Option<String>,
    pub proxy_password: Option<String>,
}

impl std::fmt::Debug for HttpSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpSecret")
            .field("header_count", &self.headers.len())
            .finish_non_exhaustive()
    }
}

/// HTTP settings from the pinned httpfs source. S3/HuggingFace registration is
/// separate: this provider handles only HTTP and HTTPS paths.
pub fn options() -> Vec<ExtensionOption> {
    let entries = [
        (
            "httpfs_connection_caching",
            "Enable connection caching for HTTP requests",
            LogicalType::BOOLEAN,
            Value::boolean(false),
        ),
        (
            "http_timeout",
            "HTTP timeout read/write/connection/retry (in seconds)",
            LogicalType::UBIGINT,
            Value::ubigint(30),
        ),
        (
            "http_retries",
            "HTTP retries on I/O error",
            LogicalType::UBIGINT,
            Value::ubigint(3),
        ),
        (
            "http_retry_wait_ms",
            "Time between retries",
            LogicalType::UBIGINT,
            Value::ubigint(100),
        ),
        (
            "http_retry_backoff",
            "Backoff factor for exponentially increasing retry wait time",
            LogicalType::FLOAT,
            Value::float(4.0),
        ),
        (
            "http_keep_alive",
            "Keep alive connections. Setting this to false can help when running into connection failures",
            LogicalType::BOOLEAN,
            Value::boolean(true),
        ),
        (
            "allow_asterisks_in_http_paths",
            "Allow '*' character in URLs users can query",
            LogicalType::BOOLEAN,
            Value::boolean(false),
        ),
        (
            "enable_curl_server_cert_verification",
            "Enable server side certificate verification for CURL backend.",
            LogicalType::BOOLEAN,
            Value::boolean(true),
        ),
        (
            "enable_server_cert_verification",
            "Enable server side certificate verification.",
            LogicalType::BOOLEAN,
            Value::boolean(false),
        ),
        (
            "ca_cert_file",
            "Path to a custom certificate file for self-signed certificates.",
            LogicalType::VARCHAR,
            Value::varchar(""),
        ),
        (
            "httpfs_client_implementation",
            "Select which is the HTTPUtil implementation to be used",
            LogicalType::VARCHAR,
            Value::varchar("default"),
        ),
        (
            "force_download",
            "Forces upfront download of file",
            LogicalType::BOOLEAN,
            Value::boolean(false),
        ),
        (
            "force_download_threshold",
            "Forces upfront download of files smaller than the given size in bytes",
            LogicalType::UBIGINT,
            Value::ubigint(0),
        ),
        (
            "auto_fallback_to_full_download",
            "Allows automatically falling back to full file downloads when possible.",
            LogicalType::BOOLEAN,
            Value::boolean(true),
        ),
        (
            "unsafe_disable_etag_checks",
            "Disable checks on ETag consistency",
            LogicalType::BOOLEAN,
            Value::boolean(false),
        ),
        (
            "hf_max_per_page",
            "Debug option to limit number of items returned in list requests",
            LogicalType::UBIGINT,
            Value::ubigint(0),
        ),
    ];
    entries.into_iter().map(|(name, description, input_type, default_value)| {
        let set_function: Option<roastedduck_function::ExtensionOptionSet> = match name {
            "httpfs_client_implementation" => Some(Arc::new(|value| {
                if !matches!(value.to_varchar()?.as_str(), "default" | "curl" | "httplib") {
                    return Err(Error::invalid_input("Unsupported option for httpfs_client_implementation, only `curl`, `httplib` and `default` are currently supported"));
                }
                client_cache::reset(value.to_varchar()? == "httplib");
                Ok(())
            })),
            "httpfs_connection_caching" => Some(Arc::new(|value| {
                client_cache::set_enabled(value.as_bool().unwrap_or(false));
                Ok(())
            })),
            "ca_cert_file" => Some(Arc::new(|value| {
                if value.is_null() { return Err(Error::invalid_input("NULL it's not a valid option for ca_cert_file")); }
                let path = value.to_varchar_bytes()?;
                if !path.is_empty() { *value = Value::try_varchar(&roastedduck_function::file_system::canonicalize_local_path_bytes(&path))?; }
                Ok(())
            })),
            _ => None,
        };
        ExtensionOption { name: name.into(), description: description.into(), input_type, default_value, set_function, global_by_default: false }
    }).collect()
}

#[derive(Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent C++ HTTP configuration flags"
)]
struct Parameters {
    timeout: u64,
    retries: u64,
    wait_ms: u64,
    backoff: f64,
    verify: bool,
    httplib: bool,
    ca: String,
    keep_alive: bool,
    redirects: u32,
    fallback: bool,
    force_download: bool,
    download_threshold: u64,
    check_etag: bool,
    proxy: String,
    proxy_user: String,
    proxy_password: String,
    headers: Vec<(String, String)>,
}

impl std::fmt::Debug for Parameters {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Parameters")
            .field("timeout", &self.timeout)
            .field("verify", &self.verify)
            .finish_non_exhaustive()
    }
}

impl Parameters {
    fn same_refresh_material(&self, other: &Self) -> bool {
        self.verify == other.verify
            && self.proxy == other.proxy
            && self.proxy_user == other.proxy_user
            && self.proxy_password == other.proxy_password
            && self.headers == other.headers
    }
    fn current(url: &str) -> Result<Self> {
        Self::current_with_http_secret(url, true, true)
    }

    fn current_with_http_secret(url: &str, enable_http_secret: bool, enable_bearer: bool) -> Result<Self> {
        let source = roastedduck_function::file_system::opener().and_then(|client| client.settings());
        let text = |name: &str, fallback: &str| {
            source
                .as_ref()
                .and_then(|s| s.current_setting(name).ok())
                .and_then(|v| v.to_varchar().ok())
                .unwrap_or_else(|| fallback.to_owned())
        };
        let number = |name: &str, fallback: u64| text(name, "").parse().unwrap_or(fallback);
        let boolean = |name: &str, fallback: bool| {
            text(name, if fallback { "true" } else { "false" }).eq_ignore_ascii_case("true")
        };
        let httplib = text("httpfs_client_implementation", "default") == "httplib";
        let mut parameters = Self {
            timeout: number("http_timeout", 30),
            retries: number("http_retries", 3),
            wait_ms: number("http_retry_wait_ms", 100),
            backoff: text("http_retry_backoff", "4").parse().unwrap_or(4.0),
            verify: boolean(
                if httplib {
                    "enable_server_cert_verification"
                } else {
                    "enable_curl_server_cert_verification"
                },
                !httplib,
            ),
            httplib,
            ca: text("ca_cert_file", ""),
            keep_alive: boolean("http_keep_alive", true),
            redirects: 10,
            fallback: boolean("auto_fallback_to_full_download", true),
            force_download: boolean("force_download", false),
            download_threshold: number("force_download_threshold", 0),
            check_etag: !boolean("unsafe_disable_etag_checks", false),
            proxy: text("http_proxy", ""),
            proxy_user: text("http_proxy_username", ""),
            proxy_password: text("http_proxy_password", ""),
            headers: Vec::new(),
        };
        let resolver = roastedduck_function::file_system::opener()
            .and_then(|c| c.object_cache())
            .and_then(|cache| cache.get::<HttpSecretResolver>(HTTP_SECRET_RESOLVER_KEY));
        if let Some(resolver) = &resolver {
            parameters
                .headers
                .push(("User-Agent".into(), resolver.0.user_agent()));
        }
        if enable_http_secret
            && let Some(resolver) = resolver
            && let Some(secret) = resolver.0.resolve(url)?
        {
            if enable_bearer && let Some(token) = secret.bearer_token {
                parameters
                    .headers
                    .push(("Authorization".into(), format!("Bearer {token}")));
            }
            for (name, value) in secret.headers {
                parameters
                    .headers
                    .retain(|(key, _)| !key.eq_ignore_ascii_case(&name));
                parameters.headers.push((name, value));
            }
            if let Some(verify) = secret.verify_ssl {
                parameters.verify = verify;
            }
            if let Some(proxy) = secret.proxy.filter(|v| !v.is_empty()) {
                parameters.proxy = proxy;
            }
            if let Some(user) = secret.proxy_user {
                parameters.proxy_user = user;
            }
            if let Some(password) = secret.proxy_password {
                parameters.proxy_password = password;
            }
        }
        Ok(parameters)
    }

    fn agent(&self) -> Result<ureq::Agent> {
        self.agent_with_resolver(proxy::RequestResolver)
    }

    fn configure_request<B>(&self, request: ureq::RequestBuilder<B>) -> ureq::RequestBuilder<B> {
        request
            .config()
            .timeout_connect(Some(Duration::from_secs(self.timeout)))
            .timeout_per_read(Some(Duration::from_secs(self.timeout)))
            .timeout_per_write(Some(Duration::from_secs(self.timeout)))
            .build()
    }

    fn agent_with_resolver(
        &self,
        resolver: impl ureq::unversioned::resolver::Resolver,
    ) -> Result<ureq::Agent> {
        if !self.ca.is_empty() {
            roastedduck_function::file_system::verify_can_access_file(&self.ca)?;
        }
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(self.redirects)
            .redirect_auth_headers(ureq::config::RedirectAuthHeaders::SameHost)
            .timeout_connect(Some(Duration::from_secs(self.timeout)))
            .timeout_per_read(Some(Duration::from_secs(self.timeout)))
            .timeout_per_write(Some(Duration::from_secs(self.timeout)));
        if !self.keep_alive {
            config = config.max_idle_connections(0);
        }
        if !self.proxy.is_empty() {
            let proxy = ureq::Proxy::new(&self.proxy).map_err(io_error)?;
            let mut builder = ureq::Proxy::builder(ureq::ProxyProtocol::Http)
                .host(proxy.host())
                .port(proxy.port());
            if !self.proxy_user.is_empty() {
                builder = builder.username(&self.proxy_user).password(&self.proxy_password);
            }
            config = config.proxy(Some(builder.build().map_err(io_error)?));
        }
        let connector = ()
            .chain(proxy::ProxyConnector)
            .chain(TcpConnector::default())
            .chain(openssl_tls::TlsConnector::new(
                self.ca.clone(),
                self.verify,
                !self.httplib || self.ca.is_empty(),
            ))
            .chain(wire_headers::HeaderConnector);
        Ok(ureq::Agent::with_parts(config.build(), connector, resolver))
    }
}

/// Per-handle timing of successful range requests (`HTTPFileHandle::RecordNetworkSample`).
#[derive(Debug, Default)]
struct NetworkThroughput {
    samples: u64,
    latency: f64,
    bandwidth: f64,
}

impl NetworkThroughput {
    fn record(&mut self, bytes: usize, latency: f64, total: f64) {
        const MIN_BANDWIDTH_SAMPLE_BYTES: usize = 1 << 16;
        if total <= 0.0 {
            return;
        }
        self.samples += 1;
        let weight = (1.0 / self.samples as f64).max(0.2);
        let update = |previous: f64, sample: f64| {
            if previous <= 0.0 {
                sample
            } else {
                weight * sample + (1.0 - weight) * previous
            }
        };
        if latency > 0.0 {
            self.latency = update(self.latency, latency);
        }
        let transfer = total - latency;
        if bytes >= MIN_BANDWIDTH_SAMPLE_BYTES && transfer > 0.0 {
            self.bandwidth = update(self.bandwidth, bytes as f64 / transfer);
        }
    }

    fn estimate(&self) -> Option<(f64, f64)> {
        (self.latency > 0.0 && self.bandwidth > 0.0).then_some((self.latency, self.bandwidth))
    }
}

#[derive(Clone, Debug)]
struct HttpFile {
    throughput: Arc<std::sync::Mutex<NetworkThroughput>>,
    url: String,
    display_url: String,
    size: u64,
    modified: i64,
    etag: String,
    download: Arc<download::State>,
    parameters: Parameters,
    agent: Arc<client_cache::Client>,
    signing: Option<s3::RequestSigning>,
    logger: Option<logging::HttpLogger>,
    // Azure's opt-in stats count the length of response bodies; HTTPFS counts streamed bytes.
    azure_stats: Option<bool>,
    client: Option<std::sync::Weak<roastedduck_function::FunctionClient>>,
    /// The read buffer of a handle opened without direct I/O; `None` reads exact ranges.
    buffer: Option<Arc<std::sync::Mutex<ReadBuffer>>>,
}

/// `HTTPFileHandle::read_buffer` and the positions around it: reads smaller than the
/// buffer are served from one range request of its size, which doubles from
/// `INITIAL_READ_BUFFER_LEN` to `MAXIMUM_READ_BUFFER_LEN` while reads stay sequential.
struct ReadBuffer {
    /// The buffered bytes (`buffer_start..buffer_end`).
    data: Vec<u8>,
    start: u64,
    /// `read_buffer.GetSize()`.
    capacity: u64,
    /// The offset and length of the last range request (`range_request_statistics`).
    last_request: Option<(u64, u64)>,
}

impl ReadBuffer {
    const INITIAL_LEN: u64 = 1 << 20;
    const MAXIMUM_LEN: u64 = 32 << 20;

    /// `AdaptReadBufferSize`, before the buffer is refilled at `next_offset`.
    fn adapt(&mut self, next_offset: u64) {
        if self
            .last_request
            .is_some_and(|(offset, length)| offset + length == next_offset)
            && self.capacity < Self::MAXIMUM_LEN
        {
            self.capacity *= 2;
        }
    }
}

impl ReadBuffer {
    /// The buffered part of `HTTPFileSystem::ReadInternal` for a file of `size` bytes:
    /// fills `out` from `offset`, which must lie inside the file. `fetch` is one range
    /// request (`TryRangeRequest`); when it returns `false` the read is abandoned.
    fn read(
        &mut self,
        size: u64,
        offset: u64,
        out: &mut [u8],
        mut fetch: impl FnMut(u64, &mut [u8]) -> Result<bool>,
    ) -> Result<bool> {
        let buffer_end = self.start + self.data.len() as u64;
        let (mut index, mut available) = if offset >= self.start && offset < buffer_end {
            ((offset - self.start) as usize, (buffer_end - offset) as usize)
        } else {
            (0, 0)
        };
        let mut done = 0;
        loop {
            let copied = available.min(out.len() - done);
            out[done..done + copied].copy_from_slice(&self.data[index..index + copied]);
            done += copied;
            if done == out.len() {
                return Ok(true);
            }
            let position = offset + done as u64;
            let remaining = (out.len() - done) as u64;
            if remaining > self.capacity.min(size - position) {
                // More than the buffer holds: read the rest directly.
                if !fetch(position, &mut out[done..])? {
                    return Ok(false);
                }
                self.last_request = Some((position, remaining));
                return Ok(true);
            }
            self.adapt(position);
            let length = self.capacity.min(size - position);
            self.data.clear();
            self.data.resize(length as usize, 0);
            self.start = position;
            let filled = fetch(position, &mut self.data);
            if !matches!(filled, Ok(true)) {
                // Nothing of a failed or abandoned request stays buffered.
                self.data.clear();
                return filled;
            }
            self.last_request = Some((position, length));
            index = 0;
            available = length as usize;
        }
    }
}

impl Default for ReadBuffer {
    fn default() -> Self {
        Self {
            data: Vec::new(),
            start: 0,
            capacity: Self::INITIAL_LEN,
            last_request: None,
        }
    }
}

impl std::fmt::Debug for ReadBuffer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReadBuffer")
            .field("start", &self.start)
            .field("len", &self.data.len())
            .field("capacity", &self.capacity)
            .finish_non_exhaustive()
    }
}

fn status_error(method: &str, url: &str, status: u16) -> Error {
    let reason = ureq::http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or_default();
    Error::new(
        ErrorKind::Http,
        format!("HTTP {method} error on '{url}' (HTTP {status} {reason})"),
    )
}

/// Preserve the wire response fields that the normalized header map cannot expose.
pub(crate) fn response_error<B>(
    error: Error,
    response: &ureq::http::Response<B>,
    body: &[u8],
    httplib: bool,
) -> Error {
    let status = response.status().as_u16();
    if let Some(metadata) = response
        .extensions()
        .get::<ureq_proto::OriginalResponseMetadata>()
    {
        error.with_http_response(
            status,
            body,
            response_header_order::input_order(&metadata.headers, httplib)
                .into_iter()
                .map(|index| {
                    let (name, value) = &metadata.headers[index];
                    (name.as_str(), value.as_slice())
                }),
            if httplib {
                metadata.reason.as_str()
            } else {
                response.status().canonical_reason().unwrap_or_default()
            },
        )
    } else {
        error.with_http_response(
            status,
            body,
            response
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_bytes())),
            response.status().canonical_reason().unwrap_or_default(),
        )
    }
}

pub(crate) struct ResponseMetadata {
    reason: String,
    headers: Vec<(String, Vec<u8>)>,
}

/// Prepare the installer's header inputs using its C++ transport's container history.
pub fn extension_headers(mut headers: Vec<(String, Vec<u8>)>, httplib: bool) -> Vec<(String, Vec<u8>)> {
    response_header_order::input_order(&headers, httplib)
        .into_iter()
        .map(|index| std::mem::take(&mut headers[index]))
        .collect()
}

pub(crate) fn take_response_metadata<B>(
    response: &mut ureq::http::Response<B>,
    httplib: bool,
) -> ResponseMetadata {
    let metadata = response
        .extensions_mut()
        .remove::<ureq_proto::OriginalResponseMetadata>()
        .unwrap_or_else(|| ureq_proto::OriginalResponseMetadata {
            reason: response
                .status()
                .canonical_reason()
                .unwrap_or_default()
                .to_owned(),
            headers: response
                .headers()
                .iter()
                .map(|(name, value)| (name.to_string(), value.as_bytes().to_vec()))
                .collect(),
        });
    let reason = if httplib {
        metadata.reason
    } else {
        response
            .status()
            .canonical_reason()
            .unwrap_or_default()
            .to_owned()
    };
    ResponseMetadata {
        reason,
        headers: extension_headers(metadata.headers, httplib),
    }
}

fn request_error(error: &ureq::Error, method: &str, url: &str, httplib: bool) -> Error {
    let reason = failure_reason(error, url, httplib);
    io_error(format!("{reason} error for HTTP {method} to '{url}'"))
}

/// Why a request got no response, in the words of the HTTP client in use.
fn failure_reason(error: &ureq::Error, url: &str, httplib: bool) -> String {
    if let ureq::Error::Other(error) = error
        && let Some(certificate) = error.downcast_ref::<openssl_tls::CertificateError>()
    {
        let reason = if !httplib {
            "SSL peer certificate or SSH remote key was not OK"
        } else if certificate.hostname {
            "SSL server hostname verification failed"
        } else {
            "SSL server verification failed"
        };
        return reason.into();
    }
    if let ureq::Error::Other(error) = error {
        let reason = if error.is::<openssl_tls::CertificateFileError>() {
            Some(if httplib {
                "SSL certificate loading failed"
            } else {
                "Problem with the SSL CA cert (path? access rights?)"
            })
        } else if error.is::<proxy::HostNameResolutionError>() {
            Some(if httplib {
                "Could not establish connection"
            } else {
                "Could not resolve hostname"
            })
        } else if error.is::<proxy::ProxyNameResolutionError>() {
            Some(if httplib {
                "Could not establish connection"
            } else {
                "Could not resolve proxy name"
            })
        } else {
            None
        };
        if let Some(reason) = reason {
            return reason.into();
        }
    }
    let connection_reason = if httplib {
        "Could not establish connection"
    } else {
        "Could not connect to server"
    };
    let uri_reason = if httplib {
        if url.starts_with("https://") {
            "SSL connection failed"
        } else {
            connection_reason
        }
    } else {
        "URL using bad/illegal format or missing URL"
    };
    let reason = match error {
        ureq::Error::Timeout(_) if !httplib => Some("Timeout was reached"),
        ureq::Error::Timeout(ureq::Timeout::Connect) => Some("Connection timed out"),
        ureq::Error::Timeout(ureq::Timeout::Resolve) | ureq::Error::ConnectionFailed => {
            Some(connection_reason)
        }
        ureq::Error::Timeout(
            ureq::Timeout::PerRead | ureq::Timeout::RecvResponse | ureq::Timeout::RecvBody,
        ) => Some("Failed to read connection"),
        ureq::Error::Timeout(
            ureq::Timeout::PerWrite | ureq::Timeout::SendRequest | ureq::Timeout::SendBody,
        ) => Some("Failed to write connection"),
        ureq::Error::HostNotFound if httplib => Some(connection_reason),
        ureq::Error::BadUri(_) => Some(uri_reason),
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::AddrNotAvailable
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
            ) =>
        {
            Some(connection_reason)
        }
        ureq::Error::Http(error) if error.to_string().contains("uri") => Some(uri_reason),
        _ => None,
    };
    reason.map_or_else(|| error.to_string(), str::to_owned)
}

/// Whether an HTTP secret that applies to `url` switches certificate verification off (DuckDB
/// 2.0.1's `HTTPParams::override_verify_ssl` with `verify_ssl` false), as a fetch that must be
/// verified refuses it.
pub fn certificate_verification_disabled(url: &str) -> Result<bool> {
    let resolver = roastedduck_function::file_system::opener()
        .and_then(|c| c.object_cache())
        .and_then(|cache| cache.get::<HttpSecretResolver>(HTTP_SECRET_RESOLVER_KEY));
    let Some(resolver) = resolver else {
        return Ok(false);
    };
    Ok(resolver
        .0
        .resolve(url)?
        .is_some_and(|secret| secret.verify_ssl == Some(false)))
}

/// The installer's streaming GET result. Installer retries and publication stay
/// in the core; HTTPFS supplies its configured TLS/proxy transport when loaded.
pub struct ExtensionResponse {
    pub status: u16,
    pub etag: ByteString,
    pub reason: ByteString,
    pub headers: Vec<(String, Vec<u8>)>,
    pub body: BodyReader<ureq::BodyReader<'static>>,
}

impl std::fmt::Debug for ExtensionResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ExtensionResponse")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

/// Match `HTTPUtil`'s install flow: no redirects or connection reuse, preserving
/// conditional GET and the calling session's HTTPFS options.
pub fn extension_get(url: &str, etag: Option<&[u8]>) -> std::result::Result<ExtensionResponse, String> {
    let mut parameters = Parameters::current(url).map_err(|error| error.raw_message().into_owned())?;
    parameters.redirects = 0;
    parameters.keep_alive = false;
    let agent = parameters
        .agent_with_resolver(proxy::RequestResolver)
        .map_err(|error| error.raw_message().into_owned())?;
    let mut request = agent.get(url);
    for (name, value) in &parameters.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if let Some(etag) = etag {
        let etag = std::str::from_utf8(etag).map_err(|_| "Invalid extension ETag".to_owned())?;
        request = request.header("If-None-Match", etag);
    }
    let client = roastedduck_function::file_system::opener();
    if let Some(client) = &client {
        client.record_http_request("GET", 0);
    }
    let logger = HttpLogger::current().filter(HttpLogger::should_record);
    let start = std::time::SystemTime::now();
    let clock = std::time::Instant::now();
    let result = request.call();
    if let Some(logger) = logger {
        let mut headers = parameters.headers.clone();
        if let Some(etag) = etag {
            headers.push(("If-None-Match".into(), String::from_utf8_lossy(etag).into_owned()));
        }
        logger.record("GET", url, &headers, 0, start, clock, &result);
    }
    let mut response = result.map_err(|error| {
        if matches!(&error, ureq::Error::Other(error) if error.is::<proxy::ProxyNameResolutionError>()) {
            if parameters.httplib {
                "Failed to connect".to_owned()
            } else {
                "Could not resolve proxy name".to_owned()
            }
        } else {
            request_error(&error, "GET", url, parameters.httplib)
                .raw_message()
                .into_owned()
        }
    })?;
    let status = response.status().as_u16();
    let etag = response
        .headers()
        .get("etag")
        .map_or_else(ByteString::new, |value| value.as_bytes().into());
    let metadata = take_response_metadata(&mut response, parameters.httplib);
    Ok(ExtensionResponse {
        status,
        etag,
        reason: metadata.reason.into(),
        headers: metadata.headers,
        body: body::Body::new(response.into_body(), client.as_ref()).into_reader(),
    })
}

impl HttpFile {
    fn request(&self, method: &str, range: Option<(u64, u64)>) -> Result<ureq::http::Response<body::Body>> {
        self.request_payload(method, range, &[], false)
    }

    fn request_payload(
        &self,
        method: &str,
        range: Option<(u64, u64)>,
        payload: &[u8],
        return_final_status: bool,
    ) -> Result<ureq::http::Response<body::Body>> {
        let mut last = io_error("Could not establish connection");
        let mut redirected = false;
        let mut location_url = None;
        let mut location_headers = None;
        let mut location_count = 0;
        let mut request_method = method;
        let mut request_payload = payload;
        let mut refreshed_auth = false;
        'region: loop {
            let refreshed = self
                .signing
                .as_ref()
                .and_then(s3::RequestSigning::refreshed_transport);
            let parameters = refreshed
                .as_ref()
                .map_or(&self.parameters, |file| &file.parameters);
            let agent = refreshed.as_ref().map_or(&self.agent, |file| &file.agent);
            let mut template = refreshed
                .as_ref()
                .map_or_else(|| self.url.clone(), |file| file.url.clone());
            if refreshed.is_some()
                && let Some((_, query)) = self.url.split_once('?')
            {
                template.push('?');
                template.push_str(query);
            }
            let agent = agent.get(parameters, &template, self.azure_stats.is_none())?;
            for attempt in 0..=self.parameters.retries {
                if attempt >= 2 {
                    let delay =
                        self.parameters.wait_ms as f64 * self.parameters.backoff.powf((attempt - 2) as f64);
                    if delay.is_finite() && delay > 0.0 {
                        std::thread::sleep(Duration::from_millis(delay as u64));
                    }
                }
                let signing = self.signing.as_ref().map(|s| s.effective(method));
                let initial_url = signing
                    .as_ref()
                    .map_or_else(|| template.clone(), |s| s.request_url(&template, method));
                // DuckDB accepts literal spaces in HTTP paths. Preserve existing
                // escapes (including signed S3 query parameters) byte-for-byte.
                let encoded_url = location_url.as_ref().unwrap_or(&initial_url).replace(' ', "%20");
                let url = &encoded_url;
                let mut headers = Vec::new();
                if let Some(signing) = &signing {
                    headers.extend(signing.headers(method, payload)?);
                }
                for (name, value) in &parameters.headers {
                    headers.retain(|(key, _)| !key.eq_ignore_ascii_case(name));
                    headers.push((name.clone(), value.clone()));
                }
                if let Some(retained) = &location_headers {
                    headers.clone_from(retained);
                }
                let start_time = std::time::SystemTime::now();
                let start = std::time::Instant::now();
                let client = roastedduck_function::file_system::opener()
                    .or_else(|| self.client.as_ref().and_then(std::sync::Weak::upgrade));
                if let Some(client) = &client
                    && self.azure_stats.unwrap_or(true)
                {
                    if self.azure_stats.is_some() {
                        client.record_azure_http_request(request_method, request_payload.len() as u64);
                    } else {
                        client.record_http_request(request_method, request_payload.len() as u64);
                    }
                }
                let observed_headers = wire_headers::Scope::enter();
                let mut result = if request_method == "HEAD" {
                    let mut request = agent.head(url);
                    for (name, value) in &headers {
                        request = request.header(name.as_str(), value.as_str());
                    }
                    parameters.configure_request(request).call()
                } else if matches!(request_method, "POST" | "PUT" | "PATCH") {
                    let mut request = if request_method == "POST" {
                        agent.post(url)
                    } else if request_method == "PUT" {
                        agent.put(url)
                    } else {
                        agent.patch(url)
                    };
                    for (name, value) in &headers {
                        request = request.header(name.as_str(), value.as_str());
                    }
                    parameters.configure_request(request).send(request_payload)
                } else if request_method == "DELETE" {
                    let mut request = agent.delete(url);
                    for (name, value) in &headers {
                        request = request.header(name.as_str(), value.as_str());
                    }
                    parameters.configure_request(request).call()
                } else {
                    let mut request = agent.get(url);
                    for (name, value) in &headers {
                        request = request.header(name.as_str(), value.as_str());
                    }
                    if let Some((start, end)) = range {
                        request = request.header("Range", format!("bytes={start}-{end}"));
                    }
                    parameters.configure_request(request).call()
                };
                if let Ok(response) = &mut result {
                    response.extensions_mut().insert(observed_headers.names());
                }
                if let Some(logger) = &self.logger {
                    let mut logged_headers = headers.clone();
                    if request_method == "GET"
                        && let Some((start, end)) = range
                    {
                        logged_headers.push(("Range".to_owned(), format!("bytes={start}-{end}")));
                    }
                    logger.record(
                        request_method,
                        url,
                        &logged_headers,
                        request_payload.len(),
                        start_time,
                        start,
                        &result,
                    );
                }
                let result = result.map(|response| {
                    if self.azure_stats == Some(true)
                        && request_method != "HEAD"
                        && let Some(client) = &client
                    {
                        let length = response
                            .headers()
                            .get("content-length")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        client.record_azure_http_received(length);
                    }
                    response.map(|body| {
                        body::Body::new(
                            body,
                            client.as_ref().filter(|_| {
                                self.azure_stats.is_none() && matches!(request_method, "GET" | "POST")
                            }),
                        )
                    })
                });
                match result {
                    Ok(mut response) => {
                        let status = response.status().as_u16();
                        let mut auth_failure = matches!(status, 401 | 403);
                        if signing.is_some() && status == 400 {
                            let mut bytes = Vec::new();
                            response
                                .body_mut()
                                .as_reader()
                                .read_to_end(&mut bytes)
                                .map_err(io_error)?;
                            auth_failure = s3::optional_tag(&String::from_utf8_lossy(&bytes), "Code")
                                == Some("ExpiredToken");
                            let (parts, _) = response.into_parts();
                            response = ureq::http::Response::from_parts(
                                parts,
                                body::Body::new(ureq::Body::builder().data(bytes), None),
                            );
                        }
                        if auth_failure
                            && !refreshed_auth
                            && location_url.is_none()
                            && let Some(attempted) = &signing
                            && let Some(source) = &self.signing
                            && roastedduck_function::file_system::opener()
                                .and_then(|client| client.settings())
                                .and_then(|settings| {
                                    settings.current_setting("httpfs_enable_credential_refresh").ok()
                                })
                                .and_then(|value| value.as_bool())
                                .unwrap_or(true)
                            && source.try_refresh(method, attempted, parameters, url)?
                        {
                            refreshed_auth = true;
                            continue 'region;
                        }
                        if signing.is_some()
                            && matches!(status, 301 | 302 | 303 | 307 | 308)
                            && let Some(location) = response.headers().get("location")
                            && let Ok(location) = location.to_str()
                            && !location.is_empty()
                        {
                            let limit = if self.parameters.httplib { 20 } else { 30 };
                            if location_count == limit {
                                let reason = if self.parameters.httplib {
                                    "Maximum redirect count exceeded"
                                } else {
                                    "Number of redirects hit maximum amount"
                                };
                                return Err(io_error(format!(
                                    "{reason} error for HTTP {request_method} to '{url}'"
                                )));
                            }
                            let next = redirect::resolve(url, location)?;
                            if redirect::changes_to_get(status, request_method, self.parameters.httplib) {
                                request_method = "GET";
                                request_payload = &[];
                                if self.parameters.httplib {
                                    headers.clear();
                                } else {
                                    headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-length"));
                                }
                            }
                            if !redirect::same_origin(url, &next) {
                                // Original S3/HTTP-secret material is scoped to
                                // its origin, including nonstandard token headers.
                                headers.clear();
                            }
                            location_url = Some(next);
                            location_headers = Some(headers);
                            location_count += 1;
                            continue 'region;
                        }
                        if let Some(signing) = &signing {
                            if signing.allow_region_redirect
                                && !redirected
                                && matches!(status, 301 | 400)
                                && let Some(region) = response
                                    .headers()
                                    .get("x-amz-bucket-region")
                                    .and_then(|v| v.to_str().ok())
                                && !region.is_empty()
                                && region != signing.request_region()
                            {
                                if let Some(subject) =
                                    self.signing.as_ref().and_then(|s| s.region_notice.as_deref())
                                    && let Some(logger) = &self.logger
                                {
                                    logger.warning(&format!(
                                        "{subject} from incorrect region \"{}\" - retrying with updated region \"{region}\".\nConsider setting the S3 region to this explicitly to avoid extra round-trips.",
                                        signing.request_region()
                                    ))?;
                                }
                                signing.redirect(region);
                                redirected = true;
                                location_url = None;
                                location_headers = None;
                                location_count = 0;
                                request_method = method;
                                request_payload = payload;
                                continue 'region;
                            }
                            response.extensions_mut().insert(s3::RequestInfo {
                                region: signing.request_region().into(),
                                redirected,
                                url: initial_url.clone(),
                            });
                        }
                        // Upstream treats a range length mismatch as a request
                        // error, exhausting HTTP retries before its full-download
                        // fallback (or the caller-visible error when disabled).
                        if request_method == "GET"
                            && matches!(status, 200 | 206)
                            && attempt < self.parameters.retries
                            && let Some((start, end)) = range
                            && response
                                .headers()
                                .get("content-length")
                                .and_then(|value| value.to_str().ok())
                                .and_then(|value| value.parse::<u64>().ok())
                                .is_some_and(|length| length != end - start + 1)
                        {
                            continue;
                        }
                        if !matches!(status, 408 | 418 | 429 | 500 | 503 | 504)
                            || return_final_status && attempt == self.parameters.retries
                        {
                            return Ok(response);
                        }
                        if matches!(request_method, "GET" | "POST") {
                            io::copy(&mut response.body_mut().as_reader(), &mut io::sink())
                                .map_err(io_error)?;
                        }
                        last = response_error(
                            status_error(method, &self.display_url, status),
                            &response,
                            b"",
                            self.parameters.httplib,
                        );
                    }
                    Err(error) if self.azure_stats.is_some() => last = azure::transport_error(&error, url),
                    Err(error) => last = request_error(&error, request_method, url, self.parameters.httplib),
                }
            }
            return Err(last);
        }
    }

    fn open(path: &[u8]) -> Result<Self> {
        let url = std::str::from_utf8(path).map_err(io_error)?.to_owned();
        let parameters = Parameters::current(&url)?;
        Self::open_with(url, parameters, None)
    }

    fn open_with(url: String, parameters: Parameters, signing: Option<s3::RequestSigning>) -> Result<Self> {
        let mut file = Self::new_request(url, parameters, signing);
        file.initialize_metadata()?;
        Ok(file)
    }

    fn open_with_display(url: String, display_url: String, parameters: Parameters) -> Result<Self> {
        let mut file = Self::new_request(url, parameters, None);
        file.display_url = display_url;
        file.initialize_metadata()?;
        Ok(file)
    }

    fn new_request(url: String, parameters: Parameters, signing: Option<s3::RequestSigning>) -> Self {
        let agent = Arc::new(client_cache::Client::default());
        let display_url = signing
            .as_ref()
            .map_or_else(|| url.clone(), |s| s.original_path.clone());
        Self {
            throughput: Arc::default(),
            download: download::State::current(&display_url),
            display_url,
            url,
            size: 0,
            modified: 0,
            etag: String::new(),
            parameters,
            agent,
            signing,
            logger: logging::HttpLogger::current(),
            azure_stats: None,
            client: roastedduck_function::file_system::opener()
                .as_ref()
                .map(Arc::downgrade),
            buffer: None,
        }
    }

    /// A handle opened without `FILE_FLAGS_DIRECT_IO` or parallel access
    /// (`!SkipBuffer()`): its reads share the handle's read buffer.
    fn buffered(mut self) -> Self {
        self.buffer = Some(Arc::default());
        self
    }

    fn initialize_metadata(&mut self) -> Result<()> {
        if self.parameters.force_download || self.download.get().is_some() {
            self.size = self.full_download()?.size;
            return Ok(());
        }
        let cache = metadata_cache::Cache::current();
        let cached = cache.as_ref().and_then(|c| c.get(&self.display_url));
        let entry =
            cached.or_else(|| metadata_cache::Cache::listing().and_then(|c| c.get(&self.display_url)));
        if let Some(entry) = entry {
            if let Some(cache) = &cache {
                cache.put(self.display_url.clone(), entry.clone());
            }
            self.size = entry.size;
            self.modified = entry.modified;
            self.etag = entry.etag;
            if let Some(signing) = &self.signing {
                signing.restore_metadata(&entry.version, entry.region);
            }
            return Ok(());
        }
        // `HTTPFileHandle::LoadFileInfo`: only a HEAD that does not return 200 is
        // retried as a two-byte range read, and never after 404 or 301. A 200
        // without a usable length leaves the size 0, which downloads the file.
        let mut response = self.request("HEAD", None)?;
        if response.status().as_u16() != 200 {
            let probed = !matches!(response.status().as_u16(), 301 | 404);
            if probed {
                response = self.request("GET", Some((0, 1)))?;
            }
            let status = response.status().as_u16();
            if !matches!(status, 200 | 202 | 206) {
                // The request layer rejects a failed probe; the handle rejects the rest.
                return Err(self.get_error(&mut response, probed && status >= 400));
            }
            if header_number(&response, "content-length").is_some_and(|length| length != 2) {
                // Upstream rejects the response before reading its body and keeps
                // none of its headers, so the error it reports has no status.
                if !self.parameters.fallback {
                    return Err(Error::new(
                        ErrorKind::Http,
                        format!(
                            "HTTP GET error on '{}' (HTTP 0 Internal Server Error)",
                            self.display_url
                        ),
                    )
                    .with_http_response(0, b"", std::iter::empty::<(&str, &[u8])>(), ""));
                }
                drop(response);
                self.size = self.full_download()?.size;
                return Ok(());
            }
            io::copy(&mut response.body_mut().as_reader(), &mut io::sink()).map_err(io_error)?;
        }
        self.size = response
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split_once('/')?.1.parse::<u64>().ok())
            .or_else(|| header_number(&response, "content-length"))
            .unwrap_or(0);
        if let Some(signing) = &self.signing {
            // Pin from initial metadata (HEAD or its GET fallback), as C++ does.
            // Later data-range responses must not establish or change the pin.
            signing.record_version(response.headers());
        }
        response
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .clone_into(&mut self.etag);
        self.modified = response
            .headers()
            .get("last-modified")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| httpdate::parse_http_date(v).ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |time| time.as_secs().saturating_mul(1_000_000) as i64);
        if self.size == 0 || self.size < self.parameters.download_threshold {
            self.size = self.full_download()?.size;
            return Ok(());
        }
        if let Some(cache) = cache {
            let (version, region) = self
                .signing
                .as_ref()
                .map(s3::RequestSigning::cached_metadata)
                .unwrap_or_default();
            cache.put(
                self.display_url.clone(),
                metadata_cache::Entry {
                    size: self.size,
                    modified: self.modified,
                    etag: self.etag.clone(),
                    version,
                    region,
                },
            );
        }
        Ok(())
    }
    /// The error of a GET or HEAD response the handle does not accept
    /// (`GetHTTPError`). A signed S3 handle reports `S3FileSystem`'s text: about the
    /// request's own URL when the request layer raised it (`request`), about the
    /// handle's path otherwise. The body is consumed, which keeps the connection.
    fn get_error(&self, response: &mut ureq::http::Response<body::Body>, request: bool) -> Error {
        let status = response.status().as_u16();
        let Some(signing) = &self.signing else {
            let _ = io::copy(&mut response.body_mut().as_reader(), &mut io::sink());
            return response_error(
                status_error("GET", &self.display_url, status),
                response,
                b"",
                self.parameters.httplib,
            );
        };
        // The service's error document names the failure; a HEAD has none.
        let mut body = Vec::new();
        if response.body_mut().as_reader().read_to_end(&mut body).is_err() {
            body.clear();
        }
        let info = response.extensions().get::<s3::RequestInfo>().cloned();
        let region = info
            .as_ref()
            .map_or_else(|| signing.effective("GET").request_region().to_owned(), |info| info.region.clone());
        let url = match &info {
            Some(info) if request => info.url.as_str(),
            _ => self.display_url.as_str(),
        };
        response_error(
            signing.response_error(&region, status, &body, url),
            response,
            &body,
            self.parameters.httplib,
        )
    }

    fn full_download(&self) -> Result<Arc<download::Downloaded>> {
        let mut state = self
            .download
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(file) = &*state {
            return Ok(Arc::clone(file));
        }
        let mut response = self.request("GET", None)?;
        if response.status().as_u16() != 200 {
            let failed = response.status().as_u16() >= 400;
            return Err(self.get_error(&mut response, failed));
        }
        let manager = self
            .client
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .and_then(|client| client.external_file_cache())
            .map(|cache| cache.buffer_manager().clone())
            .ok_or_else(|| io_error("Full HTTP download requires a database buffer manager"))?;
        let file = Arc::new(download::Downloaded::read(
            response.body_mut().as_reader(),
            manager,
        )?);
        *state = Some(Arc::clone(&file));
        Ok(file)
    }

    fn range_response(&self, offset: u64, end: u64) -> Result<Option<ureq::http::Response<body::Body>>> {
        let mut response = self.request("GET", Some((offset, end)))?;
        let status = response.status().as_u16();
        if status != 200 && status != 206 {
            return Err(self.get_error(&mut response, status >= 400));
        }
        let etag = response
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        if self.parameters.check_etag
            && !self.etag.is_empty()
            && !etag.is_empty()
            && unquote_etag(&self.etag) != unquote_etag(etag)
        {
            if let Some(cache) = metadata_cache::Cache::current() {
                cache.erase(&self.display_url);
            }
            return Err(response_error(
                Error::new(
                    ErrorKind::Http,
                    format!(
                        "ETag on reading file \"{}\" was initially {} and now it returned {}, this likely means the remote file has changed.\nFor parquet or similar single table sources, consider retrying the query, for persistent FileHandles such as databases consider `DETACH` and re-`ATTACH` \nYou can disable checking etags via `SET unsafe_disable_etag_checks = true;`",
                        self.display_url, self.etag, etag
                    ),
                ),
                &response,
                b"",
                self.parameters.httplib,
            ));
        }
        let expected_length = end - offset + 1;
        let length = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        if length.is_some_and(|length| length != expected_length) || status == 200 && offset != 0 {
            if !self.parameters.fallback {
                return Err(Error::new(ErrorKind::Http, RANGE_NOT_SUPPORTED));
            }
            if let Some(logger) = &self.logger {
                logger.fallback(&self.display_url)?;
            }
            drop(response);
            let downloaded = self.full_download()?;
            if downloaded.size != self.size {
                *self
                    .download
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                return Err(Error::new(
                    ErrorKind::Http,
                    format!(
                        "The size reported by HEAD for '{}' was {} bytes, but the full GET downloaded {} bytes. You can try to resolve this by enabling `SET force_download=true`",
                        self.display_url, self.size, downloaded.size
                    ),
                ));
            }
            return Ok(None);
        }
        if status == 206 {
            let header = response
                .headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| io_error("Range response is missing Content-Range"))?;
            let expected = format!("bytes {offset}-{end}/{}", self.size);
            if header != expected {
                return Err(io_error("HTTP server returned an unexpected Content-Range"));
            }
        }
        Ok(Some(response))
    }
}

impl HttpFile {
    /// One range request filling `out` from `offset` (`TryRangeRequest`); `false` when
    /// the server does not support ranges and the file was downloaded instead.
    fn read_range(&self, offset: u64, out: &mut [u8]) -> Result<bool> {
        let end = offset + out.len() as u64 - 1;
        let start = std::time::Instant::now();
        let Some(mut response) = self.range_response(offset, end)? else {
            return Ok(false);
        };
        // ureq returns once response headers have arrived, before streaming the body.
        let latency = start.elapsed().as_secs_f64();
        let status = response.status().as_u16();
        let mut body = response.body_mut().as_reader();
        if status == 200 && offset != 0 {
            let skipped = io::copy(&mut (&mut body).take(offset), &mut io::sink()).map_err(io_error)?;
            if skipped != offset {
                return Err(io_error("HTTP server returned a short file"));
            }
        }
        body.read_exact(out).map_err(io_error)?;
        finish_range(&mut body)?;
        let total = start.elapsed().as_secs_f64();
        self.throughput
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .record(out.len(), latency, total);
        Ok(true)
    }
}

impl FileHandle for HttpFile {
    fn network_throughput(&self) -> Option<(f64, f64)> {
        self.throughput
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .estimate()
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        if let Some(file) = self.download.get() {
            return file.read_at(offset, buffer);
        }
        if offset >= self.size || buffer.is_empty() {
            return Ok(0);
        }
        let count = buffer
            .len()
            .min(usize::try_from(self.size - offset).unwrap_or(usize::MAX));
        let read = match &self.buffer {
            Some(state) => {
                let mut state = state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                state.read(self.size, offset, &mut buffer[..count], |position, bytes| {
                    self.read_range(position, bytes)
                })?
            }
            None => self.read_range(offset, &mut buffer[..count])?,
        };
        if !read {
            return self.full_download()?.read_at(offset, buffer);
        }
        Ok(count)
    }
    fn write_at(&self, _: u64, _: &[u8]) -> Result<usize> {
        Err(Error::not_implemented("Writing to HTTP files not supported"))
    }
    fn size(&self) -> Result<u64> {
        Ok(self.size)
    }
    fn modified(&self) -> Result<i64> {
        Ok(self.modified)
    }
    fn version_tag(&self) -> Result<String> {
        Ok(self.etag.clone())
    }
    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

/// `open_with_flags` of the HTTP filesystems. Database files are read through it; they
/// are opened for parallel access, which skips the handle's read buffer.
pub(crate) fn open_with_flags(
    filesystem: &dyn FileSystem,
    path: &[u8],
    flags: OpenFlags,
) -> Result<Arc<dyn FileHandle>> {
    if !flags.write {
        filesystem.open_read_direct(path)
    } else if flags.create && flags.truncate && !flags.read {
        filesystem.open(path, true)
    } else {
        Err(Error::not_implemented(
            "Registered filesystem does not support the requested file open flags",
        ))
    }
}

/// Register one instance per database with the existing filesystem registry.
#[derive(Debug, Default)]
pub struct HttpFileSystem;

impl FileSystem for HttpFileSystem {
    fn name(&self) -> &'static str {
        "HTTPFileSystem"
    }
    fn is_remote(&self) -> bool {
        true
    }
    fn handles(&self, path: &[u8]) -> bool {
        path.starts_with(b"http://") || path.starts_with(b"https://")
    }
    fn open(&self, path: &[u8], write: bool) -> Result<Arc<dyn FileHandle>> {
        if write {
            return Err(Error::not_implemented("Writing to HTTP files not supported"));
        }
        HttpFile::open(path)
            .map(|file| logging::logged_file(Arc::new(file.buffered()), "HTTPFileSystem", path))
    }
    fn open_read_direct(&self, path: &[u8]) -> Result<Arc<dyn FileHandle>> {
        HttpFile::open(path).map(|file| logging::logged_file(Arc::new(file), "HTTPFileSystem", path))
    }
    fn open_with_flags(&self, path: &[u8], flags: OpenFlags) -> Result<Arc<dyn FileHandle>> {
        open_with_flags(self, path, flags)
    }
    fn glob(&self, path: &[u8]) -> Result<Vec<ByteString>> {
        let allow = roastedduck_function::file_system::opener()
            .and_then(|c| c.settings())
            .and_then(|s| s.current_setting("allow_asterisks_in_http_paths").ok())
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if path.contains(&b'*') && !allow {
            return Err(Error::invalid_input(
                "Globs (`*`) for generic HTTP file is are not supported.\nConsider `SET allow_asterisks_in_http_paths = true;` to allow this behaviour",
            ));
        }
        Ok(vec![path.into()])
    }
    fn is_file(&self, path: &[u8]) -> Result<bool> {
        // HTTPFileSystem::FileExists catches failed probes. In particular a
        // presigned database URL does not authorize its optional WAL sidecar.
        Ok(self.open(path, false).is_ok())
    }
    fn is_dir(&self, _: &[u8]) -> Result<bool> {
        Ok(false)
    }
    fn mkdir(&self, _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("HTTP directories are not supported"))
    }
    fn remove(&self, _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("Removing HTTP files is not supported"))
    }
    fn rename(&self, _: &[u8], _: &[u8]) -> Result<()> {
        Err(Error::not_implemented("Moving HTTP files is not supported"))
    }
}

#[cfg(test)]
mod http_metadata_tests;

mod response_header_order;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_estimates_separate_response_latency_from_transfer_time() {
        let mut measurements = NetworkThroughput::default();
        measurements.record(65_535, 0.25, 0.5);
        assert_eq!(measurements.estimate(), None);
        measurements.record(65_536, 0.75, 1.0);
        assert_eq!(measurements.estimate(), Some((0.5, 262_144.0)));
        // Three short reads refine latency but cannot lower the bandwidth estimate.
        for _ in 0..3 {
            measurements.record(1024, 0.5, 2.0);
        }
        measurements.record(65_536, 0.25, 0.75);
        let (latency, bandwidth) = measurements.estimate().unwrap();
        assert!((latency - 0.45).abs() < 1e-12);
        assert!((bandwidth - 235_929.6).abs() < 1e-8);
    }

    const MB: u64 = 1 << 20;

    /// Reads `length` bytes at `offset` of a `size`-byte file whose byte `i` is `i % 251`,
    /// checks them, and returns the ranges requested.
    fn read(buffer: &mut ReadBuffer, size: u64, offset: u64, length: usize) -> Vec<(u64, u64)> {
        let mut requests = Vec::new();
        let mut out = vec![0; length];
        let read = buffer.read(size, offset, &mut out, |position, bytes| {
            requests.push((position, bytes.len() as u64));
            for (index, byte) in bytes.iter_mut().enumerate() {
                *byte = ((position + index as u64) % 251) as u8;
            }
            Ok(true)
        });
        assert!(read.unwrap());
        assert!(
            out.iter()
                .enumerate()
                .all(|(index, byte)| *byte == ((offset + index as u64) % 251) as u8)
        );
        requests
    }

    #[test]
    fn sequential_reads_double_the_buffer() {
        let size = 80 * MB;
        let mut buffer = ReadBuffer::default();
        let mut requests = Vec::new();
        let mut offset = 0;
        while offset < size {
            requests.extend(read(&mut buffer, size, offset, 32 << 10));
            offset += 32 << 10;
        }
        assert_eq!(
            requests,
            [
                (0, MB),
                (MB, 2 * MB),
                (3 * MB, 4 * MB),
                (7 * MB, 8 * MB),
                (15 * MB, 16 * MB),
                (31 * MB, 32 * MB),
                (63 * MB, 17 * MB),
            ]
        );
    }

    #[test]
    fn a_rewind_keeps_the_grown_buffer() {
        let size = 10 * MB;
        let mut buffer = ReadBuffer::default();
        let mut offset = 0;
        while offset < size {
            read(&mut buffer, size, offset, 64 << 10);
            offset += 64 << 10;
        }
        // 1, 2, 4 MiB and the rest were read; the buffer is now 8 MiB.
        assert_eq!(read(&mut buffer, size, 0, 64 << 10), [(0, 8 * MB)]);
        assert_eq!(read(&mut buffer, size, 64 << 10, 64 << 10), []);
        assert_eq!(read(&mut buffer, size, 8 * MB, 10), [(8 * MB, 2 * MB)]);
    }

    #[test]
    fn large_reads_bypass_the_buffer() {
        let size = 10 * MB;
        let mut buffer = ReadBuffer::default();
        assert_eq!(read(&mut buffer, size, 0, 3 * MB as usize), [(0, 3 * MB)]);
        // The direct read counts as the last request: the next refill is sequential.
        assert_eq!(read(&mut buffer, size, 3 * MB, 10), [(3 * MB, 2 * MB)]);
        // A read that starts inside the buffer takes its tail before going direct.
        assert_eq!(
            read(&mut buffer, size, 4 * MB, 5 * MB as usize),
            [(5 * MB, 4 * MB)]
        );
        // The end of the file bounds the buffer.
        assert_eq!(read(&mut buffer, size, 9 * MB, MB as usize), [(9 * MB, MB)]);
    }

    #[test]
    fn a_failed_refill_leaves_nothing_buffered() {
        let mut buffer = ReadBuffer::default();
        let mut out = [0; 16];
        let failed = buffer.read(4 * MB, 0, &mut out, |_, _| Err(io_error("refused")));
        assert!(failed.is_err());
        let abandoned = buffer.read(4 * MB, 0, &mut out, |_, _| Ok(false));
        assert!(!abandoned.unwrap());
        assert_eq!(read(&mut buffer, 4 * MB, 0, 16), [(0, MB)]);
    }
}
