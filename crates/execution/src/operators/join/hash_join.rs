//! The hash join (DuckDB's `PhysicalHashJoin`, `physical_hash_join.cpp`): the right input
//! is built into a [`JoinHashTable`], the left input probes it, and RIGHT/FULL joins scan
//! the table for unmatched rows afterwards.

use roastedduck_common::tree_renderer::RenderParams;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};

mod source;
pub use source::{HashJoinGlobalSourceState, HashJoinLocalSourceState};

use super::probe_spill::{LocalProbeSpill, ProbeSpill};

use roastedduck_ast::JoinType;
use roastedduck_buffer::{TemporaryMemoryContext, TemporaryMemoryState};
use roastedduck_common::{Error, Result};
use roastedduck_planner::operator::JoinCondition;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_row::{
    PartitionedAppendState, RadixPartitioning, TupleDataCollection, TupleDataLayout, ValidityType,
};
use roastedduck_types::{DataChunk, LogicalType, STANDARD_VECTOR_SIZE, Vector};

use super::super::FilterState;
use super::join_filter::{
    DeferredJoinFilters, JoinFilterInput, KeyMinMax, clear_join_filters, fill_prefix_range_filter,
    push_bloom_filter, push_prefix_range_filter, set_join_filters,
};
use super::perfect_hash_join::{
    KeyRange, PerfectHashJoinExecutor, PerfectHashJoinState, is_perfect_hash_join_candidate,
};
use super::{construct_empty_join_result, empty_result_if_rhs_is_empty, reorder_conditions};
use crate::join_hashtable::build_dictionaries::BuildDictionaries;
use crate::join_hashtable::{
    JoinHashTable, JoinHashTableConditions, ProbeState, ScanStructure, flatten_sequences,
};
use crate::operator::{
    ErasedOperator, ErasedSink, ErasedSource, OrderPreservationType, PhysicalOperator, PhysicalRef, SinkState,
};
use crate::{ExecutionContext, ExpressionExecutor, Operator, OperatorResult, Sink, SinkFinalize, SinkResult};

/// An equi-join through a hash table built on the right input; see the module docs.
#[derive(Debug)]
pub struct PhysicalHashJoin {
    types: Vec<LogicalType>,
    join_type: JoinType,
    /// The conditions, equalities first.
    conditions: Vec<JoinCondition>,
    hash_conditions: JoinHashTableConditions,
    /// The left and right sides of the conditions, for the executors of the threads.
    condition_sides: [Arc<[Expression]>; 2],
    /// ON predicate (one expression) evaluated on key matches before recording matched rows.
    residual: Option<Arc<[Expression]>>,
    /// Left input columns in the output (`lhs_output_columns`).
    lhs_output_columns: Vec<usize>,
    /// Right input columns stored besides the keys (`payload_columns`).
    payload_columns: Vec<usize>,
    payload_types: Vec<LogicalType>,
    /// Hash table layout columns in the output (`rhs_output_columns`).
    rhs_output_columns: Vec<usize>,
    /// Types of the correlated columns of a correlated MARK join (`delim_types`).
    delim_types: Vec<LogicalType>,
    single_join_error_on_multiple_rows: bool,
    /// Whether the join may use a perfect hash table, depending on its build keys.
    perfect_hash_candidate: bool,
    /// The run-time filters set on the probe side's scans from the build keys.
    join_filters: Vec<roastedduck_planner::operator::JoinFilter>,
    /// `dynamic_or_filter_threshold`.
    dynamic_or_filter_threshold: u64,
    /// The probe side's estimated cardinality, which decides on bloom filters.
    probe_cardinality: u64,
    children: [PhysicalRef; 2],
}

impl PhysicalHashJoin {
    /// A hash join of `left` and `right` (DuckDB's `PhysicalHashJoin` constructor).
    /// Empty projection maps keep every column; `delim_types` are the MARK join's
    /// correlated column types.
    #[allow(clippy::too_many_arguments, reason = "mirrors DuckDB's constructor")]
    pub fn new(
        types: Vec<LogicalType>,
        join_type: JoinType,
        conditions: Vec<JoinCondition>,
        left_projection_map: &[u64],
        right_projection_map: &[u64],
        delim_types: Vec<LogicalType>,
        single_join_error_on_multiple_rows: bool,
        left: PhysicalRef,
        right: PhysicalRef,
    ) -> Result<Self> {
        Self::new_with_residual(
            types,
            join_type,
            conditions,
            left_projection_map,
            right_projection_map,
            delim_types,
            single_join_error_on_multiple_rows,
            left,
            right,
            None,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "same inputs as the regular hash join plus the residual"
    )]
    pub(crate) fn new_with_residual(
        types: Vec<LogicalType>,
        join_type: JoinType,
        mut conditions: Vec<JoinCondition>,
        left_projection_map: &[u64],
        right_projection_map: &[u64],
        delim_types: Vec<LogicalType>,
        single_join_error_on_multiple_rows: bool,
        left: PhysicalRef,
        right: PhysicalRef,
        residual: Option<Expression>,
    ) -> Result<Self> {
        if residual.is_some()
            && !matches!(
                join_type,
                JoinType::Inner
                    | JoinType::Left
                    | JoinType::Right
                    | JoinType::Outer
                    | JoinType::Semi
                    | JoinType::Anti
                    | JoinType::RightSemi
                    | JoinType::RightAnti
            )
        {
            return Err(Error::internal(
                "Unsupported join type for a residual hash predicate",
            ));
        }
        reorder_conditions(&mut conditions);
        let mut build_columns_in_conditions = HashMap::new();
        for (index, condition) in conditions.iter().enumerate() {
            if let ExpressionKind::Reference(reference) = &condition.right.kind {
                build_columns_in_conditions.insert(reference.index as usize, index);
            }
        }
        let hash_conditions = JoinHashTableConditions {
            comparisons: conditions.iter().map(|condition| condition.comparison).collect(),
            types: conditions
                .iter()
                .map(|condition| condition.left.return_type.clone())
                .collect(),
        };
        let lhs_output_columns = if left_projection_map.is_empty() {
            (0..left.types().len()).collect()
        } else {
            left_projection_map.iter().map(|&index| index as usize).collect()
        };
        let mut payload_columns = Vec::new();
        let mut payload_types = Vec::new();
        let mut rhs_output_columns = Vec::new();
        if residual.is_some() || !matches!(join_type, JoinType::Anti | JoinType::Semi | JoinType::Mark) {
            let rhs_types = right.types();
            let right_columns: Vec<usize> = if right_projection_map.is_empty() {
                (0..rhs_types.len()).collect()
            } else {
                right_projection_map.iter().map(|&index| index as usize).collect()
            };
            for column in right_columns {
                if let Some(&condition) = build_columns_in_conditions.get(&column) {
                    rhs_output_columns.push(condition);
                } else {
                    let ty = rhs_types.get(column).ok_or_else(|| {
                        Error::internal(format!(
                            "hash join projection map references column {column} of a build side with {} columns",
                            rhs_types.len()
                        ))
                    })?;
                    payload_columns.push(column);
                    payload_types.push(ty.clone());
                    rhs_output_columns.push(conditions.len() + payload_types.len() - 1);
                }
            }
        }
        // A perfect hash probe has no candidate pairs for a residual, but that of an INNER
        // join can be evaluated on its output.
        let perfect_hash_candidate = (residual.is_none() || join_type == JoinType::Inner)
            && conditions.first().is_some_and(|condition| {
                is_perfect_hash_join_candidate(
                    join_type,
                    &hash_conditions.comparisons,
                    &condition.left.return_type,
                    right.types(),
                )
            });
        Ok(Self {
            types,
            join_type,
            condition_sides: [
                conditions
                    .iter()
                    .map(|condition| condition.left.clone())
                    .collect(),
                conditions
                    .iter()
                    .map(|condition| condition.right.clone())
                    .collect(),
            ],
            conditions,
            hash_conditions,
            residual: residual.map(|residual| Arc::from([residual])),
            lhs_output_columns,
            payload_columns,
            payload_types,
            rhs_output_columns,
            delim_types,
            single_join_error_on_multiple_rows,
            perfect_hash_candidate,
            join_filters: Vec::new(),
            dynamic_or_filter_threshold: 0,
            probe_cardinality: 0,
            children: [left, right],
        })
    }

    /// Sets the run-time filters on the probe side (DuckDB's `filter_pushdown`); the
    /// conditions are referenced by their position with equalities first. Up to
    /// `dynamic_or_filter_threshold` build rows, they include the IN list of the keys;
    /// against a probe side of `probe_cardinality` rows, a bloom filter.
    #[must_use]
    pub fn with_join_filters(
        mut self,
        join_filters: Vec<roastedduck_planner::operator::JoinFilter>,
        dynamic_or_filter_threshold: u64,
        probe_cardinality: u64,
    ) -> Self {
        self.join_filters = join_filters;
        self.dynamic_or_filter_threshold = dynamic_or_filter_threshold;
        self.probe_cardinality = probe_cardinality;
        self
    }

    /// The residual of an INNER join: a pair it rejects leaves nothing behind, so it is a
    /// filter on the output, which gathers the build columns once.
    fn output_filter(&self) -> Result<Option<FilterState>> {
        self.residual
            .as_ref()
            .filter(|_| self.join_type == JoinType::Inner)
            .map(FilterState::new)
            .transpose()
    }

    fn new_scan(&self) -> ScanStructure {
        let pair_residual = self
            .residual
            .as_ref()
            .filter(|_| self.join_type != JoinType::Inner);
        let residual = pair_residual.map(|expr| {
            let mut types: Vec<_> = self
                .lhs_output_columns
                .iter()
                .map(|&i| self.children[0].types()[i].clone())
                .collect();
            for &i in &self.rhs_output_columns {
                let ty = if i < self.conditions.len() {
                    &self.hash_conditions.types[i]
                } else {
                    &self.payload_types[i - self.conditions.len()]
                };
                types.push(ty.clone());
            }
            (ExpressionExecutor::new(Arc::clone(expr)), types)
        });
        ScanStructure::with_residual(residual)
    }

    /// `ShouldBuildBloomFilterInSink`. Ordinary in-memory joins build
    /// the selected filter later while constructing the pointer table.
    fn external_bloom(&self, ctx: &ExecutionContext) -> Option<super::BloomFilter> {
        use roastedduck_ast::ExpressionType;
        if self.join_filters.is_empty()
            || self.perfect_hash_candidate
            || self
                .hash_conditions
                .comparisons
                .iter()
                .filter(|&&cmp| {
                    matches!(
                        cmp,
                        ExpressionType::CompareEqual | ExpressionType::CompareNotDistinctFrom
                    )
                })
                .count()
                != 1
        {
            return None;
        }
        let estimate = ctx.client.estimates.get(&self.children[1]);
        if estimate > self.probe_cardinality
            || (estimate > 4_194_304
                && estimate > self.probe_cardinality / 10
                && !self
                    .join_filters
                    .iter()
                    .any(|filter| filter.build_side_has_filter))
        {
            return None;
        }
        let width = self.children[1]
            .types()
            .iter()
            .map(|ty| ty.physical_type().size() as u64)
            .fold(16_u64, u64::saturating_add);
        let budget = ctx.env.buffer_manager.max_memory();
        if !ctx.force_external() && estimate.saturating_mul(width) < budget / 4 {
            return None;
        }
        Some(super::BloomFilter::new(estimate.max(1)))
    }

    /// The payload columns to keep as dictionary indices, chosen by the first chunk of any thread
    /// (`PublishLayoutIfFirst`).
    fn build_dictionaries(
        &self,
        ctx: &ExecutionContext,
        global: &HashJoinGlobalSinkState,
        payload: &DataChunk,
    ) -> Result<Option<Arc<BuildDictionaries>>> {
        let mut chosen = global
            .build_dictionaries
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(dictionaries) = &*chosen {
            return Ok(dictionaries.clone());
        }
        let build_side = &self.children[1];
        let rows = ctx.client.estimates.get(build_side);
        let dictionaries =
            BuildDictionaries::new(&ctx.env.buffer_manager, payload.columns(), rows, |column| {
                build_side.passes_dictionary(self.payload_columns[column])
            })?;
        *chosen = Some(dictionaries.clone());
        Ok(dictionaries)
    }

    /// The key identifying this join's filters in the scans' run-time filter sets.
    fn filter_key(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    /// A hash table for this join (`InitializeHashTable`).
    fn initialize_hash_table(
        &self,
        ctx: &ExecutionContext,
        dictionaries: Option<Arc<BuildDictionaries>>,
    ) -> Result<JoinHashTable> {
        let mut table = JoinHashTable::new(
            ctx.env.buffer_manager.clone(),
            &self.hash_conditions,
            &self.payload_types,
            self.join_type,
            self.rhs_output_columns.clone(),
            self.single_join_error_on_multiple_rows,
            dictionaries,
        )?;
        if self.residual.is_some() && self.join_type != JoinType::Inner {
            // Equal keys can give different ON results, even for SEMI/ANTI.
            table.keep_duplicate_keys();
        }
        // A correlated ANY() has one condition more than correlated columns: count rows
        // and non-NULL values per correlated group.
        if self.join_type == JoinType::Mark
            && !self.delim_types.is_empty()
            && self.delim_types.len() + 1 == self.conditions.len()
        {
            table.enable_correlated_mark_join(self.delim_types.clone())?;
        } else if self.join_type == JoinType::Mark
            && self.delim_types.is_empty()
            && self.residual.is_none()
            && (self.conditions.len() > 1
                || self
                    .conditions
                    .first()
                    .is_some_and(|c| c.left.return_type.is_unnamed_struct()))
            && self
                .conditions
                .iter()
                .all(|c| c.comparison == roastedduck_ast::ExpressionType::CompareEqual)
        {
            table.enable_row_mark_join()?;
        }
        Ok(table)
    }

    fn left_expressions(&self) -> Arc<[Expression]> {
        Arc::clone(&self.condition_sides[0])
    }

    fn right_expressions(&self) -> Arc<[Expression]> {
        Arc::clone(&self.condition_sides[1])
    }

    /// The left input columns that appear in the output.
    fn lhs_output(&self, input: &DataChunk) -> DataChunk {
        let columns = self
            .lhs_output_columns
            .iter()
            .map(|&column| input.column(column).clone())
            .collect();
        DataChunk::new(columns, input.len())
    }
}

impl PhysicalOperator for PhysicalHashJoin {
    fn join_filters(&self) -> &[roastedduck_planner::operator::JoinFilter] {
        &self.join_filters
    }

    fn supports_external_input(&self) -> bool {
        true
    }
    fn passes_dictionary(&self, column: usize) -> bool {
        // Other joins add rows without a match, whose columns are not dictionaries.
        self.join_type == JoinType::Inner && column >= self.lhs_output_columns.len()
    }
    fn name(&self) -> &'static str {
        "HASH_JOIN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn preallocate_output(&self) -> bool {
        // Probe/outer results replace columns; reused gather vectors reset/grow
        // their own storage to the number of selected rows.
        false
    }
    fn as_sink(&self) -> Option<&dyn ErasedSink> {
        Some(self)
    }
    fn as_operator(&self) -> Option<&dyn ErasedOperator> {
        Some(self)
    }
    /// Always a source: RIGHT/FULL joins emit unmatched build rows, and external joins
    /// probe the rest of their partitions afterwards (DuckDB's `IsSource`).
    fn as_source(&self) -> Option<&dyn ErasedSource> {
        Some(self)
    }
    fn parallel_operator(&self) -> bool {
        true
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn parallel_source(&self) -> bool {
        true
    }
    fn source_order(&self) -> OrderPreservationType {
        OrderPreservationType::NoOrder
    }
    fn operator_order(&self) -> OrderPreservationType {
        OrderPreservationType::NoOrder
    }

    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        super::comparison_join_params_with_predicate(
            self.join_type,
            &self.conditions,
            self.residual.as_deref().and_then(<[Expression]>::first),
            estimated_cardinality,
        )
    }
}

/// The shared build state (DuckDB's `HashJoinGlobalSinkState`).
#[derive(Debug)]
pub struct HashJoinGlobalSinkState {
    /// Set only on a repeatable build during one recursive invocation.
    preserve: AtomicBool,
    /// All partitions contribute while sinking. Taken and sealed exactly
    /// once after all workers combine and before the first external round.
    sink_bloom: Option<super::BloomFilter>,
    /// The global table, finalized for probing.
    hash_table: RwLock<JoinHashTable>,
    /// The first chunk's choice of [`BuildDictionaries`] (`LayoutGate`).
    build_dictionaries: Mutex<Option<Option<Arc<BuildDictionaries>>>>,
    /// Tables built by each thread, merged when finalizing.
    local_hash_tables: Mutex<Vec<JoinHashTable>>,
    /// The range of the build keys, for the perfect hash join decision.
    key_range: Mutex<KeyRange>,
    /// The perfect hash table, used instead of the hash table's pointer table when the
    /// build keys allow it (`perfect_join_executor`); released with the table once the
    /// probe is done.
    perfect_join_executor: RwLock<Option<PerfectHashJoinExecutor>>,
    /// The range of the build keys of each join filter.
    filter_ranges: Mutex<Vec<KeyMinMax>>,
    /// The parallel finalize of the pointer table, after `finalize`.
    table_finalize: TableFinalize,
    /// Whether the build side does not fit in memory: its partitions are built and probed
    /// in rounds (DuckDB's `external`).
    external: AtomicBool,
    /// The join's share of memory, negotiated with the other operators of the query
    /// (`temporary_memory_state`).
    temporary_memory: TemporaryMemoryState,
    memory_context: TemporaryMemoryContext,
    /// The memory the probe side needs to spill its rows (`probe_side_requirement`).
    probe_side_requirement: usize,
    /// Whether one partition of an external build holds so much of it that a frequent key
    /// must be the reason (`KeysAreSkewed`).
    keys_are_skewed: bool,
    /// Probe rows of partitions not built yet, for external joins (`probe_spill`).
    probe_spill: OnceLock<ProbeSpill>,
    /// Logs the join's events, if the query logs them.
    logger: Option<roastedduck_function::logging::OperatorLogger>,
    /// Logs the probe matches when the state goes away, as DuckDB's destructor does: by
    /// then the operator's virtual `ParamsToString` is its base class's, without
    /// parameters.
    drop_logger: Option<roastedduck_function::logging::OperatorLogger>,
}

impl HashJoinGlobalSinkState {
    pub(crate) fn preserve_for_recursion(&self) {
        self.preserve.store(true, Ordering::Release);
    }

    pub(crate) fn reusable(&self) -> bool {
        self.preserve.load(Ordering::Acquire) && !self.external.load(Ordering::Acquire)
    }
}

impl Drop for HashJoinGlobalSinkState {
    fn drop(&mut self) {
        if let Some(logger) = &self.drop_logger {
            let matches = self
                .hash_table
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .total_probe_matches();
            let _ = logger.log(
                "PhysicalHashJoin",
                "GetData",
                &[("total_probe_matches", matches.to_string())],
            );
        }
    }
}

/// The stages of building the pointer table in parallel (DuckDB's
/// `HashJoinTableInitEvent` and `HashJoinFinalizeEvent`).
#[derive(Debug, Default)]
struct TableFinalize {
    /// The stage whose tasks are running.
    stage: AtomicUsize,
    /// How many tasks each stage has.
    tasks: AtomicUsize,
    /// The chunks every insert task takes.
    insert_tasks: Mutex<Vec<std::ops::Range<usize>>>,
    /// Whether an insert task created a chain longer than one entry.
    chains_longer_than_one: std::sync::atomic::AtomicBool,
    /// The join filters to push bloom and prefix-range filters into once the table is
    /// complete.
    bloom_targets: Mutex<DeferredJoinFilters>,
}

impl TableFinalize {
    const NONE: usize = 0;
    const INITIALIZE: usize = 1;
    const INSERT: usize = 2;
    const DONE: usize = 3;
}

/// Pointer table entries one initialization task clears.
const ENTRIES_PER_INIT_TASK: usize = 1 << 20;
/// Below this many rows the table is built by one task, so chains keep their order
/// (DuckDB's `PARALLEL_CONSTRUCT_THRESHOLD`).
const PARALLEL_CONSTRUCT_THRESHOLD: usize = 1_048_576;
/// The largest share of an external build one partition may have before one thread builds
/// its pointer tables (DuckDB's `SKEW_SINGLE_THREADED_THRESHOLD`).
const SKEW_SINGLE_THREADED_THRESHOLD: f64 = 0.33;

/// One thread's build state (DuckDB's `HashJoinLocalSinkState`).
#[derive(Debug)]
pub struct HashJoinLocalSinkState {
    join_key_executor: ExpressionExecutor,
    hash_table: JoinHashTable,
    /// Whether no chunk arrived yet, on which the table's layout depends.
    is_empty: bool,
    append_state: PartitionedAppendState,
    key_range: KeyRange,
    filter_ranges: Vec<KeyMinMax>,
}

impl Sink for PhysicalHashJoin {
    type Global = HashJoinGlobalSinkState;
    type Local = HashJoinLocalSinkState;

    fn global_sink_state(&self, ctx: &ExecutionContext) -> Result<HashJoinGlobalSinkState> {
        clear_join_filters(&self.join_filters, self.filter_key());
        let memory_context = ctx.env.buffer_manager.temporary_memory_context(
            ctx.env.threads().max(1) as u64,
            1,
            ctx.force_external(),
        );
        let logger = ctx.operator_logger(self);
        let drop_logger = roastedduck_function::logging::OperatorLogger::new(
            ctx.client.logger.clone(),
            self.name(),
            Vec::new,
        );
        let mut hash_table = self.initialize_hash_table(ctx, None)?;
        hash_table.set_logger(logger.clone());
        Ok(HashJoinGlobalSinkState {
            sink_bloom: self.external_bloom(ctx),
            logger,
            drop_logger,
            hash_table: RwLock::new(hash_table),
            build_dictionaries: Mutex::default(),
            local_hash_tables: Mutex::default(),
            key_range: Mutex::default(),
            perfect_join_executor: RwLock::new(None),
            filter_ranges: Mutex::new(vec![KeyMinMax::default(); self.join_filters.len()]),
            table_finalize: TableFinalize::default(),
            preserve: AtomicBool::new(false),
            external: AtomicBool::new(false),
            temporary_memory: ctx
                .env
                .buffer_manager
                .temporary_memory_manager()
                .register(&memory_context),
            memory_context,
            probe_side_requirement: 0,
            keys_are_skewed: false,
            probe_spill: OnceLock::new(),
        })
    }

    fn local_sink_state(
        &self,
        ctx: &ExecutionContext,
        _: &HashJoinGlobalSinkState,
    ) -> Result<HashJoinLocalSinkState> {
        let mut hash_table = self.initialize_hash_table(ctx, None)?;
        let append_state = hash_table.initialize_append_state();
        Ok(HashJoinLocalSinkState {
            join_key_executor: ExpressionExecutor::new(self.right_expressions()),
            hash_table,
            is_empty: true,
            append_state,
            key_range: KeyRange::default(),
            filter_ranges: vec![KeyMinMax::default(); self.join_filters.len()],
        })
    }

    fn sink(
        &self,
        ctx: &ExecutionContext,
        chunk: &DataChunk,
        global: &HashJoinGlobalSinkState,
        local: &mut HashJoinLocalSinkState,
    ) -> Result<SinkResult> {
        if chunk.is_empty() {
            return Ok(SinkResult::NeedMoreInput);
        }
        let mut keys = DataChunk::default();
        local.join_key_executor.execute(chunk, &mut keys)?;
        flatten_sequences(&mut keys);
        if self.perfect_hash_candidate {
            local.key_range.update(keys.column(0), keys.len());
        }
        for (filter, range) in self.join_filters.iter().zip(&mut local.filter_ranges) {
            if filter.condition < keys.column_count() {
                range.update(keys.column(filter.condition), keys.len());
            }
        }
        let mut payload = DataChunk::new(
            self.payload_columns
                .iter()
                .map(|&column| chunk.column(column).clone())
                .collect(),
            chunk.len(),
        );
        flatten_sequences(&mut payload);
        if local.is_empty {
            local.is_empty = false;
            if let Some(dictionaries) = self.build_dictionaries(ctx, global, &payload)? {
                local.hash_table = self.initialize_hash_table(ctx, Some(dictionaries))?;
                local.append_state = local.hash_table.initialize_append_state();
            }
        }
        local.hash_table.build_with_filter(
            &mut local.append_state,
            &keys,
            &payload,
            global.sink_bloom.as_ref(),
        )?;
        Ok(SinkResult::NeedMoreInput)
    }

    fn combine(
        &self,
        _: &ExecutionContext,
        global: &HashJoinGlobalSinkState,
        mut local: HashJoinLocalSinkState,
    ) -> Result<()> {
        local
            .hash_table
            .sink_collection_mut()
            .flush_append_state(&mut local.append_state);
        global
            .key_range
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .merge(local.key_range);
        if !self.join_filters.is_empty() {
            let mut ranges = global
                .filter_ranges
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for (range, local) in ranges.iter_mut().zip(local.filter_ranges) {
                range.merge(local);
            }
        }
        if !local.is_empty {
            global
                .local_hash_tables
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(local.hash_table);
        }
        Ok(())
    }

    fn finalize(&self, ctx: &ExecutionContext, global: &mut HashJoinGlobalSinkState) -> Result<SinkFinalize> {
        let locals = std::mem::take(
            global
                .local_hash_tables
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        let dictionaries = global
            .build_dictionaries
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(Some(dictionaries)) = dictionaries.take() {
            let mut hash_table = self.initialize_hash_table(ctx, Some(dictionaries))?;
            hash_table.set_logger(global.logger.clone());
            *global
                .hash_table
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner) = hash_table;
        }
        let external = self.prepare_external(ctx, global, &locals)?;
        if let Some(logger) = &global.logger {
            logger.log(
                "PhysicalHashJoin",
                "Finalize",
                &[("external", u8::from(external).to_string())],
            )?;
        }
        if external {
            return self.finalize_external(ctx, global, locals);
        }
        let table = global
            .hash_table
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        for local in locals {
            table.merge(local)?;
        }
        table.unpartition()?;
        if table.count() > 0 && self.perfect_hash_candidate {
            let range = *global.key_range.get_mut().unwrap_or_else(PoisonError::into_inner);
            let rhs_types = &self.types[self.lhs_output_columns.len()..];
            *global
                .perfect_join_executor
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner) =
                PerfectHashJoinExecutor::try_build(table, range, rhs_types)?;
        }
        let mut deferred = DeferredJoinFilters::default();
        if !self.join_filters.is_empty() && table.count() > 0 {
            deferred = self.make_filters(
                table,
                global
                    .filter_ranges
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner),
                global
                    .perfect_join_executor
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref(),
                global.logger.as_ref(),
                false,
            )?;
            table.set_build_bloom_filter(!deferred.bloom_targets.is_empty());
        }
        let count = table.count();
        if count > 0
            && global
                .perfect_join_executor
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        {
            // The pointer table is cleared and filled by finalize tasks
            // (`ScheduleFinalize`), which also fill the prefix-range filter.
            table.allocate_pointer_table()?;
            table.set_prefix_range_build(
                deferred
                    .prefix_range
                    .as_ref()
                    .map(|build| (Arc::clone(&build.filter), build.condition, build.key_type.clone())),
            );
            *global
                .table_finalize
                .bloom_targets
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner) = deferred;
            global
                .table_finalize
                .stage
                .store(TableFinalize::NONE, Ordering::Relaxed);
        } else {
            global
                .table_finalize
                .stage
                .store(TableFinalize::DONE, Ordering::Relaxed);
            table.mark_finalized();
            if let Some(build) = &deferred.prefix_range {
                fill_prefix_range_filter(table, build)?;
            }
            self.push_deferred_filters(table.bloom_filter(), deferred, global.logger.as_ref())?;
        }
        if count == 0 && empty_result_if_rhs_is_empty(self.join_type) {
            return Ok(SinkFinalize::NoOutputPossible);
        }
        Ok(SinkFinalize::Ready)
    }

    /// The parallel stages of the pointer table: clear it in ranges of entries, then
    /// insert the rows in ranges of chunks (DuckDB's `HashJoinTableInitEvent` and
    /// `HashJoinFinalizeEvent`); then mark the table finalized.
    fn finalize_tasks(&self, ctx: &ExecutionContext, global: &HashJoinGlobalSinkState) -> Result<usize> {
        let finalize = &global.table_finalize;
        let threads = ctx.env.threads().max(1);
        let (next, tasks) = match finalize.stage.load(Ordering::Acquire) {
            TableFinalize::NONE => {
                let capacity = global
                    .hash_table
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .capacity();
                (
                    TableFinalize::INITIALIZE,
                    capacity.div_ceil(ENTRIES_PER_INIT_TASK).clamp(1, threads),
                )
            }
            TableFinalize::INITIALIZE => {
                let table = global.hash_table.read().unwrap_or_else(PoisonError::into_inner);
                // `verify_parallelism` finalizes in parallel whatever the size.
                let parallel = threads > 1
                    && (table.count() >= PARALLEL_CONSTRUCT_THRESHOLD || ctx.verify_parallelism());
                let tasks = if parallel {
                    table.insert_tasks(threads)
                } else {
                    std::iter::once(0..table.data_collection().chunk_count()).collect()
                };
                let count = tasks.len();
                *finalize
                    .insert_tasks
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = tasks;
                (TableFinalize::INSERT, count)
            }
            TableFinalize::INSERT => {
                let mut table = global.hash_table.write().unwrap_or_else(PoisonError::into_inner);
                table.finish_parallel_finalize(finalize.chains_longer_than_one.load(Ordering::Acquire));
                table.mark_finalized();
                let probe_rows = ctx.client.estimates.get(&self.children[0]);
                let build_types = self
                    .types
                    .get(self.lhs_output_columns.len()..)
                    .unwrap_or_default();
                table.prepare_output_dictionaries(build_types, probe_rows)?;
                table.set_prefix_range_build(None);
                let deferred = std::mem::take(
                    &mut *finalize
                        .bloom_targets
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner),
                );
                if let Some(build) = &deferred.prefix_range {
                    // Every insert task set its keys' buckets (`MergeBuildState`).
                    build.filter.seal();
                }
                table.seal_bloom_filter();
                self.push_deferred_filters(table.bloom_filter(), deferred, global.logger.as_ref())?;
                (TableFinalize::DONE, 0)
            }
            _ => return Ok(0),
        };
        finalize.tasks.store(tasks, Ordering::Release);
        finalize.stage.store(next, Ordering::Release);
        Ok(tasks)
    }

    fn execute_finalize_task(
        &self,
        _: &ExecutionContext,
        global: &HashJoinGlobalSinkState,
        task: usize,
    ) -> Result<()> {
        let finalize = &global.table_finalize;
        let tasks = finalize.tasks.load(Ordering::Acquire).max(1);
        let table = global.hash_table.read().unwrap_or_else(PoisonError::into_inner);
        match finalize.stage.load(Ordering::Acquire) {
            TableFinalize::INITIALIZE => {
                let per_task = table.capacity().div_ceil(tasks);
                table.initialize_pointer_table(task * per_task, (task + 1) * per_task);
            }
            TableFinalize::INSERT => {
                let chunks = finalize
                    .insert_tasks
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)[task]
                    .clone();
                if table.insert_chunks(chunks, tasks > 1)? {
                    finalize.chains_longer_than_one.store(true, Ordering::Release);
                }
            }
            stage => {
                return Err(Error::internal(format!(
                    "hash join finalize task in stage {stage}"
                )));
            }
        }
        Ok(())
    }
}

impl PhysicalHashJoin {
    fn probe_spill_types(&self) -> Vec<LogicalType> {
        // Even a zero-column probe stores its hash for repartitioning.
        let mut types = self.children[0].types().to_vec();
        types.push(LogicalType::UBIGINT);
        types
    }

    /// The memory a thread needs to spill probe rows over the partitions of `radix_bits`
    /// bits (`GetPartitioningSpaceRequirement`).
    fn partitioning_space_requirement(&self, ctx: &ExecutionContext, radix_bits: usize) -> Result<usize> {
        let layout = TupleDataLayout::new(self.probe_spill_types(), ValidityType::CanHaveNull)?;
        let tuple_width = layout.row_width();
        if tuple_width == 0 {
            return Err(Error::internal(
                "GetPartitioningSpaceRequirement: tuple width should not be 0",
            ));
        }
        let buffer_manager = &ctx.env.buffer_manager;
        let tuples_per_block = (buffer_manager.block_size() / tuple_width).max(1);
        let mut blocks_per_chunk = (STANDARD_VECTOR_SIZE + tuples_per_block) / tuples_per_block + 1;
        if !layout.all_constant() {
            blocks_per_chunk += 2;
        }
        let size_per_partition = blocks_per_chunk * buffer_manager.block_alloc_size();
        Ok(ctx.env.threads().max(1)
            * RadixPartitioning::number_of_partitions(radix_bits)
            * size_per_partition)
    }

    /// Sizes the build side and negotiates the join's memory; returns whether the join
    /// must go external (DuckDB's `PrepareFinalize` and the start of `Finalize`).
    fn prepare_external(
        &self,
        ctx: &ExecutionContext,
        global: &mut HashJoinGlobalSinkState,
        locals: &[JoinHashTable],
    ) -> Result<bool> {
        let table = global
            .hash_table
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let (total_size, max_partition_size, max_partition_count) = table.total_size_of(locals);
        let probe_side_requirement = self.partitioning_space_requirement(ctx, table.radix_bits())?;
        let max_partition_ht_size = max_partition_size + table.pointer_table_size(max_partition_count);
        let memory = &global.temporary_memory;
        memory.set_minimum_reservation((max_partition_ht_size + probe_side_requirement) as u64);
        let probe_layout =
            TupleDataLayout::new(self.children[0].types().to_vec(), ValidityType::CanHaveNull)?;
        memory.set_materialization_penalty(probe_layout.row_width() as u64);
        memory.set_remaining_size(total_size as u64);
        memory.update_reservation(&global.memory_context);
        global.probe_side_requirement = probe_side_requirement;
        if memory.reservation() >= total_size as u64 {
            return Ok(false);
        }
        // External joins use a lower load factor, which may make the table fit after all.
        table.load_factor = JoinHashTable::EXTERNAL_LOAD_FACTOR;
        let (total_size, _, _) = table.total_size_of(locals);
        if (total_size as u64) < memory.reservation() {
            memory.set_minimum_reservation(total_size as u64);
            memory.set_remaining_size_and_update_reservation(&global.memory_context, total_size as u64);
            return Ok(false);
        }
        Ok(true)
    }

    fn make_filters(
        &self,
        table: &JoinHashTable,
        ranges: &[KeyMinMax],
        perfect: Option<&PerfectHashJoinExecutor>,
        logger: Option<&roastedduck_function::logging::OperatorLogger>,
        external: bool,
    ) -> Result<DeferredJoinFilters> {
        let key_column_name = self
            .conditions
            .first()
            .map(|condition| condition.right.name())
            .unwrap_or_default();
        let key_types: Vec<_> = self
            .conditions
            .iter()
            .map(|c| c.right.return_type.clone())
            .collect();
        let probe_types: Vec<_> = self
            .conditions
            .iter()
            .map(|c| c.left.return_type.clone())
            .collect();
        set_join_filters(&JoinFilterInput {
            key: self.filter_key(),
            logger,
            filters: &self.join_filters,
            ranges,
            comparisons: &self.hash_conditions.comparisons,
            key_types: &key_types,
            probe_types: &probe_types,
            table: Some(table),
            external,
            in_filter_threshold: self.dynamic_or_filter_threshold,
            probe_cardinality: self.probe_cardinality,
            perfect_key_slots: perfect.map(PerfectHashJoinExecutor::key_slots),
            key_column_name: &key_column_name,
        })
    }

    /// Finalizes an external join: repartitions the build side if its largest partition
    /// does not fit, then puts the first partitions that fit into the table and schedules
    /// building it; the probe spills the other partitions' rows (DuckDB's external
    /// `Finalize` and `HashJoinRepartitionEvent`).
    fn finalize_external(
        &self,
        ctx: &ExecutionContext,
        global: &mut HashJoinGlobalSinkState,
        locals: Vec<JoinHashTable>,
    ) -> Result<SinkFinalize> {
        global.external.store(true, Ordering::Release);
        *global
            .perfect_join_executor
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let table = global
            .hash_table
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let (total_size, max_partition_size, max_partition_count) = table.total_size_of(&locals);
        let max_partition_ht_size = max_partition_size + table.pointer_table_size(max_partition_count);
        // No point in repartitioning if one partition holds almost everything.
        let skew = |partition_size: usize, total: usize| partition_size as f64 / total as f64;
        let very_very_skewed = skew(max_partition_ht_size, total_size) >= 0.8;
        global.keys_are_skewed = skew(max_partition_ht_size, total_size) > SKEW_SINGLE_THREADED_THRESHOLD;
        let reservation = usize::try_from(global.temporary_memory.reservation()).unwrap_or(usize::MAX);
        if !very_very_skewed && max_partition_ht_size + global.probe_side_requirement > reservation {
            let radix_bits_before = table.radix_bits();
            table.set_repartition_radix_bits(reservation, max_partition_size, max_partition_count)?;
            if let Some(logger) = &global.logger {
                logger.log(
                    "PhysicalHashJoin",
                    "Repartition",
                    &[
                        (
                            "partitions_before",
                            RadixPartitioning::number_of_partitions(radix_bits_before).to_string(),
                        ),
                        (
                            "partitions_after",
                            RadixPartitioning::number_of_partitions(table.radix_bits()).to_string(),
                        ),
                    ],
                )?;
            }
            for local in locals {
                local.repartition_into(table)?;
            }
            let sizes = table
                .sink_collection()
                .partitions()
                .iter()
                .map(TupleDataCollection::size_in_bytes);
            let counts = table
                .sink_collection()
                .partitions()
                .iter()
                .map(TupleDataCollection::count);
            let (sizes, counts): (Vec<usize>, Vec<usize>) = (sizes.collect(), counts.collect());
            let (total_size, max_partition_size, max_partition_count) = table.total_size(&sizes, &counts);
            global.keys_are_skewed = skew(
                max_partition_size + table.pointer_table_size(max_partition_count),
                total_size,
            ) > SKEW_SINGLE_THREADED_THRESHOLD;
            global.probe_side_requirement = self.partitioning_space_requirement(ctx, table.radix_bits())?;
            let memory = &global.temporary_memory;
            memory.set_minimum_reservation(
                (max_partition_size
                    + table.pointer_table_size(max_partition_count)
                    + global.probe_side_requirement) as u64,
            );
            memory.set_remaining_size_and_update_reservation(
                &global.memory_context,
                (total_size + global.probe_side_requirement) as u64,
            );
        } else {
            for local in locals {
                table.merge(local)?;
            }
        }
        if !self.join_filters.is_empty() && table.sink_collection().count() > 0 {
            let filters = self.make_filters(
                table,
                global
                    .filter_ranges
                    .get_mut()
                    .unwrap_or_else(PoisonError::into_inner),
                None,
                global.logger.as_ref(),
                true,
            )?;
            let bloom = global
                .sink_bloom
                .take()
                .filter(|_| !filters.bloom_targets.is_empty())
                .and_then(|mut filter| filter.seal().then(|| Arc::new(filter)));
            self.push_deferred_filters(bloom.as_ref(), filters, global.logger.as_ref())?;
        }
        let budget = usize::try_from(global.temporary_memory.reservation())
            .unwrap_or(usize::MAX)
            .saturating_sub(global.probe_side_requirement);
        table.prepare_external_finalize(budget)?;
        let spill = ProbeSpill::new(
            ctx.env.buffer_manager.clone(),
            self.probe_spill_types(),
            table.radix_bits(),
        )?;
        global
            .probe_spill
            .set(spill)
            .map_err(|_| Error::internal("hash join probe spill initialized twice"))?;
        // The first round's table is built by the finalize tasks (`ScheduleFinalize`).
        if table.count() > 0 {
            table.allocate_pointer_table()?;
            global
                .table_finalize
                .stage
                .store(TableFinalize::NONE, Ordering::Relaxed);
        } else {
            table.mark_finalized();
            global
                .table_finalize
                .stage
                .store(TableFinalize::DONE, Ordering::Relaxed);
        }
        Ok(SinkFinalize::Ready)
    }

    /// Pushes the build side's bloom filter into the probe side's scans, once every row is
    /// in the table (DuckDB pushes them in `HashJoinFinalizeEvent::FinishEvent`).
    fn push_deferred_filters(
        &self,
        bloom: Option<&Arc<super::BloomFilter>>,
        deferred: DeferredJoinFilters,
        logger: Option<&roastedduck_function::logging::OperatorLogger>,
    ) -> Result<()> {
        let key_column_name = self
            .conditions
            .first()
            .map(|condition| condition.right.name())
            .unwrap_or_default();
        if let Some(build) = &deferred.prefix_range {
            // DuckDB's `PublishDeferredRuntimeFilters` for `PREFIX_RANGE`.
            for &(filter, target) in &build.targets {
                if let Some(target) = self
                    .join_filters
                    .get(filter)
                    .and_then(|filter| filter.targets.get(target))
                {
                    push_prefix_range_filter(target, self.filter_key(), &build.filter, &key_column_name);
                    super::join_filter::log_publication(logger, target, "PREFIX_RANGE")?;
                }
            }
        }
        if let Some(bloom_filter) = bloom {
            for (filter, target) in deferred.bloom_targets {
                if let Some(target) = self
                    .join_filters
                    .get(filter)
                    .and_then(|filter| filter.targets.get(target))
                {
                    push_bloom_filter(target, self.filter_key(), bloom_filter, &key_column_name);
                    super::join_filter::log_publication(logger, target, "BLOOM_FILTER")?;
                }
            }
        }
        Ok(())
    }
}

impl PhysicalHashJoin {
    /// Probes the input rows of the partitions built in this round and spills the others
    /// (`ProbeAndSpill`).
    fn probe_and_spill(
        global: &HashJoinGlobalSinkState,
        table: &JoinHashTable,
        input: &DataChunk,
        state: &mut HashJoinProbeState,
    ) -> Result<()> {
        if state.spill.is_none() {
            let probe_spill = global
                .probe_spill
                .get()
                .ok_or_else(|| Error::internal("external hash join without a probe spill"))?;
            state.spill = Some(probe_spill.register_thread()?);
        }
        let spill = state
            .spill
            .as_ref()
            .ok_or_else(|| Error::internal("external hash join probe without a spill"))?;
        let hashes = table.hash_probe_keys(&state.join_keys)?;
        let (probe_now, spill_rows): (Vec<u32>, Vec<u32>) = {
            let unified = hashes.unified::<u64>();
            (0..input.len() as u32).partition(|&row| {
                table.hash_in_current_partitions(unified.values[unified.slot(row as usize)])
            })
        };
        let slice = |chunk: &DataChunk, rows: &[u32]| {
            let sel = roastedduck_types::SelectionVector::new(rows.to_vec());
            DataChunk::new(Vector::slice_all(chunk.columns(), &sel), rows.len())
        };
        if !spill_rows.is_empty() {
            let mut columns = input.columns().to_vec();
            columns.push(hashes.clone());
            let spilled = slice(&DataChunk::new(columns, input.len()), &spill_rows);
            spill
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .append(&spilled)?;
        }
        let probe_input = slice(input, &probe_now);
        state.join_keys = slice(&state.join_keys, &probe_now);
        let probe_hashes = hashes.slice(&roastedduck_types::SelectionVector::new(probe_now));
        table.probe(
            &mut state.scan_structure,
            &state.join_keys,
            &mut state.probe_state,
            Some(&probe_hashes),
        )?;
        state.probe_input = Some(probe_input);
        Ok(())
    }
}

/// One thread's probe state (DuckDB's `HashJoinOperatorState`).
#[derive(Debug)]
pub struct HashJoinProbeState {
    probe_executor: ExpressionExecutor,
    join_keys: DataChunk,
    output_filter: Option<FilterState>,
    scan_structure: ScanStructure,
    probe_state: ProbeState,
    perfect_hash_join_state: PerfectHashJoinState,
    /// External joins: this thread's spilled probe rows (`spill_state`).
    spill: Option<Arc<Mutex<LocalProbeSpill>>>,
    /// External joins: the input rows probed in this round, while the scan structure
    /// walks them.
    probe_input: Option<DataChunk>,
}

impl Operator for PhysicalHashJoin {
    type Global = SinkState;
    type Local = HashJoinProbeState;

    fn combines_small_chunks(&self) -> bool {
        true
    }

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<SinkState> {
        Err(Error::internal("hash join probe requires its sink state"))
    }

    fn global_operator_state_with_sink(
        &self,
        _: &ExecutionContext,
        sink: Option<&SinkState>,
    ) -> Result<SinkState> {
        sink.map(Arc::clone)
            .ok_or_else(|| Error::internal("hash join probe requires its sink state"))
    }

    fn local_operator_state(&self, _: &ExecutionContext, _: &SinkState) -> Result<HashJoinProbeState> {
        Ok(HashJoinProbeState {
            probe_executor: ExpressionExecutor::new(self.left_expressions()),
            join_keys: DataChunk::default(),
            output_filter: self.output_filter()?,
            scan_structure: self.new_scan(),
            probe_state: ProbeState::default(),
            perfect_hash_join_state: PerfectHashJoinState::default(),
            spill: None,
            probe_input: None,
        })
    }

    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        sink: &SinkState,
        state: &mut HashJoinProbeState,
    ) -> Result<OperatorResult> {
        let global = super::sink_state::<HashJoinGlobalSinkState>(sink, "hash join")?;
        let table = global.hash_table.read().unwrap_or_else(PoisonError::into_inner);
        if table.count() == 0 {
            if let Some(rows) = &table.mark_rows {
                state.probe_executor.execute(input, &mut state.join_keys)?;
                flatten_sequences(&mut state.join_keys);
                rows.construct_result(&state.join_keys, &self.lhs_output(input), None, output)?;
                return Ok(OperatorResult::NeedMoreInput);
            }
            if empty_result_if_rhs_is_empty(self.join_type) {
                return Ok(OperatorResult::Finished);
            }
            let lhs_output = self.lhs_output(input);
            let right_types = &self.types[self.lhs_output_columns.len().min(self.types.len())..];
            construct_empty_join_result(self.join_type, table.has_null, &lhs_output, right_types, output)?;
            return Ok(OperatorResult::NeedMoreInput);
        }
        let perfect = global
            .perfect_join_executor
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(perfect) = perfect.as_ref() {
            state.probe_executor.execute(input, &mut state.join_keys)?;
            flatten_sequences(&mut state.join_keys);
            let lhs_output = self.lhs_output(input);
            perfect.probe(
                &state.join_keys,
                &lhs_output,
                &mut state.perfect_hash_join_state,
                output,
            )?;
            filter_output(&mut state.output_filter, output)?;
            return Ok(OperatorResult::NeedMoreInput);
        }
        let external = global.external.load(Ordering::Acquire);
        if state.scan_structure.is_null {
            state.probe_executor.execute(input, &mut state.join_keys)?;
            flatten_sequences(&mut state.join_keys);
            if external {
                Self::probe_and_spill(global, &table, input, state)?;
            } else {
                table.probe(
                    &mut state.scan_structure,
                    &state.join_keys,
                    &mut state.probe_state,
                    None,
                )?;
            }
        }
        let lhs_output = self.lhs_output(state.probe_input.as_ref().filter(|_| external).unwrap_or(input));
        state
            .scan_structure
            .next(&table, &state.join_keys, &lhs_output, &self.types, output)?;
        if state.scan_structure.pointers_exhausted() && output.is_empty() {
            state.scan_structure.is_null = true;
            return Ok(OperatorResult::NeedMoreInput);
        }
        filter_output(&mut state.output_filter, output)?;
        Ok(OperatorResult::HaveMoreOutput)
    }
}

/// Removes the pairs the residual of an INNER join rejects from its output.
fn filter_output(filter: &mut Option<FilterState>, output: &mut DataChunk) -> Result<()> {
    match filter {
        Some(filter) if !output.is_empty() => filter.apply(&std::mem::take(output), output),
        _ => Ok(()),
    }
}
