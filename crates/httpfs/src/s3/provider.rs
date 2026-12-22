//! Who serves an S3 URL and what that service can do (`S3Provider`).
use std::collections::BTreeMap;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::{LogicalType, Value};
use ureq::http::HeaderMap;

use super::auth::Auth;
use super::endpoint::Endpoint;
use crate::file::Version;
use crate::io_error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    S3,
    Gcs,
    R2,
}

/// The scheme of a URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Route {
    pub kind: Kind,
    /// The scheme in lower case, with `//`.
    pub prefix: String,
    /// Whether `s3_url_scheme_aliases` names the scheme.
    pub alias: bool,
}

const SCHEMES: [(&str, Kind); 6] = [
    ("s3://", Kind::S3),
    ("s3a://", Kind::S3),
    ("s3n://", Kind::S3),
    ("gcs://", Kind::Gcs),
    ("gs://", Kind::Gcs),
    ("r2://", Kind::R2),
];

fn has_prefix(url: &[u8], prefix: &str) -> bool {
    url.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix.as_bytes()))
}

/// Whether `url` has one of the schemes S3 file systems always serve.
pub(crate) fn is_known(url: &[u8]) -> bool {
    SCHEMES.iter().any(|(prefix, _)| has_prefix(url, prefix))
}

/// Whether `url` has the scheme `alias`.
pub(crate) fn has_scheme(url: &[u8], alias: &str) -> bool {
    has_prefix(url, alias) && url[alias.len()..].starts_with(b"://")
}

impl Route {
    /// The route of a URL that reached the S3 file system. An unknown scheme is an alias.
    pub(crate) fn of(url: &str) -> Result<Self> {
        let known = SCHEMES
            .iter()
            .find(|(prefix, _)| has_prefix(url.as_bytes(), prefix));
        if let Some((prefix, kind)) = known {
            return Ok(Self {
                kind: *kind,
                prefix: (*prefix).to_owned(),
                alias: false,
            });
        }
        let end = url.find("://").ok_or_else(|| {
            let schemes = SCHEMES.map(|(prefix, _)| prefix).join(", ");
            io_error(format!(
                "URL needs to start with {schemes} (or a scheme listed in the 's3_url_scheme_aliases' setting)"
            ))
        })?;
        Ok(Self {
            kind: Kind::S3,
            prefix: url[..end + 3].to_ascii_lowercase(),
            alias: true,
        })
    }
}

fn is_reserved(scheme: &str) -> bool {
    let prefix = format!("{scheme}://");
    let extensions = roastedduck_function::extension_entries::EXTENSION_FILE_PREFIXES;
    SCHEMES.iter().any(|(known, _)| *known == prefix)
        || extensions.iter().any(|(known, _)| *known == prefix)
        // Two schemes that table does not have.
        || matches!(scheme, "file" | "abfs")
}

fn is_scheme(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"+-.".contains(&byte))
}

/// The schemes in a value of `s3_url_scheme_aliases`.
pub(super) fn parse_aliases(value: &Value) -> Result<Vec<String>> {
    let mut aliases = Vec::new();
    for element in value.children().unwrap_or_default() {
        if element.is_null() {
            return Err(Error::invalid_input(
                "s3_url_scheme_aliases does not accept NULL elements",
            ));
        }
        let text = element.to_varchar()?;
        let alias = text.trim_ascii().to_ascii_lowercase();
        if !is_scheme(&alias) {
            return Err(Error::invalid_input(format!(
                "Invalid URL scheme alias '{text}': provide bare scheme names such as 'oss'"
            )));
        }
        if is_reserved(&alias) {
            return Err(Error::invalid_input(format!(
                "Scheme '{alias}' is already handled by a built-in filesystem and cannot be added to 's3_url_scheme_aliases'"
            )));
        }
        if !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }
    Ok(aliases)
}

pub(super) fn aliases_value(aliases: &[String]) -> Value {
    Value::list(
        LogicalType::VARCHAR,
        aliases
            .iter()
            .map(|alias| Value::varchar(alias.as_str()))
            .collect(),
    )
}

/// The parameter that names a version.
pub(crate) fn version_parameter(version: &Version) -> &'static str {
    match version {
        Version::S3(_) => "s3_version_id",
        Version::Generation(_) => "gcs_generation",
    }
}

fn parse_generation(text: &str) -> Result<Version> {
    let digits = text.bytes().all(|byte| byte.is_ascii_digit());
    text.parse::<u64>()
        .ok()
        .filter(|generation| digits && *generation != 0)
        .map(|generation| Version::Generation(generation.to_string()))
        .ok_or_else(|| Error::invalid_input("gcs_generation must be a positive uint64 decimal"))
}

/// Takes the version of the object out of the parameters of a URL.
pub(super) fn take_version(kind: Kind, parameters: &mut BTreeMap<String, String>) -> Result<Option<Version>> {
    let version = match parameters.remove("s3_version_id") {
        Some(version) if version.is_empty() => {
            return Err(Error::invalid_input("s3_version_id cannot be empty"));
        }
        version => version.map(Version::S3),
    };
    let Some(generation) = parameters.remove("gcs_generation") else {
        return Ok(version);
    };
    if kind != Kind::Gcs {
        return Err(Error::invalid_input(
            "gcs_generation is only supported for GCS URLs",
        ));
    }
    if version.is_some() {
        return Err(Error::invalid_input(
            "gcs_generation and s3_version_id cannot be combined",
        ));
    }
    parse_generation(&generation).map(Some)
}

/// What a multipart upload may look like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UploadPolicy {
    /// Whether all parts but the last must have the same size.
    pub fixed_parts: bool,
    pub smallest_part: u64,
    pub largest_part: u64,
    pub most_parts: u64,
    pub largest_object: Option<u64>,
}

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Provider {
    pub route: Route,
    /// Whose rules apply: Cloudflare is also reached through `s3://` and its endpoint.
    rules: Kind,
}

/// How requests are signed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signing {
    Anonymous,
    Signature,
    Bearer,
}

impl Provider {
    pub(super) fn new(route: Route, endpoint: &Endpoint) -> Self {
        let rules = match route.kind {
            Kind::S3 if endpoint.is_r2() => Kind::R2,
            kind => kind,
        };
        Self { route, rules }
    }

    pub(crate) fn kind(&self) -> Kind {
        self.route.kind
    }

    pub(crate) fn upload_policy(&self) -> UploadPolicy {
        if self.rules == Kind::R2 {
            UploadPolicy {
                fixed_parts: true,
                smallest_part: 8 * MIB,
                largest_part: 5 * GIB - 5 * MIB,
                most_parts: 10_000,
                largest_object: Some(5 * 1024 * GIB - 5 * GIB),
            }
        } else {
            UploadPolicy {
                fixed_parts: false,
                smallest_part: 5 * MIB,
                largest_part: 5 * GIB,
                most_parts: 10_000,
                largest_object: None,
            }
        }
    }

    /// The most keys of one bulk delete.
    pub(crate) fn most_deletes(&self) -> usize {
        if self.rules == Kind::R2 { 700 } else { 1000 }
    }

    pub(super) fn takes_customer_keys(&self) -> bool {
        self.rules == Kind::S3
    }

    pub(crate) fn signing(&self, auth: &Auth) -> Signing {
        let credentials = &auth.credentials;
        if self.kind() == Kind::Gcs && !credentials.bearer_token.is_empty() {
            Signing::Bearer
        } else if credentials.are_missing() {
            Signing::Anonymous
        } else {
            Signing::Signature
        }
    }

    /// The version of the object a response is about.
    pub(crate) fn version_of(&self, headers: &HeaderMap) -> Result<Option<Version>> {
        let text = |value: &ureq::http::HeaderValue| String::from_utf8_lossy(value.as_bytes()).into_owned();
        if self.kind() == Kind::Gcs && headers.contains_key("x-goog-generation") {
            let mut version = None;
            for value in headers.get_all("x-goog-generation") {
                let generation = parse_generation(&text(value))?;
                if version.as_ref().is_some_and(|version| *version != generation) {
                    return Err(io_error("Conflicting x-goog-generation response headers"));
                }
                version = Some(generation);
            }
            return Ok(version);
        }
        let version = headers.get("x-amz-version-id").map(text);
        Ok(version.filter(|version| !version.is_empty()).map(Version::S3))
    }

    /// The query parameter of a request that names `version`.
    pub(crate) fn version_query(&self, version: &Version) -> Result<(&'static str, String)> {
        match version {
            Version::S3(id) => Ok(("versionId", id.clone())),
            Version::Generation(generation) if self.kind() == Kind::Gcs => {
                Ok(("generation", generation.clone()))
            }
            Version::Generation(_) => Err(Error::invalid_input(
                "GCS generation selection requires a GCS provider",
            )),
        }
    }

    pub(super) fn refuse_version(version: &Version) -> Error {
        Error::new(
            ErrorKind::NotImplemented,
            format!("{} is only supported for reading", version_parameter(version)),
        )
    }

    /// What may be behind a `400`.
    pub(super) fn bad_request_hint(&self, auth: &Auth) -> String {
        if self.kind() != Kind::S3 {
            return String::new();
        }
        let region = &auth.credentials.region;
        let provided = if region.is_empty() {
            "No region is provided.".to_owned()
        } else {
            format!("Provided region is: \"{region}\"")
        };
        format!("\n\nBad Request - this can be caused by the S3 region being set incorrectly.\n* {provided}")
    }

    /// What may be behind a `401` or `403`.
    pub(super) fn auth_hint(&self, auth: &Auth) -> &'static str {
        let missing = auth.credentials.are_missing();
        match (self.kind(), self.signing(auth)) {
            (Kind::Gcs, Signing::Anonymous) => {
                "\n\nAuthentication Failure - GCS authentication failed.\n* No credentials provided.\n* For OAuth2: CREATE SECRET (TYPE GCS, bearer_token 'your-token')\n* For HMAC: CREATE SECRET (TYPE GCS, key_id 'key', secret 'secret')"
            }
            (Kind::Gcs, Signing::Bearer) => {
                "\n\nAuthentication Failure - GCS authentication failed.\n* Bearer token was provided but authentication failed.\n* Ensure your OAuth2 token is valid and not expired."
            }
            (Kind::Gcs, Signing::Signature) => {
                "\n\nAuthentication Failure - GCS authentication failed.\n* HMAC credentials were provided but authentication failed.\n* Ensure your HMAC key_id and secret are correct."
            }
            (Kind::R2, _) if missing => {
                "\n\nAuthentication Failure - R2 authentication failed.\n* No credentials are provided.\n* Create an R2 secret with account_id, key_id, and secret."
            }
            (Kind::R2, _) => {
                "\n\nAuthentication Failure - R2 authentication failed.\n* Credentials were provided, but they did not work."
            }
            (Kind::S3, _) if missing => {
                "\n\nAuthentication Failure - this is usually caused by invalid or missing credentials.\n* No credentials are provided.\n* See https://duckdb.org/docs/stable/extensions/httpfs/s3api.html"
            }
            (Kind::S3, _) => {
                "\n\nAuthentication Failure - this is usually caused by invalid or missing credentials.\n* Credentials are provided, but they did not work.\n* See https://duckdb.org/docs/stable/extensions/httpfs/s3api.html"
            }
        }
    }
}
