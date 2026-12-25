//! The settings and HTTP secrets for a protocol that has its own HTTP client, as DuckDB's
//! extensions get them from `HTTPUtil::InitializeParameters`.

use roastedduck_common::Result;

use crate::io_error;
use crate::openssl_tls;
use crate::parameters::Parameters;
use crate::transport::{Transports, uses_tls};

/// How the current client connects to one URL.
#[derive(Debug)]
pub struct ConnectionParameters {
    parameters: Parameters,
    headers: Vec<(String, String)>,
    tls: openssl_tls::TlsConnector,
}

impl ConnectionParameters {
    /// Those of the client whose query the thread works on.
    pub fn current(url: &str) -> Result<Self> {
        let parameters = Parameters::current(url)?;
        let mut headers = Vec::new();
        parameters.configure(&mut headers);
        let transports = Transports::current();
        if uses_tls(url) {
            parameters.route.verify_certificates(transports.certificates())?;
        }
        Ok(Self {
            tls: parameters.route.tls(transports.certificates()),
            headers,
            parameters,
        })
    }

    /// The headers of every request.
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The host and the port of the proxy, if there is one.
    pub fn proxy(&self) -> Option<(&str, u16)> {
        let proxy = self.parameters.route.proxy.as_ref()?;
        Some((&proxy.host, proxy.port))
    }

    /// The user and the password for the proxy, if it wants them.
    pub fn proxy_login(&self) -> Option<(&str, &str)> {
        let route = &self.parameters.route;
        (!route.proxy_user.is_empty()).then_some((&route.proxy_user, &route.proxy_password))
    }

    /// A TLS session, before its handshake, that trusts what the settings say.
    pub fn tls_session(&self, host: &str) -> Result<openssl::ssl::Ssl> {
        self.tls.session(host).map_err(io_error)
    }
}
