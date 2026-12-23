//! `SET` / `RESET` of configuration options (DuckDB's `PhysicalSet` / `PhysicalReset`
//! and the option table of `config.cpp`). Options the binder reads are applied to the
//! connection's [`PlannerConfig`]; other known options are accepted and remembered.

use std::collections::HashMap;
use std::sync::LazyLock;

use roastedduck_ast::{OrderType, SetScope};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_execution::{ExplainOutput, JoinPlanSettings};
use roastedduck_function::cast::ValueCast;
use roastedduck_optimizer::{OptimizerConfig, OptimizerType};
use roastedduck_planner::{DefaultNullOrder, PlannerConfig};
use roastedduck_types::{LogicalType, Value};

use crate::default_settings::{ALIASES, SETTINGS, ScopeTarget, SettingDefinition};
use crate::query_profiler::ProfilerConfig;

/// Options whose `SetGlobal`/`ResetGlobal` always fail
/// (`DebugDeltaOnlyVariantEncodingEnabledSetting`).
fn check_user_adjustable(option: &str) -> Result<()> {
    if option == "debug_delta_only_variant_encoding_enabled" {
        return Err(Error::invalid_input("This setting is not adjustable by a user"));
    }
    Ok(())
}

/// The options by name and alias, all in lower case, sorted. Every statement looks up dozens
/// of options.
static OPTIONS_BY_NAME: LazyLock<Vec<(&str, &SettingDefinition)>> = LazyLock::new(|| {
    let option = |name: &str| SETTINGS.iter().find(|definition| definition.name == name);
    let mut options: Vec<(&str, &SettingDefinition)> = SETTINGS
        .iter()
        .map(|definition| (definition.name, definition))
        .chain(
            ALIASES
                .iter()
                .filter_map(|&(alias, name)| Some((alias, option(name)?))),
        )
        .collect();
    options.sort_unstable_by_key(|(name, _)| *name);
    options
});

/// The option `name` names, resolving aliases, case-insensitively (DuckDB's
/// `DBConfig::GetOptionByName`).
pub(crate) fn find_option(name: impl AsRef<[u8]>) -> Option<&'static SettingDefinition> {
    let name = name.as_ref();
    let find = |name: &[u8]| {
        let index = OPTIONS_BY_NAME
            .binary_search_by(|(option, _)| option.as_bytes().cmp(name))
            .ok()?;
        Some(OPTIONS_BY_NAME[index].1)
    };
    if name.iter().any(u8::is_ascii_uppercase) {
        find(&name.to_ascii_lowercase())
    } else {
        find(name)
    }
}

/// DuckDB's option names (`DBConfig::GetOptionNames`): the options, then the aliases.
fn option_names() -> impl Iterator<Item = &'static str> {
    SETTINGS
        .iter()
        .map(|definition| definition.name)
        .chain(ALIASES.iter().map(|(alias, _)| *alias))
}

/// The canonical name of an option (aliases resolve to the option they name).
fn canonical_name(name: impl AsRef<[u8]>) -> Option<&'static str> {
    find_option(name).map(|definition| definition.name)
}

/// The options of the parquet extension, in the order `ParquetExtension::LoadInternal`
/// adds them: name, description, type (`true` for BOOLEAN, else UBIGINT) and default.
pub(crate) const PARQUET_OPTIONS: [(&str, &str, bool, Option<bool>); 8] = [
    (
        "binary_as_string",
        "In Parquet files, interpret binary data as a string.",
        true,
        Some(false),
    ),
    (
        "parquet_can_have_nan",
        "In Parquet files without a nan_count, assume FLOAT/DOUBLE columns can hold NaN outside their min/max. \
         The default for the can_have_nan option of Parquet scans.",
        true,
        Some(false),
    ),
    (
        "disable_parquet_prefetching",
        "Disable the prefetching mechanism in Parquet",
        true,
        Some(false),
    ),
    (
        "prefetch_all_parquet_files",
        "(deprecated) Parquet files are now always prefetched, this setting has no effect",
        true,
        Some(false),
    ),
    (
        "parquet_prefetch_column_gap",
        "Byte gap under which Parquet prefetch I/O ranges are coalesced (NULL lets the cost model adapt it)",
        false,
        None,
    ),
    (
        "parquet_metadata_cache",
        "Cache Parquet metadata - useful when reading the same files multiple times",
        true,
        Some(false),
    ),
    (
        "parquet_use_page_index",
        "Use the page index (ColumnIndex and OffsetIndex) of Parquet files to skip the pages that cannot contain \
         rows matching the filters",
        true,
        Some(true),
    ),
    (
        "enable_geoparquet_conversion",
        "Attempt to decode/encode geometry data in/as GeoParquet files if the spatial extension is present.",
        true,
        Some(true),
    ),
];

/// The names of [`PARQUET_OPTIONS`].
pub(crate) fn parquet_option_names() -> impl Iterator<Item = &'static str> {
    PARQUET_OPTIONS.iter().map(|(name, ..)| *name)
}

/// DuckDB's own options (the extensions' options are registered when they load).
fn builtin_settings() -> impl Iterator<Item = &'static SettingDefinition> {
    SETTINGS.iter()
}

/// DuckDB's `Catalog::UnrecognizedConfigurationError`; `enabled` reads the boolean
/// options `autoload_known_extensions` and `autoinstall_known_extensions`.
fn unrecognized(name: impl AsRef<[u8]>, enabled: impl Fn(&str) -> bool) -> Error {
    let name = name.as_ref();
    unrecognized_with(name, &[], enabled)
}

/// [`unrecognized`] with the options extensions added as candidates too.
pub(crate) fn unrecognized_with(
    name: impl AsRef<[u8]>,
    extension_options: &[String],
    enabled: impl Fn(&str) -> bool,
) -> Error {
    use roastedduck_function::extension_entries::{
        EXTENSION_SETTINGS, add_install_hint_bytes, find_extension,
    };
    let name = name.as_ref();
    if let Some(extension) = find_extension(name, EXTENSION_SETTINGS) {
        let message = roastedduck_common::byte_format!(
            "Setting with name \"{name}\" is not in the catalog, but it exists in the {extension} extension."
        );
        return Error::catalog(add_install_hint_bytes(
            &message,
            extension,
            enabled("autoload_known_extensions"),
            enabled("autoinstall_known_extensions"),
        ));
    }
    let mut names: Vec<String> = option_names().map(str::to_owned).collect();
    // `GetExtensionSettings`: the extensions' options follow, in the iteration order of
    // their `case_insensitive_map_t` (ICU's are added before parquet's).
    let mut extension_settings = roastedduck_common::platform_order::UnorderedOrder::default();
    let parquet: Vec<&str> = parquet_option_names().collect();
    for option in extension_options.iter().map(String::as_str).chain(parquet) {
        extension_settings.insert(roastedduck_common::libcxx::ci_hash(option), option, |a, b| {
            a.eq_ignore_ascii_case(b)
        });
    }
    names.extend(
        extension_settings
            .order()
            .into_iter()
            .map(|index| extension_settings.keys()[index].to_owned()),
    );
    // `CatalogException::MissingEntry("configuration parameter", ...)`, thrown while the
    // SET executes (so caught and thrown again), with every option as a candidate.
    Error::catalog(roastedduck_common::byte_format!(
        "unrecognized configuration parameter \"{name}\"\n{}",
        roastedduck_common::string_util::candidates_error_message_bytes(&names, name, b"Did you mean")
    ))
    .with_subtype("MISSING_ENTRY")
    .with_extra_info("name", name)
    .with_extra_info("type", "configuration parameter")
    .with_extra_info("candidates", names.join(", "))
    .with_extra_info_round_trip()
}

/// Whether a parser extension replaces the Postgres parser
/// (`allow_parser_override_extension`, DuckDB's `AllowParserOverride`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParserOverride {
    /// The Postgres parser only.
    Default,
    /// The extension's parser, falling back to the Postgres parser when it fails.
    Fallback,
    /// The extension's parser; its errors are final.
    Strict,
}

pub(crate) fn shell_grammar_active(value: &Value) -> bool {
    value.children().unwrap_or_default().iter().any(|v| {
        v.as_str().is_some_and(|name| name.eq_ignore_ascii_case("shell"))
    })
}

/// Validate the complete list before changing the connection. The only
/// grammar registered by the built-in clients today is the CLI's shell.
pub(crate) fn validate_grammars(value: &Value, shell_registered: bool) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    let mut missing = Vec::new();
    for item in value.children().unwrap_or_default() {
        let name = item.as_str().ok_or_else(|| Error::invalid_input("Grammar extension name cannot be NULL"))?;
        if !seen.insert(name.to_ascii_lowercase()) {
            return Err(Error::invalid_input(format!("list contains duplicate value '{name}'")));
        }
        if !shell_registered || !name.eq_ignore_ascii_case("shell") {
            missing.push(name);
        }
    }
    if !missing.is_empty() {
        return Err(Error::invalid_input(format!("the following extensions don't exist: {}", missing.join(","))));
    }
    Ok(())
}

/// The connection's option values.
#[derive(Clone, Debug, Default)]
pub(crate) struct Settings {
    pub planner: PlannerConfig,
    /// Values of options the engine does not interpret yet.
    other: HashMap<&'static str, Value>,
    /// Every option set (and not reset since), in the order of the first `SET`.
    pub(crate) assigned: Vec<(&'static str, Value)>,
    /// The options that stay changeable under `lock_configuration`, by canonical name
    /// (`DBConfigOptions::allowed_configs`).
    allowed_configs: Vec<&'static str>,
    /// The extension options among `allowed_configs`.
    allowed_extension_configs: Vec<String>,
    /// The collations extensions registered, with whether they are combinable (what
    /// `SET default_collation` may name besides the builtin ones).
    pub(crate) extension_collations: Vec<(roastedduck_common::ByteString, bool)>,
    /// Warnings options logged while they were set, for the connection to log.
    pub(crate) pending_warnings: Vec<String>,
    /// The profiling options (`enable_profiling`, `profiling_output`, `profiling_mode`,
    /// `profiling_coverage`, `tracked_metrics`, ...).
    pub profiler: ProfilerConfig,
    /// `PRAGMA verify_parallelism` (`ClientConfig::verify_parallelism`): parallel scans,
    /// sorts and hash joins split their work as finely as they can.
    pub verify_parallelism: bool,
    /// Why the client shows no progress bar, which then no option turns on
    /// (`ClientConfig::system_progress_bar_disable_reason`).
    progress_bar_disabled: Option<&'static str>,
    /// The options every statement reads, resolved when they are set or reset.
    hot: HotSettings,
}

/// The options read for every statement (DuckDB's typed `ClientConfig` fields), resolved
/// when they are set so that no statement looks them up by name.
#[derive(Clone, Copy, Debug)]
struct HotSettings {
    max_execution_time: i64,
    statement_verification: crate::database::verification::StatementVerification,
    debug_verify_vector: roastedduck_execution::operators::DebugVectorVerification,
}

impl Default for HotSettings {
    fn default() -> Self {
        Self {
            max_execution_time: 0,
            statement_verification: crate::database::verification::StatementVerification::None,
            debug_verify_vector: roastedduck_execution::operators::DebugVectorVerification::None,
        }
    }
}

/// A connection's [`Settings`], shared with the snapshots that functions read until the
/// connection changes them: a change copies them first if a snapshot still holds them
/// (copy-on-write), so taking a snapshot never copies the settings.
#[derive(Clone, Debug, Default)]
pub(crate) struct SharedSettings(std::sync::Arc<Settings>);

impl SharedSettings {
    pub(crate) fn new(settings: Settings) -> Self {
        Self(std::sync::Arc::new(settings))
    }

    /// The shared settings, for a snapshot.
    pub(crate) fn share(&self) -> std::sync::Arc<Settings> {
        std::sync::Arc::clone(&self.0)
    }

    /// Whether `settings` is what this connection holds now (no change since it was shared).
    pub(crate) fn is(&self, settings: &std::sync::Arc<Settings>) -> bool {
        std::sync::Arc::ptr_eq(&self.0, settings)
    }
}

impl std::ops::Deref for SharedSettings {
    type Target = Settings;

    fn deref(&self) -> &Settings {
        &self.0
    }
}

impl std::ops::DerefMut for SharedSettings {
    fn deref_mut(&mut self) -> &mut Settings {
        std::sync::Arc::make_mut(&mut self.0)
    }
}

/// The canonical option `name` stands for, resolving aliases (`DBConfig::GetOptionByName`).
fn option_by_name(name: impl AsRef<[u8]>) -> Option<&'static str> {
    canonical_name(name)
}

/// The canonical name of option `name` (resolving aliases), if it is one.
pub(crate) fn canonical_option(name: impl AsRef<[u8]>) -> Option<&'static str> {
    let name = name.as_ref();
    option_by_name(name).or_else(|| canonical_name(name))
}

/// Whether a `SET` of option `name` without a scope sets it for the whole database
/// (DuckDB's `PhysicalSet::GetSettingScope` for `SetScope::AUTOMATIC`): an option with
/// a `SetLocal` callback is set for the session, one with a `SetGlobal` callback globally,
/// and a generic option as its scope target says.
pub(crate) fn is_global_option(name: impl AsRef<[u8]>) -> bool {
    find_option(name).is_some_and(|definition| {
        if definition.set_local {
            false
        } else if definition.set_global {
            true
        } else {
            matches!(definition.scope, ScopeTarget::GlobalOnly | ScopeTarget::GlobalDefault)
        }
    })
}

/// `StringUtil::StringToEnum`'s error for an unknown value of enum `enum_name`.
pub(crate) fn enum_value_error(value: &str, enum_name: &str, values: &[&str]) -> Error {
    let candidates: Vec<String> = values.iter().map(|&value| value.to_owned()).collect();
    Error::not_implemented(format!(
        "Enum value: unrecognized value \"{value}\" for enum \"{enum_name}\"\n{}",
        roastedduck_common::string_util::candidates_message(
            &roastedduck_common::string_util::top_n_jaro_winkler(&candidates, value),
            "Candidates"
        )
    ))
}

/// `EnumUtil::FromString` of an enum given by its values: case-insensitive.
fn check_enum_value(value: &Value, enum_name: &str, values: &[&str]) -> Result<()> {
    let text = value.to_varchar()?;
    if values
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(&text))
    {
        Ok(())
    } else {
        Err(enum_value_error(&text, enum_name, values))
    }
}

/// The generic options whose `OnSet` callback (generated in DuckDB's
/// `autogenerated_settings.cpp`) only checks that the value names a member of the option's
/// enum; the other enum options check their value in their own callbacks.
fn checks_enum_value(definition: &SettingDefinition) -> bool {
    definition.enum_type.is_some()
        && !matches!(
            definition.name,
            "access_mode"
                | "debug_order_verification"
                | "default_null_order"
                | "default_order"
                | "force_compression"
                | "preserve_identifier_case"
        )
}

/// The comma-separated entries of a list option, lowercased and trimmed (empty ones
/// skipped), as DuckDB's `StringUtil::Split` / `Lower` / `Trim` loops read them.
fn list_entries(value: &Value) -> Result<Vec<String>> {
    Ok(value
        .to_varchar()?
        .split(',')
        .map(|entry| entry.trim().to_lowercase())
        .filter(|entry| !entry.is_empty())
        .collect())
}

/// The checks of the options' `OnSet` / `SetGlobal` / `SetLocal` callbacks on the
/// value (DuckDB's `custom_settings.cpp`).
/// `PreserveIdentifierCaseSetting::OnSet`: `preserve_case`, `lowercase` or `uppercase`; a
/// value that casts to BOOLEAN (the 1.x setting) is `preserve_case` (true) or `lowercase`.
fn identifier_case_value(value: &Value) -> Result<Value> {
    if value.is_null() {
        return Err(Error::invalid_input("preserve_identifier_case setting cannot be NULL"));
    }
    if let Some(flag) = value
        .default_cast_as(&LogicalType::BOOLEAN)
        .ok()
        .and_then(|value| value.as_bool())
    {
        return Ok(Value::varchar(if flag { "preserve_case" } else { "lowercase" }));
    }
    let parameter = value.to_varchar()?;
    if ["preserve_case", "lowercase", "uppercase"]
        .iter()
        .any(|mode| mode.eq_ignore_ascii_case(&parameter))
    {
        return Ok(Value::varchar(parameter));
    }
    Err(Error::invalid_input(format!(
        "Unrecognized parameter for option preserve_identifier_case \"{parameter}\", expected one of: \
         preserve_case, lowercase, uppercase"
    )))
}

/// `ValidateExternalFileCacheBlockSize`.
fn check_external_file_cache_block_size(option: &str, value: &Value) -> Result<()> {
    if value.is_null() {
        return Err(Error::invalid_input(format!("{option} setting cannot be NULL")));
    }
    let bytes = value
        .default_cast_as(&LogicalType::UBIGINT)?
        .as_u64()
        .unwrap_or_default();
    if bytes == 0 {
        return Err(Error::invalid_input(format!(
            "Invalid option for {option}: value must be positive"
        )));
    }
    if !bytes.is_power_of_two() {
        return Err(Error::invalid_input(format!(
            "Invalid option for {option}: block size must be a power of two, got {bytes}"
        )));
    }
    Ok(())
}

fn check_order_verification(option: &str, value: &Value) -> Result<()> {
    if value.is_null() {
        return Ok(());
    }
    // `DebugOrderVerificationSetting::OnSet` parses the upper-cased value first: a value
    // that is no member of the enum gets the enum's error.
    if option == "debug_order_verification"
        && let Some((enum_name, values)) = find_option(option).and_then(|definition| definition.enum_type)
    {
        let text = value.to_varchar()?.to_uppercase();
        if !values.contains(&text.as_str()) {
            return Err(enum_value_error(&text, enum_name, values));
        }
    }
    Ok(())
}

/// `ExtensionRepositoryManager::ParseAccess` with `ExtensionRepositoryAccessLevel`: the
/// level of a value of `allow_extension_repositories`, from `hosts` (3, the default) down
/// to `forbidden` (0).
fn extension_repository_access(value: &str) -> Result<u8> {
    match value.to_lowercase().as_str() {
        "hosts" => Ok(3),
        "allowed" => Ok(2),
        "hosts_only" => Ok(1),
        "forbidden" => Ok(0),
        _ => Err(Error::invalid_input(format!(
            "Invalid value '{value}' for allow_extension_repositories: expected 'hosts', 'allowed', \
             'hosts_only' or 'forbidden'"
        ))),
    }
}

/// The checks of the options' `OnSet` / `SetGlobal` / `SetLocal` callbacks on a value
/// already cast to the option's input type (DuckDB's `custom_settings.cpp` and
/// `autogenerated_settings.cpp`).
pub(crate) fn check_value(option: &str, value: &Value) -> Result<()> {
    if value.is_null()
        && let Some(message) = find_option(option).and_then(|definition| definition.null_error)
    {
        return Err(Error::invalid_input(message));
    }
    if let Some(definition) = find_option(option)
        && checks_enum_value(definition)
        && let Some((enum_name, values)) = definition.enum_type
    {
        if value.is_null() {
            return Err(Error::invalid_input(format!(
                "{} setting cannot be NULL",
                definition.name
            )));
        }
        check_enum_value(value, enum_name, values)?;
        return check_order_verification(option, value);
    }
    check_order_verification(option, value)?;
    let null_check = |message: &str| -> Result<()> {
        if value.is_null() {
            Err(Error::invalid_input(message.to_owned()))
        } else {
            Ok(())
        }
    };
    match option {
        "allocator_background_threads" | "allow_community_extensions" | "tracked_metrics" => {
            null_check(&format!("{option} setting cannot be NULL"))?;
        }
        // `AllowExtensionRepositoriesSetting::OnSet`: `ExtensionRepositoryManager::ParseAccess`.
        "allow_extension_repositories" => {
            null_check("allow_extension_repositories setting cannot be NULL")?;
            extension_repository_access(&value.to_varchar()?)?;
        }
        // `CurrentDialectSetting::SetLocal`: no dialect extension is installed (the grammar
        // extensions are M7's), so only NULL, which clears the dialect, is accepted.
        "current_dialect" if !value.is_null() => {
            return Err(Error::invalid_input(format!(
                "Dialect \"{}\" is not installed",
                value.to_varchar()?
            )));
        }
        // `InitialColumnSegmentSizeSetting::OnSet`.
        "initial_column_segment_size" => {
            null_check("initial_column_segment_size setting cannot be NULL")?;
            let size = value
                .default_cast_as(&LogicalType::UBIGINT)?
                .as_u64()
                .unwrap_or_default();
            if size < roastedduck_buffer::DEFAULT_BLOCK_HEADER_STORAGE_SIZE as u64 {
                return Err(Error::invalid_input(
                    "The initial column segment size must be at least 8 bytes (default block header storage size)",
                ));
            }
            if !size.is_power_of_two() {
                return Err(Error::invalid_input(
                    "The initial column segment size must be a power of two",
                ));
            }
        }
        // `DBConfig::ParseMemoryLimitOrMaximum` of `MaxStreamingBufferSizeSetting::SetLocal`
        // and `AllocatorBulkDeallocationFlushThresholdSetting::SetGlobal`.
        "max_streaming_buffer_size" | "allocator_bulk_deallocation_flush_threshold" if !value.is_null() => {
            roastedduck_buffer::parse_memory_limit(&value.to_varchar()?)?;
        }
        "progress_bar_time" => {
            let wait = value
                .default_cast_as(&LogicalType::INTEGER)?
                .as_i128()
                .unwrap_or_default();
            if wait < 0 {
                return Err(Error::invalid_input("progress_bar_time setting cannot be negative"));
            }
        }
        "read_ahead_depth" => {
            null_check("read_ahead_depth setting cannot be NULL")?;
            let depth = value
                .default_cast_as(&LogicalType::BIGINT)?
                .as_i128()
                .unwrap_or_default();
            if depth < -1 {
                return Err(Error::invalid_input(
                    "read_ahead_depth must be -1 (automatic), 0 (disabled) or a positive number",
                ));
            }
        }
        "async_threads" => {
            null_check("async_threads must be a positive integer")?;
            let threads = value
                .default_cast_as(&LogicalType::BIGINT)?
                .as_i128()
                .unwrap_or_default();
            if threads < 0 {
                return Err(Error::new(ErrorKind::Syntax, "Cannot have negative async_threads!"));
            }
        }
        "http_client_pool_capacity" => {
            null_check("http_client_pool_capacity must be a positive integer")?;
            let capacity = value
                .default_cast_as(&LogicalType::BIGINT)?
                .as_i128()
                .unwrap_or_default();
            if capacity <= 0 {
                return Err(Error::invalid_input(
                    "http_client_pool_capacity must be a positive integer, RESET it to return to the automatic value",
                ));
            }
        }
        "standard_vector_size" => {
            return Err(Error::invalid_input(
                "standard_vector_size is a read-only setting determined at compile time",
            ));
        }
        "index_scan_percentage" => {
            null_check("index_scan_percentage setting cannot be NULL")?;
            let percentage = value
                .default_cast_as(&LogicalType::DOUBLE)?
                .as_f64()
                .unwrap_or_default();
            if !(0.0..=1.0).contains(&percentage) {
                return Err(Error::invalid_input("the index scan percentage must be within [0, 1]"));
            }
        }
        "ordered_aggregate_threshold" => {
            null_check("ordered_aggregate_threshold must be a positive integer")?;
            let threshold = value
                .default_cast_as(&LogicalType::UBIGINT)?
                .as_u64()
                .unwrap_or_default();
            if threshold == 0 {
                return Err(Error::parser(
                    "Invalid option for PRAGMA ordered_aggregate_threshold, value must be positive",
                ));
            }
        }
        "external_file_cache_local_max_block_size"
        | "external_file_cache_remote_max_block_size"
        | "external_file_cache_remote_min_block_size" => {
            check_external_file_cache_block_size(option, value)?;
        }
        "allocator_flush_threshold" => {
            // `StringUtil::ParseFormattedBytes`.
            roastedduck_buffer::try_parse_formatted_bytes(&value.to_varchar()?)
                .map_err(Error::invalid_input)?;
        }
        "operator_memory_limit" if !value.is_null() => {
            optional_memory_limit(&value.to_varchar()?)?;
        }
        "external_threads" => {
            // PhysicalSet casts to the option's UBIGINT input type before
            // invoking ExternalThreadsSetting::OnSet or storing the value.
            value.default_cast_as(&LogicalType::UBIGINT)?;
        }
        // `StorageCompatibilityVersionSetting::SetGlobal` (`StorageCompatibility::FromString`).
        "storage_compatibility_version" => {
            roastedduck_serde::StorageCompatibility::from_version_name(value.to_varchar()?)?;
        }
        "threads" => {
            let threads = value.default_cast_as(&LogicalType::BIGINT)?;
            if threads.as_i128().is_some_and(|threads| threads < 1) {
                return Err(Error::new(ErrorKind::Syntax, "Must have at least 1 thread!"));
            }
        }
        "disabled_optimizers" => {
            for entry in list_entries(value)? {
                OptimizerType::from_name(&entry)?;
            }
        }
        "block_allocator_memory" => {
            block_allocator_size(value, 0)?;
        }
        "max_memory" => {
            roastedduck_buffer::parse_memory_limit_or_percentage(
                &value.to_varchar()?,
                roastedduck_buffer::system_available_memory,
            )?;
        }
        // `DebugVerificationModeSetting`: the vector, serialization and compression
        // verifications are not performed by roastedDuck, so switching one on is refused
        // rather than ignored.
        "debug_verification_mode" => {
            if !value.is_null() {
                check_enum_value(
                    value,
                    "DebugVerificationMode",
                    &[
                        "DEFAULT",
                        "NONE",
                        "VERIFY_VECTORS",
                        "VERIFY_SERIALIZATION",
                        "VERIFY_FUNCTIONS",
                        "VERIFY_COMPRESSION",
                    ],
                )?;
                let mode = value.to_varchar()?;
                if !["DEFAULT", "NONE", "VERIFY_FUNCTIONS"]
                    .iter()
                    .any(|supported| mode.eq_ignore_ascii_case(supported))
                {
                    return Err(Error::not_implemented(format!(
                        "debug_verification_mode = '{mode}' is not supported yet: roastedDuck does not perform \
                         this verification"
                    )));
                }
            }
        }
        "disabled_compression_methods" => {
            use roastedduck_storage::compression::CompressionType as C;
            for entry in list_entries(value)? {
                if entry == "none" {
                    break;
                }
                let compression = C::from_enum_name(&entry).ok_or_else(|| {
                    let values: Vec<&str> =
                        C::ALL.iter().map(|compression| compression.enum_name()).collect();
                    enum_value_error(&entry, "CompressionType", &values)
                })?;
                if matches!(compression, C::Auto | C::Constant | C::Empty | C::Uncompressed) {
                    return Err(Error::invalid_input(format!(
                        "Compression method {entry} cannot be disabled"
                    )));
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// What `max_temp_directory_size` reads as without a limit. Assigning it removes the limit.
pub(crate) const DEFAULT_MAX_TEMP_DIRECTORY_SIZE: &str = "90% of available disk space";

impl Settings {
    /// `DBConfig::CheckLock`: with `lock_configuration` set only `schema`, `search_path`
    /// and the `allowed_configs` options can change.
    pub(crate) fn check_lock(&self, name: impl AsRef<[u8]>) -> Result<()> {
        let name = name.as_ref();
        let locked = self
            .other
            .get("lock_configuration")
            .and_then(|value| value.default_cast_as(&LogicalType::BOOLEAN).ok())
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if !locked || name.eq_ignore_ascii_case(b"schema") || name.eq_ignore_ascii_case(b"search_path") {
            return Ok(());
        }
        if !self.allowed_configs.is_empty() {
            let canonical = option_by_name(name);
            if canonical.is_some_and(|canonical| self.allowed_configs.contains(&canonical)) {
                return Ok(());
            }
        }
        if self
            .allowed_extension_configs
            .iter()
            .any(|allowed| allowed.as_bytes().eq_ignore_ascii_case(name))
        {
            return Ok(());
        }
        Err(Error::invalid_input(roastedduck_common::byte_format!(
            "Cannot change configuration option \"{name}\" - the configuration has been locked"
        )))
    }

    /// `PhysicalSet::GetSettingScope` with an explicit scope: a generic option whose scope
    /// target is global-only cannot be set for a session, a local-only one not globally.
    pub(crate) fn check_session_scope(
        name: impl AsRef<[u8]>,
        scope: roastedduck_ast::SetScope,
    ) -> Result<()> {
        let Some(definition) = find_option(name) else {
            return Ok(());
        };
        match (scope, definition.scope) {
            (SetScope::Session, ScopeTarget::GlobalOnly) => Err(Error::invalid_input(format!(
                "Setting \"{}\" cannot be set as a session variable - it can only be set globally",
                definition.name
            ))),
            (SetScope::Global, ScopeTarget::LocalOnly) => Err(Error::invalid_input(format!(
                "Setting \"{}\" cannot be set as a global variable - it can only be set per session",
                definition.name
            ))),
            _ => Ok(()),
        }
    }

    /// The `OnSet` / `SetGlobal` checks of options that cannot change while the database
    /// is running.
    pub(crate) fn check_running_set(name: impl AsRef<[u8]>, value: &Value) -> Result<()> {
        let name = name.as_ref();
        // The callbacks check for NULL before anything else.
        if value.is_null()
            && let Some(message) = option_by_name(name)
                .and_then(find_option)
                .and_then(|definition| definition.null_error)
        {
            return Err(Error::invalid_input(message));
        }
        let enabled = || {
            value
                .default_cast_as(&LogicalType::BOOLEAN)
                .ok()
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
        };
        match option_by_name(name).unwrap_or_default() {
            option @ ("allowed_directories" | "allowed_paths")
                if !roastedduck_function::file_system::external_access_enabled() =>
            {
                Err(Error::invalid_input(format!(
                    "Cannot change {option} when enable_external_access is disabled"
                )))
            }
            // `DefaultBlockSizeSetting::SetGlobal` (`Storage::VerifyBlockAllocSize`).
            "default_block_size" => {
                let size = value
                    .default_cast_as(&LogicalType::UBIGINT)
                    .ok()
                    .and_then(|value| value.as_u64())
                    .ok_or_else(|| Error::invalid_input("default_block_size must be an integer"))?;
                crate::storage::verify_block_alloc_size(size)
            }
            "access_mode" => Err(Error::invalid_input(
                "Cannot change access_mode setting while database is running - it must be set when opening or \
                 attaching the database",
            )),
            option @ ("custom_user_agent"
            | "disable_database_invalidation"
            | "duckdb_api"
            | "vacuum_rebuild_indexes") => Err(Error::invalid_input(format!(
                "Cannot change {option} setting while database is running"
            ))),
            option @ ("allow_community_extensions"
            | "allow_unsigned_extensions"
            | "allow_unredacted_secrets")
                if enabled() =>
            {
                Err(Error::invalid_input(format!(
                    "Cannot change {option} setting while database is running"
                )))
            }
            "enable_external_access" if enabled() => Err(Error::invalid_input(
                "Cannot enable external access while database is running",
            )),
            _ => Ok(()),
        }
    }

    /// `PhysicalSet` / `PhysicalReset` for options with their own callbacks: an option
    /// without a `SetGlobal` cannot be set globally, one without a `SetLocal` not for a
    /// session. Generic options are stored in either scope.
    pub(crate) fn check_scope(name: impl AsRef<[u8]>, scope: SetScope, reset: bool) -> Result<()> {
        let name = name.as_ref();
        let Some(definition) = find_option(name) else {
            return Ok(());
        };
        if definition.generic_default.is_some() {
            return Ok(());
        }
        let verb = if reset { "reset" } else { "set" };
        let global = match scope {
            SetScope::Global => true,
            SetScope::Session | SetScope::Local => false,
            _ => is_global_option(name),
        };
        if global && !definition.set_global {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "option \"{name}\" cannot be {verb} globally"
            )));
        }
        if !global && !definition.set_local {
            return Err(Error::catalog(roastedduck_common::byte_format!(
                "option \"{name}\" cannot be {verb} locally"
            )));
        }
        Ok(())
    }

    /// The `ResetGlobal` / `ResetLocal` checks of options that cannot be reset.
    pub(crate) fn check_running_reset(name: impl AsRef<[u8]>) -> Result<()> {
        let name = name.as_ref();
        match option_by_name(name).unwrap_or_default() {
            option @ ("allowed_directories" | "allowed_paths")
                if !roastedduck_function::file_system::external_access_enabled() =>
            {
                Err(Error::invalid_input(format!(
                    "Cannot change {option} when enable_external_access is disabled"
                )))
            }
            "custom_user_agent" => Err(Error::invalid_input(
                "Cannot change custom_user_agent setting while database is running",
            )),
            "http_logging_output" => Err(Error::not_implemented(
                "This setting is deprecated and can no longer be used. Check out the DuckDB docs on logging for \
                 more information",
            )),
            // `StandardVectorSizeSetting::ResetGlobal`.
            "standard_vector_size" => Err(Error::invalid_input(
                "standard_vector_size is a read-only setting determined at compile time",
            )),
            // `PhysicalReset` calls `OnSet` with the default value.
            option => match find_option(option).and_then(|definition| definition.generic_default) {
                Some(default) => Self::check_running_set(option, &Value::varchar(default)),
                None => Ok(()),
            },
        }
    }

    /// `AllowedConfigsSetting::SetGlobal` with `DBConfig::AddAllowedConfig`.
    fn set_allowed_configs(&mut self, value: &Value) -> Result<()> {
        use roastedduck_function::extension_entries::{EXTENSION_SETTINGS, find_extension};
        let mut allowed = Vec::new();
        let mut allowed_extensions = Vec::new();
        for entry in value.children().unwrap_or_default() {
            let name = entry.to_varchar()?;
            if name.is_empty() {
                return Err(Error::invalid_input(
                    "Cannot provide an empty string for allowed_configs",
                ));
            }
            if name.eq_ignore_ascii_case("allowed_configs") || name.eq_ignore_ascii_case("lock_configuration")
            {
                return Err(Error::invalid_input(format!(
                    "Cannot include \"{name}\" in allowed_configs"
                )));
            }
            if let Some(option) = option_by_name(&name) {
                allowed.push(option);
            } else if find_extension(&name, EXTENSION_SETTINGS).is_none() {
                return Err(Error::invalid_input(format!(
                    "Unknown configuration option \"{name}\" in allowed_configs"
                )));
            } else {
                allowed_extensions.push(name);
            }
        }
        self.allowed_configs = allowed;
        self.allowed_extension_configs = allowed_extensions;
        Ok(())
    }

    /// The options set and not reset since, by canonical name.
    pub fn assigned(&self) -> impl Iterator<Item = (&'static str, &Value)> {
        self.assigned.iter().map(|(name, value)| (*name, value))
    }

    /// The options of the parser (DuckDB's `ClientContext::GetParserOptions`).
    pub(crate) fn parser_options(&self) -> roastedduck_parser::ParserOptions {
        let identifier_case = self
            .assigned
            .iter()
            .find(|(name, _)| *name == "preserve_identifier_case")
            .and_then(|(_, value)| value.to_varchar().ok())
            .unwrap_or_else(|| "preserve_case".to_owned());
        let flag = |option: &str, default: bool| {
            self.assigned
                .iter()
                .find(|(name, _)| *name == option)
                .map_or(default, |(_, value)| {
                    value
                        .default_cast_as(&LogicalType::BOOLEAN)
                        .ok()
                        .and_then(|value| value.as_bool())
                        .unwrap_or(default)
                })
        };
        roastedduck_parser::ParserOptions {
            preserve_identifier_case: !identifier_case.eq_ignore_ascii_case("lowercase"),
            uppercase_identifiers: identifier_case.eq_ignore_ascii_case("uppercase"),
            integer_division: flag("integer_division", false),
            regex_full_match: self.assigned.iter().any(|(name, value)| {
                *name == "regex_match_operator_semantics"
                    && value
                        .as_bytes()
                        .is_some_and(|setting| setting.eq_ignore_ascii_case(b"full"))
            }),
            shell_grammar: self.assigned.iter().any(|(name, value)| {
                *name == "active_grammar_extensions" && shell_grammar_active(value)
            }),
            max_expression_depth: self.planner.max_expression_depth,
            ..roastedduck_parser::ParserOptions::default()
        }
    }

    /// `allow_parser_override_extension` (DuckDB's `AllowParserOverride`).
    pub(crate) fn parser_override(&self) -> ParserOverride {
        let mode = self
            .assigned
            .iter()
            .find(|(name, _)| *name == "allow_parser_override_extension")
            .and_then(|(_, value)| value.to_varchar().ok())
            .unwrap_or_default();
        if mode.eq_ignore_ascii_case("strict") {
            ParserOverride::Strict
        } else if mode.eq_ignore_ascii_case("fallback") {
            ParserOverride::Fallback
        } else {
            ParserOverride::Default
        }
    }

    /// `debug_verify_statement`: how statements are verified before they run.
    pub(crate) fn statement_verification(&self) -> crate::database::verification::StatementVerification {
        self.hot.statement_verification
    }

    /// `debug_verify_vector` (`DebugVerifyVectorSetting`).
    pub(crate) fn debug_verify_vector(&self) -> roastedduck_execution::operators::DebugVectorVerification {
        self.hot.debug_verify_vector
    }

    /// `max_execution_time`, in milliseconds (0: no limit).
    pub(crate) fn max_execution_time(&self) -> i64 {
        self.hot.max_execution_time
    }

    /// `AllowExtensionRepositoriesSetting::OnSet`: while the database runs, the setting only
    /// moves down, `hosts` -> `allowed` -> `hosts_only` -> `forbidden`. At start-up the
    /// current value is the default, `hosts`, so every value is accepted.
    fn check_extension_repository_access(&self, value: &str) -> Result<()> {
        let new_access = extension_repository_access(value)?;
        let current = self
            .assigned
            .iter()
            .find(|(name, _)| *name == "allow_extension_repositories")
            .and_then(|(_, value)| value.to_varchar().ok())
            .unwrap_or_else(|| "hosts".to_owned());
        let current_access = extension_repository_access(&current).unwrap_or(3);
        if new_access > current_access {
            return Err(Error::invalid_input(
                "allow_extension_repositories can only be tightened while the database is running: 'hosts' -> \
                 'allowed' -> 'hosts_only' -> 'forbidden'",
            ));
        }
        Ok(())
    }

    /// Resolves [`HotSettings`] after option `option` was set or reset.
    fn refresh_hot(&mut self, option: &str) {
        let text = |settings: &Self| {
            settings
                .assigned
                .iter()
                .find(|(name, _)| *name == option)
                .and_then(|(_, value)| value.to_varchar().ok())
        };
        match option {
            "max_execution_time" => self.hot.max_execution_time = self.integer(option),
            "debug_verify_statement" => {
                self.hot.statement_verification = text(self)
                    .and_then(|text| crate::database::verification::StatementVerification::from_name(&text))
                    .unwrap_or(crate::database::verification::StatementVerification::None);
            }
            "debug_verify_vector" => {
                self.hot.debug_verify_vector = text(self)
                    .and_then(|text| roastedduck_execution::operators::DebugVectorVerification::from_name(&text))
                    .unwrap_or_default();
            }
            _ => {}
        }
    }

    /// The value of boolean generic option `option` (its default if not set).
    pub(crate) fn flag(&self, option: &str) -> bool {
        self.assigned
            .iter()
            .find(|(name, _)| *name == option)
            .map(|(_, value)| value)
            .and_then(|value| value.default_cast_as(&LogicalType::BOOLEAN).ok())
            .and_then(|value| value.as_bool())
            .unwrap_or_else(|| {
                find_option(option)
                    .and_then(|definition| definition.generic_default)
                    .is_some_and(|default| default == "true")
            })
    }

    /// The value of integer option `option` (its default if not set).
    pub(crate) fn integer(&self, option: &str) -> i64 {
        self.assigned
            .iter()
            .find(|(name, _)| *name == option)
            .map(|(_, value)| value)
            .and_then(|value| value.default_cast_as(&LogicalType::BIGINT).ok())
            .and_then(|value| value.as_i64())
            .unwrap_or_else(|| {
                find_option(option)
                    .and_then(|definition| definition.generic_default)
                    .and_then(|default| default.parse().ok())
                    .unwrap_or_default()
            })
    }

    /// `errors_as_json`: errors of statements are reported as JSON objects.
    pub(crate) fn errors_as_json(&self) -> bool {
        self.enabled("errors_as_json")
    }

    /// `debug_skip_checkpoint_on_commit`: commits never checkpoint
    /// (`DebugSkipCheckpointOnCommitSetting`).
    pub(crate) fn skip_checkpoint_on_commit(&self) -> bool {
        self.enabled("debug_skip_checkpoint_on_commit")
    }

    /// `auto_checkpoint_skip_wal_threshold`: a commit that checkpoints and whose
    /// estimated size is at least this many bytes does not write its changes to the WAL
    /// (`AutoCheckpointSkipWalThresholdSetting`, 100000).
    pub(crate) fn auto_checkpoint_skip_wal_threshold(&self) -> u64 {
        self.assigned
            .iter()
            .find(|(name, _)| *name == "auto_checkpoint_skip_wal_threshold")
            .and_then(|(_, value)| value.default_cast_as(&LogicalType::UBIGINT).ok())
            .and_then(|value| value.as_u64())
            .unwrap_or(100_000)
    }

    /// `debug_force_external`: operators that can work out of core start out of core
    /// (`ClientConfig::force_external`).
    pub(crate) fn force_external(&self) -> bool {
        self.enabled("debug_force_external")
    }

    /// `enable_progress_bar`: the progress of running queries is tracked
    /// (`ClientConfig::enable_progress_bar`).
    pub(crate) fn enable_progress_bar(&self) -> bool {
        self.enabled("enable_progress_bar")
    }

    /// How long a query runs before its progress is printed (`progress_bar_time`), or `None` if it
    /// is not (`ClientConfig::print_progress_bar`).
    pub(crate) fn progress_bar_wait(&self) -> Option<std::time::Duration> {
        let assigned = |option: &str| self.assigned.iter().find(|(name, _)| *name == option);
        if assigned("enable_progress_bar_print").is_some() && !self.enabled("enable_progress_bar_print") {
            return None;
        }
        let wait = assigned("progress_bar_time").and_then(|(_, value)| value.as_i128());
        Some(std::time::Duration::from_millis(
            wait.and_then(|wait| u64::try_from(wait).ok()).unwrap_or(2000),
        ))
    }

    pub(crate) fn disable_progress_bar(&mut self, reason: &'static str) {
        self.progress_bar_disabled = Some(reason);
    }

    /// `ProgressBar::SystemOverrideCheck`.
    fn check_progress_bar(&self, option: &str) -> Result<()> {
        match self.progress_bar_disabled {
            Some(reason)
                if matches!(
                    option,
                    "enable_progress_bar" | "enable_progress_bar_print" | "progress_bar_time"
                ) =>
            {
                Err(Error::invalid_input(format!(
                    "Could not change the progress bar setting because: '{reason}'"
                )))
            }
            _ => Ok(()),
        }
    }

    /// `max_streaming_buffer_size`: how many bytes a streaming result buffers before its
    /// query waits for the caller to fetch (`ClientConfig::max_streaming_buffer_size`,
    /// 10 MiB).
    pub(crate) fn streaming_buffer_size(&self) -> u64 {
        self.assigned
            .iter()
            .find(|(name, _)| *name == "max_streaming_buffer_size")
            .and_then(|(_, value)| value.to_varchar().ok())
            .and_then(|text| roastedduck_buffer::parse_memory_limit(&text).ok())
            .unwrap_or(10 * 1024 * 1024)
    }

    /// Whether boolean option `option` was set to false.
    pub(crate) fn turned_off(&self, option: &str) -> bool {
        self.assigned.iter().any(|(name, value)| {
            *name == option
                && value
                    .to_varchar()
                    .is_ok_and(|text| text.eq_ignore_ascii_case("false") || text == "0")
        })
    }

    /// Whether boolean option `option` was set to true.
    pub(crate) fn enabled(&self, option: &str) -> bool {
        self.assigned.iter().any(|(name, value)| {
            *name == option
                && value
                    .to_varchar()
                    .is_ok_and(|text| text.eq_ignore_ascii_case("true") || text == "1")
        })
    }

    /// Resolve a native built-in name, preserving the original unknown-name diagnostic.
    pub(crate) fn resolve_option(&self, name: impl AsRef<[u8]>) -> Result<&'static str> {
        let name = name.as_ref();
        canonical_option(name).ok_or_else(|| unrecognized(name, |option| self.enabled(option)))
    }

    /// `SET name = value`: the value is cast to the option's input type
    /// (`PhysicalSet::SetVariable`), checked and stored.
    pub fn set(&mut self, name: impl AsRef<[u8]>, value: &Value) -> Result<()> {
        let name = name.as_ref();
        let option = canonical_name(name).ok_or_else(|| unrecognized(name, |option| self.enabled(option)))?;
        check_user_adjustable(option)?;
        let cast = cast_input(option, value)?;
        self.check_progress_bar(option)?;
        let normalized;
        let value = if option == "preserve_identifier_case" {
            normalized = identifier_case_value(&cast)?;
            &normalized
        } else if matches!(option, "allowed_paths" | "allowed_directories") {
            normalized = roastedduck_function::file_system::configured_access_paths(
                &cast,
                option == "allowed_directories",
            )?;
            &normalized
        } else {
            &cast
        };
        self.apply(option, value)?;
        match self.assigned.iter_mut().find(|(name, _)| *name == option) {
            Some((_, assigned)) => *assigned = value.clone(),
            None => self.assigned.push((option, value.clone())),
        }
        self.refresh_hot(option);
        if option == "progress_bar_time" {
            self.set("enable_progress_bar", &Value::boolean(true))?;
        }
        Ok(())
    }

    /// Applies the value of the option `option` (a canonical name).
    fn apply(&mut self, option: &'static str, value: &Value) -> Result<()> {
        let canonical = option_by_name(option).unwrap_or(option);
        check_value(canonical, value)?;
        if canonical == "allow_extension_repositories" {
            self.check_extension_repository_access(&value.to_varchar()?)?;
        }
        if canonical == "allowed_configs" {
            self.set_allowed_configs(value)?;
        }
        match canonical {
            "enable_profiling" => return self.profiler.set_enable_profiling(value),
            "profiling_output" => return self.profiler.set_save_location(value),
            "profiling_mode" => {
                let warning = self.profiler.set_mode(value)?;
                self.pending_warnings.push(warning.to_owned());
                return Ok(());
            }
            "profiling_coverage" => return self.profiler.set_coverage(value),
            "profiling_renderer_settings" => return self.profiler.set_renderer_settings(value),
            "tracked_metrics" => return self.profiler.set_tracked_metrics(value),
            "legacy_metrics_format" => {
                self.profiler.legacy_metrics_format = value
                    .default_cast_as(&LogicalType::BOOLEAN)?
                    .as_bool()
                    .unwrap_or(false);
            }
            _ => {}
        }
        match option {
            "default_order" => {
                let parameter = value.to_varchar()?.to_lowercase();
                self.planner.default_order = match parameter.as_str() {
                    "ascending" | "asc" => OrderType::Ascending,
                    "descending" | "desc" => OrderType::Descending,
                    _ => {
                        return Err(Error::invalid_input(format!(
                            "Unrecognized parameter for option DEFAULT_ORDER \"{parameter}\". Expected ASC or DESC."
                        )));
                    }
                };
            }
            "default_null_order" => {
                let parameter = value.to_varchar()?.to_lowercase();
                self.planner.default_null_order = match parameter.as_str() {
                    "nulls_first" | "nulls first" | "null first" | "first" => DefaultNullOrder::NullsFirst,
                    "nulls_last" | "nulls last" | "null last" | "last" => DefaultNullOrder::NullsLast,
                    "nulls_first_on_asc_last_on_desc" | "sqlite" | "mysql" => {
                        DefaultNullOrder::NullsFirstOnAscLastOnDesc
                    }
                    "nulls_last_on_asc_first_on_desc" | "postgres" => {
                        DefaultNullOrder::NullsLastOnAscFirstOnDesc
                    }
                    _ => {
                        return Err(Error::new(
                            ErrorKind::Parser,
                            format!(
                                "Unrecognized parameter for option NULL_ORDER \"{parameter}\", expected either NULLS \
                                 FIRST, NULLS LAST, SQLite, MySQL or Postgres"
                            ),
                        ));
                    }
                };
            }
            "max_expression_depth" => {
                let depth = value.default_cast_as(&LogicalType::UBIGINT)?;
                self.planner.max_expression_depth = depth
                    .as_i128()
                    .and_then(|depth| u64::try_from(depth).ok())
                    .ok_or_else(|| Error::internal("max_expression_depth is not a UBIGINT"))?;
            }
            // A generic option: NULL is stored as it is (and reads back NULL); the binder
            // then lists as many schemas as by default.
            "catalog_error_max_schemas" if value.is_null() => {
                self.planner.catalog_error_max_schemas = PlannerConfig::default().catalog_error_max_schemas;
            }
            "catalog_error_max_schemas" => {
                let count = value.default_cast_as(&LogicalType::UBIGINT)?;
                self.planner.catalog_error_max_schemas = count
                    .as_i128()
                    .and_then(|count| usize::try_from(count).ok())
                    .ok_or_else(|| Error::internal("catalog_error_max_schemas is not a UBIGINT"))?;
            }
            "default_collation" => {
                let collation = value.to_varchar()?.to_lowercase();
                // `DefaultCollationSetting::OnSet` binds a dummy collation.
                roastedduck_planner::collation_binding::test_collation(
                    &collation,
                    &self.extension_collations,
                )?;
                self.planner.default_collation = collation;
            }
            "pivot_filter_threshold" | "pivot_limit" => {
                let count = value.default_cast_as(&LogicalType::UBIGINT)?;
                let count = count
                    .as_i128()
                    .and_then(|count| u64::try_from(count).ok())
                    .ok_or_else(|| Error::internal("pivot setting is not a UBIGINT"))?;
                if option == "pivot_limit" {
                    self.planner.pivot_limit = count;
                } else {
                    self.planner.pivot_filter_threshold = count;
                }
            }
            "order_by_non_integer_literal" => {
                let enabled = value.default_cast_as(&LogicalType::BOOLEAN)?;
                self.planner.order_by_non_integer_literal = enabled.as_bool().unwrap_or(false);
            }
            "legacy_disable_null_type" => {
                self.planner.legacy_disable_null_type = value.as_bool().unwrap_or(false);
            }
            "old_implicit_casting" => {
                let enabled = value.default_cast_as(&LogicalType::BOOLEAN)?;
                self.planner.old_implicit_casting = enabled.as_bool().unwrap_or(false);
            }
            "ignore_unknown_crs" => {
                let enabled = value.default_cast_as(&LogicalType::BOOLEAN)?;
                self.planner.ignore_unknown_crs = enabled.as_bool().unwrap_or(false);
            }
            "scalar_subquery_error_on_multiple_rows" => {
                let enabled = value.default_cast_as(&LogicalType::BOOLEAN)?;
                self.planner.scalar_subquery_error_on_multiple_rows = enabled.as_bool().unwrap_or(true);
            }
            "enable_view_dependencies" | "enable_macro_dependencies" | "allow_unredacted_secrets" => {
                let enabled = value
                    .default_cast_as(&LogicalType::BOOLEAN)?
                    .as_bool()
                    .unwrap_or(false);
                match option {
                    "enable_view_dependencies" => self.planner.enable_view_dependencies = enabled,
                    "enable_macro_dependencies" => self.planner.enable_macro_dependencies = enabled,
                    _ => self.planner.allow_unredacted_secrets = enabled,
                }
                self.other.insert(option, value.clone());
            }
            "perfect_ht_threshold" => {
                // DuckDB's `PerfectHtThresholdSetting::OnSet`.
                let bits = value
                    .default_cast_as(&LogicalType::UBIGINT)?
                    .as_i128()
                    .unwrap_or(0);
                if bits > 32 {
                    return Err(Error::new(
                        ErrorKind::Parser,
                        "Perfect HT threshold out of range: should be within range 0 - 32",
                    ));
                }
                self.other.insert(option, value.clone());
            }
            "disabled_optimizers" => {
                OptimizerType::parse_list(&value.to_varchar()?)?;
                self.other.insert(option, value.clone());
            }
            "explain_output" => {
                let parameter = value.to_varchar()?;
                ExplainOutput::parse(&parameter)?;
                self.other
                    .insert(option, Value::varchar(parameter.to_ascii_lowercase()));
            }
            other => {
                self.other.insert(other, value.clone());
            }
        }
        Ok(())
    }

    /// The settings that steer the optimizer.
    pub fn optimizer_config(&self) -> OptimizerConfig {
        let boolean = |name: &str| {
            self.other
                .get(name)
                .and_then(|value| value.default_cast_as(&LogicalType::BOOLEAN).ok())
                .and_then(|value| value.as_bool())
                .unwrap_or(false)
        };
        let count = |name: &str, default: u64| {
            self.other
                .get(name)
                .and_then(|value| value.default_cast_as(&LogicalType::UBIGINT).ok())
                .and_then(|value| value.as_i128())
                .and_then(|value| u64::try_from(value).ok())
                .unwrap_or(default)
        };
        OptimizerConfig {
            enabled: self.flag("enable_optimizer"),
            disabled: self
                .other
                .get("disabled_optimizers")
                .and_then(|value| value.to_varchar().ok())
                .and_then(|list| OptimizerType::parse_list(&list).ok())
                .unwrap_or_default(),
            force_no_cross_product: boolean("debug_force_no_cross_product"),
            prefer_range_joins: boolean("prefer_range_joins"),
            preserve_insertion_order: self
                .other
                .get("preserve_insertion_order")
                .and_then(|value| value.default_cast_as(&LogicalType::BOOLEAN).ok())
                .and_then(|value| value.as_bool())
                .unwrap_or(true),
            approximate_join_order_threshold: count("approximate_join_order_threshold", 12),
            late_materialization_max_rows: count("late_materialization_max_rows", 50),
            verify_column_bindings: boolean("debug_verify_column_bindings"),
            verification_projection: boolean("debug_verification_projection"),
            verify_stats: boolean("debug_verify_stats"),
        }
    }

    /// The `debug_order_verification` setting.
    pub fn order_verification(&self) -> roastedduck_planner::OrderVerification {
        self.other
            .get("debug_order_verification")
            .and_then(|value| value.to_varchar().ok())
            .map_or(roastedduck_planner::OrderVerification::None, |value| {
                roastedduck_planner::OrderVerification::from_name(&value)
            })
    }

    /// The `explain_output` setting.
    pub fn explain_output(&self) -> ExplainOutput {
        self.other
            .get("explain_output")
            .and_then(|value| value.to_varchar().ok())
            .and_then(|value| ExplainOutput::parse(&value).ok())
            .unwrap_or_default()
    }

    /// `index_scan_max_count` and `index_scan_percentage`: an index scan is used when at
    /// most `max(count, percentage * rows)` rows match.
    pub fn index_scan_thresholds(&self) -> (u64, f64) {
        let max_count = self
            .other
            .get("index_scan_max_count")
            .and_then(|value| value.default_cast_as(&LogicalType::UBIGINT).ok())
            .and_then(|value| value.as_i128())
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or(roastedduck_execution::operators::DEFAULT_INDEX_SCAN_MAX_COUNT);
        let percentage = self
            .other
            .get("index_scan_percentage")
            .and_then(|value| value.default_cast_as(&LogicalType::DOUBLE).ok())
            .and_then(|value| value.as_f64())
            .unwrap_or(roastedduck_execution::operators::DEFAULT_INDEX_SCAN_PERCENTAGE);
        (max_count, percentage)
    }

    /// The settings that steer physical join planning.
    pub fn join_plan_settings(&self) -> JoinPlanSettings {
        let defaults = JoinPlanSettings::default();
        let unsigned = |name: &str, default: u64| {
            self.other
                .get(name)
                .and_then(|value| value.default_cast_as(&LogicalType::UBIGINT).ok())
                .and_then(|value| value.as_i128())
                .and_then(|value| u64::try_from(value).ok())
                .unwrap_or(default)
        };
        let boolean = |name: &str, default: bool| {
            self.other
                .get(name)
                .and_then(|value| value.default_cast_as(&LogicalType::BOOLEAN).ok())
                .and_then(|value| value.as_bool())
                .unwrap_or(default)
        };
        JoinPlanSettings {
            nested_loop_join_threshold: unsigned(
                "nested_loop_join_threshold",
                defaults.nested_loop_join_threshold,
            ),
            merge_join_threshold: unsigned("merge_join_threshold", defaults.merge_join_threshold),
            prefer_range_joins: boolean("prefer_range_joins", defaults.prefer_range_joins),
            scalar_subquery_error_on_multiple_rows: self.planner.scalar_subquery_error_on_multiple_rows,
            asof_loop_join_threshold: unsigned("asof_loop_join_threshold", defaults.asof_loop_join_threshold),
            dynamic_or_filter_threshold: unsigned(
                "dynamic_or_filter_threshold",
                defaults.dynamic_or_filter_threshold,
            ),
            perfect_ht_threshold: unsigned("perfect_ht_threshold", defaults.perfect_ht_threshold),
        }
    }

    /// `RESET name`.
    pub fn reset(&mut self, name: impl AsRef<[u8]>) -> Result<()> {
        let name = name.as_ref();
        let option = canonical_name(name).ok_or_else(|| unrecognized(name, |option| self.enabled(option)))?;
        check_user_adjustable(option)?;
        self.check_progress_bar(option)?;
        if option == "allowed_configs" {
            self.allowed_configs.clear();
            self.allowed_extension_configs.clear();
        }
        if option == "allow_extension_repositories" {
            // The reset runs `OnSet` with the default, `hosts`.
            self.check_extension_repository_access("hosts")?;
        }
        self.assigned.retain(|(name, _)| *name != option);
        self.refresh_hot(option);
        if option == "progress_bar_time" {
            self.set("enable_progress_bar", &Value::boolean(false))?;
        }
        let defaults = PlannerConfig::default();
        match option_by_name(option).unwrap_or(option) {
            "enable_profiling" => self.profiler.reset_enable_profiling(),
            "profiling_output" => self.profiler.reset_save_location(),
            "profiling_mode" => self.profiler.reset_mode(),
            "profiling_coverage" => self.profiler.reset_coverage(),
            "profiling_renderer_settings" => self.profiler.reset_renderer_settings(),
            "tracked_metrics" => self.profiler.reset_tracked_metrics(),
            "legacy_metrics_format" => self.profiler.legacy_metrics_format = false,
            _ => {}
        }
        match option {
            "default_order" => self.planner.default_order = defaults.default_order,
            "default_null_order" => self.planner.default_null_order = defaults.default_null_order,
            "max_expression_depth" => self.planner.max_expression_depth = defaults.max_expression_depth,
            "catalog_error_max_schemas" => {
                self.planner.catalog_error_max_schemas = defaults.catalog_error_max_schemas;
            }
            "order_by_non_integer_literal" => {
                self.planner.order_by_non_integer_literal = defaults.order_by_non_integer_literal;
            }
            "legacy_disable_null_type" => {
                self.planner.legacy_disable_null_type = defaults.legacy_disable_null_type;
            }
            "old_implicit_casting" => self.planner.old_implicit_casting = defaults.old_implicit_casting,
            "ignore_unknown_crs" => self.planner.ignore_unknown_crs = defaults.ignore_unknown_crs,
            "scalar_subquery_error_on_multiple_rows" => {
                self.planner.scalar_subquery_error_on_multiple_rows =
                    defaults.scalar_subquery_error_on_multiple_rows;
            }
            "default_collation" => self.planner.default_collation = defaults.default_collation,
            "pivot_limit" => self.planner.pivot_limit = defaults.pivot_limit,
            "enable_view_dependencies" => {
                self.planner.enable_view_dependencies = defaults.enable_view_dependencies;
                self.other.remove(option);
            }
            "enable_macro_dependencies" => {
                self.planner.enable_macro_dependencies = defaults.enable_macro_dependencies;
                self.other.remove(option);
            }
            "allow_unredacted_secrets" => {
                self.planner.allow_unredacted_secrets = defaults.allow_unredacted_secrets;
                self.other.remove(option);
            }
            "pivot_filter_threshold" => self.planner.pivot_filter_threshold = defaults.pivot_filter_threshold,
            other => {
                self.other.remove(other);
            }
        }
        Ok(())
    }
}

/// The configuration a statement sees (the values `current_setting` and
/// `duckdb_settings()` report): the connection's options, its search path and the
/// database's limits.
#[derive(Debug)]
pub(crate) struct SettingsSnapshot {
    /// The database. What it configures for every connection (memory, temporary files,
    /// threads, logging, the extension options and their global values, including those
    /// of providers loaded during binding) is read when asked, as DuckDB reads its
    /// `DBConfig`; the weak reference does not keep the database open.
    pub instance: std::sync::Weak<crate::database::DatabaseInstance>,
    /// The connection's settings, shared until it changes them.
    pub settings: std::sync::Arc<Settings>,
    /// The options the session set for itself (`duckdb_settings()` shows them `LOCAL`).
    pub session_options: Vec<&'static str>,
    /// `search_path`, rendered like `CatalogSearchPath::SetPathsToString`.
    pub search_path: roastedduck_common::ByteString,
    /// The schema unqualified names resolve in (`schema`).
    pub schema: roastedduck_common::ByteString,
    /// The session values of extension options (`LOCAL` scope), by option name.
    pub extension_session: Vec<(String, Value)>,
}

impl SettingsSnapshot {
    /// `access_mode`, fixed when the database opened.
    fn access_mode(&self) -> crate::config::AccessMode {
        self.instance
            .upgrade()
            .map_or_else(crate::config::AccessMode::default, |instance| instance.access_mode())
    }

    /// The value of logging option `name`, from the log manager's configuration.
    fn logging_value(&self, name: &str) -> Option<Value> {
        if !matches!(
            name,
            "enable_logging"
                | "logging_level"
                | "logging_mode"
                | "logging_sink"
                | "logging_storage"
                | "enabled_log_types"
                | "disabled_log_types"
        ) {
            return None;
        }
        let config = self.instance.upgrade()?.log_manager.config();
        crate::logging::setting_value(&config, name)
    }

    /// The buffer manager's memory limit (`max_memory`).
    fn memory_limit(&self) -> u64 {
        self.instance
            .upgrade()
            .map_or(0, |instance| instance.env.buffer_manager.max_memory())
    }

    /// The temporary directory (`temp_directory`).
    fn temp_directory(&self) -> roastedduck_common::ByteString {
        self.instance
            .upgrade()
            .map(|instance| instance.env.buffer_manager.temporary_directory())
            .unwrap_or_default()
    }

    /// The limit of the temporary directory (`max_temp_directory_size`).
    fn max_swap(&self) -> Option<u64> {
        self.instance
            .upgrade()
            .and_then(|instance| instance.env.buffer_manager.max_swap())
    }

    /// The memory set aside for blocks (`block_allocator_memory`).
    fn block_allocator_memory(&self) -> u64 {
        self.instance.upgrade().map_or(0, |instance| {
            instance
                .env
                .buffer_manager
                .pool()
                .allocator()
                .physical_memory_size() as u64
        })
    }

    /// `threads`.
    fn threads(&self) -> u64 {
        self.instance
            .upgrade()
            .map_or(1, |instance| instance.env.threads() as u64)
    }

    /// The threads for asynchronous I/O (`DBConfig::GetSystemMaxAsyncThreads`): four per
    /// core, at most 256.
    fn async_threads() -> u64 {
        std::thread::available_parallelism()
            .map_or(1, std::num::NonZeroUsize::get)
            .saturating_mul(4)
            .min(256) as u64
    }
}

/// The SQL type an option's value has (`DBConfig::ParseLogicalType` of its `input_type`).
fn input_type(definition: &SettingDefinition) -> LogicalType {
    match definition.input_type {
        "BOOLEAN" => LogicalType::BOOLEAN,
        "BIGINT" => LogicalType::BIGINT,
        "UBIGINT" => LogicalType::UBIGINT,
        "INTEGER" => LogicalType::INTEGER,
        "DOUBLE" => LogicalType::DOUBLE,
        "FLOAT" => LogicalType::FLOAT,
        "VARCHAR[]" => LogicalType::list(LogicalType::VARCHAR),
        "MAP(VARCHAR, VARCHAR)" => LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR),
        _ => LogicalType::VARCHAR,
    }
}

/// `Value::CastAs` of a new value of option `option` to its input type
/// (`PhysicalSet::SetVariable`, before any callback sees it).
pub(crate) fn cast_input(option: &str, value: &Value) -> Result<Value> {
    match find_option(option) {
        Some(definition) => value.default_cast_as(&input_type(definition)),
        None => Ok(value.clone()),
    }
}

/// The deprecation warning a `SET` of a deprecated generic option logs
/// (`SettingCallbackInfo::WarnDeprecated`; options with their own callbacks warn in them).
pub(crate) fn deprecation_warning(option: &str) -> Option<String> {
    find_option(option)
        .filter(|definition| definition.deprecated && definition.generic_default.is_some())
        .map(|definition| deprecation_text(definition.name))
}

pub(crate) fn deprecation_text(option: &str) -> String {
    format!("The '{option}' setting is deprecated and will be removed in a future release.")
}

/// The size `block_allocator_memory` sets: a byte size, or a percentage of the memory
/// limit `maximum_memory` (`BlockAllocatorMemorySetting::SetGlobal`).
pub(crate) fn block_allocator_size(value: &Value, maximum_memory: u64) -> Result<u64> {
    let input = value.to_varchar()?;
    let Some(percentage) = input.strip_suffix('%') else {
        return roastedduck_buffer::parse_memory_limit(&input);
    };
    match percentage.trim().parse::<f64>() {
        // `LossyNumericCast<idx_t>(percentage) * maximum_memory / 100`.
        Ok(percentage) if (0.0..=100.0).contains(&percentage) => {
            Ok((u128::from(percentage as u64) * u128::from(maximum_memory) / 100) as u64)
        }
        _ => Err(Error::invalid_input(format!(
            "Unable to parse valid percentage (input: {input})"
        ))),
    }
}

/// `DBConfig::ParseMemoryLimit`: a byte size, or `None` (unlimited) for a negative size,
/// `null` or `none`.
pub(crate) fn optional_memory_limit(text: &str) -> Result<Option<u64>> {
    if text.starts_with('-') || text == "null" || text == "none" {
        return Ok(None);
    }
    match roastedduck_buffer::parse_memory_limit(text) {
        Ok(limit) if limit == u64::MAX => Ok(None),
        Ok(limit) => Ok(Some(limit)),
        Err(error) if error.raw_message() == "Memory cannot be negative" => Ok(None),
        Err(error) => Err(error),
    }
}

/// Byte sizes are shown normalised (`1GB` reads back as `953.6 MiB`).
fn normalized_bytes(value: &Value) -> Result<Value> {
    let limit = roastedduck_buffer::parse_memory_limit_or_percentage(
        &value.to_varchar()?,
        roastedduck_buffer::system_available_memory,
    )?;
    Ok(Value::varchar(roastedduck_buffer::format_bytes(limit)))
}

impl SettingsSnapshot {
    /// The options extensions added, with their current value and whether the session set
    /// it (`LOCAL` scope) rather than reading the global value.
    fn extension_values(&self) -> Vec<(roastedduck_function::ExtensionOption, Value, bool)> {
        let Some(instance) = self.instance.upgrade() else {
            return Vec::new();
        };
        instance
            .extension_option_values()
            .into_iter()
            .map(|(option, global)| {
                match self
                    .extension_session
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(&option.name))
                {
                    Some((_, value)) => (option, value.clone(), true),
                    None => (option, global, false),
                }
            })
            .collect()
    }

    /// The current value of extension option `name` and where it comes from.
    fn extension_value(&self, name: &str) -> Option<(Value, roastedduck_function::SettingScope)> {
        use roastedduck_function::SettingScope;
        let session = self
            .extension_session
            .iter()
            .find(|(option, _)| option.eq_ignore_ascii_case(name));
        match session {
            Some((_, value)) => Some((value.clone(), SettingScope::Local)),
            None => {
                let value = self.instance.upgrade()?.extension_option_value(name)?;
                Some((value, SettingScope::Global))
            }
        }
    }

    /// The value assigned to `name` (or an alias of it) by `SET`, if any.
    fn assigned(&self, names: &[&str]) -> Option<&Value> {
        self.settings
            .assigned
            .iter()
            .find(|(option, _)| names.iter().any(|name| option.eq_ignore_ascii_case(name)))
            .map(|(_, value)| value)
    }

    /// The current value of `definition` (`ConfigurationOption::get_setting`).
    fn value(&self, definition: &SettingDefinition) -> Result<Value> {
        let ty = input_type(definition);
        let names = [definition.name];
        let assigned = self.assigned(&names);
        if let Some(value) = self.logging_value(definition.name) {
            return Ok(value);
        }
        let profiler = &self.settings.profiler;
        let value = match definition.name {
            // This setting changes the filesystem registry; its getter is write-only.
            "disabled_filesystems" => Value::varchar(""),
            "allowed_configs" => Value::list(
                LogicalType::VARCHAR,
                self.settings.allowed_configs.iter().map(Value::varchar)
                    .chain(self.settings.allowed_extension_configs.iter().map(Value::varchar))
                    .collect(),
            ),
            "access_mode" => Value::varchar(match self.access_mode() {
                crate::config::AccessMode::Automatic => "automatic",
                crate::config::AccessMode::ReadOnly => "read_only",
                crate::config::AccessMode::ReadWrite => "read_write",
            }),
            "enable_profiling" => profiler.enable_profiling_value(),
            "profiling_output" => Value::varchar(&profiler.save_location),
            "profiling_mode" => profiler.mode_value(),
            "profiling_coverage" => profiler.coverage_value(),
            "profiling_renderer_settings" => profiler.renderer_settings_value(),
            "tracked_metrics" => profiler.tracked_metrics_value(),
            "standard_vector_size" => Value::ubigint(roastedduck_common::STANDARD_VECTOR_SIZE as u64),
            // `DisabledCompressionMethodsSetting::GetSetting`: the methods in enum order,
            // by their `CompressionTypeToString` names.
            "disabled_compression_methods" => match self.instance.upgrade() {
                Some(instance) => Value::varchar(
                    instance
                        .compression_config()
                        .disabled_methods()
                        .iter()
                        .map(|method| method.name())
                        .collect::<Vec<_>>()
                        .join(","),
                ),
                None => Value::varchar(""),
            },
            "secret_directory" => match (assigned, self.instance.upgrade()) {
                (Some(value), _) => value.default_cast_as(&ty)?,
                (None, Some(instance)) => Value::varchar(instance.secrets.secret_directory()),
                (None, None) => Value::null(ty),
            },
            // The automatic HTTP client pool is as large as the asynchronous I/O concurrency.
            "async_threads" | "http_client_pool_capacity" => match assigned {
                Some(value) => value.default_cast_as(&ty)?,
                None => Value::bigint(i64::try_from(Self::async_threads()).unwrap_or(i64::MAX)),
            },
            "active_grammar_extensions" => match assigned {
                Some(value) if !value.is_null() => value.default_cast_as(&ty)?,
                _ => Value::list(LogicalType::VARCHAR, Vec::new()),
            },
            // `MaxStreamingBufferSizeSetting::GetSetting`: the size, human readable.
            "max_streaming_buffer_size" => Value::varchar(roastedduck_buffer::format_bytes(
                self.settings.streaming_buffer_size(),
            )),
            // `AllocatorBulkDeallocationFlushThresholdSetting::GetSetting`: the threshold,
            // human readable (512 MiB by default).
            "allocator_bulk_deallocation_flush_threshold" => Value::varchar(roastedduck_buffer::format_bytes(
                assigned
                    .filter(|value| !value.is_null())
                    .and_then(|value| value.to_varchar().ok())
                    .and_then(|text| roastedduck_buffer::parse_memory_limit(&text).ok())
                    .unwrap_or(512 * 1024 * 1024),
            )),
            "operator_memory_limit" => match assigned
                .filter(|value| !value.is_null())
                .map(|value| optional_memory_limit(&value.to_varchar()?))
                .transpose()?
                .flatten()
            {
                Some(limit) => Value::varchar(roastedduck_buffer::format_bytes(limit)),
                None => Value::null(LogicalType::VARCHAR),
            },
            // `DBConfig::GetWriteBufferMemoryLimit`: a fifth of the memory limit per thread.
            "write_buffer_row_group_memory_limit" => match assigned {
                Some(value) => normalized_bytes(value)?,
                None => Value::varchar(roastedduck_buffer::format_bytes(
                    self.memory_limit() / 5 / (self.threads() + 1),
                )),
            },
            "default_null_order" => {
                Value::varchar(match self.settings.planner.default_null_order {
                    DefaultNullOrder::NullsFirst => "NULLS_FIRST",
                    DefaultNullOrder::NullsLast => "NULLS_LAST",
                    DefaultNullOrder::NullsFirstOnAscLastOnDesc => "NULLS_FIRST_ON_ASC_LAST_ON_DESC",
                    DefaultNullOrder::NullsLastOnAscFirstOnDesc => "NULLS_LAST_ON_ASC_FIRST_ON_DESC",
                })
            }
            // The default reads `ASCENDING`; assigned values are stored as `ASC`/`DESC`.
            "default_order" => {
                Value::varchar(match (self.settings.planner.default_order, assigned.is_some()) {
                    (OrderType::Descending, true) => "DESC",
                    (OrderType::Descending, false) => "DESCENDING",
                    (_, true) => "ASC",
                    (_, false) => "ASCENDING",
                })
            }
            "search_path" => Value::try_varchar(&self.search_path)?,
            "schema" => Value::try_varchar(&self.schema)?,
            "threads" => match assigned {
                Some(value) => value.default_cast_as(&ty)?,
                None => Value::bigint(i64::try_from(self.threads()).unwrap_or(i64::MAX)),
            },
            "max_memory" => match assigned {
                Some(value) => normalized_bytes(value)?,
                None => Value::varchar(roastedduck_buffer::format_bytes(self.memory_limit())),
            },
            "block_allocator_memory" => {
                Value::varchar(roastedduck_buffer::format_bytes(self.block_allocator_memory()))
            }
            "max_temp_directory_size" => match (assigned, self.max_swap()) {
                (Some(value), _) if value.as_str() != Some(DEFAULT_MAX_TEMP_DIRECTORY_SIZE) => {
                    normalized_bytes(value)?
                }
                (None, Some(limit)) => Value::varchar(roastedduck_buffer::format_bytes(limit)),
                _ => Value::varchar(DEFAULT_MAX_TEMP_DIRECTORY_SIZE),
            },
            // The getter exposes the buffer manager's path; a NULL assignment
            // disables temporary storage and therefore reads back as an empty path.
            "temp_directory" => Value::try_varchar(&self.temp_directory())?,
            _ => match (assigned, definition.default_value) {
                (Some(value), _) => value.default_cast_as(&ty)?,
                (None, Some(default)) => Value::varchar(default).default_cast_as(&ty)?,
                (None, None) => Value::null(ty),
            },
        };
        Ok(value)
    }
}

impl roastedduck_function::SettingsSource for SettingsSnapshot {
    fn plan_presenter(&self) -> Option<std::sync::Arc<dyn roastedduck_common::tree_renderer::PlanPresenter>> {
        self.settings.profiler.presenter.clone()
    }

    fn verify_parallelism(&self) -> bool {
        self.settings.verify_parallelism
    }

    fn check_lock(&self, name: &str) -> Result<()> {
        self.settings.check_lock(name)
    }

    fn current_setting(&self, name: &str) -> Result<Value> {
        let definition = find_option(name);
        if definition.is_none()
            && let Some((value, _)) = self.extension_value(name)
        {
            return Ok(value);
        }
        let definition = definition.ok_or_else(|| {
            let extension_names: Vec<String> = self
                .extension_values()
                .into_iter()
                .map(|(option, _, _)| option.name)
                .collect();
            unrecognized_with(name, &extension_names, |option| {
                self.current_setting(option)
                    .ok()
                    .and_then(|value| value.as_bool())
                    .unwrap_or(false)
            })
        })?;
        self.value(definition)
    }

    /// Extension options are local once the session set them; the built-in options have
    /// the scope `duckdb_settings()` shows.
    fn current_setting_scope(&self, name: &str) -> Option<(Value, roastedduck_function::SettingScope)> {
        use roastedduck_function::SettingScope;
        if let Some(definition) = find_option(name) {
            let scope = if definition.global && !self.session_options.contains(&definition.name) {
                SettingScope::Global
            } else {
                SettingScope::Local
            };
            return self.value(definition).ok().map(|value| (value, scope));
        }
        self.extension_value(name)
    }

    fn user_setting(&self, name: &str) -> Option<Value> {
        let definition = find_option(name)?;
        let value = self.assigned(&[definition.name])?;
        value.default_cast_as(&input_type(definition)).ok()
    }

    /// `DuckDBSettingsInit`: every option, each alias as a row of its own (with the
    /// option's value and description and no aliases), then the extensions' options.
    fn settings(&self) -> Vec<roastedduck_function::SettingInfo> {
        let mut rows = Vec::new();
        for definition in builtin_settings() {
            let value = self.value(definition).unwrap_or_else(|_| Value::varchar(""));
            let global = definition.global && !self.session_options.contains(&definition.name);
            let info = roastedduck_function::SettingInfo {
                name: definition.name.to_owned(),
                value,
                description: definition.description.to_owned(),
                input_type: definition.input_type.to_owned(),
                global,
                aliases: definition
                    .aliases
                    .iter()
                    .map(|alias| (*alias).to_owned())
                    .collect(),
                debug: definition.debug,
                deprecated: definition.deprecated,
            };
            for alias in definition.aliases {
                rows.push(roastedduck_function::SettingInfo {
                    name: (*alias).to_owned(),
                    aliases: Vec::new(),
                    ..info.clone()
                });
            }
            rows.push(info);
        }
        rows.extend(self.extension_values().into_iter().map(|(option, value, local)| {
            roastedduck_function::SettingInfo {
                name: option.name,
                value,
                description: option.description,
                input_type: option.input_type.to_string(),
                global: !local,
                aliases: Vec::new(),
                debug: option.debug,
                deprecated: option.deprecated,
            }
        }));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_are_found_by_every_name_in_any_case() {
        assert_eq!(OPTIONS_BY_NAME.len(), SETTINGS.len() + ALIASES.len());
        assert!(OPTIONS_BY_NAME.is_sorted_by(|left, right| left.0 < right.0));
        assert!(
            OPTIONS_BY_NAME
                .iter()
                .all(|(name, _)| !name.bytes().any(|byte| byte.is_ascii_uppercase()))
        );
        for (name, definition) in OPTIONS_BY_NAME.iter() {
            let found = find_option(name.to_uppercase()).expect("a known option");
            assert_eq!(found.name, definition.name);
        }
        assert_eq!(
            find_option("Memory_Limit").map(|option| option.name),
            Some("max_memory")
        );
        assert!(find_option("memory_limi").is_none());
        assert!(find_option("").is_none());
    }

    #[test]
    fn unknown_options_suggest_similar_names() {
        let mut settings = Settings::default();
        let error = settings.set("foo_bar", &Value::integer(1)).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Catalog Error: unrecognized configuration parameter \"foo_bar\"\n\nDid you mean: \"force_bitpacking_mode\""
        );
    }

    #[test]
    fn planner_options_are_applied() {
        let mut settings = Settings::default();
        settings.set("default_order", &Value::varchar("DESC")).unwrap();
        assert_eq!(settings.planner.default_order, OrderType::Descending);
        settings.set("null_order", &Value::varchar("postgres")).unwrap();
        assert_eq!(
            settings.planner.default_null_order,
            DefaultNullOrder::NullsLastOnAscFirstOnDesc
        );
        let error = settings
            .set("max_expression_depth", &Value::varchar("abc"))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Invalid Input Error: Failed to cast value: Could not convert string 'abc' to UINT64"
        );
        settings.reset("default_order").unwrap();
        assert_eq!(settings.planner.default_order, OrderType::Ascending);
    }
}
