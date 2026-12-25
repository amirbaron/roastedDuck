//! The profile of one query (the per-query part of DuckDB's `QueryProfiler`, with its
//! `OperatorProfiler`, `ProfilingNode` and `OperatorMetrics`): a node per physical operator
//! with what the threads running it measured, and the query-wide metrics once the query
//! ended.
//!
//! `EXPLAIN ANALYZE` and the connection's profiling output read the same profile, in any of
//! the profile formats.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use roastedduck_ast::ExplainFormat;
use roastedduck_buffer::BufferManager;
use roastedduck_common::profiling::{
    LiveMetrics, LiveValue, MetricName, MetricTiming, MetricsTimer, QueryMetrics, metric,
};
use roastedduck_common::tree_renderer::{
    HtmlQueryMetrics, RenderParams, RenderSource, RenderTree, RenderTreeNode, RenderedText, RendererKind,
    TextTreeRendererConfig, TreeRenderType, render, render_html_with, render_text,
};
use roastedduck_common::{ByteString, Result, byte_format};
use roastedduck_function::ScanMetrics;
use roastedduck_planner::operator::renderer_kind;
use roastedduck_serde::profile_result::{
    ProfileResult, ProfileValue, TrackedMetrics, compact_summary, legacy_result_tree, sanitize_key,
    summary_box,
};
use roastedduck_types::DataChunk;

use crate::CardinalityEstimates;
use crate::operator::PhysicalOperator;
use crate::plan_generator::DelimJoins;

mod query_text;

/// The address identifying an operator.
pub fn operator_key(op: &dyn PhysicalOperator) -> usize {
    std::ptr::from_ref(op).cast::<()>().addr()
}

/// What one operator did (DuckDB's `OperatorMetrics`), on one thread or on all of them.
#[derive(Clone, Copy, Debug, Default)]
struct OperatorMetrics {
    /// The rows of the chunks the operator returned.
    rows: u64,
    /// The bytes of these chunks.
    size_bytes: u64,
    /// The time in its calls, `nested` of it in calls of operators that run inside it.
    time: Duration,
    nested: Duration,
    scan: ScanMetrics,
}

impl OperatorMetrics {
    /// `OperatorMetrics::MergeInternal`.
    fn add(&mut self, other: &Self) {
        self.rows += other.rows;
        self.size_bytes += other.size_bytes;
        self.time += other.time;
        self.nested += other.nested;
        self.scan.rows_scanned += other.scan.rows_scanned;
        self.scan.row_groups_scanned += other.scan.row_groups_scanned;
        if let Some(bytes) = other.scan.bytes_scanned {
            *self.scan.bytes_scanned.get_or_insert(0) += bytes;
        }
    }

    /// Adds what another thread did for the same operator: every thread reports all the row
    /// groups there are to scan.
    fn merge(&mut self, other: &Self) {
        self.add(other);
        self.scan.total_row_groups_to_scan = self
            .scan
            .total_row_groups_to_scan
            .max(other.scan.total_row_groups_to_scan);
    }

    /// The time spent in the operator itself.
    fn own_time(&self) -> Duration {
        self.time.saturating_sub(self.nested)
    }

    /// Adds what another operator did.
    fn accumulate(&mut self, other: &Self) {
        self.add(other);
        self.scan.total_row_groups_to_scan += other.scan.total_row_groups_to_scan;
    }
}

/// An operator of the profiled plan (DuckDB's `ProfilingNode`).
#[derive(Clone, Debug)]
struct ProfilingNode {
    name: String,
    operator_type: String,
    metrics: OperatorMetrics,
    extra_info: RenderParams,
    children: Vec<ProfilingNode>,
}

impl ProfilingNode {
    fn new(name: String, operator_type: String, extra_info: RenderParams) -> Self {
        Self {
            name,
            operator_type,
            metrics: OperatorMetrics::default(),
            extra_info,
            children: Vec::new(),
        }
    }

    fn is_table_scan(&self) -> bool {
        self.operator_type == "TABLE_SCAN"
    }

    /// `SumSubtreeTime`.
    fn subtree_time(&self) -> Duration {
        self.metrics.own_time() + self.children.iter().map(Self::subtree_time).sum::<Duration>()
    }

    /// `CollapseSecureViews`: drops the operators of a secure view, keeping the time spent in
    /// the view and the rows it returned. What its operators did would tell about the
    /// contents behind the view.
    fn collapse_secure_views(&mut self) {
        if self.operator_type == "SECURE_VIEW" {
            self.metrics.time = self.subtree_time();
            self.metrics.nested = Duration::ZERO;
            self.children.clear();
            return;
        }
        for child in &mut self.children {
            child.collapse_secure_views();
        }
    }

    /// `MergeOperatorMeasurements`.
    fn accumulate_into(&self, total: &mut OperatorMetrics) {
        total.accumulate(&self.metrics);
        for child in &self.children {
            child.accumulate_into(total);
        }
    }

    /// `HasScanWithoutBytesScanned`.
    fn has_scan_without_bytes(&self) -> bool {
        (self.is_table_scan() && self.metrics.scan.bytes_scanned.is_none())
            || self.children.iter().any(Self::has_scan_without_bytes)
    }

    /// The node reached from this one by `path`, the child positions.
    fn at(&mut self, path: &[usize]) -> Option<&mut Self> {
        path.iter()
            .try_fold(self, |node, &child| node.children.get_mut(child))
    }

    /// `OperatorToResultTree`: the tracked metrics of the operator and of those below it.
    fn result_tree(&self, tracked: &TrackedMetrics) -> ProfileResult {
        let mut result = ProfileResult::object();
        let mut add = |name: &str, value: ProfileValue| {
            if tracked.is_tracked(&format!("operator.{name}")) {
                result.add_value(name, value);
            }
        };
        let metrics = &self.metrics;
        add("type", ProfileValue::Text(self.operator_type.as_str().into()));
        add("name", ProfileValue::Text(self.name.as_str().into()));
        add("timing", ProfileValue::Double(metrics.own_time().as_secs_f64()));
        add("intermediate_rows", ProfileValue::UInt(metrics.rows));
        add("intermediate_size_bytes", ProfileValue::UInt(metrics.size_bytes));
        if self.is_table_scan() {
            let scan = &metrics.scan;
            add("rows_scanned", ProfileValue::UInt(scan.rows_scanned));
            add("row_groups_scanned", ProfileValue::UInt(scan.row_groups_scanned));
            if let Some(bytes) = scan.bytes_scanned {
                add("bytes_scanned", ProfileValue::UInt(bytes));
            }
            add(
                "total_row_groups_to_scan",
                ProfileValue::UInt(scan.total_row_groups_to_scan),
            );
        }
        let extra_info = self
            .extra_info
            .iter()
            .map(|(key, value)| (sanitize_key(key), value.clone()))
            .collect();
        add("extra_info", ProfileValue::Map(extra_info));
        if !self.children.is_empty() {
            let children = self
                .children
                .iter()
                .map(|child| child.result_tree(tracked))
                .collect();
            result.add_list("children", children);
        }
        result
    }
}

/// Renders the profile as a tree (`CreateNode(ProfilingNode)`): the operator type as the
/// name, its extra info, the row groups it scanned, its rows and its time.
impl RenderSource for &ProfilingNode {
    fn render_node(&self) -> RenderTreeNode {
        let mut params = self.extra_info.clone();
        let scan = &self.metrics.scan;
        if scan.total_row_groups_to_scan > 0 {
            params.insert(
                "Row Groups Scanned",
                format!("{} / {}", scan.row_groups_scanned, scan.total_row_groups_to_scan),
            );
        }
        params.insert(RenderTreeNode::CARDINALITY, self.metrics.rows.to_string());
        params.insert(
            RenderTreeNode::TIMING,
            format!("{:.2}s", self.metrics.own_time().as_secs_f64()),
        );
        RenderTreeNode::new(self.operator_type.as_str(), params)
    }

    fn render_children(&self) -> Vec<Self> {
        self.children.iter().collect()
    }
}

/// Builds the profiled plan (`QueryProfiler::CreateTree`).
struct TreeBuilder<'a> {
    estimates: &'a CardinalityEstimates,
    delim_joins: &'a DelimJoins,
    /// Where the node of every operator is.
    paths: HashMap<usize, Vec<usize>>,
    /// The child positions from the root to the node being built.
    path: Vec<usize>,
}

impl TreeBuilder<'_> {
    fn child(&mut self, position: usize, build: impl FnOnce(&mut Self) -> ProfilingNode) -> ProfilingNode {
        self.path.push(position);
        let node = build(self);
        self.path.pop();
        node
    }

    fn operator(&mut self, op: &dyn PhysicalOperator) -> ProfilingNode {
        let delim_joins = self.delim_joins;
        let Some(delim) = delim_joins.get(op) else {
            return self.plain_operator(op);
        };
        // `PhysicalDelimJoin::GetChildren`: the join's node over the duplicate-eliminated
        // input, the join itself and the DISTINCT. The delim join returns no rows itself.
        let mut params = op.params_to_string(0);
        params.insert("Delim Index", delim.delim_index.to_string());
        let mut node = ProfilingNode::new(delim.name.to_owned(), delim.name.to_owned(), params);
        let groups: Vec<ByteString> = delim
            .distinct_groups
            .iter()
            .map(|index| byte_format!("#{index}"))
            .collect();
        let mut distinct = RenderParams::new();
        distinct.insert("Groups", ByteString::join(&groups, b"\n"));
        node.children = vec![
            self.child(0, |builder| builder.operator(delim.input.as_ref())),
            self.child(1, |builder| builder.plain_operator(op)),
            ProfilingNode::new("HASH_GROUP_BY".to_owned(), "HASH_GROUP_BY".to_owned(), distinct),
        ];
        node
    }

    fn plain_operator(&mut self, op: &dyn PhysicalOperator) -> ProfilingNode {
        let key = operator_key(op);
        self.paths.insert(key, self.path.clone());
        let mut node = ProfilingNode::new(
            op.explain_name(),
            op.profiler_name(),
            op.params_to_string(self.estimates.get_by_key(key)),
        );
        // The operators of a secure view are profiled and collapsed into its node at the end.
        let children = if op.name() == "SECURE_VIEW" {
            op.children()
        } else {
            op.explain_children()
        };
        node.children = children
            .iter()
            .enumerate()
            .map(|(position, child)| self.child(position, |builder| builder.operator(child.as_ref())))
            .collect();
        node
    }
}

/// `OperatorRequiresProfiling` with `profiling_coverage = SELECT`: the operators of queries.
fn is_query_operator(operator_type: &str) -> bool {
    matches!(
        operator_type,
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
            | "CTE"
            | "CTE_SCAN"
            | "RECURSIVE_CTE"
            | "RECURSIVE_KEY_CTE"
            | "RECURSIVE_KEY_JOIN"
            | "EMPTY_RESULT"
            | "EXTENSION"
    )
}

/// How profiles are written: the connection's settings a profile is rendered with.
#[derive(Clone, Debug)]
pub struct ProfileOptions {
    /// The `tracked_metrics` patterns.
    pub tracked: TrackedMetrics,
    /// The `legacy_metrics_format` setting: JSON in the 1.x layout.
    pub legacy_format: bool,
    /// The format of a profile that asks for none (`profiler_print_format`).
    pub default_format: ExplainFormat,
    /// The text renderer's options (`profiling_renderer_settings`).
    pub text: TextTreeRendererConfig,
}

impl Default for ProfileOptions {
    fn default() -> Self {
        Self {
            tracked: TrackedMetrics::new(&["*".to_owned()]),
            legacy_format: false,
            default_format: ExplainFormat::QueryTree,
            text: TextTreeRendererConfig::default(),
        }
    }
}

/// The query-wide figures of a profile whose query ended.
#[derive(Debug, Default)]
struct Finished {
    live: LiveMetrics,
    timings: BTreeMap<MetricName, MetricTiming>,
    /// The metrics by name (DuckDB's `GatheredMetrics`), tracked or not; none if the query
    /// failed before it was planned.
    gathered: BTreeMap<String, ProfileValue>,
    /// What the connection's registered states add to a text profile
    /// (`WriteProfilingInformation`).
    state_info: ByteString,
}

impl Finished {
    fn total_time(&self) -> f64 {
        self.timings
            .get(metric::QUERY_TOTAL_TIME)
            .map_or(0.0, |timing| timing.duration.as_secs_f64())
    }
}

#[derive(Debug, Default)]
struct ProfileState {
    root: Option<ProfilingNode>,
    paths: HashMap<usize, Vec<usize>>,
    latency: MetricsTimer,
    finished: Option<Finished>,
}

/// The profile of one query run.
#[derive(Debug)]
pub struct QueryProfiler {
    query: ByteString,
    options: ProfileOptions,
    metrics: Arc<QueryMetrics>,
    state: Mutex<ProfileState>,
    /// The buffer manager sampled after every operator call, and the largest memory and
    /// temporary directory use seen.
    memory: Option<BufferManager>,
    peak_memory: AtomicU64,
    peak_temp_dir_size: AtomicU64,
    peak_streaming_buffer: AtomicU64,
    /// The nanoseconds the query's threads waited for one of its tasks to become available
    /// (`Executor::blocked_thread_time`).
    blocked_nanos: AtomicU64,
}

impl QueryProfiler {
    /// The profile of `query`, whose time starts now and whose threads record into `metrics`
    /// (`QueryProfiler::Start`).
    pub fn start(query: &[u8], options: ProfileOptions, metrics: Arc<QueryMetrics>) -> Self {
        metrics.reset(true);
        let latency = metrics.start_timer(metric::QUERY_TOTAL_TIME);
        Self {
            query: query.into(),
            options,
            metrics,
            state: Mutex::new(ProfileState {
                latency,
                ..ProfileState::default()
            }),
            memory: None,
            peak_memory: AtomicU64::new(0),
            peak_temp_dir_size: AtomicU64::new(0),
            peak_streaming_buffer: AtomicU64::new(0),
            blocked_nanos: AtomicU64::new(0),
        }
    }

    /// Samples the memory use of `buffer_manager` after the operators' calls.
    #[must_use]
    pub fn with_memory(mut self, buffer_manager: BufferManager) -> Self {
        self.memory = Some(buffer_manager);
        self
    }

    fn state(&self) -> MutexGuard<'_, ProfileState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The plan the query runs (`QueryProfiler::Initialize`). Returns whether it is profiled:
    /// unless `all_statements`, only plans with an operator of a query are.
    pub fn initialize(
        &self,
        root: &dyn PhysicalOperator,
        estimates: &CardinalityEstimates,
        delim_joins: &DelimJoins,
        all_statements: bool,
    ) -> bool {
        let mut builder = TreeBuilder {
            estimates,
            delim_joins,
            paths: HashMap::new(),
            path: Vec::new(),
        };
        let root = builder.operator(root);
        fn requires_profiling(node: &ProfilingNode) -> bool {
            is_query_operator(&node.operator_type) || node.children.iter().any(requires_profiling)
        }
        if !all_statements && !requires_profiling(&root) {
            return false;
        }
        let paths = builder.paths;
        let mut state = self.state();
        state.root = Some(root);
        state.paths = paths;
        true
    }

    /// [`Self::initialize`] for a statement the connection runs itself: the result collector
    /// over the statement's operator.
    pub fn initialize_statement(&self, operator_type: &str) {
        let node = |name: &str| ProfilingNode::new(name.to_owned(), name.to_owned(), RenderParams::new());
        let mut root = node("RESULT_COLLECTOR");
        root.children.push(node(operator_type));
        self.state().root = Some(root);
    }

    /// Whether the query's plan is profiled (`QueryProfiler::HasRoot`).
    pub fn has_plan(&self) -> bool {
        self.state().root.is_some()
    }

    /// Adds time a thread of the query waited for one of its tasks.
    pub(crate) fn add_blocked_time(&self, waited: Duration) {
        let nanos = u64::try_from(waited.as_nanos()).unwrap_or(u64::MAX);
        self.blocked_nanos.fetch_add(nanos, Ordering::Relaxed);
    }

    /// The most bytes the query's streaming result buffered
    /// (`QueryProfiler::SetStreamingPeakBufferSize`).
    pub fn set_peak_streaming_buffer_size(&self, bytes: u64) {
        self.peak_streaming_buffer.store(bytes, Ordering::Relaxed);
    }

    /// Records parameters of operator `key` it only knows while it runs, replacing values
    /// of the same names.
    pub(crate) fn record_extra_info(&self, key: usize, params: Vec<(ByteString, ByteString)>) {
        self.with_node(key, |node| {
            for (name, value) in params {
                match node.extra_info.get_mut(&name) {
                    Some(existing) => *existing = value,
                    None => node.extra_info.push(name, value),
                }
            }
        });
    }

    /// Runs `update` on the node of operator `key` while the query runs.
    fn with_node(&self, key: usize, update: impl FnOnce(&mut ProfilingNode)) {
        let mut state = self.state();
        if state.finished.is_some() {
            return;
        }
        let ProfileState { root, paths, .. } = &mut *state;
        if let (Some(root), Some(path)) = (root, paths.get(&key))
            && let Some(node) = root.at(path)
        {
            update(node);
        }
    }

    /// Ends the profile (`QueryProfiler::FinalizeMetrics`); later measurements are ignored.
    /// `state_info` is what the connection's states add to a text profile.
    pub fn finalize(&self, state_info: ByteString) {
        let mut state = self.state();
        if state.finished.is_some() {
            return;
        }
        let ProfileState { root, latency, .. } = &mut *state;
        let mut finished = Finished {
            state_info,
            ..Finished::default()
        };
        if let Some(root) = root {
            latency.end();
            root.collapse_secure_views();
            finished.timings = self.metrics.timings();
            finished.live = self.metrics.live();
            finished.gathered = self.gather(root, &finished);
        } else {
            // The query failed before it was planned: it has no metrics.
            finished.live = self.metrics.live();
        }
        // The timer must not record into the metrics of a later query.
        *latency = MetricsTimer::default();
        self.metrics.set_profiled(false);
        state.finished = Some(finished);
    }

    /// The query-wide metrics by name (`FinalizeMetricsInternal` and
    /// `QueryMetrics::FinalizeMetrics`).
    fn gather(&self, root: &ProfilingNode, finished: &Finished) -> BTreeMap<String, ProfileValue> {
        let mut gathered = BTreeMap::new();
        let mut set = |name: &str, value: ProfileValue| {
            gathered.insert(name.to_owned(), value);
        };
        let mut total = OperatorMetrics::default();
        root.accumulate_into(&mut total);
        for (name, value) in [
            (metric::QUERY_TOTAL_INTERMEDIATE_ROWS, total.rows),
            (metric::QUERY_TOTAL_INTERMEDIATE_SIZE_BYTES, total.size_bytes),
            (metric::QUERY_TOTAL_ROWS_SCANNED, total.scan.rows_scanned),
            (
                metric::QUERY_TOTAL_ROW_GROUPS_SCANNED,
                total.scan.row_groups_scanned,
            ),
            (
                metric::QUERY_TOTAL_ROW_GROUPS_TO_SCAN,
                total.scan.total_row_groups_to_scan,
            ),
            (
                metric::SYSTEM_PEAK_BUFFER_MEMORY,
                self.peak_memory.load(Ordering::Relaxed),
            ),
            (
                metric::SYSTEM_PEAK_STREAMING_BUFFER_SIZE,
                self.peak_streaming_buffer.load(Ordering::Relaxed),
            ),
            (
                metric::SYSTEM_PEAK_TEMP_DIR_SIZE,
                self.peak_temp_dir_size.load(Ordering::Relaxed),
            ),
        ] {
            set(name, ProfileValue::UInt(value));
        }
        // Left out if a scan does not count its bytes: the total would leave that scan out.
        if !root.has_scan_without_bytes() {
            set(
                metric::QUERY_TOTAL_BYTES_SCANNED,
                ProfileValue::UInt(total.scan.bytes_scanned.unwrap_or(0)),
            );
        }
        set(
            metric::QUERY_CPU_TIME,
            ProfileValue::Double(total.own_time().as_secs_f64()),
        );
        set(metric::QUERY_SQL, ProfileValue::Text(self.query.clone()));
        set(
            metric::SYSTEM_BLOCKED_THREAD_TIME,
            ProfileValue::Double(
                Duration::from_nanos(self.blocked_nanos.load(Ordering::Relaxed)).as_secs_f64(),
            ),
        );
        for (name, timing) in &finished.timings {
            set(name, ProfileValue::Double(timing.duration.as_secs_f64()));
        }
        for (name, count) in self.metrics.counters() {
            set(&name, ProfileValue::UInt(count));
        }
        for (name, value) in finished.live.by_name() {
            set(
                name,
                match value {
                    LiveValue::Count(count) => ProfileValue::UInt(count),
                    LiveValue::Seconds(seconds) => ProfileValue::Double(seconds),
                },
            );
        }
        gathered
    }

    /// The tracked query-wide metrics by name, with the first start and last end of those
    /// that time a phase (`GatheredMetrics::WriteMetricsToLog`); none if the query was not
    /// planned or still runs.
    pub fn metrics(&self, tracked: &TrackedMetrics) -> Vec<(String, ProfileValue, Option<(i64, i64)>)> {
        let state = self.state();
        let Some(finished) = &state.finished else {
            return Vec::new();
        };
        finished
            .gathered
            .iter()
            .filter(|(name, _)| tracked.is_tracked(name))
            .map(|(name, value)| {
                let bounds = finished
                    .timings
                    .get(name.as_str())
                    .and_then(|timing| timing.bounds);
                (name.clone(), value.clone(), bounds)
            })
            .collect()
    }

    /// The options `EXPLAIN ANALYZE` renders the profile with.
    pub(crate) const fn options(&self) -> &ProfileOptions {
        &self.options
    }

    /// `QueryProfiler::ToString(format)`.
    pub fn to_string(&self, format: ExplainFormat, options: &ProfileOptions) -> Result<ByteString> {
        let format = match format {
            // The configured format; "no_output" still renders a profile that is asked for.
            ExplainFormat::Default => match options.default_format {
                ExplainFormat::NoOutput => ExplainFormat::QueryTree,
                configured => configured,
            },
            format => format,
        };
        match renderer_kind(format) {
            RendererKind::NoOutput => Ok(ByteString::new()),
            RendererKind::Json => Ok(self.result_tree(options).to_json().into()),
            RendererKind::Text => Ok(self.query_tree(&options.text).to_bytes()),
            RendererKind::Console => {
                let tree = self.query_tree(&options.text);
                Ok(options.text.presenter()?.console_text(&tree))
            }
            RendererKind::Web => {
                let presenter = options.text.presenter()?;
                let page = self.node_tree(RendererKind::Html, &options.text)?;
                if !page.is_empty() {
                    presenter.open_page(&page);
                }
                Ok(ByteString::new())
            }
            kind => self.node_tree(kind, &options.text),
        }
    }

    /// `QueryProfiler::RenderQueryTree`: what the connection's states add, the `Summary` box
    /// and the operators.
    pub fn query_tree(&self, config: &TextTreeRendererConfig) -> RenderedText {
        let state = self.state();
        let mut out = RenderedText::default();
        if self.query.is_empty() && state.root.is_none() {
            return out;
        }
        let unfinished = Finished::default();
        let finished = state.finished.as_ref().unwrap_or(&unfinished);
        out.spans
            .push((finished.state_info.clone(), TreeRenderType::Layout));
        out.append(summary_box(
            finished.total_time(),
            finished.live.bytes_read,
            finished.live.bytes_written,
        ));
        if let Some(root) = &state.root {
            out.append(render_text(&RenderTree::create(&root), config));
        }
        out
    }

    /// `QueryProfiler::RenderProfilingNodeTree` in a format other than text and JSON.
    fn node_tree(&self, kind: RendererKind, config: &TextTreeRendererConfig) -> Result<ByteString> {
        let state = self.state();
        let unfinished = Finished::default();
        let finished = state.finished.as_ref().unwrap_or(&unfinished);
        let summary = if kind == RendererKind::Compact {
            compact_summary(
                finished.total_time(),
                finished.live.bytes_read,
                finished.live.bytes_written,
            )
        } else {
            String::new()
        };
        let Some(root) = state.root.as_ref().filter(|_| !self.query.is_empty()) else {
            // The compact format has a line for the query even if nothing ran.
            return Ok(summary.into());
        };
        let tree = RenderTree::create(&root);
        match kind {
            RendererKind::Html => {
                let query = HtmlQueryMetrics {
                    real_time: finished.total_time(),
                    // The viewer asks for a timing of this name, which no phase records.
                    cpu_time: 0.0,
                    bytes_read: finished.live.bytes_read,
                    bytes_written: finished.live.bytes_written,
                    sql_html: query_text::to_html(&self.query, config.presenter.as_deref()),
                    timings: finished
                        .timings
                        .iter()
                        .map(|(name, timing)| (name.to_string(), timing.duration.as_secs_f64()))
                        .collect(),
                };
                Ok(render_html_with(&tree, Some(&query)))
            }
            RendererKind::Compact => {
                let mut out = ByteString::from(summary);
                out.push_bytes(render(kind, tree, config)?);
                Ok(out)
            }
            kind => render(kind, tree, config),
        }
    }

    /// `QueryProfiler::ToResultTree`: the tracked metrics nested by category, and the
    /// operators.
    pub fn result_tree(&self, options: &ProfileOptions) -> ProfileResult {
        let state = self.state();
        let mut result = ProfileResult::object();
        let Some(root) = &state.root else {
            let text = if self.query.is_empty() { "empty" } else { "error" };
            result.add_value("result", ProfileValue::Text(text.into()));
            return result;
        };
        let gathered: BTreeMap<String, ProfileValue> = state
            .finished
            .iter()
            .flat_map(|finished| &finished.gathered)
            .filter(|(name, _)| options.tracked.is_tracked(name))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        if options.legacy_format {
            return legacy_result_tree(&gathered, Some(&root.result_tree(&options.tracked)));
        }
        for (name, value) in gathered {
            result.add_metric(&name, value);
        }
        if options.tracked.any_operator_metric_tracked() {
            result.add_list("operator", vec![root.result_tree(&options.tracked)]);
        }
        result
    }
}

/// What one thread measured of the operators of a pipeline (DuckDB's `OperatorProfiler`):
/// added to the query's profile when the thread is done with the pipeline.
#[derive(Debug)]
pub(crate) struct OperatorProfiler {
    profiler: Arc<QueryProfiler>,
    /// The operators' keys and measurements.
    operators: Vec<(usize, OperatorMetrics)>,
    peak_memory: u64,
    peak_temp_dir_size: u64,
}

impl OperatorProfiler {
    /// Measures the operators with the given keys, by their position.
    pub(crate) fn new(profiler: Arc<QueryProfiler>, operators: impl Iterator<Item = usize>) -> Self {
        Self {
            profiler,
            operators: operators.map(|key| (key, OperatorMetrics::default())).collect(),
            peak_memory: 0,
            peak_temp_dir_size: 0,
        }
    }

    /// Records a call of the operator at `position` that started at `started` and returned
    /// `output` (`OperatorProfiler::EndOperator`).
    pub(crate) fn record(&mut self, position: usize, started: Instant, output: Option<&DataChunk>) {
        let elapsed = started.elapsed();
        let metrics = &mut self.operators[position].1;
        metrics.time += elapsed;
        if let Some(chunk) = output {
            metrics.rows += chunk.len() as u64;
            metrics.size_bytes += chunk.allocation_size() as u64;
        }
        if let Some(memory) = &self.profiler.memory {
            self.peak_memory = self.peak_memory.max(memory.used_memory_estimate());
            self.peak_temp_dir_size = self.peak_temp_dir_size.max(memory.used_swap());
        }
    }

    /// [`Self::record`] for an operator that the one at `parent` runs itself.
    pub(crate) fn record_nested(
        &mut self,
        parent: usize,
        position: usize,
        started: Instant,
        output: Option<&DataChunk>,
    ) {
        let before = self.operators[position].1.time;
        self.record(position, started, output);
        let elapsed = self.operators[position].1.time.saturating_sub(before);
        self.operators[parent].1.nested += elapsed;
    }

    /// What the thread's scan of the operator at `position` read
    /// (`OperatorProfiler::FinishSource`).
    pub(crate) fn record_scan(&mut self, position: usize, scan: ScanMetrics) {
        self.operators[position].1.scan = scan;
    }

    /// Parameters the operator at `position` only knows once it ran.
    pub(crate) fn record_extra_info(&self, position: usize, params: Vec<(ByteString, ByteString)>) {
        self.profiler
            .record_extra_info(self.operators[position].0, params);
    }

    /// Adds the measurements to the query's profile (`QueryProfiler::Flush`).
    fn flush(&mut self) {
        let profiler = &self.profiler;
        for (key, metrics) in std::mem::take(&mut self.operators) {
            profiler.with_node(key, |node| node.metrics.merge(&metrics));
        }
        profiler
            .peak_memory
            .fetch_max(self.peak_memory, Ordering::Relaxed);
        profiler
            .peak_temp_dir_size
            .fetch_max(self.peak_temp_dir_size, Ordering::Relaxed);
    }
}

impl Drop for OperatorProfiler {
    /// A thread is done with its pipeline when it completed, failed or was cancelled.
    fn drop(&mut self) {
        self.flush();
    }
}
