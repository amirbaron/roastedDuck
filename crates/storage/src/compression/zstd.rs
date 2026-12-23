//! ZSTD compression of strings (DuckDB's `zstd.cpp`).
//!
//! Strings are compressed in vectors of [`ZSTD_VECTOR_SIZE`], each vector one zstd frame
//! preceded by the `u32` lengths of its strings. Segment layout: per vector its page id
//! (`-1` when on the segment's own page), page offset, uncompressed and compressed size,
//! followed by vector data. A vector's data may continue on extra pages; every page that
//! is continued ends with the id of the next page. The extra pages are the segment state
//! (`overflow_blocks`).

use roastedduck_serde::StorageVersion;
use std::sync::Arc;

use roastedduck_buffer::{BlockId, INVALID_BLOCK};
use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, Vector};

use super::primitive::{Primitive, take_string_stats, unified_strings, write_string_ranges};
use super::segment_reader::SegmentReader;
use super::{Analyzer, CompressionInfo, CompressionType, Compressor, SegmentScan};
use crate::checkpoint::column_checkpointer::{FinishedSegment, SegmentSink};
use crate::statistics::StringStatsWriter;
use crate::table::ColumnSegment;
use crate::table::column_segment::{PersistentData, SegmentBuffer};

/// Strings per zstd vector (`ZSTD_VECTOR_SIZE`).
pub(crate) const ZSTD_VECTOR_SIZE: usize = 2048;

/// `GetVectorMetadataSize`: page ids (`i64`), page offsets (`u32`), uncompressed and
/// compressed sizes (`u64`), each array aligned to its element size.
pub(crate) fn vector_metadata_size(vector_count: usize) -> usize {
    let mut size = 8 * vector_count;
    size = size.next_multiple_of(4) + 4 * vector_count;
    size = size.next_multiple_of(8) + 8 * vector_count;
    size.next_multiple_of(8) + 8 * vector_count
}

/// The offsets of the four vector metadata arrays of a segment with `vector_count` vectors.
fn metadata_offsets(vector_count: usize) -> [usize; 4] {
    let page_ids = 0;
    let page_offsets = (page_ids + 8 * vector_count).next_multiple_of(4);
    let uncompressed = (page_offsets + 4 * vector_count).next_multiple_of(8);
    let compressed = (uncompressed + 8 * vector_count).next_multiple_of(8);
    [page_ids, page_offsets, uncompressed, compressed]
}

/// The corruption messages of 2.0.1's `zstd.cpp`.
mod zstd_errors {
    use super::super::segment_reader::data_corruption;
    use roastedduck_common::Error;

    pub(super) fn page_too_small() -> Error {
        data_corruption("Corrupted ZSTD vector: no space for compressed data and the next page ID")
    }
    pub(super) fn compressed_data_exhausted() -> Error {
        data_corruption("Corrupted ZSTD vector: compressed data ended before decompression finished")
    }
    pub(super) fn page_cycle() -> Error {
        data_corruption("Corrupted ZSTD vector: cycle in overflow page chain")
    }
    pub(super) fn frame_ended_early() -> Error {
        data_corruption("Corrupted ZSTD vector: frame ended before producing the requested bytes")
    }
    pub(super) fn no_progress() -> Error {
        data_corruption("Corrupted ZSTD vector: decompression made no progress")
    }
    pub(super) fn decompression_failed(error: roastedduck_zstd::Error) -> Error {
        data_corruption(format!("ZSTD Decompression failed: {}", error.name()))
    }
    pub(super) fn page_not_owned() -> Error {
        data_corruption("Corrupted uncompressed string segment: overflow string block is not owned by the segment")
    }
}

/// `ZSTD_DStreamOutSize()`: the skip buffer size.
const ZSTD_STREAM_OUT_SIZE: usize = 128 * 1024;
/// `ArenaAllocator::ARENA_ALLOCATOR_MAX_CAPACITY`.
const ARENA_ALLOCATOR_MAX_CAPACITY: u64 = 1 << 24;

/// The validated layout of a ZSTD segment (2.0.1's `ZSTDScanState::SegmentLayout`): the
/// offsets of the four vector metadata arrays and the data region.
#[derive(Clone, Copy, Debug)]
struct ZstdLayout {
    offsets: [usize; 4],
    data_offset: usize,
    data_size: usize,
}

/// The pinned page a vector's reader is on: the segment's data, or an overflow page.
#[derive(Debug)]
struct VectorScan {
    index: usize,
    count: usize,
    compressed_size: usize,
    /// The string lengths of the vector.
    lengths: Vec<u32>,
    /// The page the reader is on (`None`: the segment's data region) and the region the
    /// reader covers in that page's bytes, with its position.
    page: Option<SegmentBuffer>,
    region: (usize, usize),
    position: usize,
    /// The input window of the decompressor in the page's bytes (`in_buffer`).
    input: (usize, usize),
    input_pos: usize,
    /// Pages visited by this vector (`visited_blocks`).
    visited: std::collections::HashSet<BlockId>,
    /// Values consumed and compressed bytes read (`scanned_count`, `compressed_scan_count`).
    scanned_count: usize,
    compressed_scan_count: usize,
}

/// The scan state of a ZSTD segment (DuckDB's `ZSTDScanState`).
#[derive(Debug)]
pub(crate) struct ZstdScanState {
    data: PersistentData,
    count: usize,
    layout: ZstdLayout,
    current: Option<VectorScan>,
    /// `decompression_context`, created at the first vector.
    decompressor: Box<roastedduck_zstd::Decompressor>,
    /// `skip_buffer`.
    skip_buffer: Vec<u8>,
}

/// A buffer charged to the buffer manager (`StringVector::AllocateShrinkableBuffer` from
/// the result's string arena), holding decompressed strings for result vectors.
struct ChargedBytes {
    bytes: Vec<u8>,
    _reservation: roastedduck_buffer::MemoryReservation,
}

impl AsRef<[u8]> for ChargedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

impl ZstdScanState {
    /// `StringInitScan` / `ReadLayout`.
    pub(crate) fn new(segment: &ColumnSegment) -> Result<Self> {
        let count = segment.count() as usize;
        let data = segment.pin_persistent()?;
        let layout = {
            let mut reader = SegmentReader::from_segment(data.bytes(), segment, "ZSTD segment")?;
            let vectors = vector_count(count);
            reader.align(8)?;
            let page_ids = reader.position();
            reader.read_array::<i64>(vectors)?;
            reader.align(4)?;
            let page_offsets = reader.position();
            reader.read_array::<u32>(vectors)?;
            reader.align(8)?;
            let uncompressed_sizes = reader.position();
            reader.read_array::<u64>(vectors)?;
            reader.align(8)?;
            let compressed_sizes = reader.position();
            reader.read_array::<u64>(vectors)?;
            let data_offset = reader.position();
            let data_size = reader.read_sub_reader(reader.remaining(), "ZSTD segment data")?.size();
            ZstdLayout {
                offsets: [page_ids, page_offsets, uncompressed_sizes, compressed_sizes],
                data_offset,
                data_size,
            }
        };
        Ok(Self {
            data,
            count,
            layout,
            current: None,
            decompressor: Box::default(),
            skip_buffer: Vec::new(),
        })
    }

    /// `LoadPage`: an overflow page of the segment (`UncompressedStringSegmentState::GetHandle`).
    fn pin_page(segment: &ColumnSegment, block_id: BlockId) -> Result<SegmentBuffer> {
        if !segment.overflow_blocks().contains(&block_id) {
            return Err(zstd_errors::page_not_owned());
        }
        let block_manager = segment
            .persistent_block_manager()
            .ok_or_else(|| Error::internal("ZSTD page of a transient segment"))?;
        let handle = segment.buffer_manager().register_block(block_manager, block_id);
        Ok(SegmentBuffer::new(segment.buffer_manager().pin(&handle)?, 0))
    }

    /// The bytes of `page` (an overflow page) or of the segment.
    fn page_bytes<'a>(data: &'a PersistentData, page: Option<&'a SegmentBuffer>, block_size: usize) -> &'a [u8] {
        match page {
            // SAFETY: on-disk pages are immutable; the pin lives as long as the borrow.
            Some(buffer) => unsafe { buffer.bytes(0, block_size.min(buffer.len())) }.unwrap_or(&[]),
            None => data.bytes(),
        }
    }

    /// `LoadVector`: reads the vector's metadata and string lengths and points the
    /// decompressor at its data; skips to `internal_offset`.
    fn load_vector(&mut self, segment: &ColumnSegment, index: usize, internal_offset: usize) -> Result<()> {
        if let Some(current) = &self.current
            && current.index == index
            && current.scanned_count <= internal_offset
        {
            return self.skip_in_vector(segment, internal_offset - current.scanned_count);
        }
        let bytes = self.data.bytes();
        let [page_ids, page_offsets, _, compressed_sizes] = self.layout.offsets;
        let block_id = i64::load(&bytes[page_ids + 8 * index..]);
        let block_offset = u32::load(&bytes[page_offsets + 4 * index..]) as usize;
        let compressed_size = u64::load(&bytes[compressed_sizes + 8 * index..]) as usize;
        let count = (self.count - index * ZSTD_VECTOR_SIZE).min(ZSTD_VECTOR_SIZE);
        let block_size = segment.block_size();
        // The next page id sits at the physical page end, which can exceed the recorded
        // segment size.
        let mut page_end = (block_size - segment.block_offset()).wrapping_sub(self.layout.data_offset);
        let (page, region, position) = if block_id == INVALID_BLOCK {
            let reader = SegmentReader::new(
                &bytes[self.layout.data_offset..self.layout.data_offset + self.layout.data_size],
                "ZSTD segment data",
            );
            let mut reader = reader;
            reader.set_position(block_offset.wrapping_sub(self.layout.data_offset))?;
            (None, (self.layout.data_offset, self.layout.data_size), reader.position())
        } else {
            let page = Self::pin_page(segment, block_id)?;
            page_end = block_size;
            let page_len = Self::page_bytes(&self.data, Some(&page), block_size).len();
            if block_offset > page_len {
                // `SetPosition` past the page.
                SegmentReader::new(&[], "ZSTD overflow page").set_position(1)?;
            }
            (Some(page), (0, page_len), block_offset)
        };
        let page_bytes = Self::page_bytes(&self.data, page.as_ref(), block_size);
        let mut reader = SegmentReader::new(&page_bytes[region.0..region.0 + region.1], if page.is_some() {
            "ZSTD overflow page"
        } else {
            "ZSTD segment data"
        });
        reader.set_position(position)?;
        reader.align(4)?;
        let lengths: Vec<u32> = reader
            .read_array::<u32>(count)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|raw| u32::from_le_bytes(*raw))
            .collect();
        let mut visited = std::collections::HashSet::new();
        visited.insert(if block_id == INVALID_BLOCK { segment.block_id() } else { block_id });
        let input_size = if block_id != INVALID_BLOCK || segment.block_offset() == 0 {
            let page_remaining = page_end.wrapping_sub(reader.position());
            // The next page id is not passed to the decompressor.
            let data_remaining = page_remaining.saturating_sub(8);
            if compressed_size > data_remaining && data_remaining == 0 {
                return Err(zstd_errors::page_too_small());
            }
            compressed_size.min(data_remaining)
        } else {
            // A packed primary segment cannot hold a vector that continues on another page.
            compressed_size.min(reader.remaining())
        };
        let input_start = region.0 + reader.position();
        reader.read_bytes(input_size)?;
        let position = reader.position();
        self.decompressor.reset();
        self.current = Some(VectorScan {
            index,
            count,
            compressed_size,
            lengths,
            page,
            region,
            position,
            input: (input_start, input_size),
            input_pos: 0,
            visited,
            scanned_count: 0,
            compressed_scan_count: 0,
        });
        if internal_offset > 0 {
            self.skip_in_vector(segment, internal_offset)?;
        }
        Ok(())
    }

    /// `LoadNextPageForVector`.
    fn load_next_page(segment: &ColumnSegment, data: &PersistentData, vector: &mut VectorScan) -> Result<()> {
        if vector.input_pos != vector.input.1 {
            return Err(Error::internal(
                "(ZSTDScanState::LoadNextPageForVector) Trying to load the next page before consuming the current one",
            ));
        }
        if vector.compressed_scan_count >= vector.compressed_size {
            return Err(zstd_errors::compressed_data_exhausted());
        }
        let block_size = segment.block_size();
        let next_id = {
            let page_bytes = Self::page_bytes(data, vector.page.as_ref(), block_size);
            let context = if vector.page.is_some() {
                "ZSTD overflow page"
            } else {
                "ZSTD segment data"
            };
            let mut reader = SegmentReader::new(&page_bytes[vector.region.0..vector.region.0 + vector.region.1], context);
            reader.set_position(vector.position)?;
            reader.read::<i64>()?
        };
        if !vector.visited.insert(next_id) {
            return Err(zstd_errors::page_cycle());
        }
        let page = Self::pin_page(segment, next_id)?;
        let page_bytes = Self::page_bytes(data, Some(&page), block_size);
        let mut reader = SegmentReader::new(page_bytes, "ZSTD overflow page");
        let page_size = reader.remaining() - 8;
        let remaining = vector.compressed_size - vector.compressed_scan_count;
        let size = page_size.min(remaining);
        reader.read_bytes(size)?;
        vector.region = (0, page_bytes.len());
        vector.position = reader.position();
        vector.input = (0, size);
        vector.input_pos = 0;
        vector.page = Some(page);
        Ok(())
    }

    /// `DecompressString`: fills `destination` from the vector's stream.
    fn decompress(
        segment: &ColumnSegment,
        data: &PersistentData,
        decompressor: &mut roastedduck_zstd::Decompressor,
        vector: &mut VectorScan,
        destination: &mut [u8],
    ) -> Result<()> {
        if destination.is_empty() {
            return Ok(());
        }
        let block_size = segment.block_size();
        let mut out_pos = 0;
        loop {
            let old_pos = vector.input_pos;
            let old_out = out_pos;
            let result = {
                let page_bytes = Self::page_bytes(data, vector.page.as_ref(), block_size);
                let input = &page_bytes[vector.input.0..vector.input.0 + vector.input.1];
                decompressor.decompress_stream(destination, &mut out_pos, input, &mut vector.input_pos)
            };
            vector.compressed_scan_count += vector.input_pos - old_pos;
            let hint = result.map_err(zstd_errors::decompression_failed)?;
            if out_pos == destination.len() {
                return Ok(());
            }
            if hint == 0 {
                return Err(zstd_errors::frame_ended_early());
            }
            if vector.input_pos == vector.input.1 {
                Self::load_next_page(segment, data, vector)?;
            } else if vector.input_pos == old_pos && out_pos == old_out {
                return Err(zstd_errors::no_progress());
            }
        }
    }

    /// `Skip` within the current vector.
    fn skip_in_vector(&mut self, segment: &ColumnSegment, count: usize) -> Result<()> {
        let Some(vector) = self.current.as_mut() else {
            return Err(Error::internal("ZSTD skip without a vector"));
        };
        if self.skip_buffer.is_empty() {
            self.skip_buffer = vec![0; ZSTD_STREAM_OUT_SIZE];
        }
        let mut remaining: usize = vector.lengths[vector.scanned_count..vector.scanned_count + count]
            .iter()
            .map(|&length| length as usize)
            .sum();
        while remaining > 0 {
            let to_scan = remaining.min(self.skip_buffer.len());
            Self::decompress(
                segment,
                &self.data,
                &mut self.decompressor,
                vector,
                &mut self.skip_buffer[..to_scan],
            )?;
            remaining -= to_scan;
        }
        vector.scanned_count += count;
        Ok(())
    }

    /// `ScanInternal`: decompresses the next `count` strings of the current vector into
    /// `result` at `result_offset`.
    fn scan_internal(
        &mut self,
        segment: &ColumnSegment,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        let Some(vector) = self.current.as_mut() else {
            return Err(Error::internal("ZSTD scan without a vector"));
        };
        let lengths = &vector.lengths[vector.scanned_count..vector.scanned_count + count];
        let uncompressed_length: u64 = lengths.iter().map(|&length| u64::from(length)).sum();
        // `StringVector::AllocateShrinkableBuffer`: the result's string arena grows a new
        // chunk by doubling (`ArenaAllocator::AllocateNewBlock`), so a buffer beyond the
        // arena's 16 MiB chunks asks for the next power of two. Only the bytes needed are
        // charged; when even those do not fit, the error names the arena's request.
        let buffer_manager = segment.buffer_manager();
        let reservation = match buffer_manager.reserve_tagged(roastedduck_buffer::MemoryTag::Allocator, uncompressed_length)
        {
            Ok(reservation) => reservation,
            Err(error) if uncompressed_length > ARENA_ALLOCATOR_MAX_CAPACITY => {
                let request = uncompressed_length.checked_next_power_of_two().unwrap_or(u64::MAX);
                return Err(buffer_manager
                    .reserve_tagged(roastedduck_buffer::MemoryTag::Allocator, request)
                    .err()
                    .unwrap_or(error));
            }
            Err(error) => return Err(error),
        };
        let mut bytes = vec![0u8; uncompressed_length as usize];
        Self::decompress(segment, &self.data, &mut self.decompressor, vector, &mut bytes)?;
        let mut ranges = Vec::with_capacity(count);
        let mut offset = 0;
        for &length in &vector.lengths[vector.scanned_count..vector.scanned_count + count] {
            ranges.push(offset..offset + length as usize);
            offset += length as usize;
        }
        vector.scanned_count += count;
        let owner = Arc::new(ChargedBytes {
            bytes,
            _reservation: reservation,
        });
        write_string_ranges(result, result_offset, &owner, ranges)
    }
}

impl SegmentScan for ZstdScanState {
    /// `ZSTDScanState::ScanPartial`.
    fn scan(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        let mut scanned = 0;
        while scanned < count {
            let row = start + scanned;
            let index = row / ZSTD_VECTOR_SIZE;
            let internal_offset = row % ZSTD_VECTOR_SIZE;
            self.load_vector(segment, index, internal_offset)?;
            let remaining_in_vector = self
                .current
                .as_ref()
                .map_or(0, |vector| vector.count - vector.scanned_count);
            let to_scan = (count - scanned).min(remaining_in_vector);
            self.scan_internal(segment, to_scan, result, result_offset + scanned)?;
            scanned += to_scan;
        }
        Ok(())
    }

    fn select_part(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        _count: usize,
        result: &mut Vector,
        result_offset: usize,
        sel: &[u32],
    ) -> Result<bool> {
        // The strings between the selected ones are decompressed, too, but not kept.
        for rows in sel.chunk_by(|&row, &next| row + 1 == next) {
            let first = rows[0] as usize;
            self.scan(segment, start + first, rows.len(), result, result_offset + first)?;
        }
        Ok(true)
    }

    fn select(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        sel: &[u32],
    ) -> Result<bool> {
        // What is not selected must not refer to strings of an earlier scan.
        result.values_mut::<roastedduck_types::StringT>()[..count]
            .fill(roastedduck_types::StringT::default());
        self.select_part(segment, start, count, result, 0, sel)
    }
}

/// `GetVectorCount`.
fn vector_count(count: usize) -> usize {
    count.div_ceil(ZSTD_VECTOR_SIZE)
}

/// `ZSTDAnalyzeState`: the string sizes and how the vectors split into segments.
#[derive(Debug)]
struct ZstdAnalyzer {
    ty: LogicalType,
    info: CompressionInfo,
    total_size: usize,
    count: usize,
    vectors_per_segment: usize,
    segment_count: usize,
    vectors_in_segment: usize,
    values_in_vector: usize,
}

impl Analyzer for ZstdAnalyzer {
    /// `ZSTDStorage::StringAnalyze`.
    fn analyze(&mut self, input: &Vector, count: usize) -> Result<bool> {
        self.total_size += unified_strings(input, count)
            .flatten()
            .map(<[u8]>::len)
            .sum::<usize>();
        self.values_in_vector += count;
        let writable = self.info.block_size - 8;
        while self.values_in_vector >= ZSTD_VECTOR_SIZE {
            if vector_metadata_size(self.vectors_in_segment + 1) > writable {
                self.vectors_per_segment = self.vectors_in_segment;
                self.segment_count += 1;
                self.vectors_in_segment = 0;
            } else {
                self.vectors_in_segment += 1;
            }
            self.values_in_vector -= ZSTD_VECTOR_SIZE;
        }
        self.count += count;
        Ok(true)
    }

    /// `ZSTDStorage::StringFinalAnalyze`: ZSTD is penalised below the minimum average string
    /// length.
    fn final_analyze(&mut self) -> Result<Option<u64>> {
        if self.count == 0 {
            return Ok(None);
        }
        if self.values_in_vector > 0 {
            self.vectors_in_segment += 1;
        }
        if self.vectors_in_segment > 0 {
            self.segment_count += 1;
        }
        let average_length = (self.total_size / self.count) as u64;
        let penalty = if average_length >= self.info.config.zstd_min_string_length {
            1.0
        } else {
            1000.0
        };
        let expected_compressed_size = self.total_size as f64 / 2.0;
        let estimated = expected_compressed_size as u64
            + (self.count * 4) as u64
            + vector_metadata_size(vector_count(self.count)) as u64;
        Ok(Some((estimated as f64 * penalty) as u64))
    }

    fn into_compressor(self: Box<Self>) -> Result<Box<dyn Compressor>> {
        Ok(Box::new(ZstdCompressor {
            stats: StringStatsWriter::new(&self.ty),
            ty: self.ty,
            info: self.info,
            total_count: self.count,
            total_vector_count: vector_count(self.count),
            total_segment_count: self.segment_count,
            vectors_per_segment: self.vectors_per_segment,
            vectors_written: 0,
            segment_index: 0,
            segment: None,
            page: None,
            rows: Vec::new(),
            lengths: Vec::new(),
            has_null: Vec::new(),
            context: None,
        }))
    }
}

/// The segment being written: its page and vector metadata.
#[derive(Debug)]
struct ZstdSegment {
    buffer: Vec<u8>,
    /// Used bytes of the segment's page.
    offset: usize,
    total_vectors: usize,
    vectors: usize,
    count: u64,
    overflow_blocks: Vec<BlockId>,
}

/// An extra page being written and its block.
#[derive(Debug)]
struct ExtraPage {
    block_id: BlockId,
    buffer: Vec<u8>,
    offset: usize,
}

/// `ZSTDCompressionState`: strings are compressed per vector of 2048 into one zstd frame,
/// string by string into the space left on the current page (`ZSTD_compressStream2` at the
/// default level, with `roastedduck-zstd` writing zstd's frames), continued on extra pages
/// exactly like DuckDB lays out its streaming output.
#[derive(Debug)]
struct ZstdCompressor {
    ty: LogicalType,
    info: CompressionInfo,
    total_count: usize,
    total_vector_count: usize,
    total_segment_count: usize,
    vectors_per_segment: usize,
    vectors_written: usize,
    segment_index: usize,
    segment: Option<ZstdSegment>,
    /// The current extra page (`None`: writing on the segment's page).
    page: Option<ExtraPage>,
    stats: StringStatsWriter,
    /// The bytes and lengths of the strings of the current vector, and which rows are NULL.
    rows: Vec<u8>,
    lengths: Vec<u32>,
    has_null: Vec<bool>,
    /// The compression context, reset per vector (`ZSTDAnalyzeState::context`).
    context: Option<Box<roastedduck_zstd::Compressor>>,
}

impl ZstdCompressor {
    fn writable(&self) -> usize {
        self.info.block_size - 8
    }

    /// The current page's bytes and used size.
    fn current(&mut self) -> Result<(&mut Vec<u8>, &mut usize)> {
        if let Some(page) = &mut self.page {
            return Ok((&mut page.buffer, &mut page.offset));
        }
        let segment = self
            .segment
            .as_mut()
            .ok_or_else(|| Error::internal("ZSTD compression without a segment"))?;
        Ok((&mut segment.buffer, &mut segment.offset))
    }

    /// `NewSegment`.
    fn new_segment(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        if self.page.is_none() && self.segment.is_some() {
            return Err(Error::internal(
                "(ZSTDCompressionState::NewSegment) We are asking for a new segment, but somehow we're still writing \
                 vector data onto the initial (segment) page",
            ));
        }
        self.flush_segment(sink)?;
        let vectors = if self.segment_index + 1 >= self.total_segment_count {
            self.total_vector_count - self.segment_index * self.vectors_per_segment
        } else {
            self.vectors_per_segment
        };
        self.segment = Some(ZstdSegment {
            buffer: vec![0; self.info.block_size],
            offset: vector_metadata_size(vectors),
            total_vectors: vectors,
            vectors: 0,
            count: 0,
            overflow_blocks: Vec::new(),
        });
        self.page = None;
        Ok(())
    }

    /// `NewPage`: continues on a fresh extra page whose id ends the current one.
    fn new_page(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        let new_id = sink.writer.new_block()?;
        let (buffer, offset) = self.current()?;
        buffer[*offset..*offset + 8].copy_from_slice(&new_id.to_le_bytes());
        *offset += 8;
        if let Some(segment) = &mut self.segment {
            segment.overflow_blocks.push(new_id);
        }
        if let Some(page) = self.page.take() {
            sink.writer.write_block(page.block_id, page.buffer)?;
        }
        self.page = Some(ExtraPage {
            block_id: new_id,
            buffer: vec![0; self.info.block_size],
            offset: 0,
        });
        Ok(())
    }

    /// Writes the buffered vector (`InitializeVector`, `CompressString`, `FlushVector`).
    fn write_vector(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        let tuple_count = self.lengths.len();
        if self.segment.is_none() {
            // The first segment (created by DuckDB's constructor).
            self.new_segment(sink)?;
        }
        // `AddNull` marks the segment before `InitializeVector` may start a new one.
        if self.has_null.first() == Some(&true) {
            self.stats.set_has_null();
        }
        // `InitializeVector`.
        {
            let (_, offset) = self.current()?;
            *offset = offset.next_multiple_of(4);
        }
        let segment_full = self
            .segment
            .as_ref()
            .is_none_or(|segment| segment.vectors + 1 > segment.total_vectors);
        if segment_full {
            self.new_segment(sink)?;
        }
        let writable = self.writable();
        let (_, offset) = self.current()?;
        if *offset + tuple_count * 4 >= writable {
            self.new_page(sink)?;
        }
        let starting_page = self.page.as_ref().map_or(INVALID_BLOCK, |page| page.block_id);
        let lengths = std::mem::take(&mut self.lengths);
        let rows = std::mem::take(&mut self.rows);
        let starting_offset = {
            let (buffer, offset) = self.current()?;
            *offset = offset.next_multiple_of(4);
            let start = *offset;
            for (index, length) in lengths.iter().enumerate() {
                buffer[start + index * 4..start + index * 4 + 4].copy_from_slice(&length.to_le_bytes());
            }
            *offset += tuple_count * 4;
            start
        };
        // The stats of the vector's strings go to the current segment.
        let mut position = 0;
        for (row, (length, null)) in lengths.iter().zip(&self.has_null).enumerate() {
            let end = position + *length as usize;
            if *null {
                // The first row's NULL was recorded before the vector started.
                if row > 0 {
                    self.stats.set_has_null();
                }
            } else {
                self.stats.update(&rows[position..end])?;
            }
            position = end;
        }
        // `InitializeVector` resets the context; `CompressString` compresses each string
        // (empty ones only at the end of the vector) into the rest of the current page, and
        // starts a new page whenever output is left to flush.
        let mut context = self
            .context
            .take()
            .unwrap_or_else(|| Box::new(roastedduck_zstd::Compressor::new(roastedduck_zstd::DEFAULT_LEVEL)));
        context.reset_session();
        context.set_level(roastedduck_zstd::DEFAULT_LEVEL);
        let mut compressed_size = 0;
        let mut position = 0;
        for (row, &length) in lengths.iter().enumerate() {
            let string = &rows[position..position + length as usize];
            position += length as usize;
            let end = row + 1 == lengths.len();
            if !end && string.is_empty() {
                continue;
            }
            let directive = if end {
                roastedduck_zstd::EndDirective::End
            } else {
                roastedduck_zstd::EndDirective::Continue
            };
            let mut in_pos = 0;
            loop {
                let (buffer, offset) = self.current()?;
                let mut out_pos = 0;
                let remaining = context.compress_stream(
                    &mut buffer[*offset..writable],
                    &mut out_pos,
                    string,
                    &mut in_pos,
                    directive,
                );
                *offset += out_pos;
                compressed_size += out_pos;
                if remaining == 0 {
                    break;
                }
                self.new_page(sink)?;
            }
        }
        self.context = Some(context);
        // `FlushVector`: the vector metadata.
        let segment = self
            .segment
            .as_mut()
            .ok_or_else(|| Error::internal("ZSTD compression without a segment"))?;
        let [page_ids, page_offsets, uncompressed_sizes, compressed_sizes] =
            metadata_offsets(segment.total_vectors);
        let index = segment.vectors;
        segment.buffer[page_ids + 8 * index..page_ids + 8 * index + 8]
            .copy_from_slice(&starting_page.to_le_bytes());
        segment.buffer[page_offsets + 4 * index..page_offsets + 4 * index + 4]
            .copy_from_slice(&(starting_offset as u32).to_le_bytes());
        segment.buffer[uncompressed_sizes + 8 * index..uncompressed_sizes + 8 * index + 8]
            .copy_from_slice(&(rows.len() as u64).to_le_bytes());
        segment.buffer[compressed_sizes + 8 * index..compressed_sizes + 8 * index + 8]
            .copy_from_slice(&(compressed_size as u64).to_le_bytes());
        segment.vectors += 1;
        segment.count += tuple_count as u64;
        self.vectors_written += 1;
        self.rows = rows;
        self.rows.clear();
        self.lengths = lengths;
        self.lengths.clear();
        self.has_null.clear();
        Ok(())
    }

    /// `FlushSegment`.
    fn flush_segment(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        let Some(segment) = self.segment.take() else {
            return Ok(());
        };
        if segment.vectors != segment.total_vectors {
            return Err(Error::internal(format!(
                "(ZSTDCompressionState::FlushSegment) We haven't written all vectors that we were expecting to \
                 write ({} instead of {})!",
                segment.vectors, segment.total_vectors
            )));
        }
        if let Some(page) = self.page.take()
            && page.offset != 0
        {
            sink.writer.write_block(page.block_id, page.buffer)?;
        }
        let stats = take_string_stats(&mut self.stats, &self.ty);
        sink.flush(FinishedSegment {
            data: segment.buffer[..segment.offset].to_vec(),
            count: segment.count,
            stats,
            compression: CompressionType::Zstd,
            overflow_blocks: segment.overflow_blocks,
        })?;
        self.segment_index += 1;
        Ok(())
    }

    /// The number of values of the current vector (`InitializeVector`'s expected count).
    fn expected_vector_size(&self) -> usize {
        if self.vectors_written + 1 >= self.total_vector_count {
            self.total_count - ZSTD_VECTOR_SIZE * self.vectors_written
        } else {
            ZSTD_VECTOR_SIZE
        }
    }
}

impl Compressor for ZstdCompressor {
    /// `ZSTDStorage::Compress`: strings are buffered until their vector is complete.
    fn compress(&mut self, sink: &mut SegmentSink<'_>, input: &Vector, count: usize) -> Result<()> {
        for string in unified_strings(input, count) {
            let bytes = string.unwrap_or_default();
            self.rows.extend_from_slice(bytes);
            self.lengths.push(bytes.len() as u32);
            self.has_null.push(string.is_none());
            if self.lengths.len() == self.expected_vector_size() {
                self.write_vector(sink)?;
            }
        }
        Ok(())
    }

    fn finalize(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        if !self.lengths.is_empty() {
            self.write_vector(sink)?;
        }
        self.flush_segment(sink)
    }
}

/// `ZSTDFun::GetFunction(type).init_analyze`: from storage version 4.
pub(crate) fn init_analyze(ty: &LogicalType, info: &CompressionInfo) -> Option<Box<dyn Analyzer>> {
    if info.storage_version < StorageVersion::V1_2_0 {
        return None;
    }
    Some(Box::new(ZstdAnalyzer {
        ty: ty.clone(),
        info: *info,
        total_size: 0,
        count: 0,
        vectors_per_segment: 0,
        segment_count: 0,
        vectors_in_segment: 0,
        values_in_vector: 0,
    }))
}
