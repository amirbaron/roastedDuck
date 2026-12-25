//! DuckDB's `C_STRUCT` extension initialization through the existing public C API.
use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use libloading::Library;
use roastedduck::external_extensions::{InstallRequest, InstallValidation, LoadRequest};
use roastedduck::{Database, Error, ErrorKind, Result};
use roastedduck_common::{ByteString, byte_format};
use roastedduck_function::cast::ValueCast;
use rsa::{Pkcs1v15Sign, PublicKey, pkcs8::DecodePublicKey};
use sha2::{Digest, Sha256};

use crate::extension_api::EXTENSION_API_V1;
use crate::open::{DatabaseWrapper, DuckdbDatabase};

#[derive(Debug)]
struct Metadata {
    magic: Vec<u8>,
    platform: Vec<u8>,
    api_version: Vec<u8>,
    version: ByteString,
    abi: Vec<u8>,
}

impl Metadata {
    /// DuckDB 2.0's `UsesCAPIV2`. The previously unstable v1 tail is stable
    /// as of v1.5.6. An engine-pinned extension now uses the v2 calling convention.
    fn uses_c_api_v2(&self) -> bool {
        self.abi == b"C_STRUCT_UNSTABLE"
            || (self.abi == b"C_STRUCT"
                && semver(&self.api_version).is_some_and(|(major, _, _)| major == CAPI_V2_VERSION.0))
    }
}

fn io_error(error: &std::io::Error) -> Error {
    Error::new(ErrorKind::Io, error.to_string())
}
fn setting(db: &Database, name: &str) -> bool {
    db.global_setting(name)
        .or_else(|| {
            db.config()
                .options
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        })
        .and_then(|value| value.default_cast_as(&roastedduck::LogicalType::BOOLEAN).ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}
fn semver(version: &[u8]) -> Option<(u64, u64, u64)> {
    let text = std::str::from_utf8(version).ok()?.strip_prefix('v')?;
    let parts: Vec<_> = text.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}
/// The C API v1 version extensions may be built against at most
/// (`DUCKDB_EXTENSION_API_VERSION_MAJOR/MINOR/PATCH`; 2.0 keeps v1 at `v1.5.6`).
const CAPI_V1_VERSION: (u64, u64, u64) = (1, 5, 6);
/// `DUCKDB_EXTENSION_API_V2_VERSION_MAJOR/MINOR/PATCH`.
const CAPI_V2_VERSION: (u64, u64, u64) = (2, 0, 0);
/// The version CPP and `C_STRUCT_UNSTABLE` extensions must be built for exactly
/// (`ExtensionHelper::GetVersionDirectoryName`).
const ENGINE_VERSION: &str = roastedduck_common::LIBRARY_VERSION;

/// The extensions the engine implements itself, with the version in the metadata of the
/// file DuckDB publishes for them: the commit each one is ported from, or the engine's
/// version for those of DuckDB's own source tree. `LOAD` of such a file loads the port.
const PORTED_EXTENSIONS: [(&str, &str); 15] = [
    ("autocomplete", ENGINE_VERSION),
    ("avro", "4176191c96"),
    ("aws", "9ba41b09a0"),
    ("azure", "bf93a0af8f"),
    ("excel", "81bb84b115"),
    ("fts", "623ee80e0b"),
    ("httpfs", "f71cfdb4bf"),
    ("icu", ENGINE_VERSION),
    ("json", ENGINE_VERSION),
    ("parquet", ENGINE_VERSION),
    ("postgres_scanner", "8b9d0bbe8d"),
    ("quack", "3bc63c01f8"),
    ("tpcds", ENGINE_VERSION),
    ("tpch", ENGINE_VERSION),
    ("vss", "3685131eac"),
];

/// The name of the port that stands in for the extension file `name` with `meta`: the
/// file's machine code is neither opened nor run.
fn ported_extension(name: &[u8], meta: &Metadata) -> Option<&'static str> {
    if meta.magic != b"4"
        || !matches!(meta.abi.as_slice(), b"CPP" | b"C_STRUCT_UNSTABLE")
        || meta.api_version != ENGINE_VERSION.as_bytes()
        || meta.platform != roastedduck::external_extensions::platform().as_bytes()
    {
        return None;
    }
    PORTED_EXTENSIONS
        .iter()
        .find(|(ported, version)| name == ported.as_bytes() && meta.version == *version)
        .map(|(ported, _)| *ported)
}

/// `VersioningUtils::IsSupportedCAPIVersion`.
fn supported_capi_version(major: u64, minor: u64, patch: u64) -> bool {
    let (max_minor, max_patch) = if major == CAPI_V1_VERSION.0 {
        (CAPI_V1_VERSION.1, CAPI_V1_VERSION.2)
    } else if major == CAPI_V2_VERSION.0 {
        (CAPI_V2_VERSION.1, CAPI_V2_VERSION.2)
    } else {
        return false;
    };
    (minor, patch) <= (max_minor, max_patch)
}
/// The check of `get_api` for C API v1 extensions: the major version must be 1.
fn supported(version: &[u8]) -> bool {
    semver(version).is_some_and(|(major, minor, patch)| {
        major == CAPI_V1_VERSION.0 && supported_capi_version(major, minor, patch)
    })
}
fn pretty(bytes: &[u8]) -> String {
    let mut result = String::new();
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"_- .".contains(&b) {
            result.push(char::from(b));
        } else {
            result.push_str("\\x");
            result.push(char::from(b"0123456789abcdef"[usize::from(b >> 4)]));
            result.push(char::from(b"0123456789abcdef"[usize::from(b & 15)]));
        }
    }
    result
}
fn metadata(file: &mut File, filename: &[u8]) -> Result<Metadata> {
    if file.metadata().map_err(|error| io_error(&error))?.len() < 512 {
        return Err(Error::invalid_input(byte_format!(
            "File '{filename}' is not a DuckDB extension. Valid DuckDB extensions must be at least 512 bytes"
        )));
    }
    file.seek(SeekFrom::End(-512)).map_err(|error| io_error(&error))?;
    let mut footer = [0; 512];
    file.read_exact(&mut footer).map_err(|error| io_error(&error))?;
    let field = |index: usize| {
        let value = &footer[index * 32..(index + 1) * 32];
        value[..value.iter().rposition(|b| *b != 0).map_or(0, |p| p + 1)].to_vec()
    };
    Ok(Metadata {
        magic: field(7),
        platform: field(6),
        api_version: field(5),
        version: field(4).into(),
        abi: field(3),
    })
}
fn mismatch(meta: &Metadata) -> Result<ByteString> {
    if meta.magic != b"4" {
        return Ok(
            "The file is not a DuckDB extension. The metadata at the end of the file is invalid".into(),
        );
    }
    let mut result = ByteString::new();
    match meta.abi.as_slice() {
        b"C_STRUCT" => match semver(&meta.api_version) {
            None => {
                result = byte_format!(
                    "The file was built for DuckDB C API version '{}', which failed to parse as a recognized version string",
                    meta.api_version
                );
            }
            Some((major, _, _)) if major != CAPI_V1_VERSION.0 && major != CAPI_V2_VERSION.0 => {
                // Special case where the extension is built for a completely unsupported API
                result = byte_format!(
                    "The file was built for DuckDB C API version '{}', but we can only load extensions built for DuckDB C API 'v{}.x.y' or 'v{}.x.y'.",
                    meta.api_version,
                    CAPI_V1_VERSION.0,
                    CAPI_V2_VERSION.0
                );
            }
            Some((major, _, _)) if major == CAPI_V2_VERSION.0 => {
                // no V2 function is stable yet, so a V2 extension loads only when pinned to this DuckDB version
                result = byte_format!(
                    "The file was built for DuckDB C API version '{}', but the V2 C API has no stable surface yet: only V2 extensions built specifically for this version of DuckDB can be loaded.",
                    meta.api_version
                );
            }
            Some((major, minor, patch)) if !supported_capi_version(major, minor, patch) => {
                let (_, max_minor, max_patch) = CAPI_V1_VERSION;
                result = byte_format!(
                    "The file was built for DuckDB C API version '{}', but we can only load extensions built for DuckDB C API 'v{major}.{max_minor}.{max_patch}' and lower.",
                    meta.api_version
                );
            }
            _ => {}
        },
        b"C_STRUCT_UNSTABLE" | b"CPP" | b"" => {
            if meta.api_version != ENGINE_VERSION.as_bytes() {
                result = byte_format!(
                    "The file was built specifically for DuckDB version '{}' and can only be loaded with that version of DuckDB. (this version of DuckDB is '{ENGINE_VERSION}')",
                    pretty(&meta.api_version)
                );
            }
        }
        _ => {
            return Err(Error::internal(byte_format!(
                "Unknown ABI type for extension: '{}'",
                meta.abi
            )));
        }
    }
    let platform = roastedduck::external_extensions::platform();
    if meta.platform != platform.as_bytes() {
        result.push_bytes(if result.is_empty() { "T" } else { " Also, t" });
        result.push_bytes(byte_format!("he file was built for the platform '{}', but we can only load extensions built for platform '{platform}'.", pretty(&meta.platform)));
    }
    Ok(result)
}

/// `CheckKnownSignatures`: the index of the first trusted key (PEM) whose signature the file
/// carries. The digest hashes independent 1MiB chunks, then their raw SHA256 digests, as C++
/// does.
fn signing_key<'a>(file: &mut File, keys: impl IntoIterator<Item = &'a str>) -> Result<Option<usize>> {
    let length = file.metadata().map_err(|error| io_error(&error))?.len() - 256;
    file.seek(SeekFrom::Start(0)).map_err(|error| io_error(&error))?;
    let mut remaining = length;
    let mut outer = Sha256::new();
    let mut buffer = [0; 8192];
    while remaining > 0 {
        let mut chunk = remaining.min(1024 * 1024);
        let mut inner = Sha256::new();
        while chunk > 0 {
            let amount =
                usize::try_from(chunk.min(8192)).map_err(|_| Error::internal("extension chunk size"))?;
            file.read_exact(&mut buffer[..amount])
                .map_err(|error| io_error(&error))?;
            inner.update(&buffer[..amount]);
            chunk -= amount as u64;
            remaining -= amount as u64;
        }
        outer.update(inner.finalize());
    }
    let digest = outer.finalize();
    let mut signature = [0; 256];
    file.read_exact(&mut signature)
        .map_err(|error| io_error(&error))?;
    Ok(keys.into_iter().position(|pem| {
        PublicKey::from_public_key_pem(pem.trim()).is_ok_and(|key| {
            key.verify(Pkcs1v15Sign::new::<rsa::sha2::Sha256>(), &digest, &signature)
                .is_ok()
        })
    }))
}

#[derive(Debug)]
struct LoadContext {
    _database: Box<DatabaseWrapper>,
    handle: DuckdbDatabase,
    error: Mutex<Option<(ErrorKind, ByteString)>>,
}
#[repr(C)]
struct Access {
    set_error: unsafe extern "C" fn(*mut c_void, *const c_char),
    get_database: unsafe extern "C" fn(*mut c_void) -> *mut DuckdbDatabase,
    get_api: unsafe extern "C" fn(*mut c_void, *const c_char) -> *const c_void,
}
type Init = unsafe extern "C" fn(*mut c_void, *mut Access) -> bool;

unsafe extern "C" fn set_error(info: *mut c_void, error: *const c_char) {
    let _ = crate::helper::catch(|| {
        // SAFETY: info is the live initialization context, supplied by this adapter.
        if let Some(context) = unsafe { info.cast::<LoadContext>().as_ref() } {
            let error = if error.is_null() {
                (
                    ErrorKind::UnknownType,
                    ByteString::from(
                        "Extension has indicated an error occurred during initialization, but did not set an error message.",
                    ),
                )
            } else {
                // SAFETY: the extension supplies a C string for the duration of this call.
                (
                    ErrorKind::Invalid,
                    ByteString::from(unsafe { CStr::from_ptr(error) }.to_bytes()),
                )
            };
            *context.error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        }
        Ok(())
    });
}
unsafe extern "C" fn get_database(info: *mut c_void) -> *mut DuckdbDatabase {
    // SAFETY: info is the context supplied to the initializer; its borrowed handle
    // remains stable until initialization returns. The extension must not close it.
    unsafe { info.cast::<LoadContext>().as_ref() }.map_or(std::ptr::null_mut(), |context| {
        (&raw const context.handle).cast_mut()
    })
}
unsafe extern "C" fn get_api(info: *mut c_void, version: *const c_char) -> *const c_void {
    let result = crate::helper::catch(|| {
        // SAFETY: the initializer only receives our live context pointer.
        let Some(context) = (unsafe { info.cast::<LoadContext>().as_ref() }) else {
            return Ok(std::ptr::null());
        };
        // SAFETY: a non-null version is a C string for this callback.
        let version = if version.is_null() {
            &b""[..]
        } else {
            unsafe { CStr::from_ptr(version) }.to_bytes()
        };
        if !supported(version) {
            *context.error.lock().unwrap_or_else(PoisonError::into_inner) = Some((
                ErrorKind::UnknownType,
                byte_format!(
                    "Unsupported C CAPI version detected during extension initialization: {version}"
                ),
            ));
            return Ok(std::ptr::null());
        }
        Ok((&raw const EXTENSION_API_V1).cast::<c_void>())
    });
    result.unwrap_or(std::ptr::null())
}

// C++ never dlcloses successful extension code. Keep one module lease per native
// path so callbacks/results cannot outlive their machine code, even after an init
// error partially registered a function. This holds no query/table data.
static LIBRARIES: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Library>>>> = OnceLock::new();
fn open_library(path: &Path) -> Result<Arc<Library>> {
    let libraries = LIBRARIES.get_or_init(Mutex::default);
    if let Some(library) = libraries
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(path)
        .cloned()
    {
        return Ok(library);
    }
    // SAFETY: loading native code is explicitly authorized by LOAD and validated
    // metadata/signature policy; the code has the same trust as a C++ extension.
    #[cfg(unix)]
    let opened = unsafe {
        libloading::os::unix::Library::open(
            Some(path),
            libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_LOCAL,
        )
    }
    .map(Library::from);
    #[cfg(not(unix))]
    let opened = unsafe { Library::new(path) };
    let library = Arc::new(opened.map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?);
    Ok(Arc::clone(
        libraries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(path.into())
            .or_insert(library),
    ))
}

/// Loads the file the engine resolved (`TryInitialLoad` from the footer on, and
/// `LoadExternalExtensionInternal`): checks its metadata and its signature against the keys
/// the engine trusts for its origin, then initializes it.
pub(crate) fn load(database: &Database, request: &LoadRequest<'_>) -> Result<()> {
    let LoadRequest {
        filename,
        requested,
        alias,
        direct,
        trusted_keys,
        unsigned_error,
    } = *request;
    let path = roastedduck_common::native_file_path(filename)?;
    let basename = path
        .file_stem()
        .ok_or_else(|| Error::invalid_input("Extension path has no name"))?;
    let name = basename.as_encoded_bytes();
    let state = database.external_extensions();
    let lock = state.initialization_lock(alias.unwrap_or(name));
    let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    if state.check_loaded(name, alias)? {
        return Ok(());
    }
    let mut file = File::open(&path).map_err(|error| io_error(&error))?;
    let meta = metadata(&mut file, filename)?;
    let ported = ported_extension(name, &meta);
    let error = mismatch(&meta)?;
    let unsigned = setting(database, "allow_unsigned_extensions");
    if (!unsigned || !setting(database, "allow_extensions_metadata_mismatch")) && !error.is_empty() {
        return Err(Error::invalid_input(byte_format!(
            "Failed to load '{requested}', {error}"
        )));
    }
    if !unsigned && signing_key(&mut file, trusted_keys.iter().map(AsRef::as_ref))?.is_none() {
        return Err(Error::new_bytes(ErrorKind::Io, unsigned_error.to_vec()));
    }
    if let Some(ported) = ported {
        if !direct {
            roastedduck::external_extensions::validate_installed_metadata(filename, name, &meta.version)?;
        }
        database.load_extension(ported)?;
        state.finish_load(roastedduck::external_extensions::ExternalExtensionRecord {
            name: name.into(),
            alias: alias.map(Into::into),
            version: meta.version,
            path: filename.into(),
        });
        return Ok(());
    }
    // The same metadata and signature checks apply to private C++ binaries.
    // Do not open them or cast their entrypoint to a C function.
    if matches!(meta.abi.as_slice(), b"CPP" | b"") {
        return Err(Error::not_implemented(byte_format!(
            "loading the extension file \"{filename}\""
        )));
    }
    if !matches!(meta.abi.as_slice(), b"C_STRUCT" | b"C_STRUCT_UNSTABLE") {
        return Err(Error::internal("Unknown ABI type for extension"));
    }
    let library = open_library(&path)?;
    if !direct {
        roastedduck::external_extensions::validate_installed_metadata(filename, name, &meta.version)?;
    }
    if meta.uses_c_api_v2() {
        let symbol = CString::new(byte_format!("{name}_init_c_api_v2").as_bytes())
            .map_err(|_| Error::invalid_input("NUL in extension entrypoint"))?;
        // SAFETY: check only whether the symbol exists. A v2 entrypoint needs
        // its own handle, context, error slot and API table. Never call it as Init.
        if unsafe { library.get::<*const c_void>(symbol.as_bytes_with_nul()) }.is_err() {
            return Err(Error::new_bytes(
                ErrorKind::Io,
                byte_format!(
                    "File \"{filename}\" did not contain function \"{name}_init_c_api_v2\". Extensions built against the unstable C API, or against C API v2.x.y, must use the entrypoint from duckdb_extension_v2.h. To keep using the V1 C API, pin it with build_loadable_extension_capi({name} 1 5 6 ...), which provides \"{name}_init_c_api\" instead."
                ),
            ));
        }
        return Err(Error::not_implemented(byte_format!(
            "initializing C API v2 extension \"{filename}\""
        )));
    }
    let symbol = CString::new(byte_format!("{name}_init_c_api").as_bytes())
        .map_err(|_| Error::invalid_input("NUL in extension entrypoint"))?;
    // SAFETY: the selected C_STRUCT entrypoint has the public header's signature.
    let initialize = unsafe { library.get::<Init>(symbol.as_bytes_with_nul()) }.map_err(|error| {
        Error::new(
            ErrorKind::Io,
            format!(
                "File \"{}\" did not contain function \"{}\": {error}",
                path.display(),
                symbol.to_string_lossy()
            ),
        )
    })?;
    let mut wrapper = Box::new(DatabaseWrapper {
        database: Arc::new(database.clone()),
    });
    let handle = &raw mut *wrapper;
    let mut context = Box::new(LoadContext {
        _database: wrapper,
        handle,
        error: Mutex::new(None),
    });
    let mut access = Access {
        set_error,
        get_database,
        get_api,
    };
    // SAFETY: all access callbacks and their borrowed database remain valid for the
    // synchronous initializer; the module lease is retained for registered callbacks.
    let initialized = unsafe { initialize((&raw mut *context).cast(), &raw mut access) };
    let error = context
        .error
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    if let Some((kind, error)) = error {
        return Err(Error::new_bytes(
            kind,
            byte_format!("An error was thrown during initialization of the extension '{requested}': {error}"),
        ));
    }
    if !initialized {
        return Err(Error::new_bytes(
            ErrorKind::Fatal,
            byte_format!(
                "Extension '{filename}' failed to initialize but did not return an error. This indicates an error in the extension: C API extensions should return a boolean `true` to indicate successful initialization. This means that the Extension may be partially initialized resulting in an inconsistent state of DuckDB."
            ),
        ));
    }
    state.finish_load(roastedduck::external_extensions::ExternalExtensionRecord {
        name: name.into(),
        alias: alias.map(Into::into),
        version: meta.version,
        path: filename.into(),
    });
    Ok(())
}

/// Validate install bytes without executing any initializer or opening its code
/// (`CheckExtensionMetadataOnInstall` and `WriteExtensionFileToDisk`): the signature must be
/// one of the keys trusted for the repository the extension comes from.
pub(crate) fn validate_install(
    database: &Database,
    request: &InstallRequest<'_>,
) -> Result<InstallValidation> {
    let InstallRequest {
        filename,
        name,
        trusted_keys,
    } = *request;
    let mut file =
        File::open(roastedduck_common::native_file_path(filename)?).map_err(|error| io_error(&error))?;
    if file.metadata().map_err(|error| io_error(&error))?.len() < 512 {
        return Err(Error::new_bytes(
            ErrorKind::Io,
            byte_format!("Failed to install '{name}', file too small to be a valid DuckDB extension!"),
        ));
    }
    let meta = metadata(&mut file, filename)?;
    let error = mismatch(&meta)?;
    if !error.is_empty() && !setting(database, "allow_extensions_metadata_mismatch") {
        return Err(Error::new_bytes(
            ErrorKind::Io,
            byte_format!("Failed to install '{name}'\n{error}"),
        ));
    }
    let mut signing = None;
    if !setting(database, "allow_unsigned_extensions") {
        signing = signing_key(&mut file, trusted_keys.iter().map(AsRef::as_ref))?;
        if signing.is_none() {
            return Err(Error::new(
                ErrorKind::Io,
                "Attempting to install an extension file that doesn't have a valid signature, see https://duckdb.org/docs/current/operations_manual/securing_duckdb/securing_extensions",
            ));
        }
    }
    Ok(InstallValidation {
        version: meta.version,
        signing_key: signing,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    const TEST_PUBLIC_KEY: &str = include_str!("../tests/data/extension-test-public.pem");

    #[test]
    fn ported_versions_are_the_pinned_commits() {
        let extensions = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../extensions");
        for (name, version) in PORTED_EXTENSIONS {
            if version == ENGINE_VERSION {
                continue;
            }
            let pinned = ["extension.toml", "upstream.json"].iter().any(|file| {
                std::fs::read_to_string(extensions.join(name).join(file))
                    .is_ok_and(|pin| pin.contains(&format!("\"{version}")))
            });
            assert!(pinned, "{name} is not ported from {version}");
        }
    }

    #[test]
    fn only_the_ported_version_of_a_file_is_replaced() {
        let meta = |version: &str, api_version: &str| Metadata {
            magic: b"4".to_vec(),
            platform: roastedduck::external_extensions::platform().as_bytes().to_vec(),
            api_version: api_version.as_bytes().to_vec(),
            version: version.into(),
            abi: b"CPP".to_vec(),
        };
        assert_eq!(
            ported_extension(b"httpfs", &meta("f71cfdb4bf", ENGINE_VERSION)),
            Some("httpfs")
        );
        assert_eq!(
            ported_extension(b"icu", &meta(ENGINE_VERSION, ENGINE_VERSION)),
            Some("icu")
        );
        assert_eq!(
            ported_extension(b"httpfs", &meta("4bc690d", ENGINE_VERSION)),
            None
        );
        assert_eq!(ported_extension(b"httpfs", &meta("f71cfdb4bf", "v1.5.6")), None);
        assert_eq!(
            ported_extension(b"aws", &meta("f71cfdb4bf", ENGINE_VERSION)),
            None
        );
        assert_eq!(
            ported_extension(b"spatial", &meta("f71cfdb4bf", ENGINE_VERSION)),
            None
        );
    }

    #[test]
    fn reference_version_negotiation_limits() {
        for version in [b"v1.0.0".as_slice(), b"v1.2.0", b"v1.4.999", b"v1.5.6"] {
            assert!(supported(version));
        }
        assert!(supported_capi_version(2, 0, 0));
        assert!(!supported_capi_version(2, 0, 1));
        assert!(!supported_capi_version(3, 0, 0));
        for version in [
            b"v0.9.0".as_slice(),
            b"v2.0.0",
            b"v1.5.7",
            b"v1.6.0",
            b"1.5.6",
            b"v1.5",
            b"v1.5.6.0",
        ] {
            assert!(!supported(version));
        }
    }

    #[test]
    fn independent_openssl_signatures_chunk_boundaries_and_tampering() -> Result<()> {
        let cases: [(usize, &[u8]); 2] = [
            (
                1024 * 1024 - 256,
                include_bytes!("../tests/data/extension-case1.sig"),
            ),
            (
                1024 * 1024 + 129,
                include_bytes!("../tests/data/extension-case2.sig"),
            ),
        ];
        for (size, signature) in cases {
            let path = std::env::temp_dir().join(format!(
                "roastedduck-extension-signature-{}-{size}",
                std::process::id()
            ));
            let mut bytes = vec![b'x'; size];
            for field in [
                b"".as_slice(),
                b"",
                b"",
                b"C_STRUCT",
                b"0.0.1",
                b"v1.2.0",
                b"linux_amd64",
                b"4",
            ] {
                let mut padded = [0; 32];
                padded[..field.len()].copy_from_slice(field);
                bytes.extend_from_slice(&padded);
            }
            bytes.extend_from_slice(signature);
            let mut file = File::create(&path).map_err(|error| io_error(&error))?;
            file.write_all(&bytes).map_err(|error| io_error(&error))?;
            drop(file);
            let mut file = File::open(&path).map_err(|error| io_error(&error))?;
            assert_eq!(signing_key(&mut file, [TEST_PUBLIC_KEY])?, Some(0));
            // Found among other keys, at its own position.
            let mut keys: Vec<&str> = roastedduck::external_extensions::public_keys(false).collect();
            keys.push(TEST_PUBLIC_KEY);
            assert_eq!(
                signing_key(&mut file, keys.iter().copied())?,
                Some(keys.len() - 1)
            );
            assert_eq!(
                signing_key(&mut file, roastedduck::external_extensions::public_keys(true))?,
                None,
                "Synthetic test key must never be a production trust anchor"
            );
            bytes[0] ^= 1;
            std::fs::write(&path, &bytes).map_err(|error| io_error(&error))?;
            let mut file = File::open(&path).map_err(|error| io_error(&error))?;
            assert_eq!(signing_key(&mut file, [TEST_PUBLIC_KEY])?, None);
            bytes[0] ^= 1;
            let last = bytes.len() - 1;
            bytes[last] ^= 1;
            std::fs::write(&path, &bytes).map_err(|error| io_error(&error))?;
            let mut file = File::open(&path).map_err(|error| io_error(&error))?;
            assert_eq!(signing_key(&mut file, [TEST_PUBLIC_KEY])?, None);
            std::fs::remove_file(path).map_err(|error| io_error(&error))?;
        }
        Ok(())
    }
}
