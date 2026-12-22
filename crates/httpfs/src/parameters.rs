//! How the requests for one URL are sent: the settings of the connection and the HTTP secret
//! that covers the URL (`HTTPFSParams` and `HTTPParametersInitializer`).
use std::sync::Arc;
use std::time::Duration;

use roastedduck_common::{Error, Result};
use roastedduck_function::external_file_cache::CacheValidationMode;
use roastedduck_function::{FunctionClient, SettingsSource};
use roastedduck_types::Value;
use ureq::unversioned::transport::{Connector as _, TcpConnector};

use crate::certificates::{self, Bundle, Certificates};
use crate::retry::Policy;
use crate::{HTTP_SECRET_RESOLVER_KEY, HttpSecretResolver, io_error, openssl_tls, proxy, transport};

pub(crate) type Header = (String, String);

/// Sets a header, replacing one whose name differs only by case.
pub(crate) fn set_header(headers: &mut Vec<Header>, name: impl Into<String>, value: impl Into<String>) {
    let (name, value) = (name.into(), value.into());
    match headers
        .iter_mut()
        .find(|(known, _)| known.eq_ignore_ascii_case(&name))
    {
        Some((_, known)) => *known = value,
        None => headers.push((name, value)),
    }
}

pub(crate) fn has_header(headers: &[Header], name: &str) -> bool {
    headers.iter().any(|(known, _)| known.eq_ignore_ascii_case(name))
}

/// The host and the port of `http_proxy` (`ParseHTTPProxyHost`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Proxy {
    pub host: String,
    pub port: u16,
}

impl Proxy {
    /// The host and the port of a proxy's URL, as curl reads it.
    pub(crate) fn of_url(url: &str) -> Result<Option<Self>> {
        if url.is_empty() {
            return Ok(None);
        }
        let proxy = ureq::Proxy::new(url).map_err(io_error)?;
        Ok(Some(Self {
            host: proxy.host().to_owned(),
            port: proxy.port(),
        }))
    }

    fn parse(text: &str) -> Result<Option<Self>> {
        if text.is_empty() {
            return Ok(None);
        }
        let parts: Vec<_> = text.strip_prefix("http://").unwrap_or(text).split(':').collect();
        let (host, port) = match parts[..] {
            [host] => (host, 80),
            [host, port] => {
                let port = port.trim().parse().map_err(|_| {
                    Error::invalid_input(format!("Failed to parse port from http_proxy '{text}'"))
                })?;
                (host, port)
            }
            _ => {
                return Err(Error::invalid_input(format!(
                    "Failed to parse http_proxy '{text}' into a host and port"
                )));
            }
        };
        Ok(Some(Self {
            host: host.to_owned(),
            port,
        }))
    }
}

/// What a connection depends on besides its host: requests that agree on it share idle
/// connections (`HTTPFSConnectionConfig`).
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Route {
    pub verify: bool,
    /// Whether `httpfs_client_implementation` asks for the deprecated client: its error texts
    /// and defaults apply.
    pub httplib: bool,
    /// `ca_cert_file`.
    pub ca: String,
    /// Whether the client opens the certificate file itself, past the file system of the
    /// database and what its settings allow.
    pub opens_certificates: bool,
    /// Whether the connection is kept after a request (`http_keep_alive` and
    /// `httpfs_connection_caching`).
    pub keep: bool,
    pub proxy: Option<Proxy>,
    pub proxy_user: String,
    pub proxy_password: String,
}

impl std::fmt::Debug for Route {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Route")
            .field("verify", &self.verify)
            .field("keep", &self.keep)
            .finish_non_exhaustive()
    }
}

impl Route {
    /// How long an idle connection is kept, as curl does.
    const MOST_IDLE: Duration = Duration::from_secs(118);

    /// The certificates that a server's certificate has to come from.
    pub(crate) fn bundle(&self, certificates: &Certificates) -> Result<Bundle> {
        if !self.verify {
            Ok(None)
        } else if self.opens_certificates {
            certificates::unrestricted_bundle(&self.ca)
        } else {
            certificates.bundle(&self.ca)
        }
    }

    /// Fails if a client cannot be set up for a URL with TLS because of its certificates.
    pub(crate) fn verify_certificates(&self, certificates: &Certificates) -> Result<()> {
        if self.opens_certificates {
            return Ok(());
        }
        let bundle = self.bundle(certificates)?;
        if !self.httplib && bundle.is_some_and(|bundle| bundle.is_empty()) {
            return Err(refused_curl_option(40309));
        }
        Ok(())
    }

    /// What makes the TLS sessions of these connections.
    pub(crate) fn tls(&self, certificates: &Arc<Certificates>) -> openssl_tls::TlsConnector {
        openssl_tls::TlsConnector::new(self.clone(), Arc::clone(certificates))
    }

    pub(crate) fn agent(&self, certificates: &Arc<Certificates>) -> Result<ureq::Agent> {
        let tls = self.tls(certificates);
        let idle = if self.keep { transport::MOST_AUTOMATIC } else { 0 };
        let mut config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .proxy(None)
            .max_redirects(0)
            .max_idle_connections(idle)
            .max_idle_connections_per_host(idle)
            .max_idle_age(Self::MOST_IDLE);
        if let Some(proxy) = &self.proxy {
            let mut builder = ureq::Proxy::builder(ureq::ProxyProtocol::Http)
                .host(&proxy.host)
                .port(proxy.port);
            if !self.proxy_user.is_empty() {
                if !self.httplib {
                    verify_curl_option(10175, &self.proxy_user)?;
                    verify_curl_option(10176, &self.proxy_password)?;
                }
                builder = builder.username(&self.proxy_user).password(&self.proxy_password);
            }
            config = config.proxy(Some(builder.build().map_err(io_error)?));
        }
        let connector =
            ().chain(proxy::ProxyConnector)
                .chain(TcpConnector::default())
                .chain(tls)
                .chain(transport::NewConnection);
        let resolver = proxy::RequestResolver {
            knows_localhost: !self.httplib,
        };
        Ok(ureq::Agent::with_parts(config.build(), connector, resolver))
    }
}

/// Curl refuses longer texts (`CURL_MAX_INPUT_LENGTH`).
const LONGEST_CURL_OPTION: usize = 8_000_000;

fn verify_curl_option(option: u32, value: &str) -> Result<()> {
    if value.len() > LONGEST_CURL_OPTION {
        return Err(refused_curl_option(option));
    }
    Ok(())
}

fn refused_curl_option(option: u32) -> Error {
    io_error(format!(
        "Failed to set curl option {option}: A libcurl function was given a bad argument"
    ))
}

#[derive(Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent DuckDB settings, each a boolean"
)]
pub(crate) struct Parameters {
    /// Seconds to connect, and seconds a transfer may stall.
    pub timeout: u64,
    pub retry: Policy,
    pub route: Route,
    pub fallback: bool,
    pub force_download: bool,
    pub download_threshold: u64,
    pub check_etag: bool,
    /// Whether the caching headers of responses count for nothing: the user turned the file
    /// cache on, or its validation off.
    pub ignores_cache_policy: bool,
    pub user_agent: String,
    pub bearer_token: String,
    /// Whether redirects are followed.
    pub follows_redirects: bool,
    /// `extra_http_headers` of the setting and the secret. Names that differ only by case are
    /// kept apart.
    pub extra_headers: Vec<Header>,
}

impl std::fmt::Debug for Parameters {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Parameters")
            .field("timeout", &self.timeout)
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}

/// The settings of the client whose query the thread works on.
struct Settings(Option<std::sync::Arc<dyn SettingsSource>>);

impl Settings {
    fn get(&self, name: &str) -> Option<Value> {
        let value = self.0.as_ref()?.current_setting(name).ok()?;
        (!value.is_null()).then_some(value)
    }

    fn text(&self, name: &str) -> String {
        self.get(name)
            .and_then(|value| value.to_varchar().ok())
            .unwrap_or_default()
    }

    fn boolean(&self, name: &str, fallback: bool) -> bool {
        self.get(name)
            .and_then(|value| value.as_bool())
            .unwrap_or(fallback)
    }

    fn number(&self, name: &str, fallback: u64) -> u64 {
        self.get(name)
            .and_then(|value| value.as_u64())
            .unwrap_or(fallback)
    }
}

fn merge_header(headers: &mut Vec<Header>, name: String, value: String) {
    match headers.iter_mut().find(|(known, _)| *known == name) {
        Some((_, known)) => *known = value,
        None => headers.push((name, value)),
    }
}

/// The entries of a `MAP(VARCHAR, VARCHAR)` of headers.
pub fn headers_of(map: &Value) -> Result<Vec<Header>> {
    let mut headers = Vec::new();
    for entry in map.children().unwrap_or_default() {
        let Some([name, value]) = entry.children() else {
            return Err(Error::invalid_input(format!(
                "extra_http_headers must be a MAP(VARCHAR, VARCHAR), got \"{}\"",
                map.logical_type()
            )));
        };
        let name = name.to_varchar()?;
        if value.is_null() {
            return Err(Error::invalid_input(format!(
                "extra_http_headers value for \"{name}\" must not be NULL"
            )));
        }
        merge_header(&mut headers, name, value.to_varchar()?);
    }
    Ok(headers)
}

impl Parameters {
    /// The settings alone.
    pub(crate) fn without_secret(url: &str) -> Result<Self> {
        Self::of_settings(url, roastedduck_function::file_system::opener().as_deref())
    }

    /// The settings, and the HTTP secret that covers `url`.
    pub(crate) fn current(url: &str) -> Result<Self> {
        Self::with_secret_of(url, &["http"])
    }

    /// The settings, and the first secret of these types that covers `path`.
    pub(crate) fn with_secret_of(path: &str, kinds: &[&str]) -> Result<Self> {
        let client = roastedduck_function::file_system::opener();
        let mut parameters = Self::of_settings(path, client.as_deref())?;
        let Some(resolver) = client
            .and_then(|client| client.object_cache())
            .and_then(|cache| cache.get::<HttpSecretResolver>(HTTP_SECRET_RESOLVER_KEY))
        else {
            return Ok(parameters);
        };
        parameters.user_agent = resolver.0.user_agent();
        let secret = resolver.0.resolve(path, kinds)?;
        let Some(secret) = secret else {
            return Ok(parameters);
        };
        if let Some(token) = secret.bearer_token {
            parameters.bearer_token = token;
        }
        for (name, value) in secret.headers {
            merge_header(&mut parameters.extra_headers, name, value);
        }
        let route = &mut parameters.route;
        if let Some(verify) = secret.verify_ssl {
            route.verify = verify;
        }
        if let Some(proxy) = Proxy::parse(secret.proxy.as_deref().unwrap_or_default())? {
            route.proxy = Some(proxy);
        }
        if let Some(user) = secret.proxy_user {
            route.proxy_user = user;
        }
        if let Some(password) = secret.proxy_password {
            route.proxy_password = password;
        }
        Ok(parameters)
    }

    fn of_settings(url: &str, client: Option<&FunctionClient>) -> Result<Self> {
        let settings = Settings(client.and_then(FunctionClient::settings));
        let httplib = settings.text("httpfs_client_implementation") == "httplib";
        let verify = if httplib {
            settings.boolean("enable_server_cert_verification", false)
        } else {
            settings.boolean("enable_curl_server_cert_verification", true)
        };
        let user_enabled_cache = settings
            .0
            .as_ref()
            .and_then(|settings| settings.user_setting("enable_external_file_cache"))
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        let backoff = settings
            .get("http_retry_backoff")
            .and_then(|value| value.as_f64());
        Ok(Self {
            timeout: settings.number("http_timeout", 30),
            retry: Policy {
                retries: settings.number("http_retries", 3),
                wait_ms: settings.number("http_retry_wait_ms", 100),
                backoff: backoff.unwrap_or(4.0) as f32,
                quota_throttled: settings.boolean("http_retry_quota_throttled", true),
                throttled_wait_ms: settings.number("http_retry_throttled_wait_ms", 0),
            },
            route: Route {
                verify,
                httplib,
                ca: settings.text("ca_cert_file"),
                opens_certificates: false,
                keep: settings.boolean("http_keep_alive", true)
                    && settings.boolean("httpfs_connection_caching", true),
                proxy: Proxy::parse(&settings.text("http_proxy"))?,
                proxy_user: settings.text("http_proxy_username"),
                proxy_password: settings.text("http_proxy_password"),
            },
            fallback: settings.boolean("auto_fallback_to_full_download", true),
            force_download: settings.boolean("force_download", false),
            download_threshold: settings.number("force_download_threshold", 0),
            check_etag: !settings.boolean("unsafe_disable_etag_checks", false),
            ignores_cache_policy: user_enabled_cache
                || !CacheValidationMode::of_client(client).should_validate(url),
            user_agent: String::new(),
            bearer_token: String::new(),
            follows_redirects: true,
            extra_headers: settings
                .get("extra_http_headers")
                .map_or_else(|| Ok(Vec::new()), |map| headers_of(&map))?,
        })
    }

    /// Whether requests of both are answered as for the same user.
    pub(crate) fn identifies_like(&self, other: &Self) -> bool {
        self.route == other.route
            && self.bearer_token == other.bearer_token
            && self.extra_headers == other.extra_headers
    }

    /// These parameters with what `fresh` says about the user.
    pub(crate) fn identified_by(&self, fresh: Self) -> Self {
        Self {
            route: fresh.route,
            bearer_token: fresh.bearer_token,
            extra_headers: fresh.extra_headers,
            ..self.clone()
        }
    }

    /// Adds to `headers` what every request of these parameters carries. A header the user
    /// configured replaces one of the request.
    pub(crate) fn configure(&self, headers: &mut Vec<Header>) {
        if !self.user_agent.is_empty() && !has_header(headers, "User-Agent") {
            headers.push(("User-Agent".into(), self.user_agent.clone()));
        }
        for (name, value) in &self.extra_headers {
            set_header(headers, name.as_str(), value.as_str());
        }
        if !self.bearer_token.is_empty() && !has_header(headers, "Authorization") {
            headers.push(("Authorization".into(), format!("Bearer {}", self.bearer_token)));
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn proxies_are_parsed_into_host_and_port() {
        let proxy = |host: &str, port| {
            Some(Proxy {
                host: host.into(),
                port,
            })
        };
        assert_eq!(Proxy::parse("").unwrap(), None);
        assert_eq!(Proxy::parse("proxy").unwrap(), proxy("proxy", 80));
        assert_eq!(Proxy::parse("http://proxy:3128").unwrap(), proxy("proxy", 3128));
        for (text, message) in [
            ("proxy:x", "Failed to parse port from http_proxy 'proxy:x'"),
            ("a:1:2", "Failed to parse http_proxy 'a:1:2' into a host and port"),
        ] {
            assert_eq!(Proxy::parse(text).unwrap_err().raw_message(), message);
        }
    }

    #[test]
    fn configured_headers_replace_those_of_the_request() {
        let mut parameters = Parameters::of_settings("http://host/file", None).unwrap();
        parameters.user_agent = "agent".into();
        parameters.bearer_token = "token".into();
        parameters.extra_headers = vec![("range".into(), "none".into()), ("X-Own".into(), "1".into())];
        let mut headers = vec![("Range".to_owned(), "bytes=0-1".to_owned())];
        parameters.configure(&mut headers);
        let expected = [
            ("Range", "none"),
            ("User-Agent", "agent"),
            ("X-Own", "1"),
            ("Authorization", "Bearer token"),
        ];
        assert_eq!(
            headers,
            expected.map(|(name, value)| (name.to_owned(), value.to_owned()))
        );
        parameters
            .extra_headers
            .push(("authorization".into(), "own".into()));
        let mut headers = Vec::new();
        parameters.configure(&mut headers);
        assert!(!headers.iter().any(|(_, value)| value == "Bearer token"));
    }
}
