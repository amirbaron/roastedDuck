//! The `quack:` addresses of servers (DuckDB's `QuackUri`).

use roastedduck_common::{Error, Result};

/// The port of an address that names none.
pub const DEFAULT_PORT: u16 = 9494;

/// The address of a server, and how to talk to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuackUri {
    /// The address as it was written, without the spaces around it.
    uri: String,
    host: String,
    port: u16,
    ipv6: bool,
    ssl: bool,
    /// The certificate to trust, normalized; `None` verifies the certificate the usual way.
    fingerprint: Option<String>,
}

impl QuackUri {
    /// Reads `quack:<host>[:<port>]`, `quack://...` and `quack:[<ipv6>]...`.
    pub fn parse(uri: &str, ssl: bool) -> Result<Self> {
        let uri = uri.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\u{b}');
        // Only the scheme in front goes: a host such as `my-quack` may hold the text again.
        let rest = uri
            .strip_prefix("quack://")
            .or_else(|| uri.strip_prefix("quack:"))
            .ok_or_else(|| {
                Error::invalid_input("Invalid DuckDB Quack RPC URI, needs to start with 'quack:'")
            })?;
        if rest.is_empty() {
            return Err(Error::invalid_input("Missing hostname"));
        }
        let (ipv6_host, rest) = match rest.strip_prefix('[') {
            Some(bracketed) => {
                let (host, rest) = bracketed
                    .split_once(']')
                    .ok_or_else(|| Error::invalid_input("Invalid IPv6 URL, missing ']'"))?;
                if host.is_empty() {
                    return Err(Error::invalid_input("Missing IPv6 Address"));
                }
                (Some(host), rest)
            }
            None => (None, rest),
        };
        let (host, port) = match rest.split_once(':') {
            Some((host, port)) => (host, parse_port(port)?),
            None => (rest, DEFAULT_PORT),
        };
        Ok(Self {
            uri: uri.to_owned(),
            host: ipv6_host.unwrap_or(host).to_owned(),
            port,
            ipv6: ipv6_host.is_some(),
            ssl,
            fingerprint: None,
        })
    }

    /// The same server at another port, written canonically.
    #[must_use]
    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self.uri = self.canonical();
        self
    }

    /// The address as it was written.
    pub fn uri(&self) -> &str {
        &self.uri
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub const fn port(&self) -> u16 {
        self.port
    }

    pub const fn is_ipv6(&self) -> bool {
        self.ipv6
    }

    pub const fn ssl(&self) -> bool {
        self.ssl
    }

    pub const fn set_ssl(&mut self, ssl: bool) {
        self.ssl = ssl;
    }

    /// The fingerprint of the one certificate to trust, as [`normalize_fingerprint`] writes it.
    pub fn fingerprint(&self) -> Option<&str> {
        self.fingerprint.as_deref()
    }

    /// Trusts the certificate with this fingerprint and no other.
    pub fn set_fingerprint(&mut self, fingerprint: &str) -> Result<()> {
        self.fingerprint = Some(normalize_fingerprint(fingerprint)?);
        Ok(())
    }

    /// Whether the server is on this machine, where plain HTTP is the default.
    pub fn is_local(&self) -> bool {
        self.host.eq_ignore_ascii_case("localhost") || self.host == "127.0.0.1" || self.host == "::1"
    }

    /// The host as addresses hold it: IPv6 in brackets, without which the port is ambiguous.
    fn authority_host(&self) -> String {
        if self.ipv6 {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        }
    }

    /// `quack:<host>:<port>`, whatever way the address was written.
    pub fn canonical(&self) -> String {
        format!("quack:{}:{}", self.authority_host(), self.port)
    }

    /// The `Host` header of requests to the server.
    pub fn authority(&self) -> String {
        format!("{}:{}", self.authority_host(), self.port)
    }

    /// The HTTP address of the server.
    pub fn http(&self) -> String {
        format!("http{}://{}", if self.ssl { "s" } else { "" }, self.authority())
    }
}

/// A port as C++'s `stoi` reads it: digits in front, and whatever follows is ignored.
fn parse_port(text: &str) -> Result<u16> {
    if text.is_empty() {
        return Err(Error::invalid_input("Invalid Port \"\""));
    }
    let number = text.trim_start();
    let unsigned = number.strip_prefix('+').unwrap_or(number);
    let digits = unsigned
        .find(|c: char| !c.is_ascii_digit())
        .map_or(unsigned, |end| &unsigned[..end]);
    digits
        .parse()
        .map_err(|_| Error::invalid_input(format!("Invalid Port \"{text}\" - must be between 0 and 65535")))
}

/// The canonical form of a certificate's SHA-256 fingerprint: 64 uppercase hex digits. Also
/// reads the colons that `openssl x509 -fingerprint -sha256` prints and a `sha256:` in front.
pub fn normalize_fingerprint(fingerprint: &str) -> Result<String> {
    let trimmed = fingerprint.trim_ascii();
    let digits = match trimmed.get(..7) {
        Some(prefix) if prefix.eq_ignore_ascii_case("sha256:") => &trimmed[7..],
        _ => trimmed,
    };
    let mut result = String::with_capacity(64);
    for c in digits.chars() {
        if c == ':' || c == ' ' {
            continue;
        }
        if !c.is_ascii_hexdigit() {
            return Err(Error::invalid_input(format!(
                "Invalid SSL fingerprint \"{fingerprint}\": expected the SHA-256 fingerprint of the server \
                 certificate as hex digits, optionally separated by colons"
            )));
        }
        result.push(c.to_ascii_uppercase());
    }
    if result.len() != 64 {
        return Err(Error::invalid_input(format!(
            "Invalid SSL fingerprint \"{fingerprint}\": a SHA-256 fingerprint has 64 hex digits, got {}",
            result.len()
        )));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(uri: &str) -> QuackUri {
        QuackUri::parse(uri, true).unwrap()
    }

    fn message(uri: &str) -> String {
        QuackUri::parse(uri, true).unwrap_err().raw_message().into_owned()
    }

    #[test]
    fn reads_every_way_to_write_an_address() {
        for (uri, http, canonical) in [
            (
                "quack:localhost",
                "https://localhost:9494",
                "quack:localhost:9494",
            ),
            (" quack://host:1 ", "https://host:1", "quack:host:1"),
            ("quack://my-quack:5", "https://my-quack:5", "quack:my-quack:5"),
            ("quack:[::1]", "https://[::1]:9494", "quack:[::1]:9494"),
            ("quack:[::1]:80", "https://[::1]:80", "quack:[::1]:80"),
        ] {
            assert_eq!(parse(uri).http(), http);
            assert_eq!(parse(uri).canonical(), canonical);
            assert_eq!(parse(canonical).http(), http);
        }
        assert_eq!(QuackUri::parse("quack:h", false).unwrap().http(), "http://h:9494");
        assert_eq!(parse("quack:h:0").with_port(77).uri(), "quack:h:77");
    }

    #[test]
    fn rejects_broken_addresses() {
        assert_eq!(message("quack:"), "Missing hostname");
        assert_eq!(message("quack:[::1"), "Invalid IPv6 URL, missing ']'");
        assert_eq!(message("quack:[]"), "Missing IPv6 Address");
        assert_eq!(message("quack:h:"), "Invalid Port \"\"");
        for port in ["70000", "-1", "x", "99999999999999999999"] {
            assert_eq!(
                message(&format!("quack:h:{port}")),
                format!("Invalid Port \"{port}\" - must be between 0 and 65535")
            );
        }
        assert!(message("http://h").starts_with("Invalid DuckDB Quack RPC URI"));
    }

    #[test]
    fn normalizes_fingerprints() {
        let digits = "ab".repeat(32);
        let colons = vec!["ab"; 32].join(":");
        for text in [
            digits.clone(),
            colons.clone(),
            format!("SHA256:{colons}"),
            format!(" {digits} "),
        ] {
            assert_eq!(normalize_fingerprint(&text).unwrap(), digits.to_uppercase());
        }
        assert!(normalize_fingerprint("abc").is_err());
        assert!(normalize_fingerprint(&"zz".repeat(32)).is_err());
        assert!(normalize_fingerprint("sha25é").is_err());
    }
}
