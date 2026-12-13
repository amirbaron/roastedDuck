//! Serialization options and the storage-compatibility target.

use crate::{StorageCompatibility, StorageVersion};

/// Options shared by all serializers (DuckDB's `SerializationOptions`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SerializationOptions {
    /// Write enums by name instead of by number (always on for JSON, off for binary).
    pub serialize_enum_as_string: bool,
    /// Write properties even when they hold their default value.
    pub serialize_default_values: bool,
    /// The storage version to target (`storage_compatibility`).
    pub compatibility: StorageCompatibility,
}

impl SerializationOptions {
    /// Whether a property introduced in storage version `version` may be written
    /// (DuckDB's `Serializer::ShouldSerialize`).
    pub fn should_serialize(&self, version: StorageVersion) -> bool {
        self.compatibility.supports(version)
    }
}
