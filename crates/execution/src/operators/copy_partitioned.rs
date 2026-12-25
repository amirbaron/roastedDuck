//! `COPY ... TO` with `PARTITION_BY` or `ORDER_BY` (DuckDB 2.0.1's `PartitionedCopy` in
//! `physical_copy_to_file.cpp`).
//!
//! Threads buffer their rows in a flush [`Generation`], grouped by partition (`input.rs`).
//! A generation is written once a thread has appended `partitioned_write_flush_threshold` rows
//! more than at the last check and the partitions are dense enough (rows per distinct partition
//! at least twice the threshold; `PartitionedCopyState::ShouldInitiateFlush`), and at the end.
//! It then takes no more rows: the threads that sink hand in its parts, whoever they belong to,
//! the last one puts the parts together into groups, and all threads work through the groups'
//! [`Stage`]s before they go on sinking into the next generation. The part of a thread that is
//! blocked in its source is handed in for it: the source may be waiting for the threads that
//! wait for this flush.
//!
//! The rows of a group are cut into partitions and batches (`plan.rs`). A partition with at
//! least a threshold of rows in the generation is written as a run: its batches are encoded by
//! as many threads and written in order. A smaller one is buffered across generations
//! ([`DelayedPartitions`]) until it reaches the threshold or the copy ends. Each run of an
//! ordered copy starts a new file, as does reaching a rotation limit. Files are named per
//! partition directory (hive `col=value` components or `PARTITION_PATH`), numbered per
//! partition, and at most `partitioned_write_max_open_files` stay open (`files.rs`).
//!
//! While a generation is written the next one takes rows, but only until it is due to be
//! written itself: then its threads block unless they can help with the current one.

mod files;
mod input;
mod key;
mod plan;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};
use std::time::Duration;

use roastedduck_common::{Error, Result};
use roastedduck_function::copy::CopyBatch;
use roastedduck_row::ColumnDataCollection;
use roastedduck_row::sort::StrategyGlobalState;
use roastedduck_storage::statistics::HyperLogLog;
use roastedduck_types::{DataChunk, LogicalType};

use super::batch_memory_manager::BlockableTasks;
use super::copy_batch::{BatchAnalyzer, CopyBatchSlicer};
use super::copy_to_file::{CopyGlobal, FileTarget, PhysicalCopyToFile, Prepared, RawBatch};
use crate::ExecutionContext;
use files::{PartitionFiles, PartitionWrite};
use input::{DirectRows, PartitionInput, SortingRows, into_columns};
use key::{PartitionKey, sort_partitions};
use plan::{
    PlannedPartition, RowColumns, RowRange, packed_chunks, plan_buffered, plan_partitions, split_rows,
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What every step of a copy works with.
#[derive(Clone, Copy)]
struct CopyRun<'a> {
    op: &'a PhysicalCopyToFile,
    ctx: &'a ExecutionContext,
    global: &'a CopyGlobal,
}

/// The parts of a generation.
#[derive(Debug)]
struct Members {
    /// The threads that joined (`locals`).
    joined: usize,
    /// The parts nobody has begun to hand in for the flush.
    parts: Vec<Arc<Mutex<Option<MemberRows>>>>,
    /// The parts not handed in yet, and one more until the generation is closed. The flush is
    /// prepared when none is left.
    pending: usize,
}

/// The rows of one flush generation (`PartitionedCopyState`).
#[derive(Debug)]
struct Generation {
    members: Mutex<Members>,
    /// No thread joins any more, and the parts belong to the flush (`CloseInput`).
    closed: AtomicBool,
    /// The rows of the threads that keep partitions apart, once combined.
    direct: Mutex<Vec<DirectRows>>,
    /// Whether a thread met too many partitions for that: the rows are sorted.
    sorted: AtomicBool,
    sort: RwLock<StrategyGlobalState>,
    next_flush_check: AtomicU64,
    /// The rows and distinct partitions seen.
    total: AtomicU64,
    distinct: Mutex<HyperLogLog>,
    /// Whether the generation is to be written before it takes more rows (`!CanSink`).
    full: AtomicBool,
    /// The work of the flush, set by the last thread to combine.
    flush: OnceLock<Flush>,
}

/// One thread's part of a generation.
#[derive(Debug)]
struct Member {
    generation: Arc<Generation>,
    /// The thread's rows, until someone hands them in. Locked for one chunk at a time.
    rows: Arc<Mutex<Option<MemberRows>>>,
    append_count: u64,
    distinct: HyperLogLog,
}

#[derive(Debug)]
enum MemberRows {
    Direct(DirectRows),
    Sorting(SortingRows),
}

/// One thread's part of a partitioned copy (`PartitionedCopyLocalState`).
#[derive(Debug, Default)]
pub struct PartitionedLocal {
    member: Option<Member>,
}

impl PartitionedLocal {
    /// Leaves a closed generation, whose parts belong to the flush; whether that was so.
    fn leave_closed(&mut self) -> bool {
        self.member
            .take_if(|member| member.generation.closed.load(Ordering::Acquire))
            .is_some()
    }
}

/// What the threads work on for a group, in this order (`PartitionedCopyStage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Sorts the group (`PREPARE_INPUT`).
    Sort,
    /// Merges the sorted runs of the group.
    Materialize,
    /// Cuts the rows into partitions and batches (`PLAN`).
    Plan,
    /// Encodes and writes the batches and buffers small partitions (`PREPARE`, `FLUSH`).
    Write,
    Done,
}

impl Stage {
    fn next(self) -> Self {
        match self {
            Self::Sort => Self::Materialize,
            Self::Materialize => Self::Plan,
            Self::Plan => Self::Write,
            Self::Write | Self::Done => Self::Done,
        }
    }
}

/// `PartitionedCopyTask`.
#[derive(Clone, Copy, Debug)]
struct Task {
    group: usize,
    stage: Stage,
    index: usize,
}

/// What a finished task completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Finished {
    Task,
    Stage,
    Flush,
}

/// Rows that are written together: one partition kept apart, or a hash group of the sort
/// (`PartitionedCopyHashGroup`).
#[derive(Debug)]
struct Group {
    /// The partition, or the sort's hash group.
    source: GroupSource,
    /// The rows in order. Direct rows have them from the start.
    rows: Mutex<Option<Arc<ColumnDataCollection>>>,
    chunks: usize,
    plan: OnceLock<GroupPlan>,
}

#[derive(Debug)]
enum GroupSource {
    Partition(PartitionKey),
    HashGroup(usize),
}

#[derive(Debug)]
struct GroupPlan {
    partitions: Vec<PlannedPartition>,
    /// The run of each partition, if it is written now.
    runs: Vec<Option<Run>>,
    units: Vec<WriteUnit>,
}

/// A task of the `Write` stage.
#[derive(Clone, Copy, Debug)]
enum WriteUnit {
    /// Encodes batch `batch` of a partition and writes what is next in order.
    Batch { partition: usize, batch: usize },
    /// Buffers the rows of a partition below the threshold.
    Delay { partition: usize },
}

/// The batches of a partition on their way to its files.
#[derive(Debug)]
struct Run {
    batches: usize,
    state: Mutex<RunState>,
}

#[derive(Debug)]
struct RunState {
    /// Until the last batch is written.
    write: Option<Arc<PartitionWrite>>,
    /// Encoded batches that wait for the ones before them.
    prepared: BTreeMap<usize, (BatchAnalyzer, Prepared)>,
    next: usize,
    /// Whether a thread is writing.
    writing: bool,
}

/// The scheduling of a flush.
#[derive(Debug)]
struct Board {
    /// The groups that have been started and are not finished.
    active: VecDeque<ActiveGroup>,
    /// The groups to start, largest last.
    waiting: Vec<usize>,
    failed: bool,
}

#[derive(Clone, Copy, Debug)]
struct ActiveGroup {
    group: usize,
    stage: Stage,
    tasks: usize,
    assigned: usize,
    completed: usize,
}

/// The groups of a closed generation and the work left on them.
#[derive(Debug)]
struct Flush {
    groups: Vec<Group>,
    chunks_per_task: usize,
    board: Mutex<Board>,
    progress: Condvar,
}

/// The generations in use.
#[derive(Debug, Default)]
struct Schedule {
    sinking: Option<Arc<Generation>>,
    flushing: Option<Arc<Generation>>,
}

/// The threads that wait for room in the next generation.
#[derive(Debug, Default)]
struct WaitingSinks {
    /// Counts what may let one of them go on (`flush_progress`).
    progress: u64,
    tasks: BlockableTasks,
}

/// Partitions buffered across generations (`DelayedPartitionBuffers`).
#[derive(Debug, Default)]
struct DelayedPartitions {
    buffers: HashMap<PartitionKey, DelayedRows>,
    /// The partitions still to be written at the end, the last one first.
    drain: Vec<(PartitionKey, DelayedRows)>,
}

/// The buffered rows of a partition: the written columns, or sorted rows with every column of
/// the sort for an ordered copy.
#[derive(Debug)]
struct DelayedRows {
    rows: ColumnDataCollection,
    /// The sorted runs they came in.
    runs: usize,
    /// The rows of each batch the flushes planned, which decide where the partition is cut.
    batches: Vec<usize>,
}

/// How far the copy has come after its input ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FinalizeStage {
    Sinking,
    /// Writes the last generation.
    Flush,
    /// Writes the buffered partitions.
    Drain,
    Done,
}

/// The state of a partitioned copy (`PartitionedCopy`).
#[derive(Debug)]
pub struct PartitionedCopy {
    input: PartitionInput,
    schedule: Mutex<Schedule>,
    /// Whether `schedule.flushing` is set.
    flushing: AtomicBool,
    waiting: Mutex<WaitingSinks>,
    delayed: Mutex<DelayedPartitions>,
    files: PartitionFiles,
    stage: Mutex<FinalizeStage>,
    /// Whether the input has ended.
    finalizing: AtomicBool,
    /// The columns the format gets of rows kept apart by partition, and of sorted ones.
    direct_columns: Arc<[usize]>,
    sorted_columns: Arc<[usize]>,
    flush_threshold: u64,
}

impl PartitionedCopy {
    pub(super) fn new(op: &PhysicalCopyToFile, ctx: &ExecutionContext) -> Result<Self> {
        let input = PartitionInput::new(&op.options, ctx)?;
        Ok(Self {
            schedule: Mutex::default(),
            flushing: AtomicBool::new(false),
            waiting: Mutex::default(),
            delayed: Mutex::default(),
            files: PartitionFiles::new(op.options.partitioned_write_max_open_files),
            stage: Mutex::new(FinalizeStage::Sinking),
            finalizing: AtomicBool::new(false),
            direct_columns: (0..input.write_columns.len()).collect(),
            sorted_columns: input.write_columns.as_slice().into(),
            flush_threshold: op.options.partitioned_write_flush_threshold.max(1),
            input,
        })
    }

    /// Drops the open writers, so that a failed copy can remove its files.
    pub(super) fn release_files(&mut self) {
        *lock(&self.schedule) = Schedule::default();
        self.files.release();
    }

    // Sinking.

    /// How long a thread that cannot block sleeps before it looks for work again.
    const POLL: Duration = Duration::from_micros(100);

    /// Makes sure that the thread is a member of a generation that takes rows, helping to write
    /// the current one while there is none (`TryPrepareSink`); `false` if the thread's task is
    /// blocked until there may be one.
    fn prepare_sink(&self, run: CopyRun<'_>, local: &mut PartitionedLocal) -> Result<bool> {
        loop {
            // What happens from here on is not missed.
            let progress = lock(&self.waiting).progress;
            local.leave_closed();
            if local.member.is_none() {
                local.member = self.join()?;
            }
            if let Some(member) = &local.member
                && !member.generation.full.load(Ordering::Acquire)
            {
                return Ok(true);
            }
            self.help_flush(run)?;
            if local.leave_closed() {
                // The thread's rows are being written: it can join the next generation.
                continue;
            }
            let mut waiting = lock(&self.waiting);
            if waiting.progress != progress {
                continue;
            }
            if run.ctx.interrupt_state.can_block() {
                waiting.tasks.block_sink(&run.ctx.interrupt_state);
                return Ok(false);
            }
            drop(waiting);
            run.ctx.check_interrupted()?;
            std::thread::sleep(Self::POLL);
        }
    }

    /// Threads that wait may go on (`NotifyFlushProgress`).
    fn notify_progress(&self) {
        let mut waiting = lock(&self.waiting);
        waiting.progress += 1;
        waiting.tasks.unblock_tasks();
    }

    /// Joins the generation that takes rows, if there is one.
    fn join(&self) -> Result<Option<Member>> {
        let mut schedule = lock(&self.schedule);
        let generation = match &schedule.sinking {
            Some(generation) if generation.full.load(Ordering::Acquire) => return Ok(None),
            Some(generation) => Arc::clone(generation),
            None => {
                let generation = Arc::new(Generation {
                    members: Mutex::new(Members {
                        joined: 0,
                        parts: Vec::new(),
                        pending: 1,
                    }),
                    closed: AtomicBool::new(false),
                    direct: Mutex::default(),
                    sorted: AtomicBool::new(!self.input.starts_direct()),
                    sort: RwLock::new(self.input.sorted_state()?),
                    next_flush_check: AtomicU64::new(self.flush_threshold),
                    total: AtomicU64::new(0),
                    distinct: Mutex::default(),
                    full: AtomicBool::new(false),
                    flush: OnceLock::new(),
                });
                schedule.sinking = Some(Arc::clone(&generation));
                generation
            }
        };
        let rows = if generation.sorted.load(Ordering::Relaxed) {
            MemberRows::Sorting(self.input.sorting_rows())
        } else {
            MemberRows::Direct(self.input.direct_rows()?)
        };
        let rows = Arc::new(Mutex::new(Some(rows)));
        {
            // Before the generation can be closed, which takes the schedule.
            let mut members = lock(&generation.members);
            members.joined += 1;
            members.pending += 1;
            members.parts.push(Arc::clone(&rows));
        }
        drop(schedule);
        Ok(Some(Member {
            generation,
            rows,
            append_count: 0,
            distinct: HyperLogLog::default(),
        }))
    }

    /// `PartitionedCopy::Sink`: `false` if the chunk could not be taken and is to be sunk again
    /// once the thread's task is called back.
    pub(super) fn sink(
        &self,
        op: &PhysicalCopyToFile,
        ctx: &ExecutionContext,
        global: &CopyGlobal,
        local: &mut PartitionedLocal,
        chunk: &DataChunk,
    ) -> Result<bool> {
        let run = CopyRun { op, ctx, global };
        let member = loop {
            if !self.prepare_sink(run, local)? {
                return Ok(false);
            }
            let member = local
                .member
                .as_mut()
                .ok_or_else(|| Error::internal("partitioned COPY without a generation"))?;
            // The generation may have been closed since.
            if self.append(member, chunk)? {
                break member;
            }
        };
        lock(&member.generation.distinct).merge(&member.distinct);
        let count = chunk.len() as u64;
        member.append_count += count;
        member.generation.total.fetch_add(count, Ordering::Relaxed);
        if self.should_flush(op, member) {
            let generation = Arc::clone(&member.generation);
            self.close_generation(run, &generation)?;
        }
        if self.flushing.load(Ordering::Acquire) {
            self.help_flush(run)?;
        }
        Ok(true)
    }

    /// Adds a chunk to the thread's part; `false`, with nothing added, if that is handed in
    /// already.
    fn append(&self, member: &mut Member, chunk: &DataChunk) -> Result<bool> {
        let generation = &*member.generation;
        let mut part = lock(&member.rows);
        let Some(rows) = &mut *part else {
            return Ok(false);
        };
        if matches!(rows, MemberRows::Direct(_)) && generation.sorted.load(Ordering::Relaxed) {
            self.start_sorting(generation, rows)?;
        }
        if let MemberRows::Direct(direct) = rows {
            if self.input.split_chunk(chunk, direct, &mut member.distinct)? {
                return Ok(true);
            }
            generation.sorted.store(true, Ordering::Relaxed);
            self.start_sorting(generation, rows)?;
        }
        let MemberRows::Sorting(sorting) = rows else {
            return Err(Error::internal("partitioned COPY without a sort"));
        };
        let sort = generation.sort.read().unwrap_or_else(PoisonError::into_inner);
        self.input
            .sort_chunk(chunk, &sort, sorting, Some(&mut member.distinct))?;
        Ok(true)
    }

    /// Hands rows kept apart to the sort.
    fn start_sorting(&self, generation: &Generation, rows: &mut MemberRows) -> Result<()> {
        let mut sorting = self.input.sorting_rows();
        if let MemberRows::Direct(direct) =
            std::mem::replace(rows, MemberRows::Sorting(self.input.sorting_rows()))
        {
            let sort = generation.sort.read().unwrap_or_else(PoisonError::into_inner);
            self.input.sort_direct_rows(direct, &sort, &mut sorting)?;
        }
        *rows = MemberRows::Sorting(sorting);
        Ok(())
    }

    /// `ShouldInitiateFlush`.
    fn should_flush(&self, op: &PhysicalCopyToFile, member: &Member) -> bool {
        let generation = &member.generation;
        let expected = generation.next_flush_check.load(Ordering::Relaxed);
        if member.append_count < expected {
            return false;
        }
        // Only one thread moves the next check on.
        if generation
            .next_flush_check
            .compare_exchange(
                expected,
                expected + self.flush_threshold,
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return false;
        }
        if op.options.partition_columns.is_empty() {
            // The implicit partition is always dense enough.
            return true;
        }
        let partitions = lock(&generation.distinct).count().max(1);
        generation.total.load(Ordering::Relaxed) / partitions >= 2 * self.flush_threshold
    }

    /// Closes a generation that has enough rows, and writes it next (`CloseInput`,
    /// `InitializeFlush`).
    fn close_generation(&self, run: CopyRun<'_>, generation: &Arc<Generation>) -> Result<()> {
        let closed = {
            let mut schedule = lock(&self.schedule);
            // Under the lock, together with the start of the flush: a thread that finds the
            // generation full, but no flush to help with, blocks until a flush makes progress.
            generation.full.store(true, Ordering::Release);
            self.schedule_flush(&mut schedule, generation)
        };
        if closed {
            self.hand_in_parts(run, generation)?;
            self.finish_part(run, generation)?;
        }
        Ok(())
    }

    /// Writes a full generation, or the last one, unless another one is being written.
    fn start_flush(&self, run: CopyRun<'_>, generation: &Arc<Generation>) -> Result<()> {
        let closed = self.schedule_flush(&mut lock(&self.schedule), generation);
        if closed {
            self.hand_in_parts(run, generation)?;
            self.finish_part(run, generation)?;
        }
        Ok(())
    }

    /// Closes the generation and makes it the one being written, unless there is one. If so,
    /// the caller has to see to it that every part is handed in.
    fn schedule_flush(&self, schedule: &mut Schedule, generation: &Arc<Generation>) -> bool {
        if schedule.flushing.is_some()
            || !schedule
                .sinking
                .as_ref()
                .is_some_and(|sinking| Arc::ptr_eq(sinking, generation))
        {
            return false;
        }
        generation.closed.store(true, Ordering::Release);
        schedule.flushing = schedule.sinking.take();
        self.flushing.store(true, Ordering::Release);
        true
    }

    /// Works on what there is to do for the generation being written.
    fn help_flush(&self, run: CopyRun<'_>) -> Result<()> {
        let Some(flushing) = lock(&self.schedule).flushing.clone() else {
            return Ok(());
        };
        self.hand_in_parts(run, &flushing)?;
        self.work(run, &flushing, false)
    }

    /// Hands in the parts of a closed generation nobody has begun with. A thread that is
    /// adding a chunk to its part is waited for.
    fn hand_in_parts(&self, run: CopyRun<'_>, generation: &Generation) -> Result<()> {
        loop {
            let Some(part) = lock(&generation.members).parts.pop() else {
                return Ok(());
            };
            self.hand_in(run, generation, &part)?;
        }
    }

    /// Hands in a part, unless that is done (`PartitionedCopy::Combine`).
    fn hand_in(
        &self,
        run: CopyRun<'_>,
        generation: &Generation,
        part: &Mutex<Option<MemberRows>>,
    ) -> Result<()> {
        let rows = lock(part).take();
        let Some(mut rows) = rows else {
            return Ok(());
        };
        if generation.sorted.load(Ordering::Relaxed) && matches!(rows, MemberRows::Direct(_)) {
            self.start_sorting(generation, &mut rows)?;
        }
        match rows {
            MemberRows::Direct(rows) => lock(&generation.direct).push(rows),
            MemberRows::Sorting(rows) => {
                let sort = generation.sort.read().unwrap_or_else(PoisonError::into_inner);
                self.input.strategy().combine(&sort, rows.state)?;
            }
        }
        self.finish_part(run, generation)
    }

    /// Counts a part that is handed in, or the closing of the generation; the last one prepares
    /// the flush.
    fn finish_part(&self, run: CopyRun<'_>, generation: &Generation) -> Result<()> {
        let complete = {
            let mut members = lock(&generation.members);
            members.pending -= 1;
            members.pending == 0
        };
        if complete {
            self.prepare_flush(run, generation)?;
        }
        Ok(())
    }

    /// `PartitionedCopy::Combine` at the end of a thread's input.
    pub(super) fn combine(
        &self,
        op: &PhysicalCopyToFile,
        ctx: &ExecutionContext,
        global: &CopyGlobal,
        local: &mut PartitionedLocal,
    ) -> Result<()> {
        let run = CopyRun { op, ctx, global };
        if let Some(member) = local.member.take() {
            self.hand_in(run, &member.generation, &member.rows)?;
        }
        self.help_flush(run)
    }

    // Flushing.

    /// Puts the threads' parts of a closed generation together into groups
    /// (`FinalizeState`, `CreateTaskList`).
    fn prepare_flush(&self, run: CopyRun<'_>, generation: &Generation) -> Result<()> {
        let direct = std::mem::take(&mut *lock(&generation.direct));
        let mut groups = Vec::new();
        if generation.sorted.load(Ordering::Relaxed) {
            let mut sort = generation.sort.write().unwrap_or_else(PoisonError::into_inner);
            if !direct.is_empty() {
                // Threads that ended before another one met too many partitions.
                let mut sorting = self.input.sorting_rows();
                for rows in direct {
                    self.input.sort_direct_rows(rows, &sort, &mut sorting)?;
                }
                self.input.strategy().combine(&sort, sorting.state)?;
            }
            self.input.strategy().finalize(&mut sort)?;
            for (index, group) in self.input.strategy().hash_groups(&sort).into_iter().enumerate() {
                if group.count > 0 {
                    groups.push(Group {
                        source: GroupSource::HashGroup(index),
                        rows: Mutex::default(),
                        chunks: group.chunks,
                        plan: OnceLock::new(),
                    });
                }
            }
        } else {
            let mut index: HashMap<PartitionKey, usize> = HashMap::new();
            let mut partitions: Vec<(PartitionKey, ColumnDataCollection)> = Vec::new();
            for partition in direct.into_iter().flat_map(DirectRows::finish) {
                let (key, rows) = partition?;
                if let Some(&partition) = index.get(&key) {
                    partitions[partition].1.combine(rows)?;
                } else {
                    index.insert(key.clone(), partitions.len());
                    partitions.push((key, rows));
                }
            }
            groups.extend(partitions.into_iter().map(|(key, rows)| Group {
                source: GroupSource::Partition(key),
                chunks: rows.chunk_count(),
                rows: Mutex::new(Some(Arc::new(rows))),
                plan: OnceLock::new(),
            }));
        }
        // Split the largest group over the threads, but with many small groups a task per group
        // keeps the threads on different groups.
        let threads = lock(&generation.members)
            .joined
            .clamp(1, run.ctx.env.threads().max(1));
        let largest = groups.iter().map(|group| group.chunks).max().unwrap_or(0);
        let total: usize = groups.iter().map(|group| group.chunks).sum();
        let chunks_per_task = largest.div_ceil(threads).max(total.div_ceil(threads * 4)).max(1);
        let mut waiting: Vec<usize> = (0..groups.len()).rev().collect();
        waiting.sort_by_key(|&group| groups[group].chunks);
        let flush = Flush {
            groups,
            chunks_per_task,
            board: Mutex::new(Board {
                active: VecDeque::new(),
                waiting,
                failed: false,
            }),
            progress: Condvar::new(),
        };
        generation
            .flush
            .set(flush)
            .map_err(|_| Error::internal("partitioned COPY flushes a generation twice"))?;
        self.notify_progress();
        Ok(())
    }

    /// Works on the tasks of a flush until none is left, or with `wait` until all are done.
    /// Without `wait`, a flush that is not prepared yet, or whose tasks others are working on,
    /// is left to them.
    fn work(&self, run: CopyRun<'_>, generation: &Arc<Generation>, wait: bool) -> Result<()> {
        let Some(flush) = generation.flush.get() else {
            return Ok(());
        };
        while let Some(task) = flush.next_task(run.ctx, wait)? {
            let result = run
                .ctx
                .check_interrupted()
                .and_then(|()| self.execute_task(run, generation, flush, task));
            let next_tasks = match result {
                Ok(next_tasks) => next_tasks,
                Err(error) => {
                    flush.fail();
                    self.notify_progress();
                    return Err(error);
                }
            };
            match flush.finish_task(task, next_tasks) {
                Finished::Task => {}
                Finished::Stage => self.notify_progress(),
                Finished::Flush => self.finish_flush(run, generation)?,
            }
        }
        if flush.groups.is_empty() {
            self.finish_flush(run, generation)?;
        }
        Ok(())
    }

    /// The generation is written: its memory goes, and the next one is written if it is full.
    fn finish_flush(&self, run: CopyRun<'_>, generation: &Arc<Generation>) -> Result<()> {
        let next = {
            let mut schedule = lock(&self.schedule);
            if !schedule
                .flushing
                .as_ref()
                .is_some_and(|flushing| Arc::ptr_eq(flushing, generation))
            {
                return Ok(());
            }
            schedule.flushing = None;
            self.flushing.store(false, Ordering::Release);
            schedule.sinking.clone()
        };
        if let Some(next) = next
            && next.full.load(Ordering::Acquire)
        {
            self.start_flush(run, &next)?;
        }
        self.notify_progress();
        Ok(())
    }

    /// Runs a task; returns the number of tasks of the group's next stage, which counts when
    /// the task completes the stage.
    fn execute_task(
        &self,
        run: CopyRun<'_>,
        generation: &Generation,
        flush: &Flush,
        task: Task,
    ) -> Result<usize> {
        let group = &flush.groups[task.group];
        match (task.stage, &group.source) {
            (Stage::Sort, &GroupSource::HashGroup(index)) => {
                let sort = generation.sort.read().unwrap_or_else(PoisonError::into_inner);
                self.input.strategy().sort_column_data(&sort, index)?;
                Ok(group.chunks.div_ceil(flush.chunks_per_task))
            }
            (Stage::Materialize, &GroupSource::HashGroup(index)) => {
                let sort = generation.sort.read().unwrap_or_else(PoisonError::into_inner);
                self.input.strategy().materialize_column_data(&sort, index)?;
                Ok(1)
            }
            (Stage::Plan, source) => {
                let plan = match source {
                    GroupSource::Partition(key) => self.plan_direct_group(run, group, key)?,
                    &GroupSource::HashGroup(index) => {
                        let sort = generation.sort.read().unwrap_or_else(PoisonError::into_inner);
                        let rows = self
                            .input
                            .strategy()
                            .get_column_data(&sort, index)?
                            .ok_or_else(|| Error::internal("partitioned COPY lost the rows of a group"))?;
                        drop(sort);
                        self.plan_sorted_group(run, group, into_columns(rows)?)?
                    }
                };
                let units = plan.units.len();
                group
                    .plan
                    .set(plan)
                    .map_err(|_| Error::internal("partitioned COPY plans a group twice"))?;
                Ok(units)
            }
            (Stage::Write, _) => {
                self.write_unit(run, group, task.index)?;
                Ok(0)
            }
            _ => Err(Error::internal("invalid stage of a partitioned COPY")),
        }
    }

    fn plan_direct_group(&self, run: CopyRun<'_>, group: &Group, key: &PartitionKey) -> Result<GroupPlan> {
        let rows = group.shared_rows()?;
        let columns = RowColumns {
            written: &self.direct_columns,
            partition: &[],
        };
        let partitions = plan_partitions(&run.op.options, &rows, columns, Some(key))?;
        Ok(self.plan_writes(partitions))
    }

    fn plan_sorted_group(
        &self,
        run: CopyRun<'_>,
        group: &Group,
        rows: ColumnDataCollection,
    ) -> Result<GroupPlan> {
        let options = &run.op.options;
        let columns = RowColumns {
            written: &self.sorted_columns,
            partition: &options.partition_columns,
        };
        // An ordered copy without partitions has one, without values.
        let key = if options.partition_columns.is_empty() {
            Some(PartitionKey::new(Vec::new())?)
        } else {
            None
        };
        let partitions = plan_partitions(options, &rows, columns, key.as_ref())?;
        *lock(&group.rows) = Some(Arc::new(rows));
        Ok(self.plan_writes(partitions))
    }

    /// Decides which partitions are written now, and which are buffered (`RegisterBatch`,
    /// `FinalizeBatching`).
    fn plan_writes(&self, partitions: Vec<PlannedPartition>) -> GroupPlan {
        let mut runs = Vec::with_capacity(partitions.len());
        let mut units = Vec::new();
        let delayed = lock(&self.delayed);
        for (index, partition) in partitions.iter().enumerate() {
            if partition.rows as u64 >= self.flush_threshold && !delayed.buffers.contains_key(&partition.key)
            {
                runs.push(Some(Run {
                    batches: partition.batches.len(),
                    state: Mutex::new(RunState {
                        write: Some(self.files.acquire(&partition.key)),
                        prepared: BTreeMap::new(),
                        next: 0,
                        writing: false,
                    }),
                }));
                units.extend((0..partition.batches.len()).map(|batch| WriteUnit::Batch {
                    partition: index,
                    batch,
                }));
            } else {
                runs.push(None);
                units.push(WriteUnit::Delay { partition: index });
            }
        }
        GroupPlan {
            partitions,
            runs,
            units,
        }
    }

    fn write_unit(&self, run: CopyRun<'_>, group: &Group, unit: usize) -> Result<()> {
        let plan = group
            .plan
            .get()
            .ok_or_else(|| Error::internal("partitioned COPY writes a group without a plan"))?;
        match plan.units[unit] {
            WriteUnit::Batch { partition, batch } => {
                let columns = match group.source {
                    GroupSource::Partition(_) => &self.direct_columns,
                    GroupSource::HashGroup(_) => &self.sorted_columns,
                };
                let planned = plan.partitions[partition].batches[batch];
                let rows = RowRange::new(group.shared_rows()?, Arc::clone(columns), planned);
                let state = plan.runs[partition]
                    .as_ref()
                    .ok_or_else(|| Error::internal("partitioned COPY writes a delayed partition"))?;
                self.write_batch(
                    run,
                    &plan.partitions[partition].key,
                    state,
                    batch,
                    rows.size_in_bytes(planned),
                    rows,
                )
            }
            WriteUnit::Delay { partition } => {
                let planned = &plan.partitions[partition];
                let rows = self.delayed_rows(group, planned)?;
                let batches = planned.batches.iter().map(|batch| batch.rows).collect();
                match self.buffer_or_take_ready(&planned.key, rows, batches)? {
                    Some(ready) => self.write_delayed_partition(run, &planned.key, ready),
                    None => Ok(()),
                }
            }
        }
    }

    /// Encodes batch `index` of a run, then writes the batches that are next in order unless
    /// another thread is doing so (`PreparePartitionBatch`, `FlushPreparedPartitionRun`).
    fn write_batch(
        &self,
        run: CopyRun<'_>,
        key: &PartitionKey,
        writes: &Run,
        index: usize,
        bytes: u64,
        batch: impl CopyBatch + 'static,
    ) -> Result<()> {
        let write = lock(&writes.state)
            .write
            .clone()
            .ok_or_else(|| Error::internal("partitioned COPY without a partition to write"))?;
        if !run.op.can_prepare(run.global) {
            // Batches are encoded against the state of a file: open the first one.
            self.files.open(run, key, &write)?;
        }
        let prepared = run
            .op
            .prepare_batch(run.global, batch, bytes, FileTarget::Partition)?;
        let mut state = lock(&writes.state);
        state.prepared.insert(index, prepared);
        if state.writing {
            return Ok(());
        }
        state.writing = true;
        loop {
            let next = state.next;
            let Some(batch) = state.prepared.remove(&next) else {
                break;
            };
            state.next += 1;
            drop(state);
            self.files.write_batch(run, key, &write, next == 0, batch)?;
            state = lock(&writes.state);
        }
        state.writing = false;
        if state.next == writes.batches {
            state.write = None;
            drop(state);
            drop(write);
            self.try_finish_partition(run, key)?;
        }
        Ok(())
    }

    /// At the end, a partition that is written is complete.
    fn try_finish_partition(&self, run: CopyRun<'_>, key: &PartitionKey) -> Result<()> {
        if self.finalizing.load(Ordering::Relaxed) && lock(&self.schedule).sinking.is_none() {
            self.files.finish_partition(run, key)?;
        }
        Ok(())
    }

    // Partitions buffered across generations.

    /// The types and columns of buffered rows: an ordered copy sorts them again.
    fn delayed_schema(&self) -> (&[LogicalType], bool) {
        if self.input.starts_direct() {
            (&self.input.write_types, false)
        } else {
            (&self.input.sorted_types, true)
        }
    }

    /// The rows of a planned partition, to be buffered.
    fn delayed_rows(&self, group: &Group, partition: &PlannedPartition) -> Result<ColumnDataCollection> {
        if matches!(group.source, GroupSource::Partition(_)) {
            // The group is this partition.
            let rows = lock(&group.rows).take().and_then(Arc::into_inner);
            return rows.ok_or_else(|| Error::internal("partitioned COPY shares a delayed partition"));
        }
        let (types, keeps_sort_columns) = self.delayed_schema();
        let columns: Arc<[usize]> = if keeps_sort_columns {
            (0..types.len()).collect()
        } else {
            Arc::clone(&self.sorted_columns)
        };
        let mut result = self.input.new_rows(types)?;
        let rows = group.shared_rows()?;
        for &batch in &partition.batches {
            RowRange::new(Arc::clone(&rows), Arc::clone(&columns), batch)
                .scan(None, &mut |chunk| result.append(chunk))?;
        }
        result.finish_append();
        Ok(result.collection)
    }

    /// `BufferOrTakeReady`: adds rows to a buffered partition; the partition if it reached the
    /// threshold.
    fn buffer_or_take_ready(
        &self,
        key: &PartitionKey,
        rows: ColumnDataCollection,
        batches: Vec<usize>,
    ) -> Result<Option<DelayedRows>> {
        let mut delayed = lock(&self.delayed);
        let count = if let Some(buffered) = delayed.buffers.get_mut(key) {
            buffered.rows.combine(rows)?;
            buffered.runs += 1;
            buffered.batches.extend(batches);
            buffered.rows.count()
        } else {
            let count = rows.count();
            let buffered = DelayedRows {
                rows,
                runs: 1,
                batches,
            };
            delayed.buffers.insert(key.clone(), buffered);
            count
        };
        Ok(if count as u64 >= self.flush_threshold {
            delayed.buffers.remove(key)
        } else {
            None
        })
    }

    /// `FlushPartitionCollection` / `FlushDelayedPartitionRun`: writes the buffered rows of a
    /// partition as one run.
    fn write_delayed_partition(
        &self,
        run: CopyRun<'_>,
        key: &PartitionKey,
        delayed: DelayedRows,
    ) -> Result<()> {
        let options = &run.op.options;
        let (_, sorted) = self.delayed_schema();
        let DelayedRows {
            mut rows,
            runs,
            mut batches,
        } = delayed;
        if sorted {
            if runs > 1 {
                rows = self.input.sort_partition(&rows)?;
            }
            // DuckDB sorts them again in any case, which leaves full chunks.
            batches = vec![rows.count()];
        }
        let rows = Arc::new(rows);
        let columns = if sorted {
            &self.sorted_columns
        } else {
            &self.direct_columns
        };
        let writes = |batches| Run {
            batches,
            state: Mutex::new(RunState {
                write: Some(self.files.acquire(key)),
                prepared: BTreeMap::new(),
                next: 0,
                writing: false,
            }),
        };
        if options.batch_size_bytes.is_none() {
            let planned = plan_buffered(options, &rows, &batches);
            let writes = writes(planned.len());
            for (index, batch) in planned.into_iter().enumerate() {
                let range = RowRange::new(Arc::clone(&rows), Arc::clone(columns), batch);
                self.write_batch(run, key, &writes, index, range.size_in_bytes(batch), range)?;
            }
            return Ok(());
        }
        // With a byte limit the rows are cut by the size of the batch they are copied to.
        let batches = if packed_chunks(&batches).eq(rows.chunk_row_counts()) {
            self.slice_batches(run, &rows, columns)?
        } else {
            let packed = self.pack_batches(&rows, columns, &batches)?;
            drop(rows);
            self.slice_batches(run, &packed, &self.direct_columns)?
        };
        let writes = writes(batches.len());
        for (index, batch) in batches.into_iter().enumerate() {
            let bytes = batch.collection.size_in_bytes() as u64;
            self.write_batch(run, key, &writes, index, bytes, batch)?;
        }
        Ok(())
    }

    /// The written columns of `rows`, with each batch in chunks of its own that are full but for
    /// the last one.
    fn pack_batches(
        &self,
        rows: &Arc<ColumnDataCollection>,
        columns: &Arc<[usize]>,
        batches: &[usize],
    ) -> Result<ColumnDataCollection> {
        let mut result = self.input.new_rows(&self.input.write_types)?.collection;
        for batch in split_rows(rows, batches.iter().copied()) {
            let mut packed = self.input.new_rows(&self.input.write_types)?;
            RowRange::new(Arc::clone(rows), Arc::clone(columns), batch)
                .scan(None, &mut |chunk| packed.append(chunk))?;
            packed.finish_append();
            result.combine(packed.collection)?;
        }
        Ok(result)
    }

    /// Copies rows to batches of at most the limits' rows and bytes (`CopyBatchSlicer`).
    fn slice_batches(
        &self,
        run: CopyRun<'_>,
        rows: &ColumnDataCollection,
        columns: &[usize],
    ) -> Result<Vec<RawBatch>> {
        let options = &run.op.options;
        let mut slicer = CopyBatchSlicer::new(&self.input.write_types, options.batch_size_bytes)?;
        let mut batches = Vec::new();
        let mut batch = self.input.new_rows(&self.input.write_types)?;
        let mut scan = rows.initialize_scan_columns(columns)?;
        while let Some(chunk) = rows.scan(&mut scan)? {
            let mut offset = 0;
            while offset < chunk.len() {
                let bytes = batch.collection.size_in_bytes() as u64;
                let slice = slicer.slice(&chunk, &mut offset, batch.count(), bytes)?;
                batch.append(slice.as_ref().unwrap_or(&chunk))?;
                let analyzer = BatchAnalyzer::new(
                    batch.count() as u64,
                    batch.collection.size_in_bytes() as u64,
                    options.batch_size,
                    options.batch_size_bytes,
                );
                if analyzer.meets_flush_criteria() {
                    batch.finish_append();
                    let next = self.input.new_rows(&self.input.write_types)?;
                    batches.push(std::mem::replace(&mut batch, next));
                }
            }
        }
        batch.finish_append();
        if batch.count() > 0 {
            batches.push(batch);
        }
        Ok(batches)
    }

    // The end of the copy.

    /// `PartitionedCopy::Finalize`: every thread has combined; the last generation and the
    /// buffered partitions are written in finalize stages ([`Self::finalize_tasks`]).
    pub(super) fn finalize(&self) {
        self.finalizing.store(true, Ordering::Relaxed);
        *lock(&self.stage) = FinalizeStage::Flush;
    }

    /// The generation to write at the end, if one is left.
    fn last_flush(&self, run: CopyRun<'_>) -> Result<Option<Arc<Generation>>> {
        loop {
            let (flushing, sinking) = {
                let schedule = lock(&self.schedule);
                (schedule.flushing.clone(), schedule.sinking.clone())
            };
            if let Some(generation) = flushing {
                let Some(flush) = generation.flush.get() else {
                    return Err(Error::internal(
                        "partitioned COPY ends before every thread has combined",
                    ));
                };
                if !flush.groups.is_empty() {
                    return Ok(Some(generation));
                }
                self.finish_flush(run, &generation)?;
            } else if let Some(generation) = sinking {
                self.start_flush(run, &generation)?;
            } else {
                return Ok(None);
            }
        }
    }

    /// The tasks of the next finalize stage, 0 once the copy is complete.
    pub(super) fn finalize_tasks(
        &self,
        op: &PhysicalCopyToFile,
        ctx: &ExecutionContext,
        global: &CopyGlobal,
    ) -> Result<usize> {
        let threads = ctx.env.threads().max(1);
        let mut stage = lock(&self.stage);
        let run = CopyRun { op, ctx, global };
        if *stage == FinalizeStage::Flush {
            if let Some(generation) = self.last_flush(run)? {
                let chunks: usize = generation
                    .flush
                    .get()
                    .map_or(0, |flush| flush.groups.iter().map(|group| group.chunks).sum());
                return Ok(chunks.clamp(1, threads));
            }
            *stage = FinalizeStage::Drain;
            // `TakeNext`: in partition order.
            let mut delayed = lock(&self.delayed);
            delayed.drain = std::mem::take(&mut delayed.buffers).into_iter().collect();
            sort_partitions(&mut delayed.drain, |(key, _)| key)?;
            delayed.drain.reverse();
            if !delayed.drain.is_empty() {
                return Ok(delayed.drain.len().min(threads));
            }
        }
        if *stage == FinalizeStage::Drain {
            *stage = FinalizeStage::Done;
            self.files.finish_all(run)?;
        }
        Ok(0)
    }

    /// The files a complete copy returns, in the order of their partitions.
    pub(super) fn returned_files(&self) -> Result<Vec<usize>> {
        self.files.returned_files()
    }

    /// A task of the current finalize stage (`PartitionedCopyFinalizeTask`).
    pub(super) fn execute_finalize_task(
        &self,
        op: &PhysicalCopyToFile,
        ctx: &ExecutionContext,
        global: &CopyGlobal,
    ) -> Result<()> {
        let run = CopyRun { op, ctx, global };
        let stage = *lock(&self.stage);
        if stage == FinalizeStage::Flush {
            let flushing = lock(&self.schedule).flushing.clone();
            return flushing.map_or(Ok(()), |generation| self.work(run, &generation, true));
        }
        // `DrainDelayedPartitions`.
        loop {
            ctx.check_interrupted()?;
            let next = lock(&self.delayed).drain.pop();
            let Some((key, rows)) = next else {
                return Ok(());
            };
            self.write_delayed_partition(run, &key, rows)?;
        }
    }
}

impl Group {
    fn shared_rows(&self) -> Result<Arc<ColumnDataCollection>> {
        lock(&self.rows)
            .clone()
            .ok_or_else(|| Error::internal("partitioned COPY lost the rows of a group"))
    }

    /// The first stage and its number of tasks.
    fn first_stage(&self, chunks_per_task: usize) -> (Stage, usize) {
        match self.source {
            GroupSource::Partition(_) => (Stage::Plan, 1),
            GroupSource::HashGroup(_) => (Stage::Sort, self.chunks.div_ceil(chunks_per_task)),
        }
    }
}

impl Flush {
    /// How long a thread waits for the tasks of others before it looks for an interrupt.
    const WAIT: Duration = Duration::from_millis(50);

    /// The next task (`TryAssignTask`): of a group that is being worked on, else of the largest
    /// group not started. With `wait`, `None` means that the flush is complete.
    fn next_task(&self, ctx: &ExecutionContext, wait: bool) -> Result<Option<Task>> {
        let mut board = lock(&self.board);
        loop {
            if board.failed {
                return Ok(None);
            }
            if let Some(active) = board
                .active
                .iter_mut()
                .find(|active| active.assigned < active.tasks)
            {
                let index = active.assigned;
                active.assigned += 1;
                return Ok(Some(Task {
                    group: active.group,
                    stage: active.stage,
                    index,
                }));
            }
            if let Some(group) = board.waiting.pop() {
                let (stage, tasks) = self.groups[group].first_stage(self.chunks_per_task);
                board.active.push_back(ActiveGroup {
                    group,
                    stage,
                    tasks,
                    assigned: 0,
                    completed: 0,
                });
                continue;
            }
            if !wait || board.active.is_empty() {
                return Ok(None);
            }
            board = self
                .progress
                .wait_timeout(board, Self::WAIT)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            ctx.check_interrupted()?;
        }
    }

    /// Counts a finished task; the last one of a stage starts the group's next stage, with
    /// `next_tasks` tasks.
    fn finish_task(&self, task: Task, next_tasks: usize) -> Finished {
        let mut board = lock(&self.board);
        let Some(position) = board.active.iter().position(|active| active.group == task.group) else {
            return Finished::Task;
        };
        let active = &mut board.active[position];
        active.completed += 1;
        if active.completed < active.tasks {
            return Finished::Task;
        }
        active.stage = active.stage.next();
        active.tasks = next_tasks;
        active.assigned = 0;
        active.completed = 0;
        if active.stage == Stage::Done || next_tasks == 0 {
            board.active.remove(position);
            // The rows of the group are written or buffered.
            lock(&self.groups[task.group].rows).take();
        }
        let complete = board.active.is_empty() && board.waiting.is_empty();
        drop(board);
        self.progress.notify_all();
        if complete {
            Finished::Flush
        } else {
            Finished::Stage
        }
    }

    /// A task failed: nobody waits for it.
    fn fail(&self) {
        lock(&self.board).failed = true;
        self.progress.notify_all();
    }
}
