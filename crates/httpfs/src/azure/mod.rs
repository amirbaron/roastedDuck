//! roastedDuck's compatible Azure filesystem implementation.
//! Uses the shared Rust transport; no Azure C++ SDK or extension binary is loaded.
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::Value;
use std::collections::BTreeMap;
use std::sync::Arc;

mod blob;
mod certificate;
mod client;
mod config;
mod dfs;
mod identity;
mod process;
mod url;
use super::io_error;
use super::metadata_cache::{Cache, Entry};
pub use blob::AzureBlobFileSystem;
pub use config::options;
pub use dfs::AzureDfsFileSystem;

pub const SECRET_RESOLVER_KEY: &str = "roastedduck.azure_secret_resolver";

#[derive(Clone)]
pub struct AzureSecret {
    /// The secret storage it is in: secrets of two storages can have the same name.
    pub storage: String,
    pub name: String,
    pub provider: String,
    pub values: BTreeMap<String, Value>,
}
impl std::fmt::Debug for AzureSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AzureSecret")
            .field("provider", &self.provider)
            .finish_non_exhaustive()
    }
}
pub trait ResolveAzureSecret: std::fmt::Debug + Send + Sync {
    fn resolve(&self, path: &str) -> Result<Option<AzureSecret>>;
    fn user_agent(&self) -> String;
}
#[derive(Debug)]
pub struct SecretResolver(pub Arc<dyn ResolveAzureSecret>);

fn setting(name: &str, fallback: &str) -> String {
    roastedduck_function::file_system::opener()
        .and_then(|c| c.settings())
        .and_then(|s| s.current_setting(name).ok())
        .filter(|v| !v.is_null())
        .and_then(|v| v.to_varchar().ok())
        .unwrap_or_else(|| fallback.into())
}

/// A file or directory of a listing. A file has the metadata that lets a reader open it
/// without asking for its properties (`ExtendedOpenFileInfo`), if the listing has all of it.
struct Listed {
    name: String,
    directory: bool,
    metadata: Option<Entry>,
}

impl Listed {
    fn metadata(size: Option<&str>, modified: Option<&str>, etag: Option<&str>) -> Option<Entry> {
        Some(Entry {
            size: size?.parse().ok()?,
            modified: http_date(modified?)?,
            etag: etag
                .map(strip_etag_quotes)
                .filter(|etag| !etag.is_empty())?
                .into(),
            ..Entry::default()
        })
    }

    /// The path of a glob's match. Its metadata is kept until the statement ends.
    fn matched(self, prefix: &str) -> roastedduck_common::ByteString {
        let path = format!("{prefix}{}", self.name);
        if let (Some(cache), Some(metadata)) = (Cache::listing(), self.metadata) {
            cache.put(path.clone(), metadata);
        }
        path.into()
    }
}

/// `AzureStorageFileSystem::StripETagQuotes`.
fn strip_etag_quotes(etag: &str) -> &str {
    etag.strip_prefix('"')
        .and_then(|etag| etag.strip_suffix('"'))
        .unwrap_or(etag)
}

/// Microseconds since the epoch.
fn http_date(text: &str) -> Option<i64> {
    let time = httpdate::parse_http_date(text).ok()?;
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(since.as_micros()).ok()
}

/// `StringUtil::Split(path, "/")`: repeated separators count once.
fn components(path: &str) -> Vec<&str> {
    let parts: Vec<_> = path.split('/').filter(|part| !part.is_empty()).collect();
    if parts.is_empty() { vec![path] } else { parts }
}

/// `AzureStorageFileSystem::AsDirectoryPath`: a secret for `<directory>/` also covers the
/// directory itself.
fn as_directory(path: &str) -> String {
    if path.ends_with('/') {
        path.into()
    } else {
        format!("{path}/")
    }
}

/// An error the Azure SDK raises itself. Upstream leaves its type open unless it catches it.
fn sdk_error(message: impl Into<std::borrow::Cow<'static, str>>) -> Error {
    Error::new(ErrorKind::Invalid, message)
}

/// The error of a request that got no response, in the words of the SDK's transport.
pub(crate) fn transport_error(error: &ureq::Error, url: &str) -> Error {
    let reason = super::failure_reason(error, url, false);
    if matches!(error, ureq::Error::Timeout(limit) if *limit != ureq::Timeout::Connect) {
        return sdk_error(reason);
    }
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    let host = rest.split(['/', '?']).next().unwrap_or_default();
    sdk_error(format!(
        "Fail to get a new connection for: {scheme}://{host}. {reason}"
    ))
}

fn check_interrupt() -> Result<()> {
    if roastedduck_function::file_system::opener()
        .and_then(|c| c.interrupt_flag())
        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
    {
        return Err(Error::new(ErrorKind::Interrupt, "Interrupted!"));
    }
    Ok(())
}
