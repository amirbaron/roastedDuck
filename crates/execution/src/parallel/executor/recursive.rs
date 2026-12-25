//! Reuse finalized, repeatable builds inside a single recursive CTE
//! invocation. No state is shared across executions or nested invocations.
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::Instant;

use roastedduck_common::Result;
use roastedduck_function::logging::OperatorLogger;
use roastedduck_types::DataChunk;

use super::{MetaPipelineType, OperatorStates, Pipeline, PipelineGraph, SinkSlot, operator_key};
use crate::operators::join::HashJoinGlobalSinkState;
use crate::operators::{
    KeptRows, PhysicalBlockwiseNLJoin, PhysicalCrossProduct, PhysicalCteScan, PhysicalHashJoin, PhysicalNestedLoopJoin,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Build,
    Materialization,
}

/// A pipeline that reads a changing result (including another build)
/// must run again, even if its own expressions are deterministic.
fn invariant_sinks(graph: &PipelineGraph, changing: &HashSet<usize>) -> HashMap<usize, Kind> {
    let mut blocked = HashSet::new();
    let mut owner = vec![0; graph.pipelines.len()];
    for (index, meta) in graph.meta_pipelines.iter().enumerate() {
        for &id in &meta.pipelines {
            owner[id] = index;
            let p = &graph.pipelines[id];
            if p.external_input
                || !p.direct_consumers.is_empty()
                || p.buffered_input.is_some()
                || p.buffered_output.is_some()
                || [&p.source, &p.sink]
                    .into_iter()
                    .chain(&p.operators)
                    .any(|op| changing.contains(&operator_key(op)))
            {
                blocked.insert(index);
            }
        }
    }
    loop {
        let before = blocked.len();
        for (index, meta) in graph.meta_pipelines.iter().enumerate() {
            if meta.pipelines.iter().any(|&id| {
                graph.pipelines[id]
                    .dependencies
                    .iter()
                    .any(|&dep| blocked.contains(&owner[dep]))
            }) {
                blocked.insert(index);
            }
        }
        if before == blocked.len() {
            break;
        }
    }
    let mut result = HashMap::new();
    for (index, meta) in graph.meta_pipelines.iter().enumerate() {
        if blocked.contains(&index) {
            continue;
        }
        let sink = &graph.pipelines[meta.base()].sink;
        let kind =
            if meta.kind == MetaPipelineType::Regular && sink.is_cte() && !sink.cte_body_has_side_effects() {
                Kind::Materialization
            } else if meta.kind == MetaPipelineType::JoinBuild
                && (sink.cast::<PhysicalHashJoin>().is_some()
                    || sink.cast::<PhysicalCrossProduct>().is_some()
                    || sink.cast::<PhysicalNestedLoopJoin>().is_some()
                    || sink.cast::<PhysicalBlockwiseNLJoin>().is_some())
            {
                Kind::Build
            } else {
                continue;
            };
        result.insert(operator_key(sink), kind);
    }
    result
}

#[derive(Default, Debug)]
struct Work {
    build: AtomicU64,
    cte: AtomicU64,
    recursive: AtomicU64,
    max_workers: AtomicUsize,
    tasks: AtomicUsize,
}

#[derive(Debug)]
pub(super) struct Epoch {
    retained: HashMap<usize, Kind>,
    work: Option<Work>,
    worker_limit: usize,
    frontier_limit: usize,
    source_limit: usize,
    input_rows: usize,
}

impl Epoch {
    pub(super) fn preserve(&self, sink: usize) -> bool {
        self.retained.contains_key(&sink)
    }

    pub(super) fn limit_workers(&self, pipeline: &Pipeline, available: usize) -> usize {
        // Narrow recursive inputs also limit downstream aggregation
        // and joins. Only invariant builds have independent source work.
        if self.preserve(operator_key(&pipeline.sink)) {
            return available;
        }
        if matches!(pipeline.source.name(), "WINDOW" | "IE_JOIN" | "ASOF_JOIN") {
            available.min(self.source_limit)
        } else {
            available.min(self.frontier_limit)
        }
    }

    pub(super) fn scheduled(&self, count: usize) {
        if let Some(work) = &self.work {
            work.max_workers.fetch_max(count, Ordering::Relaxed);
            work.tasks.fetch_add(count, Ordering::Relaxed);
        }
    }

    pub(super) fn start(&self) -> Option<Instant> {
        self.work.as_ref().map(|_| Instant::now())
    }

    pub(super) fn record(&self, pipeline: &Pipeline, elapsed: std::time::Duration) {
        if let Some(work) = &self.work {
            let total = match self.retained.get(&operator_key(&pipeline.sink)) {
                Some(Kind::Build) => &work.build,
                Some(Kind::Materialization) => &work.cte,
                None => &work.recursive,
            };
            total.fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Default)]
struct Distribution {
    count: u64,
    maximum: u64,
    buckets: Vec<u64>,
}
impl Distribution {
    fn add(&mut self, value: u64) {
        let bucket = value.bit_width() as usize;
        if self.buckets.len() <= bucket {
            self.buckets.resize(bucket + 1, 0);
        }
        self.buckets[bucket] += 1;
        self.count += 1;
        self.maximum = self.maximum.max(value);
    }

    fn median_bound(&self) -> u64 {
        let mut count = 0;
        for (bucket, frequency) in self.buckets.iter().enumerate() {
            count += frequency;
            if count >= self.count.div_ceil(2) {
                return (1u64.checked_shl(bucket as u32).unwrap_or(0)).wrapping_sub(1);
            }
        }
        0
    }
}

#[derive(Debug, Default)]
struct Metrics {
    epochs: Distribution,
    tasks: Distribution,
    workers: Distribution,
    elapsed: Distribution,
    max_workers: usize,
    scheduled_tasks: usize,
    elapsed_us: u64,
    final_rows: usize,
    hash_rows: usize,
    distinct_ns: u64,
    commit_ns: u64,
    delta_ns: u64,
    delta_candidates: usize,
    touched: usize,
    new_keys: usize,
    changed: usize,
    unchanged: usize,
    drain_ns: u64,
    distinct_candidates: usize,
    distinct_insertions: usize,
    storage: usize,
    peak_storage: usize,
    builds: usize,
    materializations: usize,
    reuses: usize,
    build_ns: u64,
    cte_ns: u64,
    recursive_ns: u64,
    rows: usize,
    chunks: usize,
    scheduler_rows: usize,
    scheduled_workers: usize,
    bytes: usize,
    peak_bytes: usize,
}

#[derive(Debug)]
pub(crate) struct RecursiveExecution {
    pub(crate) preaggregation: crate::operators::Preaggregation,
    pub(crate) frontier_rows: usize,
    changing: Option<Arc<HashSet<usize>>>,
    slots: HashMap<usize, SinkSlot>,
    table_index: u64,
    ordinary_all: bool,
    invocation: u64,
    logger: Option<OperatorLogger>,
    metrics: Metrics,
    started: Instant,
    frontier_chunks: usize,
    last_limit: usize,
}

impl RecursiveExecution {
    pub(crate) fn new(
        changing: Arc<HashSet<usize>>,
        table_index: u64,
        ordinary_all: bool,
        invocation: u64,
        logger: Option<OperatorLogger>,
    ) -> Self {
        let enabled = roastedduck_function::file_system::opener()
            .and_then(|opener| opener.settings())
            .and_then(|s| s.current_setting("debug_enable_caching_operators").ok())
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        Self {
            changing: enabled.then_some(changing),
            preaggregation: crate::operators::Preaggregation::default(),
            frontier_rows: 0,
            slots: HashMap::new(),
            table_index,
            ordinary_all,
            invocation,
            logger,
            metrics: Metrics::default(),
            started: Instant::now(),
            frontier_chunks: 0,
            last_limit: 1,
        }
    }

    pub(crate) fn begin(&mut self, rows: &KeptRows) {
        self.frontier_chunks = rows.chunk_count();
        self.frontier_rows = rows.count();
        if self.logger.is_none() {
            return;
        }
        self.started = Instant::now();
        let frontier = self.frontier_rows;
        self.metrics.epochs.add(frontier as u64);
        self.metrics.rows += frontier;
        self.metrics.chunks += rows.chunk_count();
        let (bytes, storage) = match rows {
            KeptRows::Chunks(chunks) => (
                chunks.iter().map(DataChunk::allocation_size).sum::<usize>(),
                chunks
                    .iter()
                    .flat_map(DataChunk::columns)
                    .map(roastedduck_types::Vector::retained_buffer_bytes)
                    .sum::<usize>(),
            ),
            KeptRows::Collection(collection) => (collection.size_in_bytes(), collection.allocation_size()),
        };
        self.metrics.storage += storage;
        self.metrics.peak_storage = self.metrics.peak_storage.max(storage);
        self.metrics.bytes += bytes;
        self.metrics.peak_bytes = self.metrics.peak_bytes.max(bytes);
    }

    pub(super) fn prepare(
        &mut self,
        graph: &PipelineGraph,
        states: &mut OperatorStates,
        threads: usize,
    ) -> Epoch {
        let retained = self
            .changing
            .as_deref()
            .map(|changing| invariant_sinks(graph, changing))
            .unwrap_or_default();
        // Pipeline delivery mode can change if memory pressure changes.
        for (key, slot) in self.slots.drain() {
            if let Some(kind) = retained.get(&key) {
                if *kind == Kind::Materialization {
                    self.metrics.reuses += 1;
                }
                states.sinks.insert(key, slot);
            }
        }
        // Count actual scans. Direct key probes do not scan the
        // recurring table. Small UNION ALL inputs need enough work to
        // amortize both scheduling and combining private output.
        let mut units = 0;
        let mut input_rows = 0;
        let mut fixed = 0;
        let mut materialized_scans = 0;
        let mut source_tasks = false;
        for pipeline in &graph.pipelines {
            if states.finalized(&pipeline.sink).is_some() {
                continue;
            }
            source_tasks |= matches!(pipeline.source.name(), "WINDOW" | "IE_JOIN" | "ASOF_JOIN");
            if let Some(scan) = pipeline.source.cast::<PhysicalCteScan>() {
                if let Some((chunks, rows)) = scan.recursive_input(self.table_index) {
                    units += chunks;
                    input_rows += rows;
                } else {
                    materialized_scans += 1;
                    continue;
                }
            }
            fixed += 1;
        }
        let row_limit = input_rows.div_ceil(roastedduck_types::STANDARD_VECTOR_SIZE / 2);
        let source_limit = units.min(row_limit).max(1);
        let mut frontier_limit = source_limit;
        if self.ordinary_all {
            let work = units + self.frontier_chunks * materialized_scans;
            frontier_limit = frontier_limit.min(work / fixed.max(2));
        }
        // Record the scheduled per-epoch limit separately from the
        // observed maximum pipeline width (an invariant build can exceed it).
        self.last_limit = threads.min(if source_tasks {
            source_limit
        } else {
            frontier_limit.max(1)
        });
        Epoch {
            frontier_limit: frontier_limit.max(1),
            source_limit,
            input_rows,
            retained,
            work: self.logger.as_ref().map(|_| Work::default()),
            worker_limit: self.last_limit,
        }
    }

    pub(super) fn finish(&mut self, epoch: &Epoch, states: &mut OperatorStates) {
        if let Some(work) = &epoch.work {
            let m = &mut self.metrics;
            let elapsed = self.started.elapsed().as_micros() as u64;
            m.elapsed_us += elapsed;
            m.elapsed.add(elapsed);
            m.max_workers = m.max_workers.max(work.max_workers.load(Ordering::Relaxed));
            let workers = epoch.worker_limit;
            m.workers.add(workers as u64);
            m.scheduled_workers += workers;
            let tasks = work.tasks.load(Ordering::Relaxed);
            m.scheduled_tasks += tasks;
            m.tasks.add(tasks as u64);
            m.scheduler_rows += epoch.input_rows;
            m.build_ns += work.build.load(Ordering::Relaxed);
            m.cte_ns += work.cte.load(Ordering::Relaxed);
            m.recursive_ns += work.recursive.load(Ordering::Relaxed);
        }
        for (&key, &kind) in &epoch.retained {
            let Some(slot @ SinkSlot::Finalized { .. }) = states.sinks.remove(&key) else {
                continue;
            };
            if let SinkSlot::Finalized { state, .. } = &slot
                && let Some(hash) = state.downcast_ref::<HashJoinGlobalSinkState>()
                && !hash.reusable()
            {
                // A spilled table's probe rounds have consumed its partitions.
                self.slots.clear();
                self.changing = None;
                return;
            }
            if self.metrics.epochs.count == 1 {
                match kind {
                    Kind::Build => self.metrics.builds += 1,
                    Kind::Materialization => self.metrics.materializations += 1,
                }
            }
            self.slots.insert(key, slot);
        }
    }

    pub(crate) fn frontier_workers(&self) -> usize {
        self.last_limit
    }

    pub(crate) fn promoted(
        &self,
        partitions: usize,
        migrated: usize,
        elapsed: std::time::Duration,
    ) -> Result<()> {
        if let Some(logger) = &self.logger {
            logger.log(
                "PhysicalRecursiveCTE",
                "DistinctPromoted",
                &[
                    ("invocation_id", self.invocation.to_string()),
                    ("partitions", partitions.to_string()),
                    ("migrated_rows", migrated.to_string()),
                    ("elapsed_us", elapsed.as_micros().to_string()),
                ],
            )?;
        }
        Ok(())
    }

    pub(crate) fn hash_input(&mut self, rows: usize) -> Option<Instant> {
        self.logger.as_ref()?;
        self.metrics.hash_rows += rows;
        Some(Instant::now())
    }

    pub(crate) fn distinct(&mut self, start: Instant, inserted: usize) {
        self.metrics.distinct_ns += start.elapsed().as_nanos() as u64;
        self.metrics.distinct_candidates = self.metrics.hash_rows;
        self.metrics.distinct_insertions += inserted;
    }

    pub(crate) fn commit(&mut self, start: Instant) {
        self.metrics.commit_ns += start.elapsed().as_nanos() as u64;
    }

    pub(crate) fn delta(
        &mut self,
        start: Instant,
        candidates: usize,
        touched: usize,
        new_keys: usize,
        emitted: usize,
    ) {
        let m = &mut self.metrics;
        m.delta_ns += start.elapsed().as_nanos() as u64;
        m.delta_candidates += candidates;
        m.touched += touched;
        m.new_keys += new_keys;
        m.changed += emitted - new_keys;
        m.unchanged += touched - emitted;
    }

    pub(crate) fn timer(&self) -> Option<Instant> {
        self.logger.as_ref().map(|_| Instant::now())
    }

    pub(crate) fn finish_drain(&mut self, start: Instant) {
        self.metrics.drain_ns += start.elapsed().as_nanos() as u64;
    }

    pub(crate) fn drained(&mut self, rows: usize) {
        self.metrics.final_rows += rows;
    }

    pub(crate) fn complete(&mut self, probes: &crate::operators::ProbeMetrics) -> Result<()> {
        self.slots.clear();
        let Some(logger) = self.logger.take() else {
            return Ok(());
        };
        let m = &self.metrics;
        logger.log(
            "PhysicalRecursiveCTE",
            "RuntimeMetrics",
            &[
                ("invocation_id", self.invocation.to_string()),
                ("epochs", m.epochs.count.to_string()),
                ("scheduled_tasks", m.scheduled_tasks.to_string()),
                ("elapsed_us", m.elapsed_us.to_string()),
                ("hash_rows", m.hash_rows.to_string()),
                ("final_state_rows", m.final_rows.to_string()),
                ("frontier_rows", m.rows.to_string()),
                ("frontier_chunks", m.chunks.to_string()),
                ("scheduler_input_rows", m.scheduler_rows.to_string()),
                ("scheduled_workers", m.scheduled_workers.to_string()),
                (
                    "direct_probe_rows",
                    probes.direct_probe_rows.load(Ordering::Relaxed).to_string(),
                ),
                (
                    "direct_probe_matches",
                    probes.direct_probe_matches.load(Ordering::Relaxed).to_string(),
                ),
                (
                    "partial_probe_chain_visits",
                    probes
                        .partial_probe_chain_visits
                        .load(Ordering::Relaxed)
                        .to_string(),
                ),
                (
                    "recurring_scan_rows",
                    probes.recurring_scan_rows.load(Ordering::Relaxed).to_string(),
                ),
                (
                    "partial_index_rows",
                    probes.partial_index_rows.load(Ordering::Relaxed).to_string(),
                ),
                (
                    "partial_index_bytes",
                    probes.partial_index_bytes.load(Ordering::Relaxed).to_string(),
                ),
                ("retained_build_executions", m.builds.to_string()),
                ("retained_cte_materializations", m.materializations.to_string()),
                ("retained_cte_reuses", m.reuses.to_string()),
            ],
        )?;
        logger.log(
            "PhysicalRecursiveCTE",
            "EpochSummary",
            &[
                ("invocation_id", self.invocation.to_string()),
                ("epochs", m.epochs.count.to_string()),
                (
                    "frontier_rows_p50_upper_bound",
                    m.epochs.median_bound().to_string(),
                ),
                ("frontier_rows_max", m.epochs.maximum.to_string()),
                ("workers_p50_upper_bound", m.workers.median_bound().to_string()),
                ("workers_max", m.workers.maximum.to_string()),
                ("max_pipeline_workers", m.max_workers.to_string()),
                ("tasks_p50_upper_bound", m.tasks.median_bound().to_string()),
                ("tasks_max", m.tasks.maximum.to_string()),
                ("elapsed_us_p50_upper_bound", m.elapsed.median_bound().to_string()),
                ("elapsed_us_max", m.elapsed.maximum.to_string()),
                ("frontier_storage_byte_epochs", m.storage.to_string()),
                ("peak_frontier_storage_bytes", m.peak_storage.to_string()),
                (
                    "direct_probe_lookup_work_ns",
                    probes
                        .direct_probe_lookup_work_ns
                        .load(Ordering::Relaxed)
                        .to_string(),
                ),
                (
                    "direct_probe_key_gather_work_ns",
                    probes
                        .direct_probe_key_gather_work_ns
                        .load(Ordering::Relaxed)
                        .to_string(),
                ),
                (
                    "direct_probe_payload_finalize_work_ns",
                    probes
                        .direct_probe_payload_finalize_work_ns
                        .load(Ordering::Relaxed)
                        .to_string(),
                ),
                (
                    "partial_index_maintenance_work_ns",
                    probes
                        .partial_index_maintenance_work_ns
                        .load(Ordering::Relaxed)
                        .to_string(),
                ),
                (
                    "recurring_scan_work_ns",
                    probes.recurring_scan_work_ns.load(Ordering::Relaxed).to_string(),
                ),
                (
                    "key_preaggregation_classification_work_ns",
                    self.preaggregation.classification_ns.to_string(),
                ),
                (
                    "key_preaggregation_work_ns",
                    self.preaggregation.work_ns.to_string(),
                ),
                (
                    "key_preaggregation_combine_work_ns",
                    self.preaggregation.combine_ns.to_string(),
                ),
                (
                    "key_preaggregation_candidate_rows",
                    self.preaggregation.candidates.to_string(),
                ),
                (
                    "key_preaggregation_groups",
                    self.preaggregation.groups.to_string(),
                ),
                (
                    "local_key_preaggregation_classification_work_ns",
                    self.preaggregation.local_classification_ns.to_string(),
                ),
                (
                    "local_key_preaggregation_work_ns",
                    self.preaggregation.local_ns.to_string(),
                ),
                (
                    "local_key_preaggregation_candidate_rows",
                    self.preaggregation.local_candidates.to_string(),
                ),
                (
                    "local_key_preaggregation_groups",
                    self.preaggregation.local_groups.to_string(),
                ),
                (
                    "local_key_preaggregation_states",
                    self.preaggregation.local_states.to_string(),
                ),
                (
                    "local_key_preaggregation_residual_rows",
                    self.preaggregation.residual.to_string(),
                ),
                ("keyed_hash_commit_work_ns", m.commit_ns.to_string()),
                ("key_delta_work_ns", m.delta_ns.to_string()),
                ("key_delta_candidate_rows", m.delta_candidates.to_string()),
                ("key_delta_touched_keys", m.touched.to_string()),
                ("key_delta_new_keys", m.new_keys.to_string()),
                ("key_delta_changed_keys", m.changed.to_string()),
                ("key_delta_unchanged_keys", m.unchanged.to_string()),
                ("final_state_drain_work_ns", m.drain_ns.to_string()),
                ("distinct_grouping_work_ns", m.distinct_ns.to_string()),
                ("distinct_candidate_rows", m.distinct_candidates.to_string()),
                ("distinct_inserted_rows", m.distinct_insertions.to_string()),
                (
                    "distinct_duplicate_rows",
                    (m.distinct_candidates - m.distinct_insertions).to_string(),
                ),
                ("frontier_allocation_byte_epochs", m.bytes.to_string()),
                ("peak_frontier_allocation_bytes", m.peak_bytes.to_string()),
                ("recursive_pipeline_execute_work_ns", m.recursive_ns.to_string()),
                ("invariant_build_execute_work_ns", m.build_ns.to_string()),
                (
                    "invariant_cte_materialization_execute_work_ns",
                    m.cte_ns.to_string(),
                ),
            ],
        )
    }
}
