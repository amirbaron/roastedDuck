//! Combine repeated updates to the same key before modifying the
//! persistent aggregate table. The first touch of a slot still takes
//! exactly one snapshot, shared by local batches and the raw remainder.

use roastedduck_common::Result;
use roastedduck_function::{TaskGroup, aggregate::OrderDependence};
use roastedduck_storage::statistics::{HLL_REGISTERS, HyperLogLog};
use roastedduck_types::{DataChunk, LogicalType, STANDARD_VECTOR_SIZE};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use super::{KeyDelta, KeyedRows, RecursiveKeys, slot_groups};
use crate::aggregate_hashtable::{GroupedAggregateHashTable, initial_capacity};
use crate::parallel::RecursiveExecution;
use crate::{ExecutionContext, ExpressionExecutor, TaskExecutor};

#[derive(Debug, Default)]
pub(crate) struct Preaggregation {
    pub classification_ns: u64,
    pub work_ns: u64,
    pub combine_ns: u64,
    pub candidates: usize,
    pub groups: usize,
    pub local_classification_ns: u64,
    pub local_ns: u64,
    pub local_candidates: usize,
    pub local_groups: usize,
    pub local_states: usize,
    pub residual: usize,
}

fn update(
    table: &mut GroupedAggregateHashTable,
    args: &mut [ExpressionExecutor],
    chunk: &DataChunk,
    slots: &[usize],
) -> Result<()> {
    let (groups, hashes) = slot_groups(slots)?;
    let mut inputs = Vec::with_capacity(args.len());
    for executor in args {
        let mut arguments = DataChunk::default();
        executor.execute(chunk, &mut arguments)?;
        inputs.push(arguments.into_columns());
    }
    table.add_chunk(&groups, &hashes, &inputs, &[])?;
    Ok(())
}

fn local_table(ctx: &ExecutionContext, plan: &RecursiveKeys) -> Result<GroupedAggregateHashTable> {
    GroupedAggregateHashTable::new(
        ctx.env.buffer_manager.clone(),
        vec![LogicalType::UBIGINT],
        &plan.aggregates,
        initial_capacity(),
        0,
    )
}

fn combine(target: &mut GroupedAggregateHashTable, mut source: GroupedAggregateHashTable) -> Result<()> {
    // Both tables were built from this operator's aggregate objects.
    // combine consumes all states in each transferred partition.
    let data = source.take_partitioned_data()?;
    for partition in data.partitions() {
        target.combine(partition)?;
    }
    Ok(())
}

#[derive(Default)]
struct Sample {
    cardinality: HyperLogLog,
    count: usize,
}
impl Sample {
    fn add(&mut self, slots: &[usize]) {
        for &slot in slots {
            self.cardinality
                .insert_element(roastedduck_common::hash::murmur_hash64(slot as u64));
        }
        self.count += slots.len();
    }
    fn high_fan_in(&self, candidates: usize) -> bool {
        let error = (std::f64::consts::PI / 2.0).sqrt() / (HLL_REGISTERS as f64).sqrt();
        let upper = ((1.0 + error) * self.cardinality.count() as f64) as usize;
        upper < candidates / 4
    }
}

struct Batch<'a> {
    chunk: &'a DataChunk,
    slots: Vec<usize>,
}

impl KeyedRows {
    pub(super) fn apply_candidates(
        &mut self,
        ctx: &ExecutionContext,
        table: &mut GroupedAggregateHashTable,
        chunks: &[DataChunk],
        plan: &RecursiveKeys,
        mut delta: Option<&mut KeyDelta>,
        execution: Option<&mut RecursiveExecution>,
    ) -> Result<()> {
        let count = chunks.iter().map(DataChunk::len).sum::<usize>();
        let frontier = execution.as_ref().map_or(0, |state| state.frontier_rows);
        let Some(execution) = execution.filter(|_| {
            count >= STANDARD_VECTOR_SIZE
                && count > frontier
                && !plan.aggregates.is_empty()
                && plan.aggregates.iter().all(|agg| {
                    agg.function.order_dependence == OrderDependence::NotOrderDependent
                        && agg.function.ops.can_aggregate()
                })
                && !plan
                    .arguments
                    .iter()
                    .flatten()
                    .any(roastedduck_planner::Expression::is_volatile)
        }) else {
            for chunk in chunks {
                let slots = self.assign(chunk, plan, delta.as_deref_mut())?;
                if !plan.aggregates.is_empty() {
                    update(table, &mut self.arguments, chunk, &slots)?;
                }
            }
            return Ok(());
        };

        let stats = &mut execution.preaggregation;
        let mut batches = Vec::with_capacity(chunks.len());
        for chunk in chunks {
            batches.push(Batch {
                chunk,
                slots: self.assign(chunk, plan, delta.as_deref_mut())?,
            });
        }
        // Bound local classification to eight vectors. The first
        // frontier-sized prefix can be streamed without a local table.
        let start = Instant::now();
        let mut sampled = Sample::default();
        let mut consumed = 0;
        let mut split = batches.len();
        for (i, batch) in batches.iter().enumerate() {
            consumed += batch.slots.len();
            if consumed <= frontier {
                continue;
            }
            sampled.add(&batch.slots);
            if sampled.count >= STANDARD_VECTOR_SIZE && sampled.high_fan_in(sampled.count) {
                split = i;
                break;
            }
            if sampled.count >= 8 * STANDARD_VECTOR_SIZE {
                break;
            }
        }
        stats.local_classification_ns += start.elapsed().as_nanos() as u64;
        let (raw, local) = batches.split_at(split);
        let remaining: usize = raw.iter().map(|b| b.slots.len()).sum();
        if !local.is_empty() {
            stats.residual += remaining;
            stats.local_candidates += count - remaining;
            preaggregate_workers(ctx, table, plan, local, stats)?;
        }

        let classify = Instant::now();
        let mut aggregate_raw = false;
        if remaining >= STANDARD_VECTOR_SIZE && remaining > frontier {
            let mut sample = Sample::default();
            for batch in raw {
                sample.add(&batch.slots);
                if !sample.high_fan_in(remaining) {
                    break;
                }
            }
            aggregate_raw = sample.count == remaining && sample.high_fan_in(remaining);
        }
        stats.classification_ns += classify.elapsed().as_nanos() as u64;
        if aggregate_raw {
            let start = Instant::now();
            let mut partial = local_table(ctx, plan)?;
            for batch in raw {
                update(&mut partial, &mut self.arguments, batch.chunk, &batch.slots)?;
            }
            stats.candidates += remaining;
            stats.groups += partial.count();
            stats.work_ns += start.elapsed().as_nanos() as u64;
            let start = Instant::now();
            combine(table, partial)?;
            stats.combine_ns += start.elapsed().as_nanos() as u64;
        } else {
            for batch in raw {
                update(table, &mut self.arguments, batch.chunk, &batch.slots)?;
            }
        }
        Ok(())
    }
}

fn preaggregate_workers(
    ctx: &ExecutionContext,
    table: &mut GroupedAggregateHashTable,
    plan: &RecursiveKeys,
    batches: &[Batch<'_>],
    stats: &mut Preaggregation,
) -> Result<()> {
    let results = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = TaskExecutor::new(&ctx.env.scheduler);
    // Split by stable complete-key slot. Splitting by input chunk
    // would create one state per worker for the same popular key.
    let workers = ctx.env.threads().max(1).min(batches.len());
    let mut inputs = vec![Vec::new(); workers];
    for batch in batches {
        if workers == 1 {
            inputs[0].push((batch.chunk.clone(), batch.slots.clone()));
            continue;
        }
        let mut indices = vec![Vec::new(); workers];
        for (row, &slot) in batch.slots.iter().enumerate() {
            indices[slot % workers].push(row as u32);
        }
        for (input, rows) in inputs.iter_mut().zip(indices) {
            if rows.is_empty() {
                continue;
            }
            let slots = rows
                .iter()
                .map(|&row| batch.slots[row as usize])
                .collect::<Vec<_>>();
            let selection = roastedduck_types::SelectionVector::new(rows);
            let columns = batch
                .chunk
                .columns()
                .iter()
                .map(|c| c.slice(&selection))
                .collect();
            input.push((DataChunk::new(columns, slots.len()), slots));
        }
    }
    for (id, chunks) in inputs.into_iter().enumerate() {
        if chunks.is_empty() {
            continue;
        }
        let mut args: Vec<_> = plan
            .arguments
            .iter()
            .cloned()
            .map(ExpressionExecutor::new)
            .collect();
        let mut local = local_table(ctx, plan)?;
        let results = Arc::clone(&results);
        let context = ctx.clone();
        tasks.schedule(Box::new(move || {
            let start = Instant::now();
            for (chunk, slots) in chunks {
                context.check_interrupted()?;
                update(&mut local, &mut args, &chunk, &slots)?;
            }
            results
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((id, local, start.elapsed()));
            Ok(())
        }));
    }
    tasks.work_on_tasks()?;
    let mut results = results.lock().unwrap_or_else(PoisonError::into_inner);
    results.sort_unstable_by_key(|(id, _, _)| *id);
    let start = Instant::now();
    for (_, local, elapsed) in results.drain(..) {
        stats.local_groups += local.count();
        stats.local_states += 1;
        stats.local_ns += elapsed.as_nanos() as u64;
        combine(table, local)?;
    }
    stats.combine_ns += start.elapsed().as_nanos() as u64;
    Ok(())
}
