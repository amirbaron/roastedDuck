//! Duplicate elimination for ordinary recursive UNION. Once the
//! recursive member has parallel work, migrate the existing groups to
//! independent hash tables and partition each new batch by the same bits.
use crate::aggregate_hashtable::{GroupedAggregateHashTable, initial_capacity};
use crate::parallel::RecursiveExecution;
use crate::{ExecutionContext, TaskExecutor};
use roastedduck_common::{Error, Result};
use roastedduck_function::TaskGroup;
use roastedduck_row::hash::hash_columns;
use roastedduck_types::{DataChunk, LogicalType, SelectionVector, Value, Vector};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

#[derive(Debug)]
pub(super) enum Groups {
    Single(Box<GroupedAggregateHashTable>),
    Partitioned(Vec<Arc<Mutex<GroupedAggregateHashTable>>>),
}

fn hashes(chunk: &DataChunk) -> Result<Vector> {
    if chunk.column_count() == 0 {
        return Vector::constant(&Value::ubigint(0));
    }
    hash_columns(&chunk.columns().iter().collect::<Vec<_>>(), chunk.len())
}

fn slice(chunk: &DataChunk, selection: &SelectionVector, len: usize) -> DataChunk {
    DataChunk::new(chunk.columns().iter().map(|c| c.slice(selection)).collect(), len)
}

fn split(chunk: &DataChunk, count: usize) -> Result<Vec<(SelectionVector, Vector)>> {
    let hash = hashes(chunk)?;
    let values = hash.unified::<u64>();
    let mut selections = vec![Vec::new(); count];
    for row in 0..chunk.len() {
        let part = values.values[values.slot(row)] as usize & (count - 1);
        selections[part].push(row as u32);
    }
    Ok(selections
        .into_iter()
        .map(|rows| {
            let selection = SelectionVector::new(rows);
            let hashes = hash.slice(&selection);
            (selection, hashes)
        })
        .collect())
}

impl Groups {
    pub(super) fn single(&mut self) -> Result<&mut GroupedAggregateHashTable> {
        match self {
            Self::Single(table) => Ok(table),
            Self::Partitioned(_) => Err(Error::internal("Keyed recursion cannot use distinct partitions")),
        }
    }

    fn promote(
        &mut self,
        ctx: &ExecutionContext,
        types: &[LogicalType],
        execution: &RecursiveExecution,
    ) -> Result<()> {
        let Self::Single(original) = self else {
            return Ok(());
        };
        let workers = execution.frontier_workers().min(ctx.env.threads());
        if workers <= 1 {
            return Ok(());
        }
        let count = workers.next_power_of_two().min(4);
        let started = Instant::now();
        let migrated = original.count();
        let mut tables: Vec<_> = (0..count)
            .map(|_| {
                GroupedAggregateHashTable::new(
                    ctx.env.buffer_manager.clone(),
                    types.to_vec(),
                    &[],
                    initial_capacity(),
                    0,
                )
            })
            .collect::<Result<_>>()?;
        original.finalize_into(|chunk| {
            ctx.check_interrupted()?;
            for (table, (sel, hashes)) in tables.iter_mut().zip(split(&chunk, count)?) {
                if !sel.is_empty() {
                    table.find_or_create_groups(&slice(&chunk, &sel, sel.len()), &hashes)?;
                }
            }
            Ok(())
        })?;
        *self = Self::Partitioned(tables.into_iter().map(|t| Arc::new(Mutex::new(t))).collect());
        execution.promoted(count, migrated, started.elapsed())
    }

    pub(super) fn new_rows(
        &mut self,
        ctx: &ExecutionContext,
        types: &[LogicalType],
        chunks: Vec<DataChunk>,
        execution: &RecursiveExecution,
    ) -> Result<Vec<DataChunk>> {
        self.promote(ctx, types, execution)?;
        let mut result = Vec::new();
        if let Self::Single(table) = self {
            for chunk in chunks {
                if chunk.is_empty() || table.find_or_create_groups(&chunk, &hashes(&chunk)?)? == 0 {
                    continue;
                }
                let kept = table.new_group_rows();
                result.push(slice(&chunk, &SelectionVector::new(kept.to_vec()), kept.len()));
            }
            return Ok(result);
        }
        let Self::Partitioned(tables) = self else {
            unreachable!()
        };
        let mut inputs = vec![Vec::new(); tables.len()];
        for (index, chunk) in chunks.iter().enumerate() {
            if chunk.is_empty() {
                continue;
            }
            for (input, (sel, hash)) in inputs.iter_mut().zip(split(chunk, tables.len())?) {
                if !sel.is_empty() {
                    input.push((index, slice(chunk, &sel, sel.len()), sel, hash));
                }
            }
        }
        let mut tasks = TaskExecutor::new(&ctx.env.scheduler);
        let kept = Arc::new(Mutex::new(vec![Vec::new(); chunks.len()]));
        for (table, inputs) in tables.iter().zip(inputs) {
            if inputs.is_empty() {
                continue;
            }
            let table = Arc::clone(table);
            let kept = Arc::clone(&kept);
            let ctx = ctx.clone();
            tasks.schedule(Box::new(move || {
                let mut table = table.lock().unwrap_or_else(PoisonError::into_inner);
                for (index, chunk, sel, hash) in inputs {
                    ctx.check_interrupted()?;
                    if table.find_or_create_groups(&chunk, &hash)? != 0 {
                        let rows = table.new_group_rows().iter().map(|&i| sel.as_slice()[i as usize]);
                        kept.lock().unwrap_or_else(PoisonError::into_inner)[index].extend(rows);
                    }
                }
                Ok(())
            }));
        }
        tasks.work_on_tasks()?;
        let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
        // Partition work can finish in any order. Preserve the original
        // candidate order within each chunk when publishing new groups.
        for (chunk, mut rows) in chunks.into_iter().zip(kept.drain(..)) {
            if !rows.is_empty() {
                rows.sort_unstable();
                let count = rows.len();
                result.push(slice(&chunk, &SelectionVector::new(rows), count));
            }
        }
        Ok(result)
    }
}
