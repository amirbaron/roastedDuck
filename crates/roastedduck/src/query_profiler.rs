//! The connection's query profiler (the connection side of DuckDB's `QueryProfiler`, and the
//! profiling options of `ClientConfig` with their `custom_settings.cpp` callbacks).
//!
//! When profiling is enabled, or the statement is `EXPLAIN ANALYZE`, a [`QueryProfile`]
//! follows the statement from its start to its end. Unless `EXPLAIN ANALYZE` returned it, it
//! is then written in the configured format, to the configured file or the terminal.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use roastedduck_buffer::BufferManager;
use roastedduck_common::profiling::{QueryMetrics, current_timestamp, metric};
use roastedduck_common::tree_renderer::{PlanPresenter, RendererKind, TreeRenderType};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_execution::{
    CardinalityEstimates, DelimJoins, PhysicalOperator, ProfileOptions, QueryProfiler as QueryProfile,
};
use roastedduck_function::client::HttpStats;
use roastedduck_function::file_system::verify_file_system_enabled;
use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
use roastedduck_serde::profile_result::{ProfileValue, TrackedMetrics};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

// ------------------------------------------------------------------------------------
// Configuration
// ------------------------------------------------------------------------------------

/// How profiles are printed: a format of the renderer registry (`profiler_print_format`).
pub(crate) use roastedduck_ast::ExplainFormat as ProfilerPrintFormat;

/// Which statements are profiled (DuckDB's `ProfilingCoverage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfilingCoverage {
    Select,
    All,
}

/// The profiling options of a connection (the profiler fields of DuckDB's
/// `ClientConfig`).
#[derive(Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "mirrors DuckDB's ClientConfig flags"
)]
pub(crate) struct ProfilerConfig {
    /// `enable_profiler`.
    pub enable_profiler: bool,
    /// `profiler_print_format`.
    pub print_format: ProfilerPrintFormat,
    /// `profiler_save_location`: the file profiles are written to, or empty for the
    /// terminal.
    pub save_location: String,
    /// `profiling_coverage`.
    pub coverage: ProfilingCoverage,
    /// `profiling_renderer_settings`: the renderer options by lowercase name.
    pub renderer_settings: BTreeMap<String, Value>,
    /// `tracked_metrics`: the patterns of the metrics the profiler collects.
    pub tracked_metrics: Vec<String>,
    /// `legacy_metrics_format`: JSON profiles in the 1.x layout.
    pub legacy_metrics_format: bool,
    /// Shows plans in the client's own formats, if it has any.
    pub presenter: Option<Arc<dyn PlanPresenter>>,
}

impl Default for ProfilerConfig {
    fn default() -> Self {
        Self {
            enable_profiler: false,
            print_format: ProfilerPrintFormat::QueryTree,
            save_location: String::new(),
            coverage: ProfilingCoverage::Select,
            renderer_settings: BTreeMap::new(),
            tracked_metrics: vec!["*".to_owned()],
            legacy_metrics_format: false,
            presenter: None,
        }
    }
}

/// `TextTreeRenderer::Configure`: checks the options the text renderer reads (the others
/// are left to the renderers they are meant for).
pub(crate) fn check_text_renderer_settings(settings: &BTreeMap<String, Value>) -> Result<()> {
    use roastedduck_function::cast::ValueCast;
    for (name, value) in settings {
        match name.as_str() {
            "max_extra_lines" => {
                value.default_cast_as(&LogicalType::UBIGINT)?;
            }
            "thousand_separator" | "decimal_separator" => {
                let separator = value.to_varchar()?;
                let invalid = if name == "thousand_separator" {
                    separator.len() > 1
                } else {
                    separator.len() != 1
                };
                if invalid {
                    return Err(Error::invalid_input(format!(
                        "Renderer setting \"{name}\" must be a single character, got \"{separator}\""
                    )));
                }
            }
            "expand_all" => {
                value.default_cast_as(&LogicalType::BOOLEAN)?;
            }
            "operator_casing" => {
                let casing = value.to_varchar()?.to_lowercase();
                if casing != "upper" && casing != "title" {
                    return Err(Error::invalid_input(format!(
                        "Renderer setting \"{name}\" must be either 'title' or 'upper', got \"{casing}\""
                    )));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// `FileSystem::ExtractExtension`: the text after the last `.` of the file name.
fn extract_extension(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((_, extension)) => extension,
        None => "",
    }
}

impl ProfilerConfig {
    /// `PRAGMA enable_profiling` (`PragmaEnableProfilingStatement`).
    pub fn enable(&mut self) {
        self.enable_profiler = true;
    }

    /// `PRAGMA disable_profiling` (`PragmaDisableProfiling`).
    pub fn disable(&mut self) {
        self.enable_profiler = false;
    }

    /// `EnableProfilingSetting::SetLocal`.
    pub fn set_enable_profiling(&mut self, value: &Value) -> Result<()> {
        let parameter = value.to_varchar()?.to_lowercase();
        // `CreateProfiler` validates the format before anything changes: an unknown
        // format leaves profiling as it was.
        let print_format = ProfilerPrintFormat::from_print_format(&parameter)?;
        print_format.check_presenter(self.presenter.is_some())?;
        self.enable_profiler = true;
        if parameter != "no_output" && !self.save_location.is_empty() {
            verify_file_system_enabled(self.save_location.as_bytes())?;
            let file_type = extract_extension(&self.save_location);
            if file_type != parameter && file_type != "txt" {
                return Err(Error::parser(format!(
                    "Profiler file type ({}) must either have the same file extension as the profiling output type \
                     ({parameter}), or be a '.txt' file. Set 'profiling_output' to a '{parameter}' file or run \"RESET \
                     profiling_output\" first.",
                    self.save_location
                )));
            }
        }
        self.print_format = print_format;
        Ok(())
    }

    /// `EnableProfilingSetting::ResetLocal`.
    pub fn reset_enable_profiling(&mut self) {
        let defaults = Self::default();
        self.print_format = defaults.print_format;
        self.enable_profiler = defaults.enable_profiler;
    }

    /// `EnableProfilingSetting::GetSetting`.
    pub fn enable_profiling_value(&self) -> Value {
        if !self.enable_profiler {
            return Value::null(LogicalType::VARCHAR);
        }
        Value::varchar(self.print_format.name().to_lowercase())
    }

    /// `ProfileOutputSetting::SetLocal`.
    pub fn set_save_location(&mut self, value: &Value) -> Result<()> {
        let parameter = value.to_varchar()?;
        if !parameter.is_empty() && self.print_format != ProfilerPrintFormat::NoOutput {
            verify_file_system_enabled(parameter.as_bytes())?;
            let file_type = extract_extension(&parameter);
            if file_type != "txt" && ProfilerPrintFormat::from_print_format(file_type).is_err() {
                return Err(Error::parser(format!("Invalid output file type: {file_type}")));
            }
            let printer_format = self.print_format.name().to_lowercase();
            if file_type != printer_format && file_type != "txt" {
                return Err(Error::parser(format!(
                    "Profiler file type ({parameter}) must either have the same file extension as the profiling \
                     output type ({printer_format}), or be a '.txt' file. Set \"enable_profiling = '{file_type}'\" \
                     first."
                )));
            }
        }
        self.save_location = parameter;
        Ok(())
    }

    /// `ProfileOutputSetting::ResetLocal`.
    pub fn reset_save_location(&mut self) {
        self.save_location.clear();
    }

    /// `ProfilingModeSetting::SetLocal`: deprecated in 2.0.1, every mode enables
    /// profiling (detailed information is always gathered). Returns the deprecation
    /// warning to log.
    pub fn set_mode(&mut self, value: &Value) -> Result<&'static str> {
        let parameter = value.to_varchar()?.to_lowercase();
        if !matches!(parameter.as_str(), "standard" | "detailed" | "all") {
            return Err(Error::parser(format!(
                "Unrecognized profiling mode \"{parameter}\", supported formats: [standard, detailed, all]"
            )));
        }
        self.enable_profiler = true;
        Ok("the profiling_mode setting is deprecated: detailed profiling information is always collected - use \
            \"PRAGMA enable_profiling\" to enable profiling instead")
    }

    /// `ProfilingModeSetting::ResetLocal`.
    pub fn reset_mode(&mut self) {
        self.enable_profiler = Self::default().enable_profiler;
    }

    /// `ProfilingModeSetting::GetSetting`.
    pub fn mode_value(&self) -> Value {
        if !self.enable_profiler {
            return Value::null(LogicalType::VARCHAR);
        }
        Value::varchar("standard")
    }

    /// `ProfilingRendererSettingsSetting::SetLocal`: a map of renderer options, checked
    /// by the renderer of the current format.
    pub fn set_renderer_settings(&mut self, value: &Value) -> Result<()> {
        if value.is_null() || value.logical_type().id() != LogicalTypeId::Map {
            return Err(Error::invalid_input(format!(
                "Invalid profiling_renderer_settings type \"{}\", expected a map of settings (e.g. \
                 {{'maximum_render_width': 300}})",
                value.logical_type()
            )));
        }
        let mut settings = BTreeMap::new();
        for entry in value.children().unwrap_or_default() {
            let pair = entry.children().unwrap_or_default();
            let (Some(key), Some(item)) = (pair.first(), pair.get(1)) else {
                continue;
            };
            if item.is_null() {
                return Err(Error::invalid_input(format!(
                    "profiling_renderer_settings: the value of \"{}\" cannot be NULL",
                    key.to_varchar()?
                )));
            }
            settings.insert(key.to_varchar()?.to_lowercase(), item.clone());
        }
        if self.renders_text() {
            check_text_renderer_settings(&settings)?;
        }
        self.renderer_settings = settings;
        Ok(())
    }

    /// The text renderer's options (`profiling_renderer_settings`).
    pub fn text_renderer(&self) -> roastedduck_common::tree_renderer::TextTreeRendererConfig {
        let mut config = roastedduck_common::tree_renderer::TextTreeRendererConfig::default();
        for (key, value) in &self.renderer_settings {
            roastedduck_function::configure_text_renderer(&mut config, key, value);
        }
        config.presenter.clone_from(&self.presenter);
        config
    }

    /// How the settings have profiles written.
    pub fn profile_options(&self) -> ProfileOptions {
        ProfileOptions {
            tracked: TrackedMetrics::new(&self.tracked_metrics),
            legacy_format: self.legacy_metrics_format,
            default_format: self.print_format,
            text: self.text_renderer(),
        }
    }

    /// Whether the current format is rendered by the text renderer.
    fn renders_text(&self) -> bool {
        matches!(
            roastedduck_planner::operator::renderer_kind(self.print_format),
            RendererKind::Text | RendererKind::Console
        )
    }

    /// `ProfilingRendererSettingsSetting::ResetLocal`.
    pub fn reset_renderer_settings(&mut self) {
        self.renderer_settings.clear();
    }

    /// `ProfilingRendererSettingsSetting::GetSetting`: the options sorted by name, their
    /// values as VARCHAR.
    pub fn renderer_settings_value(&self) -> Value {
        use roastedduck_function::cast::ValueCast;
        let entries = self
            .renderer_settings
            .iter()
            .map(|(name, value)| {
                let text = value
                    .default_cast_as(&LogicalType::VARCHAR)
                    .unwrap_or_else(|_| Value::null(LogicalType::VARCHAR));
                (Value::varchar(name), text)
            })
            .collect();
        Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, entries)
    }

    /// `TrackedMetricsSetting::SetLocal`.
    pub fn set_tracked_metrics(&mut self, value: &Value) -> Result<()> {
        if value.is_null() {
            return Err(Error::invalid_input("tracked_metrics setting cannot be NULL"));
        }
        if *value.logical_type() != LogicalType::list(LogicalType::VARCHAR) {
            return Err(Error::invalid_input(format!(
                "Invalid tracked_metrics type \"{}\", expected LIST(VARCHAR)",
                value.logical_type()
            )));
        }
        self.tracked_metrics = value
            .children()
            .unwrap_or_default()
            .iter()
            .map(Value::to_varchar)
            .collect::<Result<_>>()?;
        Ok(())
    }

    /// `TrackedMetricsSetting::ResetLocal`.
    pub fn reset_tracked_metrics(&mut self) {
        self.tracked_metrics = Self::default().tracked_metrics;
    }

    /// `TrackedMetricsSetting::GetSetting`.
    pub fn tracked_metrics_value(&self) -> Value {
        Value::list(
            LogicalType::VARCHAR,
            self.tracked_metrics.iter().map(Value::varchar).collect(),
        )
    }

    /// `ProfilingCoverageSetting::SetLocal`.
    pub fn set_coverage(&mut self, value: &Value) -> Result<()> {
        let text = value.to_varchar()?;
        self.coverage = if text.eq_ignore_ascii_case("SELECT") {
            ProfilingCoverage::Select
        } else if text.eq_ignore_ascii_case("ALL") {
            ProfilingCoverage::All
        } else {
            return Err(crate::settings::enum_value_error(
                &text,
                "ProfilingCoverage",
                &["SELECT", "ALL"],
            ));
        };
        Ok(())
    }

    /// `ProfilingCoverageSetting::ResetLocal`.
    pub fn reset_coverage(&mut self) {
        self.coverage = ProfilingCoverage::Select;
    }

    /// `ProfilingCoverageSetting::GetSetting`.
    pub fn coverage_value(&self) -> Value {
        Value::varchar(match self.coverage {
            ProfilingCoverage::Select => "SELECT",
            ProfilingCoverage::All => "ALL",
        })
    }
}

// ------------------------------------------------------------------------------------
// The query profiler
// ------------------------------------------------------------------------------------

/// The time the parser took for a statement, and when it started and ended.
#[derive(Clone, Copy, Debug)]
struct ParserTime {
    elapsed: Duration,
    bounds: (i64, i64),
}

/// The profiler of a connection (DuckDB's `QueryProfiler`): starts and ends the
/// [profiles](QueryProfile) of its queries and writes them.
#[derive(Debug, Default)]
pub(crate) struct QueryProfiler {
    /// Whether the current query reset the live metrics.
    query_started: bool,
    /// Whether a query is being profiled.
    running: bool,
    /// Whether the statement is `EXPLAIN ANALYZE`, which profiles it regardless of the
    /// settings and renders the profile itself.
    is_explain_analyze: bool,
    /// The metrics of the current query, or of the latest one. Other connections can read the
    /// live ones at any time.
    metrics: Arc<QueryMetrics>,
    /// The profile of the current query, or of the latest profiled one.
    profile: Option<Arc<QueryProfile>>,
    /// Whether `profile` is of the latest query.
    profile_is_latest: bool,
    /// The parser's time for the statement about to run.
    parser_time: Option<ParserTime>,
    /// The typed profile exposed to C clients, cached until the next query.
    result: OnceLock<Arc<crate::ProfileResult>>,
}

impl QueryProfiler {
    /// The metrics the threads working on the connection's queries record into.
    pub const fn metrics(&self) -> &Arc<QueryMetrics> {
        &self.metrics
    }

    /// `QueryProfiler::IsEnabled`.
    const fn is_enabled(&self, config: &ProfilerConfig) -> bool {
        self.is_explain_analyze || config.enable_profiler
    }

    /// The latest profile in the typed form clients read, if its query was profiled.
    pub fn result(&self, config: &ProfilerConfig) -> Option<Arc<crate::ProfileResult>> {
        let profile = self
            .profile
            .as_ref()
            .filter(|profile| config.enable_profiler && !self.running && profile.has_plan())?;
        Some(Arc::clone(self.result.get_or_init(|| {
            Arc::new(profile.result_tree(&config.profile_options()))
        })))
    }

    /// `QueryProfiler::Reset`: no profile, as after a statement that failed to prepare.
    pub fn reset(&mut self) {
        self.discard();
        self.query_started = false;
        self.is_explain_analyze = false;
    }

    fn discard(&mut self) {
        if let Some(profile) = self.profile.take() {
            // Threads that still hold the profile no longer record into it.
            profile.finalize(ByteString::new());
        }
        self.result.take();
        self.running = false;
    }

    /// The parser returned the next statement; it started at the given times
    /// (`StatementIterator::Peek`).
    pub fn statement_parsed(&mut self, (instant, timestamp): (Instant, i64)) {
        self.parser_time = Some(ParserTime {
            elapsed: instant.elapsed(),
            bounds: (timestamp, current_timestamp()),
        });
    }

    /// `QueryProfiler::StartQuery`, then `AddParserTime`.
    pub fn start_query(
        &mut self,
        config: &ProfilerConfig,
        query: &[u8],
        is_explain_analyze: bool,
        buffer_manager: &BufferManager,
    ) {
        if !self.query_started {
            self.query_started = true;
            self.metrics.reset_live();
        }
        self.is_explain_analyze |= is_explain_analyze;
        if self.running {
            return;
        }
        self.profile_is_latest = self.is_enabled(config);
        if !self.profile_is_latest {
            return;
        }
        self.discard();
        let profile = QueryProfile::start(query, config.profile_options(), Arc::clone(&self.metrics))
            .with_memory(buffer_manager.clone());
        self.profile = Some(Arc::new(profile));
        self.running = true;
        if let Some(time) = self.parser_time.take() {
            self.metrics
                .add_timing(metric::PARSER_TOTAL_TIME, time.elapsed, time.bounds);
        }
    }

    /// The profile of the plan about to run (`QueryProfiler::Initialize`), which its threads
    /// record into; `None` if it is not profiled.
    pub fn initialize(
        &mut self,
        config: &ProfilerConfig,
        root: &dyn PhysicalOperator,
        estimates: &CardinalityEstimates,
        delim_joins: &DelimJoins,
    ) -> Option<Arc<QueryProfile>> {
        let profile = Arc::clone(self.profile.as_ref().filter(|_| self.running)?);
        let all_statements = config.coverage == ProfilingCoverage::All;
        if !profile.initialize(root, estimates, delim_joins, all_statements) {
            self.stop();
            // `EXPLAIN ANALYZE` renders the profile, which has no plan to show.
            return self.is_explain_analyze.then_some(profile);
        }
        Some(profile)
    }

    /// [`Self::initialize`] for a statement the connection runs itself: the result collector
    /// over the statement's operator, of type `operator_type`.
    pub fn initialize_statement(&mut self, config: &ProfilerConfig, operator_type: &str) {
        let Some(profile) = self.profile.as_ref().filter(|_| self.running) else {
            return;
        };
        if config.coverage == ProfilingCoverage::All {
            profile.initialize_statement(operator_type);
        } else {
            self.stop();
        }
    }

    /// Stops profiling a query that does not require it.
    fn stop(&mut self) {
        self.running = false;
        self.metrics.set_profiled(false);
    }

    /// `QueryProfiler::EndQuery`: finalizes the profile, logs its metrics and writes it
    /// (`EXPLAIN ANALYZE` renders its own).
    pub fn end_query(
        &mut self,
        config: &ProfilerConfig,
        logger: &dyn ClientLogger,
        http_stats: HttpStats,
    ) -> Result<()> {
        self.query_started = false;
        let is_explain_analyze = std::mem::take(&mut self.is_explain_analyze);
        if !std::mem::take(&mut self.running) {
            return Ok(());
        }
        let profile = match &self.profile {
            Some(profile) if is_explain_analyze || config.enable_profiler => profile,
            // The query turned profiling off.
            _ => {
                self.discard();
                return Ok(());
            }
        };
        profile.finalize(http_stats.render());
        log_metrics(profile, config, logger);
        if is_explain_analyze || config.print_format == ProfilerPrintFormat::NoOutput {
            return Ok(());
        }
        // A query that failed before it was planned has nothing to print, but its profile
        // still replaces the saved one.
        if !config.save_location.is_empty() {
            let text = profile.to_string(ProfilerPrintFormat::Default, &config.profile_options())?;
            write_to_file(&config.save_location, &text)?;
        } else if profile.has_plan() {
            if config.print_format == ProfilerPrintFormat::QueryTree
                && let Some(presenter) = &config.presenter
            {
                let mut tree = profile.query_tree(&config.text_renderer());
                tree.spans.push(("\n\n".into(), TreeRenderType::Layout));
                presenter.print_profile(&tree);
                return Ok(());
            }
            let mut text = profile.to_string(ProfilerPrintFormat::Default, &config.profile_options())?;
            text.push_bytes(b"\n\n");
            // `Printer::Print` writes to the terminal's error stream.
            std::io::stderr()
                .write_all(&text)
                .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
        }
        Ok(())
    }

    /// The latest profile in the given format (`QueryProfiler::ToString`).
    pub fn information(&self, config: &ProfilerConfig, format: ProfilerPrintFormat) -> Result<ByteString> {
        format.check_presenter(config.presenter.is_some())?;
        if !self.is_enabled(config) {
            return Ok(disabled_text(format).into());
        }
        let options = config.profile_options();
        match &self.profile {
            Some(profile) => profile.to_string(format, &options),
            None => {
                // No query was profiled yet.
                let empty = QueryProfile::start(b"", ProfileOptions::default(), Arc::default());
                empty.to_string(format, &options)
            }
        }
    }
}

impl QueryProfiler {
    /// The latest profile that has a plan, whether or not profiling is on now.
    pub fn last_profile(&self) -> Option<&QueryProfile> {
        self.profile
            .as_deref()
            .filter(|profile| !self.running && profile.has_plan())
    }

    /// Whether the latest query was profiled.
    pub const fn profiled_latest(&self) -> bool {
        self.profile_is_latest
    }
}

/// `RenderProfilerDisabled` of the format's renderer.
fn disabled_text(format: ProfilerPrintFormat) -> &'static str {
    match format {
        ProfilerPrintFormat::NoOutput => "",
        ProfilerPrintFormat::Web => {
            "Query profiling is disabled. Use 'PRAGMA enable_profiling;' to enable profiling."
        }
        ProfilerPrintFormat::Json => {
            r#"{
    "result": "disabled"
}"#
        }
        ProfilerPrintFormat::Html => {
            r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="UTF-8"><title>DuckDB Query Profile</title></head>
<body style="font-family: sans-serif; padding: 2rem; color: #1c2127;">
  Query profiling is disabled. Use <code>PRAGMA enable_profiling;</code> to enable profiling.
</body></html>"#
        }
        ProfilerPrintFormat::Graphviz => {
            r#"
				digraph G {
				    node [shape=box, style=rounded, fontname="Courier New", fontsize=10];
				    node_0_0 [label="Query profiling is disabled. Use 'PRAGMA enable_profiling;' to enable profiling!"];
				}
			"#
        }
        ProfilerPrintFormat::Mermaid => {
            "flowchart TD\n    node_0_0[\"`**DISABLED**\nQuery profiling is disabled.\nUse 'PRAGMA enable_profiling;' to enable profiling!`\"]\n"
        }
        _ => "Query profiling is disabled. Use 'PRAGMA enable_profiling;' to enable profiling!",
    }
}

/// `QueryProfiler::ToLog`: the tracked metrics as `Metrics` log entries.
fn log_metrics(profile: &QueryProfile, config: &ProfilerConfig, logger: &dyn ClientLogger) {
    if !logger.should_log(LogScope::Connection, "Metrics", LogLevel::Info) {
        return;
    }
    let time = |micros: Option<i64>| {
        micros.map_or_else(
            || Value::null(LogicalType::SQLNULL),
            |micros| Value::timestamp(roastedduck_types::Timestamp(micros)),
        )
    };
    for (name, value, bounds) in profile.metrics(&TrackedMetrics::new(&config.tracked_metrics)) {
        let value = match value {
            ProfileValue::UInt(value) => Value::ubigint(value),
            ProfileValue::Double(value) => Value::double(value),
            ProfileValue::Text(text) => Value::try_varchar(&text).unwrap_or_else(|_| Value::null(LogicalType::VARCHAR)),
            // Only operators have a map of values.
            ProfileValue::Map(_) => continue,
        };
        let entry = Value::struct_value(vec![
            ("metric".into(), Value::varchar(name)),
            ("value".into(), Value::varchar(value.to_varchar().unwrap_or_default())),
            ("start_time".into(), time(bounds.map(|(start, _)| start))),
            ("end_time".into(), time(bounds.map(|(_, end)| end))),
        ]);
        if let Ok(message) = entry.to_varchar() {
            let _ = logger.write_log(LogScope::Connection, "Metrics", LogLevel::Info, &message);
        }
    }
}

/// `QueryProfiler::WriteToFile`: the file is created anew through the client's file system.
fn write_to_file(path: &str, tree: &[u8]) -> Result<()> {
    use roastedduck_function::logging::FileSystemLogger;
    use roastedduck_function::registered_files::{ExistingFile, Output, callback_error};
    let mut file = Output::open(path.as_bytes(), ExistingFile::Truncate)?;
    // A registered file system logs its own files.
    let logger = match &file {
        Output::Local(_) => FileSystemLogger::open(path),
        Output::Registered(_) => None,
    };
    file.write_all(tree)
        .and_then(|()| file.close())
        .map_err(|error| {
            callback_error(&error).unwrap_or_else(|| {
                Error::new(
                    ErrorKind::Io,
                    format!(
                        "Could not write file \"{path}\": {}",
                        roastedduck_common::os_error_text(&error)
                    ),
                )
            })
        })?;
    if let Some(logger) = logger {
        logger.write(tree.len() as u64, 0);
        logger.close();
    }
    Ok(())
}

// ------------------------------------------------------------------------------------
// enable_profiling / disable_profiling
// ------------------------------------------------------------------------------------

impl ProfilerConfig {
    /// `EnableProfiling`: enables profiling with the options of an
    /// `enable_profiling(...)` call.
    pub fn apply_enable_profiling(&mut self, options: &ProfilingOptions<'_>) -> Result<()> {
        self.enable_profiler = true;
        if let (Some(format), Some(save_location)) = (options.format, options.save_location) {
            let file_type = extract_extension(save_location);
            if file_type != "txt" && file_type != format {
                return Err(Error::invalid_input(
                    "EnableProfiling: the save_location must be a .txt file or match the specified format.",
                ));
            }
            self.reset_enable_profiling();
            self.reset_save_location();
        }
        if let Some(format) = options.format {
            self.set_enable_profiling(&Value::varchar(format))?;
        }
        if let Some(coverage) = options.coverage {
            self.set_coverage(&Value::varchar(coverage))?;
        }
        if let Some(save_location) = options.save_location {
            self.set_save_location(&Value::varchar(save_location))?;
        }
        if let Some(mode) = options.mode {
            self.set_mode(&Value::varchar(mode))?;
        }
        // A single pattern is a one-element list of patterns.
        if let Some(metrics) = options.metrics.filter(|metrics| !metrics.is_null()) {
            if metrics.logical_type().id() == LogicalTypeId::Varchar {
                self.set_tracked_metrics(&Value::list(LogicalType::VARCHAR, vec![metrics.clone()]))?;
            } else {
                self.set_tracked_metrics(metrics)?;
            }
        }
        Ok(())
    }

    /// `DisableProfiling`.
    pub fn apply_disable_profiling(&mut self) {
        self.enable_profiler = false;
    }
}

/// The options of an `enable_profiling(...)` call (`EnableProfilingBindData`).
#[derive(Debug, Default)]
pub(crate) struct ProfilingOptions<'a> {
    pub format: Option<&'a str>,
    pub coverage: Option<&'a str>,
    pub save_location: Option<&'a str>,
    pub mode: Option<&'a str>,
    pub metrics: Option<&'a Value>,
}

/// The bind data of `enable_profiling` / `disable_profiling`: the change to hand to the
/// connection.
#[derive(Debug)]
struct ProfilingCallData {
    client: Arc<roastedduck_function::FunctionClient>,
    request: roastedduck_function::ClientRequest,
}

impl roastedduck_function::FunctionData for ProfilingCallData {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The binding connection's function state.
fn function_client(
    input: &roastedduck_function::TableFunctionBindInput<'_>,
) -> Result<Arc<roastedduck_function::FunctionClient>> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref::<roastedduck_planner::ClientContext>())
        .map(|context| Arc::clone(&context.function_client))
        .ok_or_else(|| Error::internal("profiling function without a client context"))
}

/// `BindEnableProfiling`.
fn bind_enable_profiling(
    input: &roastedduck_function::TableFunctionBindInput<'_>,
) -> Result<roastedduck_function::TableFunctionBindOutput> {
    let (mut format, mut coverage, mut save_location, mut mode) = (None, None, None, None);
    for (name, value) in input.named_parameters {
        match name.to_ascii_lowercase().as_bytes() {
            b"format" => format = Some(value.to_varchar()?.to_lowercase()),
            b"coverage" => coverage = Some(value.to_varchar()?.to_lowercase()),
            b"save_location" => save_location = Some(value.to_varchar()?),
            b"mode" => mode = Some(value.to_varchar()?.to_lowercase()),
            _ => {}
        }
    }
    Ok(roastedduck_function::TableFunctionBindOutput {
        return_types: vec![LogicalType::BOOLEAN],
        names: vec!["Success".to_owned().into()],
        bind_data: Some(Arc::new(ProfilingCallData {
            client: function_client(input)?,
            request: roastedduck_function::ClientRequest::EnableProfiling {
                format,
                coverage,
                save_location,
                mode,
                metrics: input.inputs.first().cloned(),
            },
        })),
    })
}

/// Runs a profiling call: hands its change to the connection, returning no rows.
fn run_profiling_call(
    bind_data: Option<&dyn roastedduck_function::FunctionData>,
    _: &[u64],
    state: &mut roastedduck_function::TableScanState,
    chunk: &mut roastedduck_types::DataChunk,
) -> Result<bool> {
    let data = bind_data
        .and_then(|data| data.as_any().downcast_ref::<ProfilingCallData>())
        .ok_or_else(|| Error::internal("profiling function without bind data"))?;
    *chunk = roastedduck_types::DataChunk::with_types(&[LogicalType::BOOLEAN], 0);
    if state.position == 0 {
        state.position = 1;
        data.client.push_client_request(data.request.clone());
    }
    Ok(false)
}

/// `enable_profiling` and `disable_profiling` (`EnableProfilingFun::RegisterFunction`).
pub(crate) fn profiling_functions() -> Vec<roastedduck_function::TableFunctionSet> {
    use roastedduck_function::{TableFunction, TableFunctionSet};
    let mut enable_set = TableFunctionSet::new("enable_profiling");
    // The metrics are one pattern or a list of names.
    let overloads = [
        (LogicalType::VARCHAR, vec![Value::null(LogicalType::VARCHAR)]),
        (LogicalType::list(LogicalType::VARCHAR), Vec::new()),
    ];
    for (metrics, trailing_defaults) in overloads {
        let mut enable = TableFunction::new("enable_profiling", vec![metrics])
            .with_bind(bind_enable_profiling)
            .with_scan(run_profiling_call);
        enable.trailing_defaults = trailing_defaults;
        enable.named_parameters = ["format", "coverage", "save_location", "mode"]
            .map(|name| (name.to_owned(), LogicalType::VARCHAR))
            .to_vec();
        enable_set.add(enable);
    }
    let disable = TableFunction::new("disable_profiling", Vec::new())
        .with_bind(|input| {
            Ok(roastedduck_function::TableFunctionBindOutput {
                return_types: vec![LogicalType::BOOLEAN],
                names: vec!["Success".to_owned().into()],
                bind_data: Some(Arc::new(ProfilingCallData {
                    client: function_client(input)?,
                    request: roastedduck_function::ClientRequest::DisableProfiling,
                })),
            })
        })
        .with_scan(run_profiling_call);
    let mut disable_set = TableFunctionSet::new("disable_profiling");
    disable_set.add(disable);
    vec![enable_set, disable_set]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enable_profiling_metrics_become_tracked_metrics() {
        let mut config = ProfilerConfig::default();
        let pattern = Value::varchar("query.*");
        config
            .apply_enable_profiling(&ProfilingOptions {
                metrics: Some(&pattern),
                ..ProfilingOptions::default()
            })
            .unwrap();
        assert!(config.enable_profiler);
        assert_eq!(config.tracked_metrics, vec!["query.*".to_owned()]);
        let names = Value::list(
            LogicalType::VARCHAR,
            vec![Value::varchar("query.sql"), Value::varchar("operator.extra_info")],
        );
        config
            .apply_enable_profiling(&ProfilingOptions {
                metrics: Some(&names),
                ..ProfilingOptions::default()
            })
            .unwrap();
        assert_eq!(config.tracked_metrics, vec!["query.sql".to_owned(), "operator.extra_info".to_owned()]);
        // A NULL pattern leaves the tracked metrics alone.
        let null = Value::null(LogicalType::VARCHAR);
        config
            .apply_enable_profiling(&ProfilingOptions {
                metrics: Some(&null),
                ..ProfilingOptions::default()
            })
            .unwrap();
        assert_eq!(config.tracked_metrics.len(), 2);
        config.reset_tracked_metrics();
        assert_eq!(config.tracked_metrics, vec!["*".to_owned()]);
    }

    #[test]
    fn save_location_extensions() {
        assert_eq!(extract_extension("dir.x/file.json"), "json");
        assert_eq!(extract_extension("dir.x/file"), "");
    }
}
