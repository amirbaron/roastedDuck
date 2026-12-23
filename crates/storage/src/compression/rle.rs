//! Run-length encoding (DuckDB's `rle.cpp`).
//!
//! Segment layout: an 8-byte header with the offset of the run lengths, the run values
//! (`T`) and, at that (8-byte aligned) offset, one `u16` length per run.

use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, PhysicalType, Vector};

use super::primitive::{
    Primitive, align8, align8_floor, result_bytes, unified_values, update_numeric_stats, write_values,
};
use super::segment_reader::{SegmentReader, data_corruption};
use super::{Analyzer, CodecScan, CompressionInfo, CompressionType, Compressor, SegmentScan, Sequential};
use crate::checkpoint::column_checkpointer::{FinishedSegment, SegmentSink};
use crate::statistics::BaseStatistics;
use crate::table::ColumnSegment;
use crate::table::column_segment::PersistentData;
use crate::table_filter::TableFilter;

/// The run length type (`rle_count_t`).
pub(crate) type RleCount = u16;

/// The size of the segment header holding the offset of the run lengths
/// (`RLEConstants::RLE_HEADER_SIZE`).
pub(crate) const RLE_HEADER_SIZE: usize = 8;

/// `ThrowRLE*` of 2.0.1's `rle.cpp`.
fn count_offset_invalid() -> Error {
    data_corruption("Corrupted RLE segment: rle_count_offset is corrupted")
}

fn run_count_array_exhausted() -> Error {
    data_corruption("Corrupted RLE segment: run counts do not cover the segment row count")
}

fn run_count_exceeds_remaining(run_count: RleCount, remaining: usize) -> Error {
    data_corruption(format!(
        "Corrupted RLE segment: run count {run_count} exceeds the remaining row count {remaining}"
    ))
}

/// The scan state of an RLE segment (DuckDB's `RLEScanState` with its `SegmentLayout`).
#[derive(Debug)]
pub(crate) struct RleScanState<T> {
    data: PersistentData,
    /// The offset of the run lengths (`rle_count_offset`).
    rle_count_offset: usize,
    /// Number of value/run-count pairs that fit in both segment regions (`entry_capacity`).
    entry_capacity: usize,
    /// Number of run counts already validated against the segment row count.
    validated_entry_count: usize,
    /// Segment rows not yet covered by validated run counts.
    unvalidated_row_count: usize,
    /// The run being read.
    entry_pos: usize,
    /// How many rows of the run were read.
    position_in_entry: usize,
    /// For the filter last evaluated (by address): which runs pass it, and how many
    /// (DuckDB's `matching_runs` / `matching_run_count`).
    matching_runs: Option<MatchingRuns>,
    _marker: std::marker::PhantomData<T>,
}

/// Which runs of a segment pass a filter.
#[derive(Debug)]
struct MatchingRuns {
    /// The filter's address.
    filter: usize,
    runs: Vec<bool>,
    count: usize,
}

impl<T: Primitive> RleScanState<T> {
    /// `SegmentLayout::ValidateThrough`: validates the run counts through `entry_index`.
    fn validate_through(&mut self, entry_index: usize) -> Result<()> {
        while self.validated_entry_count <= entry_index {
            if self.validated_entry_count >= self.entry_capacity {
                return Err(run_count_array_exhausted());
            }
            let run_count = self.stored_length(self.validated_entry_count);
            if usize::from(run_count) > self.unvalidated_row_count {
                return Err(run_count_exceeds_remaining(run_count, self.unvalidated_row_count));
            }
            self.unvalidated_row_count -= usize::from(run_count);
            self.validated_entry_count += 1;
        }
        Ok(())
    }

    /// `ValidateAllRuns`: the number of runs covering the segment.
    fn validate_all_runs(&mut self) -> Result<usize> {
        let counts = &self.data.bytes()[self.rle_count_offset..];
        let counts = &counts.as_chunks::<{ size_of::<RleCount>() }>().0[..self.entry_capacity];
        while self.unvalidated_row_count > 0 {
            let run_count = counts
                .get(self.validated_entry_count)
                .map(|&raw| RleCount::from_le_bytes(raw))
                .ok_or_else(run_count_array_exhausted)?;
            if usize::from(run_count) > self.unvalidated_row_count {
                return Err(run_count_exceeds_remaining(run_count, self.unvalidated_row_count));
            }
            self.unvalidated_row_count -= usize::from(run_count);
            self.validated_entry_count += 1;
        }
        Ok(self.validated_entry_count)
    }

    /// The stored length of run `entry` (below `entry_capacity`).
    #[inline]
    fn stored_length(&self, entry: usize) -> RleCount {
        RleCount::load(&self.data.bytes()[self.rle_count_offset + entry * size_of::<RleCount>()..])
    }

    /// The stored value of run `entry` (below `entry_capacity`).
    #[inline]
    fn stored_value(&self, entry: usize) -> T {
        T::load(&self.data.bytes()[RLE_HEADER_SIZE + entry * T::SIZE..])
    }

    /// `ValidateAndGetRun`.
    #[inline]
    fn validate_and_get_run(&mut self, entry: usize) -> Result<(T, usize)> {
        self.validate_through(entry)?;
        Ok((self.stored_value(entry), usize::from(self.stored_length(entry))))
    }

    /// `ValidateAndGetCurrentRun`: the current run, past empty runs.
    fn current_run(&mut self) -> Result<(T, usize)> {
        let mut run = self.validate_and_get_run(self.entry_pos)?;
        while run.1 == 0 {
            self.forward_to_next_run()?;
            run = self.validate_and_get_run(self.entry_pos)?;
        }
        Ok(run)
    }

    /// Evaluates `filter` on every run value once per segment (the first part of `RLEFilter`).
    fn matching_runs(&mut self, segment: &ColumnSegment, filter: &TableFilter) -> Result<&MatchingRuns> {
        let key = std::ptr::from_ref(filter) as usize;
        if self.matching_runs.as_ref().is_none_or(|m| m.filter != key) {
            let total = self.validate_all_runs()?;
            let mut values = Vector::flat(segment.logical_type().clone(), total.max(1));
            let stored = &self.data.bytes()[RLE_HEADER_SIZE..RLE_HEADER_SIZE + total * T::SIZE];
            result_bytes::<T>(&mut values, 0, total)?.copy_from_slice(stored);
            let mut sel: Vec<u32> = (0..total as u32).collect();
            filter.select(&values, total, &mut sel)?;
            let mut runs = vec![false; total];
            for &run in &sel {
                runs[run as usize] = true;
            }
            self.matching_runs = Some(MatchingRuns {
                filter: key,
                runs,
                count: sel.len(),
            });
        }
        self.matching_runs
            .as_ref()
            .ok_or_else(|| Error::internal("RLE filter state missing"))
    }

    /// `ForwardToNextRun`.
    fn forward_to_next_run(&mut self) -> Result<()> {
        self.entry_pos += 1;
        if self.entry_pos > self.entry_capacity {
            return Err(run_count_array_exhausted());
        }
        self.position_in_entry = 0;
        Ok(())
    }

    /// `SkipInternal`.
    fn skip_internal(&mut self, mut skip_count: usize) -> Result<()> {
        while skip_count > 0 {
            let (_, run_count) = self.current_run()?;
            let skip_amount = skip_count.min(run_count - self.position_in_entry);
            skip_count -= skip_amount;
            self.position_in_entry += skip_amount;
            if self.position_in_entry >= run_count {
                self.forward_to_next_run()?;
            }
        }
        Ok(())
    }
}

impl<T: Primitive> CodecScan for RleScanState<T> {
    /// `RLEInitScan` / `ReadSegmentLayout`.
    fn init(segment: &ColumnSegment) -> Result<Self> {
        let data = segment.pin_persistent()?;
        let (rle_count_offset, entry_capacity) = {
            let mut reader = SegmentReader::from_segment(data.bytes(), segment, "RLE segment")?;
            let rle_count_offset = reader.read::<u64>()?;
            if rle_count_offset < RLE_HEADER_SIZE as u64 || rle_count_offset > reader.size() as u64 {
                return Err(count_offset_invalid());
            }
            let rle_count_offset = rle_count_offset as usize;
            let value_capacity = (rle_count_offset - RLE_HEADER_SIZE) / T::SIZE;
            let count_capacity = (reader.size() - rle_count_offset) / size_of::<RleCount>();
            reader.get_array::<T>(RLE_HEADER_SIZE, value_capacity)?;
            reader.get_array::<RleCount>(rle_count_offset, count_capacity)?;
            (rle_count_offset, value_capacity.min(count_capacity))
        };
        Ok(Self {
            data,
            rle_count_offset,
            entry_capacity,
            validated_entry_count: 0,
            unvalidated_row_count: segment.count() as usize,
            entry_pos: 0,
            position_in_entry: 0,
            matching_runs: None,
            _marker: std::marker::PhantomData,
        })
    }

    fn never_matches(&mut self, segment: &ColumnSegment, filter: &TableFilter) -> Result<bool> {
        Ok(self.matching_runs(segment, filter)?.count == 0)
    }

    const FILTERS: bool = true;

    /// `RLEFilter`'s fast path: only the rows of matching runs are written and selected.
    fn filter_partial(
        &mut self,
        segment: &ColumnSegment,
        count: usize,
        result: &mut Vector,
        sel: &mut Vec<u32>,
        filter: &TableFilter,
    ) -> Result<()> {
        self.matching_runs(segment, filter)?;
        let matching = std::mem::take(&mut self.matching_runs);
        let runs = matching.as_ref().map_or(&[][..], |m| m.runs.as_slice());
        sel.clear();
        let target = result_bytes::<T>(result, 0, count)?;
        let mut row = 0;
        let outcome = (|| {
            while row < count {
                let (value, run_length) = self.current_run()?;
                let run_count = run_length - self.position_in_entry;
                let take = run_count.min(count - row);
                if runs.get(self.entry_pos).copied().unwrap_or(false) {
                    for slot in target[row * T::SIZE..(row + take) * T::SIZE].chunks_exact_mut(T::SIZE) {
                        value.store(slot);
                    }
                    sel.extend(row as u32..(row + take) as u32);
                }
                row += take;
                if take == run_count {
                    self.forward_to_next_run()?;
                } else {
                    self.position_in_entry += take;
                }
            }
            Ok(())
        })();
        self.matching_runs = matching;
        outcome
    }

    fn skip(&mut self, _segment: &ColumnSegment, count: usize) -> Result<()> {
        self.skip_internal(count)
    }

    /// `CanEmitConstantVector` + `RLEScanConstant`: a whole vector inside one run is a
    /// constant vector.
    fn scan_constant(&mut self, segment: &ColumnSegment, count: usize) -> Result<Option<Vector>> {
        if count != roastedduck_common::STANDARD_VECTOR_SIZE {
            return Ok(None);
        }
        let (value, run_length) = self.current_run()?;
        if run_length - self.position_in_entry < count {
            return Ok(None);
        }
        let mut result = Vector::flat(segment.logical_type().clone(), 1);
        write_values(&mut result, 0, &[value])?;
        result.make_constant();
        self.position_in_entry += count;
        if self.position_in_entry >= run_length {
            self.forward_to_next_run()?;
        }
        Ok(Some(result))
    }

    /// `RLEScanPartialInternal` (always producing a flat vector).
    fn scan_partial(
        &mut self,
        _segment: &ColumnSegment,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        // The target is taken once: runs are often short.
        let mut target = result_bytes::<T>(result, result_offset, count)?;
        while !target.is_empty() {
            let (element, run_length) = self.current_run()?;
            let run_count = run_length - self.position_in_entry;
            let remaining = target.len() / T::SIZE;
            let take = run_count.min(remaining);
            let (run, rest) = target.split_at_mut(take * T::SIZE);
            for slot in run.chunks_exact_mut(T::SIZE) {
                element.store(slot);
            }
            target = rest;
            if run_count > remaining {
                self.position_in_entry += remaining;
                break;
            }
            self.forward_to_next_run()?;
        }
        Ok(())
    }

    const SELECTS: bool = true;

    /// `RLESelect`: writes the run value of the rows of `sel` only.
    fn select_partial(
        &mut self,
        _segment: &ColumnSegment,
        count: usize,
        result: &mut Vector,
        sel: &[u32],
    ) -> Result<()> {
        let target = result_bytes::<T>(result, 0, count)?;
        let mut row = 0;
        let mut selected = sel.iter().map(|&row| row as usize).peekable();
        while row < count {
            let (element, run_length) = self.current_run()?;
            let run_count = run_length - self.position_in_entry;
            let remaining = count - row;
            let end = row + run_count.min(remaining);
            while let Some(next) = selected.next_if(|&next| next < end) {
                element.store(&mut target[next * T::SIZE..(next + 1) * T::SIZE]);
            }
            row = end;
            if run_count > remaining {
                self.position_in_entry += remaining;
                break;
            }
            self.forward_to_next_run()?;
        }
        Ok(())
    }
}

/// `RLEFun::GetFunction(type).init_scan`.
pub(crate) fn init_scan(
    segment: &ColumnSegment,
    physical: PhysicalType,
) -> Option<Result<Box<dyn SegmentScan>>> {
    Some(match physical {
        PhysicalType::Bool | PhysicalType::Int8 => Sequential::<RleScanState<i8>>::boxed(segment),
        PhysicalType::Int16 => Sequential::<RleScanState<i16>>::boxed(segment),
        PhysicalType::Int32 => Sequential::<RleScanState<i32>>::boxed(segment),
        PhysicalType::Int64 => Sequential::<RleScanState<i64>>::boxed(segment),
        PhysicalType::Int128 => Sequential::<RleScanState<i128>>::boxed(segment),
        PhysicalType::UInt8 => Sequential::<RleScanState<u8>>::boxed(segment),
        PhysicalType::UInt16 => Sequential::<RleScanState<u16>>::boxed(segment),
        PhysicalType::UInt32 => Sequential::<RleScanState<u32>>::boxed(segment),
        PhysicalType::UInt64 | PhysicalType::List => Sequential::<RleScanState<u64>>::boxed(segment),
        PhysicalType::UInt128 => Sequential::<RleScanState<u128>>::boxed(segment),
        PhysicalType::Float => Sequential::<RleScanState<f32>>::boxed(segment),
        PhysicalType::Double => Sequential::<RleScanState<f64>>::boxed(segment),
        _ => return None,
    })
}

/// The run being built (`RLEState`).
#[derive(Debug)]
struct RleState<T> {
    seen_count: u64,
    last_value: T,
    last_seen_count: RleCount,
    /// No valid value seen yet (never reset).
    all_null: bool,
}

impl<T: Primitive> RleState<T> {
    fn new() -> Self {
        Self {
            seen_count: 0,
            last_value: T::NULL_VALUE,
            last_seen_count: 0,
            all_null: true,
        }
    }

    /// `RLEState::Update`: `flush(value, count, is_null)` is called for every finished run.
    fn update(
        &mut self,
        value: T,
        valid: bool,
        mut flush: impl FnMut(T, RleCount, bool) -> Result<()>,
    ) -> Result<()> {
        if valid {
            if self.all_null {
                // The first valid value; earlier NULLs belong to its run.
                self.last_value = value;
                self.seen_count += 1;
                self.last_seen_count += 1;
                self.all_null = false;
            } else if self.last_value.bit_eq(value) {
                self.last_seen_count += 1;
            } else {
                if self.last_seen_count > 0 {
                    flush(self.last_value, self.last_seen_count, self.all_null)?;
                    self.seen_count += 1;
                }
                self.last_value = value;
                self.last_seen_count = 1;
            }
        } else {
            self.last_seen_count += 1;
        }
        if self.last_seen_count == RleCount::MAX {
            flush(self.last_value, self.last_seen_count, self.all_null)?;
            self.last_seen_count = 0;
            self.seen_count += 1;
        }
        Ok(())
    }
}

/// `RLEAnalyzeState`.
#[derive(Debug)]
struct RleAnalyzer<T> {
    state: RleState<T>,
    ty: LogicalType,
    info: CompressionInfo,
}

impl<T: Primitive> Analyzer for RleAnalyzer<T> {
    fn analyze(&mut self, input: &Vector, count: usize) -> Result<bool> {
        for (value, valid) in unified_values::<T>(input, count) {
            self.state.update(value, valid, |_, _, _| Ok(()))?;
        }
        Ok(true)
    }

    /// `RLEFinalAnalyze`.
    fn final_analyze(&mut self) -> Result<Option<u64>> {
        Ok(Some(
            (size_of::<RleCount>() + T::SIZE) as u64 * self.state.seen_count,
        ))
    }

    fn into_compressor(self: Box<Self>) -> Result<Box<dyn Compressor>> {
        let entry_size = T::SIZE + size_of::<RleCount>();
        let max_rle_count = align8_floor((self.info.block_size - RLE_HEADER_SIZE) / entry_size);
        let physical = self.ty.physical_type();
        Ok(Box::new(RleCompressor::<T> {
            state: RleState::new(),
            write_statistics: physical != PhysicalType::List,
            physical,
            stats: BaseStatistics::create_empty(self.ty.clone()),
            ty: self.ty,
            buffer: vec![0; self.info.block_size],
            count: 0,
            entry_count: 0,
            max_rle_count,
        }))
    }
}

/// `RLECompressState`: runs are written to a block-sized buffer, the values from the
/// header on and the counts from `max_rle_count` values further; a flush moves the counts
/// next to the values.
#[derive(Debug)]
struct RleCompressor<T> {
    state: RleState<T>,
    ty: LogicalType,
    physical: PhysicalType,
    write_statistics: bool,
    buffer: Vec<u8>,
    count: u64,
    stats: BaseStatistics,
    entry_count: usize,
    max_rle_count: usize,
}

impl<T: Primitive> RleCompressor<T> {
    /// `WriteValue`.
    fn write_value(
        &mut self,
        sink: &mut SegmentSink<'_>,
        value: T,
        count: RleCount,
        is_null: bool,
    ) -> Result<()> {
        let value_offset = RLE_HEADER_SIZE + self.entry_count * T::SIZE;
        value.store(&mut self.buffer[value_offset..]);
        let count_offset =
            RLE_HEADER_SIZE + self.max_rle_count * T::SIZE + self.entry_count * size_of::<RleCount>();
        self.buffer[count_offset..count_offset + 2].copy_from_slice(&count.to_le_bytes());
        self.entry_count += 1;
        if self.write_statistics {
            if is_null {
                self.stats.set_has_null_fast();
            } else {
                self.stats.set_has_no_null_fast();
                update_numeric_stats(&mut self.stats, self.physical, value);
            }
        }
        self.count += u64::from(count);
        if self.entry_count == self.max_rle_count {
            self.flush_segment(sink)?;
            self.entry_count = 0;
        }
        Ok(())
    }

    /// `FlushSegment`: compacts the counts next to the values and hands the segment over.
    fn flush_segment(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        let counts_size = size_of::<RleCount>() * self.entry_count;
        let original_offset = RLE_HEADER_SIZE + self.max_rle_count * T::SIZE;
        let minimal_offset = RLE_HEADER_SIZE + T::SIZE * self.entry_count;
        let aligned_offset = align8(minimal_offset);
        let total = aligned_offset + counts_size;
        self.buffer[minimal_offset..aligned_offset].fill(0);
        self.buffer
            .copy_within(original_offset..original_offset + counts_size, aligned_offset);
        self.buffer[..8].copy_from_slice(&(aligned_offset as u64).to_le_bytes());
        let stats = std::mem::replace(&mut self.stats, BaseStatistics::create_empty(self.ty.clone()));
        sink.flush(FinishedSegment {
            data: self.buffer[..total].to_vec(),
            count: std::mem::take(&mut self.count),
            stats,
            compression: CompressionType::Rle,
            overflow_blocks: Vec::new(),
        })
    }
}

impl<T: Primitive> Compressor for RleCompressor<T> {
    fn compress(&mut self, sink: &mut SegmentSink<'_>, input: &Vector, count: usize) -> Result<()> {
        let mut state = std::mem::replace(&mut self.state, RleState::new());
        // `Append`: a NULL row marks the segment being written as having NULLs before the
        // run it ends (if any) is written, as 2.0.1 does.
        let result = unified_values::<T>(input, count).try_for_each(|(value, valid)| {
            if self.write_statistics && !valid {
                self.stats.set_has_null_fast();
            }
            state.update(value, valid, |v, c, n| self.write_value(sink, v, c, n))
        });
        self.state = state;
        result
    }

    /// `RLECompressState::Finalize`.
    fn finalize(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        let (value, count, is_null) = (
            self.state.last_value,
            self.state.last_seen_count,
            self.state.all_null,
        );
        self.write_value(sink, value, count, is_null)?;
        self.flush_segment(sink)
    }
}

fn analyzer<T: Primitive>(ty: &LogicalType, info: &CompressionInfo) -> Box<dyn Analyzer> {
    Box::new(RleAnalyzer::<T> {
        state: RleState::new(),
        ty: ty.clone(),
        info: *info,
    })
}

/// `RLEFun::GetFunction(type).init_analyze`.
pub(crate) fn init_analyze(
    ty: &LogicalType,
    physical: PhysicalType,
    info: &CompressionInfo,
) -> Option<Box<dyn Analyzer>> {
    Some(match physical {
        PhysicalType::Bool | PhysicalType::Int8 => analyzer::<i8>(ty, info),
        PhysicalType::Int16 => analyzer::<i16>(ty, info),
        PhysicalType::Int32 => analyzer::<i32>(ty, info),
        PhysicalType::Int64 => analyzer::<i64>(ty, info),
        PhysicalType::Int128 => analyzer::<i128>(ty, info),
        PhysicalType::UInt8 => analyzer::<u8>(ty, info),
        PhysicalType::UInt16 => analyzer::<u16>(ty, info),
        PhysicalType::UInt32 => analyzer::<u32>(ty, info),
        PhysicalType::UInt64 | PhysicalType::List => analyzer::<u64>(ty, info),
        PhysicalType::UInt128 => analyzer::<u128>(ty, info),
        PhysicalType::Float => analyzer::<f32>(ty, info),
        PhysicalType::Double => analyzer::<f64>(ty, info),
        _ => return None,
    })
}
