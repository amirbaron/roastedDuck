use std::borrow::Cow;
use std::fmt;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use aws_config::provider_config::ProviderConfig;
use aws_credential_types::provider::{ProvideCredentials, SharedCredentialsProvider};
use aws_runtime::env_config::file::EnvConfigFiles;
use aws_runtime::env_config::section::{EnvConfigSections, Profile};
use aws_types::os_shim_internal::{Env, Fs};
use aws_types::region::Region;

use crate::{Credentials, Provider};

/// Which credentials to look for.
#[derive(Clone, Debug)]
pub struct Request {
    /// The name of a profile. Empty for the one that the environment names.
    pub profile: String,
    /// Without a chain, look only at the profile instead of the SDK's default chain.
    pub profile_only: bool,
    pub chain: String,
    pub assume_role: String,
    pub external_id: String,
    pub web_identity_token_file: String,
    pub session_name: String,
    pub require_credentials: bool,
    pub interrupted: Option<Arc<AtomicBool>>,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            profile: String::new(),
            profile_only: false,
            chain: String::new(),
            assume_role: String::new(),
            external_id: String::new(),
            web_identity_token_file: String::new(),
            session_name: String::new(),
            require_credentials: true,
            interrupted: None,
        }
    }
}

#[derive(Debug)]
pub struct Resolution {
    pub credentials: Option<Credentials>,
    /// The chain that found them, which is not the one that was asked for when a profile without
    /// access keys takes on a role.
    pub effective_chain: String,
}

#[derive(Debug)]
pub enum ResolveError {
    InvalidInput(String),
    Configuration(String),
    Runtime(String),
    Interrupted,
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interrupted => f.write_str("Interrupted!"),
            Self::InvalidInput(message) | Self::Configuration(message) | Self::Runtime(message) => {
                f.write_str(message)
            }
        }
    }
}

impl std::error::Error for ResolveError {}

struct Context {
    providers: ProviderConfig,
    sdk: aws_types::SdkConfig,
    /// The profiles of the configuration file and the credentials file together.
    merged: EnvConfigSections,
    /// The profiles of the configuration file, the only ones the SDK takes roles, single sign-on,
    /// commands and regions from.
    configuration: EnvConfigSections,
    /// The profiles of the credentials file, the only ones that the `config` provider takes
    /// access keys from.
    credentials: EnvConfigSections,
    profile: String,
    /// The profile that the SDK's own settings come from.
    sdk_profile: String,
}

type Material = Option<aws_credential_types::Credentials>;

/// Fetch credentials without exposing SDK errors that may contain secret material.
/// The SQL adapter supplies the pinned extension's validation diagnostic on None.
pub fn resolve(request: &Request) -> Result<Resolution, ResolveError> {
    resolve_mode(request, true)
}
/// Checks the chain like [`resolve`], without looking for credentials.
pub fn check(request: &Request) -> Result<(), ResolveError> {
    resolve_mode(request, false).map(drop)
}

/// The region of a profile in the configuration file, unless the environment has one. An empty
/// `AWS_REGION` hides `AWS_DEFAULT_REGION`.
pub fn default_region(profile: &str) -> String {
    let region = std::env::var("AWS_REGION").or_else(|_| std::env::var("AWS_DEFAULT_REGION"));
    if let Ok(region) = region
        && !region.is_empty()
    {
        return region;
    }
    let profile = if profile.is_empty() { "default" } else { profile };
    block_on(async || {
        read_profiles(&configuration_file(), Some(profile))
            .await
            .get_profile(profile)
            .and_then(|profile| profile.get("region"))
            .unwrap_or_default()
            .to_owned()
    })
    .unwrap_or_default()
}

fn configuration_file() -> EnvConfigFiles {
    EnvConfigFiles::builder()
        .include_default_config_file(true)
        .build()
}

fn resolve_mode(request: &Request, fetch_credentials: bool) -> Result<Resolution, ResolveError> {
    if !request.assume_role.is_empty() && request.chain.is_empty() {
        return Err(ResolveError::Configuration(
            "Must pass CHAIN value when passing ASSUME_ROLE_ARN".into(),
        ));
    }
    let chain = if request.chain.is_empty() {
        Vec::new()
    } else {
        request.chain.split(';').collect::<Vec<_>>()
    };
    block_on(async || {
        if let Some(interrupted) = &request.interrupted {
            tokio::select! {
                result = Box::pin(resolve_async(request, &chain, fetch_credentials)) => result,
                () = async {
                    while !interrupted.load(Ordering::Acquire) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                } => Err(ResolveError::Interrupted),
            }
        } else {
            Box::pin(resolve_async(request, &chain, fetch_credentials)).await
        }
    })
    .map_err(|_| ResolveError::Runtime("Unable to start AWS credential runtime".into()))?
}

/// Runs a future to its end on an event loop of its own.
pub(crate) fn block_on<T: Send>(work: impl AsyncFnOnce() -> T + Send) -> std::io::Result<T> {
    // Synchronous SQL may be called from a Tokio-based application, where a second event loop
    // on the same thread is not allowed.
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::scope(|scope| scope.spawn(|| block_on(work)).join())
            .unwrap_or_else(|_| Err(std::io::Error::other("The AWS worker panicked")));
    }
    // No worker threads; the blocking pool (DNS lookups, profile files) is bounded too.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(4)
        .enable_all()
        .build()?;
    Ok(runtime.block_on(work()))
}

/// The profile that the SDK's own settings come from.
pub fn sdk_profile() -> String {
    ["AWS_DEFAULT_PROFILE", "AWS_PROFILE"]
        .into_iter()
        .find_map(environment)
        .unwrap_or_else(|| "default".into())
}

pub(crate) async fn read_profiles(files: &EnvConfigFiles, profile: Option<&str>) -> EnvConfigSections {
    aws_config::profile::load(
        &Fs::real(),
        &Env::real(),
        files,
        profile
            .filter(|name| !name.is_empty())
            .map(|name| Cow::Owned(name.to_owned())),
    )
    .await
    .unwrap_or_default()
}

async fn resolve_async(
    request: &Request,
    chain: &[&str],
    fetch_credentials: bool,
) -> Result<Resolution, ResolveError> {
    let sdk_profile = sdk_profile();
    let profile = if request.profile.is_empty() {
        sdk_profile.clone()
    } else {
        request.profile.clone()
    };
    let merged = read_profiles(&EnvConfigFiles::default(), Some(&profile)).await;
    let configuration = read_profiles(&configuration_file(), Some(&profile)).await;
    let credentials = read_profiles(
        &EnvConfigFiles::builder()
            .include_default_credentials_file(true)
            .build(),
        Some(&profile),
    )
    .await;
    let http = aws_smithy_http_client::Builder::new()
        .tls_provider(aws_smithy_http_client::tls::Provider::Rustls(
            aws_smithy_http_client::tls::rustls_provider::CryptoMode::Ring,
        ))
        .build_https();
    // Service clients use ClientConfiguration's default region, independently
    // of the region stored in the generated S3 secret.
    let client_region = environment("AWS_DEFAULT_REGION")
        .or_else(|| environment("AWS_REGION"))
        .or_else(|| {
            let profile = configuration.get_profile(&sdk_profile)?;
            nonempty(profile.get("region")).map(str::to_owned)
        })
        .unwrap_or_else(|| "us-east-1".into());
    let sdk_region = Region::new(client_region);
    let providers = ProviderConfig::without_region()
        .with_http_client(http.clone())
        .with_region(Some(sdk_region.clone()));
    let sdk = aws_config::defaults(aws_config::BehaviorVersion::latest())
        .region(sdk_region)
        .http_client(http)
        .no_credentials()
        .load()
        .await;
    let context = Context {
        providers,
        sdk,
        merged,
        configuration,
        credentials,
        profile,
        sdk_profile,
    };
    // Construct/validate each component in order before fetching credentials.
    // For example, a missing config profile before an unknown provider reports
    // the profile error, even if an earlier environment provider would succeed.
    let mut providers = Vec::new();
    for name in chain {
        let provider = Provider::parse(name).map_err(ResolveError::InvalidInput)?;
        if provider == Provider::Config {
            context.config_role(request)?;
        } else if provider == Provider::Container && !crate::metadata::container_is_configured().await {
            return Err(ResolveError::Configuration(
                "Chain value 'container' requires container credentials to be available: AWS_CONTAINER_CREDENTIALS_RELATIVE_URI or AWS_CONTAINER_CREDENTIALS_FULL_URI must be set in the environment (ECS and EKS Pod Identity set these automatically)".into(),
            ));
        } else if provider == Provider::Sts && request.assume_role.is_empty() {
            return Err(ResolveError::Configuration(
                "Chain value 'STS' is only supported with an ASSUME_ROLE_ARN value. If the selected profile uses STS, add \"CHAIN 'config'\"".into(),
            ));
        }
        providers.push(provider);
    }
    let mut effective_chain = request.chain.clone();
    let mut credentials = None;
    if !fetch_credentials {
        // Only the providers were asked for.
    } else if chain.is_empty() {
        credentials = if request.profile_only {
            context.shared_credentials()
        } else {
            context.default_chain(&crt_profile(), None).await
        };
        // The extension tries the config chain when the default chain or the profile has no
        // credentials. This also changes the chain in validation errors.
        if credentials.is_none() {
            effective_chain = "config".into();
            credentials = context.config(request).await?;
        }
    } else {
        for provider in &providers {
            credentials = match provider {
                Provider::Config => context.config(request).await?,
                Provider::Sts => {
                    context
                        .assume_role(&request.assume_role, &request.external_id)
                        .await
                }
                Provider::Environment => environment_credentials().await,
                Provider::Process => context.process(&context.configuration, &context.profile).await,
                Provider::Instance => crate::metadata::instance().await,
                Provider::Container => context.container().await,
                Provider::WebIdentity => context.web_identity(request, None).await,
                Provider::Sso => context.sso(&context.profile).await,
            };
            if credentials.is_some() {
                break;
            }
        }
    }
    Ok(Resolution {
        credentials: credentials.map(Into::into),
        effective_chain,
    })
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

fn environment(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

/// The profile of the providers that the SDK takes from the AWS Common Runtime. These do not know
/// `AWS_DEFAULT_PROFILE`, the one the rest of the SDK prefers.
fn crt_profile() -> String {
    environment("AWS_PROFILE").unwrap_or_else(|| "default".into())
}

async fn environment_credentials() -> Material {
    aws_config::environment::credentials::EnvironmentVariableCredentialsProvider::new()
        .provide_credentials()
        .await
        .ok()
}

/// The access key that a profile spells out.
fn access_key(profile: &Profile) -> Material {
    Some(aws_credential_types::Credentials::new(
        nonempty(profile.get("aws_access_key_id"))?,
        nonempty(profile.get("aws_secret_access_key"))?,
        nonempty(profile.get("aws_session_token")).map(str::to_owned),
        None,
        "roastedDuck-profile",
    ))
}

impl Context {
    fn shared_credentials(&self) -> Material {
        access_key(self.credentials.get_profile(&self.profile)?)
    }

    /// `DefaultAWSCredentialsProviderChain`, whose second provider looks at `profile`. `region` is
    /// that of the client which the credentials are for, if the chain is not for the secret itself.
    async fn default_chain(&self, profile: &str, region: Option<&Region>) -> Material {
        let mut credentials = environment_credentials().await;
        if credentials.is_none() {
            credentials = self.profile_chain(profile).await;
        }
        if credentials.is_none() {
            credentials = self.web_identity(&Request::default(), region).await;
        }
        if credentials.is_none() {
            credentials = self.sso(&self.sdk_profile).await;
        }
        if credentials.is_some() {
            return credentials;
        }
        if environment("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI").is_some()
            || environment("AWS_CONTAINER_CREDENTIALS_FULL_URI").is_some()
        {
            self.container().await
        } else if environment("AWS_EC2_METADATA_DISABLED")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
        {
            None
        } else {
            crate::metadata::instance().await
        }
    }

    /// The credentials of a profile, which may take on roles with those of another profile
    /// (`aws_credentials_provider_new_profile` of the AWS Common Runtime).
    async fn profile_chain(&self, name: &str) -> Material {
        let mut roles = Vec::new();
        let mut visited: Vec<&str> = Vec::new();
        let mut name = name;
        let mut credentials = loop {
            let profile = self.merged.get_profile(name)?;
            let has_key =
                profile.get("aws_access_key_id").is_some() || profile.get("aws_secret_access_key").is_some();
            // A profile may be its own source when it has an access key.
            if visited.contains(&name) && (visited.len() > 1 || !has_key) {
                return None;
            }
            visited.push(name);
            if let Some(role) = profile.get("role_arn")
                && (visited.len() == 1 || !has_key)
            {
                roles.push((role, profile));
                if let Some(source) = profile.get("source_profile") {
                    name = source;
                    continue;
                }
                let source = profile.get("credential_source")?;
                break if source.eq_ignore_ascii_case("Environment") {
                    environment_credentials().await
                } else if source.eq_ignore_ascii_case("Ec2InstanceMetadata") {
                    crate::metadata::instance().await
                } else if source.eq_ignore_ascii_case("EcsContainer") {
                    self.container().await
                } else {
                    None
                };
            }
            break if has_key {
                access_key(profile)
            } else {
                self.process(&self.merged, name).await
            };
        }?;
        for (role, profile) in roles.into_iter().rev() {
            let session = profile.get("role_session_name").map_or_else(
                || format!("aws-common-runtime-profile-config-{}", std::process::id()),
                |name| name.chars().take(64).collect(),
            );
            let region = environment("AWS_REGION")
                .or_else(|| environment("AWS_DEFAULT_REGION"))
                .or_else(|| nonempty(profile.get("region")).map(str::to_owned));
            let external = profile.get("external_id").unwrap_or_default();
            credentials = self
                .role_credentials(credentials, role, external, session, region)
                .await?;
        }
        Some(credentials)
    }

    async fn process(&self, profiles: &EnvConfigSections, profile: &str) -> Material {
        let command = nonempty(profiles.get_profile(profile)?.get("credential_process"))?;
        crate::process::credentials(command).await
    }

    async fn container(&self) -> Material {
        crate::metadata::ecs(&self.providers, &self.sdk).await
    }

    async fn web_identity(&self, request: &Request, client_region: Option<&Region>) -> Material {
        let explicit = !request.chain.is_empty();
        // The C++ default constructor supplies values from its selected profile;
        // the explicit provider leaves resolution to CRT, which uses AWS_PROFILE.
        // SQL PROFILE is not passed to this provider by the pinned extension.
        let crt = self.configuration.get_profile(&crt_profile());
        let primary = if explicit {
            crt
        } else {
            self.configuration.get_profile(&self.sdk_profile)
        };
        let field =
            |profile: Option<&Profile>, key| profile.and_then(|p| nonempty(p.get(key))).map(str::to_owned);
        let role = nonempty(Some(&request.assume_role))
            .map(str::to_owned)
            .or_else(|| environment("AWS_ROLE_ARN"))
            .or_else(|| field(primary, "role_arn"))
            .or_else(|| field(crt, "role_arn"))?;
        let token = nonempty(Some(&request.web_identity_token_file))
            .map(str::to_owned)
            .or_else(|| environment("AWS_WEB_IDENTITY_TOKEN_FILE"))
            .or_else(|| field(primary, "web_identity_token_file"))
            .or_else(|| field(crt, "web_identity_token_file"))?;
        let name = nonempty(Some(&request.session_name))
            .map(str::to_owned)
            .or_else(|| {
                if explicit {
                    None
                } else {
                    environment("AWS_ROLE_SESSION_NAME").or_else(|| field(primary, "role_session_name"))
                }
            })
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string().to_ascii_uppercase());
        let region = if let Some(region) = client_region {
            Some(region.to_string())
        } else if explicit {
            None
        } else {
            environment("AWS_DEFAULT_REGION").or_else(|| field(primary, "region"))
        }
        .or_else(|| environment("AWS_REGION"))
        .or_else(|| environment("AWS_DEFAULT_REGION"))
        .or_else(|| field(crt, "region"))?;
        let providers = self.providers.clone().with_region(Some(Region::new(region)));
        aws_config::web_identity_token::WebIdentityTokenCredentialsProvider::builder()
            .configure(&providers)
            .static_configuration(aws_config::web_identity_token::StaticConfiguration {
                role_arn: role,
                web_identity_token_file: token.into(),
                session_name: name,
            })
            .build()
            .provide_credentials()
            .await
            .ok()
    }

    fn config_role(&self, request: &Request) -> Result<Option<(String, String)>, ResolveError> {
        let name = &self.profile;
        let profile = self.configuration.get_profile(name);
        if profile.is_none() && request.require_credentials {
            let path = environment("AWS_CONFIG_FILE")
                .unwrap_or_else(|| format!("{}/.aws/config", std::env::var("HOME").unwrap_or_default()));
            return Err(ResolveError::Configuration(format!(
                "Secret Validation Failure: no profile '{name}' found in config file {path}"
            )));
        }
        let field = |key| profile.and_then(|profile| profile.get(key)).unwrap_or_default();
        let profile_role = field("role_arn");
        let profile_external = field("external_id");
        if !profile_role.is_empty() && !request.assume_role.is_empty() {
            return Err(ResolveError::InvalidInput(format!(
                "Ambiguous role arn. Role_arn '{profile_role}' defined in profile '{name}'. Role_arn '{}' defined in secret statement",
                request.assume_role
            )));
        }
        if !profile_external.is_empty() && !request.external_id.is_empty() {
            return Err(ResolveError::InvalidInput(format!(
                "Ambiguous external id. external_id '{profile_external}' defined in profile '{name}'. external_id '{}' defined in secret statement",
                request.external_id
            )));
        }
        let role = if profile_role.is_empty() {
            &request.assume_role
        } else {
            profile_role
        };
        let external = if profile_external.is_empty() {
            &request.external_id
        } else {
            profile_external
        };
        Ok((!role.is_empty()).then(|| (role.to_owned(), external.to_owned())))
    }

    async fn config(&self, request: &Request) -> Result<Material, ResolveError> {
        Ok(match self.config_role(request)? {
            Some((role, external)) => self.assume_role(&role, &external).await,
            None => self.shared_credentials(),
        })
    }

    /// `STSAssumeRoleCredentialsProvider`, whose own requests use the default chain.
    async fn assume_role(&self, role: &str, external: &str) -> Material {
        let credentials = self.default_chain(&self.sdk_profile, self.sdk.region()).await?;
        let millis = std::time::UNIX_EPOCH.elapsed().ok()?.as_millis();
        let session = format!("aws-sdk-cpp-{millis}");
        let credentials = self
            .role_credentials(credentials, role, external, session, None)
            .await?;
        // The provider keeps the expiry for its own refresh and returns credentials without one.
        Some(aws_credential_types::Credentials::new(
            credentials.access_key_id(),
            credentials.secret_access_key(),
            credentials.session_token().map(str::to_owned),
            None,
            "roastedDuck-sts",
        ))
    }

    async fn role_credentials(
        &self,
        credentials: aws_credential_types::Credentials,
        role: &str,
        external: &str,
        session: String,
        region: Option<String>,
    ) -> Material {
        let mut sdk = self
            .sdk
            .clone()
            .into_builder()
            .credentials_provider(SharedCredentialsProvider::new(credentials));
        if let Some(region) = region {
            sdk = sdk.region(Region::new(region));
        }
        let mut builder = aws_config::sts::AssumeRoleProvider::builder(role)
            .configure(&sdk.build())
            .session_length(Duration::from_mins(15))
            .session_name(session);
        if !external.is_empty() {
            builder = builder.external_id(external);
        }
        let credentials = builder.build().await.provide_credentials().await.ok()?;
        (!credentials.access_key_id().is_empty() && !credentials.secret_access_key().is_empty())
            .then_some(credentials)
    }

    async fn sso(&self, profile: &str) -> Material {
        let profile = self.configuration.get_profile(profile)?;
        if let Some(name) = profile.get("sso_session").filter(|s| !s.is_empty())
            && let Some(session) = self.configuration.sso_session(name)
        {
            let conflict = ["sso_region", "sso_start_url"].iter().any(|key| {
                let a = profile.get(key).unwrap_or_default();
                let b = session.get(key).unwrap_or_default();
                !a.is_empty() && !b.is_empty() && a != b
            });
            if !conflict {
                return crate::sso::session(
                    profile,
                    name,
                    session.get("sso_region").unwrap_or_default(),
                    &self.sdk,
                )
                .await;
            }
        }
        crate::sso::legacy(profile, &self.sdk).await
    }
}
