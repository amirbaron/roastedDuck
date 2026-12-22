//! Secrets of type `quack`: the token of a server, and with it its address and certificate
//! (`QuackSecret`).

use std::collections::{BTreeMap, BTreeSet};

use roastedduck_ast::{OnCreateConflict, SecretPersistType};
use roastedduck_catalog::Transaction;
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::cast::ValueCast as _;
use roastedduck_planner::ClientContext;
use roastedduck_planner::operator::CreateSecretInput;
use roastedduck_quack::uri::{QuackUri, normalize_fingerprint};
use roastedduck_types::Value;

use crate::database::DatabaseInstance;
use crate::secrets::{KeyValueSecret, Parameters, provider_not_found};

pub(crate) const TYPE: &str = "quack";
pub(crate) const PROVIDER: &str = "config";

/// The secret `create_secret_if_not_exists` makes: that of `CREATE SECRET` without a name.
const DEFAULT_NAME: &str = "__default_quack";

/// The scope that matches every server.
const ANY_SERVER: &str = "quack:";

const TOKEN: &str = "token";
const EXTRA_HTTP_HEADERS: &str = "extra_http_headers";
const SSL_FINGERPRINT: &str = "ssl_fingerprint";

/// `CREATE SECRET (TYPE quack, ...)` (`CreateQuackSecretFromConfig`).
pub(crate) fn create(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let is_default = input.provider.is_empty();
    if !is_default && input.provider != PROVIDER {
        return Err(provider_not_found(TYPE, &input.provider, false));
    }
    let parameters = Parameters::new(TYPE, PROVIDER);
    let mut map = BTreeMap::new();
    for (name, value) in &input.options {
        let lower = String::from_utf8_lossy(name.as_bytes()).to_ascii_lowercase();
        let Some(ty) = parameters.get(&lower) else {
            let default = if is_default { "default " } else { "" };
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Unknown parameter \"{name}\" for secret type \"{TYPE}\" with {default}provider \"{PROVIDER}\""
            )));
        };
        let value = value.default_cast_as(ty).map_err(|error| {
            Error::binder(format!(
                "Failed to cast option \"{lower}\" to type '{ty}': '{}'",
                error.raw_message()
            ))
        })?;
        let value = match lower.as_str() {
            // Checked here, so that a typing error does not wait for the first connection.
            SSL_FINGERPRINT => Value::varchar(normalize_fingerprint(&value.to_varchar()?)?),
            _ => value,
        };
        map.insert(lower, value);
    }
    Ok(KeyValueSecret {
        name: input.name.clone(),
        secret_type: TYPE.into(),
        provider: PROVIDER.into(),
        scope: if input.scope.is_empty() {
            vec![ANY_SERVER.into()]
        } else {
            input.scope.clone()
        },
        map,
        redact_keys: BTreeSet::from([TOKEN.into()]),
    })
}

/// Which secret stands in when none is named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fallback {
    /// The one whose scope matches the address.
    Matching,
    /// That, or else the only one there is.
    MatchingOrOnly,
}

/// The secret for a server: the one called `name`, or else the one for the address `path`
/// (`QuackSecret::Find`).
pub(super) fn find(
    context: &ClientContext,
    name: Option<&Value>,
    path: &str,
    fallback: Fallback,
) -> Result<Option<KeyValueSecret>> {
    let instance = super::instance(context)?;
    let Some(name) = name else {
        let matching = instance.secrets.lookup_secret(path, TYPE)?;
        if matching.is_some() || fallback == Fallback::Matching {
            return Ok(matching.map(|entry| entry.secret));
        }
        let mut secrets = instance
            .secrets
            .all_secrets_in(Some(&context.transaction))?
            .into_iter()
            .map(|entry| entry.secret)
            .filter(|secret| secret.secret_type.eq_ignore_ascii_case(TYPE));
        let only = secrets.next();
        return Ok(only.filter(|_| secrets.next().is_none()));
    };
    if name.is_null() {
        return Err(Error::invalid_input("secret cannot be NULL"));
    }
    let name = name.to_varchar()?;
    if name.is_empty() {
        return Err(Error::invalid_input("secret cannot be empty"));
    }
    let secret = instance
        .secrets
        .get_secret_by_name(&name, None, &context.transaction)?
        .ok_or_else(|| Error::invalid_input(format!("Secret with name \"{name}\" not found")))?
        .secret;
    if !secret.secret_type.eq_ignore_ascii_case(TYPE) {
        return Err(Error::invalid_input(format!(
            "Secret \"{name}\" has type \"{}\" - a secret of type \"{TYPE}\" is required",
            secret.secret_type
        )));
    }
    Ok(Some(secret))
}

/// The server a secret is for, if its scope names one (`QuackSecret::TryGetEndpoint`).
pub(super) fn endpoint(secret: &KeyValueSecret) -> Result<Option<QuackUri>> {
    let mut found: Option<QuackUri> = None;
    for scope in &secret.scope {
        let scope = scope.trim_ascii();
        if scope.is_empty() || super::is_bare_uri(scope) {
            continue;
        }
        let uri = QuackUri::parse(scope, false)?;
        if let Some(other) = &found
            && other.canonical() != uri.canonical()
        {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "Secret \"{}\" is scoped to multiple endpoints ({} and {}) - specify the URI explicitly to choose one",
                secret.name,
                other.uri(),
                uri.uri()
            )));
        }
        found = Some(uri);
    }
    Ok(found)
}

pub(super) fn token(secret: &KeyValueSecret) -> Result<String> {
    match secret.map.get(TOKEN) {
        Some(token) if !token.is_null() => token.to_varchar(),
        _ => Err(Error::invalid_input(roastedduck_common::byte_format!(
            "Quack secret \"{}\" does not contain a token",
            secret.name
        ))),
    }
}

/// The certificate the server must show, if the secret says.
pub(super) fn ssl_fingerprint(secret: &KeyValueSecret) -> Result<Option<String>> {
    let fingerprint = secret.map.get(SSL_FINGERPRINT).filter(|value| !value.is_null());
    let fingerprint = fingerprint.map(Value::to_varchar).transpose()?;
    Ok(fingerprint.filter(|fingerprint| !fingerprint.is_empty()))
}

/// The headers of every request to the server.
pub(super) fn extra_headers(secret: &KeyValueSecret) -> Result<Vec<(String, String)>> {
    let entries = secret.map.get(EXTRA_HTTP_HEADERS).and_then(Value::children);
    let mut headers = Vec::new();
    for entry in entries.unwrap_or_default() {
        if let Some([name, value]) = entry.children() {
            headers.push((name.to_varchar()?, value.to_varchar()?));
        }
    }
    Ok(headers)
}

/// Stores the token of a server for the next time (`QuackSecret::CreateDefault`). A secret that
/// has the name already stays as it is.
pub(super) fn create_default(instance: &DatabaseInstance, token: &str) -> Result<()> {
    let transaction = roastedduck_function::file_system::opener()
        .and_then(|client| client.active_transaction())
        .and_then(|transaction| transaction.downcast::<Transaction>().ok())
        .ok_or_else(|| Error::internal("a secret is created outside of a transaction"))?;
    let input = CreateSecretInput {
        secret_type: TYPE.into(),
        provider: String::new(),
        name: DEFAULT_NAME.into(),
        options: vec![(ByteString::from(TOKEN), Value::varchar(token))],
        scope: Vec::new(),
        storage: ByteString::new(),
        persist_type: SecretPersistType::Persistent,
        on_conflict: OnCreateConflict::IgnoreOnConflict,
    };
    instance.secrets.create_secret(&input, &transaction)
}
