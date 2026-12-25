//! Rows radix-partitioned on a hash column (DuckDB's `PartitionedTupleData` /
//! `RadixPartitionedTupleData`).
//!
//! Each partition is its own [`TupleDataCollection`]. An append computes the partition of
//! every row, orders the rows by partition with one selection vector, reserves space in
//! each touched partition and scatters everything in one pass.

use std::sync::Arc;

use roastedduck_buffer::{BufferManager, MemoryTag};
use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{DataChunk, PhysicalType};

use crate::collection::{ChunkIterator, TupleDataCollection};
use crate::format::ChunkFormat;
use crate::layout::TupleDataLayout;
use crate::radix::RadixPartitioning;
use crate::row::load;
use crate::scatter::compute_heap_sizes;
use crate::segment::NewStates;
use crate::state::{ChunkState, PinProperties, PinState};

/// Per-thread state of appends to a [`PartitionedTupleData`]
/// (`PartitionedTupleDataAppendState`).
#[derive(Debug)]
pub struct PartitionedAppendState {
    partition_indices: Vec<u32>,
    /// Rows ordered by partition: position `k` holds input row `partition_sel[k]`.
    partition_sel: Vec<u32>,
    /// Position of input row `i` among the partition-ordered rows (indexed by input row).
    reverse_partition_sel: Vec<u32>,
    /// Rows per partition in the current append.
    counts: Vec<u32>,
    /// Partitions with rows in the current append, ascending.
    touched: Vec<u32>,
    /// Scratch: next position of each partition's run.
    offsets: Vec<u32>,
    pin_states: Vec<PinState>,
    /// Row locations of the last append, in partition order.
    pub chunk_state: ChunkState,
}

impl PartitionedAppendState {
    /// Where input row `i` of the last append ended up in `chunk_state`.
    pub fn reverse_partition_sel(&self) -> &[u32] {
        &self.reverse_partition_sel
    }

    /// The input rows of the last append in partition order.
    pub fn partition_sel(&self) -> &[u32] {
        &self.partition_sel
    }
}

/// Radix-partitioned rows; see the module documentation.
#[derive(Debug)]
pub struct PartitionedTupleData {
    buffer_manager: BufferManager,
    layout: Arc<TupleDataLayout>,
    tag: MemoryTag,
    radix_bits: usize,
    hash_column: usize,
    partitions: Vec<TupleDataCollection>,
    count: usize,
}

impl PartitionedTupleData {
    /// `2^radix_bits` partitions of rows of `layout`, partitioned on the `UBIGINT` hash in
    /// column `hash_column`.
    pub fn new(
        buffer_manager: BufferManager,
        layout: Arc<TupleDataLayout>,
        tag: MemoryTag,
        radix_bits: usize,
        hash_column: usize,
    ) -> Result<Self> {
        if radix_bits > RadixPartitioning::MAX_RADIX_BITS {
            return Err(Error::internal(
                "radix_bits higher than RadixPartitioning::MAX_RADIX_BITS encountered in RadixBitsSwitch",
            ));
        }
        if layout
            .types()
            .get(hash_column)
            .map(roastedduck_types::LogicalType::physical_type)
            != Some(PhysicalType::UInt64)
        {
            return Err(Error::internal(
                "the hash column of a partitioned collection must be UBIGINT",
            ));
        }
        let mut partitions = Vec::with_capacity(RadixPartitioning::number_of_partitions(radix_bits));
        for index in 0..RadixPartitioning::number_of_partitions(radix_bits) {
            let mut partition = TupleDataCollection::new(buffer_manager.clone(), Arc::clone(&layout), tag)?;
            partition.set_partition_index(index);
            partitions.push(partition);
        }
        Ok(Self {
            buffer_manager,
            layout,
            tag,
            radix_bits,
            hash_column,
            partitions,
            count: 0,
        })
    }

    /// An empty partitioned collection like this one but with `radix_bits` bits.
    pub fn with_radix_bits(&self, radix_bits: usize) -> Result<Self> {
        Self::new(
            self.buffer_manager.clone(),
            Arc::clone(&self.layout),
            self.tag,
            radix_bits,
            self.hash_column,
        )
    }

    pub fn layout(&self) -> &TupleDataLayout {
        &self.layout
    }

    pub fn radix_bits(&self) -> usize {
        self.radix_bits
    }

    pub fn partition_count(&self) -> usize {
        self.partitions.len()
    }

    pub fn partitions(&self) -> &[TupleDataCollection] {
        &self.partitions
    }

    pub fn partitions_mut(&mut self) -> &mut [TupleDataCollection] {
        &mut self.partitions
    }

    /// Takes the partitions out, leaving empty ones behind.
    pub fn take_partitions(&mut self) -> Vec<TupleDataCollection> {
        let empty = self
            .partitions
            .iter()
            .enumerate()
            .map(|(index, partition)| {
                let mut empty = partition.empty_like();
                empty.set_partition_index(index);
                empty
            })
            .collect();
        self.count = 0;
        std::mem::replace(&mut self.partitions, empty)
    }

    /// Total rows.
    pub fn count(&self) -> usize {
        self.count
    }

    /// Bytes held by all partitions.
    pub fn size_in_bytes(&self) -> usize {
        self.partitions
            .iter()
            .map(TupleDataCollection::size_in_bytes)
            .sum()
    }

    /// Bytes of the blocks of all partitions, however full they are.
    pub fn allocated_size_in_bytes(&self) -> usize {
        self.partitions
            .iter()
            .map(TupleDataCollection::allocated_size_in_bytes)
            .sum()
    }

    /// Adds every partition's size and row count to `sizes` / `counts`.
    pub fn add_sizes_and_counts(&self, sizes: &mut [usize], counts: &mut [usize]) {
        for ((partition, size), count) in self.partitions.iter().zip(sizes).zip(counts) {
            *size += partition.size_in_bytes();
            *count += partition.count();
        }
    }

    /// A state for appending from one thread.
    pub fn initialize_append_state(&mut self, properties: PinProperties) -> PartitionedAppendState {
        let partitions = self.partitions.len();
        let column_ids = (0..self.layout.column_count()).collect();
        PartitionedAppendState {
            partition_indices: Vec::with_capacity(STANDARD_VECTOR_SIZE),
            partition_sel: Vec::with_capacity(STANDARD_VECTOR_SIZE),
            reverse_partition_sel: vec![0; STANDARD_VECTOR_SIZE],
            counts: vec![0; partitions],
            touched: Vec::new(),
            offsets: vec![0; partitions],
            pin_states: (0..partitions).map(|_| PinState::new(properties)).collect(),
            chunk_state: ChunkState::new(column_ids),
        }
    }

    /// Appends all rows of `chunk`.
    pub fn append(&mut self, state: &mut PartitionedAppendState, chunk: &DataChunk) -> Result<()> {
        let formats = ChunkFormat::new(chunk)?;
        self.append_formatted(state, &formats, None, chunk.len())
    }

    /// Appends rows `sel[..count]` (or the first `count`) of formatted input
    /// (`AppendUnified`).
    pub fn append_formatted(
        &mut self,
        state: &mut PartitionedAppendState,
        formats: &ChunkFormat<'_>,
        sel: Option<&[u32]>,
        count: usize,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let hashes = formats.column(self.hash_column);
        state.partition_indices.clear();
        let radix_bits = self.radix_bits;
        let partition =
            |hash: [u8; 8]| RadixPartitioning::partition_index(u64::from_ne_bytes(hash), radix_bits) as u32;
        match (hashes.flat_words(), sel) {
            (Some(words), None) => {
                let partitions = words[..count].iter().map(|&hash| partition(hash));
                state.partition_indices.extend(partitions);
            }
            (Some(words), Some(sel)) => {
                let partitions = sel[..count].iter().map(|&row| partition(words[row as usize]));
                state.partition_indices.extend(partitions);
            }
            (None, _) => state.partition_indices.extend((0..count).map(|i| {
                let row = sel.map_or(i, |sel| sel[i] as usize);
                let mut hash = [0u8; 8];
                hash.copy_from_slice(hashes.slot_bytes(hashes.slot(row), 8));
                partition(hash)
            })),
        }
        let single = build_partition_sel(state, sel, count);
        if let Some(partition_index) = single {
            self.partitions[partition_index].append_formatted_with(
                &mut state.pin_states[partition_index],
                &mut state.chunk_state,
                formats,
                sel,
                count,
            )?;
        } else {
            if !self.layout.all_constant() {
                compute_heap_sizes(
                    &self.layout,
                    formats,
                    Some(&state.partition_sel),
                    count,
                    &mut state.chunk_state.heap_sizes,
                )?;
            }
            self.build_buffer_space(state, NewStates::Empty)?;
            self.partitions[0].scatter(&mut state.chunk_state, formats, Some(&state.partition_sel), count);
        }
        self.count += count;
        Ok(())
    }

    /// Appends rows found by an iterator over another collection with the same layout
    /// (used for repartitioning), which gave up their aggregate states.
    fn append_rows(
        &mut self,
        state: &mut PartitionedAppendState,
        input: &ChunkState,
        count: usize,
    ) -> Result<()> {
        let offset = self.layout.offsets()[self.hash_column];
        state.partition_indices.clear();
        for row in &input.row_locations[..count] {
            // SAFETY: the input rows are pinned rows of this layout; the hash column holds
            // a `u64`.
            let hash = unsafe { load::<u64>(row.as_ptr().add(offset)) };
            state
                .partition_indices
                .push(RadixPartitioning::partition_index(hash, self.radix_bits) as u32);
        }
        let single = build_partition_sel(state, None, count);
        let built = if let Some(partition_index) = single {
            state.chunk_state.heap_sizes[..count].copy_from_slice(&input.heap_sizes[..count]);
            self.partitions[partition_index].build(
                &mut state.pin_states[partition_index],
                &mut state.chunk_state,
                0,
                count,
                NewStates::Copied,
            )
        } else {
            for (target, &source) in state.chunk_state.heap_sizes.iter_mut().zip(&state.partition_sel) {
                *target = input.heap_sizes[source as usize];
            }
            self.build_buffer_space(state, NewStates::Copied)
        };
        if let Err(error) = built {
            // Some partitions may have rows whose states were not copied. The other states of
            // these partitions are lost.
            for partition in &self.partitions {
                partition.take_states();
            }
            return Err(error);
        }
        let sel = single.is_none().then_some(state.partition_sel.as_slice());
        self.partitions[0].copy_rows(&state.chunk_state, input, sel, count);
        match single {
            Some(partition) => self.partitions[partition].own_states(),
            None => {
                for &partition in &state.touched {
                    self.partitions[partition as usize].own_states();
                }
            }
        }
        self.count += count;
        Ok(())
    }

    /// Reserves each touched partition's rows at its range of the partition-ordered chunk.
    fn build_buffer_space(&mut self, state: &mut PartitionedAppendState, states: NewStates) -> Result<()> {
        let mut offset = 0;
        for &partition_index in &state.touched {
            let length = state.counts[partition_index as usize] as usize;
            let partition = &mut self.partitions[partition_index as usize];
            partition.build(
                &mut state.pin_states[partition_index as usize],
                &mut state.chunk_state,
                offset,
                length,
                states,
            )?;
            offset += length;
        }
        Ok(())
    }

    /// Releases (or stores) every pin of `state` (`FlushAppendState`).
    pub fn flush_append_state(&mut self, state: &mut PartitionedAppendState) {
        for (partition, pin_state) in self.partitions.iter().zip(&mut state.pin_states) {
            partition.finalize_pin_state(pin_state);
        }
    }

    /// Moves every row of `other` (same radix bits) into this collection (`Combine`).
    pub fn combine(&mut self, mut other: PartitionedTupleData) -> Result<()> {
        if other.count == 0 {
            return Ok(());
        }
        if other.partitions.len() != self.partitions.len() {
            return Err(Error::internal(
                "combining partitioned data with different partition counts",
            ));
        }
        for (target, source) in self.partitions.iter_mut().zip(other.partitions.drain(..)) {
            target.combine(source)?;
        }
        self.count += other.count;
        Ok(())
    }

    /// Removes all rows.
    pub fn reset(&mut self) {
        for partition in &mut self.partitions {
            partition.reset();
        }
        self.count = 0;
    }

    /// Releases every stored pin.
    pub fn unpin(&self) {
        for partition in &self.partitions {
            partition.unpin();
        }
    }

    /// Moves every row into `target`, which has at least as many radix bits
    /// (`Repartition`). Partitions are consumed chunk by chunk, so memory is freed as it goes.
    pub fn repartition(&mut self, target: &mut PartitionedTupleData) -> Result<()> {
        if self.layout.types() != target.layout.types() {
            return Err(Error::internal("repartitioning into a different layout"));
        }
        if self.partitions.len() == target.partitions.len() {
            let partitions = self.take_partitions();
            let count: usize = partitions.iter().map(TupleDataCollection::count).sum();
            for (into, from) in target.partitions.iter_mut().zip(partitions) {
                into.combine(from)?;
            }
            target.count += count;
            return Ok(());
        }
        if self.partitions.len() > target.partitions.len() {
            return Err(Error::internal(format!(
                "PartitionedTupleData::Repartition into fewer partitions ({} -> {})",
                self.partitions.len(),
                target.partitions.len()
            )));
        }
        // Rows that stay pinned could not be freed or spilled while the target fills.
        self.unpin();
        let mut state = target.initialize_append_state(PinProperties::UnpinAfterDone);
        let multiplier = 1 << (target.radix_bits - self.radix_bits);
        for partition_index in 0..self.partitions.len() {
            let partition = &self.partitions[partition_index];
            if partition.count() > 0 {
                // The target owns the states of the rows copied to it. After an error those
                // of the rows left in this partition are lost.
                partition.take_states();
                let mut iterator = ChunkIterator::new(partition, PinProperties::DestroyAfterDone, true)?;
                loop {
                    let count = iterator.current_chunk_count();
                    target.append_rows(&mut state, iterator.chunk_state(), count)?;
                    if !iterator.next_chunk()? {
                        break;
                    }
                }
                // Rows of this partition only go to these target partitions: unpin them.
                let from = partition_index * multiplier;
                for index in from..from + multiplier {
                    target.partitions[index].finalize_pin_state(&mut state.pin_states[index]);
                }
            }
            self.partitions[partition_index].reset();
        }
        target.flush_append_state(&mut state);
        self.count = 0;
        Ok(())
    }

    /// All rows as a single collection (`GetUnpartitioned`).
    pub fn take_unpartitioned(&mut self) -> Result<TupleDataCollection> {
        let mut partitions = self.take_partitions().into_iter();
        let Some(mut result) = partitions.next() else {
            return Err(Error::internal("partitioned data without partitions"));
        };
        for partition in partitions {
            result.combine(partition)?;
        }
        Ok(result)
    }
}

/// Orders the rows of an append by partition (`BuildPartitionSel`). Returns the partition
/// if all rows fall into one.
fn build_partition_sel(
    state: &mut PartitionedAppendState,
    sel: Option<&[u32]>,
    count: usize,
) -> Option<usize> {
    match sel {
        Some(sel) => {
            let rows = sel[..count].iter().max().map_or(0, |&max| max as usize + 1);
            order_by_partition(state, rows, sel[..count].iter().copied())
        }
        None => order_by_partition(state, count, 0..count as u32),
    }
}

/// [`build_partition_sel`] of the rows `input`, all below `rows`.
fn order_by_partition(
    state: &mut PartitionedAppendState,
    rows: usize,
    input: impl ExactSizeIterator<Item = u32>,
) -> Option<usize> {
    count_partitions(state);
    if state.reverse_partition_sel.len() < rows {
        state.reverse_partition_sel.resize(rows, 0);
    }
    let reverse = &mut state.reverse_partition_sel[..rows];
    if let [partition] = state.touched[..] {
        state.partition_sel.clear();
        state.partition_sel.extend(input);
        for (position, &row) in state.partition_sel.iter().enumerate() {
            reverse[row as usize] = position as u32;
        }
        return Some(partition as usize);
    }
    let mut offset = 0;
    for &partition in &state.touched {
        state.offsets[partition as usize] = offset;
        offset += state.counts[partition as usize];
    }
    state.partition_sel.resize(input.len(), 0);
    for (row, &partition) in input.zip(&state.partition_indices) {
        let position = &mut state.offsets[partition as usize];
        reverse[row as usize] = *position;
        state.partition_sel[*position as usize] = row;
        *position += 1;
    }
    None
}

/// Counts the rows of each partition and lists the partitions that have any, in order.
fn count_partitions(state: &mut PartitionedAppendState) {
    /// Up to this many partitions, looking at all of them costs less than a branch per row.
    const FEW: usize = 256;
    for &partition in &state.touched {
        state.counts[partition as usize] = 0;
    }
    state.touched.clear();
    if state.counts.len() <= FEW {
        for &partition in &state.partition_indices {
            state.counts[partition as usize] += 1;
        }
        let partitions = state.counts.iter().zip(0..);
        let touched = partitions.filter_map(|(&count, partition)| (count != 0).then_some(partition));
        state.touched.extend(touched);
        return;
    }
    for &partition in &state.partition_indices {
        let count = &mut state.counts[partition as usize];
        if *count == 0 {
            state.touched.push(partition);
        }
        *count += 1;
    }
    state.touched.sort_unstable();
}
