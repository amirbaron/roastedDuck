//! Which secret a function signs its calls with.

use roastedduck_aws::Credentials;
use roastedduck_common::{Error, Result};
use roastedduck_planner::ClientContext;
use roastedduck_types::Value;

use super::{DefaultSecrets, secret::configuration_error};
use crate::secrets::{KeyValueSecret, SecretManager};

/// The types of secrets that hold an identity of AWS, the preferred one first.
const TYPES: [&str; 2] = ["aws", "s3"];

/// The regions that are open to every account (`GetDefaultAwsRegions`).
pub(super) const DEFAULT_REGIONS: [&str; 17] = [
    "us-east-1",
    "us-east-2",
    "us-west-1",
    "us-west-2",
    "ca-central-1",
    "sa-east-1",
    "eu-west-1",
    "eu-west-2",
    "eu-west-3",
    "eu-central-1",
    "eu-north-1",
    "ap-south-1",
    "ap-northeast-1",
    "ap-northeast-2",
    "ap-northeast-3",
    "ap-southeast-1",
    "ap-southeast-2",
];

/// The secret of that name, or else the only one there is, or else what the default credential
/// chain finds (`FindAwsSecret`).
pub(super) fn find(context: &ClientContext, name: &str) -> Result<KeyValueSecret> {
    let instance = super::client::instance(context)?;
    let secrets = &instance.secrets;
    if !name.is_empty() {
        let entry = secrets
            .get_secret_by_name(name, None, &context.transaction)?
            .ok_or_else(|| Error::binder(format!("Secret with name \"{name}\" not found")))?;
        if entry.storage == DefaultSecrets::STORAGE {
            return default_secret(secrets)?.ok_or_else(|| {
                Error::binder("No AWS credentials found: the default credential chain found none")
            });
        }
        let secret = entry.secret;
        if !TYPES.contains(&secret.secret_type.as_str()) {
            return Err(Error::binder(format!(
                "Secret \"{name}\" is of type \"{}\", but an AWS identity is required; pass a secret of type \"aws\" or \"s3\"",
                secret.secret_type
            )));
        }
        return Ok(secret);
    }
    let mut own = secrets.all_secrets_in(Some(&context.transaction))?;
    own.retain(|entry| entry.storage != DefaultSecrets::STORAGE);
    for wanted in TYPES {
        let mut matching = own.iter().filter(|entry| entry.secret.secret_type == wanted);
        if let Some(entry) = matching.next() {
            return match matching.count() {
                0 => Ok(entry.secret.clone()),
                others => Err(Error::binder(format!(
                    "Found {} secrets of type \"{wanted}\"; name the one to use with a SECRET option",
                    others + 1
                ))),
            };
        }
    }
    default_secret(secrets)?.ok_or_else(|| {
        Error::binder(
            "No AWS credentials found. Create a secret holding them, e.g. CREATE SECRET (TYPE aws, PROVIDER credential_chain, REGION '<region>')",
        )
    })
}

/// What the default credential chain finds, if it finds anything.
fn default_secret(secrets: &SecretManager) -> Result<Option<KeyValueSecret>> {
    let secret = secrets.default_aws_secret()?;
    Ok(secret.filter(|secret| secret.map.contains_key("key_id")))
}

/// A field of a secret, empty if it is not set.
pub(super) fn field(secret: &KeyValueSecret, name: &str) -> Result<String> {
    let value = secret.map.get(name).filter(|value| !value.is_null());
    value.map_or_else(|| Ok(String::new()), Value::to_varchar)
}

/// The credentials in a secret (`CredentialsProviderFromSecret`).
pub(super) fn credentials(secret: &KeyValueSecret, service: &str) -> Result<Credentials> {
    let access_key = field(secret, "key_id")?;
    let secret_key = field(secret, "secret")?;
    if access_key.is_empty() || secret_key.is_empty() {
        return Err(configuration_error(format!(
            "Secret \"{}\" holds no AWS credentials (no 'key_id'/'secret'), so it cannot be used to reach {service}",
            String::from_utf8_lossy(secret.name.as_bytes())
        )));
    }
    Ok(Credentials {
        access_key,
        secret_key,
        session_token: Some(field(secret, "session_token")?).filter(|token| !token.is_empty()),
        expires_at: None,
    })
}
