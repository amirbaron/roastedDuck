//! The connection's query profiler (DuckDB's `QueryProfiler`, `ProfilingInfo`,
//! `ProfilingNode` and `ProfilingUtils`, and the profiling options of `ClientConfig`
//! with their `custom_settings.cpp` callbacks).
//!
//! When profiling is enabled, every statement's profile is built from the physical plan
//! that ran: a node per operator with the metrics the settings enable, the query root
//! carrying the query-wide ones (latency, planner and optimizer timings, storage
//! latencies, bytes read and written, ...). The profile is written after the statement
//! in the configured format, to the configured file or the terminal.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Instant;

use roastedduck_common::profiling::{MetricGroup, MetricType, QueryMetrics};
use roastedduck_common::tree_renderer::{
    RenderParams, RenderSource, RenderTree, RenderTreeNode, RendererKind,
};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_execution::{PhysicalOperator, PhysicalRef, operator_key};
use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
use roastedduck_optimizer::OptimizerType;
use roastedduck_serde::json::{JsonValue, parse_json};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

// ------------------------------------------------------------------------------------
// Configuration
// ------------------------------------------------------------------------------------

/// How profiles are printed (DuckDB's `ProfilerPrintFormat`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfilerPrintFormat {
    QueryTree,
    Json,
    QueryTreeOptimizer,
    NoOutput,
    Html,
    Graphviz,
    Mermaid,
}

impl ProfilerPrintFormat {
    /// Every format with its name (`EnumUtil::ToString`).
    const ALL: [(Self, &'static str); 7] = [
        (Self::QueryTree, "QUERY_TREE"),
        (Self::Json, "JSON"),
        (Self::QueryTreeOptimizer, "QUERY_TREE_OPTIMIZER"),
        (Self::NoOutput, "NO_OUTPUT"),
        (Self::Html, "HTML"),
        (Self::Graphviz, "GRAPHVIZ"),
        (Self::Mermaid, "MERMAID"),
    ];

    fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(format, _)| *format == self)
            .map_or("QUERY_TREE", |(_, name)| name)
    }

    /// `EnumUtil::FromString<ProfilerPrintFormat>` (case-insensitive).
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, candidate)| candidate.eq_ignore_ascii_case(name))
            .map(|(format, _)| *format)
    }
}

/// Which statements are profiled (DuckDB's `ProfilingCoverage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProfilingCoverage {
    Select,
    All,
}

/// The type the metrics were last given in (DuckDB's `profiler_settings_type`), which
/// `custom_profiling_settings` reads back as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MetricsInputType {
    Json,
    List,
    Struct,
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
    /// `profiler_settings`: the enabled metrics.
    pub metrics: BTreeSet<MetricType>,
    metrics_type: MetricsInputType,
    /// `emit_profiler_output`.
    pub emit_output: bool,
    /// `profiling_coverage`.
    pub coverage: ProfilingCoverage,
    /// `profiling_renderer_settings`: the renderer options by lowercase name.
    pub renderer_settings: BTreeMap<String, Value>,
    /// `tracked_metrics`: the patterns of the metrics the profiler collects.
    pub tracked_metrics: Vec<String>,
    /// `legacy_metrics_format`: JSON profiles in the 1.x layout.
    pub legacy_metrics_format: bool,
}

impl Default for ProfilerConfig {
    fn default() -> Self {
        Self {
            enable_profiler: false,
            print_format: ProfilerPrintFormat::QueryTree,
            save_location: String::new(),
            metrics: MetricType::ALL.iter().copied().collect(),
            metrics_type: MetricsInputType::Json,
            emit_output: true,
            coverage: ProfilingCoverage::Select,
            renderer_settings: BTreeMap::new(),
            tracked_metrics: vec!["*".to_owned()],
            legacy_metrics_format: false,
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

/// The names of the profiler print formats (`PRINT_FORMATS`), in registry order.
const PRINT_FORMAT_NAMES: [&str; 11] = [
    "default",
    "text",
    "query_tree",
    "query_tree_optimizer",
    "no_output",
    "json",
    "html",
    "graphviz",
    "yaml",
    "mermaid",
    "compact",
];

/// `LookupProfilerPrintFormat`'s error for an unknown format name.
pub(crate) fn invalid_format_error(name: &str) -> Error {
    Error::invalid_input(format!(
        "\"{name}\" is not a valid FORMAT argument, valid options are: {}",
        PRINT_FORMAT_NAMES.join(", ")
    ))
}

/// `FileSystem::ExtractExtension`: the text after the last `.` of the file name.
fn extract_extension(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match name.rsplit_once('.') {
        Some((_, extension)) => extension,
        None => "",
    }
}

/// Whether the pass of optimizer metric `metric` is not disabled (`IsEnabledOptimizer`).
fn is_enabled_optimizer(metric: MetricType, disabled: &BTreeSet<OptimizerType>) -> bool {
    metric
        .optimizer_name()
        .and_then(|name| OptimizerType::from_name(&name).ok())
        .is_some_and(|optimizer| !disabled.contains(&optimizer))
}

impl ProfilerConfig {
    /// `PRAGMA enable_profiling` (`PragmaEnableProfilingStatement`).
    pub fn enable(&mut self) {
        self.enable_profiler = true;
        self.emit_output = true;
    }

    /// `PRAGMA disable_profiling` (`PragmaDisableProfiling`).
    pub fn disable(&mut self) {
        self.enable_profiler = false;
    }

    /// `EnableProfilingSetting::SetLocal`.
    pub fn set_enable_profiling(&mut self, value: &Value) -> Result<()> {
        let parameter = value.to_varchar()?.to_lowercase();
        self.enable_profiler = true;
        self.emit_output = true;
        if parameter != "no_output" && !self.save_location.is_empty() {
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
        // `LookupProfilerPrintFormat`: the formats of the renderer registry.
        self.print_format = match parameter.as_str() {
            "json" => ProfilerPrintFormat::Json,
            "default" | "text" | "query_tree" => ProfilerPrintFormat::QueryTree,
            "query_tree_optimizer" => ProfilerPrintFormat::QueryTreeOptimizer,
            "no_output" => {
                self.emit_output = false;
                ProfilerPrintFormat::NoOutput
            }
            "html" => ProfilerPrintFormat::Html,
            "graphviz" => ProfilerPrintFormat::Graphviz,
            "mermaid" => ProfilerPrintFormat::Mermaid,
            _ => return Err(invalid_format_error(&parameter)),
        };
        Ok(())
    }

    /// `EnableProfilingSetting::ResetLocal`.
    pub fn reset_enable_profiling(&mut self) {
        let defaults = Self::default();
        self.print_format = defaults.print_format;
        self.enable_profiler = defaults.enable_profiler;
        self.emit_output = defaults.emit_output;
        self.metrics = defaults.metrics;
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
            let file_type = extract_extension(&parameter);
            if file_type != "txt" && ProfilerPrintFormat::from_name(file_type).is_none() {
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
        config
    }

    /// Whether the current format is rendered by the text renderer.
    fn renders_text(&self) -> bool {
        matches!(
            self.print_format,
            ProfilerPrintFormat::QueryTree | ProfilerPrintFormat::QueryTreeOptimizer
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

    /// `CustomProfilingSettingsSetting::SetLocal`: the metrics come as a JSON object
    /// (entries with the value `"true"`), a list of names or a struct of booleans; names
    /// may be metrics or metric groups. Metrics of disabled optimizers are left out.
    pub fn set_custom_settings(&mut self, value: &Value, disabled: &BTreeSet<OptimizerType>) -> Result<()> {
        let ty = value.logical_type();
        let (names, input_type) = if ty.id() == LogicalTypeId::List
            && ty
                .child_type()
                .is_some_and(|child| child.id() == LogicalTypeId::Varchar)
        {
            let names = value
                .children()
                .unwrap_or_default()
                .iter()
                .map(Value::to_varchar_bytes)
                .collect::<Result<Vec<_>>>()?;
            (names, MetricsInputType::List)
        } else if ty.id() == LogicalTypeId::Struct {
            let fields = ty.struct_children().unwrap_or_default();
            let mut names = Vec::new();
            for ((name, _), child) in fields.iter().zip(value.children().unwrap_or_default()) {
                let enabled = if child.logical_type().id() == LogicalTypeId::Boolean {
                    child.as_bool() == Some(true)
                } else {
                    !child.is_null() && child.to_varchar()?.eq_ignore_ascii_case("true")
                };
                if enabled {
                    names.push(name.clone());
                }
            }
            (names, MetricsInputType::Struct)
        } else if ty.id() == LogicalTypeId::Varchar {
            (
                parse_metrics_json(&value.to_varchar()?)?
                    .into_iter()
                    .map(ByteString::from)
                    .collect(),
                MetricsInputType::Json,
            )
        } else {
            return Err(Error::parser(format!(
                "Invalid custom profiler settings type \"{ty}\", expected LIST(VARCHAR) or JSON"
            )));
        };
        let mut metrics = BTreeSet::new();
        let mut invalid = Vec::new();
        let mut insert_if_enabled = |metric: MetricType| {
            if !metric.is_optimizer() || is_enabled_optimizer(metric, disabled) {
                metrics.insert(metric);
            }
        };
        for name in names {
            let upper = name.as_bytes().to_ascii_uppercase();
            if let Some(metric) = MetricType::ALL
                .iter()
                .copied()
                .find(|metric| metric.name().as_bytes() == upper)
            {
                insert_if_enabled(metric);
            } else if let Some(group) = [
                ("ALL", MetricGroup::All),
                ("CORE", MetricGroup::Core),
                ("DEFAULT", MetricGroup::Default),
                ("EXECUTION", MetricGroup::Execution),
                ("FILE", MetricGroup::File),
                ("OPERATOR", MetricGroup::Operator),
                ("OPTIMIZER", MetricGroup::Optimizer),
                ("PHASE_TIMING", MetricGroup::PhaseTiming),
            ]
            .into_iter()
            .find_map(|(label, group)| (label.as_bytes() == upper).then_some(group))
            {
                for metric in group.metrics() {
                    insert_if_enabled(metric);
                }
            } else {
                invalid.push(name);
            }
        }
        if !invalid.is_empty() {
            return Err(Error::new_bytes(
                ErrorKind::Io,
                roastedduck_common::byte_format!(
                    "Invalid custom profiler settings: \"{}\"",
                    ByteString::join(&invalid, b", ")
                ),
            ));
        }
        // `AddOptimizerMetrics`.
        if metrics.contains(&MetricType::AllOptimizers) {
            for metric in MetricGroup::Optimizer.metrics() {
                if is_enabled_optimizer(metric, disabled) {
                    metrics.insert(metric);
                }
            }
        }
        self.metrics_type = input_type;
        self.enable_profiler = true;
        self.metrics = metrics;
        Ok(())
    }
}

/// The names of the entries of a JSON object whose value is `"true"`
/// (`StringUtil::ParseJSONMap(...)->Flatten()` in `ExtractFromJSON`).
fn parse_metrics_json(text: &str) -> Result<Vec<String>> {
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let parse_error = || {
        Error::new(
            ErrorKind::Io,
            format!(
                "Could not parse the custom profiler settings file due to incorrect JSON: \"{text}\".  Make sure all \
                 the keys and values start with a quote. (error: Failed to parse JSON string: {text})"
            ),
        )
    };
    let Ok(JsonValue::Object(entries)) = parse_json(text) else {
        return Err(parse_error());
    };
    let mut names: Vec<String> = Vec::new();
    for (name, value) in entries {
        let flattened = match value {
            JsonValue::Str(text) => text,
            JsonValue::Bool(true) => "true".to_owned(),
            _ => continue,
        };
        // A repeated key keeps its last value (`ComplexJSON::AddObjectEntry`).
        names.retain(|existing| *existing != name);
        if flattened.eq_ignore_ascii_case("true") {
            names.push(name);
        }
    }
    Ok(names)
}

// ------------------------------------------------------------------------------------
// The profiling tree
// ------------------------------------------------------------------------------------

/// A metric's value (DuckDB keeps them as `Value`s).
#[derive(Clone, Debug, PartialEq)]
enum MetricValue {
    Double(f64),
    UBigint(u64),
    Text(String),
    /// `EXTRA_INFO`: key-value lines.
    Map(Vec<(String, String)>),
}

impl MetricValue {
    fn as_f64(&self) -> f64 {
        match self {
            Self::Double(value) => *value,
            Self::UBigint(value) => *value as f64,
            _ => 0.0,
        }
    }

    fn as_u64(&self) -> u64 {
        match self {
            Self::UBigint(value) => *value,
            Self::Double(value) => *value as u64,
            _ => 0,
        }
    }

    /// `Value::ToString` of the metric.
    fn to_value(&self) -> Value {
        match self {
            Self::Double(value) => Value::double(*value),
            Self::UBigint(value) => Value::ubigint(*value),
            Self::Text(text) => Value::varchar(text),
            Self::Map(entries) => Value::map(
                LogicalType::VARCHAR,
                LogicalType::VARCHAR,
                entries
                    .iter()
                    .map(|(key, value)| (Value::varchar(key), Value::varchar(value)))
                    .collect(),
            ),
        }
    }
}

/// Whether a metric holds seconds (the `DOUBLE` metrics of `ProfilingUtils`).
fn is_timing(metric: MetricType) -> bool {
    use MetricType as M;
    metric.is_optimizer()
        || metric.is_phase_timing()
        || matches!(
            metric,
            M::AttachLoadStorageLatency
                | M::AttachReplayWalLatency
                | M::BlockedThreadTime
                | M::CheckpointLatency
                | M::CommitLocalStorageLatency
                | M::CpuTime
                | M::CumulativeVacuumTime
                | M::Latency
                | M::OperatorTiming
                | M::WaitingToAttachLatency
                | M::WriteToWalLatency
        )
}

/// `ProfilingUtils::SetMetricToDefault`.
fn default_metric(metric: MetricType) -> MetricValue {
    use MetricType as M;
    match metric {
        M::ExtraInfo => MetricValue::Map(Vec::new()),
        M::OperatorName | M::QueryName => MetricValue::Text(String::new()),
        M::OperatorType => MetricValue::Text("INVALID".to_owned()),
        _ if is_timing(metric) => MetricValue::Double(0.0),
        _ => MetricValue::UBigint(0),
    }
}

/// The metrics of one node (DuckDB's `ProfilingInfo`).
#[derive(Clone, Debug, Default)]
struct ProfilingInfo {
    /// The metrics the node shows.
    settings: BTreeSet<MetricType>,
    /// The metrics collected, which include those the shown ones are computed from.
    expanded_settings: BTreeSet<MetricType>,
    metrics: BTreeMap<MetricType, MetricValue>,
}

impl ProfilingInfo {
    /// `ProfilingInfo(settings, depth)`: operators show the operator metrics, the root
    /// the query-wide ones.
    fn new(settings: &BTreeSet<MetricType>, depth: usize) -> Self {
        let mut settings = settings.clone();
        if depth > 0 {
            settings.insert(MetricType::OperatorName);
            settings.insert(MetricType::OperatorType);
        }
        let mut expanded_settings = BTreeSet::new();
        for &metric in &settings {
            Self::expand(&mut expanded_settings, metric);
        }
        if depth == 0 {
            settings.retain(|metric| !metric.is_operator());
        } else {
            settings.retain(|metric| !metric.is_root_scope());
        }
        let metrics = expanded_settings
            .iter()
            .map(|&metric| (metric, default_metric(metric)))
            .collect();
        Self {
            settings,
            expanded_settings,
            metrics,
        }
    }

    /// `ProfilingInfo::Expand`: a metric and those it is computed from.
    fn expand(settings: &mut BTreeSet<MetricType>, metric: MetricType) {
        use MetricType as M;
        settings.insert(metric);
        match metric {
            M::CpuTime => {
                settings.insert(M::OperatorTiming);
            }
            M::CumulativeCardinality => {
                settings.insert(M::OperatorCardinality);
            }
            M::CumulativeRowsScanned => {
                settings.insert(M::OperatorRowsScanned);
            }
            M::CumulativeRowGroupsScanned => {
                settings.insert(M::OperatorRowGroupsScanned);
            }
            M::CumulativeTotalRowGroupsToScan => {
                settings.insert(M::OperatorTotalRowGroupsToScan);
            }
            M::CumulativeOptimizerTiming | M::AllOptimizers => {
                settings.extend(MetricGroup::Optimizer.metrics());
            }
            _ => {}
        }
    }

    fn collects(&self, metric: MetricType) -> bool {
        self.expanded_settings.contains(&metric)
    }

    fn shows(&self, metric: MetricType) -> bool {
        self.settings.contains(&metric)
    }

    /// `ProfilingInfo::MetricSum`.
    fn add_u64(&mut self, metric: MetricType, amount: u64) {
        let entry = self.metrics.entry(metric).or_insert(MetricValue::UBigint(0));
        *entry = MetricValue::UBigint(entry.as_u64() + amount);
    }

    fn add_f64(&mut self, metric: MetricType, amount: f64) {
        let entry = self.metrics.entry(metric).or_insert(MetricValue::Double(0.0));
        *entry = MetricValue::Double(entry.as_f64() + amount);
    }

    fn get(&self, metric: MetricType) -> MetricValue {
        self.metrics
            .get(&metric)
            .cloned()
            .unwrap_or_else(|| default_metric(metric))
    }

}

/// A node of the profile (DuckDB's `ProfilingNode`): the query root, then an operator
/// per physical operator.
#[derive(Clone, Debug)]
struct ProfilingNode {
    info: ProfilingInfo,
    depth: usize,
    /// The physical operator the node profiles ([`operator_key`]).
    operator: Option<usize>,
    children: Vec<ProfilingNode>,
}

impl ProfilingNode {
    /// `QueryProfiler::Finalize`: a UNION produces the rows of its children.
    fn finalize_unions(&mut self) {
        for index in 0..self.children.len() {
            self.children[index].finalize_unions();
            if self.info.get(MetricType::OperatorType) == MetricValue::Text("UNION".to_owned())
                && self.info.collects(MetricType::OperatorCardinality)
            {
                let rows = self.children[index]
                    .info
                    .get(MetricType::OperatorCardinality)
                    .as_u64();
                self.info.add_u64(MetricType::OperatorCardinality, rows);
            }
        }
    }

    /// `AggregateMetric` with a sum: `cumulative` of each node is its `metric` plus the
    /// `cumulative` of its children.
    fn cumulative(&mut self, cumulative: MetricType, metric: MetricType) {
        let own = self.info.get(metric);
        let mut total = own;
        for child in &mut self.children {
            child.cumulative(cumulative, metric);
            let child_total = child.info.get(cumulative);
            total = match (total, child_total) {
                (MetricValue::Double(a), b) => MetricValue::Double(a + b.as_f64()),
                (a, b) => MetricValue::UBigint(a.as_u64() + b.as_u64()),
            };
        }
        self.info.metrics.insert(cumulative, total);
    }
}

/// A node of the latest query's profile as clients read it (DuckDB's `ProfilingNode`
/// behind `duckdb_profiling_info`): the metrics the node shows, by name, with their values
/// as text (`ProfilingInfo::GetMetricAsString`), and the nodes of its child operators.
#[derive(Clone, Debug)]
pub struct ProfilingTree {
    pub metrics: Vec<(String, String)>,
    pub children: Vec<ProfilingTree>,
}

impl ProfilingTree {
    fn of(node: &ProfilingNode) -> Self {
        Self {
            metrics: node
                .info
                .settings
                .iter()
                .map(|&metric| {
                    let text = node.info.get(metric).to_value().to_varchar().unwrap_or_default();
                    (metric.name().to_owned(), text)
                })
                .collect(),
            children: node.children.iter().map(Self::of).collect(),
        }
    }
}

/// Renders the profile as a tree (DuckDB 2.0.1's `CreateNode(ProfilingNode)`): the
/// operator type as the name, its extra info, the row groups it scanned, its rows and its
/// time.
impl RenderSource for &ProfilingNode {
    fn render_node(&self) -> RenderTreeNode {
        let info = &self.info;
        let mut extra_text = RenderParams::new();
        if let MetricValue::Map(entries) = info.get(MetricType::ExtraInfo) {
            for (key, value) in entries {
                extra_text.insert(key.as_bytes(), value.as_bytes());
            }
        }
        let name = match info.get(MetricType::OperatorType) {
            MetricValue::Text(name) if self.depth > 0 => name,
            _ => "QUERY".to_owned(),
        };
        let total_row_groups = info.get(MetricType::OperatorTotalRowGroupsToScan).as_u64();
        if total_row_groups > 0 {
            extra_text.insert(
                "Row Groups Scanned".to_owned(),
                format!(
                    "{} / {total_row_groups}",
                    info.get(MetricType::OperatorRowGroupsScanned).as_u64()
                ),
            );
        }
        extra_text.insert(
            RenderTreeNode::CARDINALITY.to_owned(),
            info.get(MetricType::OperatorCardinality).as_u64().to_string(),
        );
        extra_text.insert(
            RenderTreeNode::TIMING.to_owned(),
            format!("{:.2}s", info.get(MetricType::OperatorTiming).as_f64()),
        );
        RenderTreeNode::new(name, extra_text)
    }

    fn render_children(&self) -> Vec<Self> {
        self.children.iter().collect()
    }
}

/// `OperatorRequiresProfiling` with `profiling_coverage = SELECT`: operators of queries.
fn operator_requires_profiling(name: &str) -> bool {
    matches!(
        name,
        "ORDER_BY"
            | "RESERVOIR_SAMPLE"
            | "STREAMING_SAMPLE"
            | "LIMIT"
            | "LIMIT_PERCENT"
            | "STREAMING_LIMIT"
            | "TOP_N"
            | "WINDOW"
            | "UNNEST"
            | "UNGROUPED_AGGREGATE"
            | "HASH_GROUP_BY"
            | "FILTER"
            | "PROJECTION"
            | "COPY_TO_FILE"
            | "TABLE_SCAN"
            | "CHUNK_SCAN"
            | "DELIM_SCAN"
            | "EXPRESSION_SCAN"
            | "BLOCKWISE_NL_JOIN"
            | "NESTED_LOOP_JOIN"
            | "HASH_JOIN"
            | "CROSS_PRODUCT"
            | "PIECEWISE_MERGE_JOIN"
            | "IE_JOIN"
            | "LEFT_DELIM_JOIN"
            | "RIGHT_DELIM_JOIN"
            | "UNION"
            | "RECURSIVE_CTE"
            | "RECURSIVE_KEY_CTE"
            | "EMPTY_RESULT"
            | "EXTENSION"
    )
}

/// `EraseQueryRootSettings`: what the root's children collect.
fn erase_query_root_settings(settings: &BTreeSet<MetricType>) -> BTreeSet<MetricType> {
    settings
        .iter()
        .copied()
        .filter(|metric| !(metric.is_optimizer() || metric.is_phase_timing() || metric.is_root_scope()))
        .collect()
}

// ------------------------------------------------------------------------------------
// The query profiler
// ------------------------------------------------------------------------------------

/// The profiler of a connection (DuckDB's `QueryProfiler`).
#[derive(Debug, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "mirrors DuckDB's QueryProfiler flags"
)]
pub(crate) struct QueryProfiler {
    /// Whether a query is being profiled.
    running: bool,
    /// Whether the statement is `EXPLAIN ANALYZE`, which profiles it regardless of the
    /// settings and renders the profile itself.
    is_explain_analyze: bool,
    query_requires_profiling: bool,
    metrics_finalized: bool,
    query_name: ByteString,
    latency: Option<Instant>,
    /// The counters the storage records into while the query runs.
    query_metrics: Arc<QueryMetrics>,
    /// Query-wide metrics the operators report (`query_global_info`).
    global_info: BTreeMap<MetricType, MetricValue>,
    /// Seconds per phase (`phase_timings`) and the phases running (`phase_stack`).
    phase_timings: HashMap<MetricType, f64>,
    phase_stack: Vec<MetricType>,
    phase_start: Option<Instant>,
    root: Option<ProfilingNode>,
    /// The finished profile of the latest query, as clients read it.
    tree: Option<Arc<ProfilingTree>>,
    /// HTTP state captured with this profile, independent of later queries.
    http_stats: roastedduck_function::client::HttpStats,
}

impl QueryProfiler {
    /// `QueryProfiler::IsEnabled`.
    fn is_enabled(&self, config: &ProfilerConfig) -> bool {
        self.is_explain_analyze || config.enable_profiler
    }

    /// `QueryProfiler::GetPrintFormat` of the default explain format.
    fn print_format(config: &ProfilerConfig) -> ProfilerPrintFormat {
        if config.print_format == ProfilerPrintFormat::NoOutput {
            ProfilerPrintFormat::QueryTree
        } else {
            config.print_format
        }
    }

    /// The profile of the latest query, if it was profiled (`QueryProfiler::GetRoot`).
    pub fn tree(&self) -> Option<&Arc<ProfilingTree>> {
        self.tree.as_ref()
    }

    /// `QueryProfiler::Reset`: no profile, as after a statement that failed to prepare.
    pub fn reset(&mut self) {
        self.root = None;
        self.tree = None;
        self.http_stats = roastedduck_function::client::HttpStats::default();
        self.phase_timings.clear();
        self.phase_stack.clear();
        self.running = false;
        self.metrics_finalized = false;
    }

    /// Whether the statement is being profiled.
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// The value of counter `metric` of the latest profiled query.
    pub fn bytes(&self, metric: MetricType) -> u64 {
        self.query_metrics.value(metric)
    }

    /// The counters storage records into, while a query is profiled.
    pub fn active_metrics(&self) -> Option<&Arc<QueryMetrics>> {
        self.running.then_some(&self.query_metrics)
    }

    /// `QueryProfiler::StartQuery`.
    pub fn start_query(
        &mut self,
        config: &ProfilerConfig,
        query: impl AsRef<[u8]>,
        is_explain_analyze: bool,
    ) {
        let query = query.as_ref();
        if is_explain_analyze {
            self.is_explain_analyze = true;
        }
        if !self.is_enabled(config) || self.running {
            return;
        }
        // `QueryProfiler::Start` after `Reset`.
        self.root = None;
        self.tree = None;
        self.phase_timings.clear();
        self.phase_stack.clear();
        self.global_info.clear();
        self.query_metrics = Arc::new(QueryMetrics::default());
        self.metrics_finalized = false;
        self.running = true;
        self.query_name = query.into();
        self.latency = Some(Instant::now());
    }

    /// `QueryProfiler::StartPhase`.
    pub fn start_phase(&mut self, config: &ProfilerConfig, phase: MetricType) {
        if !self.is_enabled(config) || !self.running {
            return;
        }
        self.charge_phases();
        self.phase_stack.push(phase);
        self.phase_start = Some(Instant::now());
    }

    /// `QueryProfiler::EndPhase`.
    pub fn end_phase(&mut self, config: &ProfilerConfig) {
        if !self.is_enabled(config) || !self.running {
            return;
        }
        self.charge_phases();
        self.phase_stack.pop();
        self.phase_start = (!self.phase_stack.is_empty()).then(Instant::now);
    }

    /// Adds the time since the phase timer started to every running phase.
    fn charge_phases(&mut self) {
        if let Some(start) = self.phase_start.take() {
            let elapsed = start.elapsed().as_secs_f64();
            for phase in &self.phase_stack {
                *self.phase_timings.entry(*phase).or_default() += elapsed;
            }
        }
    }

    /// Records the time of one optimizer pass (`RunOptimizer`'s phase).
    pub fn add_optimizer_timing(&mut self, config: &ProfilerConfig, optimizer: OptimizerType, seconds: f64) {
        if !self.is_enabled(config) || !self.running {
            return;
        }
        if let Some(metric) = MetricType::optimizer_metric(optimizer.name()) {
            *self.phase_timings.entry(metric).or_default() += seconds;
        }
    }

    /// `QueryProfiler::Initialize`: the profile of the physical plan rooted at `root`;
    /// a plan without an operator that requires profiling is not profiled.
    pub fn initialize(
        &mut self,
        config: &ProfilerConfig,
        root: &PhysicalRef,
        estimates: &roastedduck_execution::CardinalityEstimates,
    ) -> Result<()> {
        if !self.is_enabled(config) || !self.running {
            return Ok(());
        }
        self.query_requires_profiling = false;
        let tree = self.create_tree(config, root.as_ref(), &config.metrics, 0, estimates)?;
        self.finish_initialize(tree);
        Ok(())
    }

    /// [`Self::initialize`] for a statement the connection runs itself: the result
    /// collector over the statement's operator, of type `operator_type`.
    pub fn initialize_statement(&mut self, config: &ProfilerConfig, operator_type: &str) -> Result<()> {
        if !self.is_enabled(config) || !self.running {
            return Ok(());
        }
        self.query_requires_profiling = config.coverage == ProfilingCoverage::All;
        let mut root = Self::node(
            &config.metrics,
            0,
            None,
            "RESULT_COLLECTOR",
            "RESULT_COLLECTOR",
            &RenderParams::new(),
        )?;
        let child_settings = erase_query_root_settings(&config.metrics);
        root.children.push(Self::node(
            &child_settings,
            1,
            None,
            operator_type,
            operator_type,
            &RenderParams::new(),
        )?);
        self.finish_initialize(root);
        Ok(())
    }

    fn finish_initialize(&mut self, root: ProfilingNode) {
        if self.query_requires_profiling {
            self.root = Some(root);
        } else {
            // The query does not require profiling: disable profiling for it.
            self.running = false;
            self.root = None;
            self.phase_timings.clear();
            self.phase_stack.clear();
        }
    }

    /// A node with the given operator metrics.
    fn node(
        settings: &BTreeSet<MetricType>,
        depth: usize,
        operator: Option<usize>,
        name: &str,
        operator_type: &str,
        params: &RenderParams,
    ) -> Result<ProfilingNode> {
        let mut info = ProfilingInfo::new(settings, depth);
        if depth != 0 {
            info.metrics
                .insert(MetricType::OperatorName, MetricValue::Text(name.to_owned()));
            info.metrics.insert(
                MetricType::OperatorType,
                MetricValue::Text(operator_type.to_owned()),
            );
        }
        if info.shows(MetricType::ExtraInfo) {
            let entries = params
                .iter()
                .map(|(key, value)| {
                    Ok((
                        Value::try_varchar(key)?.to_varchar()?,
                        Value::try_varchar(value)?.to_varchar()?,
                    ))
                })
                .collect::<Result<_>>()?;
            info.metrics
                .insert(MetricType::ExtraInfo, MetricValue::Map(entries));
        }
        Ok(ProfilingNode {
            info,
            depth,
            operator,
            children: Vec::new(),
        })
    }

    /// `QueryProfiler::CreateTree`.
    fn create_tree(
        &mut self,
        config: &ProfilerConfig,
        op: &dyn PhysicalOperator,
        settings: &BTreeSet<MetricType>,
        depth: usize,
        estimates: &roastedduck_execution::CardinalityEstimates,
    ) -> Result<ProfilingNode> {
        let operator_type = op.profiler_name();
        if config.coverage == ProfilingCoverage::All || operator_requires_profiling(&operator_type) {
            self.query_requires_profiling = true;
        }
        let child_settings = if depth == 0 {
            erase_query_root_settings(settings)
        } else {
            settings.clone()
        };
        let mut node = Self::node(
            settings,
            depth,
            Some(operator_key(op)),
            &op.explain_name(),
            &operator_type,
            &op.params_to_string(estimates.get_by_key(operator_key(op))),
        )?;
        for child in op.children() {
            let child = self.create_tree(config, child.as_ref(), &child_settings, depth + 1, estimates)?;
            node.children.push(child);
        }
        Ok(node)
    }

    /// `QueryProfiler::Flush`: adds what the operators did to their nodes.
    pub fn flush(
        &mut self,
        config: &ProfilerConfig,
        profiler: &roastedduck_execution::QueryProfiler,
    ) -> Result<()> {
        if !self.is_enabled(config) || !self.running {
            return Ok(());
        }
        let Some(root) = &mut self.root else {
            return Ok(());
        };
        for (metric, value) in [
            (MetricType::SystemPeakBufferMemory, profiler.peak_memory()),
            (MetricType::SystemPeakTempDirSize, profiler.peak_temp_dir_size()),
        ] {
            if root.info.collects(metric) {
                let entry = self.global_info.entry(metric).or_insert(MetricValue::UBigint(0));
                *entry = MetricValue::UBigint(entry.as_u64().max(value));
            }
        }
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            if let Some(key) = node.operator {
                Self::flush_node(&mut node.info, key, profiler)?;
            }
            stack.extend(node.children.iter_mut());
        }
        Ok(())
    }

    fn flush_node(
        info: &mut ProfilingInfo,
        key: usize,
        profiler: &roastedduck_execution::QueryProfiler,
    ) -> Result<()> {
        let profile = profiler.profile_by_key(key);
        if info.collects(MetricType::OperatorTiming) {
            info.add_f64(MetricType::OperatorTiming, profile.time.as_secs_f64());
        }
        if info.collects(MetricType::OperatorCardinality) {
            info.add_u64(MetricType::OperatorCardinality, profile.rows);
        }
        if info.collects(MetricType::ResultSetSize) {
            info.add_u64(MetricType::ResultSetSize, profile.result_set_size);
        }
        if let Some(scan) = profiler.scan_by_key(key) {
            if info.collects(MetricType::OperatorRowsScanned)
                && let Some(rows) = scan.rows_scanned
            {
                info.add_u64(MetricType::OperatorRowsScanned, rows);
            }
            if info.collects(MetricType::OperatorRowGroupsScanned)
                && let Some(row_groups) = scan.row_groups_scanned
            {
                info.add_u64(MetricType::OperatorRowGroupsScanned, row_groups);
            }
            if info.collects(MetricType::OperatorTotalRowGroupsToScan)
                && let Some(total) = scan.total_row_groups
            {
                info.metrics.insert(
                    MetricType::OperatorTotalRowGroupsToScan,
                    MetricValue::UBigint(total),
                );
            }
        }
        if info.collects(MetricType::ExtraInfo) {
            let reported = profiler.extra_info_by_key(key);
            if !reported.is_empty()
                && let Some(MetricValue::Map(entries)) = info.metrics.get_mut(&MetricType::ExtraInfo)
            {
                // `MergeOperatorExtraInfo`.
                for (name, value) in reported {
                    let name = Value::try_varchar(name.as_bytes())?.to_varchar()?;
                    let value = Value::try_varchar(value.as_bytes())?.to_varchar()?;
                    match entries.iter_mut().find(|(existing, _)| *existing == name) {
                        Some(entry) => entry.1 = value,
                        None => entries.push((name, value)),
                    }
                }
            }
        }
        Ok(())
    }

    /// `QueryProfiler::SetBlockedTime`: our tasks never block, so threads spent no time
    /// blocked.
    fn set_blocked_time(&mut self) {
        let Some(root) = &self.root else {
            return;
        };
        if root.info.collects(MetricType::BlockedThreadTime) {
            self.global_info
                .insert(MetricType::BlockedThreadTime, MetricValue::Double(0.0));
        }
    }

    /// `QueryProfiler::FinalizeMetricsInternal`: the query-wide metrics of the root.
    fn finalize_metrics(&mut self, config: &ProfilerConfig) -> Result<()> {
        if self.metrics_finalized || !self.is_enabled(config) || self.root.is_none() {
            return Ok(());
        }
        let latency = self.latency.take().map_or(0, |start| {
            u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
        });
        self.query_metrics.update(MetricType::Latency, latency);
        self.set_blocked_time();
        let Some(root) = &mut self.root else {
            return Ok(());
        };
        if root.info.collects(MetricType::OperatorCardinality)
            && let Some(child) = root.children.first_mut()
        {
            child.finalize_unions();
        }
        for (metric, value) in &self.global_info {
            root.info.metrics.insert(*metric, value.clone());
        }
        // `MoveOptimizerPhasesToRoot`.
        for (phase, timing) in &self.phase_timings {
            if root.info.collects(*phase) {
                root.info.metrics.insert(*phase, MetricValue::Double(*timing));
            }
        }
        let child_info = root
            .children
            .first()
            .map(|child| child.info.clone())
            .unwrap_or_default();
        let metrics: Vec<MetricType> = root.info.metrics.keys().copied().collect();
        for metric in metrics {
            if !root.info.collects(metric) {
                continue;
            }
            Self::collect_metric(metric, &self.query_metrics, &self.query_name, root, &child_info)?;
        }
        self.metrics_finalized = true;
        Ok(())
    }

    /// `ProfilingUtils::CollectMetrics`.
    fn collect_metric(
        metric: MetricType,
        query_metrics: &QueryMetrics,
        query_name: &[u8],
        root: &mut ProfilingNode,
        child_info: &ProfilingInfo,
    ) -> Result<()> {
        use MetricType as M;
        let value = match metric {
            M::CpuTime => {
                return {
                    root.cumulative(M::CpuTime, M::OperatorTiming);
                    Ok(())
                };
            }
            M::CumulativeCardinality => {
                return {
                    root.cumulative(M::CumulativeCardinality, M::OperatorCardinality);
                    Ok(())
                };
            }
            M::CumulativeRowsScanned => {
                return {
                    root.cumulative(M::CumulativeRowsScanned, M::OperatorRowsScanned);
                    Ok(())
                };
            }
            M::CumulativeRowGroupsScanned => {
                return {
                    root.cumulative(M::CumulativeRowGroupsScanned, M::OperatorRowGroupsScanned);
                    Ok(())
                };
            }
            M::CumulativeTotalRowGroupsToScan => {
                return {
                    root.cumulative(M::CumulativeTotalRowGroupsToScan, M::OperatorTotalRowGroupsToScan);
                    Ok(())
                };
            }
            M::AttachLoadStorageLatency
            | M::AttachReplayWalLatency
            | M::CheckpointLatency
            | M::CommitLocalStorageLatency
            | M::CumulativeVacuumTime
            | M::Latency
            | M::WaitingToAttachLatency
            | M::WriteToWalLatency => MetricValue::Double(query_metrics.seconds(metric)),
            M::TotalBytesRead | M::TotalBytesWritten | M::TotalMemoryAllocated | M::WalReplayEntryCount => {
                MetricValue::UBigint(query_metrics.value(metric))
            }
            M::QueryName => MetricValue::Text(Value::try_varchar(query_name)?.to_varchar()?),
            M::ResultSetSize => child_info.get(M::ResultSetSize),
            M::RowsReturned => child_info.get(M::OperatorCardinality),
            M::CumulativeOptimizerTiming => MetricValue::Double(
                root.info
                    .metrics
                    .iter()
                    .filter(|(metric, _)| metric.is_optimizer())
                    .map(|(_, value)| value.as_f64())
                    .sum(),
            ),
            _ => return Ok(()),
        };
        root.info.metrics.insert(metric, value);
        Ok(())
    }

    /// The profile in the default explain format, for `EXPLAIN ANALYZE`'s default.
    pub fn prints_json(config: &ProfilerConfig) -> bool {
        Self::print_format(config) == ProfilerPrintFormat::Json
    }

    /// `QueryProfiler::EndQuery`: finalizes the profile, logs its metrics and writes it
    /// (`EXPLAIN ANALYZE` renders its own).
    pub fn end_query(
        &mut self,
        config: &ProfilerConfig,
        logger: &dyn ClientLogger,
        http_stats: roastedduck_function::client::HttpStats,
    ) -> Result<()> {
        if !self.is_enabled(config) || !self.running {
            return Ok(());
        }
        self.finalize_metrics(config)?;
        self.http_stats = http_stats;
        self.running = false;
        self.tree = self.root.as_ref().map(|root| Arc::new(ProfilingTree::of(root)));
        let emit_output = !self.is_explain_analyze && config.emit_output;
        let save_location = if self.is_explain_analyze {
            String::new()
        } else {
            config.save_location.clone()
        };
        self.is_explain_analyze = false;
        self.to_log(logger);
        if emit_output {
            let tree = self.to_string(config)?;
            if save_location.is_empty() {
                // `Printer::Print` writes to the terminal's error stream.
                {
                    use std::io::Write;
                    let mut stderr = std::io::stderr().lock();
                    stderr
                        .write_all(&tree)
                        .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
                    stderr
                        .write_all(b"\n")
                        .map_err(|error| Error::new(ErrorKind::Io, error.to_string()))?;
                }
            } else {
                // `WriteToFile`: the file is created anew.
                std::fs::write(&save_location, tree).map_err(|error| {
                    Error::new(
                        ErrorKind::Io,
                        format!("Cannot open file \"{save_location}\": {error}"),
                    )
                })?;
            }
        }
        Ok(())
    }

    /// `QueryProfiler::ToLog`: the root's metrics as `Metrics` log entries.
    fn to_log(&self, logger: &dyn ClientLogger) {
        let Some(root) = &self.root else {
            return;
        };
        if !logger.should_log(LogScope::Connection, "Metrics", LogLevel::Info) {
            return;
        }
        for &metric in &root.info.settings {
            let entry = Value::struct_value(vec![
                ("metric".to_owned().into(), Value::varchar(metric.name())),
                (
                    "value".to_owned().into(),
                    Value::varchar(root.info.get(metric).to_value().to_varchar().unwrap_or_default()),
                ),
            ]);
            if let Ok(message) = entry.to_varchar() {
                let _ = logger.write_log(LogScope::Connection, "Metrics", LogLevel::Info, &message);
            }
        }
    }

    pub(crate) fn information(
        &self,
        config: &ProfilerConfig,
        format: ProfilerPrintFormat,
    ) -> Result<ByteString> {
        if !self.is_enabled(config) {
            return Ok(match format {
                ProfilerPrintFormat::Json => ByteString::from(
                    r#"{
    "result": "disabled"
}"#,
                ),
                ProfilerPrintFormat::QueryTree | ProfilerPrintFormat::QueryTreeOptimizer => ByteString::from(
                    "Query profiling is disabled. Use 'PRAGMA enable_profiling;' to enable profiling!",
                ),
                ProfilerPrintFormat::NoOutput => ByteString::new(),
                ProfilerPrintFormat::Html => ByteString::from(
                    r#"
				<!DOCTYPE html>
                <html lang="en"><head/><body>
                  Query profiling is disabled. Use 'PRAGMA enable_profiling;' to enable profiling!
                </body></html>
			"#,
                ),
                ProfilerPrintFormat::Graphviz => ByteString::from(
                    r#"
				digraph G {
				    node [shape=box, style=rounded, fontname="Courier New", fontsize=10];
				    node_0_0 [label="Query profiling is disabled. Use 'PRAGMA enable_profiling;' to enable profiling!"];
				}
			"#,
                ),
                ProfilerPrintFormat::Mermaid => ByteString::from(
                    "flowchart TD\n    node_0_0[\"`**DISABLED**\nQuery profiling is disabled.\nUse 'PRAGMA enable_profiling;' to enable profiling!`\"]\n",
                ),
            });
        }
        match format {
            ProfilerPrintFormat::QueryTree | ProfilerPrintFormat::QueryTreeOptimizer => {
                Ok(self.query_tree(config))
            }
            ProfilerPrintFormat::Json => Ok(self.to_json(config).into()),
            ProfilerPrintFormat::NoOutput => Ok(ByteString::new()),
            format => {
                let Some(root) = &self.root else {
                    return Ok(ByteString::new());
                };
                if self.query_name.is_empty() {
                    return Ok(ByteString::new());
                }
                let kind = match format {
                    ProfilerPrintFormat::Html => RendererKind::Html,
                    ProfilerPrintFormat::Graphviz => RendererKind::Graphviz,
                    _ => RendererKind::Mermaid,
                };
                roastedduck_common::tree_renderer::render(kind, RenderTree::create(&root), &config.text_renderer())
            }
        }
    }

    /// `QueryProfiler::ToString` in the configured format.
    fn to_string(&self, config: &ProfilerConfig) -> Result<ByteString> {
        self.information(config, Self::print_format(config))
    }

    /// `QueryProfiler::ToJSON`: DuckDB 2.0.1's result tree (`ToResultTree`), or its
    /// legacy layout under `legacy_metrics_format`.
    fn to_json(&self, config: &ProfilerConfig) -> String {
        use roastedduck_serde::profile_result::{ProfileResult, ProfileValue};
        let Some(root) = &self.root else {
            let mut result = ProfileResult::object();
            let text = if self.query_name.is_empty() { "empty" } else { "error" };
            result.add_value("result", ProfileValue::Text(text.into()));
            return result.to_json();
        };
        let tracked = roastedduck_serde::profile_result::TrackedMetrics::new(&config.tracked_metrics);
        let gathered = gathered_metrics(root, &tracked);
        // The root node holds the query's metrics; as an operator it is the result
        // collector, which 2.0.1's operator tree starts with.
        let collector = collector_node(root);
        let result = if config.legacy_metrics_format {
            let operator = operator_result(&collector, &tracked);
            roastedduck_serde::profile_result::legacy_result_tree(&gathered, Some(&operator))
        } else {
            let mut result = ProfileResult::object();
            for (key, value) in &gathered {
                result.add_metric(key, value.clone());
            }
            if tracked.any_operator_metric_tracked() {
                result.add_list("operator", vec![operator_result(&collector, &tracked)]);
            }
            result
        };
        result.to_json()
    }

    /// `QueryProfiler::RenderQueryTree`: the registered states' information, a `Summary`
    /// box and the operator tree.
    fn query_tree(&self, config: &ProfilerConfig) -> ByteString {
        let mut out = ByteString::new();
        if self.query_name.is_empty() && self.root.is_none() {
            return out;
        }
        out.push_bytes(self.http_stats.render());
        out.push_bytes(roastedduck_serde::profile_result::summary_box(
            self.query_metrics.seconds(MetricType::Latency),
            self.query_metrics.value(MetricType::TotalBytesRead),
            self.query_metrics.value(MetricType::TotalBytesWritten),
        ));
        if let Some(operator) = self.root.as_ref().and_then(|root| root.children.first()) {
            out.push_bytes(
                roastedduck_common::tree_renderer::render_text(&RenderTree::create(&operator), &config.text_renderer())
                    .to_bytes(),
            );
        }
        out
    }
}

/// The root of the profile as the operator it is (the result collector, or the operator a
/// statement the connection ran itself), with its own timing, rows and result size.
fn collector_node(root: &ProfilingNode) -> ProfilingNode {
    let mut info = ProfilingInfo::default();
    let name = match root.info.metrics.get(&MetricType::OperatorType) {
        Some(MetricValue::Text(name)) if !name.is_empty() && name != "INVALID" => name.clone(),
        _ => "RESULT_COLLECTOR".to_owned(),
    };
    info.metrics
        .insert(MetricType::OperatorType, MetricValue::Text(name.clone()));
    info.metrics.insert(MetricType::OperatorName, MetricValue::Text(name));
    for metric in [
        MetricType::OperatorTiming,
        MetricType::OperatorCardinality,
        MetricType::ResultSetSize,
    ] {
        info.metrics.insert(metric, root.info.get(metric));
    }
    info.metrics
        .insert(MetricType::ExtraInfo, MetricValue::Map(Vec::new()));
    ProfilingNode {
        info,
        depth: 0,
        operator: root.operator,
        children: root.children.clone(),
    }
}

/// The DuckDB 2.0.1 name of a query-wide metric (`metrics.json`, `namespace.metric`).
fn metric_key(metric: MetricType) -> Option<String> {
    use MetricType as M;
    let key = match metric {
        M::QueryName => "query.sql",
        M::Latency => "query.total_time",
        M::CpuTime => "query.cpu_time",
        M::CumulativeCardinality => "query.total_intermediate_rows",
        M::CumulativeRowsScanned => "query.total_rows_scanned",
        M::CumulativeRowGroupsScanned => "query.total_row_groups_scanned",
        M::CumulativeTotalRowGroupsToScan => "query.total_row_groups_to_scan",
        M::BlockedThreadTime => "system.blocked_thread_time",
        M::SystemPeakBufferMemory => "system.peak_buffer_memory",
        M::SystemPeakTempDirSize => "system.peak_temp_dir_size",
        M::TotalMemoryAllocated => "system.total_memory_allocated",
        M::TotalBytesRead => "io.total_bytes_read",
        M::TotalBytesWritten => "io.total_bytes_written",
        M::AttachLoadStorageLatency => "storage.attach_load_storage_latency",
        M::AttachReplayWalLatency => "storage.attach_replay_wal_latency",
        M::CheckpointLatency => "storage.checkpoint_latency",
        M::CommitLocalStorageLatency => "storage.commit_local_storage_latency",
        M::WaitingToAttachLatency => "storage.waiting_to_attach_latency",
        M::WalReplayEntryCount => "storage.wal_replay_entry_count",
        M::WriteToWalLatency => "storage.write_to_wal_latency",
        M::CumulativeVacuumTime => "storage.total_vacuum_time",
        M::AllOptimizers => "optimizer.total_time",
        M::Planner => "planner.total_time",
        M::PlannerBinding => "planner.binding_time",
        M::PhysicalPlanner => "physical_planner.total_time",
        M::PhysicalPlannerColumnBinding => "physical_planner.column_binding",
        M::PhysicalPlannerCreatePlan => "physical_planner.create_plan",
        M::PhysicalPlannerResolveTypes => "physical_planner.resolve_types",
        // 2.0.1 renamed the sum rewriter.
        M::OptimizerSumRewriter => "optimizer.aggregate_function_rewriter",
        metric if metric.is_optimizer() => {
            let name = metric.name().strip_prefix("OPTIMIZER_")?;
            return Some(format!("optimizer.{}", name.to_lowercase()));
        }
        _ => return None,
    };
    Some(key.to_owned())
}

/// A metric's value in the result tree; timings are seconds.
fn profile_value(metric: MetricType, value: MetricValue) -> roastedduck_serde::profile_result::ProfileValue {
    use roastedduck_serde::profile_result::ProfileValue;
    match value {
        MetricValue::Double(value) => ProfileValue::Double(value),
        #[allow(clippy::cast_precision_loss, reason = "timings are kept as seconds")]
        MetricValue::UBigint(value) if is_timing(metric) => ProfileValue::Double(value as f64),
        MetricValue::UBigint(value) => ProfileValue::UInt(value),
        MetricValue::Text(text) => ProfileValue::Text(text.into()),
        MetricValue::Map(entries) => ProfileValue::Map(
            entries
                .into_iter()
                .map(|(key, value)| {
                    (
                        roastedduck_serde::profile_result::sanitize_key(key.as_bytes()),
                        value.into(),
                    )
                })
                .collect(),
        ),
    }
}

/// The query-wide metrics the patterns track (`FinalizeMetricsInternal` into the
/// `GatheredMetrics`), by their 2.0.1 names.
fn gathered_metrics(
    root: &ProfilingNode,
    tracked: &roastedduck_serde::profile_result::TrackedMetrics,
) -> BTreeMap<String, roastedduck_serde::profile_result::ProfileValue> {
    use roastedduck_serde::profile_result::ProfileValue;
    let mut gathered = BTreeMap::new();
    for (&metric, value) in &root.info.metrics {
        if let Some(key) = metric_key(metric)
            && tracked.is_tracked(&key)
        {
            gathered.insert(key, profile_value(metric, value.clone()));
        }
    }
    // `query.total_intermediate_size_bytes`: the operators' result sizes, summed.
    let key = "query.total_intermediate_size_bytes";
    if tracked.is_tracked(key) {
        let total = root.children.iter().map(result_sizes).sum();
        gathered.insert(key.to_owned(), ProfileValue::UInt(total));
    }
    gathered
}

/// The result sizes of a node's subtree, summed.
fn result_sizes(node: &ProfilingNode) -> u64 {
    node.info.get(MetricType::ResultSetSize).as_u64() + node.children.iter().map(result_sizes).sum::<u64>()
}

/// The metrics of an operator (`OperatorMetrics::GetMetrics`), by their names without the
/// `operator.` prefix; the scan metrics only for table scans.
fn operator_metrics(
    node: &ProfilingNode,
    tracked: &roastedduck_serde::profile_result::TrackedMetrics,
) -> Vec<(&'static str, roastedduck_serde::profile_result::ProfileValue)> {
    let info = &node.info;
    let is_scan = info.get(MetricType::OperatorType) == MetricValue::Text("TABLE_SCAN".to_owned());
    let mut result = Vec::new();
    for (name, metric, scan_only) in [
        ("type", MetricType::OperatorType, false),
        ("name", MetricType::OperatorName, false),
        ("timing", MetricType::OperatorTiming, false),
        ("intermediate_rows", MetricType::OperatorCardinality, false),
        ("intermediate_size_bytes", MetricType::ResultSetSize, false),
        ("rows_scanned", MetricType::OperatorRowsScanned, true),
        ("row_groups_scanned", MetricType::OperatorRowGroupsScanned, true),
        ("total_row_groups_to_scan", MetricType::OperatorTotalRowGroupsToScan, true),
        ("extra_info", MetricType::ExtraInfo, false),
    ] {
        if (scan_only && !is_scan) || !tracked.is_tracked(&format!("operator.{name}")) {
            continue;
        }
        result.push((name, profile_value(metric, info.get(metric))));
    }
    result
}

/// `OperatorToResultTree`.
fn operator_result(
    node: &ProfilingNode,
    tracked: &roastedduck_serde::profile_result::TrackedMetrics,
) -> roastedduck_serde::profile_result::ProfileResult {
    use roastedduck_serde::profile_result::ProfileResult;
    let mut result = ProfileResult::object();
    for (name, value) in operator_metrics(node, tracked) {
        result.add_value(name, value);
    }
    if !node.children.is_empty() {
        let children = node
            .children
            .iter()
            .map(|child| operator_result(child, tracked))
            .collect();
        result.add_list("children", children);
    }
    result
}

// ------------------------------------------------------------------------------------
// enable_profiling / disable_profiling
// ------------------------------------------------------------------------------------

impl ProfilerConfig {
    /// `EnableProfiling`: enables profiling with the options of an
    /// `enable_profiling(...)` call.
    pub fn apply_enable_profiling(
        &mut self,
        options: &ProfilingOptions<'_>,
        disabled: &BTreeSet<OptimizerType>,
    ) -> Result<()> {
        self.enable_profiler = true;
        self.emit_output = true;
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
        if let Some(metrics) = options.metrics {
            self.set_custom_settings(metrics, disabled)?;
        }
        Ok(())
    }

    /// `DisableProfiling`.
    pub fn apply_disable_profiling(&mut self) {
        self.enable_profiler = false;
        self.emit_output = false;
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

/// Whether `value` can be the metrics: a list of names, a struct or a JSON string.
fn is_metrics_value(value: &Value) -> bool {
    let ty = value.logical_type();
    (ty.id() == LogicalTypeId::List
        && ty
            .child_type()
            .is_some_and(|child| child.id() == LogicalTypeId::Varchar))
        || ty.id() == LogicalTypeId::Struct
        || ty.id() == LogicalTypeId::Varchar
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
    if input.inputs.len() > 1 {
        return Err(Error::invalid_input("EnableProfiling: expected 0 or 1 parameter"));
    }
    let metrics_error =
        || Error::invalid_input("EnableProfiling: metrics must be a list of strings or a JSON string");
    let (mut format, mut coverage, mut save_location, mut mode, mut metrics) = (None, None, None, None, None);
    for (name, value) in input.named_parameters {
        match name.to_ascii_lowercase().as_bytes() {
            b"format" => format = Some(value.to_varchar()?.to_lowercase()),
            b"coverage" => coverage = Some(value.to_varchar()?.to_lowercase()),
            b"save_location" => save_location = Some(value.to_varchar()?),
            b"mode" => mode = Some(value.to_varchar()?.to_lowercase()),
            _ => {
                if !is_metrics_value(value) {
                    return Err(metrics_error());
                }
                metrics = Some(value.clone());
            }
        }
    }
    if let Some(value) = input.inputs.first() {
        if metrics.is_some() {
            return Err(Error::invalid_input(
                "EnableProfiling: cannot specify both metrics and positional parameters",
            ));
        }
        if !is_metrics_value(value) {
            return Err(metrics_error());
        }
        metrics = Some(value.clone());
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
                metrics,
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
    let mut enable = TableFunction::new("enable_profiling", Vec::new())
        .with_bind(bind_enable_profiling)
        .with_scan(run_profiling_call);
    enable.named_parameters = vec![
        ("format".to_owned(), LogicalType::VARCHAR),
        ("coverage".to_owned(), LogicalType::VARCHAR),
        ("save_location".to_owned(), LogicalType::VARCHAR),
        ("mode".to_owned(), LogicalType::VARCHAR),
        ("metrics".to_owned(), LogicalType::ANY),
    ];
    enable.varargs = Some(LogicalType::list(LogicalType::VARCHAR));
    let mut enable_set = TableFunctionSet::new("enable_profiling");
    enable_set.add(enable);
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
    fn custom_settings_accept_metrics_and_groups() {
        let mut config = ProfilerConfig::default();
        config
            .set_custom_settings(
                &Value::varchar(r#"{"CPU_TIME": "false", "EXTRA_INFO": "true", "operator": "true"}"#),
                &BTreeSet::new(),
            )
            .unwrap();
        assert!(config.metrics.contains(&MetricType::ExtraInfo));
        assert!(config.metrics.contains(&MetricType::OperatorRowGroupsScanned));
        assert!(!config.metrics.contains(&MetricType::CpuTime));
        let error = config
            .set_custom_settings(&Value::varchar("BONJOUR"), &BTreeSet::new())
            .unwrap_err();
        assert!(error.to_string().starts_with(
            "IO Error: Could not parse the custom profiler settings file due to incorrect JSON: \"BONJOUR\""
        ));
        assert_eq!(
            ProfilerConfig::default()
                .custom_settings_value()
                .to_varchar()
                .unwrap()
                .matches("\"true\"")
                .count(),
            26
        );
    }

    #[test]
    fn timings_render_like_duckdb() {
        assert_eq!(render_timing(0.012_34), "0.0123s");
        assert_eq!(render_title_case("PHYSICAL_PLANNER"), "Physical Planner");
        assert_eq!(sanitize_key("__estimated_cardinality__"), "Estimated Cardinality");
        assert_eq!(extract_extension("dir.x/file.json"), "json");
        assert_eq!(extract_extension("dir.x/file"), "");
    }
}
