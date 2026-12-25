//! `ENDPOINT` of a secret, in parts and checked (`NormalizedS3Endpoint`).
use std::net::{Ipv4Addr, Ipv6Addr};

use roastedduck_common::{Error, Result};

use super::url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Endpoint {
    pub ssl: bool,
    /// Empty while no endpoint is configured.
    pub host: String,
    pub ipv6: bool,
    /// Only a port that is not the default of the protocol.
    port: Option<u16>,
    /// A path all requests start with, without a slash at its end.
    pub base_path: String,
}

fn check_host(host: &str) -> Result<()> {
    let valid = |byte: u8| byte.is_ascii_alphanumeric() || b"-._".contains(&byte);
    if host.bytes().all(valid) {
        Ok(())
    } else {
        Err(Error::invalid_input("Invalid S3 endpoint host"))
    }
}

fn parse_port(text: &str) -> Result<u16> {
    if text.is_empty() {
        return Err(Error::invalid_input("S3 endpoint port cannot be empty"));
    }
    let port = text
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| text.parse().ok());
    port.flatten()
        .filter(|port| *port != 0)
        .ok_or_else(|| Error::invalid_input(format!("Invalid S3 endpoint port '{text}'")))
}

fn check_base_path(path: &str) -> Result<()> {
    if path.contains('\\') {
        return Err(Error::invalid_input(
            "S3 endpoint paths cannot contain backslashes",
        ));
    }
    if url::has_invalid_escape(path) {
        return Err(Error::invalid_input(
            "S3 endpoint paths contain an invalid percent escape",
        ));
    }
    if path.split('/').any(|segment| matches!(segment, "." | "..")) {
        return Err(Error::invalid_input(
            "S3 endpoint paths cannot contain '.' or '..' segments",
        ));
    }
    Ok(())
}

/// Like C++, accepts leading zeros in the octets of an embedded IPv4 address.
fn is_ipv6(address: &str) -> bool {
    let Some(tail) = address.rfind(':') else {
        return false;
    };
    let last = &address[tail + 1..];
    if !last.contains('.') {
        return address.parse::<Ipv6Addr>().is_ok();
    }
    let octets: Option<Vec<u8>> = last
        .split('.')
        .map(|octet| {
            let digits = (1..=3).contains(&octet.len()) && octet.bytes().all(|byte| byte.is_ascii_digit());
            octet.parse().ok().filter(|_| digits)
        })
        .collect();
    octets
        .and_then(|octets| <[u8; 4]>::try_from(octets).ok())
        .is_some_and(|octets| {
            let address = format!("{}{}", &address[..=tail], Ipv4Addr::from(octets));
            address.parse::<Ipv6Addr>().is_ok()
        })
}

impl Endpoint {
    pub(crate) fn parse(endpoint: &str, ssl: bool) -> Result<Self> {
        let mut result = Self {
            ssl,
            host: String::new(),
            ipv6: false,
            port: None,
            base_path: String::new(),
        };
        let mut rest = endpoint.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
        if rest.is_empty() {
            return Ok(result);
        }
        if rest.contains(['?', '#']) {
            return Err(Error::invalid_input(
                "S3 endpoints cannot contain a query string or fragment",
            ));
        }
        if let Some((scheme, address)) = rest.split_once("://").filter(|(scheme, _)| !scheme.contains('/')) {
            let scheme = scheme.to_ascii_lowercase();
            result.ssl = match scheme.as_str() {
                "http" => false,
                "https" => true,
                _ => {
                    return Err(Error::invalid_input(format!(
                        "Unsupported S3 endpoint scheme '{scheme}'"
                    )));
                }
            };
            rest = address;
        }
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        if authority.is_empty() {
            return Err(Error::invalid_input("S3 endpoint authority cannot be empty"));
        }
        if authority.contains('@') {
            return Err(Error::invalid_input(
                "S3 endpoints cannot contain user information",
            ));
        }
        let port = if let Some(address) = authority.strip_prefix('[') {
            let (host, port) = address
                .split_once(']')
                .filter(|(host, _)| is_ipv6(host))
                .ok_or_else(|| Error::invalid_input("Invalid bracketed IPv6 S3 endpoint"))?;
            result.ipv6 = true;
            host.clone_into(&mut result.host);
            match port.strip_prefix(':') {
                None if port.is_empty() => None,
                None => {
                    return Err(Error::invalid_input(
                        "Invalid bracketed IPv6 S3 endpoint authority",
                    ));
                }
                Some(port) => Some(parse_port(port)?),
            }
        } else {
            let (host, port) = match authority.split_once(':') {
                Some((_, port)) if port.contains(':') => {
                    return Err(Error::invalid_input("IPv6 S3 endpoints must use brackets"));
                }
                Some((host, port)) => (host, Some(parse_port(port)?)),
                None => (authority, None),
            };
            if host.is_empty() {
                return Err(Error::invalid_input("S3 endpoint host cannot be empty"));
            }
            check_host(host)?;
            host.clone_into(&mut result.host);
            port
        };
        result.host.make_ascii_lowercase();
        result.port = port.filter(|port| *port != if result.ssl { 443 } else { 80 });
        check_base_path(path)?;
        path.trim_end_matches('/').clone_into(&mut result.base_path);
        Ok(result)
    }

    pub(crate) fn has_default_port(&self) -> bool {
        self.port.is_none()
    }

    pub(crate) fn set_host(&mut self, host: &str) -> Result<()> {
        check_host(host)?;
        self.host = host.to_ascii_lowercase();
        self.ipv6 = false;
        Ok(())
    }

    /// This endpoint with `bucket` in front of its host.
    pub(crate) fn authority_of_bucket(&self, bucket: &str) -> Result<String> {
        if self.ipv6 {
            return Err(Error::invalid_input("IPv6 S3 endpoints require path-style URLs"));
        }
        let authority = format!("{bucket}.{}", self.authority());
        Self::parse(&authority, self.ssl).map(|endpoint| endpoint.authority())
    }

    pub(crate) fn authority(&self) -> String {
        let mut authority = if self.ipv6 {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if let Some(port) = self.port {
            authority.push(':');
            authority.push_str(&port.to_string());
        }
        authority
    }

    pub(crate) fn is_aws(&self) -> bool {
        self.host.is_empty() || self.host.starts_with("s3.") && self.host.ends_with(".amazonaws.com")
    }

    /// `<account>.r2.cloudflarestorage.com`, also with a jurisdiction.
    pub(crate) fn is_r2(&self) -> bool {
        let Some(account) = self.host.strip_suffix(".r2.cloudflarestorage.com") else {
            return false;
        };
        match account.split_once('.') {
            None => !account.is_empty(),
            Some((account, jurisdiction)) => {
                !account.is_empty() && matches!(jurisdiction, "eu" | "us" | "fedramp")
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_are_split_and_normalized() {
        let parts = |text: &str, ssl| {
            let endpoint = Endpoint::parse(text, ssl).unwrap();
            (endpoint.ssl, endpoint.authority(), endpoint.base_path)
        };
        let expected = |ssl, authority: &str, path: &str| (ssl, authority.to_owned(), path.to_owned());
        assert_eq!(parts("  ", true), expected(true, "", ""));
        assert_eq!(
            parts("S3.Example.com", true),
            expected(true, "s3.example.com", "")
        );
        assert_eq!(parts("http://host:80/", true), expected(false, "host", ""));
        assert_eq!(
            parts("http://host:443/a/b//", true),
            expected(false, "host:443", "/a/b")
        );
        assert_eq!(
            parts("host:9000/x%20y", false),
            expected(false, "host:9000", "/x%20y")
        );
        assert_eq!(parts("[::1]:9000", false), expected(false, "[::1]:9000", ""));
        assert_eq!(
            parts("[::ffff:127.000.0.1]", true),
            expected(true, "[::ffff:127.000.0.1]", "")
        );
    }

    #[test]
    fn wrong_endpoints_are_refused() {
        for (text, message) in [
            ("host?x", "S3 endpoints cannot contain a query string or fragment"),
            ("ftp://host", "Unsupported S3 endpoint scheme 'ftp'"),
            ("http:///path", "S3 endpoint authority cannot be empty"),
            ("user@host", "S3 endpoints cannot contain user information"),
            ("[::1", "Invalid bracketed IPv6 S3 endpoint"),
            ("[1.2.3.4]", "Invalid bracketed IPv6 S3 endpoint"),
            ("[::1]x", "Invalid bracketed IPv6 S3 endpoint authority"),
            ("::1", "IPv6 S3 endpoints must use brackets"),
            (":80", "S3 endpoint host cannot be empty"),
            ("ho st", "Invalid S3 endpoint host"),
            ("host:", "S3 endpoint port cannot be empty"),
            ("host:0", "Invalid S3 endpoint port '0'"),
            ("host:+80", "Invalid S3 endpoint port '+80'"),
            ("host:65536", "Invalid S3 endpoint port '65536'"),
            ("host/a\\b", "S3 endpoint paths cannot contain backslashes"),
            ("host/%2", "S3 endpoint paths contain an invalid percent escape"),
            (
                "host/a/../b",
                "S3 endpoint paths cannot contain '.' or '..' segments",
            ),
        ] {
            assert_eq!(
                Endpoint::parse(text, true).unwrap_err().raw_message(),
                message,
                "{text}"
            );
        }
    }

    #[test]
    fn cloudflare_hosts_are_known_by_name() {
        let is_r2 = |host: &str| Endpoint::parse(host, true).unwrap().is_r2();
        assert!(is_r2("abc.r2.cloudflarestorage.com"));
        assert!(is_r2("abc.eu.r2.cloudflarestorage.com"));
        assert!(!is_r2("abc.xx.r2.cloudflarestorage.com"));
        assert!(!is_r2("r2.cloudflarestorage.com"));
    }
}
