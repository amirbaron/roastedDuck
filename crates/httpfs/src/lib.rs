//! Remote files: HTTP(S), S3 and its relatives, Hugging Face and Azure. Data is cached by the
//! engine, not here.
use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result};

pub mod azure;
mod body;
mod certificates;
mod connection;
mod download;
mod exchange;
mod extension;
mod failure;
mod file;
mod freshness;
mod http;
pub mod huggingface;
mod logging;
mod metadata_cache;
mod openssl_tls;
mod parameters;
mod proxy;
mod read_buffer;
mod redirect;
mod request;
mod response_header_order;
mod retry;
pub mod s3;
mod settings;
mod throughput;
mod transport;

#[cfg(test)]
mod http_metadata_tests;

pub use body::BodyReader;
pub use connection::ConnectionParameters;
pub use exchange::{Answer, exchange};
pub use extension::{
    ExtensionResponse, certificate_verification_disabled, extension_get, extension_headers,
};
pub(crate) use failure::failure_reason;
pub use http::HttpFileSystem;
pub(crate) use http::{open_with_flags, unless_missing};
pub use logging::{HttpLogger, Reply, Sent, log_type};
pub use parameters::headers_of;
pub use settings::options;

fn io_error(error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Io, error.to_string())
}

/// Finds the secrets of the database for HTTP requests.
pub trait ResolveHttpSecret: std::fmt::Debug + Send + Sync {
    fn user_agent(&self) -> String;
    /// What the first secret of these types that covers `url` says about HTTP.
    fn resolve(&self, url: &str, kinds: &[&str]) -> Result<Option<HttpSecret>>;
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
