//! Reservoir sampling (DuckDB's `execution/sample/`): `USING SAMPLE n ROWS` keeps a
//! uniform sample of `n` rows, `USING SAMPLE p% (reservoir)` one per block of rows.
//!
//! Small inputs are sampled by random replacement ("fast" sampling); once enough rows
//! have been seen the sample switches to weighted reservoir sampling (Efraimidis and
//! Spirakis, "Weighted Random Sampling", 2005) with uniform weights. The random draws,
//! including libc++'s `std::shuffle`, follow DuckDB exactly, so a `REPEATABLE (seed)`
//! sample selects the same rows.

use roastedduck_buffer::{BufferManager, MemoryReservation, MemoryTag};
use roastedduck_common::{Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::random::RandomEngine;
use roastedduck_function::reservoir::BaseReservoirSampling;
use roastedduck_types::{DataChunk, LogicalType, PhysicalType, SelectionVector, StringT, Vector, kernels};

/// The sample size that switches fast sampling to reservoir sampling, as a number of
/// rows seen divided by [`FIXED_SAMPLE_SIZE`] (`FAST_TO_SLOW_THRESHOLD`).
const FAST_TO_SLOW_THRESHOLD: usize = 60;
/// DuckDB's `FIXED_SAMPLE_SIZE`.
const FIXED_SAMPLE_SIZE: usize = 2048;
/// Spare capacity of the sample chunk, in multiples of the sample size
/// (`FIXED_SAMPLE_SIZE_MULTIPLIER`).
const FIXED_SAMPLE_SIZE_MULTIPLIER: usize = 10;
/// Rows per reservoir of a percentage sample (`RESERVOIR_THRESHOLD`).
const RESERVOIR_THRESHOLD: usize = 100_000;

/// Reservoir vectors stay resident until they are compacted or consumed.
/// Keep each block's charges with the buffers, including during resampling.
#[derive(Debug, Default)]
struct ReservoirMemory {
    manager: Option<BufferManager>,
    reserved: usize,
    slots: usize,
    charges: Vec<MemoryReservation>,
}

impl ReservoirMemory {
    fn reserve(&mut self, bytes: usize) -> Result<()> {
        if let Some(manager) = &self.manager
            && bytes > self.reserved
        {
            let growth = (bytes - self.reserved) as u64;
            self.charges
                .push(manager.reserve_tagged(MemoryTag::Allocator, growth)?);
            self.reserved = bytes;
        }
        Ok(())
    }

    fn reserve_vectors(&mut self, types: &[LogicalType], capacity: usize) -> Result<()> {
        let bytes = types
            .iter()
            .map(|ty| Vector::flat_buffer_bytes(ty, capacity))
            .fold(0, usize::saturating_add);
        let growth = bytes.saturating_sub(self.slots);
        self.reserve(self.reserved.saturating_add(growth))?;
        self.slots = self.slots.max(bytes);
        Ok(())
    }

    /// Copies the rows `rows` of `source` to `target`, from row `start` on. The strings go into
    /// a heap of `target`: the rows stay much longer than the chunk they are from.
    fn copy_rows(&mut self, target: &mut Vector, start: usize, source: &Vector, rows: &[u32]) -> Result<()> {
        let physical_type = source.logical_type().physical_type();
        if physical_type == PhysicalType::Varchar {
            let mut nulls = Vec::new();
            let mut strings = Vec::with_capacity(rows.len());
            for (position, &row) in (start..).zip(rows) {
                if source.is_null(row as usize) {
                    nulls.push(position);
                    strings.push(StringT::default());
                    continue;
                }
                let bytes = source.string_bytes(row as usize);
                if bytes.len() > StringT::INLINE_LENGTH && self.manager.is_some() {
                    let growth = target.string_heap_growth(bytes.len());
                    self.reserve(self.reserved.saturating_add(growth))?;
                }
                strings.push(target.add_string(bytes));
            }
            target.values_mut::<StringT>()[start..start + rows.len()].copy_from_slice(&strings);
            let capacity = target.capacity();
            target.validity_mut().set_all_invalid(nulls, capacity);
            return Ok(());
        }
        let mut copied = source.slice(&SelectionVector::new(rows));
        if matches!(
            physical_type,
            PhysicalType::List | PhysicalType::Array | PhysicalType::Struct
        ) {
            copied = copied.compacted(rows.len());
        }
        #[allow(clippy::cast_possible_truncation, reason = "reservoir offsets fit u32")]
        let positions: Vec<u32> = (start..start + rows.len()).map(|row| row as u32).collect();
        kernels::scatter(&copied, target, &positions)
    }

    fn account_for_heaps(&mut self, columns: &[Vector]) -> Result<()> {
        let bytes = columns.iter().map(Vector::retained_buffer_bytes).sum();
        self.reserve(bytes)
    }
}

/// A sample of up to `sample_count` rows (DuckDB's `ReservoirSample`).
#[derive(Debug)]
pub struct ReservoirSample {
    sample_count: usize,
    base: BaseReservoirSampling,
    /// The sampled rows and rows kept for later replacement; `sel` maps sample slots to
    /// its rows.
    reservoir: Option<Vec<Vector>>,
    reservoir_len: usize,
    types: Vec<LogicalType>,
    sel: Vec<u32>,
    sel_size: usize,
    vectors: ReservoirMemory,
    indexes: ReservoirMemory,
}

impl ReservoirSample {
    pub fn new(sample_count: usize, seed: u64) -> Self {
        Self {
            sample_count,
            base: BaseReservoirSampling::new(seed),
            reservoir: None,
            reservoir_len: 0,
            types: Vec::new(),
            sel: Vec::new(),
            sel_size: 0,
            vectors: ReservoirMemory::default(),
            indexes: ReservoirMemory::default(),
        }
    }

    pub(crate) fn with_manager(mut self, manager: Option<BufferManager>) -> Self {
        self.vectors.manager.clone_from(&manager);
        self.indexes.manager = manager;
        self
    }

    /// Whether weighted reservoir sampling is in use (`SamplingState::RESERVOIR`).
    fn is_weighted(&self) -> bool {
        self.base.weight_count() != 0
    }

    pub(crate) fn active_sample_count(&self) -> usize {
        if self.is_weighted() {
            self.base.weight_count()
        } else {
            self.sel_size
        }
    }

    fn capacity(&self) -> usize {
        self.sample_count + FIXED_SAMPLE_SIZE_MULTIPLIER * self.sample_count.min(FIXED_SAMPLE_SIZE)
    }

    /// A random permutation prefix of `0..range` (`GetRandomizedVector`).
    fn randomized_vector(&mut self, range: u32, size: u32) -> Vec<u32> {
        let mut result: Vec<u32> = (0..range).collect();
        for i in 0..size {
            let shuffle = self.base.random.next_random_integer32_in(i, range);
            if shuffle != i {
                result.swap(i as usize, shuffle as usize);
            }
        }
        result
    }

    /// Appends rows `rows` of `chunk` to the reservoir (`UpdateSampleAppend`).
    fn append_rows(&mut self, chunk: &DataChunk, rows: &[u32]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        // A valid request for a billion rows may receive just a handful.
        // Grow the actual storage geometrically, independent of the sample limit.
        let needed = self.reservoir_len + rows.len();
        let capacity = needed.next_power_of_two().min(self.capacity()).max(needed);
        self.vectors.reserve_vectors(&self.types, capacity)?;
        let reservoir = self.reservoir.get_or_insert_with(|| {
            self.types
                .iter()
                .map(|ty| Vector::flat(ty.clone(), capacity))
                .collect()
        });
        for (column, source) in reservoir.iter_mut().zip(chunk.columns()) {
            column.resize(capacity);
            self.vectors.copy_rows(column, self.reservoir_len, source, rows)?;
        }
        self.reservoir_len += rows.len();
        self.vectors.account_for_heaps(reservoir)
    }

    /// Adds rows until the sample is full; returns how many were taken (`FillReservoir`).
    fn fill_reservoir(&mut self, chunk: &DataChunk) -> Result<usize> {
        if self.reservoir.is_none() {
            self.types = chunk.columns().iter().map(|c| c.logical_type().clone()).collect();
        }
        let start = self.active_sample_count();
        if self.reservoir_len >= self.sample_count {
            return Ok(0);
        }
        let ingested = (self.sample_count - self.reservoir_len).min(chunk.len());
        #[allow(
            clippy::cast_possible_truncation,
            reason = "chunks hold at most a vector of rows"
        )]
        let random = self.randomized_vector(ingested as u32, ingested as u32);
        if start + ingested > self.sel.len() {
            let capacity = (start + ingested).next_power_of_two().min(self.sample_count);
            self.indexes.reserve(capacity * size_of::<u32>())?;
            self.sel.reserve_exact(capacity - self.sel.len());
            self.sel.resize(capacity, 0);
        }
        for i in 0..ingested {
            #[allow(clippy::cast_possible_truncation, reason = "sample indexes fit u32")]
            {
                self.sel[start + i] = (start + i) as u32;
            }
        }
        self.append_rows(chunk, &random[..ingested])?;
        self.sel_size += ingested;
        Ok(ingested)
    }

    /// Rows of `chunk_length` new rows to take into the sample, replacing random sampled
    /// rows (`GetReplacementIndexesFast`).
    fn replacement_indexes_fast(&mut self, sample_offset: usize, chunk_length: usize) -> Vec<u32> {
        #[allow(clippy::cast_precision_loss, reason = "as DuckDB")]
        let weight_other =
            chunk_length as f64 / (self.base.num_entries_seen_total + chunk_length as u64) as f64;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "round to a count"
        )]
        let num_to_pop = (weight_other * self.sample_count as f64).round() as u32;
        if num_to_pop == 0 {
            return Vec::new();
        }
        #[allow(clippy::cast_possible_truncation, reason = "chunk and sample sizes fit u32")]
        let chunk_indexes = self.randomized_vector(chunk_length as u32, num_to_pop);
        #[allow(clippy::cast_possible_truncation, reason = "sample sizes fit u32")]
        let sel_indexes = self.randomized_vector(self.sel_size as u32, num_to_pop);
        let mut result = Vec::with_capacity(num_to_pop as usize);
        for i in 0..num_to_pop as usize {
            result.push(chunk_indexes[i]);
            #[allow(clippy::cast_possible_truncation, reason = "reservoir offsets fit u32")]
            {
                self.sel[sel_indexes[i] as usize] = (sample_offset + i) as u32;
            }
        }
        result
    }

    /// Rows of the new chunk that replace the lightest sampled rows
    /// (`GetReplacementIndexesSlow`).
    fn replacement_indexes_slow(&mut self, sample_offset: usize, chunk_length: usize) -> Vec<u32> {
        let mut remaining = chunk_length as u64;
        let mut result = Vec::new();
        let mut base_offset = 0u64;
        while let Some((offset, slot)) = self.base.next_in_chunk(remaining) {
            #[allow(clippy::cast_possible_truncation, reason = "reservoir offsets fit u32")]
            {
                self.sel[slot] = (sample_offset + result.len()) as u32;
            }
            remaining -= offset;
            base_offset += offset;
            #[allow(clippy::cast_possible_truncation, reason = "rows of one chunk")]
            result.push(base_offset as u32);
        }
        result
    }

    /// Switches to weighted reservoir sampling (`ConvertToReservoirSample`).
    fn convert_to_reservoir_sample(&mut self) {
        self.base.fill_weights(self.sel_size);
    }

    /// Compacts the reservoir to the sampled rows (`Vacuum` through `Copy`).
    fn vacuum(&mut self) -> Result<()> {
        let Some(reservoir) = &self.reservoir else {
            return Ok(());
        };
        let keep = self.active_sample_count().min(self.sample_count);
        let capacity = self.capacity();
        let mut memory = ReservoirMemory {
            manager: self.vectors.manager.clone(),
            ..ReservoirMemory::default()
        };
        memory.reserve_vectors(&self.types, capacity)?;
        let mut compacted = Vec::with_capacity(reservoir.len());
        for column in reservoir {
            let mut vector = Vector::flat(column.logical_type().clone(), capacity);
            memory.copy_rows(&mut vector, 0, column, &self.sel[..keep])?;
            compacted.push(vector);
        }
        memory.account_for_heaps(&compacted)?;
        self.reservoir = Some(compacted);
        self.vectors = memory;
        self.reservoir_len = keep;
        for (index, slot) in self.sel[..keep].iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation, reason = "sample indexes fit u32")]
            {
                *slot = index as u32;
            }
        }
        Ok(())
    }

    /// Adds a chunk of input rows (`AddToReservoir`).
    pub fn add_to_reservoir(&mut self, chunk: &DataChunk) -> Result<()> {
        if chunk.is_empty() || (self.reservoir.is_none() && self.capacity() == 0) {
            return Ok(());
        }
        let consumed = self.fill_reservoir(chunk)?;
        self.base.num_entries_seen_total += consumed as u64;
        if consumed == chunk.len() {
            return Ok(());
        }
        if consumed != 0 {
            let rest: Vec<u32> = (consumed..chunk.len()).map(|row| row as u32).collect();
            let sel = SelectionVector::new(rest);
            let slice = DataChunk::new(
                chunk.columns().iter().map(|column| column.slice(&sel)).collect(),
                chunk.len() - consumed,
            );
            return self.add_to_reservoir(&slice);
        }
        let rows = if self.is_weighted() {
            self.replacement_indexes_slow(self.reservoir_len, chunk.len())
        } else {
            self.replacement_indexes_fast(self.reservoir_len, chunk.len())
        };
        if rows.is_empty() {
            self.base.num_entries_seen_total += chunk.len() as u64;
            return Ok(());
        }
        self.append_rows(chunk, &rows)?;
        self.base.num_entries_seen_total += chunk.len() as u64;
        if !self.is_weighted()
            && self.base.num_entries_seen_total >= (FIXED_SAMPLE_SIZE * FAST_TO_SLOW_THRESHOLD) as u64
        {
            self.indexes.reserve(
                self.sel.capacity() * size_of::<u32>() + self.sel_size * BaseReservoirSampling::ENTRY_SIZE,
            )?;
            self.convert_to_reservoir_sample();
        }
        if self.reservoir_len + FIXED_SAMPLE_SIZE * 3 >= self.capacity() {
            self.vacuum()?;
        }
        Ok(())
    }

    /// The next chunk of sampled rows, removing them from the sample (`GetChunk`).
    pub fn get_chunk(&mut self) -> Option<DataChunk> {
        let reservoir = self.reservoir.as_ref()?;
        if self.reservoir_len == 0 {
            return None;
        }
        let collected = self.active_sample_count();
        if collected == 0 {
            return None;
        }
        let (remaining, size) = if collected > STANDARD_VECTOR_SIZE {
            (collected - STANDARD_VECTOR_SIZE, STANDARD_VECTOR_SIZE)
        } else {
            (0, collected)
        };
        let mut selection = vec![0u32; size];
        for i in remaining..collected {
            selection[i - remaining] = if self.is_weighted() {
                let top = self.base.pop_min().unwrap_or(0);
                self.sel[top]
            } else {
                self.sel[i]
            };
            self.sel_size -= 1;
        }
        let sel = SelectionVector::new(selection);
        Some(DataChunk::new(
            reservoir.iter().map(|column| column.slice(&sel)).collect(),
            size,
        ))
    }
}

/// `USING SAMPLE p% (reservoir)`: one reservoir sample per [`RESERVOIR_THRESHOLD`] rows
/// (DuckDB's `ReservoirSamplePercentage`).
#[derive(Debug)]
pub struct ReservoirSamplePercentage {
    manager: Option<BufferManager>,
    random: RandomEngine,
    sample_percentage: f64,
    reservoir_sample_size: usize,
    current_sample: Option<ReservoirSample>,
    finished_samples: Vec<ReservoirSample>,
    current_count: usize,
    finalized: bool,
}

impl ReservoirSamplePercentage {
    pub fn new(percentage: f64, seed: u64) -> Self {
        let mut random = RandomEngine::new(seed);
        let sample_percentage = percentage / 100.0;
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "(idx_t)(...)"
        )]
        let reservoir_sample_size = (sample_percentage * RESERVOIR_THRESHOLD as f64) as usize;
        let current_sample =
            ReservoirSample::new(reservoir_sample_size, u64::from(random.next_random_integer()));
        Self {
            manager: None,
            random,
            sample_percentage,
            reservoir_sample_size,
            current_sample: Some(current_sample),
            finished_samples: Vec::new(),
            current_count: 0,
            finalized: false,
        }
    }

    pub(crate) fn with_manager(mut self, manager: BufferManager) -> Self {
        self.manager = Some(manager);
        self.current_sample = self
            .current_sample
            .take()
            .map(|sample| sample.with_manager(self.manager.clone()));
        self
    }

    pub fn add_to_reservoir(&mut self, input: &DataChunk) -> Result<()> {
        let Some(current) = &mut self.current_sample else {
            return Ok(());
        };
        if self.current_count + input.len() <= RESERVOIR_THRESHOLD {
            self.current_count += input.len();
            return current.add_to_reservoir(input);
        }
        let to_current = RESERVOIR_THRESHOLD - self.current_count;
        let to_next = input.len() - to_current;
        let slice = |from: usize, len: usize| {
            let sel = SelectionVector::new((from..from + len).map(|row| row as u32).collect::<Vec<_>>());
            DataChunk::new(
                input.columns().iter().map(|column| column.slice(&sel)).collect(),
                len,
            )
        };
        if to_current > 0 {
            current.add_to_reservoir(&slice(0, to_current))?;
        }
        if let Some(full) = self.current_sample.take() {
            self.finished_samples.push(full);
        }
        let mut next = ReservoirSample::new(
            self.reservoir_sample_size,
            u64::from(self.random.next_random_integer()),
        )
        .with_manager(self.manager.clone());
        if to_next > 0 {
            next.add_to_reservoir(&slice(to_current, to_next))?;
        }
        self.current_sample = Some(next);
        self.current_count = to_next;
        Ok(())
    }

    /// Resamples the last, partial block to its share of rows (`Finalize`).
    fn finalize(&mut self) -> Result<()> {
        if let Some(mut current) = self.current_sample.take() {
            #[allow(clippy::cast_precision_loss, reason = "as DuckDB")]
            let sampled_more_than_required = self.current_count as f64
                > self.sample_percentage * RESERVOIR_THRESHOLD as f64
                || self.finished_samples.is_empty();
            if self.current_count > 0 && sampled_more_than_required {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    clippy::cast_precision_loss,
                    reason = "round to a count"
                )]
                let size = (self.sample_percentage * self.current_count as f64).round() as usize;
                let mut resampled = ReservoirSample::new(size, u64::from(self.random.next_random_integer()))
                    .with_manager(self.manager.clone());
                while let Some(chunk) = current.get_chunk() {
                    if chunk.is_empty() {
                        break;
                    }
                    resampled.add_to_reservoir(&chunk)?;
                }
                self.finished_samples.push(resampled);
            } else {
                self.finished_samples.push(current);
            }
        }
        self.finalized = true;
        Ok(())
    }

    /// Finalize the last reservoir before measuring the output cardinality.
    pub(crate) fn output_count(&mut self) -> Result<usize> {
        if !self.finalized {
            self.finalize()?;
        }
        Ok(self
            .finished_samples
            .iter()
            .map(ReservoirSample::active_sample_count)
            .sum())
    }

    pub fn get_chunk(&mut self) -> Result<Option<DataChunk>> {
        if !self.finalized {
            self.finalize()?;
        }
        while let Some(front) = self.finished_samples.first_mut() {
            if let Some(chunk) = front.get_chunk()
                && !chunk.is_empty()
            {
                return Ok(Some(chunk));
            }
            self.finished_samples.remove(0);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_buffer::BufferManagerConfig;
    use roastedduck_common::ErrorKind;
    use roastedduck_types::Value;

    #[test]
    fn reservoir_charges_string_storage_and_releases_it_on_error() -> Result<()> {
        let manager = BufferManager::new(BufferManagerConfig {
            memory_limit: Some(1 << 20),
            ..BufferManagerConfig::default()
        })?;
        let baseline = manager.used_memory();
        let strings = Vector::constant(&Value::varchar("x".repeat(1000)))?;
        let input = DataChunk::new(vec![strings], 512);
        {
            let mut sample = ReservoirSample::new(2048, 42).with_manager(Some(manager.clone()));
            sample.add_to_reservoir(&input)?;
            assert!(manager.used_memory() >= baseline + 512_000);
            let error = sample
                .add_to_reservoir(&input)
                .expect_err("string heap exceeds the budget");
            assert_eq!(error.kind(), ErrorKind::OutOfMemory);
        }
        assert_eq!(manager.used_memory(), baseline);
        let mut small = ReservoirSample::new(10, 42).with_manager(Some(manager.clone()));
        small.add_to_reservoir(&input)?;
        assert_eq!(small.get_chunk().map(|chunk| chunk.len()), Some(10));
        drop(small);
        assert_eq!(manager.used_memory(), baseline);
        Ok(())
    }

    #[test]
    fn large_row_target_only_reserves_the_input_received() -> Result<()> {
        let manager = BufferManager::new(BufferManagerConfig {
            memory_limit: Some(1 << 20),
            ..BufferManagerConfig::default()
        })?;
        let mut sample = ReservoirSample::new(1_000_000_000, 42).with_manager(Some(manager));
        let input = DataChunk::new(vec![Vector::constant(&Value::integer(1))?], 1);
        sample.add_to_reservoir(&input)?;
        assert_eq!(sample.sel.len(), 1);
        assert_eq!(sample.get_chunk().map(|chunk| chunk.len()), Some(1));
        Ok(())
    }
}
