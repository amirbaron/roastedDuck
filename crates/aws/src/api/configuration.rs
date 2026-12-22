//! The settings of the AWS environment that apply to a service client: other endpoints, and how
//! often to try again.

use std::time::Duration;

use aws_runtime::env_config::EnvConfigValue;
use aws_runtime::env_config::file::EnvConfigFiles;
use aws_runtime::env_config::section::EnvConfigSections;
use aws_types::os_shim_internal::Env;

use super::{ApiError, Service, endpoint};
use crate::resolve;

/// From the environment and the profile, read once for a client.
#[derive(Debug)]
pub struct Configuration {
    profiles: EnvConfigSections,
    ignores_endpoints: bool,
    pub(super) retries: Retries,
}

impl Configuration {
    /// Reads the environment and the AWS configuration files.
    pub fn load() -> std::io::Result<Self> {
        resolve::block_on(async || {
            let profile = resolve::sdk_profile();
            Self::new(resolve::read_profiles(&EnvConfigFiles::default(), Some(&profile)).await)
        })
    }

    /// That of an empty environment.
    #[cfg(test)]
    pub(super) fn plain() -> Self {
        Self {
            profiles: EnvConfigSections::default(),
            ignores_endpoints: true,
            retries: Retries::new(None, None),
        }
    }

    fn new(profiles: EnvConfigSections) -> Self {
        let value = |env: &'static str, profile: &'static str| {
            EnvConfigValue::new()
                .env(env)
                .profile(profile)
                .load(&Env::real(), Some(&profiles))
                .map(|(value, _)| value.into_owned())
                .filter(|value| !value.is_empty())
        };
        let ignores_endpoints = value(
            "AWS_IGNORE_CONFIGURED_ENDPOINT_URLS",
            "ignore_configured_endpoint_urls",
        )
        .is_some_and(|value| value.eq_ignore_ascii_case("true"));
        let retries = Retries::new(
            value("AWS_RETRY_MODE", "retry_mode").as_deref(),
            value("AWS_MAX_ATTEMPTS", "max_attempts").as_deref(),
        );
        Self {
            profiles,
            ignores_endpoints,
            retries,
        }
    }

    /// The endpoint of a service in a region, without a slash at the end.
    pub(super) fn endpoint(&self, service: &Service, region: &str) -> Result<String, ApiError> {
        if !self.ignores_endpoints {
            let configured = EnvConfigValue::new()
                .env("AWS_ENDPOINT_URL")
                .profile("endpoint_url")
                .service_id(service.id)
                .load(&Env::real(), Some(&self.profiles))
                .map(|(value, _)| value.trim_end_matches('/').to_owned())
                .filter(|value| !value.is_empty());
            if let Some(configured) = configured {
                return Ok(if configured.contains("://") {
                    configured
                } else {
                    format!("https://{configured}")
                });
            }
        }
        endpoint::regional(service, region)
    }
}

/// How often to try again, and after which waits.
#[derive(Debug)]
pub(super) struct Retries {
    pub(super) maximum: u32,
    /// The `standard` and `adaptive` modes wait for a random part of a second at first.
    random: bool,
}

/// The longest wait of the random kind.
const MAX_RANDOM_WAIT: u64 = 20_000;

impl Retries {
    fn new(mode: Option<&str>, attempts: Option<&str>) -> Self {
        if !matches!(mode, Some("standard" | "adaptive")) {
            // The SDK's own mode does not look at the number of attempts.
            return Self {
                maximum: 10,
                random: false,
            };
        }
        let attempts = attempts.and_then(|attempts| attempts.trim().parse::<u32>().ok());
        Self {
            maximum: attempts.unwrap_or(3).max(1) - 1,
            random: true,
        }
    }

    /// The wait before retry number `retry`, counted from zero.
    pub(super) fn delay(&self, retry: u32) -> Duration {
        let millis = if self.random {
            let part = uuid::Uuid::new_v4().as_u128() % 1000;
            let part = u64::try_from(part).unwrap_or_default();
            part.saturating_mul(1 << retry.min(20)).min(MAX_RANDOM_WAIT)
        } else if retry == 0 {
            0
        } else {
            (1 << retry.min(20)) * 25
        };
        Duration::from_millis(millis)
    }
}

#[cfg(test)]
mod tests {
    use super::Retries;

    #[test]
    fn waits_like_the_sdk() {
        let retries = Retries::new(None, Some("2"));
        assert_eq!(retries.maximum, 10);
        let waits: Vec<_> = (0..4).map(|retry| retries.delay(retry).as_millis()).collect();
        assert_eq!(waits, [0, 50, 100, 200]);

        for (attempts, maximum) in [
            (None, 2),
            (Some("5"), 4),
            (Some("1"), 0),
            (Some("0"), 0),
            (Some("x"), 2),
        ] {
            assert_eq!(Retries::new(Some("standard"), attempts).maximum, maximum);
        }
        let retries = Retries::new(Some("adaptive"), None);
        assert!((0..50).all(|_| retries.delay(1).as_millis() < 2000));
    }
}
