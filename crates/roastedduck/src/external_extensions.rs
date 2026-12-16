//! Safe boundary between the engine and the embedding's C extension ABI adapter.
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use roastedduck_common::{ByteString, Error, Result};

use crate::Database;

/// A successfully initialized external extension, distinct from a linked builtin.
#[derive(Clone, Debug)]
pub struct ExternalExtensionRecord {
    pub name: ByteString,
    pub version: ByteString,
    /// The file it was loaded from (`ExtensionInfo::file_path`), which tells
    /// `duckdb_extensions()` which installed copy it is.
    pub path: ByteString,
}

/// Per-database initialization locks and loaded metadata. No query data is cached.
#[derive(Debug, Default)]
pub struct ExternalExtensionState {
    loaded: Mutex<BTreeMap<ByteString, ExternalExtensionRecord>>,
    locks: Mutex<BTreeMap<ByteString, Arc<Mutex<()>>>>,
}

impl ExternalExtensionState {
    pub fn records(&self) -> Vec<ExternalExtensionRecord> {
        self.loaded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .cloned()
            .collect()
    }
    pub fn contains(&self, name: &[u8]) -> bool {
        self.loaded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(name)
    }
    pub fn initialization_lock(&self, name: &[u8]) -> Arc<Mutex<()>> {
        Arc::clone(
            self.locks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(name.into())
                .or_default(),
        )
    }
    pub fn finish_load(&self, record: ExternalExtensionRecord) {
        self.loaded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(record.name.clone(), record);
    }
}

/// A load the engine resolved (`ExtensionHelper::TryInitialLoad`): which file, and what its
/// signature is checked against.
#[derive(Debug)]
pub struct LoadRequest<'a> {
    /// The extension file.
    pub filename: &'a [u8],
    /// The extension as the statement names it.
    pub requested: &'a [u8],
    /// A file loaded by its path: it has no install info.
    pub direct: bool,
    /// `GetTrustedPublicKeys` of the origin the signature is trusted for, in PEM form.
    pub trusted_keys: &'a [Cow<'static, str>],
    /// The error of a missing or invalid signature (an IO Error).
    pub unsigned_error: &'a [u8],
}

/// An install the engine resolved (`WriteExtensionFileToDisk`): the downloaded file, and the
/// keys of the repository it comes from.
#[derive(Debug)]
pub struct InstallRequest<'a> {
    /// The staged file.
    pub filename: &'a [u8],
    /// The extension's name.
    pub name: &'a [u8],
    /// `GetTrustedPublicKeys` of the repository's type and name, in PEM form.
    pub trusted_keys: &'a [Cow<'static, str>],
}

/// What an install check found.
#[derive(Debug)]
pub struct InstallValidation {
    /// The extension version of the file's footer.
    pub version: ByteString,
    /// The index in [`InstallRequest::trusted_keys`] of the key that signed the file (none
    /// when signatures are not checked).
    pub signing_key: Option<usize>,
}

/// The adapter owns native ABI details; the engine does not depend on its C API crate.
pub type ExternalExtensionLoader = fn(&Database, &LoadRequest<'_>) -> Result<()>;
pub type ExternalExtensionInstallValidator = fn(&Database, &InstallRequest<'_>) -> Result<InstallValidation>;
static LOADER: OnceLock<ExternalExtensionLoader> = OnceLock::new();
static INSTALL_VALIDATOR: OnceLock<ExternalExtensionInstallValidator> = OnceLock::new();
pub const EXTERNAL_EXTENSIONS_KEY: &str = "roastedduck.external_extensions";

/// Called once by an embedding that supplies the public C extension API.
pub fn register_external_extension_loader(loader: ExternalExtensionLoader) {
    LOADER.get_or_init(|| loader);
}

pub fn register_extension_install_validator(validator: ExternalExtensionInstallValidator) {
    INSTALL_VALIDATOR.get_or_init(|| validator);
}

pub(crate) fn validate_install(
    database: &Database,
    request: &InstallRequest<'_>,
) -> Result<InstallValidation> {
    let validator = INSTALL_VALIDATOR.get().ok_or_else(|| {
        Error::not_implemented(roastedduck_common::byte_format!(
            "installing the extension file \"{}\"",
            request.filename
        ))
    })?;
    validator(database, request)
}

pub(crate) fn load(database: &Database, request: &LoadRequest<'_>) -> Result<()> {
    let Some(loader) = LOADER.get() else {
        return Err(Error::not_implemented(roastedduck_common::byte_format!(
            "loading the extension file \"{}\"",
            request.filename
        )));
    };
    let result = loader(database, request);
    if let Err(error) = &result
        && error.kind() == roastedduck_common::ErrorKind::Fatal
    {
        database.invalidate_external_extension(error.raw_message_bytes());
    }
    result
}

/// Native extension platform identifier, shared with metadata and installation paths.
pub fn platform() -> &'static str {
    crate::extensions::platform()
}

/// Check an installed file's recorded version before initializing its native code.
pub fn validate_installed_metadata(filename: &[u8], name: &[u8], version: &[u8]) -> Result<()> {
    crate::extensions::validate_installed_metadata(filename, name, version)
}

/// `ExtensionHelper::GetPublicKeys`: DuckDB's core signing keys and, with `allow_community`,
/// the community repository's.
pub fn public_keys(allow_community: bool) -> impl Iterator<Item = &'static str> {
    crate::extension_keys::CORE_KEYS.iter().copied().chain(
        crate::extension_keys::COMMUNITY_KEYS
            .iter()
            .copied()
            .filter(move |_| allow_community),
    )
}
