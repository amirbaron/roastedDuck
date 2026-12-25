//! The secrets of S3 and the services like it: what `CREATE SECRET` makes of its options
//! (`CreateS3SecretFunctions`), and how requests find and refresh them.
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use roastedduck_ast::{OnCreateConflict, SecretPersistType};
use roastedduck_common::{ByteString, Error, Result};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::logging::{LogLevel, LogScope};
use roastedduck_planner::ClientContext;
use roastedduck_planner::operator::CreateSecretInput;
use roastedduck_types::Value;

use super::{KeyValueSecret, Parameters, SecretEntry, SecretManager, provider_not_found, unknown_parameter};

/// The types of secrets that cover S3 URLs, in the order they are looked for.
const TYPES: [&str; 4] = ["s3", "r2", "gcs", "aws"];

/// The keys whose values decide whether a refreshed secret is a new one
/// (`S3SecretConfig::CredentialMaterialKeys`).
const CREDENTIAL_KEYS: [&str; 14] = [
    "key_id",
    "secret",
    "session_token",
    "region",
    "endpoint",
    "kms_key_id",
    "url_style",
    "use_ssl",
    "url_compatibility_mode",
    "requester_pays",
    "bearer_token",
    "user_project",
    "account_id",
    "sse_c_key",
];

pub(crate) struct S3SecretLookup(pub Arc<SecretManager>);

impl std::fmt::Debug for S3SecretLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3SecretLookup").finish_non_exhaustive()
    }
}

impl S3SecretLookup {
    /// The secret of each type that covers `path`.
    fn secrets_for(&self, path: &str) -> Result<Vec<SecretEntry>> {
        let mut found = Vec::new();
        for kind in TYPES {
            found.extend(self.0.lookup_secret(path, kind)?);
        }
        Ok(found)
    }
}

/// `CREATE OR REPLACE SECRET` with the options the secret keeps for this
/// (`GenerateRefreshSecretInfo`).
fn refresh_input(entry: &SecretEntry, info: &Value) -> Result<CreateSecretInput> {
    let secret = &entry.secret;
    let fields = info.logical_type().struct_children().zip(info.children());
    let (fields, values) =
        fields.ok_or_else(|| Error::invalid_input("Invalid input passed to refresh_info"))?;
    let options = fields.iter().zip(values);
    Ok(CreateSecretInput {
        secret_type: secret.secret_type.clone(),
        provider: secret.provider.clone(),
        name: secret.name.clone(),
        storage: entry.storage.as_str().into(),
        scope: secret.scope.clone(),
        options: options
            .map(|((name, _), value)| (name.clone(), value.clone()))
            .collect(),
        on_conflict: OnCreateConflict::ReplaceOnConflict,
        persist_type: if entry.persistent {
            SecretPersistType::Persistent
        } else {
            SecretPersistType::Temporary
        },
    })
}

/// `SecretCredentialMaterialChanged`.
fn is_new(old: &KeyValueSecret, fresh: &KeyValueSecret) -> bool {
    CREDENTIAL_KEYS
        .into_iter()
        .any(|key| match (old.map.get(key), fresh.map.get(key)) {
            (None, None) => false,
            (Some(old), Some(fresh)) => old.compare_not_distinct(fresh) != Some(std::cmp::Ordering::Equal),
            _ => true,
        })
}

/// The name as error messages and logs show it.
fn quoted(name: &ByteString) -> String {
    format!(
        "\"{}\"",
        String::from_utf8_lossy(name.as_bytes()).replace('"', "\"\"")
    )
}

impl roastedduck_httpfs::s3::ResolveS3Secret for S3SecretLookup {
    fn resolve(&self, path: &str) -> Result<Option<BTreeMap<String, Value>>> {
        let secret = self.secrets_for(path)?.into_iter().next();
        Ok(secret.map(|entry| entry.secret.map))
    }

    fn refreshes(&self, path: &str) -> Result<bool> {
        let secrets = self.secrets_for(path)?;
        Ok(secrets
            .iter()
            .any(|entry| entry.secret.map.contains_key("refresh_info")))
    }

    fn refresh(&self, path: &str) -> Result<bool> {
        let Some(context) = roastedduck_function::file_system::opener()
            .and_then(|client| client.transaction_context())
            .and_then(|context| context.downcast::<ClientContext>().ok())
        else {
            return Ok(false);
        };
        let _refresh = self.0.refresh_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut refreshed = false;
        for entry in self.secrets_for(path)? {
            let Some(info) = entry.secret.map.get("refresh_info") else {
                continue;
            };
            let input = refresh_input(&entry, info)?;
            let name = quoted(&entry.secret.name);
            self.0.create_refreshed_secret(&input, &context.transaction).map_err(|error| {
                Error::new(error.kind(), format!(
                    "Exception thrown while trying to refresh secret {name}. To fix this, please recreate or remove the secret and try again. Error: '{error}'"
                ))
            })?;
            let fresh = self
                .0
                .secret_in_storage(&entry.secret.name, &entry.storage, &context.transaction)?;
            if let (Some(fresh), Some(logger)) = (fresh, context.function_client.logger())
                && logger.should_log(LogScope::Connection, "", LogLevel::Info)
                && is_new(&entry.secret, &fresh)
            {
                let key = fresh
                    .map
                    .get("key_id")
                    .map_or_else(|| Ok("NULL".to_owned()), Value::to_varchar)?;
                let message = format!("Successfully refreshed secret: {name}, new key_id: {key}");
                logger.write_log(LogScope::Connection, "", LogLevel::Info, &message)?;
            }
            refreshed = true;
        }
        Ok(refreshed)
    }

    fn batch_identity(&self, path: &str) -> Result<Vec<Vec<u8>>> {
        let mut result = Vec::new();
        for kind in TYPES {
            result.push(kind.as_bytes().to_vec());
            if let Some(entry) = self.0.lookup_secret(path, kind)? {
                result.push(b"1".to_vec());
                result.push(entry.secret.name.as_bytes().to_vec());
                result.push(entry.secret.provider.as_bytes().to_vec());
                result.push(entry.storage.as_bytes().to_vec());
                result.push(entry.persistent.to_string().into_bytes());
                result.push(
                    entry
                        .secret
                        .match_score(path)
                        .unwrap_or_default()
                        .to_string()
                        .into_bytes(),
                );
                result.push(entry.secret.scope.len().to_string().into_bytes());
                result.extend(entry.secret.scope.iter().map(|s| s.as_bytes().to_vec()));
            } else {
                result.push(b"0".to_vec());
            }
        }
        Ok(result)
    }
}

/// What `CREATE SECRET` with the `config` provider stores.
pub(super) fn create(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let provider = if input.provider.is_empty() {
        "config"
    } else {
        input.provider.as_str()
    };
    let kind = input.secret_type.as_str();
    if provider != "config" {
        return Err(provider_not_found(kind, provider, input.provider.is_empty()));
    }
    let options = cast_options(input, provider)?;
    let mut map = BTreeMap::new();
    let account = options.iter().find(|(name, _)| name == "account_id");
    if let Some((_, account)) = account {
        // Explicit options replace these.
        let endpoint = format!("{}.r2.cloudflarestorage.com", account.to_varchar()?);
        map.insert("endpoint".to_owned(), Value::varchar(endpoint));
        map.insert("url_style".to_owned(), Value::varchar("path"));
    }
    let given = |key: &str| options.iter().any(|(name, _)| name == key);
    if given("refresh") && given("refresh_info") {
        return Err(Error::invalid_input(
            "Can not set `refresh` and `refresh_info` at the same time",
        ));
    }
    for (name, value) in &options {
        let value = match name.as_str() {
            "account_id" => continue,
            "refresh" => {
                let all = options
                    .iter()
                    .map(|(name, value)| (name.as_str().into(), value.clone()));
                map.insert("refresh_info".to_owned(), Value::struct_value(all.collect()));
                Value::varchar("auto")
            }
            "refresh_info" => struct_of_map(value)?,
            "url_style" => {
                let style = value.to_varchar()?.to_lowercase();
                roastedduck_httpfs::s3::is_path_style(&style)?;
                Value::varchar(style)
            }
            "sse_c_key" => {
                roastedduck_httpfs::s3::verify_customer_key(&value.to_varchar()?)?;
                value.clone()
            }
            _ => value.clone(),
        };
        map.insert(name.clone(), value);
    }
    let scope = if input.scope.is_empty() {
        default_scope(kind)
    } else {
        input.scope.clone()
    };
    let redacted = ["sse_c_key", "bearer_token", "refresh_info"];
    let redacted = redacted.into_iter().filter(|key| map.contains_key(*key));
    Ok(KeyValueSecret {
        name: input.name.clone(),
        secret_type: input.secret_type.clone(),
        provider: provider.into(),
        scope,
        redact_keys: ["secret", "session_token"]
            .into_iter()
            .chain(redacted)
            .map(str::to_owned)
            .collect(),
        map,
    })
}

/// The scope of a secret that is created without one.
pub(crate) fn default_scope(kind: &str) -> Vec<String> {
    let scope: &[&str] = match kind {
        "s3" => &["s3://", "s3n://", "s3a://"],
        "r2" => &["r2://"],
        "gcs" => &["gcs://", "gs://"],
        _ => &[""],
    };
    scope.iter().copied().map(str::to_owned).collect()
}

/// The options with lowercase names and the types the provider asks for.
pub(crate) fn cast_options(input: &CreateSecretInput, provider: &str) -> Result<Vec<(String, Value)>> {
    let kind = &input.secret_type;
    let parameters = Parameters::new(kind, provider);
    let cast = |(name, value): &(ByteString, Value)| {
        let lower = String::from_utf8_lossy(name.to_ascii_lowercase().as_bytes()).into_owned();
        let Some(ty) = parameters.get(&lower) else {
            return Err(unknown_parameter(name, kind, provider, input.provider.is_empty()));
        };
        let value = value.default_cast_as(ty).map_err(|error| {
            let message = error.raw_message();
            let message = message.strip_prefix("Failed to cast value: ").unwrap_or(&message);
            Error::binder(format!(
                "Failed to cast option \"{lower}\" to type '{ty}': '{message}'"
            ))
        })?;
        Ok((lower, value))
    };
    input.options.iter().map(cast).collect()
}

/// The entries of `map` as the fields of a struct.
fn struct_of_map(map: &Value) -> Result<Value> {
    let mut fields = Vec::new();
    for entry in map.children().unwrap_or_default() {
        let Some([key, value]) = entry.children() else {
            return Err(Error::invalid_input("Invalid input passed to refresh_info"));
        };
        fields.push((key.to_varchar_bytes()?, value.clone()));
    }
    Ok(Value::struct_value(fields))
}
