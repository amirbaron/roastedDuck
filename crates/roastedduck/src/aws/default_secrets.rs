//! The secrets that stand for whatever the default credential chain finds
//! (`AwsDefaultSecretStorage`). They are used when no other secret matches.
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use roastedduck_ast::{OnCreateConflict, SecretPersistType};
use roastedduck_common::{Error, Result};
use roastedduck_function::logging::LogLevel;
use roastedduck_planner::operator::CreateSecretInput;
use roastedduck_types::Value;

use super::{DEFAULT_CREDENTIALS_SETTING, log, setting, without_credentials};
use crate::secrets::{KeyValueSecret, SecretEntry};

const AWS_SECRET: &str = "__aws_default";
const S3_SECRET: &str = "__aws_default_s3";

/// Credentials that expire this soon are looked up again.
const EXPIRY_MARGIN: Duration = Duration::from_mins(1);

/// The two secrets are views of one identity: they are resolved, refreshed and dropped together.
#[derive(Debug)]
pub(crate) struct DefaultSecrets(Mutex<State>);

#[derive(Debug)]
struct State {
    resolved: bool,
    dropped: bool,
    aws: KeyValueSecret,
    s3: KeyValueSecret,
}

impl Default for DefaultSecrets {
    fn default() -> Self {
        Self(Mutex::new(State {
            resolved: false,
            dropped: false,
            aws: without_credentials("aws", "lazy", AWS_SECRET.into(), &[]),
            s3: without_credentials("s3", "lazy", S3_SECRET.into(), &[]),
        }))
    }
}

/// Whether the settings let the chain run, which reads files and the environment.
fn enabled() -> bool {
    setting(DEFAULT_CREDENTIALS_SETTING).and_then(|value| value.as_bool()) != Some(false)
        && roastedduck_function::file_system::external_access_enabled()
}

/// Whether the settings of httpfs say how to reach S3; a secret would hide them.
fn s3_is_configured() -> bool {
    [
        "s3_access_key_id",
        "s3_secret_access_key",
        "s3_session_token",
        "s3_endpoint",
    ]
    .into_iter()
    .any(|name| setting(name).is_some_and(|value| value.to_varchar().is_ok_and(|text| !text.is_empty())))
}

fn entry(secret: &KeyValueSecret) -> SecretEntry {
    SecretEntry {
        secret: secret.clone(),
        persistent: false,
        storage: DefaultSecrets::STORAGE.to_owned(),
    }
}

impl DefaultSecrets {
    pub const STORAGE: &str = "aws_default";

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn all(&self) -> Vec<SecretEntry> {
        let state = self.lock();
        if state.dropped {
            return Vec::new();
        }
        vec![entry(&state.aws), entry(&state.s3)]
    }

    pub fn get(&self, name: &[u8]) -> Option<SecretEntry> {
        let state = self.lock();
        [&state.aws, &state.s3]
            .into_iter()
            .find(|secret| !state.dropped && secret.name.eq_ignore_ascii_case(name))
            .map(entry)
    }

    /// The secret for a request, if the settings allow one. Runs the credential chain the first
    /// time, and again when the credentials expire.
    pub fn lookup(&self, secret_type: &str) -> Result<Option<SecretEntry>> {
        if roastedduck_function::file_system::opener().is_none()
            || !matches!(secret_type, "s3" | "aws")
            || !enabled()
            || secret_type == "s3" && s3_is_configured()
        {
            return Ok(None);
        }
        let mut state = self.lock();
        if state.dropped {
            return Ok(None);
        }
        if !state.resolved {
            state.resolve()?;
        } else if state.expired() {
            log(LogLevel::Debug, || {
                "aws.DefaultCredentials: the default credentials expired, resolving the chain again".into()
            })?;
            state.resolve()?;
        }
        Ok(Some(entry(if secret_type == "s3" {
            &state.s3
        } else {
            &state.aws
        })))
    }

    /// Takes the refreshed S3 secret. Users cannot create secrets here.
    pub fn store(&self, secret: KeyValueSecret, on_conflict: OnCreateConflict) -> Result<()> {
        if !secret.name.eq_ignore_ascii_case(S3_SECRET.as_bytes())
            || on_conflict != OnCreateConflict::ReplaceOnConflict
        {
            return Err(Error::invalid_input(format!(
                "Secrets cannot be created in the '{}' secret storage",
                Self::STORAGE
            )));
        }
        let mut state = self.lock();
        state.resolved = true;
        state.dropped = false;
        state.set(secret);
        Ok(())
    }

    /// Drops both secrets for as long as the database is open.
    pub fn drop_all(&self) {
        self.lock().dropped = true;
    }
}

impl State {
    fn set(&mut self, mut s3: KeyValueSecret) {
        // The settings keep deciding on these.
        s3.map.remove("endpoint");
        s3.map.remove("url_style");
        let mut aws = without_credentials("aws", &s3.provider, AWS_SECRET.into(), &[]);
        aws.redact_keys.clone_from(&s3.redact_keys);
        aws.map.clone_from(&s3.map);
        aws.map.remove("refresh_info");
        self.aws = aws;
        self.s3 = s3;
    }

    fn expired(&self) -> bool {
        let Some(expiry) = self.s3.map.get("expiration_epoch_ms").and_then(Value::as_i64) else {
            return false;
        };
        let soon = SystemTime::now() + EXPIRY_MARGIN;
        soon.duration_since(SystemTime::UNIX_EPOCH)
            .is_ok_and(|soon| i128::from(expiry) <= i128::try_from(soon.as_millis()).unwrap_or(i128::MAX))
    }

    fn resolve(&mut self) -> Result<()> {
        let input = CreateSecretInput {
            secret_type: "s3".into(),
            provider: "credential_chain".into(),
            name: S3_SECRET.into(),
            storage: DefaultSecrets::STORAGE.into(),
            scope: Vec::new(),
            options: vec![
                ("validation".into(), Value::varchar("none")),
                ("refresh".into(), Value::varchar("auto")),
            ],
            on_conflict: OnCreateConflict::ReplaceOnConflict,
            persist_type: SecretPersistType::Temporary,
        };
        let secret = match super::create_secret(&input) {
            Ok(secret) if secret.map.contains_key("key_id") => Some(secret),
            Ok(_) => {
                log(LogLevel::Debug, || {
                    "aws.DefaultCredentials: the default credential chain found no credentials".into()
                })?;
                None
            }
            // An interrupted statement says nothing about the credentials.
            Err(error) if error.kind() == roastedduck_common::ErrorKind::Interrupt => return Err(error),
            Err(error) => {
                log(LogLevel::Debug, || {
                    format!(
                        "aws.DefaultCredentials: resolving the default credential chain failed: {}",
                        error.raw_message()
                    )
                })?;
                None
            }
        };
        self.resolved = true;
        self.set(secret.unwrap_or_else(|| without_credentials("s3", "none", S3_SECRET.into(), &[])));
        Ok(())
    }
}
