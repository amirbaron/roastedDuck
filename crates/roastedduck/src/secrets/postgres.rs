//! PostgreSQL config-secret binding and ordered connection string construction.
use super::{
    BTreeMap, BTreeSet, CreateSecretInput, Error, KeyValueSecret, Result, Value, ValueCast,
    provider_not_found,
};

pub(crate) const CONNECTION_OPTIONS: &[&str] = &[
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
    "target_session_attrs",
    "load_balance_hosts",
    "oauth_issuer",
    "oauth_client_id",
    "oauth_client_secret",
    "oauth_scope",
];
pub(super) fn create(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let provider = if input.provider.is_empty() {
        "config"
    } else {
        &input.provider
    };
    if provider != "config" {
        return Err(provider_not_found(
            "postgres",
            provider,
            input.provider.is_empty(),
        ));
    }
    let parameters = super::Parameters::new("postgres", provider);
    let mut map = BTreeMap::new();
    // Of an option and its alias, the last one in the order of DuckDB's hash map counts. After
    // the one that the parser fills there are three more, each filled from the one before: two
    // copies of the statement, and the values. The four plain copies of that keep the order.
    let mut options = input.options.clone();
    for _ in 0..3 {
        options = roastedduck_function::named_parameters_in_map_order(&options)
            .cloned()
            .collect();
    }
    for (name, value) in &options {
        let lower = String::from_utf8_lossy(name.to_ascii_lowercase().as_bytes()).into_owned();
        let key = match lower.as_str() {
            "database" => "dbname",
            "hostname" => "host",
            "username" => "user",
            other => other,
        };
        let Some(ty) = parameters.get(&lower) else {
            return Err(super::unknown_parameter(
                name,
                "postgres",
                provider,
                input.provider.is_empty(),
            ));
        };
        let value = value.default_cast_as(ty).map_err(|error| {
            Error::binder(format!(
                "Failed to cast option \"{lower}\" to type '{ty}': '{}'",
                error.raw_message()
            ))
        })?;
        map.insert(key.to_owned(), Value::varchar(value.to_varchar()?));
    }
    Ok(KeyValueSecret {
        name: input.name.clone(),
        secret_type: "postgres".into(),
        provider: "config".into(),
        scope: Vec::new(),
        map,
        redact_keys: BTreeSet::from([
            "password".into(),
            "sslpassword".into(),
            "oauth_client_secret".into(),
            "uri".into(),
        ]),
    })
}

pub(crate) fn escape(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}
