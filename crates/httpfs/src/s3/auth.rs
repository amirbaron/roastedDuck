//! What requests for an S3 URL are signed with and where they go: the secret that covers the
//! URL, the settings, and the parameters of the URL (`S3AuthResolver`).
use std::collections::BTreeMap;

use md5::{Digest as _, Md5};
use roastedduck_common::{Error, Result};
use roastedduck_function::SettingScope;
use roastedduck_types::Value;
use roastedduck_types::blob::{parse_base64, write_base64};

use super::endpoint::Endpoint;
use super::provider::{Kind, Provider, Route};
use super::settings::{LEGACY_URL_HINT, Shared};
use super::{SECRET_RESOLVER_KEY, SecretResolver, url};
use crate::io_error;

fn base64(bytes: &[u8]) -> String {
    let mut text = Vec::new();
    write_base64(bytes, &mut text);
    text.into_iter().map(char::from).collect()
}

pub(super) fn base64_md5(bytes: &[u8]) -> String {
    base64(&Md5::digest(bytes))
}

/// `SSE_C_KEY`: the key a server encrypts an object with and forgets.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct CustomerKey {
    /// In base 64, like its hash.
    pub key: String,
    pub md5: String,
}

impl CustomerKey {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        let mut key = Vec::new();
        let parsed = parse_base64(text.as_bytes(), &mut key).is_ok();
        if !parsed || key.len() != 32 || base64(&key) != text {
            return Err(Error::invalid_input(
                "SSE_C_KEY must be a valid base64-encoded 256-bit key",
            ));
        }
        Ok(Self {
            key: text.to_owned(),
            md5: base64_md5(&key),
        })
    }
}

/// Refuses an `SSE_C_KEY` that is not 256 bits in base 64.
pub fn verify_customer_key(text: &str) -> Result<()> {
    CustomerKey::parse(text).map(drop)
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Credentials {
    pub region: String,
    pub key_id: String,
    pub secret: String,
    pub session_token: String,
    /// The `OAuth2` token of a GCS secret.
    pub bearer_token: String,
}

impl Credentials {
    pub(super) fn are_missing(&self) -> bool {
        self.key_id.is_empty() && self.secret.is_empty()
    }
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub kms_key_id: String,
    pub customer_key: Option<CustomerKey>,
    pub requester_pays: bool,
    /// The project a GCS request is billed to.
    pub user_project: String,
}

/// How URLs are read and which host serves them.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent DuckDB settings, each a boolean"
)]
pub(crate) struct UrlRules {
    pub endpoint: Endpoint,
    /// Whether the endpoint follows the region.
    pub automatic: bool,
    pub path_style: bool,
    pub compatibility: bool,
    /// Whether a parameter of the URL chose the host.
    pub endpoint_from_url: bool,
    pub parameters: bool,
    global_endpoint: bool,
}

impl UrlRules {
    /// Whether `?` starts parameters instead of being a part of the key.
    pub(crate) fn reads_parameters(&self) -> bool {
        self.parameters && !self.compatibility
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Auth {
    pub provider: Provider,
    pub credentials: Credentials,
    pub url: UrlRules,
    pub options: Options,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Auth")
            .field("provider", &self.provider)
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

/// The settings and secrets of a URL before they are put together.
#[derive(Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent DuckDB settings, each a boolean"
)]
pub(super) struct Config {
    pub route: Route,
    pub credentials: Credentials,
    pub options: Options,
    endpoint: String,
    pub endpoint_from_url: bool,
    pub url_style: String,
    pub ssl: bool,
    global_endpoint: bool,
    compatibility: bool,
    pub url_parameters: bool,
}

/// Whether a `URL_STYLE` puts the bucket into the path (`S3AuthURLParams::ParseStyle`).
pub fn is_path_style(style: &str) -> Result<bool> {
    match style {
        "" | "vhost" | "virtual" => Ok(false),
        "path" => Ok(true),
        _ => Err(Error::invalid_input(format!(
            "Invalid S3 URL style '{style}': expected 'vhost', 'virtual', 'path', or an empty string"
        ))),
    }
}

/// The values of a secret, and those of the settings where it has none.
struct Reader {
    secret: Option<BTreeMap<String, Value>>,
    settings: Option<std::sync::Arc<dyn roastedduck_function::SettingsSource>>,
    /// `enable_global_s3_configuration`: whether global settings count. The environment
    /// variables of AWS are such settings.
    global: bool,
}

impl Reader {
    fn new(path: &str) -> Result<Self> {
        let client = roastedduck_function::file_system::opener();
        let resolver = client
            .as_ref()
            .and_then(|client| client.object_cache())
            .and_then(|cache| cache.get::<SecretResolver>(SECRET_RESOLVER_KEY));
        let mut reader = Self {
            secret: resolver.map_or(Ok(None), |resolver| resolver.0.resolve(path))?,
            settings: client.and_then(|client| client.settings()),
            global: true,
        };
        const GLOBAL: &str = "enable_global_s3_configuration";
        let global = reader.secret(GLOBAL).cloned().or_else(|| {
            let settings = reader.settings.as_ref()?;
            settings.current_setting_scope(GLOBAL).map(|(value, _)| value)
        });
        reader.global = global.is_none_or(|value| value.as_bool().unwrap_or(false));
        Ok(reader)
    }

    /// The value of the secret, which can be `NULL`.
    fn secret(&self, name: &str) -> Option<&Value> {
        self.secret.as_ref()?.get(name)
    }

    fn setting(&self, name: &str) -> Option<Value> {
        let (value, scope) = self.settings.as_ref()?.current_setting_scope(name)?;
        (!value.is_null() && (self.global || scope != SettingScope::Global)).then_some(value)
    }

    fn value(&self, name: &str, setting: &str) -> Option<Value> {
        match self.secret(name) {
            Some(value) => Some(value.clone()).filter(|value| !value.is_null()),
            None => self.setting(setting),
        }
    }

    fn text(&self, name: &str, setting: &str) -> Result<String> {
        self.value(name, setting)
            .map_or_else(|| Ok(String::new()), |value| value.to_varchar())
    }

    fn flag(&self, name: &str, setting: &str, default: bool) -> bool {
        self.value(name, setting)
            .and_then(|value| value.as_bool())
            .unwrap_or(default)
    }
}

/// What a refresh of the credentials must not change.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Reading {
    pub parameters: bool,
    pub compatibility: Option<bool>,
}

impl Reading {
    pub(crate) fn current() -> Self {
        Self {
            parameters: Shared::current().url_parameters_enabled(),
            compatibility: None,
        }
    }
}

impl Config {
    pub(super) fn new(route: Route) -> Self {
        Self {
            route,
            credentials: Credentials::default(),
            options: Options::default(),
            endpoint: String::new(),
            endpoint_from_url: false,
            url_style: String::new(),
            ssl: true,
            global_endpoint: false,
            compatibility: false,
            url_parameters: false,
        }
    }

    fn read(path: &str) -> Result<Self> {
        let reader = Reader::new(path)?;
        let mut config = Self::new(Route::of(path)?);
        let secret_text = |name| {
            reader
                .secret(name)
                .filter(|value| !value.is_null())
                .map(Value::to_varchar)
        };
        config.credentials = Credentials {
            region: reader.text("region", "s3_region")?,
            key_id: reader.text("key_id", "s3_access_key_id")?,
            secret: reader.text("secret", "s3_secret_access_key")?,
            session_token: reader.text("session_token", "s3_session_token")?,
            bearer_token: String::new(),
        };
        config.ssl = reader.flag("use_ssl", "s3_use_ssl", true);
        config.global_endpoint = reader.flag("s3_use_global_endpoint", "s3_use_global_endpoint", false);
        let compatibility = ["url_compatibility_mode", "s3_url_compatibility_mode"]
            .into_iter()
            .find(|name| reader.secret(name).is_some());
        config.compatibility = reader.flag(
            compatibility.unwrap_or("url_compatibility_mode"),
            "s3_url_compatibility_mode",
            false,
        );
        let key = secret_text("sse_c_key").transpose()?;
        config.options = Options {
            kms_key_id: reader.text("kms_key_id", "s3_kms_key_id")?,
            customer_key: key.map(|key| CustomerKey::parse(&key)).transpose()?,
            requester_pays: reader.flag("requester_pays", "s3_requester_pays", false),
            user_project: String::new(),
        };
        if config.route.kind == Kind::Gcs {
            // The settings are for S3.
            config.set_endpoint(secret_text("endpoint").transpose()?.unwrap_or_default());
            config.url_style = secret_text("url_style").transpose()?.unwrap_or_default();
            config.options.user_project = reader.text("user_project", "gcs_user_project")?;
            config.credentials.bearer_token = secret_text("bearer_token").transpose()?.unwrap_or_default();
        } else {
            config.set_endpoint(reader.text("endpoint", "s3_endpoint")?);
            config.url_style = reader.text("url_style", "s3_url_style")?;
        }
        Ok(config)
    }

    pub(super) fn set_endpoint(&mut self, endpoint: String) {
        self.endpoint = endpoint;
    }

    fn has_endpoint(&self) -> bool {
        !self.endpoint.trim_ascii().is_empty()
    }

    fn legacy_hint(&self, path: &str) -> &'static str {
        if !self.url_parameters && !self.compatibility && path.contains('?') {
            LEGACY_URL_HINT
        } else {
            ""
        }
    }

    /// Puts everything together for `path`.
    pub(super) fn resolve(mut self, path: &str) -> Result<Auth> {
        if self.url_parameters && !self.compatibility {
            url::apply_parameters(path, &mut self)?;
        }
        let mut automatic = !self.has_endpoint();
        let kind = self.route.kind;
        let credentials = &mut self.credentials;
        if kind == Kind::Gcs {
            if automatic {
                "storage.googleapis.com".clone_into(&mut self.endpoint);
            }
            if self.url_style.is_empty() {
                "path".clone_into(&mut self.url_style);
            }
            if credentials.region.is_empty()
                && credentials.bearer_token.is_empty()
                && !credentials.are_missing()
            {
                "auto".clone_into(&mut credentials.region);
            }
        }
        let path_style = is_path_style(&self.url_style)?;
        if kind == Kind::Gcs && self.options.requester_pays && self.options.user_project.is_empty() {
            return Err(Error::invalid_input(format!(
                "GCS Requester Pays requires a billing project; set USER_PROJECT in the GCS secret, or set gcs_user_project.{}",
                self.legacy_hint(path)
            )));
        }
        if automatic && kind == Kind::R2 {
            return Err(io_error(format!(
                "R2 requires an endpoint; set ACCOUNT_ID or ENDPOINT in the R2 secret{}",
                self.legacy_hint(path)
            )));
        }
        if automatic && self.route.alias {
            return Err(io_error(format!(
                "An aliased URL scheme requires an endpoint; provide ENDPOINT in the secret, set s3_endpoint{}",
                self.legacy_hint(path)
            )));
        }
        let mut endpoint = Endpoint::parse(&self.endpoint, self.ssl)?;
        let credentials = &mut self.credentials;
        if kind == Kind::S3 {
            automatic |= !self.route.alias
                && endpoint.host == "s3.amazonaws.com"
                && endpoint.base_path.is_empty()
                && endpoint.has_default_port();
            let mut defaulted = false;
            if (automatic || endpoint.is_aws())
                && credentials.region.is_empty()
                && !credentials.key_id.is_empty()
            {
                "us-east-1".clone_into(&mut credentials.region);
                defaulted = true;
            }
            if automatic {
                // The global endpoint knows the region of every bucket.
                let global =
                    credentials.region.is_empty() || defaulted && self.global_endpoint && !path_style;
                if global {
                    endpoint.set_host("s3.amazonaws.com")?;
                } else {
                    endpoint.set_host(&regional_host(&credentials.region))?;
                }
            }
        }
        let auth = Auth {
            provider: Provider::new(self.route, &endpoint),
            credentials: self.credentials,
            url: UrlRules {
                endpoint,
                automatic,
                path_style,
                compatibility: self.compatibility,
                endpoint_from_url: self.endpoint_from_url,
                parameters: self.url_parameters,
                global_endpoint: self.global_endpoint,
            },
            options: self.options,
        };
        auth.check_customer_key()?;
        Ok(auth)
    }
}

fn regional_host(region: &str) -> String {
    format!("s3.{region}.amazonaws.com")
}

impl Auth {
    pub(crate) fn resolve(path: &str, reading: Reading) -> Result<Self> {
        let mut config = Config::read(path)?;
        config.url_parameters = reading.parameters;
        if let Some(compatibility) = reading.compatibility {
            config.compatibility = compatibility;
        }
        config.resolve(path)
    }

    /// How a refresh has to read the URL.
    pub(crate) fn reading(&self) -> Reading {
        Reading {
            parameters: self.url.parameters,
            compatibility: Some(self.url.compatibility),
        }
    }

    fn check_customer_key(&self) -> Result<()> {
        let message = if self.options.customer_key.is_none() {
            return Ok(());
        } else if !self.options.kms_key_id.is_empty() {
            "SSE_C_KEY and KMS_KEY_ID cannot be configured together"
        } else if !self.provider.takes_customer_keys() {
            "SSE_C_KEY is only supported for S3-compatible endpoints"
        } else if !self.url.endpoint.ssl {
            "SSE_C_KEY requires an HTTPS endpoint"
        } else if self.credentials.key_id.is_empty() || self.credentials.secret.is_empty() {
            "SSE_C_KEY requires both KEY_ID and SECRET for signed S3 requests"
        } else {
            return Ok(());
        };
        Err(Error::invalid_input(message))
    }

    /// The same for a bucket that turned out to be in `region`.
    pub(crate) fn with_region(&self, region: &str) -> Result<Self> {
        let mut auth = self.clone();
        region.clone_into(&mut auth.credentials.region);
        if auth.provider.kind() == Kind::S3 && auth.url.automatic {
            auth.url.endpoint.set_host(&regional_host(region))?;
        }
        auth.provider = Provider::new(auth.provider.route, &auth.url.endpoint);
        Ok(auth)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn resolve(url: &str, change: impl FnOnce(&mut Config)) -> Result<Auth> {
        let mut config = Config::new(Route::of(url)?);
        change(&mut config);
        config.resolve(url)
    }

    #[test]
    fn endpoints_follow_the_region_unless_they_are_configured() {
        let host = |change: fn(&mut Config)| resolve("s3://b/k", change).unwrap().url.endpoint.host;
        assert_eq!(host(|_| {}), "s3.amazonaws.com");
        assert_eq!(
            host(|config| config.credentials.region = "eu".into()),
            "s3.eu.amazonaws.com"
        );
        assert_eq!(
            host(|config| config.credentials.key_id = "k".into()),
            "s3.us-east-1.amazonaws.com"
        );
        assert_eq!(
            host(|config| {
                config.credentials.key_id = "k".into();
                config.global_endpoint = true;
            }),
            "s3.amazonaws.com"
        );
        assert_eq!(
            host(|config| {
                config.credentials.region = "eu".into();
                config.set_endpoint("https://s3.amazonaws.com".into());
            }),
            "s3.eu.amazonaws.com"
        );
        let other = |config: &mut Config| config.set_endpoint("other".into());
        assert_eq!(host(other), "other");
        let auth = resolve("s3://b/k", other).unwrap().with_region("eu").unwrap();
        assert_eq!(
            (auth.credentials.region.as_str(), auth.url.endpoint.host.as_str()),
            ("eu", "other")
        );
    }

    #[test]
    fn missing_and_contradictory_settings_are_refused() {
        let key = "MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=";
        assert!(CustomerKey::parse(key).is_ok());
        assert!(CustomerKey::parse("c2hvcnQ=").is_err());
        let message =
            |url: &str, change: fn(&mut Config)| resolve(url, change).unwrap_err().raw_message().into_owned();
        assert_eq!(
            message("r2://b/k", |_| {}),
            "R2 requires an endpoint; set ACCOUNT_ID or ENDPOINT in the R2 secret"
        );
        assert_eq!(
            message("oss://b/k?x", |_| {}),
            format!(
                "An aliased URL scheme requires an endpoint; provide ENDPOINT in the secret, set s3_endpoint{LEGACY_URL_HINT}"
            )
        );
        assert!(
            message("gs://b/k", |config| config.options.requester_pays = true)
                .starts_with("GCS Requester Pays requires a billing project")
        );
        assert_eq!(
            message("s3://b/k", |config| {
                config.options.customer_key =
                    CustomerKey::parse("MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=").ok();
                config.ssl = false;
            }),
            "SSE_C_KEY requires an HTTPS endpoint"
        );
    }
}
