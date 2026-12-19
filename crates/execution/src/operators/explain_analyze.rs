//! `EXPLAIN ANALYZE` (DuckDB's `PhysicalExplainAnalyze` and `QueryProfiler::ToString`):
//! runs the plan, discarding its rows, then returns the plan annotated with the rows
//! and time of every operator.

use roastedduck_common::{ByteString, byte_format};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_ast::ExplainFormat;
use roastedduck_common::Result;
use roastedduck_common::tree_renderer::{RenderParams, RenderSource, RenderTree, RenderTreeNode, render};
use roastedduck_planner::operator::renderer_kind;
use roastedduck_types::{DataChunk, LogicalType, Value};

use crate::operator::{ErasedSink, ErasedSource, PhysicalOperator, PhysicalRef, SinkState};
use crate::plan_generator::explain::{DelimExplain, operator_key};
use crate::{
    CardinalityEstimates, ExecutionContext, QueryProfiler, Sink, SinkFinalize, SinkResult, Source, SourceResult,
};

/// The CTE mode is unresolved when the physical tree is built. Replace
/// its placeholder with the mode chosen by the execution graph.
fn add_runtime_params(params: &mut RenderParams, op: &dyn PhysicalOperator, profiler: &QueryProfiler) {
    for (key, value) in profiler.extra_info(op) {
        if op.is_cte()
            && key == "Execution Mode"
            && let Some(mode) = params.get_mut(&key)
        {
            *mode = value;
        } else {
            params.insert(key, value);
        }
    }
}

/// The root of an `EXPLAIN ANALYZE` plan (DuckDB's `PhysicalExplainAnalyze`).
#[derive(Debug)]
pub struct PhysicalExplainAnalyze {
    types: Vec<LogicalType>,
    format: ExplainFormat,
    /// The statement's text, shown above the profile.
    query: ByteString,
    client: Option<Arc<roastedduck_function::FunctionClient>>,
    children: [PhysicalRef; 1],
    /// How the delim joins of the plan are shown, by operator.
    delim_joins: HashMap<usize, DelimExplain>,
}

impl PhysicalExplainAnalyze {
    pub(crate) fn new(
        types: Vec<LogicalType>,
        format: ExplainFormat,
        query: ByteString,
        child: PhysicalRef,
        delim_joins: HashMap<usize, DelimExplain>,
    ) -> Self {
        Self {
            types,
            format,
            query,
            client: roastedduck_function::file_system::opener(),
            children: [child],
            delim_joins,
        }
    }

    /// The profile in the statement's format (`QueryProfiler::ToString(format)`): the text
    /// renderer's output is a `Summary` box over the operator tree; JSON is 2.0.1's result
    /// tree.
    fn render_profile(&self, profiler: &QueryProfiler, estimates: &CardinalityEstimates) -> Result<ByteString> {
        let settings = self.client.as_ref().and_then(|client| client.settings());
        // Without a format, the connection's profiling format applies
        // (`QueryProfiler::GetPrintFormat`).
        if self.format == ExplainFormat::NoOutput {
            return Ok(ByteString::new());
        }
        if self.format == ExplainFormat::Json
            || (self.format == ExplainFormat::Default && profiler.json_by_default())
        {
            return Ok(self.render_json(profiler, estimates, settings.as_deref())?.into());
        }
        // The profile's tree starts at the result collector above the EXPLAIN ANALYZE
        // (the text renderer leaves both out).
        let tree = RenderTree::create(&ProfileNode::Collector {
            root: self,
            profiler,
            estimates,
            delim_joins: &self.delim_joins,
        });
        let config = roastedduck_function::text_renderer_config(settings.as_deref());
        if self.format == ExplainFormat::Html {
            // `HTMLTreeRenderer::RenderProfiler`: the plan with the query's figures.
            let mut totals = Totals::default();
            totals.add(self, profiler);
            let metric = |metric| {
                profiler
                    .query_metrics()
                    .map_or(0, |metrics| metrics.value(metric))
            };
            let sql = strip_explain_prefix(&String::from_utf8_lossy(&self.query));
            let formatted = roastedduck_parser::peg::sql_formatter::format_sql(
                &sql,
                &roastedduck_parser::peg::sql_formatter::FormatterConfig::default(),
            );
            let query = roastedduck_common::tree_renderer::HtmlQueryMetrics {
                real_time: profiler.elapsed().as_secs_f64(),
                cpu_time: totals.time,
                bytes_read: metric(roastedduck_common::profiling::MetricType::TotalBytesRead),
                bytes_written: metric(roastedduck_common::profiling::MetricType::TotalBytesWritten),
                sql_html: highlight_sql(&formatted),
                timings: Vec::new(),
            };
            return Ok(roastedduck_common::tree_renderer::render_html_with(&tree, Some(&query)));
        }
        let plan = render(renderer_kind(self.format), tree, &config)?;
        let metric = |metric| {
            profiler
                .query_metrics()
                .map_or(0, |metrics| metrics.value(metric))
        };
        let bytes_read = metric(roastedduck_common::profiling::MetricType::TotalBytesRead);
        let bytes_written = metric(roastedduck_common::profiling::MetricType::TotalBytesWritten);
        if self.format == ExplainFormat::Compact {
            // `CompactTreeRenderer::RenderProfiler`.
            let mut stats = vec![format!("time={:.4}s", profiler.elapsed().as_secs_f64())];
            if bytes_read > 0 {
                stats.push(format!(
                    "read={}",
                    roastedduck_serde::profile_result::bytes_to_decimal_string(bytes_read)
                ));
            }
            if bytes_written > 0 {
                stats.push(format!(
                    "written={}",
                    roastedduck_serde::profile_result::bytes_to_decimal_string(bytes_written)
                ));
            }
            let mut out = ByteString::from(format!("QUERY ({})\n", stats.join(", ")));
            out.push_bytes(&plan);
            return Ok(out);
        }
        if !matches!(
            self.format,
            ExplainFormat::Default | ExplainFormat::Text | ExplainFormat::QueryTree | ExplainFormat::QueryTreeOptimizer
        ) {
            return Ok(plan);
        }
        let mut out = ByteString::new();
        if let Some(client) = &self.client {
            out.push_bytes(client.http_stats().render());
        }
        out.push_bytes(roastedduck_serde::profile_result::summary_box(
            profiler.elapsed().as_secs_f64(),
            bytes_read,
            bytes_written,
        ));
        out.push_bytes(&plan);
        Ok(out)
    }

    /// The profile as DuckDB 2.0.1's JSON (`QueryProfiler::ToJSON`): the query metrics this
    /// run measured and the operator tree, as `tracked_metrics` selects them.
    fn render_json(
        &self,
        profiler: &QueryProfiler,
        estimates: &CardinalityEstimates,
        settings: Option<&dyn roastedduck_function::SettingsSource>,
    ) -> Result<String> {
        use roastedduck_serde::profile_result::{ProfileResult, ProfileValue, TrackedMetrics};
        let patterns: Vec<String> = settings
            .and_then(|settings| settings.current_setting("tracked_metrics").ok())
            .and_then(|value| {
                value
                    .children()
                    .map(|items| items.iter().filter_map(|item| item.to_varchar().ok()).collect())
            })
            .unwrap_or_else(|| vec!["*".to_owned()]);
        let tracked = TrackedMetrics::new(&patterns);
        let mut result = ProfileResult::object();
        let mut add = |key: &str, value: ProfileValue| {
            if tracked.is_tracked(key) {
                result.add_metric(key, value);
            }
        };
        add("query.sql", ProfileValue::Text(self.query.clone()));
        add("query.total_time", ProfileValue::Double(profiler.elapsed().as_secs_f64()));
        let mut totals = Totals::default();
        totals.add(self, profiler);
        add("query.cpu_time", ProfileValue::Double(totals.time));
        add("query.total_intermediate_rows", ProfileValue::UInt(totals.rows));
        add(
            "query.total_intermediate_size_bytes",
            ProfileValue::UInt(totals.result_set_size),
        );
        add("query.total_rows_scanned", ProfileValue::UInt(totals.rows_scanned));
        add(
            "system.peak_buffer_memory",
            ProfileValue::UInt(profiler.peak_memory()),
        );
        add(
            "system.peak_temp_dir_size",
            ProfileValue::UInt(profiler.peak_temp_dir_size()),
        );
        // The operator tree starts at the result collector above the EXPLAIN ANALYZE.
        let mut collector = ProfileResult::object();
        for (name, value) in [
            ("type", ProfileValue::Text("RESULT_COLLECTOR".into())),
            ("name", ProfileValue::Text("RESULT_COLLECTOR".into())),
            ("timing", ProfileValue::Double(0.0)),
            ("intermediate_rows", ProfileValue::UInt(0)),
            ("intermediate_size_bytes", ProfileValue::UInt(0)),
            ("extra_info", ProfileValue::Map(Vec::new())),
        ] {
            if tracked.is_tracked(&format!("operator.{name}")) {
                collector.add_value(name, value);
            }
        }
        collector.add_list("children", vec![operator_json(self, profiler, estimates, &tracked)?]);
        let legacy = settings
            .and_then(|settings| settings.current_setting("legacy_metrics_format").ok())
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        if legacy {
            let mut gathered = std::collections::BTreeMap::new();
            collect_gathered(&result, "", &mut gathered);
            return Ok(roastedduck_serde::profile_result::legacy_result_tree(&gathered, Some(&collector)).to_json());
        }
        if tracked.any_operator_metric_tracked() {
            result.add_list("operator", vec![collector]);
        }
        Ok(result.to_json())
    }
}

/// The dotted metric names of a result tree's values.
fn collect_gathered(
    result: &roastedduck_serde::profile_result::ProfileResult,
    prefix: &str,
    out: &mut std::collections::BTreeMap<String, roastedduck_serde::profile_result::ProfileValue>,
) {
    use roastedduck_serde::profile_result::ProfileResult;
    if let ProfileResult::Object(children) = result {
        for (key, child) in children {
            let name = if prefix.is_empty() {
                key.clone()
            } else {
                format!("{prefix}.{key}")
            };
            match child {
                ProfileResult::Value(value) => {
                    out.insert(name, value.clone());
                }
                ProfileResult::Object(_) => collect_gathered(child, &name, out),
                ProfileResult::List(_) => {}
            }
        }
    }
}

/// `StripExplainPrefix`: the query without its leading `EXPLAIN [ANALYZE] [(...)]`.
fn strip_explain_prefix(sql: &str) -> String {
    let rest = sql.trim_start_matches([' ', '\t', '\n', '\r']);
    if !rest.to_uppercase().starts_with("EXPLAIN") {
        return sql.to_owned();
    }
    let bytes = rest.as_bytes();
    let is_space = |byte: u8| matches!(byte, b' ' | b'\t' | b'\n' | b'\r');
    let mut pos = 7;
    while pos < bytes.len() && is_space(bytes[pos]) {
        pos += 1;
    }
    if rest[pos..].to_uppercase().starts_with("ANALYZE") {
        pos += 7;
        while pos < bytes.len() && is_space(bytes[pos]) {
            pos += 1;
        }
    }
    if pos < bytes.len() && bytes[pos] == b'(' {
        let mut depth = 0_usize;
        while pos < bytes.len() {
            let byte = bytes[pos];
            pos += 1;
            if byte == b'(' {
                depth += 1;
            } else if byte == b')' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
        while pos < bytes.len() && is_space(bytes[pos]) {
            pos += 1;
        }
    }
    let stripped = &rest[pos..];
    if stripped.is_empty() { sql.to_owned() } else { stripped.to_owned() }
}

/// `AppendEscapedHTML`.
fn escape_html(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            c => out.push(c),
        }
    }
}

/// `HighlightSQL`: the SQL as HTML with keyword, constant and comment spans.
fn highlight_sql(sql: &str) -> String {
    use roastedduck_parser::SimplifiedTokenType as T;
    let mut out = String::new();
    if sql.is_empty() {
        return out;
    }
    let tokens = roastedduck_parser::tokenize(sql);
    let mut pos = 0;
    for (index, token) in tokens.iter().enumerate() {
        let start = token.start;
        if start > sql.len() {
            break;
        }
        let end = tokens
            .get(index + 1)
            .map_or(sql.len(), |next| next.start)
            .min(sql.len());
        if start > pos {
            escape_html(&mut out, &sql[pos..start]);
        }
        if end <= start {
            pos = start;
            continue;
        }
        let class = match token.kind {
            T::Keyword => Some("sql-kw"),
            T::NumericConstant => Some("sql-num"),
            T::StringConstant => Some("sql-str"),
            T::Comment => Some("sql-comment"),
            _ => None,
        };
        match class {
            Some(class) => {
                out.push_str("<span class=\"");
                out.push_str(class);
                out.push_str("\">");
                escape_html(&mut out, &sql[start..end]);
                out.push_str("</span>");
            }
            None => escape_html(&mut out, &sql[start..end]),
        }
        pos = end;
    }
    if pos < sql.len() {
        escape_html(&mut out, &sql[pos..]);
    }
    out
}

/// The query-wide sums over the operators (`MergeOperatorMeasurements`).
#[derive(Default)]
struct Totals {
    time: f64,
    rows: u64,
    result_set_size: u64,
    rows_scanned: u64,
}

impl Totals {
    fn add(&mut self, op: &dyn PhysicalOperator, profiler: &QueryProfiler) {
        let profile = profiler.profile(op);
        self.time += profile.time.as_secs_f64();
        self.rows += operator_rows(op, profiler);
        self.result_set_size += profile.result_set_size;
        if let Some(scan) = profiler.scan_by_key(operator_key(op)) {
            self.rows_scanned += scan.rows_scanned.unwrap_or(0);
        }
        // The totals are sums over the shown tree: what a secure view scanned stays hidden.
        if op.name() == "SECURE_VIEW" {
            return;
        }
        for child in op.children() {
            self.add(child.as_ref(), profiler);
        }
    }
}

/// An operator of the JSON profile (`OperatorToResultTree`).
fn operator_json(
    op: &dyn PhysicalOperator,
    profiler: &QueryProfiler,
    estimates: &CardinalityEstimates,
    tracked: &roastedduck_serde::profile_result::TrackedMetrics,
) -> Result<roastedduck_serde::profile_result::ProfileResult> {
    use roastedduck_serde::profile_result::{ProfileResult, ProfileValue, sanitize_key};
    let profile = profiler.profile(op);
    let profiler_name = op.profiler_name();
    let is_scan = profiler_name == "TABLE_SCAN";
    let scan = profiler.scan_by_key(operator_key(op)).unwrap_or_default();
    let mut result = ProfileResult::object();
    let mut add = |name: &str, value: ProfileValue| {
        if tracked.is_tracked(&format!("operator.{name}")) {
            result.add_value(name, value);
        }
    };
    add("type", ProfileValue::Text(profiler_name.clone().into()));
    add("name", ProfileValue::Text(op.explain_name().into()));
    add("timing", ProfileValue::Double(profile.time.as_secs_f64()));
    add("intermediate_rows", ProfileValue::UInt(operator_rows(op, profiler)));
    add(
        "intermediate_size_bytes",
        ProfileValue::UInt(profile.result_set_size),
    );
    if is_scan {
        add("rows_scanned", ProfileValue::UInt(scan.rows_scanned.unwrap_or(0)));
        add(
            "row_groups_scanned",
            ProfileValue::UInt(scan.row_groups_scanned.unwrap_or(0)),
        );
        add(
            "total_row_groups_to_scan",
            ProfileValue::UInt(scan.total_row_groups.unwrap_or(0)),
        );
    }
    // The plan's estimate is part of the extra information, as in `OperatorToResultTree`.
    let mut params = op.params_to_string(estimates.get_by_key(operator_key(op)));
    add_runtime_params(&mut params, op, profiler);
    let extra_info = params
        .iter()
        .map(|(key, value)| (sanitize_key(key), value.clone()))
        .collect();
    add("extra_info", ProfileValue::Map(extra_info));
    // The operators inside a secure view are never shown (DuckDB's `HidesChildren`).
    let children = if op.name() == "SECURE_VIEW" { &[][..] } else { op.children() };
    if !children.is_empty() {
        let children = children
            .iter()
            .map(|child| operator_json(child.as_ref(), profiler, estimates, tracked))
            .collect::<Result<Vec<_>>>()?;
        result.add_list("children", children);
    }
    Ok(result)
}

/// The rows an operator produced (none for `EXPLAIN_ANALYZE` itself, whose result is
/// produced after the profile is rendered).
fn operator_rows(op: &dyn PhysicalOperator, profiler: &QueryProfiler) -> u64 {
    if op.name() == "EXPLAIN_ANALYZE" {
        0
    } else {
        profiler.profile(op).rows
    }
}

/// A node of the profiled plan (DuckDB's `ProfilingNode`): the physical operators, from
/// the `EXPLAIN_ANALYZE` root (which the text renderer leaves out).
#[derive(Clone, Copy)]
enum ProfileNode<'a> {
    /// The result collector the plan runs under.
    Collector {
        root: &'a PhysicalExplainAnalyze,
        profiler: &'a QueryProfiler,
        /// The plan's estimated cardinality of its operators, which the formats other
        /// than text show next to the rows.
        estimates: &'a CardinalityEstimates,
        delim_joins: &'a HashMap<usize, DelimExplain>,
    },
    /// An operator; `plain` shows a delim join's join as itself.
    Operator {
        op: &'a dyn PhysicalOperator,
        profiler: &'a QueryProfiler,
        estimates: &'a CardinalityEstimates,
        delim_joins: &'a HashMap<usize, DelimExplain>,
        plain: bool,
    },
    /// The DISTINCT of a delim join.
    DelimDistinct { delim: &'a DelimExplain },
}

impl<'a> ProfileNode<'a> {
    const fn operator(
        op: &'a dyn PhysicalOperator,
        profiler: &'a QueryProfiler,
        estimates: &'a CardinalityEstimates,
        delim_joins: &'a HashMap<usize, DelimExplain>,
    ) -> Self {
        Self::Operator {
            op,
            profiler,
            estimates,
            delim_joins,
            plain: false,
        }
    }
}

/// The rows and time lines of a profiled node.
fn add_profile(params: &mut RenderParams, rows: u64, seconds: f64) {
    params.insert(RenderTreeNode::CARDINALITY.to_owned(), rows.to_string());
    params.insert(RenderTreeNode::TIMING.to_owned(), format!("{seconds:.2}s"));
}

impl RenderSource for ProfileNode<'_> {
    fn render_node(&self) -> RenderTreeNode {
        match *self {
            ProfileNode::Collector { .. } => {
                let mut params = RenderParams::new();
                add_profile(&mut params, 0, 0.0);
                RenderTreeNode::new("RESULT_COLLECTOR".to_owned(), params)
            }
            ProfileNode::Operator {
                op,
                profiler,
                estimates,
                delim_joins,
                plain,
            } => {
                if !plain && let Some(delim) = delim_joins.get(&operator_key(op)) {
                    // DuckDB's delim join: a sink producing no rows itself.
                    let mut params = op.params_to_string(0);
                    params.insert("Delim Index".to_owned(), delim.delim_index.to_string());
                    add_profile(&mut params, 0, 0.0);
                    return RenderTreeNode::new(delim.name.to_owned(), params);
                }
                let mut profile = profiler.profile(op);
                if op.name() == "EXPLAIN_ANALYZE" {
                    // Its own result is produced after the profile is rendered.
                    profile.rows = 0;
                }
                let mut params = op.params_to_string(estimates.get_by_key(operator_key(op)));
                add_runtime_params(&mut params, op, profiler);
                // `CreateNode(ProfilingNode)`: the row groups a scan read.
                if let Some(scan) = profiler.scan_by_key(operator_key(op))
                    && let Some(total) = scan.total_row_groups.filter(|total| *total > 0)
                {
                    params.insert(
                        "Row Groups Scanned".to_owned(),
                        format!("{} / {total}", scan.row_groups_scanned.unwrap_or(0)),
                    );
                }
                add_profile(&mut params, profile.rows, profile.time.as_secs_f64());
                RenderTreeNode::new(op.profiler_name(), params)
            }
            ProfileNode::DelimDistinct { delim } => {
                let mut params = RenderParams::new();
                let groups: Vec<ByteString> = delim
                    .distinct_groups
                    .iter()
                    .map(|index| byte_format!("#{index}"))
                    .collect();
                params.insert("Groups".to_owned(), ByteString::join(&groups, b"\n"));
                add_profile(&mut params, 0, 0.0);
                RenderTreeNode::new("HASH_GROUP_BY".to_owned(), params)
            }
        }
    }

    fn render_children(&self) -> Vec<Self> {
        match *self {
            ProfileNode::Collector {
                root,
                profiler,
                estimates,
                delim_joins,
            } => vec![ProfileNode::operator(root, profiler, estimates, delim_joins)],
            ProfileNode::Operator {
                op,
                profiler,
                estimates,
                delim_joins,
                plain,
            } => {
                if !plain && let Some(delim) = delim_joins.get(&operator_key(op)) {
                    // DuckDB's `PhysicalDelimJoin::GetChildren`.
                    return vec![
                        ProfileNode::operator(delim.input.as_ref(), profiler, estimates, delim_joins),
                        ProfileNode::Operator {
                            op,
                            profiler,
                            estimates,
                            delim_joins,
                            plain: true,
                        },
                        ProfileNode::DelimDistinct { delim },
                    ];
                }
                // The operators inside a secure view are never shown (DuckDB's `HidesChildren`).
                if op.name() == "SECURE_VIEW" {
                    return Vec::new();
                }
                op.children()
                    .iter()
                    .map(|child| ProfileNode::operator(child.as_ref(), profiler, estimates, delim_joins))
                    .collect()
            }
            ProfileNode::DelimDistinct { .. } => Vec::new(),
        }
    }
}

impl PhysicalOperator for PhysicalExplainAnalyze {
    fn name(&self) -> &'static str {
        "EXPLAIN_ANALYZE"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        Some(self)
    }
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
}

impl Sink for PhysicalExplainAnalyze {
    type Global = ();
    type Local = ();

    fn global_sink_state(&self, _: &ExecutionContext) -> Result<()> {
        Ok(())
    }

    fn local_sink_state(&self, _: &ExecutionContext, (): &()) -> Result<()> {
        Ok(())
    }

    fn sink(&self, _: &ExecutionContext, _: &DataChunk, (): &(), (): &mut ()) -> Result<SinkResult> {
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(&self, _: &ExecutionContext, (): &(), (): ()) -> Result<()> {
        Ok(())
    }

    fn finalize(&self, _: &ExecutionContext, (): &mut ()) -> Result<SinkFinalize> {
        Ok(SinkFinalize::Ready)
    }
}

impl Source for PhysicalExplainAnalyze {
    type Global = Mutex<bool>;
    type Local = ();

    fn global_source_state(&self, _: &ExecutionContext, _: Option<&SinkState>) -> Result<Mutex<bool>> {
        Ok(Mutex::new(false))
    }

    fn local_source_state(&self, _: &ExecutionContext, _: &Mutex<bool>) -> Result<()> {
        Ok(())
    }

    fn get_data(
        &self,
        ctx: &ExecutionContext,
        chunk: &mut DataChunk,
        global: &Mutex<bool>,
        (): &mut (),
    ) -> Result<SourceResult> {
        let mut done = global.lock().unwrap_or_else(PoisonError::into_inner);
        if *done {
            return Ok(SourceResult::Finished);
        }
        *done = true;
        let profiler = ctx
            .profiler
            .clone()
            .unwrap_or_else(|| Arc::new(QueryProfiler::new()));
        let text = self.render_profile(&profiler, &ctx.client.estimates)?;
        let mut output = DataChunk::with_types(&self.types, 1);
        output
            .column_mut(0)
            .set_value(0, &Value::varchar("analyzed_plan"))?;
        output.column_mut(1).set_value(0, &Value::try_varchar(&text)?)?;
        output.set_len(1);
        *chunk = output;
        Ok(SourceResult::Finished)
    }
}
