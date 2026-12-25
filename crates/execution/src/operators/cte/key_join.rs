//! Read-only joins against a USING KEY recursive table. A full-key lookup
//! uses the same index as insertion. Subsets share one index per ordered
//! set of key ordinals, extended only when a new complete key appears.

use roastedduck_row::hash::hash_columns;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::Instant;

use roastedduck_ast::{ExpressionType, JoinType};
use roastedduck_common::tree_renderer::RenderParams;
use roastedduck_common::{Error, Result};
use roastedduck_planner::Expression;
use roastedduck_planner::operator::LogicalComparisonJoin;
use roastedduck_types::{DataChunk, LogicalType, STANDARD_VECTOR_SIZE, SelectionVector, Value, Vector};

use super::{PhysicalCteScan, RecursiveKeys};
use crate::operator::{ErasedOperator, PhysicalOperator, PhysicalRef, set_estimated_cardinality};
use crate::plan_generator::collated_reference;
use crate::{ExecutionContext, ExpressionExecutor, Operator, OperatorResult};

/// Values use structural equality for plan identity. A group instead
/// uses SQL NOT DISTINCT, including for signed zero, NaN and nested
/// fields. Use the same vector hashes on both sides of the lookup.
#[derive(Debug)]
struct Key {
    hash: u64,
    values: Vec<Value>,
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.values.len() == other.values.len()
            && self
                .values
                .iter()
                .zip(&other.values)
                .all(|(a, b)| a.compare_not_distinct(b) == Some(std::cmp::Ordering::Equal))
    }
}

impl Eq for Key {}

impl Hash for Key {
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(self.hash);
    }
}

fn keys_for(columns: &[&Vector], count: usize) -> Result<Vec<Key>> {
    if count == 0 {
        return Ok(Vec::new());
    }
    let hashes = hash_columns(columns, count)?;
    let hashes = hashes.unified::<u64>();
    (0..count)
        .map(|row| {
            Ok(Key {
                hash: hashes
                    .get(row)
                    .ok_or_else(|| Error::internal("Missing recursive key hash"))?,
                values: columns.iter().map(|column| column.get_value(row)).collect(),
            })
        })
        .collect()
}

#[derive(Debug, Default)]
pub(crate) struct ProbeMetrics {
    pub(super) enabled: bool,
    pub(crate) direct_probe_rows: AtomicU64,
    pub(crate) direct_probe_matches: AtomicU64,
    pub(crate) partial_probe_chain_visits: AtomicU64,
    pub(crate) recurring_scan_rows: AtomicU64,
    pub(crate) partial_index_rows: AtomicU64,
    pub(crate) partial_index_bytes: AtomicU64,
    pub(crate) direct_probe_lookup_work_ns: AtomicU64,
    pub(crate) direct_probe_key_gather_work_ns: AtomicU64,
    pub(crate) direct_probe_payload_finalize_work_ns: AtomicU64,
    pub(crate) partial_index_maintenance_work_ns: AtomicU64,
    pub(crate) recurring_scan_work_ns: AtomicU64,
}

impl ProbeMetrics {
    fn timer(&self) -> Option<Instant> {
        self.enabled.then(Instant::now)
    }

    pub(super) fn record_scan(&self, rows: usize, start: Instant) {
        self.recurring_scan_rows.fetch_add(rows as u64, Ordering::Relaxed);
        self.recurring_scan_work_ns
            .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
    }
}

#[derive(Debug, Default)]
pub(super) struct IndexedRows {
    pub(super) metrics: ProbeMetrics,
    index: HashMap<Key, usize>,
    pub(super) rows: Vec<Vec<Value>>,
    subsets: Vec<PartialIndex>,
}

#[derive(Debug)]
struct PartialIndex {
    positions: Vec<usize>,
    slots: HashMap<Key, Vec<usize>>,
}

impl IndexedRows {
    pub(super) fn new(lookup: Option<&RecurringLookup>) -> Self {
        let mut result = Self::default();
        if let Some(lookup) = lookup {
            let specs = lookup.specs.lock().unwrap_or_else(PoisonError::into_inner);
            result.subsets = specs
                .iter()
                .map(|positions| PartialIndex {
                    positions: positions.clone(),
                    slots: HashMap::new(),
                })
                .collect();
        }
        result
    }

    /// Index a new group once. Its slot survives further updates and
    /// hash table resizes, including growth in later iterations.
    pub(super) fn assign_slots(&mut self, keys: &DataChunk) -> Result<Vec<usize>> {
        let columns: Vec<_> = keys.columns().iter().collect();
        let mut slots = Vec::with_capacity(keys.len());
        let mut added = Vec::new();
        for (row, key) in keys_for(&columns, keys.len())?.into_iter().enumerate() {
            let next = self.index.len();
            let slot = self.index.entry(key).or_insert_with(|| {
                added.push((row, next));
                next
            });
            slots.push(*slot);
        }
        if !added.is_empty() && !self.subsets.is_empty() {
            let start = self.metrics.timer();
            let selection =
                SelectionVector::new(added.iter().map(|&(row, _)| row as u32).collect::<Vec<_>>());
            for subset in &mut self.subsets {
                let values: Vec<_> = subset
                    .positions
                    .iter()
                    .map(|&i| columns[i].slice(&selection))
                    .collect();
                let partial = keys_for(&values.iter().collect::<Vec<_>>(), added.len())?;
                for (key, &(_, slot)) in partial.into_iter().zip(&added) {
                    subset.slots.entry(key).or_default().push(slot);
                }
            }
            if let Some(start) = start {
                self.metrics
                    .partial_index_maintenance_work_ns
                    .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
        Ok(slots)
    }

    /// Estimate retained index storage separately from the shared rows.
    pub(super) fn finish_metrics(&self) {
        if !self.metrics.enabled {
            return;
        }
        let mut bytes = 0;
        let mut rows = 0;
        for subset in &self.subsets {
            bytes += subset.slots.capacity() * std::mem::size_of::<(Key, Vec<usize>)>();
            for (key, slots) in &subset.slots {
                bytes += key.values.capacity() * std::mem::size_of::<Value>()
                    + slots.capacity() * std::mem::size_of::<usize>();
                rows += slots.len();
            }
        }
        self.metrics
            .partial_index_bytes
            .store(bytes as u64, Ordering::Relaxed);
        self.metrics
            .partial_index_rows
            .store(rows as u64, Ordering::Relaxed);
    }

    fn matches(&self, key: &Key, subset: Option<usize>) -> &[usize] {
        match subset {
            Some(i) => self.subsets[i].slots.get(key).map_or(&[], Vec::as_slice),
            None => self.index.get(key).map_or(&[], std::slice::from_ref),
        }
    }
}

#[derive(Debug)]
pub(super) struct RecurringLookup {
    columns: Vec<usize>,
    keys: Vec<Expression>,
    specs: Mutex<Vec<Vec<usize>>>,
    frozen: RwLock<IndexedRows>,
}

impl RecurringLookup {
    pub(super) fn record_scan(&self, count: usize, start: Instant) {
        self.frozen
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .metrics
            .record_scan(count, start);
    }

    pub(super) fn new(plan: &RecursiveKeys) -> Self {
        Self {
            columns: plan.columns.clone(),
            keys: plan.keys.clone(),
            specs: Mutex::default(),
            frozen: RwLock::default(),
        }
    }

    /// Publish the current slots for exactly one invocation of the recursive
    /// member. All workers finish reading before any new candidates are added.
    pub(super) fn with_snapshot<T>(
        &self,
        rows: &mut IndexedRows,
        run: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let swap = |rows: &mut IndexedRows| {
            let mut snapshot = self.frozen.write().unwrap_or_else(PoisonError::into_inner);
            std::mem::swap(&mut *snapshot, rows);
        };
        swap(rows);
        let result = run();
        swap(rows);
        result
    }

    fn register(&self, positions: Vec<usize>) -> Option<usize> {
        if positions.len() == self.keys.len() {
            return None;
        }
        let mut specs = self.specs.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = specs.iter().position(|p| *p == positions) {
            return Some(i);
        }
        specs.push(positions);
        Some(specs.len() - 1)
    }
}

#[derive(Debug)]
enum OutputColumn {
    Probe(usize),
    State(usize),
}

#[derive(Debug)]
struct KeyJoin {
    lookup: Arc<RecurringLookup>,
    subset: Option<usize>,
    keys: Vec<Expression>,
    null_safe: Vec<bool>,
    output: Vec<OutputColumn>,
    types: Vec<LogicalType>,
    children: [PhysicalRef; 1],
}

fn direct_scan(input: &PhysicalRef) -> Option<&PhysicalCteScan> {
    let scan = input.cast::<PhysicalCteScan>()?;
    scan.data.lookup.as_ref().map(|_| scan)
}

/// Only specialize direct references with the same comparison
/// normalization on both sides. In particular a cast, a filter above
/// the state scan, or a predicate on a payload needs the ordinary join.
pub(crate) fn try_key_join(
    client: Option<&roastedduck_planner::ClientContext>,
    join: &LogicalComparisonJoin,
    types: &[LogicalType],
    left: &PhysicalRef,
    right: &PhysicalRef,
) -> Result<Option<PhysicalRef>> {
    if join.join_type != JoinType::Inner || join.predicate.is_some() || join.conditions.is_empty() {
        return Ok(None);
    }
    let (state, probe, state_left) = match (direct_scan(left), direct_scan(right)) {
        (Some(scan), None) => (scan, right, true),
        (None, Some(scan)) => (scan, left, false),
        _ => return Ok(None),
    };
    let Some(lookup) = state.data.lookup.as_ref() else {
        return Ok(None);
    };
    let mut matches = Vec::new();
    for condition in &join.conditions {
        let null_safe = match condition.comparison {
            ExpressionType::CompareEqual => false,
            ExpressionType::CompareNotDistinctFrom => true,
            _ => return Ok(None),
        };
        let (stored, candidate) = if state_left {
            (&condition.left, &condition.right)
        } else {
            (&condition.right, &condition.left)
        };
        let Some(position) = lookup.keys.iter().position(|key| key.equals(stored)) else {
            return Ok(None);
        };
        let ty = &state.types[lookup.columns[position]];
        if ty.is_nested() {
            return Ok(None);
        }
        let mut found = false;
        for (index, input) in probe.types().iter().enumerate() {
            if input == ty && collated_reference(client, ty, index)?.equals(candidate) {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(None);
        }
        matches.push((position, candidate.clone(), null_safe));
    }
    matches.sort_unstable_by_key(|m| m.0);
    if matches.windows(2).any(|w| w[0].0 == w[1].0) {
        return Ok(None);
    }

    let mut output = Vec::new();
    for (side, map, is_state) in [
        (left, &join.left_projection_map, state_left),
        (right, &join.right_projection_map, !state_left),
    ] {
        let width = if map.is_empty() {
            side.types().len()
        } else {
            map.len()
        };
        for i in 0..width {
            let index = map.get(i).map_or(i, |&col| col as usize);
            if index >= side.types().len() {
                return Err(Error::internal("Recursive join projection out of bounds"));
            }
            output.push(if is_state {
                OutputColumn::State(index)
            } else {
                OutputColumn::Probe(index)
            });
        }
    }
    if types.len() != output.len() {
        return Err(Error::internal("Recursive join output size mismatch"));
    }
    let subset = lookup.register(matches.iter().map(|m| m.0).collect());
    let (keys, null_safe) = matches.into_iter().map(|(_, key, safe)| (key, safe)).unzip();
    // The scan has been replaced. Materialize chunks only for scans
    // that actually survive planning.
    state.data.consumers.fetch_sub(1, Ordering::Relaxed);
    Ok(Some(Arc::new(KeyJoin {
        lookup: Arc::clone(lookup),
        subset,
        keys,
        null_safe,
        output,
        types: types.to_vec(),
        children: [Arc::clone(probe)],
    })))
}

impl PhysicalOperator for KeyJoin {
    fn name(&self) -> &'static str {
        if self.subset.is_some() {
            "RECURSIVE_PARTIAL_KEY_JOIN"
        } else {
            "RECURSIVE_KEY_JOIN"
        }
    }

    fn children(&self) -> &[PhysicalRef] {
        &self.children
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn as_operator(&self) -> Option<&dyn ErasedOperator> {
        Some(self)
    }
    fn parallel_operator(&self) -> bool {
        true
    }
    fn preallocate_output(&self) -> bool {
        false
    }
    fn params_to_string(&self, estimated_cardinality: u64) -> RenderParams {
        let mut result = RenderParams::new();
        result.insert("Join Type".to_owned(), "INNER");
        result.insert("Key Columns".to_owned(), self.keys.len().to_string());
        result.insert(
            "Key Mode".to_owned(),
            if self.subset.is_some() {
                "PARTIAL"
            } else {
                "COMPLETE"
            },
        );
        set_estimated_cardinality(&mut result, estimated_cardinality);
        result
    }
}

/// The cursor belongs to a worker and never stores a pointer into
/// another iteration's state. One input row can span many output chunks.
struct ProbeCursor {
    executor: ExpressionExecutor,
    normalized: Vec<Key>,
    row: usize,
    offset: usize,
}

impl Operator for KeyJoin {
    type Global = ();
    type Local = ProbeCursor;

    fn combines_small_chunks(&self) -> bool {
        true
    }

    fn global_operator_state(&self, _: &ExecutionContext) -> Result<()> {
        Ok(())
    }

    fn local_operator_state(&self, _: &ExecutionContext, (): &()) -> Result<ProbeCursor> {
        Ok(ProbeCursor {
            executor: ExpressionExecutor::new(self.keys.clone()),
            normalized: Vec::new(),
            row: 0,
            offset: 0,
        })
    }

    fn execute(
        &self,
        _: &ExecutionContext,
        input: &DataChunk,
        output: &mut DataChunk,
        (): &(),
        cursor: &mut ProbeCursor,
    ) -> Result<OperatorResult> {
        let state = self.lookup.frozen.read().unwrap_or_else(PoisonError::into_inner);
        let metrics = &state.metrics;
        if cursor.row == 0 && cursor.offset == 0 {
            let start = metrics.timer();
            let mut normalized = DataChunk::default();
            cursor.executor.execute(input, &mut normalized)?;
            cursor.normalized = keys_for(&normalized.columns().iter().collect::<Vec<_>>(), input.len())?;
            if let Some(start) = start {
                metrics
                    .direct_probe_rows
                    .fetch_add(input.len() as u64, Ordering::Relaxed);
                metrics
                    .direct_probe_key_gather_work_ns
                    .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
        let start = metrics.timer();
        let mut selection = Vec::new();
        let mut slots = Vec::new();
        while cursor.row < input.len() && slots.len() < STANDARD_VECTOR_SIZE {
            let key = &cursor.normalized[cursor.row];
            if !key
                .values
                .iter()
                .zip(&self.null_safe)
                .any(|(v, safe)| v.is_null() && !safe)
            {
                let matches = state.matches(key, self.subset);
                let count = (STANDARD_VECTOR_SIZE - slots.len()).min(matches.len() - cursor.offset);
                // The reference index adds each new group at the head
                // of its chain, including groups added in later epochs.
                let end = matches.len() - cursor.offset;
                slots.extend(matches[end - count..end].iter().rev().copied());
                selection.resize(slots.len(), cursor.row as u32);
                cursor.offset += count;
                if cursor.offset < matches.len() {
                    break;
                }
            }
            cursor.offset = 0;
            cursor.row += 1;
        }
        if let Some(start) = start {
            metrics
                .direct_probe_lookup_work_ns
                .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
            metrics
                .direct_probe_matches
                .fetch_add(slots.len() as u64, Ordering::Relaxed);
            if self.subset.is_some() {
                metrics
                    .partial_probe_chain_visits
                    .fetch_add(slots.len() as u64, Ordering::Relaxed);
            }
        }
        let start = metrics.timer();
        let sel = SelectionVector::new(selection);
        let mut columns = Vec::with_capacity(self.output.len());
        for (column, ty) in self.output.iter().zip(&self.types) {
            columns.push(match *column {
                OutputColumn::Probe(i) => input.column(i).slice(&sel),
                OutputColumn::State(i) => {
                    let mut values = Vector::flat(ty.clone(), slots.len());
                    for (row, &slot) in slots.iter().enumerate() {
                        values.set_value(row, &state.rows[slot][i])?;
                    }
                    values
                }
            });
        }
        output.set_columns(columns, slots.len());
        if let Some(start) = start {
            metrics
                .direct_probe_payload_finalize_work_ns
                .fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        if cursor.row < input.len() {
            Ok(OperatorResult::HaveMoreOutput)
        } else {
            cursor.row = 0;
            Ok(OperatorResult::NeedMoreInput)
        }
    }
}
