//! Secrets (DuckDB's `SecretManager`, `KeyValueSecret` and the `memory` / `local_file`
//! secret storages). The core build knows the `http` secret type with its `config` and
//! `env` providers; the types of extensions are reported as such.
//!
//! Secret catalog versions follow the transaction manager; persistent file writes
//! happen immediately, independently of catalog rollback, as in DuckDB.
//! Persistent key/value secrets use DuckDB's `MAP(VARCHAR, ANY)` representation;
//! legacy port files remain readable and are rewritten in that format on replacement.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::extensions::native_path;
use roastedduck_ast::{OnCreateConflict, OnEntryNotFound, SecretPersistType};
use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::file_system::{
    create_directories, verify_can_access_directory, verify_can_access_file, verify_file_system_enabled,
};
use roastedduck_function::logging::FileSystemLogger;
use roastedduck_planner::operator::CreateSecretInput;
use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
use roastedduck_serde::{DeserializeObject, Deserializer, SerializationOptions, SerializeObject, Serializer};
use roastedduck_types::{LogicalType, Value};

mod azure;
mod catalog;
mod parameters;
pub(crate) use parameters::Parameters;
pub(crate) mod postgres;
pub(crate) use azure::AzureSecretLookup;
use catalog::SecretCatalog;
use roastedduck_storage::transaction::Transaction;

const CONNECTION_STORAGE: &str = "connection";

/// The active opener follows the client into worker threads. Store the
/// versioned catalog with that client so unrelated connections cannot
/// enumerate it and a dropped connection cannot leave an entry behind.
fn connection_catalog() -> Option<Arc<SecretCatalog>> {
    let client = roastedduck_function::file_system::opener()?;
    Some(
        client
            .connection_cache()
            .get_or_insert_with("connection_secrets", SecretCatalog::default),
    )
}

/// The storage of temporary secrets (`SecretManager::TEMPORARY_STORAGE_NAME`).
pub(crate) const TEMPORARY_STORAGE: &str = "memory";
/// The storage of persistent secrets (`SecretManager::LOCAL_FILE_STORAGE_NAME`).
pub(crate) const LOCAL_FILE_STORAGE: &str = "local_file";
/// The extension of persistent secret files.
const SECRET_FILE_EXTENSION: &str = ".duckdb_secret";

/// `EXTENSION_SECRET_TYPES`.
const EXTENSION_SECRET_TYPES: [(&str, &str); 14] = [
    ("aws", "httpfs"),
    ("azure", "azure"),
    ("ducklake", "ducklake"),
    ("gcs", "httpfs"),
    ("huggingface", "httpfs"),
    ("iceberg", "iceberg"),
    ("mysql", "mysql_scanner"),
    ("postgres", "postgres_scanner"),
    ("quack", "quack"),
    ("r2", "httpfs"),
    ("rds", "postgres_scanner"),
    ("s3", "httpfs"),
    ("uc", "unity_catalog"),
    ("unity_catalog", "unity_catalog"),
];

/// `EXTENSION_SECRET_PROVIDERS` (DuckDB spells one extension `httfps`).
const EXTENSION_SECRET_PROVIDERS: [(&str, &str); 17] = [
    ("s3/config", "httpfs"),
    ("gcs/config", "httpfs"),
    ("r2/config", "httpfs"),
    ("s3/credential_chain", "aws"),
    ("gcs/credential_chain", "aws"),
    ("r2/credential_chain", "aws"),
    ("aws/credential_chain", "aws"),
    ("rds/credential_chain", "aws"),
    ("azure/access_token", "azure"),
    ("azure/config", "azure"),
    ("azure/credential_chain", "azure"),
    ("azure/service_principal", "azure"),
    ("huggingface/config", "httfps"),
    ("huggingface/credential_chain", "httpfs"),
    ("bearer/config", "httpfs"),
    ("mysql/config", "mysql_scanner"),
    ("postgres/config", "postgres_scanner"),
];

/// Compiled-in providers needed for the type and the explicitly named provider.
/// The connection checks the autoload setting before using these hints.
pub(crate) fn autoload_extensions(input: &CreateSecretInput) -> [Option<&'static str>; 2] {
    let secret_type = EXTENSION_SECRET_TYPES
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(&input.secret_type))
        .map(|(_, extension)| *extension);
    let key = format!("{}/{}", input.secret_type, input.provider);
    let provider = if input.secret_type == "rds" && input.provider.is_empty() {
        Some("aws")
    } else {
        EXTENSION_SECRET_PROVIDERS
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(&key))
            .map(|(_, extension)| *extension)
    };
    [secret_type, provider]
}

/// A secret as a map of keys to values (DuckDB's `KeyValueSecret`).
#[derive(Clone, Debug)]
pub(crate) struct KeyValueSecret {
    pub name: ByteString,
    pub secret_type: String,
    pub provider: String,
    /// The path prefixes the secret applies to (`prefix_paths`).
    pub scope: Vec<String>,
    pub map: BTreeMap<String, Value>,
    /// Keys whose values are shown as `redacted`.
    pub redact_keys: BTreeSet<String>,
}

/// Authority-only URI scopes match the complete authority. Scope prefixes
/// that include a path, and bare schemes, retain normal prefix semantics.
fn scope_matches(prefix: &str, path: &str) -> bool {
    let Some(rest) = path.strip_prefix(prefix) else {
        return false;
    };
    let Some((scheme, authority)) = prefix.split_once("://") else {
        return true;
    };
    let authority_only = !scheme.is_empty()
        && !scheme.contains(['/', '\\'])
        && !authority.is_empty()
        && !authority.contains(['/', '\\', '?', '#']);
    !authority_only || rest.is_empty() || rest.starts_with('/')
}

impl KeyValueSecret {
    /// `KeyValueSecret::ToString`.
    pub fn to_display_string(&self, redact: bool) -> Result<ByteString> {
        let mut result = byte_format!(
            "name={};type={};provider={};serializable=true;scope=",
            self.name,
            self.secret_type,
            self.provider
        );
        for prefix in &self.scope {
            result.push_bytes(prefix);
            result.push(b',');
        }
        result = ByteString::from(&result.as_bytes()[..result.len().saturating_sub(1)]);
        result.push(b';');
        let entries: Vec<ByteString> = self
            .map
            .iter()
            .map(|(key, value)| {
                let shown = if redact
                    && (self.redact_keys.contains(key)
                        || self.secret_type == "http" && key == "extra_http_headers")
                {
                    ByteString::from("redacted")
                } else {
                    value.to_varchar_bytes()?
                };
                Ok(byte_format!("{key}={shown}"))
            })
            .collect::<Result<_>>()?;
        result.push_bytes(ByteString::join(&entries, b";"));
        Ok(result)
    }

    /// `BaseSecret::MatchScore`: the length of the longest scope prefix of `path`.
    fn match_score(&self, path: &str) -> Option<i64> {
        if self.scope.is_empty() {
            return Some(0);
        }
        self.scope
            .iter()
            .filter(|prefix| scope_matches(prefix, path))
            .map(|prefix| i64::try_from(prefix.len()).unwrap_or(i64::MAX))
            .max()
    }
}

impl SerializeObject for KeyValueSecret {
    fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property(100, "type", &self.secret_type)?;
        serializer.write_property(101, "provider", &self.provider)?;
        serializer.write_property(102, "name", &self.name)?;
        serializer.write_property(103, "scope", &self.scope)?;
        let entries = self
            .map
            .iter()
            .map(|(key, value)| (Value::varchar(key), value.clone()))
            .collect();
        let map = Value::map(LogicalType::VARCHAR, LogicalType::ANY, entries);
        serializer.write_property(201, "secret_map", &map)?;
        let redact = Value::list(
            LogicalType::VARCHAR,
            self.redact_keys.iter().map(Value::varchar).collect(),
        );
        serializer.write_property(202, "redact_keys", &redact)
    }
}

impl DeserializeObject for KeyValueSecret {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let secret_type: String = deserializer.read_property(100, "type")?;
        let provider: String = deserializer.read_property(101, "provider")?;
        let name: ByteString = deserializer.read_property(102, "name")?;
        let scope: Vec<String> = deserializer.read_property(103, "scope")?;
        let serialization_type: u8 =
            deserializer.read_property_with_explicit_default(104, "serialization_type", 1)?;
        if serialization_type != 1 {
            return Err(Error::not_implemented(
                "Custom secret deserializers are not supported",
            ));
        }
        let entries: Value = deserializer.read_property(201, "secret_map")?;
        let mut map = BTreeMap::new();
        for entry in entries
            .children()
            .ok_or_else(|| Error::serialization("Secret map is not a nested value"))?
        {
            let fields = entry
                .children()
                .filter(|fields| fields.len() == 2)
                .ok_or_else(|| Error::serialization("Secret map entry is not a key/value pair"))?;
            map.insert(fields[0].to_varchar()?.to_ascii_lowercase(), fields[1].clone());
        }
        let redact: Value = deserializer.read_property(202, "redact_keys")?;
        let redact_keys = redact
            .children()
            .ok_or_else(|| Error::serialization("Secret redact keys are not a list"))?
            .iter()
            .map(|value| value.to_varchar().map(|key| key.to_ascii_lowercase()))
            .collect::<Result<BTreeSet<_>>>()?;
        Ok(Self {
            name,
            secret_type,
            provider,
            scope,
            map,
            redact_keys,
        })
    }
}

/// Reader for files written by the port before DuckDB-compatible persistence.
/// New writes always use `KeyValueSecret`'s typed MAP/LIST representation.
struct LegacyKeyValueSecret(KeyValueSecret);

impl DeserializeObject for LegacyKeyValueSecret {
    fn deserialize_fields(deserializer: &mut dyn Deserializer) -> Result<Self> {
        let secret_type: String = deserializer.read_property(100, "type")?;
        let provider: String = deserializer.read_property(101, "provider")?;
        let name: ByteString = deserializer.read_property(102, "name")?;
        let scope: Vec<String> = deserializer.read_property(103, "scope")?;
        let mut map = BTreeMap::new();
        deserializer.read_list_property(201, "secret_map", |deserializer, _| {
            deserializer.on_object_begin()?;
            let key: String = deserializer.read_property(100, "key")?;
            let value: Value = deserializer.read_property(101, "value")?;
            deserializer.on_object_end()?;
            map.insert(key, value);
            Ok(())
        })?;
        let redact: Vec<String> = deserializer.read_property(202, "redact_keys")?;
        Ok(Self(KeyValueSecret {
            name,
            secret_type,
            provider,
            scope,
            map,
            redact_keys: redact.into_iter().collect(),
        }))
    }
}

/// A secret with where it is stored (DuckDB's `SecretEntry`).
#[derive(Clone, Debug)]
pub(crate) struct SecretEntry {
    pub secret: KeyValueSecret,
    pub persistent: bool,
    pub storage: String,
}

pub(crate) struct HttpSecretLookup(pub Arc<SecretManager>);

pub(crate) struct S3SecretLookup(pub Arc<SecretManager>);

pub(crate) struct HuggingFaceSecretLookup(pub Arc<SecretManager>);
impl std::fmt::Debug for HuggingFaceSecretLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HuggingFaceSecretLookup").finish_non_exhaustive()
    }
}
impl roastedduck_httpfs::huggingface::ResolveSecret for HuggingFaceSecretLookup {
    fn token(&self, path: &str) -> Result<Option<String>> {
        self.0
            .lookup_secret(path, "huggingface")?
            .map(|entry| {
                entry
                    .secret
                    .map
                    .get("token")
                    .ok_or_else(|| Error::internal("HuggingFace secret missing token"))?
                    .to_varchar()
            })
            .transpose()
    }
}

fn create_huggingface_secret(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let provider = if input.provider.is_empty() {
        "config"
    } else {
        &input.provider
    };
    if !matches!(provider, "config" | "credential_chain") {
        return Err(provider_not_found(
            "huggingface",
            provider,
            input.provider.is_empty(),
        ));
    }
    let mut token = String::new();
    let parameters = Parameters::new("huggingface", provider);
    for (name, value) in &input.options {
        let lower = name.to_ascii_lowercase();
        let Some(ty) = parameters.get(std::str::from_utf8(&lower).unwrap_or("")) else {
            let default_string = if input.provider.is_empty() { "default " } else { "" };
            return Err(Error::binder(byte_format!(
                "Unknown parameter \"{name}\" for secret type \"huggingface\" with {default_string}provider \"{provider}\""
            )));
        };
        token = value
            .default_cast_as(ty)
            .map_err(|error| {
                Error::binder(format!(
                    "Failed to cast option \"token\" to type 'VARCHAR': '{}'",
                    error.raw_message()
                ))
            })?
            .to_varchar()?;
    }
    if provider == "credential_chain" {
        token = if let Ok(token) = std::env::var("HF_TOKEN") {
            token
        } else if let Ok(path) = std::env::var("HF_TOKEN_PATH") {
            read_huggingface_token(&path, " fetched from HF_TOKEN_PATH env variable", true)?
        } else if let Ok(home) = std::env::var("HF_HOME") {
            read_huggingface_token(
                &if home.is_empty() {
                    "token".into()
                } else {
                    format!("{home}/token")
                },
                " constructed using the HF_HOME variable: '$HF_HOME/token'",
                true,
            )?
        } else {
            read_huggingface_token("~/.cache/huggingface/token", "", false)?
        };
    }
    Ok(KeyValueSecret {
        name: input.name.clone(),
        secret_type: "huggingface".into(),
        provider: provider.into(),
        scope: if input.scope.is_empty() {
            vec!["hf://".into()]
        } else {
            input.scope.clone()
        },
        map: [("token".into(), Value::varchar(token))].into(),
        redact_keys: ["token".into()].into(),
    })
}

fn read_huggingface_token(path: &str, source: &str, fail: bool) -> Result<String> {
    use std::io::BufRead as _;
    let expanded = roastedduck_function::file_system::expand_path(&expand_home(path));
    let result = (|| {
        let file = std::fs::File::open(&expanded).map_err(|e| {
            Error::new(
                ErrorKind::Io,
                format!(
                    "Cannot open file \"{expanded}\": {}",
                    roastedduck_common::os_error_text(&e)
                ),
            )
        })?;
        let mut bytes = Vec::new();
        std::io::BufReader::new(file)
            .read_until(b'\n', &mut bytes)
            .map_err(|e| {
                Error::new(
                    ErrorKind::Io,
                    format!(
                        "Could not read from file \"{expanded}\": {}",
                        roastedduck_common::os_error_text(&e)
                    ),
                )
            })?;
        bytes.retain(|b| !matches!(b, b'\n' | b'\r'));
        String::from_utf8(bytes).map_err(|e| Error::new(ErrorKind::Io, e.to_string()))
    })();
    match result {
        Ok(token) => Ok(token),
        Err(error) if fail => Err(Error::new(
            ErrorKind::Io,
            format!(
                "Failed to read token path '{path}'{source}. (error: {})",
                error.raw_message()
            ),
        )),
        Err(_) => Ok(String::new()),
    }
}

impl std::fmt::Debug for S3SecretLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3SecretLookup").finish_non_exhaustive()
    }
}

impl roastedduck_httpfs::s3::ResolveS3Secret for S3SecretLookup {
    fn resolve(&self, path: &str) -> Result<Option<BTreeMap<String, Value>>> {
        for kind in ["s3", "r2", "gcs", "aws"] {
            if let Some(entry) = self.0.lookup_secret(path, kind)? {
                return Ok(Some(entry.secret.map));
            }
        }
        Ok(None)
    }
    fn refresh(&self, path: &str) -> Result<bool> {
        let Some(context) = roastedduck_function::file_system::opener()
            .and_then(|client| client.transaction_context())
            .and_then(|context| context.downcast::<roastedduck_planner::ClientContext>().ok())
        else {
            return Ok(false);
        };
        let _refresh = self.0.refresh_lock.lock().unwrap_or_else(PoisonError::into_inner);
        let mut refreshed = false;
        for kind in ["s3", "r2", "gcs", "aws"] {
            let Some(entry) = self.0.lookup_secret(path, kind)? else {
                continue;
            };
            let Some(info) = entry.secret.map.get("refresh_info") else {
                continue;
            };
            let fields = info
                .logical_type()
                .struct_children()
                .ok_or_else(|| Error::invalid_input("Invalid input passed to refresh_info"))?;
            let values = info
                .children()
                .ok_or_else(|| Error::invalid_input("Invalid input passed to refresh_info"))?;
            let input = CreateSecretInput {
                secret_type: entry.secret.secret_type.clone(),
                provider: entry.secret.provider.clone(),
                name: entry.secret.name.clone(),
                storage: entry.storage.as_str().into(),
                scope: entry.secret.scope.clone(),
                options: fields
                    .iter()
                    .zip(values)
                    .map(|((name, _), value)| (name.clone(), value.clone()))
                    .collect(),
                on_conflict: OnCreateConflict::ReplaceOnConflict,
                persist_type: if entry.persistent {
                    SecretPersistType::Persistent
                } else {
                    SecretPersistType::Temporary
                },
            };
            self.0.create_refreshed_secret(&input, &context.transaction).map_err(|error| {
                Error::new_bytes(error.kind(), byte_format!(
                    "Exception thrown while trying to refresh secret {}. To fix this, please recreate or remove the secret and try again. Error: '{}'",
                    entry.secret.name.as_bytes(), error.raw_message_bytes()
                ))
            })?;
            if let Some(logger) = context.function_client.logger()
                && logger.should_log(
                    roastedduck_function::logging::LogScope::Connection,
                    "",
                    roastedduck_function::logging::LogLevel::Info,
                )
                && let Some(new_secret) =
                    self.0
                        .secret_in_storage(&entry.secret.name, &entry.storage, &context.transaction)?
            {
                let changed = [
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
                    "account_id",
                ]
                .into_iter()
                .any(|key| match (entry.secret.map.get(key), new_secret.map.get(key)) {
                    (None, None) => false,
                    (Some(old), Some(new)) => {
                        old.compare_not_distinct(new) != Some(std::cmp::Ordering::Equal)
                    }
                    _ => true,
                });
                if changed {
                    let key = new_secret
                        .map
                        .get("key_id")
                        .cloned()
                        .unwrap_or_else(|| Value::null(LogicalType::VARCHAR));
                    let message = byte_format!(
                        "Successfully refreshed secret: {}, new key_id: {}",
                        entry.secret.name.as_bytes(),
                        key.to_varchar_bytes()?
                    );
                    logger.write_log_bytes(
                        roastedduck_function::logging::LogScope::Connection,
                        "",
                        roastedduck_function::logging::LogLevel::Info,
                        message.as_bytes(),
                    )?;
                }
            }
            refreshed = true;
        }
        Ok(refreshed)
    }
    fn batch_identity(&self, path: &str) -> Result<Vec<Vec<u8>>> {
        let mut result = Vec::new();
        for kind in ["s3", "r2", "gcs", "aws"] {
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

fn create_s3_secret(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let provider = if input.provider.is_empty() {
        "config"
    } else {
        input.provider.as_str()
    };
    if provider != "config" {
        return Err(provider_not_found(
            &input.secret_type,
            provider,
            input.provider.is_empty(),
        ));
    }
    let default_string = if input.provider.is_empty() { "default " } else { "" };
    let mut map = BTreeMap::new();
    // r2 defaults precede explicit endpoint/url_style overrides.
    if input.secret_type == "r2" {
        for (name, value) in &input.options {
            if name.as_bytes().eq_ignore_ascii_case(b"account_id") {
                map.insert(
                    "endpoint".into(),
                    Value::varchar(format!("{}.r2.cloudflarestorage.com", value.to_varchar()?)),
                );
                map.insert("url_style".into(), Value::varchar("path"));
            }
        }
    }
    let parameters = Parameters::new(&input.secret_type, provider);
    let mut refresh_fields = Vec::new();
    for (name, value) in &input.options {
        let native = name.to_ascii_lowercase();
        let lower = std::str::from_utf8(native.as_bytes()).unwrap_or("").to_owned();
        let Some(ty) = parameters.get(&lower) else {
            return Err(Error::binder(byte_format!(
                "Unknown parameter \"{name}\" for secret type \"{}\" with {default_string}provider \"{provider}\"",
                input.secret_type
            )));
        };
        let cast = value.default_cast_as(ty).map_err(|error| {
            let message = error.raw_message();
            let message = message.strip_prefix("Failed to cast value: ").unwrap_or(&message);
            Error::binder(format!(
                "Failed to cast option \"{lower}\" to type '{ty}': '{message}'"
            ))
        })?;
        refresh_fields.push((native, cast.clone()));
        if lower == "refresh_info" {
            if map.contains_key("refresh") || map.contains_key("refresh_info") {
                return Err(Error::invalid_input(
                    "Can not set `refresh` and `refresh_info` at the same time",
                ));
            }
            let mut fields = Vec::new();
            for pair in cast.children().unwrap_or_default() {
                let values = pair
                    .children()
                    .ok_or_else(|| Error::invalid_input("Invalid input passed to refresh_info"))?;
                let [key, value] = values else {
                    return Err(Error::invalid_input("Invalid input passed to refresh_info"));
                };
                fields.push((key.to_varchar_bytes()?, value.clone()));
            }
            map.insert(lower, Value::struct_value(fields));
        } else if lower == "refresh" {
            if map.contains_key("refresh_info") {
                return Err(Error::invalid_input(
                    "Can not set `refresh` and `refresh_info` at the same time",
                ));
            }
            map.insert(lower, Value::varchar("auto"));
        } else if lower != "account_id" {
            map.insert(lower, cast);
        }
    }
    if map.contains_key("refresh") {
        map.insert("refresh_info".into(), Value::struct_value(refresh_fields));
    }
    let mut scope = input.scope.clone();
    if scope.is_empty() {
        scope = match input.secret_type.as_str() {
            "s3" => vec!["s3://".into(), "s3n://".into(), "s3a://".into()],
            "r2" => vec!["r2://".into()],
            "gcs" => vec!["gcs://".into(), "gs://".into()],
            _ => vec![String::new()],
        };
    }
    let mut redact_keys: BTreeSet<String> = ["secret", "session_token"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    if map.contains_key("refresh_info") {
        // Nested refresh options can contain replacement credentials too.
        redact_keys.insert("refresh_info".into());
    }
    if input.secret_type == "gcs" && map.contains_key("bearer_token") {
        redact_keys.insert("bearer_token".into());
    }
    Ok(KeyValueSecret {
        name: input.name.clone(),
        secret_type: input.secret_type.clone(),
        provider: provider.into(),
        scope,
        map,
        redact_keys,
    })
}

impl std::fmt::Debug for HttpSecretLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpSecretLookup").finish_non_exhaustive()
    }
}

fn http_user_agent() -> String {
    let mut value = format!(
        "duckdb/{}({})",
        crate::Database::library_version(),
        crate::extensions::platform()
    );
    for name in ["duckdb_api", "custom_user_agent"] {
        if let Some(setting) = roastedduck_function::file_system::opener()
            .and_then(|c| c.settings())
            .and_then(|s| s.current_setting(name).ok())
            .filter(|v| !v.is_null())
            .and_then(|v| v.to_varchar().ok())
            && !setting.is_empty()
        {
            value.push(' ');
            value.push_str(&setting);
        }
    }
    value.push(' ');
    value.push_str(crate::Database::source_id());
    value
}

impl roastedduck_httpfs::ResolveHttpSecret for HttpSecretLookup {
    fn user_agent(&self) -> String {
        http_user_agent()
    }
    fn resolve(&self, url: &str) -> Result<Option<roastedduck_httpfs::HttpSecret>> {
        let Some(entry) = self.0.lookup_secret(url, "http")? else {
            return Ok(None);
        };
        let text = |key| {
            entry
                .secret
                .map
                .get(key)
                .filter(|v| !v.is_null())
                .map(Value::to_varchar)
                .transpose()
        };
        let mut result = roastedduck_httpfs::HttpSecret {
            verify_ssl: entry
                .secret
                .map
                .get("verify_ssl")
                .filter(|v| !v.is_null())
                .and_then(Value::as_bool),
            proxy: text("http_proxy")?,
            proxy_user: text("http_proxy_username")?,
            proxy_password: text("http_proxy_password")?,
            ..Default::default()
        };
        if let Some(bearer) = text("bearer_token")?.filter(|v| !v.is_empty()) {
            result.bearer_token = Some(bearer);
        }
        if let Some(headers) = entry
            .secret
            .map
            .get("extra_http_headers")
            .and_then(Value::children)
        {
            for pair in headers {
                let values = pair
                    .children()
                    .ok_or_else(|| Error::internal("HTTP header must be a key/value pair"))?;
                let [key, value] = values else {
                    return Err(Error::internal("HTTP header must be a key/value pair"));
                };
                let name = key.to_varchar()?;
                result.headers.retain(|(key, _)| !key.eq_ignore_ascii_case(&name));
                result.headers.push((name, value.to_varchar()?));
            }
        }
        Ok(Some(result))
    }
}

/// DuckDB 2.0.1's `LocalFileSecretStorage` escapes individual bytes.
/// Escaping '%' itself keeps literal escape sequences distinct.
const SECRET_ESCAPES: &[(u8, &[u8; 3])] = &[
    (b'%', b"%25"),
    (b'/', b"%2F"),
    (b'\\', b"%5C"),
    (b':', b"%3A"),
    (0, b"%00"),
    (b'.', b"%2E"),
];

fn secret_file_stem(name: &[u8]) -> ByteString {
    let mut result = ByteString::new();
    for (index, &byte) in name.iter().enumerate() {
        if (byte != b'.' || index == 0)
            && let Some((_, escape)) = SECRET_ESCAPES.iter().find(|(c, _)| *c == byte)
        {
            result.push_bytes(escape);
        } else {
            result.push(byte);
        }
    }
    result
}

fn secret_name_from_stem(mut stem: &[u8]) -> ByteString {
    let mut name = ByteString::new();
    while let Some(&byte) = stem.first() {
        if byte == b'%'
            && let Some((c, _)) = SECRET_ESCAPES
                .iter()
                .find(|(_, escape)| stem.starts_with(*escape))
        {
            name.push(*c);
            stem = &stem[3..];
        } else {
            name.push(byte);
            stem = &stem[1..];
        }
    }
    name
}

/// An older file can have a literal '%' sequence in its name. Both wire
/// formats start with the same three fields. Leave the data lazy.
fn stored_secret_name(path: &std::path::Path) -> Option<ByteString> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    // Only a prefix is needed to disambiguate a filesystem component.
    std::fs::File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    let mut reader = BinaryDeserializer::new(&bytes);
    reader.begin().ok()?;
    let fields = &mut reader as &mut dyn Deserializer;
    let _: ByteString = fields.read_property(100, "type").ok()?;
    let _: ByteString = fields.read_property(101, "provider").ok()?;
    fields.read_property(102, "name").ok()
}

#[derive(Debug)]
struct SecretFile {
    path: ByteString,
    loaded: Option<KeyValueSecret>,
}

/// The `local_file` storage: one file per secret, read when first needed
/// (`LocalFileSecretStorage` with its `DefaultSecretGenerator`).
#[derive(Debug)]
struct LocalFileStorage {
    path: String,
    /// The actual on-disk spelling survives case changes and replacement.
    files: BTreeMap<ByteString, SecretFile>,
    catalog: Arc<SecretCatalog>,
}

impl LocalFileStorage {
    fn new(path: &str) -> Self {
        let mut files = BTreeMap::new();
        if let Ok(entries) = std::fs::read_dir(path) {
            for file in entries.flatten() {
                let file_name = file.file_name();
                let file_name = ByteString::from(file_name.as_encoded_bytes());
                let Some(stem) = file_name.strip_suffix(SECRET_FILE_EXTENSION.as_bytes()) else {
                    continue;
                };
                // `ListFiles` follows links; a broken one is skipped.
                if !std::fs::metadata(file.path()).is_ok_and(|status| status.is_file() || status.is_dir()) {
                    continue;
                }
                let mut name = secret_name_from_stem(stem);
                if name.as_bytes() != stem
                    && let Some(original) = stored_secret_name(&file.path())
                {
                    name = original;
                }
                files.insert(
                    name.to_ascii_lowercase(),
                    SecretFile {
                        path: byte_format!("{path}/{file_name}"),
                        loaded: None,
                    },
                );
            }
        }
        Self {
            files,
            ..Self::without_files(path)
        }
    }

    /// The storage while `LocalFileSystem` is disabled: it finds no secrets.
    fn without_files(path: &str) -> Self {
        Self {
            path: path.to_owned(),
            files: BTreeMap::new(),
            catalog: Arc::default(),
        }
    }

    fn file_path(&self, name: &[u8]) -> Result<ByteString> {
        let key = ByteString::from(name.to_ascii_lowercase());
        if let Some(file) = self.files.get(&key) {
            return Ok(file.path.clone());
        }
        let stem = secret_file_stem(name);
        let path = byte_format!("{}/{stem}{SECRET_FILE_EXTENSION}", self.path);
        if let Some((other, _)) = self
            .files
            .iter()
            .find(|(_, file)| file.path.eq_ignore_ascii_case(&path))
        {
            return Err(Error::new_bytes(
                ErrorKind::Io,
                byte_format!(
                    "Failed to write the file '{path}' of the secret \"{name}\": the file belongs to the secret \"{other}\""
                ),
            ));
        }
        Ok(path)
    }

    /// The secret `name`, read from its file if needed.
    fn get(&mut self, name: &[u8]) -> Result<Option<KeyValueSecret>> {
        let key = ByteString::from(name.to_ascii_lowercase());
        let Some(file) = self.files.get_mut(&key) else {
            return Ok(None);
        };
        if let Some(secret) = &file.loaded {
            return Ok(Some(secret.clone()));
        }
        let path = file.path.clone();
        let bytes = read_secret_file(&path).map_err(|error| {
            if error.kind() != ErrorKind::Io {
                return error;
            }
            Error::new_bytes(
                ErrorKind::Io,
                byte_format!(
                    "Failed to open the persistent secret file: '{path}'. Some other process may have removed it, \
                     please restart and try again. (error message: '{}')",
                    error.raw_message_bytes()
                ),
            )
        })?;
        if bytes.is_empty() {
            return Err(Error::new_bytes(
                ErrorKind::Serialization,
                byte_format!(
                    "Failed to deserialize secret \"{key}\" from '{path}': file appears empty! Please remove the file, \
                     restart and try again"
                ),
            ));
        }
        let secret: KeyValueSecret = BinaryDeserializer::deserialize(&bytes)
            .or_else(|error| {
                BinaryDeserializer::deserialize::<LegacyKeyValueSecret>(&bytes)
                    .map(|secret| secret.0)
                    .map_err(|_| error)
            })
            .map_err(|error| {
            Error::new_bytes(
                ErrorKind::Serialization,
                byte_format!(
                    "Failed to deserialize the persistent secret file: '{path}'. The file maybe be corrupt, please \
                     remove the file, restart and try again. (error message: '{}')",
                    error.raw_message_bytes()
                ),
            )
        })?;
        file.loaded = Some(secret.clone());
        Ok(Some(secret))
    }

    fn catalog_get(
        &mut self,
        name: &[u8],
        transaction: Option<&Transaction>,
    ) -> Result<Option<KeyValueSecret>> {
        if !self.catalog.has_chain(name)
            && let Some(secret) = self.get(name)?
        {
            self.catalog.seed(secret);
        }
        Ok(self.catalog.get(name, transaction))
    }

    fn all(&mut self) -> Result<Vec<KeyValueSecret>> {
        let names: Vec<ByteString> = self.files.keys().cloned().collect();
        let mut result = Vec::with_capacity(names.len());
        for name in names {
            result.extend(self.get(&name)?);
        }
        Ok(result)
    }

    /// `LocalFileSecretStorage::WriteSecret`: a private file, written to a temporary
    /// path first.
    fn write(&mut self, secret: &KeyValueSecret) -> Result<()> {
        create_directories(self.path.as_bytes()).map_err(|error| {
            if error.kind() != ErrorKind::Io {
                return error;
            }
            Error::new_bytes(
                ErrorKind::Io,
                byte_format!(
                    "Failed to initialize persistent storage directory. (original error: '{}')",
                    error.raw_message_bytes()
                ),
            )
        })?;
        let key = secret.name.to_ascii_lowercase();
        let path = self.file_path(&secret.name)?;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let temp_path = byte_format!("{path}.tmp-{}-{nonce}", std::process::id());
        verify_can_access_file(&temp_path)?;
        let bytes = BinarySerializer::serialize(secret, SerializationOptions::default())?;
        let io_error = |error: std::io::Error| {
            Error::new_bytes(
                ErrorKind::Io,
                byte_format!("Could not write file \"{path}\": {error}"),
            )
        };
        let temporary = native_path(&temp_path)?;
        let destination = native_path(&path)?;
        // `BufferedFileWriter`: one write when flushed.
        let logger = FileSystemLogger::open(&temp_path);
        let written = replace_private_file(&temporary, &destination, |file| {
            use std::io::Write as _;
            file.write_all(&bytes)
        });
        if let Some(logger) = &logger {
            if written.is_ok() {
                logger.write(bytes.len() as u64, 0);
            }
            logger.close();
        }
        written.map_err(io_error)?;
        self.files.insert(key, SecretFile { path, loaded: Some(secret.clone()) });
        Ok(())
    }

    fn remove(&mut self, name: &[u8]) -> Result<()> {
        let key = ByteString::from(name.to_ascii_lowercase());
        let file = self.file_path(name)?;
        verify_can_access_file(&file)?;
        std::fs::remove_file(native_path(&file)?).map_err(|error| {
            Error::new_bytes(
                ErrorKind::Io,
                byte_format!(
                    "Failed to remove secret file '{file}', the file may have been removed by another duckdb \
                     instance. (original error: '{error}')"
                ),
            )
        })?;
        self.files.remove(&key);
        Ok(())
    }
}

/// Reads a secret file (`DefaultSecretGenerator::CreateDefaultEntryInternal`), which only its
/// owner may access.
fn read_secret_file(path: &ByteString) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let failed = |action: &str, error: &std::io::Error| {
        Error::new_bytes(
            ErrorKind::Io,
            byte_format!(
                "{action} file \"{path}\": {}",
                roastedduck_common::os_error_text(error)
            ),
        )
    };
    verify_can_access_file(path)?;
    let native = native_path(path)?;
    let mut file = std::fs::File::open(&native).map_err(|error| failed("Cannot open", &error))?;
    let logger = FileSystemLogger::open(path);
    let read = if is_private_file(&native) {
        // `BufferedFileReader`: one read of the whole file.
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map(|_| bytes)
            .map_err(|error| failed("Could not read from", &error))
    } else {
        Err(Error::new_bytes(
            ErrorKind::Io,
            byte_format!(
                "The secret file '{path}' has incorrect permissions! Please set correct permissions or remove file"
            ),
        ))
    };
    if let Some(logger) = &logger {
        if let Ok(bytes) = &read {
            logger.read(bytes.len() as u64, 0);
        }
        logger.close();
    }
    read
}

/// `LocalFileSystem::IsPrivateFile`: the group and others have no permission. A link counts
/// with its own permissions.
#[cfg(unix)]
fn is_private_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::symlink_metadata(path).is_ok_and(|status| status.mode() & 0o077 == 0)
}

#[cfg(not(unix))]
fn is_private_file(_path: &std::path::Path) -> bool {
    true
}

/// Publish only after the private file is complete and synced. An open
/// failure must not clean up a temporary file created by someone else.
fn replace_private_file(
    temporary: &std::path::Path,
    destination: &std::path::Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(temporary)?;
    let result = write(&mut file).and_then(|()| file.sync_all());
    drop(file);
    let result = result.and_then(|()| std::fs::rename(temporary, destination));
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}

/// The secret manager's settings (DuckDB's `SecretManagerConfig`).
#[derive(Debug)]
struct SecretConfig {
    secret_path: String,
    default_secret_path: String,
    allow_persistent_secrets: bool,
    default_storage: String,
}

#[derive(Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independently loaded extension providers and catalog initialization"
)]
struct ManagerState {
    config: SecretConfig,
    initialized: bool,
    temporary: Arc<SecretCatalog>,
    local_file: Option<LocalFileStorage>,
    httpfs_registered: bool,
    aws_registered: bool,
    azure_registered: bool,
    postgres_registered: bool,
    quack_registered: bool,
    remote: BTreeMap<String, Arc<crate::postgres::secret_storage::PostgresSecretStorage>>,
}

/// The secrets of a database instance (DuckDB's `SecretManager`).
#[derive(Debug)]
pub(crate) struct SecretManager {
    state: Mutex<ManagerState>,
    refresh_lock: Mutex<()>,
}

impl Default for SecretManager {
    fn default() -> Self {
        let home = std::env::var("HOME").unwrap_or_default();
        let default_secret_path = std::path::Path::new(&home)
            .join(".duckdb")
            .join("stored_secrets")
            .to_string_lossy()
            .into_owned();
        Self {
            refresh_lock: Mutex::new(()),
            state: Mutex::new(ManagerState {
                config: SecretConfig {
                    secret_path: default_secret_path.clone(),
                    default_secret_path,
                    allow_persistent_secrets: true,
                    default_storage: LOCAL_FILE_STORAGE.to_owned(),
                },
                initialized: false,
                temporary: Arc::default(),
                local_file: None,
                httpfs_registered: false,
                aws_registered: false,
                azure_registered: false,
                postgres_registered: false,
                quack_registered: false,
                remote: BTreeMap::new(),
            }),
        }
    }
}

/// `ExtensionHelper::AddExtensionInstallHintToErrorMsg` under the default settings (known
/// extensions are neither autoloaded nor autoinstalled).
fn install_hint(message: &str, extension: &str) -> String {
    roastedduck_function::extension_entries::add_install_hint(message, extension, false, false)
}

/// `SecretManager::ThrowTypeNotFoundError`.
/// A secret type the secret manager knows (DuckDB's `SecretType`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct SecretType {
    pub name: &'static str,
    pub default_provider: &'static str,
    /// The extension that registers the type; empty for built-in ones.
    pub extension: &'static str,
}

/// The secret types without extensions (`SecretManager::Initialize`): `http`.
pub(crate) const SECRET_TYPES: [SecretType; 1] = [SecretType {
    name: "http",
    default_provider: "config",
    extension: "",
}];

fn type_not_found(secret_type: &str) -> Error {
    let lower = secret_type.to_lowercase();
    match EXTENSION_SECRET_TYPES.iter().find(|(name, _)| *name == lower) {
        Some((_, extension)) => Error::invalid_input(install_hint(
            &format!(
                "Secret type '{secret_type}' does not exist, but it exists in the {extension} extension."
            ),
            extension,
        )),
        None => Error::invalid_input(format!("Secret type \"{secret_type}\" not found")),
    }
}

/// `SecretManager::ThrowProviderNotFoundError`.
pub(crate) fn provider_not_found(secret_type: &str, provider: &str, was_default: bool) -> Error {
    let key = format!("{}/{}", secret_type.to_lowercase(), provider.to_lowercase());
    let provider = roastedduck_ast::keyword::write_quoted(provider, '"');
    let secret_type = roastedduck_ast::keyword::write_quoted(secret_type, '"');
    match EXTENSION_SECRET_PROVIDERS.iter().find(|(name, _)| *name == key) {
        Some((_, extension)) => Error::invalid_input(install_hint(
            &format!(
                "{} {provider} for type {secret_type} does not exist, but it exists in the {extension} extension.",
                if was_default {
                    "Default secret provider"
                } else {
                    "Secret provider"
                }
            ),
            extension,
        )),
        None => Error::invalid_input(format!(
            "Secret provider {provider} not found for type {secret_type}"
        )),
    }
}

impl SecretManager {
    fn create_refreshed_secret(&self, input: &CreateSecretInput, transaction: &Transaction) -> Result<()> {
        // Refresh calls the provider directly, without SQL's named-parameter
        // casts. A VARCHAR from REFRESH_INFO is not a BOOLEAN provider value.
        for (name, value) in &input.options {
            let lower = name.to_ascii_lowercase();
            if [
                b"use_ssl".as_slice(),
                b"verify_ssl",
                b"url_compatibility_mode",
                b"requester_pays",
            ]
            .contains(&lower.as_bytes())
                && value.logical_type() != &LogicalType::BOOLEAN
            {
                return Err(Error::new_bytes(
                    ErrorKind::InvalidInput,
                    byte_format!(
                        "Invalid type past to secret option: '{lower}', found '{}', expected: 'BOOLEAN'",
                        value.logical_type().to_string()
                    ),
                ));
            }
        }
        self.create_secret(input, transaction)
    }
    pub fn register_s3_types(&self) {
        self.lock().httpfs_registered = true;
    }

    pub fn register_aws_provider(&self) {
        self.lock().aws_registered = true;
    }

    pub fn register_azure_type(&self) {
        self.lock().azure_registered = true;
    }

    pub fn register_postgres_type(&self) {
        self.lock().postgres_registered = true;
    }

    pub fn register_quack_type(&self) {
        self.lock().quack_registered = true;
    }

    pub(crate) fn register_postgres_storage(
        &self,
        storage: Arc<crate::postgres::secret_storage::PostgresSecretStorage>,
    ) {
        self.lock()
            .remote
            .entry(storage.name.to_ascii_lowercase())
            .or_insert(storage);
    }
    pub fn secret_types(&self) -> Vec<SecretType> {
        let mut types = SECRET_TYPES.to_vec();
        if self.lock().postgres_registered {
            types.extend([
                SecretType {
                    name: "postgres",
                    default_provider: "config",
                    extension: "postgres_scanner",
                },
                SecretType {
                    name: "rds",
                    default_provider: "credential_chain",
                    extension: "postgres_scanner",
                },
            ]);
        }
        if self.lock().quack_registered {
            types.push(SecretType {
                name: crate::quack::secret::TYPE,
                default_provider: crate::quack::secret::PROVIDER,
                extension: crate::quack::EXTENSION_NAME,
            });
        }
        if self.lock().azure_registered {
            types.push(SecretType {
                name: "azure",
                default_provider: "config",
                extension: "azure",
            });
        }
        if self.lock().httpfs_registered {
            types.extend(["s3", "aws", "r2", "gcs", "huggingface"].map(|name| SecretType {
                name,
                default_provider: "config",
                extension: "httpfs",
            }));
        }
        types
    }

    fn lock(&self) -> MutexGuard<'_, ManagerState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Retrieve the exact replacement, without enumerating unrelated secrets.
    fn secret_in_storage(
        &self,
        name: &[u8],
        storage: &str,
        transaction: &Transaction,
    ) -> Result<Option<KeyValueSecret>> {
        let mut state = self.lock();
        if let Some(remote) = state.remote.get(&storage.to_ascii_lowercase()).cloned() {
            drop(state);
            return remote
                .get(
                    std::str::from_utf8(name)
                        .map_err(|_| Error::invalid_input("Invalid Postgres secret name"))?,
                    Some(transaction),
                )
                .map(|entry| entry.map(|entry| entry.secret));
        }
        let key = ByteString::from(name.to_ascii_lowercase());
        match storage {
            TEMPORARY_STORAGE => Ok(state.temporary.get(&key, Some(transaction))),
            CONNECTION_STORAGE => {
                Ok(connection_catalog().and_then(|catalog| catalog.get(&key, Some(transaction))))
            }
            LOCAL_FILE_STORAGE => match state.local_file.as_mut() {
                Some(local) => local.catalog_get(&key, Some(transaction)),
                None => Ok(None),
            },
            _ => Ok(None),
        }
    }

    pub(crate) fn get_secret_by_name(
        &self,
        name: &str,
        storage: Option<&str>,
        transaction: &Transaction,
    ) -> Result<Option<SecretEntry>> {
        let mut state = self.lock();
        Self::initialize(&mut state)?;
        let key = ByteString::from(name.to_ascii_lowercase());
        let mut result = Vec::new();
        if storage.is_none_or(|s| s.eq_ignore_ascii_case(CONNECTION_STORAGE))
            && let Some(catalog) = connection_catalog()
            && let Some(secret) = catalog.get(&key, Some(transaction))
        {
            result.push(SecretEntry {
                secret,
                persistent: false,
                storage: CONNECTION_STORAGE.into(),
            });
        }
        if storage.is_none_or(|s| s.eq_ignore_ascii_case(TEMPORARY_STORAGE))
            && let Some(secret) = state.temporary.get(&key, Some(transaction))
        {
            result.push(SecretEntry {
                secret,
                persistent: false,
                storage: TEMPORARY_STORAGE.into(),
            });
        }
        if storage.is_none_or(|s| s.eq_ignore_ascii_case(LOCAL_FILE_STORAGE))
            && let Some(local) = state.local_file.as_mut()
            && let Some(secret) = local.catalog_get(&key, Some(transaction))?
        {
            result.push(SecretEntry {
                secret,
                persistent: true,
                storage: LOCAL_FILE_STORAGE.into(),
            });
        }
        let remotes = state
            .remote
            .values()
            .filter(|s| storage.is_none_or(|name| name.eq_ignore_ascii_case(&s.name)))
            .cloned()
            .collect::<Vec<_>>();
        let known = storage.is_none_or(|s| {
            s.eq_ignore_ascii_case(TEMPORARY_STORAGE)
                || s.eq_ignore_ascii_case(CONNECTION_STORAGE)
                || s.eq_ignore_ascii_case(LOCAL_FILE_STORAGE) && state.local_file.is_some()
                || state.remote.contains_key(&s.to_ascii_lowercase())
        });
        drop(state);
        if !known {
            return Err(Error::invalid_input(format!(
                "Unknown secret storage found: \"{}\"",
                storage.unwrap_or_default()
            )));
        }
        for remote in remotes {
            if let Some(secret) = remote.get(name, Some(transaction))? {
                result.push(secret);
            }
        }
        if result.len() > 1 {
            return Err(Error::new(
                ErrorKind::InvalidConfiguration,
                format!(
                    "Ambiguity detected for secret name '{name}', secret occurs in multiple storage backends."
                ),
            ));
        }
        Ok(result.pop())
    }

    /// The directory persistent secrets are stored in (`SecretDirectorySetting::GetSetting`).
    pub fn secret_directory(&self) -> String {
        self.lock().config.secret_path.clone()
    }

    /// `SET secret_directory` / `allow_persistent_secrets` / `default_secret_storage`
    /// (and their `RESET`, with `value` `None`).
    pub fn set_option(&self, name: &str, value: Option<&Value>) -> Result<()> {
        let mut state = self.lock();
        let lower = name.to_lowercase();
        if lower != "default_secret_storage" && state.initialized {
            return Err(Error::invalid_input(
                "Changing Secret Manager settings after the secret manager is used is not allowed!",
            ));
        }
        match lower.as_str() {
            "secret_directory" => {
                state.config.secret_path = match value {
                    Some(value) => value.to_varchar()?,
                    None => state.config.default_secret_path.clone(),
                };
            }
            "allow_persistent_secrets" => {
                state.config.allow_persistent_secrets = match value {
                    Some(value) => value
                        .default_cast_as(&LogicalType::BOOLEAN)?
                        .as_bool()
                        .unwrap_or(true),
                    None => true,
                };
            }
            "default_secret_storage" => {
                state.config.default_storage = match value {
                    Some(value) => value.to_varchar()?,
                    None => LOCAL_FILE_STORAGE.to_owned(),
                };
            }
            _ => {}
        }
        Ok(())
    }

    /// `SecretManager::InitializeSecrets`: the storages, on first use. Reading the
    /// persistent secret directory needs file system access.
    fn initialize(state: &mut ManagerState) -> Result<()> {
        if state.initialized {
            return Ok(());
        }
        // Publish initialized storage only after the directory check.
        // A failed attempt must be retryable with the same permissions.
        if state.config.allow_persistent_secrets {
            let path = expand_home(&state.config.secret_path);
            state.local_file = Some(match verify_can_access_directory(&path) {
                Ok(()) => LocalFileStorage::new(&path),
                Err(_) if verify_file_system_enabled(path.as_bytes()).is_err() => {
                    LocalFileStorage::without_files(&path)
                }
                Err(error) => return Err(error),
            });
        }
        state.initialized = true;
        Ok(())
    }

    /// `SecretManager::BindCreateSecret` and `CreateSecret`: runs the secret function of
    /// the type and provider, then stores the secret.
    pub fn create_secret(&self, input: &CreateSecretInput, transaction: &Transaction) -> Result<()> {
        let mut state = self.lock();
        Self::initialize(&mut state)?;
        // Without a provider the type must exist (its default provider is used);
        // otherwise the type's provider must.
        let was_default = input.provider.is_empty();
        if state.postgres_registered && input.secret_type == "postgres" {
            let secret = postgres::create(input)?;
            return Self::register_created(state, secret, input, transaction);
        }
        if state.postgres_registered
            && input.secret_type == "rds"
            && (!state.aws_registered || !input.provider.is_empty() && input.provider != "credential_chain")
        {
            return Err(provider_not_found(
                "rds",
                if input.provider.is_empty() {
                    "credential_chain"
                } else {
                    &input.provider
                },
                input.provider.is_empty(),
            ));
        }
        if state.aws_registered
            && (input.provider == "credential_chain"
                || input.secret_type == "rds" && input.provider.is_empty())
            && matches!(input.secret_type.as_str(), "s3" | "aws" | "r2" | "gcs" | "rds")
        {
            if input.secret_type == "rds" && !state.postgres_registered
                || input.secret_type != "rds" && !state.httpfs_registered
            {
                return Err(type_not_found(&input.secret_type));
            }
            // Credential providers perform file/process/network I/O. Unrelated
            // secret readers must not wait on the catalog lock during that I/O.
            drop(state);
            let secret = crate::aws::create_secret(input)?;
            return Self::register_created(self.lock(), secret, input, transaction);
        }
        if state.azure_registered && input.secret_type == "azure" {
            return Self::register_created(state, azure::create(input)?, input, transaction);
        }
        if state.quack_registered && input.secret_type == crate::quack::secret::TYPE {
            let secret = crate::quack::secret::create(input)?;
            return Self::register_created(state, secret, input, transaction);
        }
        if state.httpfs_registered && input.secret_type == "huggingface" {
            return Self::register_created(state, create_huggingface_secret(input)?, input, transaction);
        }
        if state.httpfs_registered && matches!(input.secret_type.as_str(), "s3" | "aws" | "r2" | "gcs") {
            let secret = create_s3_secret(input)?;
            return Self::register_created(state, secret, input, transaction);
        }
        let known_type = SECRET_TYPES
            .iter()
            .any(|secret_type| secret_type.name == input.secret_type);
        if was_default && !known_type {
            return Err(type_not_found(&input.secret_type));
        }
        let provider = if was_default {
            "config".to_owned()
        } else {
            input.provider.clone()
        };
        if !known_type || (provider != "config" && provider != "env") {
            return Err(provider_not_found(&input.secret_type, &provider, was_default));
        }
        let default_string = if was_default { "default " } else { "" };
        let parameters = Parameters::new("http", &provider);
        let mut options = BTreeMap::new();
        for (name, value) in &input.options {
            let native = name.to_ascii_lowercase();
            let lower = std::str::from_utf8(&native).unwrap_or("");
            let Some(ty) = parameters.get(lower) else {
                return Err(Error::binder(byte_format!(
                    "Unknown parameter \"{name}\" for secret type \"{}\" with {default_string}provider \"{provider}\"",
                    input.secret_type
                )));
            };
            let cast = value.default_cast_as(ty).map_err(|error| {
                let message = error.raw_message();
                let message = message.strip_prefix("Failed to cast value: ").unwrap_or(&message);
                Error::binder(format!(
                    "Failed to cast option \"{lower}\" to type '{ty}': '{message}'"
                ))
            })?;
            options.insert(lower.to_owned(), cast);
        }
        // `CreateHTTPSecretFromEnv` / `CreateHTTPSecretFromConfig`.
        let mut map = BTreeMap::new();
        if provider == "env" {
            for key in ["http_proxy", "http_proxy_password", "http_proxy_username"] {
                let found = std::env::var(key).or_else(|_| std::env::var(key.to_uppercase()));
                if let Ok(found) = found {
                    map.insert(key.to_owned(), Value::varchar(found));
                }
            }
        }
        map.extend(options);
        let secret = KeyValueSecret {
            name: input.name.clone(),
            secret_type: input.secret_type.clone(),
            provider,
            scope: input.scope.clone(),
            map,
            redact_keys: ["http_proxy_password", "bearer_token", "extra_http_headers"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        };
        Self::register_created(state, secret, input, transaction)
    }
    fn register_created(
        mut state: MutexGuard<'_, ManagerState>,
        secret: KeyValueSecret,
        input: &CreateSecretInput,
        transaction: &Transaction,
    ) -> Result<()> {
        let storage = if input.storage.is_empty() {
            if input.persist_type == SecretPersistType::Persistent {
                state.config.default_storage.clone()
            } else {
                TEMPORARY_STORAGE.into()
            }
        } else {
            match std::str::from_utf8(input.storage.as_bytes()) {
                Ok(storage) => storage.to_owned(),
                Err(_) => return Self::register(&mut state, secret, input, transaction),
            }
        };
        if let Some(remote) = state.remote.get(&storage.to_ascii_lowercase()).cloned() {
            if input.persist_type == SecretPersistType::Temporary {
                return Err(Error::invalid_input(
                    "Cannot create temporary secrets in a persistent secret storage!",
                ));
            }
            if !state.config.allow_persistent_secrets {
                return Err(Error::invalid_input(
                    "Persistent secrets are currently disabled. To enable them, restart duckdb and run 'SET allow_persistent_secrets=true'",
                ));
            }
            drop(state);
            return remote.store(&secret, input.on_conflict, transaction);
        }
        Self::register(&mut state, secret, input, transaction)
    }

    /// `SecretManager::RegisterSecretInternal` and `CatalogSetSecretStorage::StoreSecret`.
    fn register(
        state: &mut ManagerState,
        secret: KeyValueSecret,
        input: &CreateSecretInput,
        transaction: &Transaction,
    ) -> Result<()> {
        let mut persist_type = input.persist_type;
        if persist_type == SecretPersistType::Default {
            persist_type = if input.storage.is_empty()
                || input.storage == TEMPORARY_STORAGE
                || input.storage == CONNECTION_STORAGE
            {
                SecretPersistType::Temporary
            } else {
                SecretPersistType::Persistent
            };
        }
        let storage = if input.storage.is_empty() {
            if persist_type == SecretPersistType::Persistent {
                ByteString::from(&state.config.default_storage)
            } else {
                ByteString::from(TEMPORARY_STORAGE)
            }
        } else {
            input.storage.clone()
        };
        let persistent_storage = match storage.as_bytes() {
            b"memory" | b"connection" => false,
            b"local_file" if state.local_file.is_some() => true,
            _ => {
                if !state.config.allow_persistent_secrets
                    && (persist_type == SecretPersistType::Persistent || storage == LOCAL_FILE_STORAGE)
                {
                    return Err(Error::invalid_input(
                        "Persistent secrets are disabled. Restart DuckDB and enable persistent secrets through 'SET \
                         allow_persistent_secrets=true'",
                    ));
                }
                return Err(Error::invalid_input(byte_format!(
                    "Secret storage '{storage}' not found!"
                )));
            }
        };
        if persist_type == SecretPersistType::Persistent && !persistent_storage {
            return Err(Error::invalid_input(
                "Cannot create persistent secrets in a temporary secret storage!",
            ));
        }
        if persist_type == SecretPersistType::Temporary && persistent_storage {
            return Err(Error::invalid_input(
                "Cannot create temporary secrets in a persistent secret storage!",
            ));
        }
        let key = secret.name.to_ascii_lowercase();
        let catalog = if persistent_storage {
            let local = state
                .local_file
                .as_mut()
                .ok_or_else(|| Error::internal("Missing validated persistent secret storage"))?;
            local.catalog_get(&key, Some(transaction))?;
            Arc::clone(&local.catalog)
        } else if storage == CONNECTION_STORAGE {
            connection_catalog().ok_or_else(|| {
                Error::invalid_input(
                    "Cannot create a connection-scoped secret without an active client context",
                )
            })?
        } else {
            Arc::clone(&state.temporary)
        };
        let exists = catalog.get(&key, Some(transaction)).is_some();
        if exists {
            match input.on_conflict {
                OnCreateConflict::IgnoreOnConflict => return Ok(()),
                OnCreateConflict::ReplaceOnConflict => {
                    catalog.change(key.clone(), None, transaction, "alter")?;
                }
                _ if storage == CONNECTION_STORAGE => {
                    return Err(Error::invalid_input(byte_format!(
                        "Connection secret with name '{}' already exists",
                        secret.name
                    )));
                }
                _ => {
                    let (kind, storage_string) = if persistent_storage {
                        ("Persistent", byte_format!(" in secret storage '{storage}'"))
                    } else {
                        ("Temporary", ByteString::new())
                    };
                    return Err(Error::invalid_input(byte_format!(
                        "{kind} secret with name {} already exists{storage_string}!",
                        roastedduck_types::identifier::write_quoted_bytes(&secret.name, b'"')
                    )));
                }
            }
        }
        if persistent_storage && let Some(local) = state.local_file.as_mut() {
            local.write(&secret)?;
        }
        catalog.change(key, Some(secret), transaction, "create")?;
        Ok(())
    }

    /// `SecretManager::DropSecretByName`.
    pub fn drop_secret(
        &self,
        name: &[u8],
        if_not_found: OnEntryNotFound,
        persist_type: SecretPersistType,
        storage: impl AsRef<[u8]>,
        transaction: &Transaction,
    ) -> Result<()> {
        let storage = storage.as_ref();
        let mut state = self.lock();
        Self::initialize(&mut state)?;
        let remotes = state.remote.values().cloned().collect::<Vec<_>>();
        if remotes.is_empty() {
            drop(state);
            return self.drop_local_secret(name, if_not_found, persist_type, storage, transaction);
        }
        if !storage.is_empty() {
            let remote = remotes
                .iter()
                .find(|r| r.name.as_bytes().eq_ignore_ascii_case(storage))
                .cloned();
            drop(state);
            return if let Some(remote) = remote {
                remote.drop_secret(
                    std::str::from_utf8(name)
                        .map_err(|_| Error::invalid_input("Invalid Postgres secret name"))?,
                    if_not_found,
                    transaction,
                )
            } else {
                self.drop_local_secret(name, if_not_found, persist_type, storage, transaction)
            };
        }
        let key = ByteString::from(name.to_ascii_lowercase());
        let mut matches = Vec::new();
        if persist_type != SecretPersistType::Persistent
            && state.temporary.get(&key, Some(transaction)).is_some()
        {
            matches.push(TEMPORARY_STORAGE.to_owned());
        }
        if persist_type != SecretPersistType::Temporary
            && let Some(local) = state.local_file.as_mut()
            && local.catalog_get(&key, Some(transaction))?.is_some()
        {
            matches.push(LOCAL_FILE_STORAGE.to_owned());
        }
        if persist_type != SecretPersistType::Persistent
            && connection_catalog().is_some_and(|catalog| catalog.get(&key, Some(transaction)).is_some())
        {
            matches.push(CONNECTION_STORAGE.to_owned());
        }
        drop(state);
        if persist_type != SecretPersistType::Temporary {
            for remote in &remotes {
                if remote
                    .get(
                        std::str::from_utf8(name)
                            .map_err(|_| Error::invalid_input("Invalid Postgres secret name"))?,
                        Some(transaction),
                    )?
                    .is_some()
                {
                    matches.push(remote.name.clone());
                }
            }
        }
        if matches.len() > 1 {
            return Err(Error::invalid_input(byte_format!(
                "Ambiguity found for secret name \"{name}\", secret occurs in multiple storages: [{}] Please specify which secret to drop using: 'DROP <PERSISTENT|TEMPORARY> SECRET [FROM <storage>]'.",
                matches.join(",")
            )));
        }
        if let Some(remote) = matches
            .first()
            .and_then(|name| remotes.iter().find(|r| &r.name == name))
        {
            return remote.drop_secret(
                std::str::from_utf8(name)
                    .map_err(|_| Error::invalid_input("Invalid Postgres secret name"))?,
                if_not_found,
                transaction,
            );
        }
        self.drop_local_secret(
            name,
            if_not_found,
            persist_type,
            matches.first().map_or(storage, |s| s.as_bytes()),
            transaction,
        )
    }

    fn drop_local_secret(
        &self,
        name: &[u8],
        if_not_found: OnEntryNotFound,
        persist_type: SecretPersistType,
        storage: impl AsRef<[u8]>,
        transaction: &Transaction,
    ) -> Result<()> {
        let storage = storage.as_ref();
        let mut state = self.lock();
        Self::initialize(&mut state)?;
        let key = ByteString::from(name.to_ascii_lowercase());
        let in_local = match state.local_file.as_mut() {
            Some(local) => local.catalog_get(&key, Some(transaction))?.is_some(),
            None => false,
        };
        let in_memory = state.temporary.get(&key, Some(transaction)).is_some();
        let connection = connection_catalog();
        let in_connection = connection
            .as_ref()
            .is_some_and(|catalog| catalog.get(&key, Some(transaction)).is_some());
        let mut matches = Vec::new();
        if storage.is_empty() {
            if in_memory && persist_type != SecretPersistType::Persistent {
                matches.push(TEMPORARY_STORAGE);
            }
            if in_local && persist_type != SecretPersistType::Temporary {
                matches.push(LOCAL_FILE_STORAGE);
            }
            if in_connection && persist_type != SecretPersistType::Persistent {
                matches.push(CONNECTION_STORAGE);
            }
        } else {
            match storage.to_ascii_lowercase().as_slice() {
                b"local_file" if state.local_file.is_some() => {
                    if in_local {
                        matches.push(LOCAL_FILE_STORAGE);
                    } else if if_not_found == OnEntryNotFound::ThrowException {
                        return Err(Error::invalid_input(byte_format!(
                            "Failed to remove non-existent persistent secret \"{name}\" in secret storage \
                             '{LOCAL_FILE_STORAGE}'"
                        )));
                    }
                }
                b"connection" => {
                    if in_connection {
                        matches.push(CONNECTION_STORAGE);
                    } else if if_not_found == OnEntryNotFound::ThrowException {
                        return Err(Error::invalid_input(byte_format!(
                            "Connection secret with name '{name}' not found"
                        )));
                    }
                }
                b"memory" => {
                    if in_memory {
                        matches.push(TEMPORARY_STORAGE);
                    } else if if_not_found == OnEntryNotFound::ThrowException {
                        return Err(Error::invalid_input(byte_format!(
                            "Failed to remove non-existent temporary secret \"{name}\""
                        )));
                    }
                }
                _ => {
                    return Err(Error::invalid_input(byte_format!(
                        "Unknown storage type found for drop secret: \"{storage}\""
                    )));
                }
            }
        }
        if matches.len() > 1 {
            return Err(Error::invalid_input(byte_format!(
                "Ambiguity found for secret name \"{name}\", secret occurs in multiple storages: [{}] Please specify \
                 which secret to drop using: 'DROP <PERSISTENT|TEMPORARY> SECRET [FROM <storage>]'.",
                matches.join(",")
            )));
        }
        match matches.first() {
            None if storage.is_empty() && if_not_found == OnEntryNotFound::ThrowException => {
                Err(Error::invalid_input(byte_format!(
                    "Failed to remove non-existent secret with name \"{name}\""
                )))
            }
            None => Ok(()),
            Some(&CONNECTION_STORAGE) => connection
                .ok_or_else(|| Error::internal("Missing connection secret catalog"))?
                .change(key, None, transaction, "alter"),
            Some(&TEMPORARY_STORAGE) => state.temporary.change(key, None, transaction, "alter"),
            Some(_) => match state.local_file.as_mut() {
                Some(local) => {
                    local.catalog.change(key.clone(), None, transaction, "alter")?;
                    local.remove(&key)
                }
                None => Ok(()),
            },
        }
    }

    /// `SecretManager::AllSecrets`: local catalogs followed by registered storages.
    pub fn all_secrets_in(&self, transaction: Option<&Transaction>) -> Result<Vec<SecretEntry>> {
        let mut result = self.local_secrets_in(transaction)?;
        let remotes = self.lock().remote.values().cloned().collect::<Vec<_>>();
        for remote in remotes {
            result.extend(remote.all(transaction)?);
        }
        Ok(result)
    }
    fn local_secrets_in(&self, transaction: Option<&Transaction>) -> Result<Vec<SecretEntry>> {
        let mut state = self.lock();
        Self::initialize(&mut state)?;
        // Each storage lists its secrets by upper-cased name, like a catalog set.
        let by_name = |secrets: &mut Vec<KeyValueSecret>| {
            secrets.sort_by_cached_key(|secret| secret.name.as_bytes().to_ascii_uppercase());
        };
        let mut result = Vec::new();
        if let Some(local) = state.local_file.as_mut() {
            for secret in local.all()? {
                if !local.catalog.has_chain(&secret.name.to_ascii_lowercase()) {
                    local.catalog.seed(secret);
                }
            }
            let mut secrets = local.catalog.all(transaction);
            by_name(&mut secrets);
            result.extend(secrets.into_iter().map(|secret| SecretEntry {
                secret,
                persistent: true,
                storage: LOCAL_FILE_STORAGE.to_owned(),
            }));
        }
        let mut secrets = state.temporary.all(transaction);
        by_name(&mut secrets);
        result.extend(secrets.into_iter().map(|secret| SecretEntry {
            secret,
            persistent: false,
            storage: TEMPORARY_STORAGE.to_owned(),
        }));
        if let Some(connection) = connection_catalog() {
            let mut secrets = connection.all(transaction);
            by_name(&mut secrets);
            result.extend(secrets.into_iter().map(|secret| SecretEntry {
                secret,
                persistent: false,
                storage: CONNECTION_STORAGE.to_owned(),
            }));
        }
        Ok(result)
    }

    /// `SecretManager::LookupSecret`: the secret of `secret_type` whose scope matches
    /// `path` best (`SecretStorage::SelectBestMatch`).
    pub fn lookup_secret(&self, path: &str, secret_type: &str) -> Result<Option<SecretEntry>> {
        let mut best: Option<(i64, SecretEntry)> = None;
        let transaction = roastedduck_function::file_system::opener()
            .and_then(|c| c.active_transaction())
            .and_then(|t| t.downcast::<Transaction>().ok());
        let mut entries = self.local_secrets_in(transaction.as_deref())?;
        let remotes = self.lock().remote.values().cloned().collect::<Vec<_>>();
        for remote in remotes {
            entries.extend(remote.for_type(secret_type, transaction.as_deref())?);
        }
        for entry in entries {
            if !entry.secret.secret_type.eq_ignore_ascii_case(secret_type) {
                continue;
            }
            let Some(score) = entry.secret.match_score(path) else {
                continue;
            };
            let offset = self
                .lock()
                .remote
                .get(&entry.storage.to_ascii_lowercase())
                .map_or(
                    if entry.storage == CONNECTION_STORAGE {
                        5
                    } else if entry.persistent {
                        20
                    } else {
                        10
                    },
                    |r| r.offset,
                );
            let score = 100 * score - offset;
            let better = match &best {
                None => true,
                Some((best_score, best_entry)) => {
                    score > *best_score
                        || (score == *best_score && entry.secret.name < best_entry.secret.name)
                }
            };
            if better {
                best = Some((score, entry));
            }
        }
        Ok(best.map(|(_, entry)| entry))
    }
}

/// `FileSystem::ExpandPath`: a leading `~` is the home directory.
fn expand_home(path: &str) -> String {
    match path.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", std::env::var("HOME").unwrap_or_default()),
        None => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secret(scope: &[&str]) -> KeyValueSecret {
        KeyValueSecret {
            name: "s".into(),
            secret_type: "http".to_owned(),
            provider: "config".to_owned(),
            scope: scope.iter().map(|prefix| (*prefix).to_owned()).collect(),
            map: [
                ("bearer_token".to_owned(), Value::varchar("t")),
                ("verify_ssl".to_owned(), Value::boolean(true)),
            ]
            .into_iter()
            .collect(),
            redact_keys: ["bearer_token".to_owned()].into_iter().collect(),
        }
    }

    #[test]
    fn filenames_round_trip_arbitrary_bytes_without_separators() {
        let bytes: Vec<_> = (0_u8..=255).collect();
        let stem = secret_file_stem(&bytes);
        assert!(!stem.iter().any(|c| matches!(c, b'/' | b'\\' | 0 | b':')));
        assert_eq!(secret_name_from_stem(&stem).as_bytes(), bytes);
        assert_eq!(secret_file_stem(b"..\\a/b.c:%2F"), "%2E.%5Ca%2Fb.c%3A%252F");
    }

    #[test]
    fn legacy_filename_collision_and_failed_replacement_preserve_previous_file() {
        use std::io::Write as _;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let directory = std::env::temp_dir().join(format!("secret-files-{}-{nonce}", std::process::id()));
        std::fs::create_dir(&directory).unwrap();
        let path = directory.join("lit%2Fname.duckdb_secret");
        let temp = directory.join("staging");
        let mut legacy = secret(&[]);
        legacy.name = "lit%2Fname".into();
        let bytes = BinarySerializer::serialize(&legacy, SerializationOptions::default()).unwrap();
        replace_private_file(&temp, &path, |file| file.write_all(&bytes)).unwrap();

        let mut storage = LocalFileStorage::new(directory.to_str().unwrap());
        let mut collision = secret(&[]);
        collision.name = "lit/name".into();
        assert_eq!(storage.write(&collision).unwrap_err().kind(), ErrorKind::Io);
        assert!(storage.get(b"lit/name").unwrap().is_none());
        assert_eq!(storage.get(b"LIT%2FNAME").unwrap().unwrap().name, legacy.name);
        let failed = replace_private_file(&temp, &path, |file| {
            file.write_all(b"incomplete")?;
            Err(std::io::Error::other("injected write error"))
        });
        assert!(failed.is_err());
        assert!(!temp.exists());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        legacy.scope = vec!["https://example.invalid".to_owned()];
        storage.write(&legacy).unwrap();
        let mut reopened = LocalFileStorage::new(directory.to_str().unwrap());
        assert_eq!(reopened.get(b"lit%2Fname").unwrap().unwrap().scope, legacy.scope);
        reopened.remove(b"LIT%2FNAME").unwrap();
        std::fs::remove_dir(directory).unwrap();
    }

    #[test]
    fn display_string_redacts_like_duckdb() {
        assert_eq!(
            secret(&["a", "b"]).to_display_string(true).unwrap(),
            "name=s;type=http;provider=config;serializable=true;scope=a,b;bearer_token=redacted;verify_ssl=true"
        );
        assert!(
            secret(&[])
                .to_display_string(false)
                .unwrap()
                .windows(b"scope;bearer_token=t;".len())
                .any(|part| part == b"scope;bearer_token=t;")
        );
    }

    #[test]
    fn longest_scope_prefix_wins() {
        let scoped = secret(&["s3://a", "s3://a/b"]);
        assert_eq!(scoped.match_score("s3://a/b/c"), Some(8));
        assert_eq!(scoped.match_score("s3://x"), None);
        assert_eq!(secret(&[]).match_score("anything"), Some(0));
    }

    #[test]
    fn secrets_round_trip_through_the_binary_format() {
        let original = secret(&["https://x"]);
        let bytes = BinarySerializer::serialize(&original, SerializationOptions::default()).unwrap();
        let read: KeyValueSecret = BinaryDeserializer::deserialize(&bytes).unwrap();
        assert_eq!(read.to_display_string(false), original.to_display_string(false));
    }
}
