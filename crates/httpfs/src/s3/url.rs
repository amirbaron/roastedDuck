//! S3 URLs: the bucket and key they name, and the HTTP URL a request for them goes to
//! (`S3Url` and `ParsedS3Url`).
use std::collections::BTreeMap;

use roastedduck_common::{Error, Result};

use super::auth::{Auth, Config, CustomerKey};
use super::provider::{self, Kind};
use crate::file::Version;
use crate::io_error;

/// Escapes all but the unreserved characters. A path keeps its slashes.
fn escape(text: &str, slashes: bool) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut result = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) || byte == b'/' && !slashes {
            result.push(char::from(byte));
        } else {
            result.push('%');
            result.push(char::from(DIGITS[usize::from(byte >> 4)]));
            result.push(char::from(DIGITS[usize::from(byte & 15)]));
        }
    }
    result
}

pub(crate) fn encode_path(path: &str) -> String {
    escape(path, false)
}

pub(crate) fn encode_component(text: &str) -> String {
    escape(text, true)
}

/// The byte that the escape at the start of `text` stands for.
fn escaped_byte(text: &[u8]) -> Option<u8> {
    let digit = |index: usize| char::from(*text.get(index)?).to_digit(16);
    (text.first() == Some(&b'%')).then_some(())?;
    u8::try_from(digit(1)? * 16 + digit(2)?).ok()
}

pub(crate) fn has_invalid_escape(text: &str) -> bool {
    let bytes = text.as_bytes();
    (0..bytes.len()).any(|index| bytes[index] == b'%' && escaped_byte(&bytes[index..]).is_none())
}

/// Replaces escapes, and `+` by a space (`StringUtil::URLDecode`). What is no escape stays.
pub(crate) fn decode(text: &str) -> Result<String> {
    let bytes = text.as_bytes();
    let mut result = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(byte) = bytes.get(index) {
        if let Some(byte) = escaped_byte(&bytes[index..]) {
            result.push(byte);
            index += 3;
        } else {
            result.push(if *byte == b'+' { b' ' } else { *byte });
            index += 1;
        }
    }
    String::from_utf8(result).map_err(|_| {
        Error::invalid_input(format!(
            "Failed to decode string \"{text}\" using URL decoding - decoded value is invalid UTF8"
        ))
    })
}

/// The parameters after the `?` of an S3 URL.
fn parameters_of(query: &str) -> Result<BTreeMap<String, String>> {
    let mut parameters = BTreeMap::new();
    for field in query.split('&') {
        let (name, value) = field.split_once('=').unwrap_or((field, ""));
        if name.is_empty() {
            continue;
        }
        let name = decode(name)?;
        if parameters.contains_key(&name) {
            return Err(io_error(format!("Duplicate S3 URL query parameter '{name}'")));
        }
        parameters.insert(name, decode(value)?);
    }
    Ok(parameters)
}

fn flag(name: &str, value: &str) -> Result<bool> {
    match value {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(io_error(format!(
            "Incorrect setting found for {name}, allowed values are: 'true' or 'false'"
        ))),
    }
}

/// Lets the parameters of `url` replace what settings and secrets say.
pub(super) fn apply_parameters(url: &str, config: &mut Config) -> Result<()> {
    let Some((_, query)) = url.split_once('?').filter(|(_, query)| !query.is_empty()) else {
        return Ok(());
    };
    let mut parameters = parameters_of(query)?;
    let mut take = |name: &str, target: &mut String| {
        if let Some(value) = parameters.remove(name) {
            *target = value;
        }
    };
    take("s3_region", &mut config.credentials.region);
    take("s3_access_key_id", &mut config.credentials.key_id);
    take("s3_secret_access_key", &mut config.credentials.secret);
    take("s3_session_token", &mut config.credentials.session_token);
    take("s3_url_style", &mut config.url_style);
    if let Some(value) = parameters.remove("s3_use_ssl") {
        config.ssl = flag("s3_use_ssl", &value)?;
    }
    if let Some(endpoint) = parameters.remove("s3_endpoint") {
        config.set_endpoint(endpoint);
        config.endpoint_from_url = true;
    }
    if let Some(value) = parameters.remove("s3_requester_pays") {
        config.options.requester_pays = flag("s3_requester_pays", &value)?;
    }
    if let Some(key) = parameters.remove("s3_sse_c_key") {
        // An empty key takes that of the secret away. Decoding made spaces of the `+` of a key.
        config.options.customer_key = if key.is_empty() {
            None
        } else {
            Some(CustomerKey::parse(&key.replace(' ', "+")).map_err(|_| {
                io_error(
                    "Incorrect setting found for s3_sse_c_key, expected a base64-encoded 256-bit key (percent-encode '+' as %2B, '/' as %2F and '=' as %3D)",
                )
            })?)
        };
    }
    let kind = config.route.kind;
    if kind == Kind::Gcs
        && let Some(project) = parameters.remove("gcs_user_project")
    {
        config.options.user_project = project;
    }
    provider::take_version(kind, &mut parameters)?;
    if parameters.is_empty() {
        return Ok(());
    }
    let gcs = if kind == Kind::Gcs {
        ", 'gcs_user_project', 'gcs_generation'"
    } else {
        ""
    };
    Err(io_error(format!(
        "Invalid query parameters found. Supported parameters are:\n's3_region', 's3_access_key_id', 's3_secret_access_key', 's3_session_token',\n's3_endpoint', 's3_url_style', 's3_use_ssl', 's3_requester_pays', 's3_sse_c_key', 's3_version_id'{gcs}"
    )))
}

/// `url` as errors and warnings show it: without parameters, which may be secret.
pub(crate) fn display<'a>(url: &'a str, auth: &Auth) -> &'a str {
    if auth.url.reads_parameters() {
        url.split_once('?').map_or(url, |(url, _)| url)
    } else {
        url
    }
}

/// An S3 URL, and where its requests go.
#[derive(Clone, Debug)]
pub(crate) struct ObjectUrl {
    /// The scheme, with `//`.
    pub prefix: String,
    pub bucket: String,
    pub key: String,
    /// What follows `?`.
    pub query: String,
    /// The version the parameters ask for.
    pub version: Option<Version>,
    pub host: String,
    /// The path of the object, and that of its bucket, as they are sent and signed.
    pub path: String,
    pub bucket_path: String,
    ssl: bool,
}

impl ObjectUrl {
    pub(crate) fn parse(url: &str, auth: &Auth) -> Result<Self> {
        let route = &auth.provider.route;
        let rest = &url[route.prefix.len()..];
        let (bucket, _) = rest
            .split_once('/')
            .ok_or_else(|| io_error("URL needs to contain a '/' after the host"))?;
        if bucket.is_empty() {
            return Err(io_error("URL needs to contain a bucket name"));
        }
        let mut key = &rest[bucket.len()..];
        let mut query = "";
        if auth.url.reads_parameters()
            && let Some((before, after)) = url.split_once('?').filter(|(_, query)| !query.is_empty())
        {
            query = after;
            key = before
                .get(url.len() - key.len()..)
                .ok_or_else(|| io_error("URL needs to contain key"))?;
        }
        if key.is_empty() {
            return Err(io_error("URL needs to contain key"));
        }
        let endpoint = &auth.url.endpoint;
        let mut host = endpoint.authority();
        // The endpoint was checked: its escapes are valid and stay.
        let mut path = endpoint
            .base_path
            .split_inclusive('%')
            .map(|piece| match piece.strip_suffix('%') {
                Some(text) => encode_path(text) + "%",
                None => encode_path(piece),
            })
            .collect::<String>();
        // A certificate for all buckets does not cover those with a dot in their name.
        if auth.url.path_style || !endpoint.ipv6 && endpoint.ssl && bucket.contains('.') {
            path.push('/');
            path.push_str(&encode_path(bucket));
        } else {
            host = endpoint.authority_of_bucket(bucket)?;
        }
        Ok(Self {
            prefix: route.prefix.clone(),
            bucket: bucket.to_owned(),
            key: key[1..].to_owned(),
            query: query.to_owned(),
            version: if query.is_empty() {
                None
            } else {
                provider::take_version(route.kind, &mut parameters_of(query)?)?
            },
            host,
            bucket_path: format!("{path}/"),
            path: path + &encode_path(key),
            ssl: endpoint.ssl,
        })
    }

    pub(crate) fn http_url(&self, path: &str, query: &str) -> String {
        let scheme = if self.ssl { "https" } else { "http" };
        let separator = if query.is_empty() { "" } else { "?" };
        format!("{scheme}://{}{path}{separator}{query}", self.host)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn escapes_are_replaced_and_everything_else_stays() {
        assert_eq!(decode("a%20b+c%2").unwrap(), "a b c%2");
        assert_eq!(decode("%zz%41").unwrap(), "%zzA");
        assert_eq!(decode("%C3%BC").unwrap(), "ü");
        assert!(decode("%FF").is_err());
        assert_eq!(encode_path("/a b/ü%"), "/a%20b/%C3%BC%25");
        assert_eq!(encode_component("a/b"), "a%2Fb");
        assert!(has_invalid_escape("%2"));
        assert!(!has_invalid_escape("%2F"));
    }

    fn auth(url: &str, change: impl FnOnce(&mut Config)) -> Result<Auth> {
        let mut config = Config::new(provider::Route::of(url)?);
        change(&mut config);
        config.resolve(url)
    }

    fn urls(url: &str, change: impl FnOnce(&mut Config)) -> Result<(String, String)> {
        let object = ObjectUrl::parse(url, &auth(url, change)?)?;
        Ok((
            object.http_url(&object.path, ""),
            object.http_url(&object.bucket_path, ""),
        ))
    }

    #[test]
    fn requests_go_to_the_bucket_or_its_path() {
        let of = |url: &str, change: fn(&mut Config)| urls(url, change).unwrap();
        let expected = |object: &str, bucket: &str| (object.to_owned(), bucket.to_owned());
        assert_eq!(
            of("s3://bucket/a b?c", |_| {}),
            expected(
                "https://bucket.s3.amazonaws.com/a%20b%3Fc",
                "https://bucket.s3.amazonaws.com/"
            )
        );
        assert_eq!(
            of("S3://my.bucket/k", |config| config.credentials.region =
                "eu".into()),
            expected(
                "https://s3.eu.amazonaws.com/my.bucket/k",
                "https://s3.eu.amazonaws.com/my.bucket/"
            )
        );
        assert_eq!(
            of("s3://b/k", |config| {
                config.set_endpoint("http://host:9000/x%20y z".into());
                config.url_style = "path".into();
            }),
            expected("http://host:9000/x%20y%20z/b/k", "http://host:9000/x%20y%20z/b/")
        );
        assert_eq!(
            of("gs://b/k", |_| {}),
            expected(
                "https://storage.googleapis.com/b/k",
                "https://storage.googleapis.com/b/"
            )
        );
    }

    #[test]
    fn parameters_are_read_when_they_are_enabled() {
        let url = "s3://b/k?s3_region=eu&s3_endpoint=host:1&s3_use_ssl=false&s3_version_id=v";
        let auth = auth(url, |config| config.url_parameters = true).unwrap();
        assert_eq!(display(url, &auth), "s3://b/k");
        let object = ObjectUrl::parse(url, &auth).unwrap();
        assert_eq!(object.http_url(&object.path, "q"), "http://b.host:1/k?q");
        assert_eq!(object.version, Some(Version::S3("v".into())));
        for (query, message) in [
            (
                "s3_use_ssl=1",
                "Incorrect setting found for s3_use_ssl, allowed values are: 'true' or 'false'",
            ),
            (
                "s3_region=a&s3_region=b",
                "Duplicate S3 URL query parameter 's3_region'",
            ),
            (
                "gcs_generation=1",
                "gcs_generation is only supported for GCS URLs",
            ),
            ("s3_version_id=", "s3_version_id cannot be empty"),
        ] {
            let url = format!("s3://b/k?{query}");
            let error = self::auth(&url, |config| config.url_parameters = true).unwrap_err();
            assert_eq!(error.raw_message(), message);
        }
    }

    #[test]
    fn urls_need_a_bucket_and_a_key() {
        for (url, message) in [
            ("s3://bucket", "URL needs to contain a '/' after the host"),
            ("s3:///key", "URL needs to contain a bucket name"),
        ] {
            assert_eq!(urls(url, |_| {}).unwrap_err().raw_message(), message);
        }
    }
}
