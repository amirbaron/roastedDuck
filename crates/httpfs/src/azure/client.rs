use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use ring::hmac;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::logging::{LogLevel, LogScope};
use roastedduck_types::blob::{parse_base64, write_base64};

use super::identity::Identity;
use super::url::{AzureUrl, decode, encode};
use super::{
    AzureSecret, SECRET_RESOLVER_KEY, SecretResolver, check_interrupt, io_error, sdk_error, setting,
};
use crate::body;
use crate::parameters::{Parameters, Proxy, Route};
use crate::request::{Request, Session, Statistics};

#[derive(Clone, Debug)]
pub(super) struct Client {
    pub parsed: AzureUrl,
    pub original: String,
    base: String,
    account: String,
    auth: Auth,
    parameters: Parameters,
    user_agent: String,
}

#[derive(Clone)]
enum Auth {
    Anonymous,
    /// The key in base64, which only a request decodes.
    SharedKey(String),
    Sas(String),
    Bearer(String),
    Identity(Arc<Identity>),
}
impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AzureCredential")
    }
}

/// The credentials of the running statement by account and secret
/// (`azure_context_caching`), so that its files share one token.
#[derive(Debug, Default)]
struct Identities(Mutex<HashMap<String, Arc<Identity>>>);

/// The bytes of an account key, or what the SDK says about text that is not base64.
fn decode_key(key: &str) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    parse_base64(key.as_bytes(), &mut bytes).map_err(|_| {
        sdk_error(if key.len().is_multiple_of(4) {
            "Unexpected character in Base64 encoded string"
        } else {
            "Unexpected end of Base64 encoded string."
        })
    })?;
    Ok(bytes)
}

/// The error of a credential, which upstream does not catch.
fn raised_by_sdk(error: Error) -> Error {
    if error.kind() == ErrorKind::Io {
        sdk_error(error.raw_message().into_owned())
    } else {
        error
    }
}

impl Client {
    pub fn new(path: &str) -> Result<Self> {
        Self::with_secret_of(path, path)
    }

    /// A client for an operation on the directory itself.
    pub fn for_directory(directory: &str) -> Result<Self> {
        Self::with_secret_of(directory, &super::as_directory(directory))
    }

    /// The credentials for `secret`, which this statement may have used already.
    fn identity(account: &str, endpoint: &str, secret: &AzureSecret) -> Result<Auth> {
        let client = roastedduck_function::file_system::opener()
            .filter(|_| setting("azure_context_caching", "true") == "true");
        let Some(client) = client else {
            return Ok(Auth::Identity(Arc::new(Identity::new(secret)?)));
        };
        let identities = client
            .query_cache()
            .get_or_insert_with("azure.identities", Identities::default);
        let mut identities = identities.0.lock().unwrap_or_else(PoisonError::into_inner);
        let key = format!(
            "{account}.{endpoint}#{}.{}/{}",
            secret.storage, secret.name, secret.provider
        );
        if let Some(identity) = identities.get(&key) {
            return Ok(Auth::Identity(Arc::clone(identity)));
        }
        let identity = Arc::new(Identity::new(secret)?);
        identities.insert(key.clone(), Arc::clone(&identity));
        if let Some(logger) = client.logger()
            && logger.should_log(LogScope::Connection, "", LogLevel::Debug)
        {
            let message = format!(
                "azure context cache: {} entries after adding {key}",
                identities.len()
            );
            logger.write_log(LogScope::Connection, "", LogLevel::Debug, &message)?;
        }
        Ok(Auth::Identity(identity))
    }

    /// A client for `path` with the secret that covers `secret_path`.
    fn with_secret_of(path: &str, secret_path: &str) -> Result<Self> {
        let parsed = AzureUrl::parse(path)?;
        let resolver = roastedduck_function::file_system::opener()
            .and_then(|c| c.object_cache())
            .and_then(|cache| cache.get::<SecretResolver>(SECRET_RESOLVER_KEY));
        let user_agent = resolver.as_ref().map_or_else(String::new, |r| r.0.user_agent());
        let secret = resolver
            .map(|resolver| resolver.0.resolve(secret_path))
            .transpose()?
            .flatten();
        if parsed.dfs() && !parsed.qualified() && secret.is_none() {
            return Err(Error::invalid_input(format!(
                "Cannot identify the storage account from path '{secret_path}'. To connect anonymously to a storage account easier a fully qualified path has to be provided or secret must be created."
            )));
        }
        let text = |key: &str| -> Result<Option<String>> {
            secret
                .as_ref()
                .and_then(|s| s.values.get(key))
                .filter(|v| !v.is_null())
                .map(roastedduck_types::Value::to_varchar)
                .transpose()
        };
        let required = |key: &str| -> Result<String> {
            text(key)?.ok_or_else(|| {
                Error::invalid_input(format!(
                    "Failed to fetch key '{key}' from secret '{}' of type 'azure'",
                    secret.as_ref().map_or("", |s| s.name.as_str())
                ))
            })
        };
        let transport = setting("azure_transport_option_type", "default");
        if !matches!(transport.as_str(), "default" | "curl") {
            return Err(Error::invalid_input(format!(
                "transport_option_type cannot take value '{transport}'"
            )));
        }
        let mut parameters = Parameters::without_secret(path)?;
        parameters.follows_redirects = false;
        // The options of a secret, or the settings if there is none.
        let proxy = |key: &str, option: &str| match &secret {
            Some(_) => Ok(text(key)?.unwrap_or_default()),
            None => Ok::<_, Error>(setting(option, "")),
        };
        let mut url = proxy("http_proxy", "azure_http_proxy")?;
        if secret.is_some() && text("http_proxy")?.is_none() {
            url = std::env::var("HTTP_PROXY").unwrap_or_default();
        }
        parameters.route = Route {
            verify: true,
            httplib: false,
            ca: std::env::var("CURL_CA_INFO").unwrap_or_default(),
            opens_certificates: true,
            keep: parameters.route.keep,
            proxy: Proxy::of_url(&url)?,
            proxy_user: proxy("proxy_user_name", "azure_proxy_user_name")?,
            proxy_password: proxy("proxy_password", "azure_proxy_password")?,
        };
        let provider = secret.as_ref().map_or("config", |s| s.provider.as_str());
        let mut connection = if secret.is_some() {
            text("connection_string")?
        } else if !parsed.dfs() {
            Some(setting("azure_storage_connection_string", "")).filter(|s| !s.is_empty())
        } else {
            None
        };
        if secret.is_none()
            && let Some(value) = &connection
        {
            let name = value
                .find("AccountName=")
                .map(|start| &value[start + 12..])
                .ok_or_else(|| Error::invalid_input("A invalid connection string has been provided."))?;
            if !name.starts_with(&parsed.account) {
                connection = None;
            }
        }
        let mut account = parsed.account.clone();
        let (base, auth) = if let Some(connection) = connection.filter(|_| provider == "config") {
            let fields: BTreeMap<_, _> = connection
                .split(';')
                .filter(|s| !s.is_empty())
                .map(|s| {
                    s.split_once('=')
                        .ok_or_else(|| Error::invalid_input("A invalid connection string has been provided."))
                })
                .collect::<Result<_>>()?;
            let name = fields.get("AccountName").copied().unwrap_or_default();
            if parsed.qualified() && !name.starts_with(&account) {
                return Err(Error::invalid_input(format!(
                    "The provided connection string does not match the storage account named {account}"
                )));
            }
            account = name.into();
            let endpoint_key = if parsed.dfs() {
                "DfsEndpoint"
            } else {
                "BlobEndpoint"
            };
            let default_endpoint = format!(
                "{}://{account}.{}.{}",
                fields.get("DefaultEndpointsProtocol").unwrap_or(&"https"),
                if parsed.dfs() { "dfs" } else { "blob" },
                fields.get("EndpointSuffix").unwrap_or(&"core.windows.net")
            );
            let base = fields.get(endpoint_key).map_or(default_endpoint, |s| (*s).into());
            let auth = if let Some(key) = fields.get("AccountKey") {
                Auth::SharedKey((*key).into())
            } else if let Some(sas) = fields.get("SharedAccessSignature") {
                Auth::Sas(sas.trim_start_matches('?').into())
            } else {
                Auth::Anonymous
            };
            (base, auth)
        } else {
            if !parsed.qualified() {
                account = if secret.is_some() {
                    required("account_name")?
                } else {
                    setting("azure_account_name", "")
                };
                if account.is_empty() {
                    return Err(Error::invalid_input("No valid Azure credentials found!"));
                }
            }
            let endpoint = if parsed.qualified() {
                parsed.endpoint.clone()
            } else if secret.is_some() {
                text("endpoint")?.unwrap_or_else(|| {
                    if parsed.dfs() {
                        "dfs.core.windows.net".into()
                    } else {
                        "blob.core.windows.net".into()
                    }
                })
            } else {
                setting("azure_endpoint", "blob.core.windows.net")
            };
            let auth = match provider {
                "config" if secret.is_none() && !setting("azure_credential_chain", "").is_empty() => {
                    let secret = AzureSecret {
                        storage: String::new(),
                        name: "azure_credential_chain".into(),
                        provider: "credential_chain".into(),
                        values: BTreeMap::from([(
                            "chain".into(),
                            roastedduck_types::Value::varchar(setting("azure_credential_chain", "")),
                        )]),
                    };
                    Self::identity(&account, &endpoint, &secret)?
                }
                "config" => Auth::Anonymous,
                "access_token" => Auth::Bearer(required("access_token")?),
                _ => {
                    let secret = secret
                        .as_ref()
                        .ok_or_else(|| Error::internal("Missing Azure identity secret"))?;
                    Self::identity(&account, &endpoint, secret)?
                }
            };
            (format!("https://{account}.{endpoint}"), auth)
        };
        Ok(Self {
            parsed,
            original: path.into(),
            base: base.trim_end_matches('/').into(),
            account,
            auth,
            parameters,
            user_agent,
        })
    }

    pub fn request(
        &self,
        method: &str,
        object: Option<&str>,
        query: &str,
        mut headers: Vec<(String, String)>,
        payload: &[u8],
    ) -> Result<ureq::http::Response<body::Body>> {
        check_interrupt()?;
        // DataLakePathClient delegates properties and downloads to BlobClient;
        // append/flush and directory listings remain on the DFS endpoint.
        let base = if self.parsed.dfs() && object.is_some() && matches!(method, "HEAD" | "GET") {
            let (scheme, rest) = self
                .base
                .split_once("://")
                .ok_or_else(|| io_error("Invalid Azure endpoint"))?;
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            format!(
                "{scheme}://{}{}{}",
                authority.replace(".dfs.", ".blob."),
                if path.is_empty() { "" } else { "/" },
                path
            )
        } else {
            self.base.clone()
        };
        let mut url = format!("{base}/{}", encode(&self.parsed.container, false));
        if let Some(object) = object {
            url.push('/');
            url.push_str(&encode(object, true));
        }
        let query = match &self.auth {
            Auth::Sas(sas) if !query.is_empty() => format!("{query}&{sas}"),
            Auth::Sas(sas) => sas.clone(),
            _ => query.into(),
        };
        if !query.is_empty() {
            url.push('?');
            url.push_str(&query);
        }
        headers.push(("x-ms-date".into(), httpdate::fmt_http_date(SystemTime::now())));
        headers.push(("x-ms-version".into(), "2025-07-05".into()));
        headers.push(("User-Agent".into(), self.user_agent.clone()));
        if matches!(method, "PUT" | "POST" | "PATCH") {
            headers.push(("Content-Length".into(), payload.len().to_string()));
        }
        match &self.auth {
            Auth::SharedKey(key) => {
                let key = decode_key(key)?;
                let uri: ureq::http::Uri = url.parse().map_err(io_error)?;
                let signed: BTreeMap<_, _> = headers
                    .iter()
                    .map(|(k, v)| (k.to_ascii_lowercase(), v.trim().to_owned()))
                    .collect();
                let mut canonical = method.to_owned();
                for key in [
                    "content-encoding",
                    "content-language",
                    "content-length",
                    "content-md5",
                    "content-type",
                    "date",
                    "if-modified-since",
                    "if-match",
                    "if-none-match",
                    "if-unmodified-since",
                    "range",
                ] {
                    canonical.push('\n');
                    if let Some(value) = signed.get(key).filter(|v| key != "content-length" || *v != "0") {
                        canonical.push_str(value);
                    }
                }
                canonical.push('\n');
                for (key, value) in &signed {
                    if key.starts_with("x-ms-") {
                        let _ = writeln!(canonical, "{key}:{value}");
                    }
                }
                let _ = write!(canonical, "/{}{}", self.account, uri.path());
                let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
                for field in query.split('&').filter(|v| !v.is_empty()) {
                    let (key, value) = field.split_once('=').unwrap_or((field, ""));
                    fields
                        .entry(decode(key)?.to_ascii_lowercase())
                        .or_default()
                        .push(decode(value)?);
                }
                for (key, mut values) in fields {
                    values.sort();
                    let _ = write!(canonical, "\n{key}:{}", values.join(","));
                }
                let signature = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &key), canonical.as_bytes());
                let mut encoded = Vec::new();
                write_base64(signature.as_ref(), &mut encoded);
                headers.push((
                    "Authorization".into(),
                    format!("SharedKey {}:{}", self.account, String::from_utf8_lossy(&encoded)),
                ));
            }
            Auth::Bearer(token) => {
                headers.push(("Authorization".into(), format!("Bearer {token}")));
            }
            Auth::Identity(identity) => {
                headers.push((
                    "Authorization".into(),
                    format!(
                        "Bearer {}",
                        identity.token(&self.parameters).map_err(raised_by_sdk)?
                    ),
                ));
            }
            Auth::Anonymous | Auth::Sas(_) => {}
        }
        let split = |value: String| {
            value
                .split(';')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let mut session = Session::current();
        session.statistics = Statistics::Azure(setting("azure_http_stats", "false") == "true");
        session.logger = if setting("azure_http_logging", "true") == "true" {
            crate::logging::HttpLogger::azure(
                split(setting("azure_http_logging_redact_query_params", "sig")),
                split(setting("azure_http_logging_redact_headers", "Authorization").to_ascii_lowercase()),
            )
        } else {
            None
        };
        let request = Request {
            method: method.parse().map_err(io_error)?,
            url: &url,
            access: None,
            headers,
            body: payload,
        };
        session
            .call(&self.parameters, &request)?
            .map_err(|error| super::transport_error(&error, &url))
    }

    /// The properties of `object`, as opening a file asks for them (`LoadFileInfo`).
    pub fn properties(&self, object: &str) -> Result<ureq::http::Response<body::Body>> {
        self.request("HEAD", Some(object), "", Vec::new(), &[])
            .map_err(|error| {
                if error.kind() != ErrorKind::Invalid {
                    return error;
                }
                io_error(format!(
                    "AzureStorageFileSystem could not open file: '{}', unknown error occurred, this could mean the credentials used were wrong. Original error message: '{}' ",
                    self.original,
                    error.raw_message()
                ))
            })
    }

    pub fn check(&self, response: &ureq::http::Response<body::Body>, action: &str) -> Result<()> {
        if response.status().is_success() {
            return Ok(());
        }
        let code = response
            .headers()
            .get("x-ms-error-code")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let reason = response
            .extensions()
            .get::<ureq_proto::OriginalResponseMetadata>()
            .map_or_else(
                || response.status().canonical_reason().unwrap_or_default(),
                |m| m.reason.as_str(),
            );
        if action == "open file" {
            return Err(io_error(format!(
                "AzureStorageFileSystem open file '{}' failed with code '{code}', Reason Phrase: '{reason}', Message: ''",
                self.original
            )));
        }
        let system = if self.parsed.dfs() {
            "AzureDfsStorageFileSystem"
        } else {
            "AzureBlobStorageFileSystem"
        };
        Err(io_error(format!(
            "{system} {action} '{}' failed with {code} Reason Phrase: {reason}",
            self.original
        )))
    }
}
