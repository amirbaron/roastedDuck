//! DuckDB's serialization spec format (`src/include/duckdb/storage/serialization/*.json`),
//! as consumed by `scripts/generate_serialization.py`.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use crate::Result;

/// One class entry of a spec file. Every key is declared (`deny_unknown_fields`) so that
/// new spec features are noticed; C++-only keys (`includes`, `pointer_type`, ...) are
/// parsed but have no Rust meaning.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
pub struct SpecClass {
    pub class: String,
    /// Present on hierarchy roots: the member whose value selects the subclass.
    pub class_type: Option<String>,
    pub base: Option<String>,
    /// The `class_type` value(s) of the base that select this subclass.
    #[serde(rename = "enum")]
    pub enum_values: Option<OneOrMany>,
    #[serde(default)]
    pub members: Vec<SpecMember>,
    pub pointer_type: Option<String>,
    pub constructor: Option<Vec<String>>,
    pub constructor_method: Option<String>,
    #[serde(default)]
    pub custom_implementation: bool,
    pub custom_switch_code: Option<String>,
    pub return_type: Option<String>,
    #[serde(default)]
    pub set_parameters: Vec<String>,
    #[serde(default)]
    pub includes: Vec<String>,
    pub finalize_deserialization: Option<Vec<String>>,
    /// Methods called on the result after deserialization, with the members passed to
    /// them (read into locals rather than assigned): `{"SetQualifiedName": [...]}`.
    #[serde(default)]
    pub methods: BTreeMap<String, Vec<String>>,
    /// The class writes its legacy form below this storage version when
    /// `UseLegacySerialization()` holds (hand-written in Rust).
    pub use_legacy_serialization: Option<String>,
    /// C++ only: generated `Equals`/`Hash`/`Children`/`Copy` (`generate_util.py`).
    #[serde(default)]
    pub functions: Vec<String>,
    /// C++ only: clang-tidy suppressions around the generated code.
    pub ignore_clang_tidy_rules: Option<serde_json::Value>,
}

/// A string or a list of strings.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    pub fn to_vec(&self) -> Vec<String> {
        match self {
            Self::One(value) => vec![value.clone()],
            Self::Many(values) => values.clone(),
        }
    }
}

/// One property of a class.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the boolean keys of the serialization specs"
)]
pub struct SpecMember {
    /// Absent on `serialize_skip` members, which are never (de)serialized.
    #[serde(default)]
    pub id: u16,
    pub name: String,
    #[serde(rename = "type")]
    pub cpp_type: String,
    pub property: Option<String>,
    pub serialize_property: Option<String>,
    pub deserialize_property: Option<String>,
    pub base: Option<String>,
    pub default: Option<serde_json::Value>,
    /// A default used when reading only (the property may be absent in older files); the
    /// writer still writes it unconditionally.
    pub deserialize_default: Option<serde_json::Value>,
    /// Read into a local that `finalize_deserialization` applies, not assigned.
    #[serde(default)]
    pub deserialize_skip_assign: bool,
    /// Only written below this storage version (a replacement property takes over).
    pub serialize_until: Option<String>,
    /// C++ condition that also writes a versioned property below its version.
    pub serialize_condition: Option<String>,
    /// The property is written exactly when `serialize_condition` holds.
    #[serde(default)]
    pub serialize_only_condition: bool,
    /// Written as a required property below this storage version, with a default from it.
    pub required_until: Option<String>,
    /// Never (de)serialized: only exists for the C++ `Equals`/`Hash`/`Copy` generation.
    #[serde(default)]
    pub serialize_skip: bool,
    pub status: Option<String>,
    pub version: Option<String>,
    /// C++ only (`generate_util.py`): equality, hashing and accessor annotations.
    #[serde(default)]
    pub equals_skip: bool,
    #[serde(default)]
    pub hash_skip: bool,
    pub accessor: Option<String>,
    pub accessor_mut: Option<String>,
    #[serde(default)]
    pub nullable: bool,
}

/// Whether a member is still written (`status` in the spec).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberStatus {
    /// Written and read.
    Existing,
    /// Read for backwards compatibility, no longer written.
    ReadOnly,
    /// Skipped when read, never written.
    Deleted,
}

impl SpecMember {
    pub fn status(&self) -> Result<MemberStatus> {
        match self.status.as_deref() {
            None | Some("existing") => Ok(MemberStatus::Existing),
            Some("read_only") => Ok(MemberStatus::ReadOnly),
            Some("deleted") => Ok(MemberStatus::Deleted),
            Some(other) => Err(format!("invalid status '{other}' on member '{}'", self.name).into()),
        }
    }
}

/// Reads one spec file.
pub fn read_spec_file(path: &Path) -> Result<Vec<SpecClass>> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()).into())
}

/// `src/storage/version_map.json`: release names → storage versions and (deprecated)
/// serialization versions.
#[derive(Debug, Clone)]
pub struct VersionMap {
    /// Release names and their storage versions (`storage.values`), in file order.
    pub storage: Vec<(String, u64)>,
    /// In file order, ending with `latest`.
    pub serialization: Vec<(String, u64)>,
}

fn read_values(json: &serde_json::Value, pointer: &str) -> Result<Vec<(String, u64)>> {
    let values = json
        .pointer(pointer)
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| format!("version_map.json: missing {pointer}"))?;
    values
        .iter()
        .map(|(name, version)| {
            version
                .as_u64()
                .map(|v| (name.clone(), v))
                .ok_or_else(|| format!("version_map.json: bad version for {name}").into())
        })
        .collect()
}

impl VersionMap {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let json: serde_json::Value = serde_json::from_str(&text)?;
        let storage = read_values(&json, "/storage/values")?;
        let serialization = read_values(&json, "/serialization/values")?;
        if serialization.last().map(|(name, _)| name.as_str()) != Some("latest") {
            return Err("version_map.json: serialization versions must end in 'latest'".into());
        }
        Ok(Self {
            storage,
            serialization,
        })
    }

    /// The serialization version a spec `version` string maps to, following
    /// `lookup_serialization_version`: unknown (unreleased) versions map to `latest`.
    pub fn lookup(&self, version: &str) -> u64 {
        let map: BTreeMap<&str, u64> = self.serialization.iter().map(|(n, v)| (n.as_str(), *v)).collect();
        map.get(version)
            .or_else(|| map.get("latest"))
            .copied()
            .unwrap_or(1)
    }

    /// The `StorageVersion` constant a spec `version` string names, following
    /// `version_string_to_storage_version_enum`: `v0.10.3` is `V0_10_3`, and a version
    /// missing from the serialization map is `LATEST`.
    pub fn storage_version_constant(&self, version: &str) -> String {
        if self.serialization.iter().any(|(name, _)| name == version) {
            to_enum_name(version)
        } else {
            "LATEST".to_owned()
        }
    }
}

/// `to_enum_name` of `scripts/generate_storage_info.py`: `v1.5.0` is `V1_5_0`.
pub fn to_enum_name(version_name: &str) -> String {
    version_name.to_uppercase().replace('.', "_")
}
