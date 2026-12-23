//! FSST compression of strings (DuckDB's `fsst.cpp`; written by storage versions before
//! `DICT_FSST`).
//!
//! Segment layout: a header (`dict_size`, `dict_end`, `bitpacking_width`,
//! `fsst_symbol_table_offset`, all `u32`), the bit-packed compressed length of every row,
//! the serialized symbol table, and the compressed strings growing backwards from
//! `dict_end`. Row `i`'s string ends `sum(lengths[0..=i])` bytes before `dict_end`.

use roastedduck_serde::StorageVersion;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_types::{LogicalType, StringT, Vector};

use super::bitpacking_primitives::{
    GROUP_SIZE, minimum_bit_width_unsigned, pack_buffer_u64, required_size, round_up_to_group,
    unpack_buffer_u32,
};
use super::libfsst::{
    FSST_DECODER_SIZE, FSST_DECOMPRESS_INVALID_INPUT, FsstDecoder, FsstEncoder, FsstImport,
    invalid_compressed_string,
};
use super::primitive::{take_string_stats, unified_strings};
use super::segment_reader::{SegmentReader, data_corruption};
use super::uncompressed::string_block_limit;
use super::{Analyzer, CompressionInfo, CompressionType, Compressor, SegmentScan};
use crate::checkpoint::column_checkpointer::{FinishedSegment, SegmentSink};
use crate::statistics::StringStatsWriter;
use crate::table::ColumnSegment;
use crate::table::column_segment::PersistentData;
use crate::table_filter::TableFilter;
use roastedduck_types::compare::CompareOp;

/// The size of `fsst_compression_header_t`.
pub(crate) const FSST_HEADER_SIZE: usize = 16;

/// `ThrowInvalidFSSTSegment` of 2.0.1's `fsst.cpp`.
fn invalid_fsst_segment(reason: &str) -> Error {
    data_corruption(format!(
        "Failed to read FSST string segment - {reason}. Database file appears to be corrupted."
    ))
}

/// `FSSTPrimitives::DecompressValue`'s check: a string an FSST vector decodes must fit its
/// buffer.
fn fsst_vector_buffer_overflow() -> Error {
    data_corruption("Failed to decompress FSST string - decoded size exceeds the output buffer".to_string())
}

/// `FSSTPrimitives::DecompressInlinedValue`'s check: a segment whose strings are all inlined
/// must not decode a longer one.
pub(crate) fn decoded_string_too_large(size: usize) -> Error {
    data_corruption(format!(
        "Corrupt database file: decoded FSST string of >={size} bytes (should be <={} bytes)",
        StringT::INLINE_LENGTH
    ))
}

/// The validated layout of an FSST segment (2.0.1's `FSSTScanState::SegmentLayout`):
/// byte ranges of the segment.
#[derive(Clone, Copy, Debug)]
struct FsstLayout {
    width: u8,
    /// The bit-packed string lengths.
    lengths: (usize, usize),
    /// The compressed strings (after the imported symbol table, up to `dict_end`).
    dictionary: (usize, usize),
}

/// The scan state of an FSST segment (DuckDB's `FSSTScanState`).
#[derive(Debug)]
pub(crate) struct FsstScanState {
    data: PersistentData,
    layout: FsstLayout,
    /// `None` when the segment holds only empty strings and NULLs.
    decoder: Option<FsstDecoder>,
    /// The segment's strings are all inlined (`all_values_inlined`).
    all_values_inlined: bool,
    /// With `enable_fsst_vectors`, the size of the buffer an FSST vector decodes a string
    /// into (the string block limit): a scan's strings must fit it.
    vector_buffer: Option<usize>,
    /// The last row whose dictionary offset is known and that offset
    /// (`last_known_row` / `last_known_index`).
    last_known: Option<(usize, u32)>,
    /// Unpacked lengths (`bitunpack_buffer`) and decoded offsets (`delta_decode_buffer`).
    lengths: Vec<u32>,
    offsets: Vec<u32>,
    /// The strings the last scan decoded, shared with its result: the next scan reuses the
    /// memory if that result is gone by then.
    decoded: Option<Arc<Vec<u8>>>,
}

impl FsstScanState {
    /// `StringInitScan` (`ParseFSSTSegmentHeader`, `TryImportSymbolTable`).
    pub(crate) fn new(segment: &ColumnSegment) -> Result<Self> {
        let data = segment.pin_persistent()?;
        let (layout, decoder) = Self::parse(data.bytes(), segment)?;
        let stats = segment.statistics();
        let all_values_inlined = stats.string().is_some_and(|string| {
            string.has_max_string_length && string.max_string_length as usize <= StringT::INLINE_LENGTH
        });
        drop(stats);
        let vector_buffer = segment
            .buffer_manager()
            .enable_fsst_vectors()
            .then(|| super::uncompressed::string_block_limit(segment.block_size()));
        Ok(Self {
            data,
            layout,
            decoder,
            all_values_inlined,
            vector_buffer,
            last_known: None,
            lengths: Vec::new(),
            offsets: Vec::new(),
            decoded: None,
        })
    }

    /// `ParseFSSTSegmentHeader` + `TryImportSymbolTable`.
    fn parse(bytes: &[u8], segment: &ColumnSegment) -> Result<(FsstLayout, Option<FsstDecoder>)> {
        let mut reader = SegmentReader::from_segment(bytes, segment, "FSST")?;
        let _dict_size = reader.read::<u32>()?;
        let dict_end = reader.read::<u32>()? as usize;
        let bitpacking_width = reader.read::<u32>()?;
        let symbol_table_offset = reader.read::<u32>()? as usize;
        if bitpacking_width > 32 {
            return Err(invalid_fsst_segment("bitpacking width was invalid"));
        }
        let width = bitpacking_width as u8;
        let segment_count = segment.count() as usize;
        let group_count = segment_count.div_ceil(GROUP_SIZE);
        let bytes_per_group = GROUP_SIZE * usize::from(width) / 8;
        if bytes_per_group > 0 && group_count > reader.remaining() / bytes_per_group {
            return Err(invalid_fsst_segment("bitpacking buffer was out of range"));
        }
        let lengths_start = reader.position();
        let lengths = reader.read_sub_reader(group_count * bytes_per_group, "FSST lengths")?;
        if symbol_table_offset != reader.position() {
            return Err(invalid_fsst_segment(
                "bitpacking width did not match the stored layout",
            ));
        }
        if dict_end < reader.position() {
            return Err(invalid_fsst_segment("dictionary was out of range"));
        }
        let table_start = reader.position();
        let symbol_table = reader.read_sub_reader(dict_end - table_start, "FSST symbol table")?;
        let mut layout = FsstLayout {
            width,
            lengths: (lengths_start, lengths.size()),
            dictionary: (table_start, symbol_table.size()),
        };
        let decoder = match FsstDecoder::import_checked(symbol_table.bytes()) {
            FsstImport::OutOfBounds => return Err(invalid_fsst_segment("symbol table was out of range")),
            FsstImport::VersionMismatch => None,
            FsstImport::Imported(decoder, consumed) => {
                layout.dictionary = (table_start + consumed, symbol_table.size() - consumed);
                Some(*decoder)
            }
        };
        Ok((layout, decoder))
    }

    fn dictionary(&self) -> &[u8] {
        let (start, len) = self.layout.dictionary;
        &self.data.bytes()[start..start + len]
    }

    /// `ValidateRange`: the dictionary offsets of rows `start..start + count` (validated),
    /// in `self.offsets[first..first + count]`; returns `first` and the offset before them.
    fn validate_range(&mut self, start: usize, count: usize) -> Result<(usize, u32)> {
        if start == 0 || self.last_known.is_some_and(|(row, _)| row >= start) {
            self.last_known = None;
        }
        // `CalculateBpDeltaOffsets`.
        let (delta_decode_start, preceding) =
            self.last_known.map_or((0, 0), |(row, offset)| (row + 1, offset));
        let alignment = delta_decode_start % GROUP_SIZE;
        let bitunpack_start = delta_decode_start - alignment;
        let unused = start - delta_decode_start;
        let total_delta = count + unused;
        let total_bitunpack = round_up_to_group(count + alignment + unused);
        // `BitUnpackRange`.
        let width = self.layout.width;
        let bytes_per_group = GROUP_SIZE * usize::from(width) / 8;
        let start_group = bitunpack_start / GROUP_SIZE;
        let group_count = total_bitunpack.div_ceil(GROUP_SIZE);
        let (lengths_start, lengths_size) = self.layout.lengths;
        if let Some(available) = lengths_size.checked_div(bytes_per_group)
            && (start_group > available || group_count > available - start_group)
        {
            return Err(invalid_fsst_segment("bitpacking buffer was out of range"));
        }
        let bytes = self.data.bytes();
        let source = SegmentReader::new(
            &bytes[lengths_start..lengths_start + lengths_size],
            "FSST lengths",
        )
        .get_bytes(start_group * bytes_per_group, group_count * bytes_per_group)?;
        // Every value is overwritten, so what an earlier scan left needs no clearing.
        if self.lengths.len() < total_bitunpack {
            self.lengths.resize(total_bitunpack, 0);
        }
        unpack_buffer_u32(source, total_bitunpack, width, &mut self.lengths);
        // `DecodeAndValidateOffsets`.
        let dictionary_size = self.layout.dictionary.1 as u64;
        if u64::from(preceding) > dictionary_size {
            return Err(invalid_fsst_segment("dictionary offset was out of range"));
        }
        if self.offsets.len() < total_delta {
            self.offsets.resize(total_delta, 0);
        }
        // The offsets only grow, so the last one passes the dictionary's end if any does.
        let mut offset = u64::from(preceding);
        let lengths = &self.lengths[alignment..alignment + total_delta];
        for (slot, &length) in self.offsets[..total_delta].iter_mut().zip(lengths) {
            offset += u64::from(length);
            *slot = offset as u32;
        }
        if offset > dictionary_size {
            return Err(invalid_fsst_segment(
                "string length exceeded the remaining dictionary bytes",
            ));
        }
        if self.decoder.is_none() && offset != u64::from(preceding) {
            return Err(invalid_fsst_segment("nonempty string had no symbol table"));
        }
        self.last_known = Some((start + count - 1, self.offsets[total_delta - 1]));
        let previous = if unused > 0 {
            self.offsets[unused - 1]
        } else {
            preceding
        };
        Ok((unused, previous))
    }

    /// `GetCompressedString` of the validated row whose dictionary offsets are `from` and `to`.
    fn compressed(&self, from: u32, to: u32) -> &[u8] {
        let dictionary = self.dictionary();
        let start = dictionary.len() - to as usize;
        &dictionary[start..start + (to - from) as usize]
    }
}

impl SegmentScan for FsstScanState {
    /// `StringScanPartial` (`ValidateRange`, `DecompressString`).
    fn scan(
        &mut self,
        _segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        // `StringScanPartial` with FSST vectors: each string is decoded through the
        // vector's fixed buffer (`FSSTPrimitives::DecompressValue`).
        let vector_buffer = if result_offset == 0 && self.decoder.is_some() {
            self.vector_buffer
        } else {
            None
        };
        self.scan_rows(start, count, result, result_offset, None, vector_buffer)
    }

    fn select_part(
        &mut self,
        _segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
        sel: &[u32],
    ) -> Result<bool> {
        self.scan_rows(start, count, result, result_offset, Some(sel), None)?;
        Ok(true)
    }

    /// `FSSTStorage::Select`: only the selected strings are decompressed.
    fn select(
        &mut self,
        _segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        sel: &[u32],
    ) -> Result<bool> {
        self.scan_rows(start, count, result, 0, Some(sel), None)?;
        Ok(true)
    }

    /// `= ''` and `<> ''` are decided by the compressed lengths alone (an empty string,
    /// and only an empty string, has no codes), so only the selected strings are decoded.
    /// roastedduck-specific: DuckDB decompresses every string to compare it.
    fn filter(
        &mut self,
        _segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        sel: &mut Vec<u32>,
        all_rows: bool,
        filter: &TableFilter,
        needs_values: bool,
    ) -> Result<bool> {
        let TableFilter::ConstantComparison { op, constant } = filter else {
            return Ok(false);
        };
        let want_empty = match op {
            CompareOp::Equal => true,
            CompareOp::NotEqual => false,
            _ => return Ok(false),
        };
        if !all_rows || constant.as_bytes() != Some(&b""[..]) || count == 0 {
            return Ok(false);
        }
        let (first, preceding) = self.validate_range(start, count)?;
        let mut previous = preceding;
        let mut selected = 0;
        sel.clear();
        sel.resize(count, 0);
        for (row, &current) in self.offsets[first..first + count].iter().enumerate() {
            sel[selected] = row as u32;
            selected += usize::from((current == previous) == want_empty);
            previous = current;
        }
        sel.truncate(selected);
        if !needs_values {
            // The strings themselves are not needed: nothing to decode.
            return Ok(true);
        }
        self.decode_rows((first, preceding), count, result, 0, Some(sel), None)?;
        Ok(true)
    }
}

impl FsstScanState {
    /// Scans rows `start..start + count` into `result` from `result_offset`; with `wanted`
    /// (ascending rows relative to `start`) the other rows are left empty.
    fn scan_rows(
        &mut self,
        start: usize,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
        wanted: Option<&[u32]>,
        vector_buffer: Option<usize>,
    ) -> Result<()> {
        if count == 0 {
            return Ok(());
        }
        let range = self.validate_range(start, count)?;
        self.decode_rows(range, count, result, result_offset, wanted, vector_buffer)
    }

    /// Decodes the `count` rows of the validated `range` (what [`Self::validate_range`]
    /// returned for them), as [`Self::scan_rows`] describes.
    fn decode_rows(
        &mut self,
        (first, preceding): (usize, u32),
        count: usize,
        result: &mut Vector,
        result_offset: usize,
        wanted: Option<&[u32]>,
        vector_buffer: Option<usize>,
    ) -> Result<()> {
        let mut decoded = self.decoded.take().and_then(Arc::into_inner).unwrap_or_default();
        let slots = result
            .values_mut::<StringT>()
            .get_mut(result_offset..result_offset + count)
            .ok_or_else(|| Error::internal("scan target vector too small"))?;
        slots.fill(StringT::default());
        // The dictionary offsets around a row.
        let ends = &self.offsets[first..first + count];
        let range = |row: usize| (if row == 0 { preceding } else { ends[row - 1] }, ends[row]);
        let compressed_bytes: usize = match wanted {
            None => (ends[count - 1] - preceding) as usize,
            Some(rows) => rows
                .iter()
                .map(|&row| {
                    let (from, to) = range(row as usize);
                    (to - from) as usize
                })
                .sum(),
        };
        // Each compressed byte decodes to at most 8 bytes, and the last decoded word may
        // reach 8 bytes further: with this capacity `decoded` never reallocates, so the
        // strings pointing into it stay valid.
        decoded.clear();
        decoded.reserve(compressed_bytes * 8 + 8);
        let mut decode = |row: usize| -> Result<()> {
            let (from, to) = range(row);
            if from == to {
                return Ok(());
            }
            let decoder = self
                .decoder
                .as_ref()
                .ok_or_else(|| Error::internal("FSST segment with strings but without a symbol table"))?;
            let compressed = self.compressed(from, to);
            let start = decoded.len();
            // SAFETY: `decoded` has room for `compressed.len() * 8 + 8` more bytes: its
            // capacity covers 8 bytes per compressed byte of every wanted string (each is
            // decoded once), plus 8.
            let length = unsafe { decoder.decompress_to(compressed, decoded.as_mut_ptr().add(start)) };
            if length == FSST_DECOMPRESS_INVALID_INPUT {
                return Err(invalid_compressed_string());
            }
            match vector_buffer {
                // The decoder reports the whole length even past the buffer.
                Some(buffer) if length > buffer => return Err(fsst_vector_buffer_overflow()),
                None if self.all_values_inlined && length > StringT::INLINE_LENGTH => {
                    return Err(decoded_string_too_large(length));
                }
                Some(_) | None => {}
            }
            // SAFETY: `decompress_to` initialised those `length` bytes.
            unsafe { decoded.set_len(start + length) };
            let string = &decoded[start..];
            if length <= StringT::INLINE_LENGTH {
                slots[row] = StringT::inline(string);
                // Inlined: the bytes are not needed any more.
                decoded.truncate(start);
            } else {
                // SAFETY: `decoded` keeps its allocation (see its capacity above) and is
                // kept alive by `result` below; on an error the slots are emptied.
                slots[row] = unsafe { StringT::from_raw(string) };
            }
            Ok(())
        };
        let outcome = match wanted {
            None => (0..count).try_for_each(&mut decode),
            Some(rows) => rows.iter().try_for_each(|&row| decode(row as usize)),
        };
        if outcome.is_err() {
            slots.fill(StringT::default());
            return outcome;
        }
        let decoded = Arc::new(decoded);
        if !decoded.is_empty() {
            result.add_keep_alive(Arc::clone(&decoded) as Arc<dyn std::any::Any + Send + Sync>);
        }
        self.decoded = Some(decoded);
        Ok(())
    }
}

/// `FSSTStorage::MINIMUM_COMPRESSION_RATIO`.
const MINIMUM_COMPRESSION_RATIO: f64 = 1.2;
/// `FSSTStorage::ANALYSIS_SAMPLE_SIZE`: the share of vectors sampled.
const ANALYSIS_SAMPLE_SIZE: f64 = 0.25;

/// A PCG32 generator (DuckDB's `RandomEngine`, which DuckDB seeds randomly; a fixed seed
/// keeps roastedduck's sampling reproducible).
#[derive(Debug)]
pub(crate) struct RandomEngine {
    state: u64,
}

impl RandomEngine {
    const MULTIPLIER: u64 = 6_364_136_223_846_793_005;
    const INCREMENT: u64 = 1_442_695_040_888_963_407;

    pub(crate) fn new(seed: u64) -> Self {
        let mut engine = Self { state: 0 };
        engine.next_u32();
        engine.state = engine.state.wrapping_add(seed);
        engine.next_u32();
        engine
    }

    fn next_u32(&mut self) -> u32 {
        let old = self.state;
        self.state = old.wrapping_mul(Self::MULTIPLIER).wrapping_add(Self::INCREMENT);
        let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
        let rotation = (old >> 59) as u32;
        xorshifted.rotate_right(rotation)
    }

    /// `NextRandom`: a value in `[0, 1)`.
    pub(crate) fn next_random(&mut self) -> f64 {
        f64::from(self.next_u32()) / 4_294_967_296.0
    }
}

/// `MinimumBitWidth(size_t)`.
fn bit_width(value: usize) -> u8 {
    minimum_bit_width_unsigned(value as u128, 64)
}

/// `FSSTAnalyzeState`: a sample of the strings to build a symbol table from.
#[derive(Debug)]
struct FsstAnalyzer {
    ty: LogicalType,
    info: CompressionInfo,
    count: usize,
    strings: Vec<Vec<u8>>,
    total_size: usize,
    random: RandomEngine,
    have_valid_row: bool,
    empty_strings: usize,
    encoder: Option<FsstEncoder>,
}

impl Analyzer for FsstAnalyzer {
    /// `FSSTStorage::StringAnalyze`.
    fn analyze(&mut self, input: &Vector, count: usize) -> Result<bool> {
        self.count += count;
        let sample_selected = !self.have_valid_row || self.random.next_random() < ANALYSIS_SAMPLE_SIZE;
        let limit = string_block_limit(self.info.block_size);
        for string in unified_strings(input, count).flatten() {
            if string.len() >= limit {
                return Ok(false);
            }
            if !sample_selected {
                continue;
            }
            if string.is_empty() {
                self.empty_strings += 1;
            } else {
                self.have_valid_row = true;
                self.total_size += string.len();
                self.strings.push(string.to_vec());
            }
        }
        Ok(true)
    }

    /// `FSSTStorage::StringFinalAnalyze`: compresses the sample to estimate the size.
    fn final_analyze(&mut self) -> Result<Option<u64>> {
        if self.strings.is_empty() {
            return Ok(None);
        }
        let strings: Vec<&[u8]> = self.strings.iter().map(Vec::as_slice).collect();
        let encoder = FsstEncoder::create(&strings);
        let compressed = encoder.compress(&strings);
        self.encoder = Some(encoder);
        let compressed_size: usize = compressed.iter().map(Vec::len).sum();
        let max_length = compressed.iter().map(Vec::len).max().unwrap_or(0);
        let width = bit_width(max_length);
        let bitpacked = required_size(strings.len() + self.empty_strings, width);
        let estimated_base = (bitpacked + compressed_size) as f64 * (1.0 / ANALYSIS_SAMPLE_SIZE);
        let blocks = estimated_base / (self.info.block_size - FSST_DECODER_SIZE) as f64;
        let estimated = estimated_base + blocks * FSST_DECODER_SIZE as f64;
        Ok(Some((estimated * MINIMUM_COMPRESSION_RATIO) as u64))
    }

    /// `FSSTStorage::InitCompression`.
    fn into_compressor(self: Box<Self>) -> Result<Box<dyn Compressor>> {
        let encoder = self
            .encoder
            .ok_or_else(|| Error::internal("No encoder found during FSST compression"))?;
        let symbol_table = encoder.export();
        let mut compressor = FsstCompressor {
            stats: StringStatsWriter::new(&self.ty),
            ty: self.ty,
            info: self.info,
            encoder,
            symbol_table,
            buffer: Vec::new(),
            count: 0,
            dict_size: 0,
            index_buffer: Vec::new(),
            max_compressed_length: 0,
            current_width: 0,
            last_fitting_size: 0,
        };
        compressor.create_empty_segment();
        Ok(Box::new(compressor))
    }
}

/// `FSSTCompressionState`: compressed strings grow backwards from the end of the block;
/// their lengths and the symbol table are written when the segment is finished.
#[derive(Debug)]
struct FsstCompressor {
    ty: LogicalType,
    info: CompressionInfo,
    encoder: FsstEncoder,
    symbol_table: Vec<u8>,
    buffer: Vec<u8>,
    count: u64,
    stats: StringStatsWriter,
    dict_size: usize,
    index_buffer: Vec<u64>,
    max_compressed_length: usize,
    current_width: u8,
    last_fitting_size: usize,
}

impl FsstCompressor {
    /// `CreateEmptySegment` + `Reset`.
    fn create_empty_segment(&mut self) {
        self.buffer = vec![0; self.info.block_size];
        self.count = 0;
        self.stats.clear();
        self.dict_size = 0;
        self.index_buffer.clear();
        self.current_width = 0;
        self.max_compressed_length = 0;
        self.last_fitting_size = 0;
    }

    /// `GetRequiredSize`.
    fn required_size(&self, length: usize) -> usize {
        let width = if length > self.max_compressed_length {
            bit_width(length)
        } else {
            self.current_width
        };
        FSST_HEADER_SIZE
            + self.dict_size
            + required_size(self.index_buffer.len() + 1, width)
            + length
            + self.symbol_table.len()
    }

    /// `HasEnoughSpace`.
    fn has_enough_space(&mut self, length: usize) -> bool {
        let required = self.required_size(length);
        if required <= self.info.block_size {
            self.last_fitting_size = required;
            return true;
        }
        false
    }

    /// Makes room for a string of `length` compressed bytes, flushing a full segment.
    fn reserve(&mut self, sink: &mut SegmentSink<'_>, length: usize) -> Result<()> {
        if !self.has_enough_space(length) {
            self.flush(sink, false)?;
            if !self.has_enough_space(length) {
                return Err(Error::internal(
                    "FSST string compression failed due to insufficient space in empty block",
                ));
            }
        }
        Ok(())
    }

    /// `UpdateState`.
    fn add_string(&mut self, sink: &mut SegmentSink<'_>, string: &[u8], compressed: &[u8]) -> Result<()> {
        self.reserve(sink, compressed.len())?;
        self.stats.update(string)?;
        self.dict_size += compressed.len();
        let position = self.info.block_size - self.dict_size;
        self.buffer[position..position + compressed.len()].copy_from_slice(compressed);
        self.index_buffer.push(compressed.len() as u64);
        self.max_compressed_length = self.max_compressed_length.max(compressed.len());
        self.current_width = bit_width(self.max_compressed_length);
        self.count += 1;
        Ok(())
    }

    /// `AddNull` / `AddEmptyString`.
    fn add_empty(&mut self, sink: &mut SegmentSink<'_>, null: bool) -> Result<()> {
        self.reserve(sink, 0)?;
        self.index_buffer.push(0);
        self.count += 1;
        if null {
            self.stats.set_has_null();
        } else {
            self.stats.update(b"")?;
        }
        Ok(())
    }

    /// `Flush` (with `Finalize`).
    fn flush(&mut self, sink: &mut SegmentSink<'_>, last: bool) -> Result<()> {
        let block_size = self.info.block_size;
        let index_size = required_size(self.count as usize, self.current_width);
        let total = FSST_HEADER_SIZE + index_size + self.dict_size + self.symbol_table.len();
        if total != self.last_fitting_size {
            return Err(Error::internal(
                "FSST string compression failed due to incorrect size calculation",
            ));
        }
        let symbol_table_offset = FSST_HEADER_SIZE + index_size;
        pack_buffer_u64(
            &self.index_buffer,
            self.current_width,
            &mut self.buffer[FSST_HEADER_SIZE..symbol_table_offset],
        );
        self.buffer[symbol_table_offset..symbol_table_offset + self.symbol_table.len()]
            .copy_from_slice(&self.symbol_table);
        self.buffer[8..12].copy_from_slice(&u32::from(self.current_width).to_le_bytes());
        self.buffer[12..16].copy_from_slice(&(symbol_table_offset as u32).to_le_bytes());
        // The dictionary header is only rewritten when the dictionary moves.
        let (dict_size, dict_end, segment_size) = if total >= self.info.compaction_flush_limit() {
            (0, block_size, block_size)
        } else {
            let new_offset = symbol_table_offset + self.symbol_table.len();
            self.buffer
                .copy_within(block_size - self.dict_size..block_size, new_offset);
            (self.dict_size, total, total)
        };
        self.buffer[..4].copy_from_slice(&(dict_size as u32).to_le_bytes());
        self.buffer[4..8].copy_from_slice(&(dict_end as u32).to_le_bytes());
        let stats = take_string_stats(&mut self.stats, &self.ty);
        sink.flush(FinishedSegment {
            data: self.buffer[..segment_size].to_vec(),
            count: self.count,
            stats,
            compression: CompressionType::Fsst,
            overflow_blocks: Vec::new(),
        })?;
        if !last {
            self.create_empty_segment();
        }
        Ok(())
    }
}

impl Compressor for FsstCompressor {
    /// `FSSTStorage::Compress`: the non-empty strings of the vector are compressed at once.
    fn compress(&mut self, sink: &mut SegmentSink<'_>, input: &Vector, count: usize) -> Result<()> {
        let strings: Vec<Option<&[u8]>> = unified_strings(input, count).collect();
        let to_compress: Vec<&[u8]> = strings
            .iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .copied()
            .collect();
        let compressed = self.encoder.compress(&to_compress);
        let mut next = compressed.iter();
        for string in strings {
            match string {
                None => self.add_empty(sink, true)?,
                Some([]) => self.add_empty(sink, false)?,
                Some(bytes) => {
                    let encoded = next
                        .next()
                        .ok_or_else(|| Error::internal("FSST compression failed to compress all strings"))?;
                    self.add_string(sink, bytes, encoded)?;
                }
            }
        }
        Ok(())
    }

    fn finalize(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        self.flush(sink, true)
    }
}

/// `FSSTFun::GetFunction(type).init_analyze`: only before `DICT_FSST` (storage version 5).
pub(crate) fn init_analyze(ty: &LogicalType, info: &CompressionInfo) -> Option<Box<dyn Analyzer>> {
    if info.storage_version >= StorageVersion::V1_3_0 {
        return None;
    }
    Some(Box::new(FsstAnalyzer {
        ty: ty.clone(),
        info: *info,
        count: 0,
        strings: Vec::new(),
        total_size: 0,
        random: RandomEngine::new(0),
        have_valid_row: false,
        empty_strings: 0,
        encoder: None,
    }))
}
