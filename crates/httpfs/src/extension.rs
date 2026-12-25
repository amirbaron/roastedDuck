//! What the installer of extensions needs: downloads over the configured TLS and proxy, when
//! HTTPFS is loaded. Retries and publication stay in the core.
use roastedduck_common::{ByteString, Result};

use crate::body::BodyReader;
use crate::failure::failure_reason;
use crate::parameters::{Parameters, set_header};
use crate::request::{Request, Session};
use crate::{HTTP_SECRET_RESOLVER_KEY, HttpSecretResolver, proxy, response_header_order};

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
        .resolve(url, &["http"])?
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

/// The headers of a response in the order in which DuckDB's HTTP client stores them.
pub fn extension_headers(mut headers: Vec<(String, Vec<u8>)>, httplib: bool) -> Vec<(String, Vec<u8>)> {
    response_header_order::input_order(&headers, httplib)
        .into_iter()
        .map(|index| std::mem::take(&mut headers[index]))
        .collect()
}

/// One `GET` as the installer of DuckDB makes it: without redirects or a kept connection, and
/// only if the file differs from the one with `etag`.
pub fn extension_get(url: &str, etag: Option<&[u8]>) -> std::result::Result<ExtensionResponse, String> {
    let message = |error: roastedduck_common::Error| error.raw_message().into_owned();
    let mut parameters = Parameters::current(url).map_err(message)?;
    parameters.follows_redirects = false;
    parameters.route.keep = false;
    parameters.retry.retries = 0;
    let httplib = parameters.route.httplib;
    let mut headers = Vec::new();
    parameters.configure(&mut headers);
    if let Some(etag) = etag {
        let etag = std::str::from_utf8(etag).map_err(|_| "Invalid extension ETag".to_owned())?;
        set_header(&mut headers, "If-None-Match", etag);
    }
    let request = Request {
        method: ureq::http::Method::GET,
        url,
        access: None,
        headers,
        body: &[],
    };
    let answer = Session::current().call(&parameters, &request).map_err(message)?;
    let mut answer = answer.map_err(|error| {
        if matches!(&error, ureq::Error::Other(error) if error.is::<proxy::ProxyNameResolutionError>()) {
            if httplib {
                "Failed to connect"
            } else {
                "Could not resolve proxy name"
            }
            .to_owned()
        } else {
            format!(
                "{} error for HTTP GET to '{url}'",
                failure_reason(&error, url, httplib)
            )
        }
    })?;
    let etag = answer
        .headers()
        .get("etag")
        .map_or_else(ByteString::new, |value| value.as_bytes().into());
    let (reason, headers) = crate::request::received(&mut answer, httplib);
    Ok(ExtensionResponse {
        status: answer.status().as_u16(),
        etag,
        reason: reason.into(),
        headers,
        body: answer.into_body().into_reader(),
    })
}
