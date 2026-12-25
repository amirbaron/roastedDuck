//! Hugging Face secrets (`CreateBearerTokenFunctions`).
use std::io::BufRead as _;
use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result, os_error_text};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::file_system::{local_reader_path, verify_can_access_file};
use roastedduck_planner::operator::CreateSecretInput;
use roastedduck_types::Value;

use super::{KeyValueSecret, Parameters, SecretManager, provider_not_found, unknown_parameter};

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

pub(super) fn create(input: &CreateSecretInput) -> Result<KeyValueSecret> {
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
            return Err(unknown_parameter(
                name,
                "huggingface",
                provider,
                input.provider.is_empty(),
            ));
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
        token = token_of_environment()?;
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

/// The token where the tools of Hugging Face look for it.
fn token_of_environment() -> Result<String> {
    if let Ok(token) = std::env::var("HF_TOKEN") {
        return Ok(token);
    }
    let (path, source) = if let Ok(path) = std::env::var("HF_TOKEN_PATH") {
        (path, " fetched from HF_TOKEN_PATH env variable")
    } else if let Ok(home) = std::env::var("HF_HOME") {
        let path = std::path::Path::new(&home).join("token");
        (
            path.to_string_lossy().into_owned(),
            " constructed using the HF_HOME variable: '$HF_HOME/token'",
        )
    } else {
        return Ok(read_token("~/.cache/huggingface/token").unwrap_or_default());
    };
    read_token(&path).map_err(|error| {
        Error::new(
            ErrorKind::Io,
            format!(
                "Failed to read token path '{path}'{source}. (error: {})",
                error.raw_message()
            ),
        )
    })
}

/// The first line of the file, if the settings allow to read it.
fn read_token(path: &str) -> Result<String> {
    verify_can_access_file(path)?;
    let local = local_reader_path(path.as_bytes())?;
    let failed = |action: &str, error: &std::io::Error| {
        let text = format!("{action} \"{}\": {}", local.display(), os_error_text(error));
        Error::new(ErrorKind::Io, text)
    };
    let file = std::fs::File::open(&local).map_err(|error| failed("Cannot open file", &error))?;
    let mut line = Vec::new();
    std::io::BufReader::new(file)
        .read_until(b'\n', &mut line)
        .map_err(|error| failed("Could not read from file", &error))?;
    line.retain(|byte| !matches!(byte, b'\n' | b'\r'));
    String::from_utf8(line).map_err(|error| Error::new(ErrorKind::Io, error.to_string()))
}
