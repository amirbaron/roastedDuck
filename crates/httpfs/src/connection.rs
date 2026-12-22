//! The settings and HTTP secrets for a protocol that has its own HTTP client, as DuckDB's
//! extensions get them from `HTTPUtil::InitializeParameters`.

use std::time::Duration;

use roastedduck_common::Result;

use crate::{Parameters, io_error, openssl_tls};

/// How the current client connects to one URL.
#[derive(Debug)]
pub struct ConnectionParameters {
    parameters: Parameters,
    tls: openssl_tls::TlsConnector,
}

impl ConnectionParameters {
    /// Those of the client whose query the thread works on.
    pub fn current(url: &str) -> Result<Self> {
        let parameters = Parameters::current(url)?;
        if !parameters.ca.is_empty() {
            roastedduck_function::file_system::verify_can_access_file(&parameters.ca)?;
        }
        Ok(Self {
            tls: parameters.tls_connector(),
            parameters,
        })
    }

    /// The headers of every request.
    pub fn headers(&self) -> &[(String, String)] {
        &self.parameters.headers
    }

    /// The host and the port of the proxy, if there is one.
    pub fn proxy(&self) -> Result<Option<(String, u16)>> {
        if self.parameters.proxy.is_empty() {
            return Ok(None);
        }
        let proxy = ureq::Proxy::new(&self.parameters.proxy).map_err(io_error)?;
        Ok(Some((proxy.host().to_owned(), proxy.port())))
    }

    /// The user and the password for the proxy, if it wants them.
    pub fn proxy_login(&self) -> Option<(&str, &str)> {
        let Parameters {
            proxy_user,
            proxy_password,
            ..
        } = &self.parameters;
        (!proxy_user.is_empty()).then_some((proxy_user.as_str(), proxy_password.as_str()))
    }

    /// How often to try again, the time before the first new try, and how much longer to wait
    /// before each further one.
    pub const fn retries(&self) -> (u64, Duration, f64) {
        let Parameters {
            retries,
            wait_ms,
            backoff,
            ..
        } = &self.parameters;
        (*retries, Duration::from_millis(*wait_ms), *backoff)
    }

    /// A TLS session, before its handshake, that trusts what the settings say.
    pub fn tls_session(&self, host: &str) -> Result<openssl::ssl::Ssl> {
        self.tls.session(host).map_err(io_error)
    }
}
