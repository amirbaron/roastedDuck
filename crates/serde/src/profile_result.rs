//! DuckDB 2.0.1's profiling output (`GatheredMetrics`, `QueryProfileResult` and
//! `QueryProfiler::RenderQueryTree`): metrics are named `namespace.metric`
//! (`query.total_time`, `operator.timing`, ...), the `tracked_metrics` patterns choose
//! which are reported, the JSON nests them by namespace with the operator tree under
//! `operator`, and the text output starts with a `Summary` box.

use std::collections::BTreeSet;

use roastedduck_common::ByteString;
use roastedduck_common::tree_renderer::{RenderedText, TreeRenderType};

use crate::json::{JsonValue, write_json};

/// The `tracked_metrics` patterns (`GatheredMetrics::InitTrackedMetrics`): `*` tracks
/// everything; names without glob characters match exactly, `prefix*` by prefix, other
/// patterns as globs.
#[derive(Clone, Debug, Default)]
pub struct TrackedMetrics {
    all: bool,
    exact: BTreeSet<String>,
    prefixes: BTreeSet<String>,
    globs: Vec<String>,
}

/// `FileSystem::HasGlob`.
fn has_glob(pattern: &str) -> bool {
    pattern.bytes().any(|byte| matches!(byte, b'*' | b'?' | b'['))
}

/// `IsPrefixPattern`: `prefix*` with no other glob character.
fn is_prefix_pattern(pattern: &str) -> bool {
    let Some(prefix) = pattern.strip_suffix('*') else {
        return false;
    };
    !prefix.is_empty() && !has_glob(prefix) || pattern == "*"
}

impl TrackedMetrics {
    pub fn new(patterns: &[String]) -> Self {
        let mut result = Self::default();
        for pattern in patterns {
            if pattern == "*" {
                result.all = true;
                return result;
            } else if !has_glob(pattern) {
                result.exact.insert(pattern.clone());
            } else if is_prefix_pattern(pattern) {
                result
                    .prefixes
                    .insert(pattern[..pattern.len() - 1].to_owned());
            } else {
                result.globs.push(pattern.clone());
            }
        }
        result
    }

    /// `GatheredMetrics::MetricIsTracked`.
    pub fn is_tracked(&self, key: &str) -> bool {
        self.all
            || self.exact.contains(key)
            || self.prefixes.iter().any(|prefix| key.starts_with(prefix.as_str()))
            || self
                .globs
                .iter()
                .any(|pattern| roastedduck_common::glob::glob(key.as_bytes(), pattern.as_bytes()))
    }

    /// `AnyOperatorMetricTracked`: whether the operator tree is reported.
    pub fn any_operator_metric_tracked(&self) -> bool {
        OPERATOR_METRICS
            .iter()
            .any(|metric| self.is_tracked(&format!("operator.{metric}")))
    }
}

/// The operator metrics of 2.0.1 (`metrics.json`), without their `operator.` prefix.
pub const OPERATOR_METRICS: [&str; 11] = [
    "bytes_scanned",
    "cpu_time",
    "extra_info",
    "intermediate_rows",
    "intermediate_size_bytes",
    "name",
    "row_groups_scanned",
    "rows_scanned",
    "timing",
    "total_row_groups_to_scan",
    "type",
];

/// A metric's value (the Values `QueryProfileResult` holds).
#[derive(Clone, Debug, PartialEq)]
pub enum ProfileValue {
    UInt(u64),
    Double(f64),
    Text(ByteString),
    /// A MAP of text (`extra_info`); values with newlines become JSON arrays.
    Map(Vec<(ByteString, ByteString)>),
}

/// A node of the result tree (`QueryProfileResult`): a value, an object or a list.
#[derive(Clone, Debug)]
pub enum ProfileResult {
    Value(ProfileValue),
    Object(Vec<(String, ProfileResult)>),
    List(Vec<ProfileResult>),
}

impl ProfileResult {
    /// An empty object.
    pub const fn object() -> Self {
        Self::Object(Vec::new())
    }

    fn is_nested(&self) -> bool {
        !matches!(self, Self::Value(_))
    }

    /// `QueryProfileResult::AddValue`.
    pub fn add_value(&mut self, key: impl Into<String>, value: ProfileValue) {
        if let Self::Object(children) = self {
            children.push((key.into(), Self::Value(value)));
        }
    }

    /// `QueryProfileResult::AddList` with its items.
    pub fn add_list(&mut self, key: impl Into<String>, items: Vec<Self>) {
        if let Self::Object(children) = self {
            children.push((key.into(), Self::List(items)));
        }
    }

    /// `AddMetricToResult`: `a.b.c` nests `c` in object `b` in object `a`.
    pub fn add_metric(&mut self, key: &str, value: ProfileValue) {
        let Self::Object(children) = self else {
            return;
        };
        match key.split_once('.') {
            None => children.push((key.to_owned(), Self::Value(value))),
            Some((prefix, rest)) => {
                let position = children
                    .iter()
                    .position(|(name, child)| name == prefix && matches!(child, Self::Object(_)));
                let index = position.unwrap_or_else(|| {
                    children.push((prefix.to_owned(), Self::object()));
                    children.len() - 1
                });
                children[index].1.add_metric(rest, value);
            }
        }
    }

    /// `QueryProfileResultToJSON` written as yyjson's pretty JSON (objects sorted:
    /// values first, then nested results, each by key).
    pub fn to_json(&self) -> String {
        write_json(&self.to_json_value(), true)
    }

    fn to_json_value(&self) -> JsonValue {
        match self {
            Self::Value(value) => value_to_json(value),
            Self::List(items) => JsonValue::Array(items.iter().map(Self::to_json_value).collect()),
            Self::Object(children) => {
                let mut sorted: Vec<&(String, Self)> = children.iter().collect();
                sorted.sort_by(|(a_key, a), (b_key, b)| {
                    a.is_nested().cmp(&b.is_nested()).then_with(|| a_key.cmp(b_key))
                });
                JsonValue::Object(
                    sorted
                        .into_iter()
                        .map(|(key, child)| (key.clone(), child.to_json_value()))
                        .collect(),
                )
            }
        }
    }
}

impl ProfileResult {
    /// The value under `key` of an object.
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(children) => children
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, child)| child),
            _ => None,
        }
    }

    fn value(&self, key: &str) -> Option<ProfileValue> {
        match self.get(key) {
            Some(Self::Value(value)) => Some(value.clone()),
            _ => None,
        }
    }
}

/// What `LegacyOperatorToResultTree` adds up over an operator's subtree.
#[derive(Default)]
struct LegacyCumulative {
    timing: f64,
    cardinality: u64,
    rows_scanned: u64,
}

/// `LegacyOperatorToResultTree`: an operator object of the 2.0.1 tree in the 1.x layout.
fn legacy_operator(operator: &ProfileResult, result: &mut ProfileResult) -> LegacyCumulative {
    for (name, legacy) in [
        ("type", "operator_type"),
        ("name", "operator_name"),
        ("timing", "operator_timing"),
        ("rows_scanned", "operator_rows_scanned"),
        ("intermediate_rows", "operator_cardinality"),
        ("intermediate_size_bytes", "result_set_size"),
    ] {
        if let Some(value) = operator.value(name) {
            result.add_value(legacy, value);
        }
    }
    if let Some(value) = operator.value("extra_info") {
        result.add_value("extra_info", value);
    }
    for key in [
        "system_peak_buffer_memory",
        "system_peak_streaming_buffer_size",
        "system_peak_temp_dir_size",
    ] {
        result.add_value(key, ProfileValue::UInt(0));
    }
    let mut cumulative = LegacyCumulative {
        timing: match operator.value("timing") {
            Some(ProfileValue::Double(value)) => value,
            _ => 0.0,
        },
        cardinality: match operator.value("intermediate_rows") {
            Some(ProfileValue::UInt(value)) => value,
            _ => 0,
        },
        rows_scanned: match operator.value("rows_scanned") {
            Some(ProfileValue::UInt(value)) => value,
            _ => 0,
        },
    };
    if let Some(ProfileResult::List(children)) = operator.get("children") {
        let mut legacy_children = Vec::new();
        for child in children {
            let mut child_result = ProfileResult::object();
            let child_cumulative = legacy_operator(child, &mut child_result);
            cumulative.timing += child_cumulative.timing;
            cumulative.cardinality += child_cumulative.cardinality;
            cumulative.rows_scanned += child_cumulative.rows_scanned;
            legacy_children.push(child_result);
        }
        result.add_list("children", legacy_children);
    }
    result.add_value("cpu_time", ProfileValue::Double(cumulative.timing));
    result.add_value("cumulative_cardinality", ProfileValue::UInt(cumulative.cardinality));
    result.add_value("cumulative_rows_scanned", ProfileValue::UInt(cumulative.rows_scanned));
    cumulative
}

/// `QueryProfiler::ToLegacyResultTree` (`legacy_metrics_format`): the gathered metrics
/// under their 1.x names and the operator tree (its root the result collector).
pub fn legacy_result_tree(
    gathered: &std::collections::BTreeMap<String, ProfileValue>,
    operator: Option<&ProfileResult>,
) -> ProfileResult {
    let mut result = ProfileResult::object();
    let emit = |result: &mut ProfileResult, legacy: &str, key: &str| {
        if let Some(value) = gathered.get(key) {
            result.add_value(legacy, value.clone());
        }
    };
    for (legacy, key) in [
        ("total_memory_allocated", "system.total_memory_allocated"),
        ("total_bytes_written", "io.total_bytes_written"),
        ("total_write_operations", "io.total_write_operations"),
        ("total_bytes_read", "io.total_bytes_read"),
        ("total_read_operations", "io.total_read_operations"),
        ("total_write_time", "io.total_write_time"),
        ("total_read_time", "io.total_read_time"),
        ("system_peak_temp_dir_size", "system.peak_temp_dir_size"),
        ("total_bytes_spilled", "system.total_bytes_spilled"),
        ("system_peak_buffer_memory", "system.peak_buffer_memory"),
        ("system_peak_streaming_buffer_size", "system.peak_streaming_buffer_size"),
    ] {
        emit(&mut result, legacy, key);
    }
    if let Some(rows) = operator.and_then(|operator| operator.value("intermediate_rows")) {
        result.add_value("rows_returned", rows);
    }
    emit(&mut result, "result_set_size", "query.total_intermediate_size_bytes");
    emit(&mut result, "latency", "query.total_time");
    emit(&mut result, "wal_replay_entry_count", "storage.wal_replay_entry_count");
    result.add_value("extra_info", ProfileValue::Map(Vec::new()));
    for (legacy, key) in [
        ("commit_local_storage_latency", "storage.commit_local_storage_latency"),
        ("attach_load_storage_latency", "storage.attach_load_storage_latency"),
        ("query_name", "query.sql"),
        ("cpu_time", "query.cpu_time"),
        ("checkpoint_latency", "storage.checkpoint_latency"),
        ("cumulative_cardinality", "query.total_intermediate_rows"),
        ("waiting_to_attach_latency", "storage.waiting_to_attach_latency"),
        ("write_to_wal_latency", "storage.write_to_wal_latency"),
        ("attach_replay_wal_latency", "storage.attach_replay_wal_latency"),
        ("blocked_thread_time", "system.blocked_thread_time"),
        ("cumulative_rows_scanned", "query.total_rows_scanned"),
        ("total_vacuum_time", "storage.total_vacuum_time"),
    ] {
        emit(&mut result, legacy, key);
    }
    let mut root = ProfileResult::object();
    if let Some(operator) = operator {
        legacy_operator(operator, &mut root);
    }
    result.add_list("children", vec![root]);
    result
}

/// `ValueToJSON`: a MAP becomes an object whose multi-line values are arrays.
fn value_to_json(value: &ProfileValue) -> JsonValue {
    match value {
        ProfileValue::UInt(value) => JsonValue::UInt(*value),
        ProfileValue::Double(value) => JsonValue::Real(*value),
        ProfileValue::Text(text) => JsonValue::ByteStr(text.clone()),
        ProfileValue::Map(entries) => JsonValue::Object(
            entries
                .iter()
                .map(|(key, value)| {
                    let lines: Vec<&[u8]> = value.split(|&byte| byte == b'\n').collect();
                    let child = if lines.len() > 1 {
                        JsonValue::Array(
                            lines
                                .into_iter()
                                .map(|line| JsonValue::ByteStr(line.into()))
                                .collect(),
                        )
                    } else {
                        JsonValue::ByteStr(value.clone())
                    };
                    (String::from_utf8_lossy(key).into_owned(), child)
                })
                .collect(),
        ),
    }
}

/// `RenderTiming`.
pub fn render_timing(seconds: f64) -> String {
    if seconds >= 1.0 {
        format!("{seconds:.2}s")
    } else if seconds >= 0.1 {
        format!("{seconds:.3}s")
    } else {
        format!("{seconds:.4}s")
    }
}

/// `StringUtil::BytesToHumanReadableString(bytes, 1000)`.
pub fn bytes_to_decimal_string(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["bytes", "kB", "MB", "GB", "TB", "PB"];
    let mut parts = [0_u64; 6];
    parts[0] = bytes;
    for i in 1..6 {
        parts[i] = parts[i - 1] / 1000;
        parts[i - 1] %= 1000;
    }
    for i in (1..6).rev() {
        if parts[i] != 0 {
            return format!("{}.{} {}", parts[i], parts[i - 1] * 10 / 1000, UNITS[i]);
        }
    }
    format!("{}{}", parts[0], if bytes == 1 { " byte" } else { " bytes" })
}

/// The line above a compact profile (`CompactTreeRenderer::RenderProfiler`).
pub fn compact_summary(total_time: f64, bytes_read: u64, bytes_written: u64) -> String {
    let mut stats = vec![format!("time={total_time:.4}s")];
    if bytes_read > 0 {
        stats.push(format!("read={}", bytes_to_decimal_string(bytes_read)));
    }
    if bytes_written > 0 {
        stats.push(format!("written={}", bytes_to_decimal_string(bytes_written)));
    }
    format!("QUERY ({})\n", stats.join(", "))
}

/// The `Summary` box above a text profile (`QueryProfiler::RenderQueryTree`): the total
/// time, and the data read and written when there was any.
pub fn summary_box(total_time: f64, bytes_read: u64, bytes_written: u64) -> RenderedText {
    let title = "Summary";
    let mut rows = vec![("Total Time: ", render_timing(total_time))];
    if bytes_read > 0 {
        rows.push(("Data Read: ", bytes_to_decimal_string(bytes_read)));
    }
    if bytes_written > 0 {
        rows.push(("Data Written: ", bytes_to_decimal_string(bytes_written)));
    }
    let content_width = rows
        .iter()
        .map(|(key, value)| key.len() + value.len())
        .fold(title.len() + 2, usize::max);
    let box_width = content_width + 4;
    let mut text = RenderedText {
        max_render_width: box_width,
        ..RenderedText::default()
    };
    let mut push = |piece: String, kind| text.spans.push((piece.into(), kind));
    push("╭─ ".to_owned(), TreeRenderType::Layout);
    push(title.to_owned(), TreeRenderType::Header);
    push(
        format!(" {}╮\n", "─".repeat(box_width - 5 - title.len())),
        TreeRenderType::Layout,
    );
    for (key, value) in rows {
        let padding = " ".repeat(content_width - key.len() - value.len());
        push("│ ".to_owned(), TreeRenderType::Layout);
        push(key.to_owned(), TreeRenderType::Key);
        push(padding, TreeRenderType::Layout);
        push(value, TreeRenderType::Value);
        push(" │\n".to_owned(), TreeRenderType::Layout);
    }
    push(format!("╰{}╯\n", "─".repeat(box_width - 2)), TreeRenderType::Layout);
    text
}

/// `JSONSanitize` of an extra-info key: `__estimated_cardinality__` reads
/// `Estimated Cardinality`.
pub fn sanitize_key(key: &[u8]) -> ByteString {
    if !key.starts_with(b"__") {
        return key.into();
    }
    let mut cleaned = Vec::new();
    let mut i = 0;
    while i < key.len() {
        if key[i..].starts_with(b"__") {
            i += 2;
            continue;
        }
        cleaned.push(if key[i] == b'_' { b' ' } else { key[i] });
        i += 1;
    }
    let mut result = ByteString::new();
    let mut capitalize = true;
    for byte in cleaned {
        if byte.is_ascii_alphabetic() {
            result.push(if capitalize {
                byte.to_ascii_uppercase()
            } else {
                byte.to_ascii_lowercase()
            });
            capitalize = false;
        } else {
            result.push(byte);
            capitalize = true;
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracked_metric_patterns() {
        let tracked = TrackedMetrics::new(&["operator.type".to_owned(), "query.*".to_owned()]);
        assert!(tracked.is_tracked("operator.type"));
        assert!(!tracked.is_tracked("operator.name"));
        assert!(tracked.is_tracked("query.total_time"));
        assert!(tracked.any_operator_metric_tracked());
        let globbed = TrackedMetrics::new(&["*.total_time".to_owned()]);
        assert!(globbed.is_tracked("optimizer.total_time"));
        assert!(!globbed.is_tracked("query.cpu_time"));
    }

    #[test]
    fn summary_box_like_duckdb() {
        assert_eq!(
            summary_box(0.0012, 0, 0).to_bytes().as_bytes(),
            "╭─ Summary ───────────╮\n│ Total Time: 0.0012s │\n╰─────────────────────╯\n".as_bytes()
        );
        assert_eq!(bytes_to_decimal_string(1_234_567), "1.2 MB");
    }

    #[test]
    fn nests_metrics_by_namespace() {
        let mut result = ProfileResult::object();
        result.add_metric("query.total_time", ProfileValue::Double(0.5));
        result.add_metric("io.total_bytes_read", ProfileValue::UInt(0));
        result.add_metric("query.sql", ProfileValue::Text("SELECT 1".into()));
        assert_eq!(
            result.to_json(),
            "{\n    \"io\": {\n        \"total_bytes_read\": 0\n    },\n    \"query\": {\n        \
             \"sql\": \"SELECT 1\",\n        \"total_time\": 0.5\n    }\n}"
        );
    }
}
