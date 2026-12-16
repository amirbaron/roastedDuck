//! Trusted extension repositories (DuckDB 2.0.1's `ExtensionRepositoryManager`,
//! `extension_repository_manager.cpp`, and `duckdb_extension_repositories()`).
//!
//! A repository has a locally unique name, a url prefix that extensions are downloaded from and
//! one or more pinned RSA public keys trusted to sign the extensions it serves. Repositories are
//! stored as json files in the extension repository directory (by default
//! `~/.duckdb/extension_repositories`), one per repository, named
//! `<name>.duckdb_extension.repo.json` so that only `CREATE EXTENSION REPOSITORY` writes them.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use roastedduck_common::{Error, ErrorKind, Result};
use rsa::pkcs8::DecodePublicKey;
use rsa::sha2::{Digest, Sha256};
use rsa::traits::PublicKeyParts;

/// `ExtensionRepositoryManager::FILE_EXTENSION`.
pub(crate) const FILE_EXTENSION: &str = ".duckdb_extension.repo.json";
/// `FORMAT_VERSION`: the version of the repository file format.
const FORMAT_VERSION: u64 = 1;
/// `METADATA_FILE`: the file a repository serves under its prefix (and a host at its root).
const METADATA_FILE: &str = ".well-known/duckdb-extension-repo.json";
/// `METADATA_FORMAT_VERSION`.
const METADATA_FORMAT_VERSION: u64 = 1;
const PEM_HEADER: &str = "-----BEGIN PUBLIC KEY-----";
const PEM_FOOTER: &str = "-----END PUBLIC KEY-----";
/// `PEM_LINE_LENGTH`.
const PEM_LINE_LENGTH: usize = 64;
/// `MAX_METADATA_FILE_SIZE`.
const MAX_METADATA_FILE_SIZE: u64 = 65536;
const REPOSITORIES_DOCS: &str = "https://duckdb.org/docs/stable/extensions/extension_repositories";

/// `ExtensionRepositoryType`: which keys are trusted to sign a repository's extensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RepositoryType {
    Core,
    Community,
    UserProvided,
}

impl RepositoryType {
    /// `EnumUtil::ToString`.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Core => "CORE",
            Self::Community => "COMMUNITY",
            Self::UserProvided => "USER_PROVIDED",
        }
    }
}

/// An extension repository (`ExtensionRepository`).
#[derive(Clone, Debug)]
pub(crate) struct Repository {
    pub name: String,
    /// The url or path prefix.
    pub path: String,
    /// The compact public keys (user provided repositories only).
    pub public_keys: Vec<String>,
    pub kind: RepositoryType,
    /// The host the repository was resolved from; empty for one added by prefix.
    pub host: String,
}

/// `KNOWN_REPOSITORIES`: the built-in repositories.
pub(crate) const KNOWN_REPOSITORIES: [(&str, &str, RepositoryType); 5] = [
    ("core", "http://extensions.duckdb.org", RepositoryType::Core),
    (
        "core_nightly",
        "http://nightly-extensions.duckdb.org",
        RepositoryType::Core,
    ),
    (
        "community",
        "http://community-extensions.duckdb.org",
        RepositoryType::Community,
    ),
    (
        "local_build_debug",
        "./build/debug/repository",
        RepositoryType::Core,
    ),
    (
        "local_build_release",
        "./build/release/repository",
        RepositoryType::Core,
    ),
];

/// `ExtensionRepository::TryGetKnownRepository`.
pub(crate) fn known_repository(name: &str) -> Option<Repository> {
    KNOWN_REPOSITORIES
        .iter()
        .find(|(known, _, _)| *known == name)
        .map(|(name, url, repository_type)| Repository {
            name: (*name).to_owned(),
            path: (*url).to_owned(),
            public_keys: Vec::new(),
            kind: *repository_type,
            host: String::new(),
        })
}

/// `ExtensionRepositoryAccess`, the value of `allow_extension_repositories`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    Hosts,
    Allowed,
    Forbidden,
    HostsOnly,
}

impl Access {
    /// `ParseAccess` (the setting refuses other values when it is set).
    pub(crate) fn parse(value: &str) -> Self {
        match value.to_lowercase().as_str() {
            "allowed" => Self::Allowed,
            "forbidden" => Self::Forbidden,
            "hosts_only" => Self::HostsOnly,
            _ => Self::Hosts,
        }
    }

    /// `AccessToString`.
    const fn name(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Forbidden => "forbidden",
            Self::HostsOnly => "hosts_only",
            Self::Hosts => "hosts",
        }
    }
}

/// What the repository statements read of the configuration.
#[derive(Clone, Debug)]
pub(crate) struct Settings {
    pub access: Access,
    /// The extension repository directory, expanded.
    pub directory: String,
    /// `lock_configuration`.
    pub locked: bool,
}

impl Settings {
    /// The configuration as `setting` reads it: `allow_extension_repositories`,
    /// `extension_repository_directory` (by default `~/.duckdb/extension_repositories`,
    /// `GetRepositoryDirectory`) and `lock_configuration`.
    pub(crate) fn from_settings(setting: impl Fn(&str) -> Option<roastedduck_types::Value>) -> Self {
        let text = |name: &str| {
            setting(name)
                .filter(|value| !value.is_null())
                .and_then(|value| value.to_varchar().ok())
                .unwrap_or_default()
        };
        let mut directory = text("extension_repository_directory");
        if directory.is_empty() {
            "~/.duckdb/extension_repositories".clone_into(&mut directory);
        }
        Self {
            access: Access::parse(&text("allow_extension_repositories")),
            directory: roastedduck_function::file_system::expand_path(&directory),
            locked: setting("lock_configuration")
                .and_then(|value| value.as_bool())
                .unwrap_or(false),
        }
    }

    /// `TrustsExistingRepositories`.
    pub(crate) fn trusts_existing_repositories(&self) -> bool {
        self.access != Access::Forbidden
    }

    /// `TrustsRepository`: under `hosts_only` only a repository resolved from its host is.
    pub(crate) fn trusts_repository(&self, repository: &Repository) -> bool {
        if !self.trusts_existing_repositories() {
            return false;
        }
        if self.access == Access::HostsOnly {
            return !repository.host.is_empty();
        }
        true
    }

    /// The error of installing from a repository that is not trusted.
    pub(crate) fn untrusted_install_error(&self, repository: &Repository) -> Error {
        Error::new(
            ErrorKind::Permission,
            format!(
                "Installing extensions from the user-provided repository '{}' is not permitted while \
                 allow_extension_repositories='{}'",
                repository.name,
                self.access.name()
            ),
        )
    }

    /// `CheckNotLocked`: the repositories decide which signing keys are trusted, so a locked
    /// configuration freezes them.
    fn check_not_locked(&self) -> Result<()> {
        if self.locked {
            return Err(Error::invalid_input(
                "Cannot add or drop extension repositories while the configuration is locked (lock_configuration is \
                 true): they decide which signing keys are trusted, so they are part of the configuration",
            ));
        }
        Ok(())
    }

    /// `CheckCanCreate`: adding a repository adds a trusted key, which takes an explicit opt-in,
    /// except for one resolved from its host under `hosts` / `hosts_only`.
    fn check_can_create(&self, name: &str, from_host: bool) -> Result<()> {
        self.check_not_locked()?;
        if self.access == Access::Allowed || (from_host && self.access != Access::Forbidden) {
            return Ok(());
        }
        let mut message = if self.access == Access::Forbidden {
            format!(
                "Cannot create extension repository '{name}': allow_extension_repositories is 'forbidden', which does \
                 not allow adding any repository."
            )
        } else {
            let mut message = format!(
                "Cannot create extension repository '{name}': allow_extension_repositories is '{}', which does not \
                 allow adding arbitrary repositories, only repositories named by their host.",
                self.access.name()
            );
            let host_form = if is_host_name(name) {
                format!("`CREATE EXTENSION REPOSITORY {name}` without a prefix")
            } else {
                "`CREATE EXTENSION REPOSITORY <host>` without a prefix".to_owned()
            };
            if self.access == Access::Hosts {
                let _ = write!(
                    message,
                    "\nConsider changing the setting, or creating the repository by its host: {host_form}."
                );
            } else {
                let _ = write!(
                    message,
                    "\nConsider creating the repository by its host: {host_form}."
                );
            }
            message
        };
        let _ = write!(message, "\nCheck the docs: {REPOSITORIES_DOCS}");
        Err(Error::new(ErrorKind::Permission, message))
    }

    /// `GetRepositoryPath`.
    fn repository_path(&self, name: &str) -> PathBuf {
        Path::new(&self.directory).join(format!("{name}{FILE_EXTENSION}"))
    }
}

// ---------------------------------------------------------------------------------------------
// Public keys
// ---------------------------------------------------------------------------------------------

/// Standard base64 decoding (`Blob::FromBase64`); `None` for malformed input.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let value = |byte: u8| -> Option<u32> {
        Some(match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let mut result = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index + 1 == bytes.len() / 4;
        let padding = chunk.iter().rev().take_while(|byte| **byte == b'=').count();
        if padding > 2 || (padding > 0 && !last) {
            return None;
        }
        let mut accumulator = 0u32;
        for &byte in &chunk[..4 - padding] {
            accumulator = (accumulator << 6) | value(byte)?;
        }
        accumulator <<= 6 * padding as u32;
        let decoded = [
            (accumulator >> 16) as u8,
            (accumulator >> 8) as u8,
            accumulator as u8,
        ];
        result.extend_from_slice(&decoded[..3 - padding]);
    }
    Some(result)
}

/// `MbedTlsWrapper::IsValidRSA2048PublicKey` of the PEM form of a compact key.
fn is_valid_rsa_2048_public_key(compact: &str) -> bool {
    base64_decode(compact)
        .and_then(|der| rsa::PublicKey::from_public_key_der(&der).ok())
        .is_some_and(|key| key.n().bit_width() == 2048)
}

/// `ToPEMPublicKey`.
fn to_pem_public_key(compact: &str) -> String {
    let mut result = format!("{PEM_HEADER}\n");
    for line in compact.as_bytes().chunks(PEM_LINE_LENGTH) {
        result.push_str(&String::from_utf8_lossy(line));
        result.push('\n');
    }
    result.push_str(PEM_FOOTER);
    result.push('\n');
    result
}

/// `ToCompactPublicKey`: a key in PEM or compact form as the base64 body of its PEM encoding,
/// without whitespace; only 2048-bit RSA keys are accepted.
pub(crate) fn to_compact_public_key(public_key: &str) -> Result<String> {
    let mut key = public_key;
    if let Some(header) = key.find(PEM_HEADER) {
        let Some(footer) = key[header..].find(PEM_FOOTER).map(|position| header + position) else {
            return Err(Error::invalid_input(format!(
                "Invalid public key: found '{PEM_HEADER}' but no matching '{PEM_FOOTER}'"
            )));
        };
        key = &key[header + PEM_HEADER.len()..footer];
    } else if key.contains("-----BEGIN") {
        return Err(Error::invalid_input(format!(
            "Invalid public key: only keys in SubjectPublicKeyInfo format (starting with '{PEM_HEADER}') are supported"
        )));
    }
    let mut result = String::with_capacity(key.len());
    for c in key.chars() {
        if matches!(c, ' ' | '\t' | '\n' | '\r') {
            continue;
        }
        if !c.is_ascii_alphanumeric() && c != '+' && c != '/' && c != '=' {
            return Err(Error::invalid_input(format!(
                "Invalid public key: unexpected character '{c}' in base64 encoded key"
            )));
        }
        result.push(c);
    }
    if !is_valid_rsa_2048_public_key(&result) {
        return Err(Error::invalid_input(
            "Invalid public key: extensions are signed using 2048 bit RSA keys, provide the public key either in PEM \
             format or as the base64 encoded body of the PEM format",
        ));
    }
    Ok(result)
}

/// `ToCompactPublicKeys`: every key of a blob of one compact key or concatenated PEM blocks.
fn to_compact_public_keys(public_keys: &str) -> Result<Vec<String>> {
    let Some(mut header) = public_keys.find(PEM_HEADER) else {
        return Ok(vec![to_compact_public_key(public_keys)?]);
    };
    let mut result = Vec::new();
    loop {
        let Some(footer) = public_keys[header..]
            .find(PEM_FOOTER)
            .map(|position| header + position)
        else {
            return Err(Error::invalid_input(format!(
                "Invalid public key: found '{PEM_HEADER}' but no matching '{PEM_FOOTER}'"
            )));
        };
        let end = footer + PEM_FOOTER.len();
        result.push(to_compact_public_key(&public_keys[header..end])?);
        match public_keys[end..].find(PEM_HEADER) {
            Some(next) => header = end + next,
            None => return Ok(result),
        }
    }
}

/// `NormalizePublicKeys`.
fn normalize_public_keys(public_keys: &[String]) -> Result<Vec<String>> {
    let mut result = Vec::new();
    for blob in public_keys {
        result.extend(to_compact_public_keys(blob)?);
    }
    Ok(result)
}

/// `GetPublicKeyFingerprint`: `sha256:` and the hex SHA-256 of the key's DER bytes.
pub(crate) fn public_key_fingerprint(compact: &str) -> String {
    let der = base64_decode(compact).unwrap_or_default();
    let hash = Sha256::digest(&der);
    let mut result = String::from("sha256:");
    for byte in hash {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

// ---------------------------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------------------------

/// `TryNormalizeRepositoryName`: lowercase letters, digits, `_`, `-` and `.` (not at either end
/// and not two dots in a row), as the name is a file name.
pub(crate) fn try_normalize_repository_name(name: &str) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let result = name.to_ascii_lowercase();
    if !result
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    {
        return None;
    }
    if result.starts_with('.') || result.ends_with('.') || result.contains("..") {
        return None;
    }
    Some(result)
}

/// `NormalizeRepositoryName`.
pub(crate) fn normalize_repository_name(name: &str) -> Result<String> {
    try_normalize_repository_name(name).ok_or_else(|| {
        let hint = if name.bytes().any(|byte| byte >= 0x80) {
            "\nAn internationalised host is spelled in its punycode form, 'xn--...', in quotes"
        } else {
            ""
        };
        Error::invalid_input(format!(
            "Invalid extension repository name '{name}': names cannot be empty and can only contain letters, digits, \
             '_', '-' and '.' (not at the start or the end, and not two in a row){hint}"
        ))
    })
}

/// `IsHostLabel`: words of letters and digits joined by single dashes, or a punycode label.
fn is_host_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    let start = if bytes.len() > 4 && bytes[..4].eq_ignore_ascii_case(b"xn--") {
        4
    } else {
        0
    };
    let mut word_length = 0;
    for index in start..=bytes.len() {
        let byte = bytes.get(index).copied().unwrap_or(b'-');
        if byte == b'-' {
            if word_length == 0 {
                return false;
            }
            word_length = 0;
            continue;
        }
        if !byte.is_ascii_alphanumeric() {
            return false;
        }
        word_length += 1;
    }
    true
}

/// `IsHostName`: two or more host labels separated by single dots, the last one letters only,
/// and not localhost.
pub(crate) fn is_host_name(text: &str) -> bool {
    if text.is_empty() || text.starts_with('.') || text.ends_with('.') || text.contains("..") {
        return false;
    }
    let labels: Vec<&str> = text.split('.').collect();
    if labels.len() < 2 || !labels.iter().all(|label| is_host_label(label)) {
        return false;
    }
    if !labels
        .last()
        .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_alphabetic()))
    {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    lower != "localhost" && !lower.ends_with(".localhost")
}

// ---------------------------------------------------------------------------------------------
// Repository files
// ---------------------------------------------------------------------------------------------

fn io_error(message: String) -> Error {
    Error::new(ErrorKind::Io, message)
}

/// `ReadJSONString`.
fn json_string(root: &serde_json::Map<String, serde_json::Value>, field: &str, path: &str) -> Result<String> {
    root.get(field)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            io_error(format!(
                "Failed to read extension repository file '{path}': missing or invalid field '{field}'"
            ))
        })
}

/// `ReadRepository`: a stored repository file, checked against its file name.
fn read_repository(path: &Path) -> Result<Repository> {
    let display = path.to_string_lossy().into_owned();
    let contents = std::fs::read(path).map_err(|error| {
        io_error(format!(
            "Cannot open file \"{display}\": {}",
            roastedduck_common::os_error_text(&error)
        ))
    })?;
    let document: serde_json::Value = serde_json::from_slice(&contents).map_err(|_| {
        io_error(format!(
            "Failed to read extension repository file '{display}': the file is not valid json"
        ))
    })?;
    let Some(root) = document.as_object() else {
        return Err(io_error(format!(
            "Failed to read extension repository file '{display}': expected a json object"
        )));
    };
    let name = json_string(root, "name", &display)?;
    let url = json_string(root, "url", &display)?;
    let Some(keys) = root.get("public_keys").and_then(serde_json::Value::as_array) else {
        return Err(io_error(format!(
            "Failed to read extension repository file '{display}': missing or invalid field 'public_keys'"
        )));
    };
    let mut public_keys = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(key) = key.as_str() else {
            return Err(io_error(format!(
                "Failed to read extension repository file '{display}': 'public_keys' must be a list of strings"
            )));
        };
        public_keys.push(to_compact_public_key(key)?);
    }
    if public_keys.is_empty() {
        return Err(io_error(format!(
            "Failed to read extension repository file '{display}': 'public_keys' cannot be empty"
        )));
    }
    let host = root
        .get("host")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let expected_name = file_name
        .strip_suffix(FILE_EXTENSION)
        .unwrap_or(&file_name)
        .to_owned();
    if normalize_repository_name(&name)? != expected_name {
        return Err(io_error(format!(
            "Failed to read extension repository file '{display}': the file contains repository '{name}', but \
             '{expected_name}' was expected based on the file name"
        )));
    }
    // A repository resolved from a host is named after it.
    if !host.is_empty() && (!is_host_name(&host) || host.to_ascii_lowercase() != expected_name) {
        return Err(io_error(format!(
            "Failed to read extension repository file '{display}': the file names host '{host}', but a repository \
             resolved from a host is named after it ('{expected_name}')"
        )));
    }
    // A stored repository never shadows a built-in one.
    if known_repository(&name).is_some() {
        return Err(io_error(format!(
            "Failed to read extension repository file '{display}': '{name}' is a built-in repository name"
        )));
    }
    Ok(Repository {
        name,
        path: url,
        public_keys,
        kind: RepositoryType::UserProvided,
        host,
    })
}

/// A json string literal, escaped as yyjson writes it.
fn json_literal(text: &str) -> String {
    let mut result = String::with_capacity(text.len() + 2);
    result.push('"');
    for c in text.chars() {
        match c {
            '"' => result.push_str("\\\""),
            '\\' => result.push_str("\\\\"),
            '\n' => result.push_str("\\n"),
            '\r' => result.push_str("\\r"),
            '\t' => result.push_str("\\t"),
            '\u{08}' => result.push_str("\\b"),
            '\u{0c}' => result.push_str("\\f"),
            c if u32::from(c) < 0x20 => {
                let _ = write!(result, "\\u{:04X}", u32::from(c));
            }
            c => result.push(c),
        }
    }
    result.push('"');
    result
}

/// The repository file, as yyjson writes it with `YYJSON_WRITE_PRETTY` (four-space indent).
fn repository_json(repository: &Repository) -> String {
    let mut json = format!(
        "{{\n    \"version\": {FORMAT_VERSION},\n    \"name\": {},\n    \"url\": {},\n",
        json_literal(&repository.name),
        json_literal(&repository.path)
    );
    if !repository.host.is_empty() {
        let _ = writeln!(json, "    \"host\": {},", json_literal(&repository.host));
    }
    json.push_str("    \"public_keys\": [");
    for (index, key) in repository.public_keys.iter().enumerate() {
        json.push_str(if index == 0 { "\n" } else { ",\n" });
        json.push_str("        ");
        json.push_str(&json_literal(key));
    }
    json.push_str(if repository.public_keys.is_empty() {
        "]\n}"
    } else {
        "\n    ]\n}"
    });
    json
}

/// How metadata files are read: a local path from the file system, an http(s) url over the
/// network (which needs httpfs).
pub(crate) trait MetadataReader {
    /// `ReadSmallRemoteFile`: the contents of a small file at `path`, local or remote.
    fn read(&self, path: &str) -> Result<Vec<u8>>;
    /// `ReadAuthenticatedHTTPS`: the contents of `url`, which must be https, over a verified
    /// connection.
    fn read_https(&self, url: &str, what: &str) -> Result<Vec<u8>>;
}

/// The metadata reader of a database: local files directly, http(s) urls through the
/// installer's transport, which needs httpfs for https (`LoadExtensionForRemotePath`).
pub(crate) struct DatabaseReader<'a> {
    pub database: &'a crate::Database,
    /// `autoload_known_extensions`.
    pub autoload: bool,
}

impl DatabaseReader<'_> {
    /// `LoadExtensionForRemotePath`: a remote path needs httpfs, autoloaded if allowed.
    fn load_extension_for_remote_path(&self, path: &str) -> Result<()> {
        if self.database.httpfs_loaded() {
            return Ok(());
        }
        if !self.autoload {
            return Err(Error::new(
                ErrorKind::MissingExtension,
                format!(
                    "reading '{path}' requires the httpfs extension, which is not loaded: run `INSTALL AND LOAD \
                     httpfs;` first"
                ),
            ));
        }
        self.database.register_http_file_system().map_err(|error| {
            Error::new(
                ErrorKind::MissingExtension,
                format!(
                    "reading '{path}' requires the httpfs extension, which could not be autoloaded: {}\nRun \
                     `INSTALL AND LOAD httpfs;` first",
                    error.raw_message()
                ),
            )
        })
    }

    /// A GET of `url`, its body capped at `MAX_METADATA_FILE_SIZE`.
    fn get(&self, url: &str) -> std::result::Result<Vec<u8>, String> {
        use std::io::Read;
        let response = crate::extension_http::get(url.as_bytes(), self.database, None)?;
        let status = response.status;
        let mut body = Vec::new();
        response
            .body
            .take(MAX_METADATA_FILE_SIZE + 1)
            .read_to_end(&mut body)
            .map_err(|error| error.to_string())?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "HTTP {status} {}",
                String::from_utf8_lossy(&response.reason)
            ));
        }
        if body.len() as u64 > MAX_METADATA_FILE_SIZE {
            return Err(format!(
                "it is larger than the {MAX_METADATA_FILE_SIZE} bytes a repository metadata file can take"
            ));
        }
        Ok(body)
    }
}

impl MetadataReader for DatabaseReader<'_> {
    fn read(&self, path: &str) -> Result<Vec<u8>> {
        if path.starts_with("http://") || path.starts_with("https://") {
            self.load_extension_for_remote_path(path)?;
            return self.get(path).map_err(io_error);
        }
        let native = crate::extensions::native_path(path.as_bytes())?;
        let open_error = |error: std::io::Error| {
            io_error(format!(
                "Cannot open file \"{path}\": {}",
                roastedduck_common::os_error_text(&error)
            ))
        };
        let size = std::fs::metadata(&native).map_err(open_error)?.len();
        if size > MAX_METADATA_FILE_SIZE {
            return Err(io_error(format!(
                "File is {size} bytes, which is too large to be a repository metadata file"
            )));
        }
        std::fs::read(&native).map_err(open_error)
    }

    fn read_https(&self, url: &str, what: &str) -> Result<Vec<u8>> {
        if !url.starts_with("https://") {
            return Err(Error::invalid_input(format!(
                "The {what} must be reached over https, got '{url}'"
            )));
        }
        self.load_extension_for_remote_path(url)?;
        // A secret that switches verification off for the url is refused rather than silently
        // overruled: an unverified host cannot vouch for anything.
        if roastedduck_httpfs::certificate_verification_disabled(url)? {
            return Err(Error::invalid_input(format!(
                "Cannot read the {what} '{url}': certificate verification is disabled for it (a VERIFY_SSL false \
                 secret or setting applies), and a repository is only resolved from a host that is verified"
            )));
        }
        self.get(url)
            .map_err(|error| io_error(format!("Failed to read the {what} '{url}': {error}")))
    }
}

/// `ParsePublicKeys`: the keys of a metadata file's `signature_keys` array.
fn parse_public_keys(contents: &[u8], metadata_path: &str) -> Result<Vec<String>> {
    let document: serde_json::Value = serde_json::from_slice(contents).map_err(|_| {
        io_error(format!(
            "Failed to read extension repository metadata file '{metadata_path}': the file is not valid json"
        ))
    })?;
    let Some(root) = document.as_object() else {
        return Err(io_error(format!(
            "Failed to read extension repository metadata file '{metadata_path}': expected a json object"
        )));
    };
    let Some(keys) = root.get("signature_keys").and_then(serde_json::Value::as_array) else {
        return Err(io_error(format!(
            "Failed to read extension repository metadata file '{metadata_path}': missing or invalid field \
             'signature_keys'"
        )));
    };
    let mut result = Vec::with_capacity(keys.len());
    for key in keys {
        let Some(key) = key.as_str() else {
            return Err(io_error(format!(
                "Failed to read extension repository metadata file '{metadata_path}': 'signature_keys' must be a \
                 list of strings"
            )));
        };
        result.push(to_compact_public_key(key)?);
    }
    if result.is_empty() {
        return Err(io_error(format!(
            "Failed to read extension repository metadata file '{metadata_path}': 'signature_keys' cannot be \
             empty\nProvide the key directly using `USING PUBLIC KEY '<key>'` if the repository does not serve it"
        )));
    }
    Ok(result)
}

/// `FetchPublicKeys`: the keys a repository publishes at its prefix.
fn fetch_public_keys(reader: &dyn MetadataReader, prefix: &str) -> Result<Vec<String>> {
    let metadata_path = format!("{}/{METADATA_FILE}", prefix.trim_end_matches('/'));
    let contents = reader.read(&metadata_path).map_err(|error| {
        if error.kind() == ErrorKind::MissingExtension {
            return error;
        }
        io_error(format!(
            "Failed to read the metadata file of the extension repository from '{metadata_path}': {}\nProvide the \
             key directly using `USING PUBLIC KEY '<key>'` if the repository does not serve it",
            error.raw_message()
        ))
    })?;
    parse_public_keys(&contents, &metadata_path)
}

/// `ResolveRepositoryFromHost`: the repository url the host's metadata file names.
fn resolve_repository_from_host(
    reader: &dyn MetadataReader,
    name_as_given: &str,
) -> Result<(String, String)> {
    let name = normalize_repository_name(name_as_given)?;
    if !is_host_name(&name) {
        return Err(Error::invalid_input(format!(
            "Cannot create extension repository '{name_as_given}': '{name}' is not a host name. A host has two or \
             more labels separated by dots, each label words of letters and digits joined by single dashes (or a \
             punycode label, 'xn--...'), the last label letters only, and is not localhost\nUse `WITH PREFIX '<url>'` \
             to name the repository's location directly"
        )));
    }
    let metadata_path = format!("https://{name}/{METADATA_FILE}");
    let contents = reader
        .read_https(&metadata_path, "host's metadata file")
        .map_err(|error| {
            if matches!(error.kind(), ErrorKind::MissingExtension | ErrorKind::InvalidInput) {
                return error;
            }
            io_error(format!(
                "Cannot create extension repository '{name}': {}\nA repository is resolved from its host through \
                 https://<host>/.well-known/duckdb-extension-repo.json; use `WITH PREFIX '<url>'` to name the \
                 repository's location directly",
                error.raw_message()
            ))
        })?;
    let file_error = |detail: &str| {
        io_error(format!(
            "Failed to read the extension repository metadata file '{metadata_path}': {detail}"
        ))
    };
    let document: serde_json::Value =
        serde_json::from_slice(&contents).map_err(|_| file_error("the file is not valid json"))?;
    let root = document
        .as_object()
        .ok_or_else(|| file_error("expected a json object"))?;
    let version = root
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| file_error("missing or invalid field 'version'"))?;
    if version != METADATA_FORMAT_VERSION {
        return Err(file_error(&format!(
            "it has version {version}, this version of DuckDB understands version {METADATA_FORMAT_VERSION}"
        )));
    }
    let url = root
        .get("repository_url")
        .and_then(serde_json::Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| file_error("missing or invalid field 'repository_url'"))?;
    let url = url.trim_end_matches('/').to_owned();
    if !url.starts_with("https://") {
        return Err(Error::invalid_input(format!(
            "Cannot create extension repository '{name}': the host names the repository at '{url}', but a repository \
             resolved from its host must be served over https, so that its signing keys are fetched from where the \
             host says they are"
        )));
    }
    Ok((name, url))
}

/// What `CREATE EXTENSION REPOSITORY` asked for: a name, a prefix (empty: the name is the host
/// that names it) and keys.
#[derive(Clone, Debug)]
pub(crate) struct Requested {
    pub name: String,
    pub prefix: String,
    pub public_keys: Vec<String>,
}

/// `CreateRepository`: stores a repository with its pinned keys and returns it as stored.
/// The conflict is decided before anything is fetched.
pub(crate) fn create_repository(
    settings: &Settings,
    reader: &dyn MetadataReader,
    requested: &Requested,
    on_conflict: roastedduck_ast::OnCreateConflict,
) -> Result<Repository> {
    use roastedduck_ast::OnCreateConflict;
    let from_host = requested.prefix.is_empty();
    let name = normalize_repository_name(&requested.name)?;
    if known_repository(&name).is_some() {
        return Err(Error::invalid_input(format!(
            "Cannot create extension repository '{name}': this is a built-in repository name"
        )));
    }
    if from_host && !requested.public_keys.is_empty() {
        return Err(Error::invalid_input(format!(
            "Cannot create extension repository '{name}': a repository resolved from its host takes its signing keys \
             from the repository the host names; USING PUBLIC KEY goes with WITH PREFIX"
        )));
    }
    let file_path = settings.repository_path(&name);
    if file_path.exists() {
        match on_conflict {
            OnCreateConflict::ErrorOnConflict => {
                return Err(Error::catalog(format!(
                    "Extension repository with name \"{name}\" already exists!\nUse CREATE OR REPLACE to overwrite it"
                )));
            }
            OnCreateConflict::IgnoreOnConflict => return read_repository(&file_path),
            _ => {}
        }
    }
    // From here on something is added: the opt-in applies.
    settings.check_can_create(&name, from_host)?;
    let mut repository = Repository {
        name: name.clone(),
        path: requested.prefix.clone(),
        public_keys: Vec::new(),
        kind: RepositoryType::UserProvided,
        host: String::new(),
    };
    let public_keys = if from_host {
        let (host, url) = resolve_repository_from_host(reader, &name)?;
        repository.path = url;
        repository.host = host;
        // The keys come from the prefix the host named, fetched as strictly as the host's file.
        let metadata_path = format!("{}/{METADATA_FILE}", repository.path);
        parse_public_keys(
            &reader.read_https(&metadata_path, "repository's metadata file")?,
            &metadata_path,
        )?
    } else if requested.public_keys.is_empty() {
        fetch_public_keys(reader, &repository.path)?
    } else {
        normalize_public_keys(&requested.public_keys)?
    };
    if public_keys.is_empty() {
        return Err(Error::invalid_input(format!(
            "Cannot create extension repository '{name}': no public key was provided or served"
        )));
    }
    repository.public_keys = public_keys;
    // The fetches took time: check the access again before persisting.
    settings.check_can_create(&name, from_host)?;
    let directory = Path::new(&settings.directory);
    if !directory.is_dir() {
        std::fs::create_dir_all(directory).map_err(|error| {
            io_error(format!(
                "Failed to create directory \"{}\": {}",
                settings.directory,
                roastedduck_common::os_error_text(&error)
            ))
        })?;
    }
    // Written to a temporary file first, then moved in place.
    let contents = repository_json(&repository);
    let temp_path = PathBuf::from(format!("{}.tmp-{}", file_path.to_string_lossy(), uuid_text()?));
    let write_error = |error: std::io::Error| {
        io_error(format!(
            "Cannot open file \"{}\": {}",
            temp_path.to_string_lossy(),
            roastedduck_common::os_error_text(&error)
        ))
    };
    std::fs::write(&temp_path, contents.as_bytes()).map_err(write_error)?;
    let _ = std::fs::remove_file(&file_path);
    std::fs::rename(&temp_path, &file_path).map_err(|error| {
        io_error(format!(
            "Could not rename file \"{}\": {}",
            temp_path.to_string_lossy(),
            roastedduck_common::os_error_text(&error)
        ))
    })?;
    Ok(repository)
}

/// A random UUID's text, for temporary file names (`UUID::GenerateRandomUUID`).
fn uuid_text() -> Result<String> {
    let mut bytes = [0u8; 16];
    roastedduck_crypto::generate_random_data(&mut bytes)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = bytes.iter().fold(String::with_capacity(32), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// `DropRepository`.
pub(crate) fn drop_repository(settings: &Settings, name: &str, missing_ok: bool) -> Result<()> {
    // Dropping only removes trust, so the opt-in does not gate it; a locked configuration does.
    settings.check_not_locked()?;
    let name = normalize_repository_name(name)?;
    if known_repository(&name).is_some() {
        return Err(Error::not_implemented(format!(
            "Extension repository '{name}' is built in and cannot be dropped"
        )));
    }
    let file_path = settings.repository_path(&name);
    if !file_path.exists() {
        if missing_ok {
            return Ok(());
        }
        return Err(Error::catalog(format!(
            "Extension repository with name \"{name}\" does not exist!"
        )));
    }
    std::fs::remove_file(&file_path).map_err(|error| {
        io_error(format!(
            "Could not remove file \"{}\": {}",
            file_path.to_string_lossy(),
            roastedduck_common::os_error_text(&error)
        ))
    })
}

/// `GetRepositories`: the stored repositories, by file name; files named after a built-in
/// repository are ignored.
pub(crate) fn repositories(settings: &Settings) -> Result<Vec<Repository>> {
    let directory = Path::new(&settings.directory);
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let mut files: Vec<String> = std::fs::read_dir(directory)
        .map_err(|error| {
            io_error(format!(
                "Failed to list directory \"{}\": {}",
                settings.directory,
                roastedduck_common::os_error_text(&error)
            ))
        })?
        .filter_map(std::result::Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| !kind.is_dir()))
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(FILE_EXTENSION))
        .collect();
    files.sort();
    let mut result = Vec::with_capacity(files.len());
    for file_name in files {
        let base_name = &file_name[..file_name.len() - FILE_EXTENSION.len()];
        if try_normalize_repository_name(base_name).is_some_and(|name| known_repository(&name).is_some()) {
            continue;
        }
        result.push(read_repository(&directory.join(&file_name))?);
    }
    Ok(result)
}

/// `TryGetRepository`: a stored repository by name (never a built-in one).
pub(crate) fn try_get_repository(settings: &Settings, name: &str) -> Result<Option<Repository>> {
    let Some(name) = try_normalize_repository_name(name) else {
        return Ok(None);
    };
    if known_repository(&name).is_some() {
        return Ok(None);
    }
    let file_path = settings.repository_path(&name);
    if !file_path.exists() {
        return Ok(None);
    }
    read_repository(&file_path).map(Some)
}

/// `ExtensionHelper::GetTrustedPublicKeys`: the keys, in PEM form, trusted to sign an extension
/// that came from a repository of type `kind` (for a user-provided one, the repository named
/// `name`).
///
/// - Community: the community keys, while `allow_community_extensions` is on.
/// - User provided: only the repository's own pinned keys, while it exists and is trusted (none
///   under `forbidden`, and under `hosts_only` none for a repository added by prefix).
/// - Core, and any origin not known: DuckDB's core keys only.
pub(crate) fn trusted_public_keys(
    settings: Option<&Settings>,
    allow_community: bool,
    kind: RepositoryType,
    name: &str,
) -> Result<Vec<std::borrow::Cow<'static, str>>> {
    use std::borrow::Cow;
    match kind {
        RepositoryType::Community => Ok(if allow_community {
            crate::extension_keys::COMMUNITY_KEYS
                .iter()
                .map(|key| Cow::Borrowed(*key))
                .collect()
        } else {
            Vec::new()
        }),
        RepositoryType::UserProvided => {
            // Under 'forbidden' the user repositories are distrusted entirely; 'hosts' still
            // trusts the existing ones.
            let Some(settings) = settings.filter(|settings| settings.trusts_existing_repositories()) else {
                return Ok(Vec::new());
            };
            Ok(match try_get_repository(settings, name)? {
                Some(repository) if settings.trusts_repository(&repository) => repository
                    .public_keys
                    .iter()
                    .map(|key| Cow::Owned(to_pem_public_key(key)))
                    .collect(),
                _ => Vec::new(),
            })
        }
        RepositoryType::Core => Ok(crate::extension_keys::CORE_KEYS
            .iter()
            .map(|key| Cow::Borrowed(*key))
            .collect()),
    }
}

/// `ExtensionHelper::ResolveTrustedSignatureOrigin`: the origin whose keys a load trusts. A load
/// with `FROM` trusts the origin recorded at install; autoloading (`core_only`) only the core
/// keys; a bare load the core keys, or the community keys for a community extension, never a
/// user-provided repository's own.
pub(crate) const fn resolve_trusted_signature_origin(
    has_from_clause: bool,
    core_only: bool,
    recorded_origin: RepositoryType,
) -> RepositoryType {
    if has_from_clause {
        return recorded_origin;
    }
    if core_only {
        return RepositoryType::Core;
    }
    if matches!(recorded_origin, RepositoryType::Community) {
        return RepositoryType::Community;
    }
    RepositoryType::Core
}

/// The type an install info records (`ExtensionRepositoryType`'s number), as a type; an
/// unknown number is the core fallback.
pub(crate) const fn repository_type_from_number(number: u8) -> RepositoryType {
    match number {
        1 => RepositoryType::Community,
        2 => RepositoryType::UserProvided,
        _ => RepositoryType::Core,
    }
}

/// `ExtensionRepositoryType`'s number, as an install info records it.
pub(crate) const fn repository_type_number(kind: RepositoryType) -> u8 {
    match kind {
        RepositoryType::Core => 0,
        RepositoryType::Community => 1,
        RepositoryType::UserProvided => 2,
    }
}

/// `duckdb_extension_repositories()`: the built-in repositories, then the ones the user added.
pub(crate) fn table_function() -> roastedduck_function::TableFunctionSet {
    use std::sync::Arc;

    use roastedduck_function::{FunctionData, TableFunction, TableFunctionBindOutput, TableFunctionSet};
    use roastedduck_types::{DataChunk, LogicalType, Value, Vector};

    #[derive(Debug)]
    struct Rows(Vec<Vec<Value>>);
    impl FunctionData for Rows {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
    fn types() -> Vec<LogicalType> {
        vec![
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            LogicalType::list(LogicalType::VARCHAR),
            LogicalType::list(LogicalType::VARCHAR),
            LogicalType::VARCHAR,
        ]
    }
    let function = TableFunction::new("duckdb_extension_repositories", Vec::new())
        .with_bind(|input| {
            let context = input
                .binder
                .and_then(|binder| binder.downcast_ref::<roastedduck_planner::ClientContext>())
                .ok_or_else(|| {
                    Error::internal("duckdb_extension_repositories bound without a client context")
                })?;
            let source = context.function_client.settings();
            let settings = Settings::from_settings(|name| {
                source
                    .as_ref()
                    .and_then(|source| source.current_setting(name).ok())
            });
            let mut entries: Vec<Repository> = KNOWN_REPOSITORIES
                .iter()
                .filter_map(|(name, _, _)| known_repository(name))
                .collect();
            entries.extend(repositories(&settings)?);
            // Only user-provided repositories have keys of their own.
            let list = |values: Vec<Value>| {
                if values.is_empty() {
                    Value::null(LogicalType::list(LogicalType::VARCHAR))
                } else {
                    Value::list(LogicalType::VARCHAR, values)
                }
            };
            let rows = entries
                .into_iter()
                .map(|repository| {
                    vec![
                        Value::varchar(&repository.name),
                        Value::varchar(&repository.path),
                        Value::varchar(repository.kind.name()),
                        list(
                            repository
                                .public_keys
                                .iter()
                                .map(|key| Value::varchar(public_key_fingerprint(key)))
                                .collect(),
                        ),
                        list(repository.public_keys.iter().map(Value::varchar).collect()),
                        if repository.host.is_empty() {
                            Value::null(LogicalType::VARCHAR)
                        } else {
                            Value::varchar(&repository.host)
                        },
                    ]
                })
                .collect();
            Ok(TableFunctionBindOutput {
                return_types: types(),
                names: [
                    "repository_name",
                    "prefix",
                    "type",
                    "key_fingerprints",
                    "public_keys",
                    "host",
                ]
                .map(Into::into)
                .to_vec(),
                bind_data: Some(Arc::new(Rows(rows))),
            })
        })
        .with_scan(|data, _, state, output| {
            let rows = &data
                .and_then(|data| data.as_any().downcast_ref::<Rows>())
                .ok_or_else(|| Error::internal("duckdb_extension_repositories without rows"))?
                .0;
            let start = usize::try_from(state.position)
                .unwrap_or(usize::MAX)
                .min(rows.len());
            let end = (start + roastedduck_common::STANDARD_VECTOR_SIZE).min(rows.len());
            let mut vectors: Vec<Vector> = types()
                .into_iter()
                .map(|ty| Vector::flat(ty, (end - start).max(1)))
                .collect();
            for (position, row) in rows[start..end].iter().enumerate() {
                for (vector, value) in vectors.iter_mut().zip(row) {
                    vector.set_value(position, value)?;
                }
            }
            *output = DataChunk::new(vectors, end - start);
            state.position = end as u64;
            Ok(end < rows.len())
        });
    let mut set = TableFunctionSet::new("duckdb_extension_repositories");
    set.add(function);
    set
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAt9+KeDkWJa7SiBb7AMdXAPV2qpRunztoC2c7DtRmN9+Lq2YQm4rMQmmAQcwyxTxcK8vwPKOiE4mLMwmQMvTty9tL+buREfvg5KJ+FY3Bv05cZYsf7VuYgUDcw41zSEE5W1thh5PiafcrMn7CPF0jN0oFfVvAHB/fAM0yaZGPKs3WYqnHAHa6v/cVMeiWZ/lQORCBqqL2hii1fEiuIqw6AOEoZVsN0/lqm7GfnD899zrzLOPRuP4YFg46drL1UyNdg+4TquJ2OV9kR4CAfdGRexqHFWLmoxkTfnUxJ4yL+gkV57K1H+smEdKrDhDX68pEFM/34E2eVKZoRU/0paxDZQIDAQAB";

    #[test]
    fn fingerprints_match_duckdb() {
        assert_eq!(
            public_key_fingerprint(KEY),
            "sha256:172c29bbb3cd41c70a8225d36ba3a53c94ca9236389fba11a71d45ef0524fa3b"
        );
    }

    #[test]
    fn pem_and_compact_keys_agree() {
        assert_eq!(to_compact_public_key(&to_pem_public_key(KEY)).unwrap(), KEY);
        assert!(to_compact_public_key("not a key").is_err());
        assert!(to_compact_public_key(&KEY[..64]).is_err());
    }

    /// `GetTrustedPublicKeys`: a user-provided repository trusts only its own pinned keys,
    /// never DuckDB's core or community keys, and none while it is not trusted.
    #[test]
    fn trusted_keys_by_origin() {
        struct NoReader;
        impl MetadataReader for NoReader {
            fn read(&self, path: &str) -> Result<Vec<u8>> {
                panic!("read {path}")
            }
            fn read_https(&self, url: &str, _: &str) -> Result<Vec<u8>> {
                panic!("read {url}")
            }
        }
        let directory = std::env::temp_dir().join(format!("roastedduck-trusted-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let settings = |access| Settings {
            access,
            directory: directory.to_string_lossy().into_owned(),
            locked: false,
        };
        let allowed = settings(Access::Allowed);
        create_repository(
            &allowed,
            &NoReader,
            &Requested {
                name: "r1".into(),
                prefix: "/served/r1".into(),
                public_keys: vec![KEY.into()],
            },
            roastedduck_ast::OnCreateConflict::ErrorOnConflict,
        )
        .unwrap();
        let keys = |settings: &Settings, community, kind, name| {
            trusted_public_keys(Some(settings), community, kind, name)
                .unwrap()
                .into_iter()
                .map(|key| to_compact_public_key(&key).unwrap())
                .collect::<Vec<_>>()
        };
        let compact = |keys: &[&str]| {
            keys.iter()
                .map(|key| to_compact_public_key(key).unwrap())
                .collect::<Vec<_>>()
        };
        let core = compact(crate::extension_keys::CORE_KEYS);
        let community = compact(crate::extension_keys::COMMUNITY_KEYS);
        for access in [Access::Hosts, Access::Allowed] {
            assert_eq!(
                keys(&settings(access), true, RepositoryType::UserProvided, "r1"),
                vec![KEY.to_owned()]
            );
        }
        let none: Vec<String> = Vec::new();
        // A repository added by prefix under hosts_only, any under forbidden, one not stored.
        for (access, name) in [
            (Access::HostsOnly, "r1"),
            (Access::Forbidden, "r1"),
            (Access::Allowed, "r2"),
        ] {
            assert_eq!(
                keys(&settings(access), true, RepositoryType::UserProvided, name),
                none
            );
        }
        assert_eq!(
            trusted_public_keys(None, true, RepositoryType::UserProvided, "r1")
                .unwrap()
                .len(),
            0
        );
        assert_eq!(keys(&allowed, true, RepositoryType::Core, ""), core);
        assert_eq!(keys(&allowed, true, RepositoryType::Core, "r1"), core);
        assert_eq!(keys(&allowed, true, RepositoryType::Community, ""), community);
        assert_eq!(keys(&allowed, false, RepositoryType::Community, ""), none);
        assert!(core.iter().chain(&community).all(|key| key != KEY));
        // `ResolveTrustedSignatureOrigin`: FROM trusts the recorded origin; a bare load the
        // core keys, or the community keys for a community extension; autoloading the core.
        for recorded in [
            RepositoryType::Core,
            RepositoryType::Community,
            RepositoryType::UserProvided,
        ] {
            assert_eq!(resolve_trusted_signature_origin(true, false, recorded), recorded);
            assert_eq!(
                resolve_trusted_signature_origin(false, true, recorded),
                RepositoryType::Core
            );
        }
        for (recorded, trusted) in [
            (RepositoryType::Community, RepositoryType::Community),
            (RepositoryType::UserProvided, RepositoryType::Core),
            (RepositoryType::Core, RepositoryType::Core),
        ] {
            assert_eq!(resolve_trusted_signature_origin(false, false, recorded), trusted);
        }
        std::fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn host_names() {
        assert!(is_host_name("carlopi.github.io"));
        assert!(is_host_name("xn--bcher-kva.example"));
        assert!(!is_host_name("xn"));
        assert!(!is_host_name("localhost"));
        assert!(!is_host_name("127.0.0.1"));
        assert!(!is_host_name("a--b.com"));
    }
}
