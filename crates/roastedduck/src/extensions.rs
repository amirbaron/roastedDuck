//! `LOAD` / `INSTALL` (DuckDB's `ExtensionHelper::LoadExternalExtension` and
//! `InstallExtension`). The extensions DuckDB links statically are built in; loading
//! them does nothing. External files use the embedding's C API adapter.

use std::io::{Read, Seek, SeekFrom, Write};

use roastedduck_ast::{LoadInfo, LoadType};
use roastedduck_common::string_util::{candidates_message_bytes, top_n_jaro_winkler};
use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format};

use crate::extension_repositories::RepositoryType;

/// The extensions DuckDB knows, with their descriptions (`internal_extensions`).
const DEFAULT_EXTENSIONS: [(&str, &str); 31] = [
    ("core_functions", "Core function library"),
    (
        "icu",
        "Adds support for time zones and collations using the ICU library",
    ),
    ("excel", "Adds support for Excel-like format strings"),
    ("parquet", "Adds support for reading and writing parquet files"),
    ("tpch", "Adds TPC-H data generation and query support"),
    ("tpcds", "Adds TPC-DS data generation and query support"),
    (
        "httpfs",
        "Adds support for reading and writing files over a HTTP(S) connection",
    ),
    ("json", "Adds support for JSON operations"),
    ("autocomplete", "Adds support for autocomplete in the shell"),
    ("motherduck", "Enables motherduck integration with the system"),
    ("mysql_scanner", "Adds support for connecting to a MySQL database"),
    (
        "odbc_scanner",
        "Adds support for connecting to remote databases over ODBC",
    ),
    (
        "sqlite_scanner",
        "Adds support for reading and writing SQLite database files",
    ),
    (
        "postgres_scanner",
        "Adds support for connecting to a Postgres database",
    ),
    ("inet", "Adds support for IP-related data types and functions"),
    (
        "spatial",
        "Geospatial extension that adds support for working with spatial data and functions",
    ),
    ("aws", "Provides features that depend on the AWS SDK"),
    (
        "azure",
        "Adds a filesystem abstraction for Azure blob storage to DuckDB",
    ),
    ("encodings", "All unicode encodings to UTF-8"),
    ("iceberg", "Adds support for Apache Iceberg"),
    (
        "vss",
        "Adds indexing support to accelerate Vector Similarity Search",
    ),
    ("delta", "Adds support for Delta Lake"),
    ("fts", "Adds support for Full-Text Search Indexes"),
    ("ui", "Adds local UI for DuckDB"),
    ("ducklake", "Adds support for DuckLake, SQL as a Lakehouse Format"),
    ("quack", "The DuckDB 'Quack' Client/Server Protocol"),
    (
        "vortex",
        "Adds support for reading and writing files using the Vortex file format",
    ),
    ("lance", "Adds support for querying Lance datasets"),
    ("avro", "Adds support for reading Avro files"),
    ("unity_catalog", "Adds support for connecting to Unity Catalog"),
    ("legacy_parser", "Adds the SQL parser DuckDB used up to 1.5"),
];

/// The extensions the reference build links (loading them is a no-op).
const LINKED_EXTENSIONS: [&str; 17] = [
    "core_functions",
    "avro",
    "postgres_scanner",
    "azure",
    "aws",
    "httpfs",
    "fts",
    "excel",
    "quack",
    "vss",
    "icu",
    "parquet",
    "tpch",
    "tpcds",
    "json",
    "autocomplete",
    "legacy_parser",
];

/// `internal_aliases`.
const ALIASES: [(&str, &str); 10] = [
    ("http", "httpfs"),
    ("https", "httpfs"),
    ("md", "motherduck"),
    ("mysql", "mysql_scanner"),
    ("odbc", "odbc_scanner"),
    ("s3", "httpfs"),
    ("postgres", "postgres_scanner"),
    ("sqlite", "sqlite_scanner"),
    ("sqlite3", "sqlite_scanner"),
    ("uc_catalog", "unity_catalog"),
];

/// `ApplyExtensionAlias`.
fn apply_extension_alias(name: &[u8]) -> ByteString {
    let lower = ByteString::from(name.to_ascii_lowercase());
    ALIASES
        .iter()
        .find(|(alias, _)| alias.as_bytes() == lower.as_bytes())
        .map_or(lower, |(_, extension)| (*extension).into())
}

/// `IsFullPath`.
fn is_full_path(extension: &[u8]) -> bool {
    extension.iter().any(|byte| b"./\\".contains(byte))
}

/// `CreateSuggestions`: the candidates message, and whether the name is an extension.
fn create_suggestions(extension: &[u8]) -> (ByteString, bool) {
    let lower = ByteString::from(extension.to_ascii_lowercase());
    let mut candidates: Vec<ByteString> = DEFAULT_EXTENSIONS
        .iter()
        .map(|(name, _)| (*name).into())
        .collect();
    candidates.extend(ALIASES.iter().map(|(alias, _)| (*alias).into()));
    let closest = top_n_jaro_winkler(&candidates, &lower);
    if closest.contains(&lower) {
        return (
            byte_format!("Extension \"{extension}\" is an existing extension.\n"),
            true,
        );
    }
    (candidates_message_bytes(&closest, b"Candidate extensions"), false)
}

/// `DuckDBPlatform()`: the platform name of this build.
pub(crate) fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            "osx_arm64"
        } else {
            "osx_amd64"
        }
    } else if cfg!(target_arch = "aarch64") {
        "linux_arm64"
    } else {
        "linux_amd64"
    }
}

/// The version directory of extension paths and URLs (`GetVersionDirectoryName`: the
/// library version of a release).
const VERSION_DIRECTORY: &str = roastedduck_common::LIBRARY_VERSION;

/// The extension repositories known by name (`ExtensionRepository::TryGetRepositoryUrl`).
const REPOSITORIES: [(&str, &str); 5] = [
    ("core", "http://extensions.duckdb.org"),
    ("core_nightly", "http://nightly-extensions.duckdb.org"),
    ("community", "http://community-extensions.duckdb.org"),
    ("local_build_debug", "./build/debug/repository"),
    ("local_build_release", "./build/release/repository"),
];

/// The servers that hold the same extensions as a known repository, for when that one is
/// unavailable (`TryGetBackupRepositoryUrl`).
const BACKUP_REPOSITORIES: [(&str, &str); 2] = [
    (
        "http://extensions.duckdb.org",
        "http://extensions.duckdb-backup.org",
    ),
    (
        "http://community-extensions.duckdb.org",
        "http://community-extensions.duckdb-backup.org",
    ),
];

/// `ExtensionRepository::IsOfficialRepositoryUrl`, over http or https.
fn is_official_repository_url(url: &[u8]) -> bool {
    let Some(location) = url
        .strip_prefix(b"http://")
        .or_else(|| url.strip_prefix(b"https://"))
    else {
        return false;
    };
    let known = REPOSITORIES.iter().map(|(_, url)| *url);
    let backups = BACKUP_REPOSITORIES.iter().map(|(_, backup)| *backup);
    known
        .chain(backups)
        .filter_map(|url| url.strip_prefix("http://"))
        .any(|host| {
            location
                .strip_prefix(host.as_bytes())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(b"/"))
        })
}

/// `VerifyCanDownloadExtension`: with external access disabled, only the official
/// repositories and those in `allowed_directories` or `allowed_paths` may be contacted.
fn verify_can_download(url: &[u8]) -> Result<()> {
    use roastedduck_function::file_system::can_access_file;
    // With httpfs loaded http repositories are read over https, so either form may be allowed.
    let allowed = is_official_repository_url(url)
        || can_access_file(url)
        || url
            .strip_prefix(b"https://")
            .is_some_and(|rest| can_access_file(byte_format!("http://{rest}")));
    if allowed {
        return Ok(());
    }
    Err(Error::new_bytes(
        ErrorKind::Permission,
        byte_format!(
            "Cannot download extension from \"{url}\" - external access is disabled by configuration. \
             Add the repository to allowed_directories to allow it"
        ),
    ))
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "non-Unix native path conversion is fallible"
)]
pub(crate) fn native_path(bytes: &[u8]) -> Result<std::path::PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::path::PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        let text = std::str::from_utf8(bytes)
            .map_err(|_| Error::invalid_input("Invalid UTF-8 in filesystem path"))?;
        Ok(text.into())
    }
}
/// The settings that locate extensions and their repository.
#[derive(Debug, Clone)]
pub(crate) struct ExtensionConfig {
    /// Ordered lookup/catalog directories, with version and platform included.
    /// INSTALL uses the first entry (`ExtensionHelper::GetExtensionDirectoryPath`).
    directories: Vec<String>,
    /// `custom_extension_repository`.
    custom_repository: Option<String>,
    /// `allow_community_extensions`: whether the community keys are trusted.
    allow_community: bool,
}

impl ExtensionConfig {
    /// Reads `extension_directory`, `extension_directories` and
    /// `custom_extension_repository` through `setting`; the directory defaults to
    /// `~/.duckdb/extensions`.
    pub(crate) fn from_settings(setting: impl Fn(&str) -> Option<roastedduck_types::Value>) -> Self {
        let text = |name: &str| {
            setting(name)
                .filter(|value| !value.is_null())
                .and_then(|value| value.to_varchar().ok())
                .filter(|text| !text.is_empty())
        };
        let mut bases: Vec<String> = text("extension_directory").into_iter().collect();
        if let Some(value) = setting("extension_directories")
            && let Some(configured) = value.children()
        {
            bases.extend(
                configured
                    .iter()
                    .filter_map(|directory| directory.to_varchar().ok()),
            );
        }
        if bases.is_empty() {
            bases.push("~/.duckdb/extensions".to_owned());
        }
        let directories = bases
            .into_iter()
            .map(|base| {
                let base = roastedduck_function::file_system::expand_path(&base);
                let separator = if base.is_empty() { "" } else { "/" };
                format!("{base}{separator}{VERSION_DIRECTORY}/{}", platform())
            })
            .collect();
        Self {
            directories,
            custom_repository: text("custom_extension_repository"),
            allow_community: setting("allow_community_extensions")
                .and_then(|value| value.as_bool())
                .unwrap_or(true),
        }
    }

    /// `ComputeLocalExtensionPath`: the file of `name` in `directory`, in the folder of the
    /// user-provided repository `repository` if one is given.
    fn local_extension_path(directory: &str, repository: Option<&str>, name: &[u8]) -> ByteString {
        match repository {
            Some(repository) => {
                byte_format!("{directory}/repositories/{repository}/{name}.duckdb_extension")
            }
            None => byte_format!("{directory}/{name}.duckdb_extension"),
        }
    }

    /// Whether the extension `name` of the user-provided repository `repository` is installed.
    pub(crate) fn is_installed_from(&self, repository: &str, name: &str) -> Result<bool> {
        Ok(self.extension_path(Some(repository), name.as_bytes())?.1)
    }

    /// The first existing candidate in the directories, or the first path for a missing-file
    /// error, and whether it exists.
    fn extension_path(&self, repository: Option<&str>, name: &[u8]) -> Result<(ByteString, bool)> {
        for directory in &self.directories {
            let path = Self::local_extension_path(directory, repository, name);
            if native_path(&path)?.is_file() {
                return Ok((path, true));
            }
        }
        Ok((
            Self::local_extension_path(&self.directories[0], repository, name),
            false,
        ))
    }

    /// `ExtensionHelper::ExtensionDirectory`: the directory, created if missing through
    /// the client's file system.
    fn create_directory(&self) -> Result<&str> {
        let directory = &self.directories[0];
        roastedduck_function::file_system::verify_can_access_directory(directory)?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o755);
        }
        builder.create(directory).map_err(|error| {
            Error::new(
                ErrorKind::Io,
                format!("Failed to create directory \"{directory}\": {error}"),
            )
        })?;
        Ok(directory)
    }
}

/// An extension repository (`ExtensionRepository`).
struct Repository {
    path: ByteString,
    /// The repository's name, empty for a url not known (`ExtensionRepository::name`).
    name: String,
    /// Which keys sign its extensions: a property of the repository, never derived from a url
    /// (`ExtensionRepository::type`).
    kind: RepositoryType,
}

impl Repository {
    /// `GetRepositoryByUrl`: a url's repository, named if it is a built-in one, always of the
    /// core type.
    fn by_url(url: ByteString) -> Self {
        let known = repository_name(&url);
        Self {
            name: if known == url {
                String::new()
            } else {
                String::from_utf8_lossy(&known).into_owned()
            },
            path: url,
            kind: RepositoryType::Core,
        }
    }
}

/// The `repository_type` an install records (`ExtensionRepositoryType`; none is the core type).
fn repository_type(repository: Option<&Repository>) -> u8 {
    crate::extension_repositories::repository_type_number(
        repository.map_or(RepositoryType::Core, |repository| repository.kind),
    )
}

/// What decides the keys an extension's signature is checked against
/// (`ExtensionHelper::GetTrustedPublicKeys`): the user-provided repositories and
/// `allow_community_extensions`.
#[derive(Clone, Copy)]
struct Trust<'a> {
    repositories: Option<&'a crate::extension_repositories::Settings>,
    allow_community: bool,
}

impl Trust<'_> {
    /// The keys trusted for an extension of a repository of type `kind` named `name`.
    fn keys(self, kind: RepositoryType, name: &[u8]) -> Result<Vec<std::borrow::Cow<'static, str>>> {
        crate::extension_repositories::trusted_public_keys(
            self.repositories,
            self.allow_community,
            kind,
            &String::from_utf8_lossy(name),
        )
    }
}

/// The `repository_name` an install records (`options.repository->name`): the repository's
/// name, `core` for the default repository, empty for a url no repository is known by.
fn repository_name_of(repository: Option<&Repository>) -> ByteString {
    repository
        .map(|repository| ByteString::from(repository.name.as_str()))
        .unwrap_or_default()
}

/// `ExtensionInstallDocumentationLink`.
fn documentation_link(name: &[u8]) -> ByteString {
    byte_format!(
        "https://duckdb.org/docs/current/extensions/troubleshooting?version={VERSION_DIRECTORY}&platform={}&extension={name}",
        platform()
    )
}

/// `Binder::Bind(LoadStatement &)`: a repository given by name must be known, built in or
/// added by the user.
fn check_repository_alias(
    info: &LoadInfo,
    repositories: &crate::extension_repositories::Settings,
) -> Result<()> {
    if info.repo_is_alias
        && !info.repository.is_empty()
        && !REPOSITORIES
            .iter()
            .any(|(name, _)| name.as_bytes() == info.repository.as_bytes())
        && crate::extension_repositories::try_get_repository(
            repositories,
            &String::from_utf8_lossy(&info.repository),
        )?
        .is_none()
    {
        let repository = &info.repository;
        return Err(Error::binder(byte_format!(
            "'{repository}' is not a known repository name. Are you trying to query from a repository by path? Use \
             single quotes: `FROM '{repository}'`"
        )));
    }
    Ok(())
}

/// `INSTALL` / `FORCE INSTALL` (`PhysicalLoad::GetDataInternal` and
/// `ExtensionHelper::InstallExtensionInternal`). Returns the name of the repository the install
/// resolved to (`InstallFromRepository`), empty for a bare install or an unknown url: where
/// `INSTALL ... AND LOAD` loads from.
fn install_extension(
    info: &LoadInfo,
    config: &ExtensionConfig,
    database: &crate::Database,
    repositories: &crate::extension_repositories::Settings,
) -> Result<String> {
    install_extension_options(info, config, database, false, Some(repositories), None)
}

fn repository_url(base: &[u8], name: &[u8], version: &[u8]) -> ByteString {
    if version.is_empty() {
        byte_format!(
            "{base}/{VERSION_DIRECTORY}/{}/{name}.duckdb_extension.gz",
            platform()
        )
    } else {
        byte_format!(
            "{base}/{name}/{version}/{VERSION_DIRECTORY}/{}/{name}.duckdb_extension.gz",
            platform()
        )
    }
}

/// Do not recursively autoload the HTTPS transport for its own install.
/// A registered filesystem can supply HTTPS independently of HTTPFS.
fn check_bootstrap_url(database: &crate::Database, base: &[u8], name: &[u8]) -> Result<()> {
    if name == b"httpfs" && base.starts_with(b"https://") && !database.httpfs_loaded() {
        let url = repository_url(base, name, b"");
        if !roastedduck_storage::file_system::DatabaseFileSystem::for_path(&url).is_registered() {
            let source = url.strip_suffix(b".gz").unwrap_or(&url);
            return Err(Error::new_bytes(
                ErrorKind::Io,
                byte_format!("Failed to install remote extension \"{name}\" from url \"{source}\""),
            ));
        }
    }
    Ok(())
}

pub(crate) fn named_load(name: &[u8], load_type: LoadType) -> LoadInfo {
    LoadInfo {
        filename: name.into(),
        load_type,
        repository: ByteString::new(),
        version: ByteString::new(),
        repo_is_alias: false,
        alias: ByteString::new(),
        repository_url: String::new(),
        public_keys: Vec::new(),
        on_conflict: roastedduck_ast::OnCreateConflict::ErrorOnConflict,
        missing_ok: false,
        load_after_install: false,
    }
}

/// The bundled AWS credential provider does not register the external
/// resource types. Honor an explicit automatic installation repository
/// for these providers, using the normal origin and signature checks.
pub(crate) fn autoload_resource_provider(connection: &crate::Connection, name: &str) -> Result<()> {
    let database = connection.database();
    let setting = |key: &str| connection.current_setting(key).ok();
    let mut config = ExtensionConfig::from_settings(setting);
    let repository = setting("autoinstall_extension_repository")
        .filter(|value| !value.is_null())
        .and_then(|value| value.to_varchar().ok())
        .filter(|path| !path.is_empty())
        .or_else(|| config.custom_repository.take());
    if repository.is_none()
        || !setting("autoinstall_known_extensions")
            .and_then(|value| value.as_bool())
            .unwrap_or(false)
    {
        return database.autoload_extension(name);
    }
    config.custom_repository = repository;
    let repositories = crate::extension_repositories::Settings::from_settings(setting);
    let info = named_load(name.as_bytes(), LoadType::Install);
    install_from_source(&info, &config, database, false, Some(&repositories), None)?;
    try_initial_load(
        name.as_bytes(),
        None,
        b"",
        &config,
        database,
        Trust {
            repositories: Some(&repositories),
            allow_community: config.allow_community,
        },
    )
}

/// An install; `recorded_kind` is the repository type an update keeps from the install info
/// (`UpdateExtensionInternal`'s `repository_from_info.type`).
fn install_extension_options(
    info: &LoadInfo,
    config: &ExtensionConfig,
    database: &crate::Database,
    use_etags: bool,
    repositories: Option<&crate::extension_repositories::Settings>,
    recorded_kind: Option<RepositoryType>,
) -> Result<String> {
    // These first-party implementations ship in the engine. Installing by name
    // must not download an unrelated C++ binary or require a writable cache.
    if !is_full_path(&info.filename) {
        let name = apply_extension_alias(&info.filename);
        if matches!(
            name.as_bytes(),
            b"fts" | b"vss" | b"httpfs" | b"aws" | b"azure" | b"avro" | b"excel" | b"quack"
        ) {
            if !info.repository.is_empty() || !info.version.is_empty() {
                return Err(Error::invalid_input(byte_format!(
                    "Extension '{name}' is bundled with roastedDuck and cannot be installed from another repository or version. Use LOAD {name}; upgrade roastedDuck to update its compatible implementation."
                )));
            }
            if let Some(base) = &config.custom_repository {
                check_bootstrap_url(database, base.as_bytes(), &name)?;
            }
            return Ok(String::new());
        }
    }
    install_from_source(info, config, database, use_etags, repositories, recorded_kind)
}

/// Install from an actual repository or file after resolving bundled
/// implementations. Resource providers may need capabilities that the
/// bundled extension does not register.
fn install_from_source(
    info: &LoadInfo,
    config: &ExtensionConfig,
    database: &crate::Database,
    use_etags: bool,
    repositories: Option<&crate::extension_repositories::Settings>,
    recorded_kind: Option<RepositoryType>,
) -> Result<String> {
    let force = info.load_type == LoadType::ForceInstall;
    let trust = Trust {
        repositories,
        allow_community: config.allow_community,
    };
    // `InstallFromRepository`: a repository the user added, a built-in name or a url.
    let user_repository = match repositories {
        Some(repositories) if !info.repository.is_empty() => {
            crate::extension_repositories::try_get_repository(
                repositories,
                &String::from_utf8_lossy(&info.repository),
            )?
        }
        _ => None,
    };
    let mut repository = if let Some(user_repository) = &user_repository {
        Some(Repository {
            path: user_repository.path.as_str().into(),
            name: user_repository.name.clone(),
            kind: RepositoryType::UserProvided,
        })
    } else if info.repository.is_empty() {
        None
    } else if info.repo_is_alias {
        crate::extension_repositories::known_repository(&String::from_utf8_lossy(&info.repository)).map(
            |known| Repository {
                path: known.path.as_str().into(),
                name: known.name,
                kind: known.kind,
            },
        )
    } else {
        let mut repository = Repository::by_url(info.repository.clone());
        if let Some(kind) = recorded_kind {
            repository.kind = kind;
        }
        Some(repository)
    };
    let resolved_name = repository
        .as_ref()
        .map(|repository| repository.name.clone())
        .unwrap_or_default();
    let mut directory = config.create_directory()?.to_owned();
    // `InstallExternalExtension`: a user-provided repository installs into a folder of its own,
    // and only while it is trusted.
    if let (Some(user_repository), Some(repositories)) = (&user_repository, repositories) {
        if !repositories.trusts_repository(user_repository) {
            return Err(repositories.untrusted_install_error(user_repository));
        }
        directory = format!("{directory}/repositories/{}", user_repository.name);
        // `FileSystem::GetLocal(db).CreateDirectoriesRecursive`.
        roastedduck_function::file_system::verify_can_access_directory(&directory)?;
        std::fs::create_dir_all(native_path(directory.as_bytes())?).map_err(|error| {
            Error::new(
                ErrorKind::Io,
                format!("Failed to create directory \"{directory}\": {error}"),
            )
        })?;
    }
    let directory = directory.as_str();
    let extension = &info.filename;
    let base_name = extension
        .rsplit(|byte| matches!(byte, b'/' | b'\\'))
        .next()
        .unwrap_or(extension)
        .split(|byte| *byte == b'.')
        .next()
        .unwrap_or_default();
    let name = apply_extension_alias(base_name);
    let local_path = byte_format!("{directory}/{name}.duckdb_extension");
    if native_path(&local_path)?.exists() && !force {
        // Installed already: only a different origin is an error.
        check_origin(&local_path, &name, extension, repository.as_ref())?;
        return Ok(resolved_name);
    }
    if is_full_path(extension) && repository.is_some() {
        return Err(Error::invalid_input(
            "Cannot pass both a repository and a full path url",
        ));
    }
    if !is_full_path(extension) && repository.is_none() {
        // `GetDefaultRepository`: the custom repository is unnamed, both are of the core type.
        repository = Some(match &config.custom_repository {
            Some(custom) => Repository {
                path: custom.as_str().into(),
                name: String::new(),
                kind: RepositoryType::Core,
            },
            None => Repository {
                path: REPOSITORIES[0].1.into(),
                name: REPOSITORIES[0].0.to_owned(),
                kind: RepositoryType::Core,
            },
        });
    }
    if is_full_path(extension) {
        if extension.starts_with(b"http://") {
            install_from_http_url(
                extension,
                None,
                &name,
                &local_path,
                None,
                database,
                trust,
                force,
                use_etags,
            )?;
        } else {
            direct_install(extension, extension, &local_path, None, database, trust)?;
        }
        return Ok(resolved_name);
    }
    let Some(repository) = repository else {
        return Err(Error::internal("INSTALL without a repository"));
    };
    let mut url = repository_url(&repository.path, &name, &info.version);
    let mut backup_url = BACKUP_REPOSITORIES
        .iter()
        .find(|(primary, _)| primary.as_bytes() == repository.path.as_bytes())
        .map(|(_, backup)| repository_url(backup.as_bytes(), &name, &info.version));
    // InstallFromRepository promotes HTTP once the HTTPFS HTTPUtil is loaded.
    // The recorded repository origin itself remains unchanged.
    if database.httpfs_loaded() {
        for url in std::iter::once(&mut url).chain(&mut backup_url) {
            if let Some(rest) = url.strip_prefix(b"http://") {
                *url = byte_format!("https://{rest}");
            }
        }
    }
    if repository.path.starts_with(b"http://") || repository.path.starts_with(b"https://") {
        install_from_http_url(
            &url,
            backup_url.as_deref(),
            &name,
            &local_path,
            Some(&repository),
            database,
            trust,
            force,
            use_etags,
        )?;
    } else {
        direct_install(&url, &name, &local_path, Some(&repository), database, trust)?;
    }
    Ok(resolved_name)
}

/// `ThrowErrorOnMismatchingExtensionOrigin` for an installed extension.
fn check_origin(
    local_path: &[u8],
    name: &[u8],
    extension: &[u8],
    repository: Option<&Repository>,
) -> Result<()> {
    let info_path = byte_format!("{local_path}.info");
    if !native_path(&info_path)?.exists() {
        return Ok(());
    }
    let installed = read_install_info(&info_path, name)?;
    if installed.mode != InstallMode::Repository {
        return Ok(());
    }
    let mismatch = |kind: &str, origin: &[u8]| {
        Err(Error::invalid_input(byte_format!(
            "Installing extension '{name}' failed. The extension is already installed but the origin is different.\n\
             Currently installed extension is from repository '{}', while the extension to be installed is from \
             {kind} '{origin}'.\nTo solve this rerun this command with `FORCE INSTALL`",
            installed.repository_url
        )))
    };
    if let Some(repository) = repository
        && installed.repository_url != repository.path
    {
        return mismatch("repository", &repository.path);
    }
    if is_full_path(extension) {
        return mismatch("custom_path", extension);
    }
    Ok(())
}

/// `DirectInstallExtension`: installs the extension file at `path`.
fn direct_install(
    path: &[u8],
    name: &[u8],
    destination: &[u8],
    repository: Option<&Repository>,
    database: &crate::Database,
    trust: Trust<'_>,
) -> Result<()> {
    // Local INSTALL explicitly uses C++'s local filesystem, which reads `file:` urls as the
    // paths they name (`GetFileUrlOffset`). Recognized remote schemes go through the
    // registered filesystem selected for the statement.
    use roastedduck_function::file_system::{strip_file_url, verify_can_access_file};
    let local_path = |path: &[u8]| native_path(strip_file_url(path));
    let exists_at = |path: &[u8]| -> Result<bool> {
        let backend = roastedduck_storage::file_system::DatabaseFileSystem::for_path(path);
        if roastedduck_function::file_system::is_remote_file(path) && backend.is_registered() {
            backend.exists(path)
        } else {
            Ok(roastedduck_function::file_system::is_remote_file(path) || local_path(path)?.exists())
        }
    };
    let source_io_error = |error: std::io::Error| {
        roastedduck_storage::file_system::callback_error(&error)
            .unwrap_or_else(|| Error::new(ErrorKind::Io, error.to_string()))
    };
    let mut file = ByteString::from(path);
    verify_can_access_file(&file)?;
    let mut exists = exists_at(&file)?;
    if !exists && let Some(stripped) = file.strip_suffix(b".gz") {
        file = stripped.into();
        verify_can_access_file(&file)?;
        exists = exists_at(&file)?;
    }
    if !exists && !roastedduck_function::file_system::is_remote_file(&file) {
        return Err(Error::new_bytes(
            ErrorKind::Io,
            byte_format!(
                "Failed to install local extension \"{name}\", no access to the file at PATH \"{file}\"\n"
            ),
        ));
    }
    if !exists && file.starts_with(b"https://") {
        return Err(Error::new_bytes(
            ErrorKind::Io,
            byte_format!("Failed to install remote extension \"{name}\" from url \"{file}\""),
        ));
    }
    let metadata = InstallInfo {
        mode: if repository.is_some() {
            InstallMode::Repository
        } else {
            InstallMode::CustomPath
        },
        full_path: file.clone(),
        repository_url: repository
            .map(|repository| repository.path.clone())
            .unwrap_or_default(),
        version: ByteString::new(),
        etag: ByteString::new(),
        repository_type: repository_type(repository),
        repository_name: repository_name_of(repository),
        signature_key_fingerprint: ByteString::new(),
    };
    write_installed_extension(destination, name, metadata, database, trust, |output| {
        let backend = roastedduck_storage::file_system::DatabaseFileSystem::for_path(&file);
        let mut input = if roastedduck_function::file_system::is_remote_file(&file) && backend.is_registered() {
            backend
                .open(
                    &file,
                    roastedduck_function::registered_files::OpenFlags {
                        read: true,
                        write: false,
                        create: false,
                        truncate: false,
                    },
                )
                .map_err(source_io_error)?
        } else {
            roastedduck_storage::file_system::StorageFile::Local(
                std::fs::File::open(local_path(&file)?)
                    .map_err(source_io_error)?
                    .into(),
            )
        };
        let mut magic = [0; 10];
        let count = input.read(&mut magic).map_err(source_io_error)?;
        input.seek(SeekFrom::Start(0)).map_err(source_io_error)?;
        if count == 10 && magic[..3] == [0x1f, 0x8b, 8] {
            crate::extension_http::decompress(&mut input, output)
        } else {
            std::io::copy(&mut input, output).map_err(source_io_error)?;
            Ok(())
        }
    })
}

/// Stage and validate all bytes before publishing metadata and then the native file
/// (`WriteExtensionFiles`). The signature is checked against the keys of the repository the
/// extension comes from (`WriteExtensionFileToDisk`), and the install info records the key
/// that signed it.
fn write_installed_extension(
    destination: &[u8],
    name: &[u8],
    mut metadata: InstallInfo,
    database: &crate::Database,
    trust: Trust<'_>,
    write: impl FnOnce(&mut std::fs::File) -> Result<()>,
) -> Result<()> {
    let mut random = [0; 16];
    roastedduck_crypto::generate_random_data(&mut random)?;
    let mut token = String::with_capacity(32);
    for byte in random {
        token.push(char::from(b"0123456789abcdef"[usize::from(byte >> 4)]));
        token.push(char::from(b"0123456789abcdef"[usize::from(byte & 15)]));
    }
    let temporary = byte_format!("{destination}.tmp-{token}.duckdb_extension");
    let temporary_info = byte_format!("{temporary}.info");
    let info_destination = byte_format!("{destination}.info");
    let perform = || -> Result<()> {
        let create = |path: &[u8]| -> Result<std::fs::File> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).read(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o666);
            }
            options
                .open(native_path(path)?)
                .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))
        };
        let mut output = create(&temporary)?;
        write(&mut output)?;
        output
            .sync_all()
            .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
        drop(output);
        let trusted_keys = trust.keys(
            crate::extension_repositories::repository_type_from_number(metadata.repository_type),
            &metadata.repository_name,
        )?;
        let validation = crate::external_extensions::validate_install(
            database,
            &crate::external_extensions::InstallRequest {
                filename: &temporary,
                name,
                trusted_keys: &trusted_keys,
            },
        )?;
        metadata.version = validation.version;
        if let Some(key) = validation.signing_key.and_then(|index| trusted_keys.get(index)) {
            metadata.signature_key_fingerprint = crate::extension_repositories::public_key_fingerprint(
                &crate::extension_repositories::to_compact_public_key(key)?,
            )
            .into();
        }
        let bytes = roastedduck_serde::binary::BinarySerializer::serialize(
            &metadata,
            roastedduck_serde::SerializationOptions::default(),
        )?;
        let mut info = create(&temporary_info)?;
        info.write_all(&bytes)
            .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
        info.sync_all()
            .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
        drop(info);
        std::fs::rename(native_path(&temporary_info)?, native_path(&info_destination)?)
            .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
        std::fs::rename(native_path(&temporary)?, native_path(destination)?)
            .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
        Ok(())
    };
    let result = perform();
    if let Ok(path) = native_path(&temporary) {
        let _ = std::fs::remove_file(path);
    }
    if let Ok(path) = native_path(&temporary_info) {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// Why an extension could not be downloaded.
enum DownloadFailure {
    /// The request never completed.
    Request(String),
    Response {
        status: u16,
        reason: ByteString,
        headers: Vec<(String, Vec<u8>)>,
        body: Vec<u8>,
    },
}

impl DownloadFailure {
    /// `ServerUnavailable`: the server cannot answer, as opposed to not having the extension.
    fn server_unavailable(&self) -> bool {
        match self {
            Self::Request(_) => true,
            Self::Response { status, .. } => *status >= 500,
        }
    }
}

/// `InstallFromHttpUrl`: `backup_url` is tried if the server of `url` is unavailable. If that
/// fails as well, the error is the one of `url`, which the user asked for.
#[allow(clippy::too_many_arguments)]
fn install_from_http_url(
    url: &[u8],
    backup_url: Option<&[u8]>,
    name: &[u8],
    destination: &[u8],
    repository: Option<&Repository>,
    database: &crate::Database,
    trust: Trust<'_>,
    force: bool,
    use_etags: bool,
) -> Result<()> {
    let info_path = byte_format!("{destination}.info");
    let installed = if native_path(&info_path)?.is_file() {
        match read_install_info(&info_path, name) {
            Ok(info) => Some(info),
            Err(error) if !force => return Err(error),
            Err(_) => None,
        }
    } else {
        None
    };
    let etag = installed
        .as_ref()
        .filter(|info| use_etags && !info.etag.is_empty())
        .map(|info| info.etag.as_bytes());
    let download = |url: &[u8]| {
        download_extension(
            url,
            name,
            destination,
            repository,
            database,
            trust,
            installed.is_some(),
            etag,
        )
    };
    let Some(failure) = download(url)? else {
        return Ok(());
    };
    if let Some(backup_url) = backup_url
        && failure.server_unavailable()
        && download(backup_url)?.is_none()
    {
        return Ok(());
    }
    let (mut message, _) = create_suggestions(name);
    message.push_bytes("\nFor more info, visit ");
    message.push_bytes(documentation_link(name));
    Err(match failure {
        DownloadFailure::Request(request_error) => Error::new_bytes(
            ErrorKind::Io,
            byte_format!(
                "Failed to download extension \"{name}\" at URL \"{url}\"\n{message} (ERROR {request_error})"
            ),
        ),
        DownloadFailure::Response {
            status,
            reason,
            headers,
            body,
        } => Error::new_bytes(
            ErrorKind::Http,
            byte_format!(
                "Failed to download extension \"{name}\" at URL \"{url}\" (HTTP {status})\n{message}"
            ),
        )
        .with_http_response(status, body, headers, reason),
    })
}

/// Downloads and installs the extension at `url` unless the installed one, with the tag
/// `etag`, is current. Uses C++'s retry statuses and nonredirecting transport.
#[allow(clippy::too_many_arguments)]
fn download_extension(
    url: &[u8],
    name: &[u8],
    destination: &[u8],
    repository: Option<&Repository>,
    database: &crate::Database,
    trust: Trust<'_>,
    installed: bool,
    etag: Option<&[u8]>,
) -> Result<Option<DownloadFailure>> {
    use std::sync::atomic::Ordering;
    verify_can_download(url)?;
    let mut last = DownloadFailure::Request("Could not establish connection".to_owned());
    for attempt in 0..=3 {
        if attempt >= 2 {
            std::thread::sleep(std::time::Duration::from_millis(if attempt == 2 {
                100
            } else {
                400
            }));
        }
        let mut response = match crate::extension_http::get(url, database, etag) {
            Ok(response) => response,
            Err(error) => {
                last = DownloadFailure::Request(error);
                continue;
            }
        };
        let status = response.status;
        if status == 304 && installed {
            return Ok(None);
        }
        if (200..300).contains(&status) || status == 304 {
            let metadata = InstallInfo {
                mode: if repository.is_some() {
                    InstallMode::Repository
                } else {
                    InstallMode::CustomPath
                },
                full_path: url.into(),
                repository_url: repository
                    .map(|repository| repository.path.clone())
                    .unwrap_or_default(),
                version: ByteString::new(),
                etag: response.etag,
                repository_type: repository_type(repository),
                repository_name: repository_name_of(repository),
                signature_key_fingerprint: ByteString::new(),
            };
            let result = write_installed_extension(destination, name, metadata, database, trust, |output| {
                crate::extension_http::decompress(&mut response.body, output)
            });
            if !response.failed.load(Ordering::Relaxed) {
                return result.map(|()| None);
            }
            last = DownloadFailure::Request("Failed to read connection".to_owned());
            continue;
        }
        // Failed downloads expose their response body through HTTPException.
        // Successful extension data above remains streamed to its destination.
        let mut body = Vec::new();
        if response.body.read_to_end(&mut body).is_err() {
            last = DownloadFailure::Request("Failed to read connection".to_owned());
            continue;
        }
        last = DownloadFailure::Response {
            status,
            reason: response.reason,
            headers: response.headers,
            body,
        };
        if !matches!(status, 408 | 418 | 429 | 500 | 503 | 504) {
            break;
        }
    }
    Ok(Some(last))
}

/// Runs `LOAD` / `INSTALL`.
/// Returns the name of the statically linked extension `LOAD` refers to, which the
/// caller loads.
pub(crate) fn load_extension(
    info: &LoadInfo,
    config: &ExtensionConfig,
    database: &crate::Database,
    repositories: &crate::extension_repositories::Settings,
) -> Result<Option<String>> {
    check_repository_alias(info, repositories)?;
    let mut repository_name = info.repository.clone();
    if info.load_type != LoadType::Load {
        let installed_from = install_extension(info, config, database, repositories)?;
        if !info.load_after_install {
            return Ok(None);
        }
        // `INSTALL ... AND LOAD` loads from the repository the install resolved to; a url or a
        // bare install resolves to no name, and so to a bare load.
        repository_name = installed_from.into();
    }
    let extension = &info.filename;
    // `LoadExternalExtension`: an extension linked into the binary is loaded as is, for a bare
    // load or one from core, never for one from another repository.
    let allow_static_shortcut = repository_name.is_empty() || repository_name.eq_ignore_ascii_case(b"core");
    if allow_static_shortcut && !is_full_path(extension) {
        let name = apply_extension_alias(extension);
        if let Some(linked) = LINKED_EXTENSIONS
            .iter()
            .find(|linked| linked.as_bytes() == name.as_bytes())
        {
            return Ok(Some((*linked).to_owned()));
        }
    }
    // `ExtensionManager::BeginLoad`: an extension already loaded is not loaded again.
    let alias = (!info.alias.is_empty()).then_some(info.alias.as_bytes());
    if database
        .external_extensions()
        .check_loaded(&extension_name(extension), alias)?
    {
        return Ok(None);
    }
    let trust = Trust {
        repositories: Some(repositories),
        allow_community: config.allow_community,
    };
    try_initial_load(extension, alias, &repository_name, config, database, trust).inspect_err(|error| {
        database.instance().log_manager.log_global(
            "",
            roastedduck_function::logging::LogLevel::Info,
            byte_format!(
                "Failed to load extension \"{}\": {}",
                extension_name(extension),
                error
            ),
        );
    })?;
    Ok(None)
}

/// `ExtensionHelper::GetExtensionName`: the lower-case name of an extension or of the file a
/// path names, with the aliases applied.
fn extension_name(extension: &[u8]) -> ByteString {
    let lower = extension.to_ascii_lowercase();
    if !is_full_path(&lower) {
        return apply_extension_alias(&lower);
    }
    let file = lower
        .rsplit(|byte| matches!(byte, b'/' | b'\\'))
        .next()
        .unwrap_or_default();
    apply_extension_alias(file.split(|byte| *byte == b'.').next().unwrap_or_default())
}

/// `FindUserRepositoryInstalls`: the trusted user-provided repositories that have `name`
/// installed, for the error of a bare load that does not find it. It only feeds a message, so
/// repositories that cannot be read are skipped.
fn find_user_repository_installs(
    config: &ExtensionConfig,
    repositories: &crate::extension_repositories::Settings,
    name: &[u8],
) -> Vec<String> {
    if !repositories.trusts_existing_repositories() {
        return Vec::new();
    }
    let Ok(stored) = crate::extension_repositories::repositories(repositories) else {
        return Vec::new();
    };
    stored
        .into_iter()
        .filter(|repository| {
            config.directories.iter().any(|directory| {
                native_path(&ExtensionConfig::local_extension_path(
                    directory,
                    Some(&repository.name),
                    name,
                ))
                .is_ok_and(|path| path.is_file())
            })
        })
        .map(|repository| repository.name)
        .collect()
}

/// `ExtensionHelper::TryInitialLoad` and `InitialLoad`: finds the file, checks where it came
/// from and the keys trusted to have signed it, and hands it to the C extension adapter.
fn try_initial_load(
    extension: &[u8],
    alias: Option<&[u8]>,
    repository_name: &[u8],
    config: &ExtensionConfig,
    database: &crate::Database,
    trust: Trust<'_>,
) -> Result<()> {
    // `InitialLoad` raises the error `TryInitialLoad` reports as an IO Error.
    let error = |message: ByteString| Error::new_bytes(ErrorKind::Io, message);
    // External extensions need external access.
    if !roastedduck_function::file_system::external_access_enabled() {
        return Err(Error::new_bytes(
            ErrorKind::Permission,
            b"Loading external extensions is disabled through configuration",
        ));
    }
    // The FROM repository: a bare load keeps the flat layout and finds core and community
    // extensions only; a user-provided repository's live in a folder of their own.
    let mut user_repository = None;
    let mut expected_type = RepositoryType::Core;
    if !repository_name.is_empty() {
        if is_full_path(extension) {
            return Err(error("Cannot combine a FROM repository with a file path".into()));
        }
        let name = String::from_utf8_lossy(repository_name).into_owned();
        let repositories = trust
            .repositories
            .ok_or_else(|| Error::internal("a load from a repository without the repositories"))?;
        if let Some(repository) = crate::extension_repositories::try_get_repository(repositories, &name)? {
            expected_type = repository.kind;
            user_repository = Some(repository.name);
        } else if let Some(known) = crate::extension_repositories::known_repository(&name) {
            expected_type = known.kind;
        } else {
            return Err(error(byte_format!(
                "'{name}' is not a known extension repository"
            )));
        }
    }
    let direct = is_full_path(extension);
    let mut installed_in_repositories = Vec::new();
    let filename = if direct {
        roastedduck_function::file_system::expand_path_bytes(extension)
    } else {
        let name = apply_extension_alias(extension);
        let (filename, found) = config.extension_path(user_repository.as_deref(), &name)?;
        if !found
            && repository_name.is_empty()
            && let Some(repositories) = trust.repositories
        {
            installed_in_repositories = find_user_repository_installs(config, repositories, &name);
        }
        filename
    };
    if !filename.ends_with(b".duckdb_extension") {
        return Err(Error::new_bytes(
            ErrorKind::Permission,
            byte_format!(
                "DuckDB extensions are files ending with '.duckdb_extension', loading different files is not possible, error while loading from '{filename}', consider 'INSTALL <path>; LOAD <name>;'"
            ),
        ));
    }
    roastedduck_function::file_system::verify_can_access_file(&filename)?;
    if !native_path(&filename)?.is_file() {
        let message = if installed_in_repositories.is_empty() {
            let (mut message, exact_match) = create_suggestions(extension);
            if exact_match {
                message.push_bytes("\nInstall it first using \"INSTALL ");
                message.push_bytes(extension);
                message.push_bytes("\".");
            }
            message
        } else {
            let candidates: Vec<ByteString> = installed_in_repositories
                .iter()
                .map(|name| name.as_str().into())
                .collect();
            let mut message = byte_format!(
                "Note: extension '{extension}' exists in one or more user-provided repositories.\nConsider `LOAD {extension} FROM <repo_name>`"
            );
            message.push_bytes(candidates_message_bytes(&candidates, b"Candidate repositories"));
            message
        };
        return Err(error(byte_format!(
            "Extension \"{filename}\" not found.\n{message}"
        )));
    }
    // The install info tells where the extension came from, and so which keys are trusted to
    // have signed it. A file loaded by its path has none: it is checked against the core keys.
    let lowercase_name = {
        let file = filename
            .rsplit(|byte| matches!(byte, b'/' | b'\\'))
            .next()
            .unwrap_or_default();
        ByteString::from(
            file.split(|byte| *byte == b'.')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase(),
        )
    };
    let install_info = if direct {
        None
    } else {
        Some(read_install_info(
            byte_format!("{filename}.info"),
            &lowercase_name,
        )?)
    };
    let recorded_origin = install_info.as_ref().map_or(RepositoryType::Core, |info| {
        crate::extension_repositories::repository_type_from_number(info.repository_type)
    });
    // A load with FROM asserts that the extension came from that repository, so that it is not
    // loaded under keys the user did not mean to trust.
    if !repository_name.is_empty()
        && let Some(install_info) = &install_info
    {
        let origin_matches = if user_repository.is_some() {
            recorded_origin == RepositoryType::UserProvided
                && install_info.repository_name.as_bytes() == repository_name
        } else {
            recorded_origin == expected_type
        };
        if !origin_matches {
            return Err(error(byte_format!(
                "Extension '{extension}' was not installed from repository '{repository_name}'"
            )));
        }
    }
    // Without FROM, a bare load (as autoloading) trusts only the fixed core and community keys,
    // never a user-provided repository's own: an extension a repository merely redeploys still
    // loads if it is core signed, one signed by the repository's key does not.
    let bare_load = repository_name.is_empty();
    let trusted_origin =
        crate::extension_repositories::resolve_trusted_signature_origin(!bare_load, false, recorded_origin);
    let signing_repository = if trusted_origin == recorded_origin {
        install_info
            .as_ref()
            .map(|info| info.repository_name.clone())
            .unwrap_or_default()
    } else {
        ByteString::new()
    };
    let trusted_keys = trust.keys(trusted_origin, &signing_repository)?;
    let unsigned_error = if bare_load
        && recorded_origin == RepositoryType::UserProvided
        && install_info.is_some()
    {
        byte_format!(
            "Extension '{extension}' was installed from a user-provided repository; a plain LOAD only loads core and community extensions. Load it explicitly from its repository."
        )
    } else {
        byte_format!(
            "Extension \"{filename}\" could not be loaded because its signature is either missing or invalid and unsigned extensions are disabled by configuration (allow_unsigned_extensions)"
        )
    };
    crate::external_extensions::load(
        database,
        &crate::external_extensions::LoadRequest {
            filename: &filename,
            requested: extension,
            alias,
            direct,
            trusted_keys: &trusted_keys,
            unsigned_error: &unsigned_error,
        },
    )
}

/// The version-only check used by C++ `UpdateExtensionInternal`: an old file is
/// inspected, never loaded, and only its footer magic determines validity here.
fn update_previous_version(filename: &[u8], name: &[u8], allow_mismatch: bool) -> Result<ByteString> {
    let io_error = |error: std::io::Error| Error::new(ErrorKind::Io, error.to_string());
    let mut file = std::fs::File::open(native_path(filename)?).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() < 512 {
        return Err(Error::invalid_input(byte_format!(
            "File '{filename}' is not a DuckDB extension. Valid DuckDB extensions must be at least 512 bytes"
        )));
    }
    file.seek(SeekFrom::End(-512)).map_err(io_error)?;
    let mut footer = [0; 512];
    file.read_exact(&mut footer).map_err(io_error)?;
    let field = |index: usize| {
        let bytes = &footer[index * 32..(index + 1) * 32];
        &bytes[..bytes
            .iter()
            .rposition(|&byte| byte != 0)
            .map_or(0, |last| last + 1)]
    };
    if field(7) == b"4" {
        return Ok(field(4).into());
    }
    if allow_mismatch {
        return Ok(ByteString::new());
    }
    Err(Error::new_bytes(
        ErrorKind::Io,
        byte_format!(
            "Failed to update extension: '{name}', the metadata of the extension appears invalid! To resolve this, either reinstall the extension using 'FORCE INSTALL {name}', manually remove the file '{filename}', or enable 'SET allow_extensions_metadata_mismatch=true'"
        ),
    ))
}

fn update_row(
    name: &[u8],
    repository: &[u8],
    tag: &str,
    previous: &[u8],
    current: &[u8],
) -> Result<Vec<roastedduck_types::Value>> {
    use roastedduck_types::Value;
    Ok(vec![
        Value::try_varchar(name)?,
        Value::try_varchar(repository)?,
        Value::varchar(tag),
        Value::try_varchar(previous)?,
        Value::try_varchar(current)?,
    ])
}

fn update_extension(
    name: &[u8],
    config: &ExtensionConfig,
    database: &crate::Database,
    allow_mismatch: bool,
    explicit: bool,
) -> Result<Vec<roastedduck_types::Value>> {
    let filename = byte_format!("{}/{name}.duckdb_extension", config.directories[0]);
    if !native_path(&filename)?.is_file() {
        if explicit {
            return Err(Error::invalid_input(byte_format!(
                "Failed to update the extension '{name}', the extension is not installed!"
            )));
        }
        return update_row(name, b"", "NOT_INSTALLED", b"", b"");
    }
    let info_path = byte_format!("{filename}.info");
    if !native_path(&info_path)?.is_file() {
        return update_row(name, b"", "MISSING_INSTALL_INFO", b"", b"");
    }
    let previous = update_previous_version(&filename, name, allow_mismatch)?;
    let info = read_install_info(&info_path, name)?;
    if info.mode == InstallMode::Unknown {
        return update_row(name, b"", "MISSING_INSTALL_INFO", &previous, b"");
    }
    if info.mode != InstallMode::Repository {
        return update_row(name, b"", "NOT_A_REPOSITORY", &previous, &previous);
    }
    let load = LoadInfo {
        filename: name.into(),
        load_type: LoadType::ForceInstall,
        repository: info.repository_url.clone(),
        version: ByteString::new(),
        repo_is_alias: false,
        alias: roastedduck_common::ByteString::new(),
        repository_url: String::new(),
        public_keys: Vec::new(),
        on_conflict: roastedduck_ast::OnCreateConflict::ErrorOnConflict,
        missing_ok: false,
        load_after_install: false,
    };
    let recorded_kind = crate::extension_repositories::repository_type_from_number(info.repository_type);
    install_extension_options(&load, config, database, true, None, Some(recorded_kind)).map_err(|error| {
        Error::new_bytes(
            error.kind(),
            byte_format!(
                "Extension updating failed when trying to install '{name}', original error: {}",
                error.raw_message_bytes()
            ),
        )
    })?;
    let current = read_install_info(&info_path, name)?.version;
    let tag = if current.is_empty() {
        "REDOWNLOADED"
    } else if current != previous {
        "UPDATED"
    } else {
        "NO_UPDATE_AVAILABLE"
    };
    update_row(
        name,
        &repository_name(&info.repository_url),
        tag,
        &previous,
        &current,
    )
}

/// `UPDATE EXTENSIONS`, including explicit names and the primary-directory scan.
pub(crate) fn update_extensions(
    info: &roastedduck_ast::UpdateExtensionsInfo,
    config: &ExtensionConfig,
    database: &crate::Database,
    allow_mismatch: bool,
) -> Result<Vec<Vec<roastedduck_types::Value>>> {
    config.create_directory()?;
    if !info.extensions_to_update.is_empty() {
        return info
            .extensions_to_update
            .iter()
            .map(|name| update_extension(name, config, database, allow_mismatch, true))
            .collect();
    }
    let mut result = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&config.directories[0]) {
        for entry in entries {
            let entry = entry.map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
            let filename = entry.file_name();
            let bytes = filename.as_encoded_bytes();
            if !bytes.ends_with(b".duckdb_extension") {
                continue;
            }
            let name = bytes.split(|&byte| byte == b'.').next().unwrap_or_default();
            result.push(update_extension(name, config, database, allow_mismatch, false)?);
        }
    }
    Ok(result)
}

/// How an extension was installed (DuckDB's `ExtensionInstallMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InstallMode {
    Unknown,
    Repository,
    CustomPath,
    StaticallyLinked,
    NotInstalled,
}

impl InstallMode {
    const fn name(self) -> &'static str {
        match self {
            Self::Unknown => "UNKNOWN",
            Self::Repository => "REPOSITORY",
            Self::CustomPath => "CUSTOM_PATH",
            Self::StaticallyLinked => "STATICALLY_LINKED",
            Self::NotInstalled => "NOT_INSTALLED",
        }
    }

    const fn from_number(number: u8) -> Option<Self> {
        Some(match number {
            0 => Self::Unknown,
            1 => Self::Repository,
            2 => Self::CustomPath,
            3 => Self::StaticallyLinked,
            4 => Self::NotInstalled,
            _ => return None,
        })
    }
}

/// The `.info` file written next to an installed extension (DuckDB's
/// `ExtensionInstallInfo`). DuckDB 2.0.1 adds the repository's type and name and the
/// signing key's fingerprint, which roastedDuck reads back and writes as it found them
/// (its own installs are from core repositories, unsigned: the defaults).
#[derive(Debug)]
struct InstallInfo {
    mode: InstallMode,
    full_path: ByteString,
    repository_url: ByteString,
    version: ByteString,
    etag: ByteString,
    /// `ExtensionRepositoryType`: `CORE` (0), `COMMUNITY` (1) or `USER_PROVIDED` (2).
    repository_type: u8,
    repository_name: ByteString,
    signature_key_fingerprint: ByteString,
}

impl roastedduck_serde::SerializeObject for InstallInfo {
    fn serialize_fields(&self, serializer: &mut dyn roastedduck_serde::Serializer) -> Result<()> {
        serializer.write_property(100, "mode", &(self.mode as u8))?;
        serializer.write_property_with_default(101, "full_path", &self.full_path)?;
        serializer.write_property_with_default(102, "repository_url", &self.repository_url)?;
        serializer.write_property_with_default(103, "version", &self.version)?;
        serializer.write_property_with_default(104, "etag", &self.etag)?;
        serializer.write_property_with_explicit_default(105, "repository_type", &self.repository_type, &0)?;
        serializer.write_property_with_default(106, "repository_name", &self.repository_name)?;
        serializer.write_property_with_default(
            107,
            "signature_key_fingerprint",
            &self.signature_key_fingerprint,
        )
    }
}

pub(crate) fn validate_installed_metadata(filename: &[u8], name: &[u8], version: &[u8]) -> Result<()> {
    let info = read_install_info(byte_format!("{filename}.info"), name)?;
    if info.mode != InstallMode::Unknown && info.version.as_bytes() != version {
        return Err(Error::new_bytes(
            ErrorKind::Io,
            byte_format!(
                "Metadata mismatch detected when loading extension '{filename}'\nPlease try reinstalling the extension using `FORCE INSTALL '{name}'`"
            ),
        ));
    }
    Ok(())
}

impl roastedduck_serde::DeserializeObject for InstallInfo {
    fn deserialize_fields(deserializer: &mut dyn roastedduck_serde::Deserializer) -> Result<Self> {
        let mode: u8 = deserializer.read_property(100, "mode")?;
        let full_path: ByteString = deserializer.read_property_with_default(101, "full_path")?;
        let repository_url: ByteString = deserializer.read_property_with_default(102, "repository_url")?;
        let version: ByteString = deserializer.read_property_with_default(103, "version")?;
        let etag: ByteString = deserializer.read_property_with_default(104, "etag")?;
        let repository_type: u8 =
            deserializer.read_property_with_explicit_default(105, "repository_type", 0)?;
        let repository_name: ByteString = deserializer.read_property_with_default(106, "repository_name")?;
        let signature_key_fingerprint: ByteString =
            deserializer.read_property_with_default(107, "signature_key_fingerprint")?;
        Ok(Self {
            mode: InstallMode::from_number(mode).unwrap_or(InstallMode::Unknown),
            full_path,
            repository_url,
            version,
            etag,
            repository_type,
            repository_name,
            signature_key_fingerprint,
        })
    }
}

/// `ExtensionInstallInfo::TryReadInfoFile`.
fn read_install_info(path: impl AsRef<[u8]>, name: impl AsRef<[u8]>) -> Result<InstallInfo> {
    let path = path.as_ref();
    let name = name.as_ref();
    let missing = || InstallInfo {
        mode: InstallMode::Unknown,
        full_path: ByteString::new(),
        repository_url: ByteString::new(),
        version: ByteString::new(),
        etag: ByteString::new(),
        repository_type: 0,
        repository_name: ByteString::new(),
        signature_key_fingerprint: ByteString::new(),
    };
    let Ok(bytes) = std::fs::read(native_path(path)?) else {
        return Ok(missing());
    };
    let hint = byte_format!("Try reinstalling the extension using 'FORCE INSTALL {name};'");
    if bytes.is_empty() {
        return Err(Error::new_bytes(
            ErrorKind::Io,
            byte_format!(
                "Failed to read info file for '{name}' extension: '{path}'.\nThe file appears to be empty!\n{hint}"
            ),
        ));
    }
    roastedduck_serde::binary::BinaryDeserializer::deserialize::<InstallInfo>(&bytes).map_err(|error| {
        Error::new_bytes(
            ErrorKind::Io,
            byte_format!(
                "Failed to read info file for '{name}' extension: '{path}'.\nA serialization error occurred: '{}'\n{hint}",
                error.raw_message_bytes()
            ),
        )
    })
}

/// `ExtensionRepository::GetRepository`: the name of a known repository URL
/// (`TryConvertUrlToKnownRepository`).
fn repository_name(url: &[u8]) -> ByteString {
    match url {
        b"http://extensions.duckdb.org" => "core".into(),
        b"http://nightly-extensions.duckdb.org" => "core_nightly".into(),
        b"http://community-extensions.duckdb.org" => "community".into(),
        b"./build/release/repository" => "local_build_release".into(),
        b"./build/debug/repository" => "local_build_debug".into(),
        other => other.into(),
    }
}

/// `ExtensionHelper::GetInstalledExtensionDirectories`: each extension directory (repository
/// none), then the per-repository install folders found under its `repositories`, by name
/// (folders not named as a repository is, or named after a built-in one, are not).
fn installed_extension_directories(config: &ExtensionConfig) -> Result<Vec<(String, String)>> {
    let mut result: Vec<(String, String)> = config
        .directories
        .iter()
        .map(|directory| (directory.clone(), String::new()))
        .collect();
    for directory in &config.directories {
        let repositories = format!("{directory}/repositories");
        roastedduck_function::file_system::verify_can_access_directory(&repositories)?;
        let Ok(entries) = std::fs::read_dir(&repositories) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .filter_map(|entry| {
                let entry = entry.ok()?;
                entry.file_type().ok()?.is_dir().then_some(())?;
                entry.file_name().into_string().ok()
            })
            .filter(|name| {
                crate::extension_repositories::try_normalize_repository_name(name).as_deref() == Some(name)
                    && crate::extension_repositories::known_repository(name).is_none()
            })
            .collect();
        names.sort();
        result.extend(
            names
                .into_iter()
                .map(|name| (format!("{repositories}/{name}"), name)),
        );
    }
    Ok(result)
}

/// The rows of `duckdb_extensions()` (`DuckDBExtensionsInit`): the extensions DuckDB
/// knows, those installed in the extension directories (one row per repository folder an
/// extension is installed in) and the loaded ones, by name and repository.
/// `is_loaded` tells whether a statically linked extension is loaded; `client_extensions`
/// are the names and descriptions of the extensions the client linked and loaded.
pub(crate) fn extension_rows(
    config: &ExtensionConfig,
    is_loaded: impl Fn(&str) -> bool,
    client_extensions: &[(String, String)],
    external_extensions: &[crate::external_extensions::ExternalExtensionRecord],
) -> Result<Vec<Vec<roastedduck_types::Value>>> {
    use roastedduck_types::{LogicalType, Value};
    struct Information {
        loaded: bool,
        installed: bool,
        file_path: ByteString,
        install_mode: InstallMode,
        installed_from: ByteString,
        description: String,
        aliases: Vec<Value>,
        extension_version: ByteString,
        signature_key_fingerprint: ByteString,
    }
    let version = roastedduck_storage::storage_info::LIBRARY_VERSION;
    // Keyed by name and the user-provided repository it was installed from.
    let mut extensions: std::collections::BTreeMap<(String, String), Information> =
        std::collections::BTreeMap::new();
    let flat_key = |name: &str| (name.to_owned(), String::new());
    for (name, description) in DEFAULT_EXTENSIONS {
        let linked = LINKED_EXTENSIONS.contains(&name);
        let loaded = linked && is_loaded(name);
        extensions.insert(
            flat_key(name),
            Information {
                loaded,
                installed: linked,
                file_path: if linked {
                    "(BUILT-IN)".into()
                } else {
                    ByteString::new()
                },
                install_mode: if linked {
                    InstallMode::StaticallyLinked
                } else {
                    InstallMode::NotInstalled
                },
                installed_from: ByteString::new(),
                description: description.to_owned(),
                aliases: ALIASES
                    .iter()
                    .filter(|(_, extension)| *extension == name)
                    .map(|(alias, _)| Value::varchar(*alias))
                    .collect(),
                // A loaded built-in extension reports the library version.
                extension_version: if loaded { version.into() } else { ByteString::new() },
                signature_key_fingerprint: ByteString::new(),
            },
        );
    }
    for (name, description) in client_extensions {
        extensions.insert(
            flat_key(name),
            Information {
                loaded: true,
                installed: true,
                file_path: "(BUILT-IN)".into(),
                install_mode: InstallMode::StaticallyLinked,
                installed_from: ByteString::new(),
                description: description.clone(),
                aliases: Vec::new(),
                extension_version: version.into(),
                signature_key_fingerprint: ByteString::new(),
            },
        );
    }
    // The installed files, by the canonical path: which copy a loaded extension is.
    let mut installed_paths: std::collections::HashMap<ByteString, (String, String)> =
        std::collections::HashMap::new();
    for (directory, repository) in installed_extension_directories(config)? {
        // `fs.ListFiles` through the client's file system.
        roastedduck_function::file_system::verify_can_access_directory(&directory)?;
        if let Ok(entries) = std::fs::read_dir(&directory) {
            // `IsInstalledExtensionFile`: not the temporary file of an install.
            let mut files: Vec<String> = entries
                .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                .filter(|file| {
                    file.ends_with(".duckdb_extension") && !file.contains(".duckdb_extension.tmp-")
                })
                .collect();
            files.sort();
            for file in files {
                let name = file.trim_end_matches(".duckdb_extension").to_owned();
                let info = read_install_info(format!("{directory}/{file}.info"), &name)?;
                let installed_from = if info.mode != InstallMode::Repository {
                    info.full_path.clone()
                } else if info.repository_type
                    == crate::extension_repositories::repository_type_number(RepositoryType::UserProvided)
                    && !info.repository_name.is_empty()
                {
                    info.repository_name.clone()
                } else {
                    repository_name(&info.repository_url)
                };
                let file_path = byte_format!("{directory}/{file}");
                let key = (name.clone(), repository.clone());
                installed_paths.insert(
                    roastedduck_function::file_system::canonicalize_path_bytes(&file_path),
                    key.clone(),
                );
                match extensions.get_mut(&key) {
                    Some(entry) => {
                        if entry.install_mode != InstallMode::StaticallyLinked {
                            entry.file_path = file_path;
                            entry.install_mode = info.mode;
                            entry.installed_from = installed_from;
                            entry.extension_version = info.version;
                            entry.signature_key_fingerprint = info.signature_key_fingerprint;
                        }
                        entry.installed = true;
                    }
                    None => {
                        extensions.insert(
                            key,
                            Information {
                                loaded: false,
                                installed: true,
                                file_path,
                                install_mode: info.mode,
                                installed_from,
                                description: String::new(),
                                aliases: Vec::new(),
                                extension_version: info.version,
                                signature_key_fingerprint: info.signature_key_fingerprint,
                            },
                        );
                    }
                }
            }
        }
    }
    for external in external_extensions {
        let name = std::str::from_utf8(external.loaded_name())
            .map_err(|_| Error::invalid_input("Invalid UTF8 in extension name"))?;
        // The installed copy it was loaded from, else its name's row.
        let key = installed_paths
            .get(&roastedduck_function::file_system::canonicalize_path_bytes(
                &external.path,
            ))
            .filter(|(installed, _)| installed == name)
            .cloned()
            .unwrap_or_else(|| flat_key(name));
        let entry = extensions.entry(key).or_insert_with(|| Information {
            loaded: false,
            installed: false,
            file_path: ByteString::new(),
            install_mode: InstallMode::NotInstalled,
            installed_from: ByteString::new(),
            description: String::new(),
            aliases: Vec::new(),
            extension_version: ByteString::new(),
            signature_key_fingerprint: ByteString::new(),
        });
        entry.loaded = true;
        entry.extension_version = external.version.clone();
    }
    extensions
        .into_iter()
        .map(|((name, _), info)| {
            Ok(vec![
                Value::varchar(name),
                Value::boolean(info.loaded),
                Value::boolean(info.installed),
                Value::try_varchar(&info.file_path)?,
                Value::varchar(info.description),
                Value::list(LogicalType::VARCHAR, info.aliases),
                Value::try_varchar(&info.extension_version)?,
                Value::varchar(info.install_mode.name()),
                Value::try_varchar(&info.installed_from)?,
                // Unsigned and built-in extensions have no signing key: NULL, not empty.
                if info.signature_key_fingerprint.is_empty() {
                    Value::null(LogicalType::VARCHAR)
                } else {
                    Value::try_varchar(&info.signature_key_fingerprint)?
                },
            ])
        })
        .collect::<Result<_>>()
}

#[cfg(test)]
mod install_tests {
    use super::*;
    use crate::Value;
    #[test]
    fn bundled_httpfs_install_aliases_and_load_lifecycle() -> Result<()> {
        let db = crate::Database::open_in_memory()?;
        let mut connection = db.connect()?;
        connection.query("SET extension_directory='/dev/null/httpfs-extensions'")?;
        connection.query("SET custom_extension_repository='http://127.0.0.1:1'")?;
        for name in ["httpfs", "http", "https", "s3"] {
            connection.query(format!("INSTALL {name}"))?;
            connection.query(format!("FORCE INSTALL {name}"))?;
        }
        let state = connection.query(
            "SELECT installed AND NOT loaded FROM duckdb_extensions() WHERE extension_name='httpfs'",
        )?;
        assert_eq!(state.value(0, 0), Value::boolean(true));
        connection.query("LOAD httpfs; SET s3_region='test-region'; LOAD s3; LOAD https")?;
        assert_eq!(
            connection
                .query("SELECT current_setting('s3_region')")?
                .value(0, 0),
            Value::varchar("test-region")
        );
        connection.query("CREATE SECRET bundled_s3 (TYPE s3, KEY_ID 'test-key', SECRET 'test-secret')")?;
        assert!(db.httpfs_loaded());
        let other = crate::Database::open_in_memory()?;
        assert!(!other.httpfs_loaded());
        Ok(())
    }

    #[test]
    fn bundled_search_install_is_offline_and_does_not_load() -> Result<()> {
        let db = crate::Database::open_in_memory()?;
        let mut connection = db.connect()?;
        // /dev/null cannot contain a cache directory. This fails if INSTALL
        // reaches the filesystem, independently of network availability.
        connection.query("SET extension_directory='/dev/null/search-extensions'")?;
        connection.query("SET custom_extension_repository='http://127.0.0.1:1'")?;
        for name in ["fts", "vss", "FTS", "VSS"] {
            connection.query(format!("INSTALL {name}"))?;
            connection.query(format!("FORCE INSTALL {name}"))?;
            let error = connection.query(format!("INSTALL {name} FROM core")).unwrap_err();
            assert!(error.to_string().contains("is bundled with roastedDuck"));
            assert!(
                connection
                    .query(format!("INSTALL {name} VERSION 'other'"))
                    .is_err()
            );
        }
        let state = connection.query("SELECT bool_and(installed AND NOT loaded) FROM duckdb_extensions() WHERE extension_name IN ('fts','vss')")?;
        assert_eq!(state.value(0, 0), Value::boolean(true));
        connection.query("LOAD fts; LOAD vss; LOAD fts; LOAD vss")?;
        let state = connection.query(
            "SELECT bool_and(loaded) FROM duckdb_extensions() WHERE extension_name IN ('fts','vss')",
        )?;
        assert_eq!(state.value(0, 0), Value::boolean(true));
        Ok(())
    }

    #[test]
    fn install_info_mode_is_required_like_cpp() -> Result<()> {
        let error = roastedduck_serde::binary::BinaryDeserializer::deserialize::<InstallInfo>(
            b"not a valid info file",
        )
        .err()
        .ok_or_else(|| Error::internal("corrupt metadata must fail"))?;
        assert_eq!(
            error.raw_message(),
            "Failed to deserialize: field id mismatch, expected: 100, got: 28526"
        );
        Ok(())
    }

    #[test]
    fn local_install_info_matches_native_cpp_bytes() -> Result<()> {
        let bytes = include_bytes!("../tests/data/capi-extension-install-reference.info");
        let info = roastedduck_serde::binary::BinaryDeserializer::deserialize::<InstallInfo>(bytes)?;
        assert_eq!(info.mode, InstallMode::CustomPath);
        assert_eq!(info.version.as_bytes(), b"0.0.1");
        assert_eq!(
            info.full_path.as_bytes(),
            b"/artifacts/linux-amd64/capi-extension-control-build-338/c_only_probe.duckdb_extension"
        );
        assert!(info.repository_url.is_empty());
        let encoded = roastedduck_serde::binary::BinarySerializer::serialize(
            &info,
            roastedduck_serde::SerializationOptions::default(),
        )?;
        assert_eq!(encoded, bytes);
        Ok(())
    }
}
