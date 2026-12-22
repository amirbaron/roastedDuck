//! The settings of the S3 file system (`S3Settings`), and the sizes of the parts of an upload
//! they lead to (`S3UploadConfig`).
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use roastedduck_ast::SetScope;
use roastedduck_common::{Error, Result};
use roastedduck_function::ExtensionOption;
use roastedduck_types::{LogicalType, Value};

use super::auth::is_path_style;
use super::provider::{UploadPolicy, aliases_value, has_scheme, parse_aliases};
use crate::settings::{require_global, required};

const URL_PARAMETERS: &str = "s3_enable_deprecated_url_parameters";

pub(super) const LEGACY_URL_HINT: &str = "\nS3 URL parameters are disabled by default: '?' and the following text are part of the object key. If this workflow requires legacy behavior, opt in with SET s3_enable_deprecated_url_parameters = true. URL compatibility mode must also be disabled to interpret URL parameters. The setting cannot be re-enabled in this database instance after it has been explicitly set to false.";

/// The settings of a database that the file system looks at for every path.
#[derive(Debug, Default)]
pub struct Shared {
    /// `s3_url_scheme_aliases`.
    aliases: RwLock<Vec<String>>,
    /// `s3_enable_deprecated_url_parameters`. `Some(false)` is final.
    url_parameters: Mutex<Option<bool>>,
}

impl Shared {
    pub const KEY: &str = "httpfs.s3_settings";

    pub(super) fn current() -> Arc<Self> {
        roastedduck_function::file_system::opener()
            .and_then(|client| client.object_cache())
            .and_then(|cache| cache.get(Self::KEY))
            .unwrap_or_default()
    }

    pub(super) fn url_parameters_enabled(&self) -> bool {
        *self.url_parameters.lock().unwrap_or_else(PoisonError::into_inner) == Some(true)
    }

    fn set_url_parameters(&self, value: Option<bool>) -> Result<()> {
        let mut current = self.url_parameters.lock().unwrap_or_else(PoisonError::into_inner);
        if *current == Some(false) && value != Some(false) {
            return Err(Error::invalid_input(format!(
                "{URL_PARAMETERS} cannot be changed after being explicitly disabled"
            )));
        }
        *current = value;
        Ok(())
    }

    /// Whether `url` has a scheme that `s3_url_scheme_aliases` names.
    pub(super) fn is_alias(&self, url: &[u8]) -> bool {
        let aliases = self.aliases.read().unwrap_or_else(PoisonError::into_inner);
        aliases.iter().any(|alias| has_scheme(url, alias))
    }

    fn set_aliases(&self, value: &mut Value) -> Result<()> {
        let aliases = parse_aliases(value)?;
        *value = aliases_value(&aliases);
        *self.aliases.write().unwrap_or_else(PoisonError::into_inner) = aliases;
        Ok(())
    }
}

/// An option whose default says its type.
fn option(name: &str, description: &str, default: Value) -> ExtensionOption {
    ExtensionOption::new(name, description, default.logical_type().clone(), default)
}

/// A setting that a key of a secret replaces.
fn superseded(name: &str, description: &str, default: Value) -> ExtensionOption {
    option(name, description, default).deprecated()
}

pub fn options(shared: &Arc<Shared>) -> Vec<ExtensionOption> {
    let none = || Value::null(LogicalType::VARCHAR);
    let parameters = Arc::clone(shared);
    let aliases = Arc::clone(shared);
    vec![
        ExtensionOption::new(
            URL_PARAMETERS,
            "Enable deprecated S3 URL parameters. NULL disables them by default; false permanently disables them for this database instance.",
            LogicalType::BOOLEAN,
            Value::null(LogicalType::BOOLEAN),
        )
        .on_set(move |value, _| parameters.set_url_parameters(value.as_bool()))
        .global_only(),
        superseded("s3_region", "S3 Region", none()),
        superseded("s3_access_key_id", "S3 Access Key ID", none()),
        superseded("s3_secret_access_key", "S3 Access Key", none()),
        superseded("s3_session_token", "S3 Session Token", none()),
        superseded("s3_endpoint", "S3 Endpoint", none()),
        superseded("s3_url_style", "S3 URL style", Value::varchar("vhost")).on_set(|value, _| {
            required("s3_url_style", value)?;
            is_path_style(&value.to_varchar()?).map(drop)
        }),
        superseded("s3_use_ssl", "S3 use SSL", Value::boolean(true)),
        option(
            "s3_use_global_endpoint",
            "Address S3 buckets of unknown region through s3.amazonaws.com, which routes to their region and reports a wrong region in a way a browser can read",
            Value::boolean(false),
        ),
        superseded("s3_kms_key_id", "S3 KMS Key ID", none()),
        superseded(
            "s3_url_compatibility_mode",
            "Disable Globs and Query Parameters on S3 URLs",
            Value::boolean(false),
        ),
        superseded("s3_requester_pays", "S3 use requester pays mode", Value::boolean(false)),
        superseded("gcs_user_project", "GCS billing project for Requester Pays", none()),
        option(
            "s3_url_scheme_aliases",
            "Additional URL schemes routed to the S3-compatible filesystem (e.g. ['oss', 'cos']). Can only be set globally; secrets for aliased schemes need an explicit SCOPE.",
            Value::list(LogicalType::VARCHAR, Vec::new()),
        )
        .on_set(move |value, scope| {
            require_global("s3_url_scheme_aliases", scope)?;
            aliases.set_aliases(value)
        })
        .global_by_default(),
        option(
            "s3_allow_recursive_globbing",
            "Whether globs on S3-like storage are optimized with recursive strategy (alternative is listing)",
            Value::boolean(true),
        ),
        option(
            "s3_list_concurrency",
            "Maximum number of concurrent LIST requests issued while expanding an S3 glob. The window is also bounded by async_threads + 1 and shrinks automatically when the server throttles.",
            Value::ubigint(256),
        )
        .on_set(|value, _: SetScope| {
            if value.as_u64().unwrap_or(0) == 0 {
                return Err(Error::invalid_input("s3_list_concurrency must be at least 1"));
            }
            Ok(())
        }),
        option(
            "s3_uploader_max_filesize",
            "Maximum size of an S3 upload",
            Value::varchar("80GB"),
        ),
        option(
            "s3_uploader_max_parts_per_file",
            "Maximum number of parts in an S3 multipart upload",
            Value::ubigint(10_000),
        ),
        option(
            "s3_version_id_pinning",
            "Pin S3 reads to a specific object version for consistency",
            Value::boolean(false),
        ),
        option(
            "merge_http_secret_into_s3_request",
            "Merges HTTP secret parameters into S3 requests",
            Value::boolean(true),
        ),
        option(
            "httpfs_enable_credential_refresh",
            "Enable credential refresh for HTTPFS S3 secrets",
            Value::boolean(true),
        ),
        option(
            "enable_global_s3_configuration",
            "Automatically fetch AWS credentials from environment variables.",
            Value::boolean(true),
        ),
    ]
}

/// The global settings that environment variables give when the extension is loaded.
pub const ENVIRONMENT: [(&str, &str); 9] = [
    ("s3_region", "AWS_DEFAULT_REGION"),
    ("s3_region", "AWS_REGION"),
    ("s3_access_key_id", "AWS_ACCESS_KEY_ID"),
    ("s3_secret_access_key", "AWS_SECRET_ACCESS_KEY"),
    ("s3_session_token", "AWS_SESSION_TOKEN"),
    ("s3_endpoint", "DUCKDB_S3_ENDPOINT"),
    ("s3_use_ssl", "DUCKDB_S3_USE_SSL"),
    ("s3_kms_key_id", "DUCKDB_S3_KMS_KEY_ID"),
    ("s3_requester_pays", "DUCKDB_S3_REQUESTER_PAYS"),
];

/// How large the parts of an upload are. Their sizes grow, so that a small file needs little
/// memory and the largest one still fits into the parts a service accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PartSizes {
    pub most_bytes: u64,
    pub most_parts: u64,
    first: u64,
    largest: u64,
    /// After how many parts the size doubles; `None` when all have the same.
    doubling: Option<u64>,
}

impl PartSizes {
    /// How many sizes there are.
    const TIERS: u64 = 11;
    /// Sizes are a multiple of a database block.
    const UNIT: u64 = 256 << 10;

    pub(super) fn current(policy: &UploadPolicy) -> Result<Self> {
        let settings = roastedduck_function::file_system::opener().and_then(|client| client.settings());
        let value = |name: &str| {
            let value = settings.as_ref()?.current_setting(name).ok()?;
            (!value.is_null()).then_some(value)
        };
        let most_bytes = value("s3_uploader_max_filesize").map_or_else(
            || Ok(80_000_000_000),
            |size| roastedduck_buffer::parse_memory_limit(&size.to_varchar()?),
        )?;
        let most_parts = value("s3_uploader_max_parts_per_file").and_then(|parts| parts.as_u64());
        Self::new(most_bytes, most_parts.unwrap_or(10_000), policy)
    }

    fn new(most_bytes: u64, most_parts: u64, policy: &UploadPolicy) -> Result<Self> {
        if most_bytes == 0 {
            return Err(Error::invalid_input(
                "s3_uploader_max_filesize must be greater than zero",
            ));
        }
        if most_parts == 0 || most_parts > policy.most_parts {
            return Err(Error::invalid_input(format!(
                "s3_uploader_max_parts_per_file must be between 1 and {}",
                policy.most_parts
            )));
        }
        let needed = most_bytes.div_ceil(most_parts);
        if needed > policy.largest_part {
            return Err(Error::invalid_input(
                "s3_uploader_max_filesize exceeds the size supported by s3_uploader_max_parts_per_file",
            ));
        }
        if policy.largest_object.is_some_and(|largest| most_bytes > largest) {
            return Err(Error::invalid_input(
                "s3_uploader_max_filesize exceeds the provider's maximum object size",
            ));
        }
        let mut sizes = Self {
            most_bytes,
            most_parts,
            first: policy.smallest_part,
            largest: policy.largest_part,
            doubling: None,
        };
        if policy.fixed_parts {
            while sizes.first < needed {
                sizes.first = (sizes.first * 2).min(sizes.largest);
            }
            return Ok(sizes);
        }
        sizes.doubling = Some(most_parts.div_ceil(Self::TIERS));
        let (mut low, mut high) = (
            policy.smallest_part / Self::UNIT,
            policy.largest_part / Self::UNIT,
        );
        while low < high {
            let middle = low.midpoint(high);
            sizes.first = middle * Self::UNIT;
            if sizes.capacity() >= u128::from(most_bytes) {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        sizes.first = low * Self::UNIT;
        Ok(sizes)
    }

    /// The bytes that all parts hold together.
    fn capacity(&self) -> u128 {
        let step = self.doubling.unwrap_or(self.most_parts);
        (0..self.most_parts)
            .step_by(usize::try_from(step).unwrap_or(usize::MAX))
            .map(|part| u128::from(self.size(part)) * u128::from(step.min(self.most_parts - part)))
            .sum()
    }

    /// The size of the part after `parts` others.
    pub(super) fn size(&self, parts: u64) -> u64 {
        let doublings = self.doubling.map_or(0, |interval| parts / interval).min(63);
        let size = u128::from(self.first) << doublings;
        u64::try_from(size.min(u128::from(self.largest))).unwrap_or(self.largest)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn policy(fixed_parts: bool) -> UploadPolicy {
        UploadPolicy {
            fixed_parts,
            smallest_part: 5 * MIB,
            largest_part: 5 << 30,
            most_parts: 10_000,
            largest_object: fixed_parts.then_some(5 << 40),
        }
    }

    #[test]
    fn parts_grow_until_the_largest_file_fits() {
        let sizes = PartSizes::new(80_000_000_000, 10_000, &policy(false)).unwrap();
        assert_eq!(sizes.size(0), 5 * MIB);
        assert_eq!(sizes.size(909), 5 * MIB);
        assert_eq!(sizes.size(910), 10 * MIB);
        assert_eq!(sizes.size(9_999), 5120 * MIB);
        let few = PartSizes::new(1 << 40, 300, &policy(false)).unwrap();
        assert!(few.size(0) > 5 * MIB && few.size(0).is_multiple_of(256 << 10));
        assert!(few.capacity() >= 1 << 40);
        let smaller = PartSizes {
            first: few.first - (256 << 10),
            ..few
        };
        assert!(smaller.capacity() < 1 << 40);
    }

    #[test]
    fn fixed_parts_keep_their_size() {
        let sizes = PartSizes::new(1 << 40, 10_000, &policy(true)).unwrap();
        assert_eq!((sizes.size(0), sizes.size(9_999)), (160 * MIB, 160 * MIB));
    }

    #[test]
    fn impossible_uploads_are_refused() {
        for (bytes, parts, message) in [
            (0, 1, "s3_uploader_max_filesize must be greater than zero"),
            (1, 0, "s3_uploader_max_parts_per_file must be between 1 and 10000"),
            (
                1,
                10_001,
                "s3_uploader_max_parts_per_file must be between 1 and 10000",
            ),
            (
                6 << 30,
                1,
                "s3_uploader_max_filesize exceeds the size supported by s3_uploader_max_parts_per_file",
            ),
            (
                6 << 40,
                10_000,
                "s3_uploader_max_filesize exceeds the provider's maximum object size",
            ),
        ] {
            let error = PartSizes::new(bytes, parts, &policy(true)).unwrap_err();
            assert_eq!(error.raw_message(), message);
        }
    }

    #[test]
    fn url_parameters_stay_disabled_once_they_were() {
        let shared = Shared::default();
        shared.set_url_parameters(Some(true)).unwrap();
        shared.set_url_parameters(None).unwrap();
        assert!(!shared.url_parameters_enabled());
        shared.set_url_parameters(Some(false)).unwrap();
        assert!(shared.set_url_parameters(None).is_err());
        assert!(shared.set_url_parameters(Some(false)).is_ok());
    }
}
