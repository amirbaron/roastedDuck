//! The two forms of a connection string: `keyword=value` pairs, and a URI.
use roastedduck_common::{Error, Result};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

/// Every option of libpq.
pub const OPTIONS: &[&str] = &[
    "host",
    "hostaddr",
    "port",
    "dbname",
    "user",
    "password",
    "passfile",
    "require_auth",
    "channel_binding",
    "connect_timeout",
    "client_encoding",
    "options",
    "application_name",
    "fallback_application_name",
    "keepalives",
    "keepalives_idle",
    "keepalives_interval",
    "keepalives_count",
    "tcp_user_timeout",
    "replication",
    "gssencmode",
    "sslmode",
    "requiressl",
    "sslnegotiation",
    "sslcompression",
    "sslcert",
    "sslkey",
    "sslkeylogfile",
    "sslpassword",
    "sslcertmode",
    "sslrootcert",
    "sslcrl",
    "sslcrldir",
    "sslsni",
    "requirepeer",
    "ssl_min_protocol_version",
    "ssl_max_protocol_version",
    "min_protocol_version",
    "max_protocol_version",
    "krbsrvname",
    "gsslib",
    "gssdelegation",
    "scram_client_key",
    "scram_server_key",
    "service",
    "servicefile",
    "target_session_attrs",
    "load_balance_hosts",
    "oauth_issuer",
    "oauth_client_id",
    "oauth_client_secret",
    "oauth_scope",
];

/// The options whose values nobody may see.
const SECRETS: &[&str] = &[
    "password",
    "sslpassword",
    "scram_client_key",
    "scram_server_key",
    "oauth_client_secret",
];

/// What stands in their place, as in `duckdb_secrets()`.
const REDACTED: &str = "redacted";

pub(crate) fn invalid(message: impl Into<String>) -> Error {
    Error::invalid_input(message.into())
}
fn decode(value: &str) -> Result<String> {
    percent_encoding::percent_decode_str(value)
        .decode_utf8()
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| invalid("invalid UTF-8 in PostgreSQL connection URI"))
}

/// An option and where the value is in the connection string.
struct Field {
    key: String,
    value: String,
    place: Range<usize>,
}

impl Field {
    fn is_known(&self) -> bool {
        OPTIONS.contains(&self.key.as_str())
    }

    fn is_secret(&self) -> bool {
        SECRETS.contains(&self.key.as_str())
    }
}

fn is_uri(input: &str) -> bool {
    input.starts_with("postgresql://") || input.starts_with("postgres://")
}

fn fields(input: &str) -> Result<Vec<Field>> {
    if is_uri(input) {
        uri_fields(input)
    } else {
        keyword_fields(input)
    }
}

/// The options that a connection string has itself, in contrast to those of the environment.
pub fn explicit(input: &str) -> Result<BTreeMap<String, String>> {
    let fields = fields(input)?;
    if let Some(unknown) = fields.iter().position(|field| !field.is_known()) {
        let key = shown(&fields[unknown].key, &fields[..unknown]);
        return Err(invalid(format!("invalid connection option \"{key}\"\n")));
    }
    Ok(fields.into_iter().map(|field| (field.key, field.value)).collect())
}

/// A word that is no option, as an error may show it. It can be part of a password: one with a
/// space that is not quoted, or in a URI that is not taken for one.
fn shown<'a>(word: &'a str, before: &[Field]) -> &'a str {
    let follows_secret = before.last().is_some_and(Field::is_secret);
    if follows_secret || word.contains(['@', ':']) {
        REDACTED
    } else {
        word
    }
}

/// Whether it is clear what is a password in a connection string. It is not if it has mistakes,
/// or an `@` behind the address of a URI: then a `/` or `?` is probably part of the password.
pub fn is_clear(input: &str) -> bool {
    let last = input.rfind('@').filter(|_| is_uri(input)).unwrap_or(0);
    fields(input).is_ok_and(|fields| {
        fields.iter().all(|field| {
            let is_login = matches!(field.key.as_str(), "user" | "password");
            field.is_known() && (is_login || field.place.start >= last)
        })
    })
}

/// A connection string as it may be shown: without passwords and other secrets.
pub fn redacted(input: &str) -> Cow<'_, str> {
    let Some(mut fields) = is_clear(input).then(|| fields(input).ok()).flatten() else {
        return REDACTED.into();
    };
    fields.retain(Field::is_secret);
    if fields.is_empty() {
        return input.into();
    }
    let mut result = String::new();
    let mut end = 0;
    for field in fields {
        result += &input[end..field.place.start];
        result += REDACTED;
        end = field.place.end;
    }
    (result + &input[end..]).into()
}

fn keyword_fields(input: &str) -> Result<Vec<Field>> {
    let mut result = Vec::new();
    let mut chars = input.char_indices().peekable();
    loop {
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        if chars.peek().is_none() {
            return Ok(result);
        }
        let mut key = String::new();
        while let Some((_, c)) = chars.next_if(|(_, c)| !c.is_whitespace() && *c != '=') {
            key.push(c);
        }
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        if key.is_empty() || chars.next_if(|(_, c)| *c == '=').is_none() {
            return Err(invalid(format!(
                "missing \"=\" after \"{}\" in connection info string\n",
                shown(&key, &result)
            )));
        }
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        let start = chars.peek().map_or(input.len(), |(position, _)| *position);
        let quoted = chars.next_if(|(_, c)| *c == '\'').is_some();
        let unterminated = || invalid("unterminated quoted string in connection info string\n");
        let mut value = String::new();
        let mut closed = !quoted;
        while let Some((_, c)) = chars.next_if(|(_, c)| quoted || !c.is_whitespace()) {
            if c == '\\' {
                value.push(chars.next().ok_or_else(unterminated)?.1);
            } else if quoted && c == '\'' {
                closed = true;
                break;
            } else {
                value.push(c);
            }
        }
        if !closed {
            return Err(unterminated());
        }
        let end = chars.peek().map_or(input.len(), |(position, _)| *position);
        result.push(Field {
            key,
            value,
            place: start..end,
        });
    }
}

/// The options of a URI, in the order of their places.
fn uri_fields(input: &str) -> Result<Vec<Field>> {
    let place = |part: &str| {
        let start = part.as_ptr() as usize - input.as_ptr() as usize;
        start..start + part.len()
    };
    let field = |key: &str, value: &str| {
        Ok::<_, Error>(Field {
            key: key.to_owned(),
            value: decode(value)?,
            place: place(value),
        })
    };
    let uri = input.split_once("://").map_or(input, |(_, uri)| uri);
    // A question mark in the user info belongs to it.
    let start = match uri.find(['@', '/']) {
        Some(end) if uri.as_bytes()[end] == b'@' => end + 1,
        _ => 0,
    };
    let (address, query) = match uri[start..].find('?') {
        Some(end) => (&uri[..start + end], &uri[start + end + 1..]),
        None => (uri, ""),
    };
    let (authority, database) = address.split_once('/').unwrap_or((address, ""));
    let mut result = Vec::new();
    let hosts = if let Some((user, hosts)) = authority.rsplit_once('@') {
        let (user, password) = user.split_once(':').map_or((user, None), |(u, p)| (u, Some(p)));
        result.push(field("user", user)?);
        if let Some(password) = password {
            result.push(field("password", password)?);
        }
        hosts
    } else {
        authority
    };
    let mut names = Vec::new();
    let mut ports = Vec::new();
    for host in hosts.split(',').filter(|s| !s.is_empty()) {
        let (name, port) = if let Some(ip) = host.strip_prefix('[') {
            let (ip, tail) = ip
                .split_once(']')
                .ok_or_else(|| invalid("invalid IPv6 address in connection URI"))?;
            (ip, tail.strip_prefix(':').unwrap_or(""))
        } else {
            host.split_once(':').unwrap_or((host, ""))
        };
        names.push(decode(name)?);
        ports.push(decode(port)?);
    }
    if !names.is_empty() {
        let lists = [("host", names), ("port", ports)];
        for (key, values) in lists {
            if values.iter().any(|value| !value.is_empty()) {
                result.push(Field {
                    key: key.into(),
                    value: values.join(","),
                    place: place(hosts),
                });
            }
        }
    }
    if !database.is_empty() {
        result.push(field("dbname", database)?);
    }
    for option in query.split('&').filter(|s| !s.is_empty()) {
        let (key, value) = option
            .split_once('=')
            .ok_or_else(|| invalid("missing key/value separator in connection URI"))?;
        result.push(field(&decode(key)?, value)?);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwords_are_not_shown() {
        for (input, shown) in [
            ("", ""),
            ("dbname=d  user = 'a b'", "dbname=d  user = 'a b'"),
            ("host=h password=p\\ w user=u", "host=h password=redacted user=u"),
            ("password = 'it''", "redacted"),
            (
                "password='a\\'b c' port=1 password=é",
                "password=redacted port=1 password=redacted",
            ),
            ("password= user=u", "password= redacted"),
            (
                "host=h oauth_client_secret=s",
                "host=h oauth_client_secret=redacted",
            ),
            (
                "postgres://u@h/d?sslmode=disable",
                "postgres://u@h/d?sslmode=disable",
            ),
            (
                "postgresql://u:p?%40@h:1,h2/d?sslmode=disable&pass%77ord=x&sslpassword=y",
                "postgresql://u:redacted@h:1,h2/d?sslmode=disable&pass%77ord=redacted&sslpassword=redacted",
            ),
            ("postgres://u:a@b@h/d", "postgres://u:redacted@h/d"),
            ("postgres://u:p@h/d?password", "redacted"),
            ("p@ss", "redacted"),
            // A `/` or `?` in a password that is not encoded, and schemes that are not known.
            ("postgres://u@/d", "postgres://u@/d"),
            ("postgres:///d?user=u", "postgres:///d?user=u"),
            ("postgres://u:1/p@h/d", "redacted"),
            ("postgres://u:p/a?t=b@h/d", "redacted"),
            ("postgres://u:p/a?user=b@h/d", "redacted"),
            ("POSTGRES://u:p@h/d", "redacted"),
            ("postgress://u:p@h/d?sslmode=disable", "redacted"),
            (" postgres://u:p@h/d", "redacted"),
            ("password=a b=c", "redacted"),
        ] {
            assert_eq!(redacted(input), shown, "{input}");
        }
    }

    #[test]
    fn errors_do_not_show_passwords() {
        for (input, shown) in [
            ("usr=u", "invalid connection option \"usr\"\n"),
            (
                "host=h password=p usr",
                "missing \"=\" after \"redacted\" in connection info string\n",
            ),
            ("mine", "missing \"=\" after \"mine\" in connection info string\n"),
            ("password=a b=c", "invalid connection option \"redacted\"\n"),
            (
                "password=a b",
                "missing \"=\" after \"redacted\" in connection info string\n",
            ),
            (
                "POSTGRES://u:p@h/d",
                "missing \"=\" after \"redacted\" in connection info string\n",
            ),
            (
                "postgress://u:p@h/d?sslmode=disable",
                "invalid connection option \"redacted\"\n",
            ),
        ] {
            assert_eq!(explicit(input).unwrap_err().raw_message(), shown, "{input}");
        }
    }

    #[test]
    fn options_are_read_from_both_forms() {
        let options = |input| explicit(input).unwrap().into_iter().collect::<Vec<_>>();
        let expected = [
            ("dbname", "d b"),
            ("host", "h,::1"),
            ("port", "1,2"),
            ("user", "u"),
        ]
        .map(|(key, value)| (key.to_owned(), value.to_owned()));
        assert_eq!(options("user=u host=h,::1 port = 1,2 dbname='d b'"), expected);
        assert_eq!(options("postgres://u@h:1,[::1]:2/d%20b"), expected);
        assert!(explicit("usr=u").is_err());
    }
}
