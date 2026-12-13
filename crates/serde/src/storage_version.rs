//! DuckDB's storage version model (`storage_info.hpp/.cpp`, `storage_compatibility.hpp`).
//!
//! Since DuckDB 2.0 one number identifies a storage format: the `StorageVersion` of the
//! release that introduced it (64 for v0.9.0 to v1.1.3, ..., 68 for v1.5.x, 69 for
//! v2.0.x). Serializers skip properties added after the version they target, and the
//! database header of a file records the version it was written for. Before 2.0, files
//! recorded a separate serialization version (1 to 7); those numbers survive as
//! `SerializationVersionDeprecated` for reading and writing older files.

use std::borrow::Cow;

use roastedduck_common::{Error, Result};

use crate::generated::version_map::{SERIALIZATION_VERSIONS, STORAGE_VERSIONS};

/// A storage format version (DuckDB's `enum class StorageVersion : uint64_t`). The
/// release constants (`V1_5_0`, ...) are generated from `version_map.json`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StorageVersion(u64);

impl StorageVersion {
    /// `StorageVersion::INVALID`: no version (not set).
    pub const INVALID: Self = Self(0);
    /// `StorageVersion::DEPRECATED`: the main header version number of files written for
    /// v2.0.0 and later, which record their version in the database header instead.
    pub const DEPRECATED: Self = Self(999);
    /// The version new files are written with (`StorageVersionInfo::DEFAULT_STORAGE_VERSION_INFO`).
    pub const DEFAULT: Self = Self::V2_0_0;

    pub const fn from_raw(value: u64) -> Self {
        Self(value)
    }

    /// The version number (`static_cast<idx_t>(version)`).
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// The storage version of a release name or `latest` (`GetStorageVersion`).
    pub fn from_name(name: impl AsRef<[u8]>) -> Option<Self> {
        let name = name.as_ref();
        STORAGE_VERSIONS
            .iter()
            .find(|(candidate, _)| candidate.as_bytes() == name)
            .map(|&(_, version)| version)
    }

    /// The first release with this storage version (`StorageVersionInfo::GetStorageVersionString`).
    pub fn version_string(self) -> Result<&'static str> {
        STORAGE_VERSIONS
            .iter()
            .find(|(_, version)| *version == self)
            .map(|&(name, _)| name)
            .ok_or_else(|| Error::invalid_input(format!("Invalid storage version {}", self.0)))
    }

    /// The release that introduced this storage version (`GetStorageVersionNameInternal`);
    /// empty if it is no release's.
    pub fn name_internal(self) -> String {
        if self < Self::V1_2_0 {
            return "v0.10.2".to_owned();
        }
        self.version_string().map(str::to_owned).unwrap_or_default()
    }

    /// The release that introduced this storage version, for messages and the
    /// `storage_version` tag (`GetStorageVersionName`): `v1.0.0+` for everything before
    /// v1.2.0, a `+` suffix if asked.
    pub fn name(self, add_suffix: bool) -> String {
        if self < Self::V1_2_0 {
            return "v1.0.0+".to_owned();
        }
        let mut name = self.name_internal();
        if name.is_empty() {
            return "--UNKNOWN--".to_owned();
        }
        if add_suffix {
            name.push('+');
        }
        name
    }
}

impl std::fmt::Display for StorageVersion {
    /// As C++ formats the enum with `%d`: its number.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// The names `storage_compatibility_version` and `STORAGE_VERSION` accept, ending with
/// `latest` (`GetStorageCandidates`).
pub fn storage_candidates() -> impl Iterator<Item = &'static str> {
    STORAGE_VERSIONS.iter().map(|&(name, _)| name)
}

/// The releases that wrote storage version `version`, as "a, b or c" (`GetDuckDBVersions`).
pub fn duckdb_versions(version: StorageVersion) -> String {
    let versions: Vec<&str> = STORAGE_VERSIONS
        .iter()
        .filter(|(_, candidate)| *candidate == version)
        .map(|&(name, _)| name)
        .collect();
    let mut result = String::new();
    for (i, version) in versions.iter().enumerate() {
        if i > 0 {
            result.push_str(if i + 1 == versions.len() { " or " } else { ", " });
        }
        result.push_str(version);
    }
    result
}

/// `SerializationVersionDeprecated::INVALID`.
pub const SERIALIZATION_VERSION_INVALID: u64 = u64::MAX;
/// `SerializationVersionDeprecated::V0_10_2`.
pub const SERIALIZATION_VERSION_V0_10_2: u64 = 1;

/// The pre-2.0 serialization version of a release name (`GetSerializationVersionDeprecated`):
/// releases before v0.10.0 map to that of v0.10.2, unknown names to `INVALID`.
pub fn serialization_version_deprecated(name: impl AsRef<[u8]>) -> u64 {
    let name = name.as_ref();
    if let Some(&(_, version)) = SERIALIZATION_VERSIONS
        .iter()
        .find(|(candidate, _)| candidate.as_bytes() == name)
    {
        return version;
    }
    if StorageVersion::from_name(name).is_some() {
        return SERIALIZATION_VERSION_V0_10_2;
    }
    SERIALIZATION_VERSION_INVALID
}

/// The storage version a writer targets (DuckDB's `StorageCompatibility`).
///
/// Properties added in a later version than the target are skipped, and some types fall
/// back to their legacy encoding, so that older DuckDB releases can read the output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StorageCompatibility {
    /// The user-provided release name (e.g. `"v1.0.0"`, `"latest"`), as the
    /// `storage_compatibility_version` setting shows it.
    pub duckdb_version: Cow<'static, str>,
    /// The newest storage version that may be written.
    pub storage_version: StorageVersion,
    /// Whether this was set by `SET`/`PRAGMA` rather than defaulted.
    pub manually_set: bool,
}

impl StorageCompatibility {
    /// Looks up a release name (or `latest`) given by the user (`FromString`).
    pub fn from_version_name(name: impl AsRef<[u8]>) -> Result<Self> {
        let name = name.as_ref();
        if name.is_empty() {
            return Err(Error::invalid_input("Version string can not be empty"));
        }
        let Some(&(found, storage_version)) = STORAGE_VERSIONS.iter().find(|(n, _)| n.as_bytes() == name)
        else {
            let candidates: Vec<&str> = storage_candidates().collect();
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "The version string '{name}' is not a known DuckDB version, valid options are: {}",
                candidates.join(", ")
            )));
        };
        Ok(Self {
            duckdb_version: Cow::Borrowed(found),
            storage_version,
            manually_set: true,
        })
    }

    /// Targets the storage version of an attached database (`FromIndex`).
    pub fn from_index(storage_version: StorageVersion) -> Self {
        Self {
            duckdb_version: Cow::Borrowed(storage_version.version_string().unwrap_or("")),
            storage_version,
            manually_set: false,
        }
    }

    /// The newest format (`StorageCompatibility::Latest()`).
    pub fn latest() -> Self {
        Self {
            duckdb_version: Cow::Borrowed("latest"),
            storage_version: StorageVersion::LATEST,
            manually_set: false,
        }
    }

    /// Whether a property introduced in `property_version` may be written (`Compare`).
    pub fn supports(&self, property_version: StorageVersion) -> bool {
        property_version <= self.storage_version
    }

    /// Whether row-id gaps (a table's `next_row_id`) can be stored, since v2.0.0
    /// (`CanPersistRowIdGaps`).
    pub fn can_persist_row_id_gaps(&self) -> bool {
        self.supports(StorageVersion::V2_0_0)
    }
}

impl Default for StorageCompatibility {
    /// The version DuckDB targets unless configured otherwise (`Default()`): the default
    /// storage version, shown as `latest`.
    fn default() -> Self {
        Self {
            duckdb_version: Cow::Borrowed("latest"),
            storage_version: StorageVersion::DEFAULT,
            manually_set: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_resolve() {
        assert_eq!(
            StorageCompatibility::default().storage_version,
            StorageVersion::V2_0_0
        );
        assert_eq!(StorageCompatibility::latest().storage_version.raw(), 69);
        assert_eq!(StorageVersion::DEFAULT.raw(), 69);
        let v = StorageCompatibility::from_version_name("v1.2.0").unwrap();
        assert_eq!(v.storage_version.raw(), 65);
        assert_eq!(
            StorageVersion::from_name("v0.9.0").map(StorageVersion::raw),
            Some(64)
        );
        let err = StorageCompatibility::from_version_name("v9").unwrap_err();
        assert!(
            err.raw_message()
                .starts_with("The version string 'v9' is not a known DuckDB version")
        );
        assert!(err.raw_message().ends_with("v1.5.6, v2.0.0, v2.0.1, latest"));
        assert_eq!(
            StorageCompatibility::from_version_name("")
                .unwrap_err()
                .raw_message(),
            "Version string can not be empty"
        );
    }

    #[test]
    fn names_follow_storage_info() {
        assert_eq!(StorageVersion::V1_0_0.name(true), "v1.0.0+");
        assert_eq!(StorageVersion::V1_0_0.name(false), "v1.0.0+");
        assert_eq!(StorageVersion::V1_4_4.name(true), "v1.4.0+");
        assert_eq!(StorageVersion::V2_0_1.name(false), "v2.0.0");
        assert_eq!(StorageVersion::from_raw(70).name(false), "--UNKNOWN--");
        assert_eq!(StorageVersion::from_raw(64).version_string().unwrap(), "v0.9.0");
        assert_eq!(StorageVersion::from_raw(69).version_string().unwrap(), "v2.0.0");
        assert_eq!(
            duckdb_versions(StorageVersion::from_raw(33)),
            "v0.3.3, v0.3.4, v0.3.5 or v0.4.0"
        );
        assert_eq!(
            duckdb_versions(StorageVersion::V2_0_0),
            "v2.0.0, v2.0.1 or latest"
        );
        assert_eq!(serialization_version_deprecated("v1.5.0"), 7);
        assert_eq!(serialization_version_deprecated("v2.0.0"), 8);
        assert_eq!(serialization_version_deprecated("v0.9.0"), 1);
        assert_eq!(serialization_version_deprecated("v9"), u64::MAX);
    }
}
