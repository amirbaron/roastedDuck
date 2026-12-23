//! libpq-style connection options, kept separate from the wire driver's subset.
use crate::connect::invalid_value;
use crate::conninfo::{explicit, invalid};
use crate::error::connection_error;
use roastedduck_common::Result;
use std::collections::BTreeMap;

#[derive(Clone, Default)]
pub struct Parameters {
    values: BTreeMap<String, String>,
}
impl std::fmt::Debug for Parameters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresParameters")
            .field("host", &self.get("host"))
            .field("dbname", &self.get("dbname"))
            .field("user", &self.get("user"))
            .field("sslmode", &self.get("sslmode"))
            .finish_non_exhaustive()
    }
}

const ENVIRONMENT: &[(&str, &str)] = &[
    ("host", "PGHOST"),
    ("hostaddr", "PGHOSTADDR"),
    ("port", "PGPORT"),
    ("dbname", "PGDATABASE"),
    ("user", "PGUSER"),
    ("password", "PGPASSWORD"),
    ("passfile", "PGPASSFILE"),
    ("application_name", "PGAPPNAME"),
    ("options", "PGOPTIONS"),
    ("connect_timeout", "PGCONNECT_TIMEOUT"),
    ("sslmode", "PGSSLMODE"),
    ("sslrootcert", "PGSSLROOTCERT"),
    ("sslcert", "PGSSLCERT"),
    ("sslkey", "PGSSLKEY"),
    ("sslpassword", "PGSSLPASSWORD"),
    ("sslcrl", "PGSSLCRL"),
    ("sslnegotiation", "PGSSLNEGOTIATION"),
    ("channel_binding", "PGCHANNELBINDING"),
    ("require_auth", "PGREQUIREAUTH"),
    ("target_session_attrs", "PGTARGETSESSIONATTRS"),
    ("load_balance_hosts", "PGLOADBALANCEHOSTS"),
    ("service", "PGSERVICE"),
];

/// Where a server is without a host in the connection string.
pub(crate) const DEFAULT_HOST: &str = if cfg!(unix) { "/tmp" } else { "localhost" };

/// The options that take one of some words. That is checked before a server is asked.
const CHOICES: &[(&str, &[&str])] = &[
    ("channel_binding", &["disable", "prefer", "require"]),
    (
        "sslmode",
        &[
            "disable",
            "allow",
            "prefer",
            "require",
            "verify-ca",
            "verify-full",
        ],
    ),
    ("sslnegotiation", &["postgres", "direct"]),
    ("load_balance_hosts", &["disable", "random"]),
];

impl Parameters {
    pub fn parse(input: &str) -> Result<Self> {
        let mut values = explicit(input)?;
        let service = values
            .get("service")
            .cloned()
            .or_else(|| std::env::var("PGSERVICE").ok());
        if let Some(service) = service.filter(|s| !s.is_empty()) {
            let path = std::env::var("PGSERVICEFILE").unwrap_or_else(|_| {
                format!("{}/.pg_service.conf", std::env::var("HOME").unwrap_or_default())
            });
            let content = std::fs::read_to_string(&path)
                .map_err(|_| invalid(format!("service file '{path}' could not be read")))?;
            let mut active = false;
            let mut found = false;
            for line in content
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
            {
                if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                    active = section == service;
                    found |= active;
                } else if active && let Some((key, value)) = line.split_once('=') {
                    values
                        .entry(key.trim().into())
                        .or_insert_with(|| value.trim().into());
                }
            }
            if !found {
                return Err(invalid(format!("definition of service '{service}' not found")));
            }
        }
        for &(key, variable) in ENVIRONMENT {
            if !values.contains_key(key)
                && let Ok(value) = std::env::var(variable)
                && !value.is_empty()
            {
                values.insert(key.into(), value);
            }
        }
        if !values.contains_key("user") {
            values.insert(
                "user".into(),
                whoami::username().map_err(|e| invalid(e.to_string()))?,
            );
        }
        if !values.contains_key("dbname") {
            values.insert("dbname".into(), values.get("user").cloned().unwrap_or_default());
        }
        if !values.contains_key("hostaddr") {
            values.entry("host".into()).or_insert_with(|| DEFAULT_HOST.into());
        }
        values.entry("port".into()).or_insert_with(|| "5432".into());
        values.entry("sslmode".into()).or_insert_with(|| "prefer".into());
        Ok(Self { values })
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.values.insert(key.into(), value.into());
    }

    /// The password for a host: the one that is given, or one of the password file.
    pub(crate) fn password(&self, host: &str, port: u16) -> Option<String> {
        if let Some(password) = self.get("password").filter(|password| !password.is_empty()) {
            return Some(password.to_owned());
        }
        let file = self.get("passfile").map_or_else(
            || format!("{}/.pgpass", std::env::var("HOME").unwrap_or_default()),
            str::to_owned,
        );
        let content = std::fs::read_to_string(&file).ok()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // Others can read it, so libpq ignores it.
            if std::fs::metadata(&file).is_ok_and(|file| file.permissions().mode() & 0o077 != 0) {
                return None;
            }
        }
        let is_default = host.is_empty() || host == DEFAULT_HOST;
        let port = port.to_string();
        let wanted = [
            if is_default { "localhost" } else { host },
            &port,
            self.get("dbname").unwrap_or_default(),
            self.get("user").unwrap_or_default(),
        ];
        content
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .find_map(|line| password_of_line(line, wanted))
    }

    /// The options that hold for every host. The host itself is chosen in `connect`.
    pub(crate) fn wire_config(&self) -> Result<tokio_postgres::Config> {
        for (option, allowed) in CHOICES {
            if let Some(value) = self.get(option).filter(|value| !value.is_empty())
                && !allowed.contains(&value)
            {
                return Err(invalid_value(option, value));
            }
        }
        if self.get("sslnegotiation") == Some("direct")
            && let Some(mode @ ("disable" | "allow" | "prefer")) = self.get("sslmode")
        {
            return Err(connection_error(format!(
                "weak sslmode \"{mode}\" may not be used with sslnegotiation=direct (use \"require\", \
                 \"verify-ca\", or \"verify-full\")\n"
            )));
        }
        let mut text = String::new();
        for (key, value) in &self.values {
            let key = match key.as_str() {
                // These are used here, not by the wire driver.
                "host"
                | "hostaddr"
                | "port"
                | "password"
                | "connect_timeout"
                | "target_session_attrs"
                | "load_balance_hosts"
                | "sslmode"
                | "sslrootcert"
                | "sslcert"
                | "sslkey"
                | "sslpassword"
                | "sslcrl"
                | "passfile"
                | "service"
                | "servicefile"
                | "oauth_issuer"
                | "oauth_client_id"
                | "oauth_client_secret"
                | "oauth_scope"
                | "require_auth" => continue,
                // Rows are always read as UTF-8, and there is neither GSSAPI nor compression.
                #[allow(clippy::match_same_arms, reason = "it is for another reason")]
                "client_encoding" | "krbsrvname" | "gsslib" | "gssdelegation" | "sslcompression" => continue,
                "gssencmode" if value != "require" => continue,
                "fallback_application_name" if self.values.contains_key("application_name") => continue,
                "fallback_application_name" => "application_name",
                "keepalives_count" => "keepalives_retries",
                "gssencmode"
                | "replication"
                | "requiressl"
                | "sslkeylogfile"
                | "sslcertmode"
                | "sslcrldir"
                | "sslsni"
                | "requirepeer"
                | "ssl_min_protocol_version"
                | "ssl_max_protocol_version"
                | "min_protocol_version"
                | "max_protocol_version"
                | "scram_client_key"
                | "scram_server_key" => {
                    return Err(connection_error(format!(
                        "connection option \"{key}\" is not supported\n"
                    )));
                }
                key => key,
            };
            text.push_str(key);
            text.push_str("='");
            text.push_str(&value.replace('\\', "\\\\").replace('\'', "\\'"));
            text.push_str("' ");
        }
        let mut config: tokio_postgres::Config = text
            .parse()
            .map_err(|e: tokio_postgres::Error| invalid(e.to_string()))?;
        if let Some(policy) = self.get("require_auth").filter(|s| !s.is_empty()) {
            let negated = policy.starts_with('!');
            let mut seen = std::collections::BTreeSet::new();
            for part in policy.split(',') {
                if part.starts_with('!') != negated {
                    return Err(invalid(if negated {
                        format!("require_auth method \"{part}\" cannot be mixed with negative methods")
                    } else {
                        format!(
                            "negative require_auth method \"{part}\" cannot be mixed with non-negative methods"
                        )
                    }));
                }
                let method = part.strip_prefix('!').unwrap_or(part);
                if !["password", "md5", "gss", "sspi", "scram-sha-256", "oauth", "none"].contains(&method) {
                    return Err(invalid(format!("invalid require_auth value: \"{method}\"")));
                }
                if !seen.insert(method) {
                    return Err(invalid(format!(
                        "require_auth method \"{part}\" is specified more than once"
                    )));
                }
            }
            config.authentication_policy(policy.to_owned());
        }
        Ok(config)
    }
}

/// The password of a line `host:port:database:user:password`, if it is for these.
fn password_of_line(line: &str, wanted: [&str; 4]) -> Option<String> {
    let mut fields = vec![String::new()];
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            ':' if fields.len() < 5 => fields.push(String::new()),
            c => fields.last_mut()?.push(if c == '\\' { chars.next()? } else { c }),
        }
    }
    let is_match = fields.len() == 5
        && fields
            .iter()
            .zip(wanted)
            .all(|(field, wanted)| field == "*" || field == wanted);
    is_match.then(|| fields.remove(4))
}
