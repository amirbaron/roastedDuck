//! `CREATE SECRET` with the providers `credential_chain` and `none`.
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::{Duration, SystemTime};

use roastedduck_aws::{Request, ResolveError};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_function::logging::LogLevel;
use roastedduck_planner::operator::CreateSecretInput;
use roastedduck_types::Value;

use super::{log, setting};
use crate::secrets::{KeyValueSecret, cast_options, default_scope};

const PROVIDER: &str = "credential_chain";

/// What the providers of the chain that make new access keys are called in error messages.
const GENERATING_CHAINS: [&str; 6] = ["sts", "sso", "instance", "container", "process", "web_identity"];

/// The options that replace what the chain found.
const OVERRIDES: [&str; 11] = [
    "key_id",
    "secret",
    "region",
    "endpoint",
    "session_token",
    "url_style",
    "use_ssl",
    // DuckDB looks for this name, but `CREATE SECRET` only takes `url_compatibility_mode`.
    "s3_url_compatibility_mode",
    "http_proxy",
    "http_proxy_username",
    "http_proxy_password",
];

/// What DuckDB stores as the expiry of credentials that do not expire: the largest time of the
/// C++ clock, in milliseconds.
const NEVER: i64 = 9_223_372_036_854_775;
/// How long the credentials of an assumed role are valid.
const ROLE_DURATION: Duration = Duration::from_mins(15);

struct Options(Vec<(String, Value)>);

impl Options {
    fn get(&self, name: &str) -> Option<&Value> {
        self.0.iter().find(|(key, _)| key == name).map(|(_, value)| value)
    }

    /// The option as text; empty without it.
    fn text(&self, name: &str) -> Result<String> {
        self.get(name)
            .map_or_else(|| Ok(String::new()), Value::to_varchar)
    }
}

pub(super) fn configuration_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidConfiguration, message.into())
}

fn resolve_error(error: ResolveError) -> Error {
    match error {
        ResolveError::Interrupted => Error::new(ErrorKind::Interrupt, "Interrupted!"),
        ResolveError::InvalidInput(message) => Error::invalid_input(message),
        ResolveError::Configuration(message) => configuration_error(message),
        ResolveError::Runtime(message) => Error::new(ErrorKind::Io, message),
    }
}

/// A secret with no more than its name and scope, for requests without a signature.
pub(crate) fn without_credentials(
    secret_type: &str,
    provider: &str,
    name: ByteString,
    scope: &[String],
) -> KeyValueSecret {
    KeyValueSecret {
        name,
        secret_type: secret_type.to_owned(),
        provider: provider.to_owned(),
        scope: if scope.is_empty() {
            default_scope(secret_type)
        } else {
            scope.to_vec()
        },
        map: BTreeMap::new(),
        redact_keys: BTreeSet::from(["secret".to_owned(), "session_token".to_owned()]),
    }
}

/// `CreateAWSSecretFromCredentialChain` and `CreateAWSSecretFromNone`.
pub(crate) fn create(input: &CreateSecretInput) -> Result<KeyValueSecret> {
    let provider = if input.provider.is_empty() {
        PROVIDER
    } else {
        &input.provider
    };
    let options = Options(cast_options(input, provider)?);
    let mut secret = without_credentials(&input.secret_type, provider, input.name.clone(), &input.scope);
    if provider == PROVIDER {
        fill(&mut secret, &options)?;
    }
    Ok(secret)
}

/// Puts what the chain finds into `secret`.
fn fill(secret: &mut KeyValueSecret, options: &Options) -> Result<()> {
    if !roastedduck_function::file_system::external_access_enabled() {
        return Err(Error::new(
            ErrorKind::Permission,
            "The credential_chain provider cannot be used when external access is disabled (enable_external_access)",
        ));
    }
    let request = request(options)?;
    let region = region(&options.text("region")?, &request.profile)?;
    if secret.secret_type == "rds" {
        secret.scope.clear();
        return fill_rds(secret, options, &request, &region);
    }
    if region.is_empty() {
        log(LogLevel::Warning, || {
            "Set region explicitly using REGION 'us-east-1' in your CREATE SECRET statement, adding a region to your profile in ~/.aws/config or configure the AWS_REGION or AWS_DEFAULT_REGION environment variables.".into()
        })?;
    }
    let resolution = roastedduck_aws::resolve(&request).map_err(resolve_error)?;
    let chain = resolution.effective_chain.as_str();
    if resolution.credentials.is_none() && request.require_credentials {
        return Err(validation_error(&request, chain));
    }
    let map = &mut secret.map;
    if !region.is_empty() {
        map.insert("region".into(), Value::varchar(region));
    }
    let refresh = options.text("refresh")?;
    if refresh == "auto" || refresh.is_empty() && matches!(chain, "sts" | "web_identity") {
        let fields: Vec<(ByteString, Value)> = options
            .0
            .iter()
            .map(|(name, value)| (name.as_str().into(), value.clone()))
            .collect();
        let fields = roastedduck_function::named_parameters_in_map_order(&fields);
        map.insert(
            "refresh_info".into(),
            Value::struct_value(fields.cloned().collect()),
        );
    }
    let now = SystemTime::now();
    if let Some(credentials) = resolution.credentials
        && credentials.expires_at.is_none_or(|expiry| expiry > now)
    {
        let expiry = if chain == "sts" {
            Some(now + ROLE_DURATION)
        } else {
            credentials.expires_at
        };
        let expiry = expiry.map_or(NEVER, |expiry| {
            expiry
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |time| i64::try_from(time.as_millis()).unwrap_or(NEVER))
        });
        map.insert("key_id".into(), Value::varchar(credentials.access_key));
        map.insert("secret".into(), Value::varchar(credentials.secret_key));
        map.insert(
            "session_token".into(),
            Value::varchar(credentials.session_token.unwrap_or_default()),
        );
        map.insert("expiration_epoch_ms".into(), Value::bigint(expiry));
    }
    for name in OVERRIDES {
        if let Some(value) = options.get(name) {
            map.insert(name.into(), value.clone());
        }
    }
    if options.get("kms_key_id").is_some() {
        map.insert("kms_key_id".into(), Value::varchar(options.text("kms_key_id")?));
    }
    if options.get("sse_c_key").is_some() {
        let key = options.text("sse_c_key")?;
        roastedduck_httpfs::s3::verify_customer_key(&key)?;
        map.insert("sse_c_key".into(), Value::varchar(key));
        // `refresh_info` repeats the key.
        secret
            .redact_keys
            .extend(["sse_c_key".to_owned(), "refresh_info".to_owned()]);
    }
    let is_empty = |map: &BTreeMap<String, Value>, name: &str| {
        map.get(name)
            .map_or_else(|| Ok(String::new()), Value::to_varchar)
            .map(|text| text.is_empty())
    };
    if is_empty(map, "endpoint")? {
        let endpoint = match secret.secret_type.as_str() {
            "s3" => Some("s3.amazonaws.com".to_owned()),
            "gcs" => Some("storage.googleapis.com".to_owned()),
            "r2" if options.get("account_id").is_some() => Some(format!(
                "{}.r2.cloudflarestorage.com",
                options.text("account_id")?
            )),
            _ => None,
        };
        if let Some(endpoint) = endpoint {
            map.insert("endpoint".into(), Value::varchar(endpoint));
        }
    }
    if matches!(secret.secret_type.as_str(), "r2" | "gcs") && is_empty(map, "url_style")? {
        map.insert("url_style".into(), Value::varchar("path"));
    }
    Ok(())
}

/// What the options ask the credential chain for.
fn request(options: &Options) -> Result<Request> {
    let given = options.text("profile")?;
    let profile = if given.is_empty() {
        roastedduck_aws::sdk_profile()
    } else {
        given
    };
    log(LogLevel::Debug, || {
        format!("aws.CredentialChain: using profile '{profile}'")
    })?;
    let chain = options.text("chain")?;
    let assume_role = options.text("assume_role_arn")?;
    if !assume_role.is_empty() && chain.is_empty() {
        return Err(configuration_error(
            "Must pass CHAIN value when passing ASSUME_ROLE_ARN",
        ));
    }
    let validation = options.text("validation")?.to_lowercase();
    if !matches!(validation.as_str(), "" | "exists" | "none") {
        return Err(Error::invalid_input(format!(
            "Unknown AWS validation mode: `{validation}`"
        )));
    }
    if chain.split(';').any(|item| item == "container") {
        log(LogLevel::Debug, || {
            let variable = |name| std::env::var(name).unwrap_or_default();
            format!(
                "aws.CredentialChain: container credentials config: relative_uri='{}', full_uri='{}', auth_token_file='{}', auth_token {}",
                variable("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"),
                variable("AWS_CONTAINER_CREDENTIALS_FULL_URI"),
                variable("AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE"),
                if variable("AWS_CONTAINER_AUTHORIZATION_TOKEN").is_empty() {
                    "unset"
                } else {
                    "set"
                }
            )
        })?;
    }
    Ok(Request {
        profile,
        profile_only: options.get("profile").is_some(),
        chain,
        assume_role,
        external_id: options.text("external_id")?,
        web_identity_token_file: options.text("web_identity_token_file")?,
        session_name: options.text("session_name")?,
        require_credentials: validation != "none",
        interrupted: roastedduck_function::file_system::opener().and_then(|client| client.interrupt_flag()),
    })
}

/// The region of a request (`ResolveAwsRegion`): the given one, or else that of the settings, the
/// environment or the profile.
pub(super) fn region(given: &str, profile: &str) -> Result<String> {
    if !given.is_empty() {
        return Ok(given.to_owned());
    }
    match setting("s3_region").map(|value| value.to_varchar()).transpose()? {
        Some(region) if !region.is_empty() => Ok(region),
        _ => Ok(roastedduck_aws::default_region(profile)),
    }
}

fn validation_error(request: &Request, chain: &str) -> Error {
    let verb = if GENERATING_CHAINS.contains(&chain) || !request.assume_role.is_empty() {
        "generate"
    } else {
        "create"
    };
    let mut message = format!("Secret Validation Failure: during `{verb}` using the following:\n");
    for (label, value) in [
        ("Profile", request.profile.as_str()),
        ("Credential Chain", chain),
        ("Role-arn", &request.assume_role),
        ("External-id", &request.external_id),
        ("Web Identity Token File", &request.web_identity_token_file),
        ("Session Name", &request.session_name),
    ] {
        if !value.is_empty() {
            let _ = writeln!(message, "{label}: '{value}'");
        }
    }
    configuration_error(message)
}

/// The secrets of type `rds` (`CreateRDSSecretWithProvider`). `ATTACH` of the Postgres extension
/// takes one as a template: it makes a copy with `RDS_TEMPLATE_SECRET_NAME`, which has the password
/// for one login.
fn fill_rds(secret: &mut KeyValueSecret, options: &Options, request: &Request, region: &str) -> Result<()> {
    if request.chain.is_empty() {
        return Err(configuration_error(
            "Invalid RDS secret parameters, 'CHAIN' option must be specified",
        ));
    }
    roastedduck_aws::check(request).map_err(resolve_error)?;
    let [user, host, port] = ["rds_user", "rds_host", "rds_port"].map(|name| options.text(name));
    let (user, host, port) = (user?, host?, port?);
    if user.is_empty() || host.is_empty() || port.is_empty() || region.is_empty() {
        return Err(Error::invalid_input(
            "Invalid RDS secret parameters, 'RDS_USER', 'RDS_HOST', 'RDS_PORT' and 'REGION' options must be specified",
        ));
    }
    if options.text("rds_template_secret_name")?.is_empty() {
        secret.map = options.0.iter().cloned().collect();
        return Ok(());
    }
    let port = parse_port(&port)?.to_string();
    let resolution = roastedduck_aws::resolve(request).map_err(resolve_error)?;
    let token = match &resolution.credentials {
        Some(credentials) => {
            roastedduck_aws::rds_auth_token(credentials, &user, &host, &port, region, SystemTime::now())
                .map_err(resolve_error)?
        }
        // The login fails with it, and says so.
        None => roastedduck_aws::rds_unsigned_token(&user, &host, &port),
    };
    secret.map.insert("session_token".into(), Value::varchar(token));
    Ok(())
}

/// `Rds::ParsePort`: `std::stoi`, which reads as far as there are digits.
fn parse_port(text: &str) -> Result<i32> {
    let number = text.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let sign = usize::from(number.starts_with(['+', '-']));
    let digits = number[sign..].bytes().take_while(u8::is_ascii_digit).count();
    number[..sign + digits]
        .parse()
        .map_err(|_| Error::invalid_input(format!("'PORT' must be an integer, got '{text}'")))
}

#[cfg(test)]
mod tests {
    #[test]
    fn reads_ports_like_stoi() {
        assert_eq!(super::parse_port(" 5432x").unwrap(), 5432);
        assert_eq!(super::parse_port("+1").unwrap(), 1);
        for text in ["", "x", "-", "2147483648"] {
            let error = super::parse_port(text).unwrap_err();
            assert!(error.raw_message().ends_with(&format!("got '{text}'")));
        }
    }
}
