//! Path handling of the local file system (DuckDB's `FileSystem::ExpandPath` and
//! `FileSystem::GetHomeDirectory`) and the file opener of the running statement.
//!
//! DuckDB hands the `ClientContext` to the file system as the `FileOpener`, which reads
//! settings such as `home_directory` and logs file operations to the connection's
//! loggers. Our readers do not see the connection, so the connection makes its function
//! state the opener of the thread running its statement ([`activate_opener`]).

use std::cell::RefCell;
use std::sync::Arc;

use crate::client::FunctionClient;

/// Engine-internal bridge for loading a filesystem's compiled-in provider.
pub trait FileSystemExtensionLoader: std::fmt::Debug + Send + Sync {
    fn load(&self, extension: &str) -> roastedduck_common::Result<bool>;
}

pub const EXTENSION_LOADER_KEY: &str = "roastedduck.filesystem_extension_loader";

#[derive(Debug)]
pub struct ExtensionLoader(pub Arc<dyn FileSystemExtensionLoader>);

/// `Catalog::AutoloadExtensionByConfigName` without its error: loads the bundled
/// extension that owns the setting `name` when known extensions may be autoloaded.
/// Returns whether an extension was loaded.
pub fn autoload_extension_by_setting(client: &FunctionClient, name: &str) -> roastedduck_common::Result<bool> {
    use crate::extension_entries::{EXTENSION_SETTINGS, can_autoload_extension, find_extension};
    let autoload = client
        .settings()
        .and_then(|settings| settings.current_setting("autoload_known_extensions").ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let Some(extension) = find_extension(name, EXTENSION_SETTINGS)
        .filter(|extension| autoload && can_autoload_extension(extension))
    else {
        return Ok(false);
    };
    match client
        .object_cache()
        .and_then(|cache| cache.get::<ExtensionLoader>(EXTENSION_LOADER_KEY))
    {
        Some(loader) => loader.0.load(extension),
        None => Ok(false),
    }
}

thread_local! {
    /// The function state of the connection whose statement this thread runs.
    static OPENER: RefCell<Option<Arc<FunctionClient>>> = const { RefCell::new(None) };
}

/// Restores the thread's previous opener when dropped.
#[derive(Debug)]
pub struct OpenerGuard {
    #[allow(clippy::option_option, reason = "the outer `None`: nothing was replaced")]
    previous: Option<Option<Arc<FunctionClient>>>,
}

impl Drop for OpenerGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take() {
            OPENER.with(|opener| *opener.borrow_mut() = previous);
        }
    }
}

/// Makes `client` the file opener of this thread until the guard is dropped.
pub fn activate_opener(client: Arc<FunctionClient>) -> OpenerGuard {
    OpenerGuard {
        previous: Some(OPENER.with(|opener| opener.borrow_mut().replace(client))),
    }
}

/// The file opener of the statement this thread runs, if any.
pub fn opener() -> Option<Arc<FunctionClient>> {
    OPENER.with(|opener| opener.borrow().clone())
}

/// A native local path at the operating-system boundary.
pub fn native_path(bytes: &[u8]) -> roastedduck_common::Result<std::path::PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(std::str::from_utf8(bytes)
            .map_err(|_| roastedduck_common::Error::invalid_input("Invalid UTF-8 in filesystem path"))?
            .into())
    }
}

/// Native `GetHomeDirectory`, including the OS environment's path bytes.
pub fn home_directory_bytes() -> roastedduck_common::ByteString {
    opener()
        .and_then(|client| client.settings())
        .and_then(|settings| settings.current_setting("home_directory").ok())
        .filter(|value| !value.is_null())
        .and_then(|value| value.to_varchar_bytes().ok())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(process_home)
}

fn process_home() -> roastedduck_common::ByteString {
    std::env::var_os("HOME").map_or_else(roastedduck_common::ByteString::new, |path| {
        path.as_encoded_bytes().into()
    })
}

fn file_url_offset_bytes(path: &[u8]) -> usize {
    let Some(rest) = path.strip_prefix(b"file:/") else {
        return 0;
    };
    if !rest.starts_with(b"/") {
        return 5;
    }
    if rest[1..].starts_with(b"/") {
        return 7;
    }
    if rest[1..].starts_with(b"localhost/") {
        return 16;
    }
    0
}
/// The local path a `file:/`, `file:///` or `file://localhost/` url names, as the local file
/// system reads it (`GetFileUrlOffset`); other paths as they are.
pub fn strip_file_url(path: &[u8]) -> &[u8] {
    &path[file_url_offset_bytes(path)..]
}
pub fn expand_path_bytes(path: &[u8]) -> roastedduck_common::ByteString {
    if let Some(rest) = path.strip_prefix(b"~") {
        return roastedduck_common::byte_format!("{}{rest}", home_directory_bytes());
    }
    path[file_url_offset_bytes(path)..].into()
}
/// Resolve a local reader path against the same opener used for permission
/// checks. The reader keeps the original name for diagnostics and output.
pub fn local_reader_path(path: &[u8]) -> roastedduck_common::Result<std::path::PathBuf> {
    if path.starts_with(b"~") {
        native_path(&expand_path_bytes(path))
    } else {
        native_path(strip_file_url(path))
    }
}

pub fn canonicalize_path_bytes(path: &[u8]) -> roastedduck_common::ByteString {
    use roastedduck_common::ByteString;
    if REMOTE_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix.as_bytes()))
    {
        return path.into();
    }
    // StringUtil::Split(string,string) falls back to the whole input when every
    // component is empty (e.g. "/"), unlike the char-delimiter overload.
    let mut elements: Vec<&[u8]> = path
        .split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
        .collect();
    if elements.is_empty() {
        elements.push(path);
    }
    let mut stack = Vec::new();
    for part in elements {
        match part {
            b"" | b"." => {}
            b".." => {
                stack.pop();
            }
            part => stack.push(part),
        }
    }
    let mut out = if path.starts_with(b"/") {
        ByteString::from(b"/")
    } else {
        ByteString::new()
    };
    out.push_bytes(ByteString::join(&stack, b"/"));
    out
}
pub fn canonicalize_local_path_bytes(input: &[u8]) -> roastedduck_common::ByteString {
    use roastedduck_common::{ByteString, byte_format};
    let mut path = expand_path_bytes(input);
    if !path.starts_with(b"/") && !path.starts_with(b"file:/") {
        let cwd = std::env::current_dir().map_or_else(
            |_| ByteString::new(),
            |path| path.as_os_str().as_encoded_bytes().into(),
        );
        path = byte_format!("{cwd}/{path}");
    }
    let mut current = path.clone();
    let mut remainder = ByteString::new();
    let mut dots = 0;
    while !current.is_empty() {
        if dots == 0
            && let Ok(local) = native_path(current.split(|byte| *byte == 0).next().unwrap_or_default())
            && let Ok(resolved) = std::fs::canonicalize(local)
        {
            let resolved = resolved.as_os_str().as_encoded_bytes();
            if remainder.is_empty() {
                return resolved.into();
            }
            return if resolved.ends_with(b"/") {
                byte_format!("{resolved}{remainder}")
            } else {
                byte_format!("{resolved}/{remainder}")
            };
        }
        let Some(sep) = current.iter().rposition(|byte| *byte == b'/') else {
            break;
        };
        let part = &current[sep + 1..];
        if part == b".." {
            dots += 1;
        } else if !part.is_empty() && part != b"." {
            if dots > 0 {
                dots -= 1;
            } else if remainder.is_empty() {
                remainder = part.into();
            } else {
                remainder = byte_format!("{part}/{remainder}");
            }
        }
        current = current[..sep].into();
    }
    canonicalize_path_bytes(&path)
}
pub fn sanitize_allowed_path_bytes(path: &[u8]) -> roastedduck_common::ByteString {
    if path.windows(3).any(|part| part == b"://") && file_url_offset_bytes(path) == 0 {
        canonicalize_path_bytes(path)
    } else {
        canonicalize_local_path_bytes(path)
    }
}
/// The database allowlist is global. Resolve it once at assignment
/// without an opener, independently of any connection's `home_directory`.
pub fn configured_access_paths(
    value: &roastedduck_types::Value,
    directory: bool,
) -> roastedduck_common::Result<roastedduck_types::Value> {
    use roastedduck_types::{LogicalType, Value};
    let mut paths = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in value.children().unwrap_or_default() {
        let raw = entry.to_varchar_bytes()?;
        let mut path = if let Some(rest) = raw.strip_prefix(b"~") {
            sanitize_allowed_path_bytes(&roastedduck_common::byte_format!("{}{rest}", process_home()))
        } else {
            sanitize_allowed_path_bytes(&raw)
        };
        if directory && !path.ends_with(b"/") {
            path.push(b'/');
        }
        if seen.insert(path.clone()) {
            paths.push(Value::bytes(LogicalType::VARCHAR, &path));
        }
    }
    paths.reverse();
    Ok(Value::list(LogicalType::VARCHAR, paths))
}

/// Match DuckDB's restricted remote path check on bytes. Decode only
/// separators and dots, once. HTTP query and fragment data are not paths.
fn has_remote_parent(path: &[u8]) -> bool {
    let Some(scheme) = path.windows(3).position(|part| part == b"://") else {
        return false;
    };
    if file_url_offset_bytes(path) != 0
        || !path[..scheme]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'-' | b'.'))
    {
        return false;
    }
    let mut tail = &path[scheme + 3..];
    if path[..scheme].eq_ignore_ascii_case(b"http") || path[..scheme].eq_ignore_ascii_case(b"https") {
        tail = tail
            .split(|c| matches!(c, b'?' | b'#'))
            .next()
            .unwrap_or_default();
    }
    let Some(start) = tail.iter().position(|c| matches!(c, b'/' | b'\\')) else {
        return false;
    };
    let mut segment = &tail[start..];
    let mut dots = 0;
    while let Some((&byte, rest)) = segment.split_first() {
        let (ch, rest) = match (byte, rest) {
            (b'%', [b'2', b'e' | b'E', rest @ ..]) => (b'.', rest),
            (b'%', [b'2', b'f' | b'F', rest @ ..] | [b'5', b'c' | b'C', rest @ ..]) => (b'/', rest),
            _ => (byte, rest),
        };
        match ch {
            b'/' | b'\\' => {
                if dots == 2 {
                    return true;
                }
                dots = 0;
            }
            b'.' if dots < 2 => dots += 1,
            _ => dots = 3,
        }
        segment = rest;
    }
    dots == 2
}

fn can_access_bytes(settings: &dyn crate::client::SettingsSource, path: &[u8], directory: bool) -> bool {
    if settings
        .current_setting("enable_external_access")
        .ok()
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
    {
        return true;
    }
    if has_remote_parent(path) {
        return false;
    }
    let paths = |name| {
        settings
            .current_setting(name)
            .ok()
            .map(|value| {
                value
                    .children()
                    .unwrap_or_default()
                    .iter()
                    .filter_map(|value| value.to_varchar_bytes().ok())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let mut path = sanitize_allowed_path_bytes(path);
    if paths("allowed_paths").contains(&path) {
        return true;
    }
    if directory && !path.ends_with(b"/") {
        path.push(b'/');
    }
    paths("allowed_directories").into_iter().any(|mut allowed| {
        if !allowed.ends_with(b"/") {
            allowed.push(b'/');
        }
        path.starts_with(&allowed)
    })
}

/// Path prefixes of files other file systems serve (`EXTENSION_FILE_PREFIXES`).
const REMOTE_PREFIXES: [&str; 13] = [
    "http://", "https://", "s3://", "s3a://", "s3n://", "gcs://", "gs://", "r2://", "azure://", "az://",
    "abfss://", "abfs://", "hf://",
];

/// `FileSystem::IsRemoteFile`.
pub fn is_remote_file(path: impl AsRef<[u8]>) -> bool {
    REMOTE_PREFIXES
        .iter()
        .any(|prefix| path.as_ref().starts_with(prefix.as_bytes()))
}

/// `FileSystem::GetHomeDirectory`: the `home_directory` setting if set, else `$HOME`.
pub fn home_directory() -> String {
    let setting = opener()
        .and_then(|client| client.settings())
        .and_then(|settings| settings.current_setting("home_directory").ok())
        .filter(|value| !value.is_null())
        .and_then(|value| value.to_varchar().ok())
        .filter(|home| !home.is_empty());
    setting.unwrap_or_else(|| std::env::var("HOME").unwrap_or_default())
}

/// `GetFileUrlOffset`: the length of a `file:/`, `file:///` or `file://localhost/`
/// prefix, keeping the path's leading slash.
fn file_url_offset(path: &str) -> usize {
    let Some(rest) = path.strip_prefix("file:/") else {
        return 0;
    };
    if !rest.starts_with('/') {
        // `file:/some/path`.
        return "file:".len();
    }
    if rest[1..].starts_with('/') {
        // `file:///some/path`: an empty host.
        return "file://".len();
    }
    if rest[1..].starts_with("localhost/") {
        // `file://localhost/some/path`.
        return "file://localhost".len();
    }
    0
}

/// `FileSystem::ExpandPath`: a leading `~` is the home directory and `file:` URLs are
/// local paths.
pub fn expand_path(path: &str) -> String {
    if let Some(rest) = path.strip_prefix('~') {
        return format!("{}{rest}", home_directory());
    }
    path[file_url_offset(path)..].to_owned()
}

/// `FileSystem::CanonicalizePath`: `.` and empty components dropped, `..` resolved
/// lexically (at the root it is ignored); remote paths are kept as they are.
pub fn canonicalize_path(path: &str) -> String {
    if path.contains("://") {
        return path.to_owned();
    }
    let mut stack: Vec<&str> = Vec::new();
    for element in path.split('/') {
        match element {
            "" | "." => {}
            ".." => {
                stack.pop();
            }
            element => stack.push(element),
        }
    }
    let mut result = if path.starts_with('/') {
        "/".to_owned()
    } else {
        String::new()
    };
    result.push_str(&stack.join("/"));
    result
}

/// `LocalFileSystem::CanonicalizePath`: the absolute path with symbolic links, `.` and
/// `..` resolved as far as the path exists (`realpath`), and lexically beyond that.
pub fn canonicalize_local_path(input: &str) -> String {
    // `MakePathAbsolute`.
    let mut path = expand_path(input);
    if !path.starts_with('/') {
        let working_directory = std::env::current_dir()
            .map(|directory| directory.to_string_lossy().into_owned())
            .unwrap_or_default();
        path = format!("{working_directory}/{path}");
    }
    let mut current = path.clone();
    let mut remainder = String::new();
    let mut dot_dot_count = 0;
    while !current.is_empty() {
        if dot_dot_count == 0
            && let Ok(resolved) = std::fs::canonicalize(&current)
        {
            let resolved = resolved.to_string_lossy().into_owned();
            if remainder.is_empty() {
                return resolved;
            }
            if resolved.ends_with('/') {
                return resolved + &remainder;
            }
            return format!("{resolved}/{remainder}");
        }
        // Up one directory.
        let Some(sep) = current.rfind('/') else {
            break;
        };
        let component = &current[sep + 1..];
        if component == ".." {
            dot_dot_count += 1;
        } else if !component.is_empty() && component != "." {
            if dot_dot_count > 0 {
                dot_dot_count -= 1;
            } else if remainder.is_empty() {
                component.clone_into(&mut remainder);
            } else {
                remainder = format!("{component}/{remainder}");
            }
        }
        current.truncate(sep);
    }
    canonicalize_path(&path)
}

/// Whether the statement's configuration allows external access (`enable_external_access`).
pub fn external_access_enabled() -> bool {
    opener()
        .and_then(|client| client.settings())
        .and_then(|settings| settings.current_setting("enable_external_access").ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(true)
}

/// The file access settings' verdict on `path` (`DBConfig::CanAccessFile`), with the error of
/// `VerifyCanAccessFile` / `VerifyCanAccessDirectory`; not whether its file system is loaded.
pub fn verify_access_settings(path: &[u8], directory: bool) -> roastedduck_common::Result<()> {
    if let Some(settings) = opener().and_then(|client| client.settings())
        && !can_access_bytes(settings.as_ref(), path, directory)
    {
        return Err(roastedduck_common::Error::new_bytes(
            roastedduck_common::ErrorKind::Permission,
            roastedduck_common::byte_format!(
                "Cannot access {} \"{path}\" - file system operations are disabled by configuration",
                if directory { "directory" } else { "file" }
            ),
        ));
    }
    Ok(())
}

fn verify_can_access(path: &[u8], directory: bool) -> roastedduck_common::Result<()> {
    let Some(client) = opener() else {
        return Ok(());
    };
    let access = verify_access_settings(path, directory);
    // `DBConfig::CanAccessFile` compares the path with the allowed ones through its file
    // system, so a disabled one is reported first, but not for a remote parent segment.
    if access.is_ok() || !has_remote_parent(path) {
        verify_file_system_enabled(path)?;
    }
    access?;
    let registered = crate::registered_files::lookup(path);
    if registered.is_some() {
        Ok(())
    } else {
        verify_file_system_loaded(&client, path)
    }
}

/// The check of `VirtualFileSystem::FindFileSystem` that the file system of `path` is not
/// disabled.
pub fn verify_file_system_enabled(path: &[u8]) -> roastedduck_common::Result<()> {
    let Some(disabled) = opener()
        .and_then(|client| client.object_cache())
        .and_then(|cache| cache.get::<DisabledFileSystems>(DISABLED_FILE_SYSTEMS_KEY))
    else {
        return Ok(());
    };
    let registered = crate::registered_files::lookup(path);
    disabled.verify_enabled(
        registered
            .as_ref()
            .map_or_else(|| file_system_name(path), |fs| fs.name()),
    )
}

/// Path prefixes of the file systems extensions register, with the extension
/// (`EXTENSION_FILE_PREFIXES`).
const EXTENSION_FILE_PREFIXES: [(&str, &str); 13] = [
    ("http://", "httpfs"),
    ("https://", "httpfs"),
    ("s3://", "httpfs"),
    ("s3a://", "httpfs"),
    ("s3n://", "httpfs"),
    ("gcs://", "httpfs"),
    ("gs://", "httpfs"),
    ("r2://", "httpfs"),
    ("azure://", "azure"),
    ("az://", "azure"),
    ("abfss://", "azure"),
    ("abfs://", "azure"),
    ("hf://", "httpfs"),
];

/// `VirtualFileSystem::FindFileSystem`: a path of a file system an extension registers
/// needs that extension. Compiled-in providers can be loaded through the engine
/// bridge when the connection enables autoloading.
fn verify_file_system_loaded(client: &crate::FunctionClient, path: &[u8]) -> roastedduck_common::Result<()> {
    let Some((_, extension)) = EXTENSION_FILE_PREFIXES
        .iter()
        .find(|(prefix, _)| path.starts_with(prefix.as_bytes()))
    else {
        return Ok(());
    };
    let autoload = client
        .settings()
        .and_then(|settings| settings.current_setting("autoload_known_extensions").ok())
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if autoload
        && crate::extension_entries::can_autoload_extension(extension)
        && let Some(loader) = client
            .object_cache()
            .and_then(|cache| cache.get::<ExtensionLoader>(EXTENSION_LOADER_KEY))
        && loader.0.load(extension)?
        && crate::registered_files::lookup(path).is_some()
    {
        // Repeat the access/disabled-filesystem checks using the actual provider.
        return verify_can_access(path, false);
    }
    let message = crate::extension_entries::add_client_install_hint_bytes(
        client,
        &roastedduck_common::byte_format!("File {path} requires the extension {extension} to be loaded"),
        extension,
    );
    Err(roastedduck_common::Error::new_bytes(
        roastedduck_common::ErrorKind::MissingExtension,
        message,
    ))
}

/// The name of the file system that handles `path` (`FileSystem::GetName` of the one
/// `FindFileSystem` picks): the local file system unless the path has a URL scheme.
fn file_system_name(path: &[u8]) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.starts_with(b"duckdb_internal_objectstore://") && crate::object_store::is_registered() {
        "DUCKDB_INTERNAL_OBJECTSTORE"
    } else if lower.starts_with(b"http://") || lower.starts_with(b"https://") {
        "HTTPFileSystem"
    } else if [
        b"s3://".as_slice(),
        b"s3a://".as_slice(),
        b"s3n://".as_slice(),
        b"gcs://".as_slice(),
        b"gs://".as_slice(),
        b"r2://".as_slice(),
    ]
    .iter()
    .any(|scheme| lower.starts_with(scheme))
    {
        "S3FileSystem"
    } else {
        "LocalFileSystem"
    }
}

/// The object cache key under which the database marks the ZSTD file system as
/// registered (`FileSystemRegistry::compressed_fs`, which the parquet extension extends).
pub const ZSTD_FILE_SYSTEM_KEY: &str = "roastedduck.zstd_file_system";

/// `VirtualFileSystem::OpenFile` with a compression: ZSTD files need the ZSTD file
/// system, which the parquet extension registers. Without a statement (worker threads)
/// the check was made when the reader was bound.
pub fn verify_zstd_file_system() -> roastedduck_common::Result<()> {
    let Some(cache) = opener().and_then(|client| client.object_cache()) else {
        return Ok(());
    };
    if cache.get::<()>(ZSTD_FILE_SYSTEM_KEY).is_some() {
        return Ok(());
    }
    Err(roastedduck_common::Error::not_implemented(
        "Attempting to open a compressed file, but the compression type is not supported.\nConsider explicitly \
         \"INSTALL parquet; LOAD parquet;\" to support this compression scheme",
    ))
}

/// The object cache key of the database's [`DisabledFileSystems`].
pub const DISABLED_FILE_SYSTEMS_KEY: &str = "roastedduck.disabled_filesystems";

/// The file systems the `disabled_filesystems` setting disabled
/// (`FileSystemRegistry::disabled_file_systems`); once disabled they stay disabled.
#[derive(Debug, Default)]
pub struct DisabledFileSystems(std::sync::Mutex<std::collections::BTreeSet<String>>);

impl DisabledFileSystems {
    /// Check the live registry policy for an already selected backend. Database
    /// storage retains the backend, but newly opened files still obey this policy.
    pub fn verify_enabled(&self, name: &str) -> roastedduck_common::Result<()> {
        if self.contains(name) {
            Err(roastedduck_common::Error::new(
                roastedduck_common::ErrorKind::Permission,
                format!("File system {name} has been disabled by configuration"),
            ))
        } else {
            Ok(())
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(name)
    }

    /// `FileSystemRegistry::SetDisabledFileSystems`.
    pub fn set(&self, names: &[&str]) -> roastedduck_common::Result<()> {
        let mut new = std::collections::BTreeSet::new();
        for &name in names {
            if name.is_empty() {
                continue;
            }
            if !new.insert(name.to_owned()) {
                return Err(roastedduck_common::Error::invalid_input(format!(
                    "Duplicate disabled file system \"{name}\""
                )));
            }
        }
        let mut current = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = current.iter().find(|previous| !new.contains(*previous)) {
            return Err(roastedduck_common::Error::invalid_input(format!(
                "File system \"{previous}\" has been disabled previously, it cannot be re-enabled"
            )));
        }
        *current = new;
        Ok(())
    }
}

/// `OpenerFileSystem::IsDuckDBExtensionName`: the files of DuckDB's extension trust domain,
/// the loadable binary and every file that decides whether it may be loaded (install
/// provenance, trusted repositories): a file name, compared case-insensitively, ending with
/// `.duckdb_extension` or holding a `.duckdb_extension.` segment.
pub fn is_duckdb_extension_name(path: &[u8]) -> bool {
    let name = path
        .rsplit(|byte| *byte == b'/' || (cfg!(windows) && *byte == b'\\'))
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase();
    name.ends_with(b".duckdb_extension")
        || name
            .windows(b".duckdb_extension.".len())
            .any(|window| window == b".duckdb_extension.")
}

/// `OpenerFileSystem::VerifyCanAccessExtension`: the files of the extension trust domain
/// ([`is_duckdb_extension_name`]) are only written by `INSTALL` and `CREATE EXTENSION
/// REPOSITORY`.
pub fn verify_can_write(path: impl AsRef<[u8]>) -> roastedduck_common::Result<()> {
    let path = path.as_ref();
    if is_duckdb_extension_name(path) {
        return Err(roastedduck_common::Error::new_bytes(
            roastedduck_common::ErrorKind::Permission,
            roastedduck_common::byte_format!(
                "File '{path}' cannot be opened for writing since files ending with '.duckdb_extension' are \
                 reserved for DuckDB extensions, and these can only be installed through the INSTALL command"
            ),
        ));
    }
    match opener() {
        Some(client) => {
            if crate::registered_files::lookup(path).is_some() {
                verify_can_access(path, false)
            } else {
                verify_file_system_loaded(&client, path)
            }
        }
        None => Ok(()),
    }
}

/// `OpenerFileSystem::VerifyCanAccessFile`: a Permission Error if the configuration
/// forbids accessing the file `path`.
pub fn verify_can_access_file(path: impl AsRef<[u8]>) -> roastedduck_common::Result<()> {
    verify_can_access(path.as_ref(), false)
}

/// `DBConfig::CanAccessFile`: whether the configuration allows accessing the file `path`.
pub fn can_access_file(path: impl AsRef<[u8]>) -> bool {
    verify_access_settings(path.as_ref(), false).is_ok()
}

/// `OpenerFileSystem::VerifyCanAccessDirectory`.
pub fn verify_can_access_directory(path: impl AsRef<[u8]>) -> roastedduck_common::Result<()> {
    verify_can_access(path.as_ref(), true)
}

/// `FileSystem::DirectoryExists` on the file system of the thread's opener.
fn directory_exists(path: &[u8]) -> roastedduck_common::Result<bool> {
    verify_can_access_directory(path)?;
    match crate::registered_files::lookup(path) {
        Some(fs) => fs.is_dir(path),
        None => Ok(local_reader_path(path)?.is_dir()),
    }
}

/// `FileSystem::CreateDirectory` on the file system of the thread's opener; a directory that
/// exists is no error.
fn create_directory(path: &[u8]) -> roastedduck_common::Result<()> {
    verify_can_access_directory(path)?;
    if let Some(fs) = crate::registered_files::lookup(path) {
        return fs.mkdir(path);
    }
    let directory = local_reader_path(path)?;
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o755);
    }
    match builder.create(&directory) {
        Err(error) if !(error.kind() == std::io::ErrorKind::AlreadyExists && directory.is_dir()) => {
            Err(roastedduck_common::Error::new_bytes(
                roastedduck_common::ErrorKind::Io,
                roastedduck_common::byte_format!(
                    "Failed to create directory \"{path}\": {}",
                    roastedduck_common::os_error_text(&error)
                ),
            )
            .with_extra_info("errno", error.raw_os_error().unwrap_or_default().to_string()))
        }
        _ => Ok(()),
    }
}

/// `FileSystem::CreateDirectoriesRecursive` on the file system of the thread's opener: the
/// directory and its missing parents.
pub fn create_directories(path: &[u8]) -> roastedduck_common::Result<()> {
    // `Path::FromString`: what precedes the segments (a url's scheme and host, the root) stays.
    let separator_after = |start: usize| {
        path[start..]
            .iter()
            .position(|byte| *byte == b'/')
            .map_or(path.len(), |position| start + position + 1)
    };
    let base = match path.windows(3).position(|part| part == b"://") {
        _ if file_url_offset_bytes(path) > 0 => file_url_offset_bytes(path) + 1,
        Some(scheme) => separator_after(scheme + 3),
        None => usize::from(path.starts_with(b"/")),
    };
    let (base, rest) = path.split_at(base);
    let mut segments: Vec<&[u8]> = Vec::new();
    for segment in rest.split(|byte| *byte == b'/') {
        match segment {
            b"" | b"." => {}
            b".." if segments.last().is_some_and(|last| *last != b"..") => {
                segments.pop();
            }
            b".." if !base.is_empty() => {}
            segment => segments.push(segment),
        }
    }
    let mut missing = Vec::new();
    for count in (0..=segments.len()).rev() {
        let mut directory = roastedduck_common::ByteString::from(base);
        directory.push_bytes(roastedduck_common::ByteString::join(&segments[..count], b"/"));
        if directory.is_empty() {
            directory.push(b'.');
        }
        if directory_exists(&directory)? {
            break;
        }
        missing.push(directory);
    }
    missing
        .iter()
        .rev()
        .try_for_each(|directory| create_directory(directory))
}

/// `HTTPUtil::Request`'s central check, for a request that does not go through a file system:
/// an http request reaches an external resource, which the file access settings must allow.
pub fn verify_can_request(url: impl AsRef<[u8]>) -> roastedduck_common::Result<()> {
    let url = url.as_ref();
    if let Some(settings) = opener().and_then(|client| client.settings())
        && !can_access_bytes(settings.as_ref(), url, false)
    {
        return Err(roastedduck_common::Error::new_bytes(
            roastedduck_common::ErrorKind::Permission,
            roastedduck_common::byte_format!(
                "Cannot access \"{url}\" - file system operations are disabled by configuration"
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_urls_are_local_paths() {
        assert_eq!(expand_path("file:/a/b.csv"), "/a/b.csv");
        assert_eq!(expand_path("file:///a/b.csv"), "/a/b.csv");
        assert_eq!(expand_path("file://localhost/a/b.csv"), "/a/b.csv");
        assert_eq!(expand_path("file://host/a/b.csv"), "file://host/a/b.csv");
        assert_eq!(expand_path("data/b.csv"), "data/b.csv");
    }

    #[test]
    fn directories_are_created_with_their_parents() {
        let root = std::env::temp_dir().join(format!("roastedduck_directories_{}", std::process::id()));
        let path = |suffix: &str| format!("{}/{suffix}", root.display()).into_bytes();
        create_directories(&path("a/../b/./c")).unwrap();
        create_directories(&path("b/c")).unwrap();
        create_directories(&[b"file://".as_slice(), &path("d/e")].concat()).unwrap();
        assert!(root.join("b/c").is_dir() && root.join("d/e").is_dir() && !root.join("a").exists());
        std::fs::write(root.join("file"), "").unwrap();
        assert_eq!(
            create_directories(&path("file/x")).unwrap_err().to_string(),
            format!(
                "IO Error: Failed to create directory \"{}/file\": File exists",
                root.display()
            )
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
