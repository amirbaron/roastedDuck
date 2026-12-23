//! Dictionary + FSST compression of strings (DuckDB's `dict_fsst.cpp` and
//! `compression/dict_fsst/*`).
//!
//! Segment layout (each part 8-byte aligned): the header (`dict_size`, `dict_count`, mode,
//! string length width, dictionary index width, symbol table size), the dictionary strings
//! back to back (FSST encoded in `DICT_FSST` and `FSST_ONLY` mode), the serialized symbol
//! table, the bit-packed length of every dictionary string and the bit-packed dictionary
//! index of every row. Dictionary entry 0 is NULL; `FSST_ONLY` segments store no indices:
//! row `i` is entry `i + 1`. The codec covers the column's validity
//! (`NO_VALIDITY_REQUIRED`).

use roastedduck_serde::StorageVersion;
use std::any::Any;
use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::{DictionaryInfo, LogicalType, SelectionVector, StringT, Vector};

use super::bitpacking_primitives::{
    GROUP_SIZE, minimum_bit_width_unsigned, pack_buffer_u64, required_size, round_up_to_group,
    unpack_buffer_u32,
};
use super::libfsst::{CompressedStrings, FSST_DECODER_SIZE, FsstDecoder, FsstEncoder, FsstImport};
use super::primitive::{
    align8, load, set_invalid_where, take_string_stats, unified_strings, write_string_ranges, write_strings,
};
use super::segment_reader::SegmentReader;
use super::string_map::StringMap;
use super::{
    Analyzer, CompressionInfo, CompressionType, Compressor, SegmentScan, filter_dictionary, keep_passing_rows,
};
use crate::checkpoint::column_checkpointer::{FinishedSegment, SegmentSink};
use crate::statistics::StringStatsWriter;
use crate::table::ColumnSegment;
use crate::table_filter::TableFilter;

/// The size of `dict_fsst_compression_header_t` (`DICTIONARY_HEADER_SIZE`).
pub(crate) const DICT_FSST_HEADER_SIZE: usize = 16;

/// The encoding of a `DICT_FSST` segment (`DictFSSTMode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum DictFsstMode {
    Dictionary = 0,
    DictFsst = 1,
    FsstOnly = 2,
}

/// The corruption messages of 2.0.1's `dict_fsst/decompression.cpp`.
mod dict_fsst_errors {
    use super::super::segment_reader::data_corruption;
    use roastedduck_common::Error;

    pub(super) fn packed_values_out_of_bounds(context: &str) -> Error {
        data_corruption(format!(
            "Corrupted {context}: packed values exceed the available space"
        ))
    }
    pub(super) fn invalid_mode(mode: u8) -> Error {
        data_corruption(format!(
            "Corrupted DICT_FSST segment: unrecognized compression mode {mode}"
        ))
    }
    pub(super) fn invalid_dictionary_count() -> Error {
        data_corruption("Corrupted DICT_FSST segment: dictionary has no NULL entry")
    }
    pub(super) fn zero_width_dictionary_too_large() -> Error {
        data_corruption(
            "Corrupted DICT_FSST segment: zero-width lengths allow at most two dictionary entries",
        )
    }
    pub(super) fn index_out_of_bounds() -> Error {
        data_corruption("Corrupted DICT_FSST segment: dictionary index is out of range")
    }
    pub(super) fn invalid_null_length() -> Error {
        data_corruption("Corrupted DICT_FSST segment: NULL dictionary entry has a nonzero length")
    }
    pub(super) fn string_lengths_out_of_bounds() -> Error {
        data_corruption("Corrupted DICT_FSST segment: string lengths exceed the dictionary size")
    }
    pub(super) fn invalid_bitpacking_width() -> Error {
        data_corruption(
            "Failed to scan dictionary string - bitpacking width was invalid. Database file appears to be corrupted.",
        )
    }
    pub(super) fn invalid_symbol_table() -> Error {
        data_corruption(
            "Failed to scan DICT_FSST string segment: invalid FSST symbol table. Database file appears to be \
             corrupted.",
        )
    }
}

/// `ReadBitpackedValues`: the bytes of `count` values of `width` bits in whole groups,
/// aligned for `u32` reads; returns their offset in the reader.
fn read_bitpacked_values(
    reader: &mut SegmentReader<'_>,
    count: usize,
    width: u8,
    context: &'static str,
) -> Result<(usize, usize)> {
    let group_count = count.div_ceil(GROUP_SIZE);
    let group_bytes = GROUP_SIZE * usize::from(width) / 8;
    if group_bytes > 0 && group_count > reader.remaining() / group_bytes {
        return Err(dict_fsst_errors::packed_values_out_of_bounds(context));
    }
    let start = reader.position();
    reader.read_bytes_aligned(group_count * group_bytes, 4)?;
    Ok((start, group_count * group_bytes))
}

/// A segment's whole dictionary as a vector (entry 0 is NULL), shared by the dictionary
/// vectors scanned from the segment, with the owner of its strings.
#[derive(Debug)]
struct Dictionary {
    vector: Arc<Vector>,
    info: Arc<DictionaryInfo>,
    strings: Arc<dyn Any + Send + Sync>,
}

/// The scan state of a `DICT_FSST` segment (DuckDB's `dict_fsst::CompressedStringScanState`
/// with its validated `SegmentLayout`). A scan decodes the dictionary once (`Initialize`
/// with a dictionary); `FSST_ONLY` segments, fetches and scans that only select a few strings
/// decode the strings they read.
#[derive(Debug)]
pub(crate) struct DictFsstScanState {
    data: crate::table::column_segment::PersistentData,
    mode: DictFsstMode,
    dict_count: usize,
    /// The dictionary strings: a byte range of the segment.
    dictionary_range: (usize, usize),
    /// The bit-packed dictionary indices: a byte range of the segment and their width.
    indices_range: (usize, usize),
    indices_width: u8,
    /// The length of every dictionary entry (`string_lengths`).
    string_lengths: Vec<u32>,
    decoder: Option<FsstDecoder>,
    /// `all_values_inlined` (set by scans from the segment statistics).
    all_values_inlined: bool,
    /// Whether scans decode the dictionary.
    has_dictionary: bool,
    dictionary: Option<Dictionary>,
    /// The strings selected while the dictionary was not decoded.
    selected: usize,
    /// `filter_result`: the filter last evaluated on the dictionary (by address) and
    /// whether each entry passes it.
    verdicts: Option<(usize, Vec<bool>)>,
    /// The sequential position of scans without a dictionary (`decompress_position`,
    /// `decompress_offset`).
    decompress_position: usize,
    decompress_offset: usize,
    selection: Vec<u32>,
}

impl DictFsstScanState {
    /// `StringInitScan`: the layout, the symbol table, the lengths and the dictionary.
    pub(crate) fn new(segment: &ColumnSegment) -> Result<Self> {
        let mut state = Self::initialize(segment)?;
        state.has_dictionary = state.mode != DictFsstMode::FsstOnly;
        let stats = segment.statistics();
        state.all_values_inlined = stats.string().is_some_and(|string| {
            string.has_max_string_length && string.max_string_length as usize <= StringT::INLINE_LENGTH
        });
        Ok(state)
    }

    /// `ReadLayout` + `Initialize(false)`: a state that decodes single strings.
    pub(super) fn initialize(segment: &ColumnSegment) -> Result<Self> {
        let data = segment.pin_persistent()?;
        let bytes = data.bytes();
        let mut reader = SegmentReader::from_segment(bytes, segment, "DICT_FSST segment")?;
        let dict_size = reader.read::<u32>()? as usize;
        let dict_count = reader.read::<u32>()? as usize;
        let mode = reader.read::<u8>()?;
        let lengths_width = reader.read::<u8>()?;
        let indices_width = reader.read::<u8>()?;
        reader.skip(1)?;
        let symbol_table_size = reader.read::<u32>()? as usize;
        let mode = match mode {
            0 => DictFsstMode::Dictionary,
            1 => DictFsstMode::DictFsst,
            2 => DictFsstMode::FsstOnly,
            other => return Err(dict_fsst_errors::invalid_mode(other)),
        };
        if dict_count == 0 {
            return Err(dict_fsst_errors::invalid_dictionary_count());
        }
        let segment_count = segment.count() as usize;
        if mode == DictFsstMode::FsstOnly && segment_count > dict_count - 1 {
            return Err(dict_fsst_errors::index_out_of_bounds());
        }
        if indices_width > 32 || lengths_width > 32 {
            return Err(dict_fsst_errors::invalid_bitpacking_width());
        }
        if lengths_width == 0 {
            // FSST segments keep nonempty training strings, so their lengths cannot all be 0.
            if mode != DictFsstMode::Dictionary {
                return Err(dict_fsst_errors::invalid_bitpacking_width());
            }
            if dict_count > 2 {
                return Err(dict_fsst_errors::zero_width_dictionary_too_large());
            }
        }
        reader.align(8)?;
        let dictionary_start = reader.position();
        let dictionary_size = reader.read_sub_reader(dict_size, "DICT_FSST dictionary")?.size();
        reader.align(8)?;
        let symbol_table = reader.read_sub_reader(symbol_table_size, "DICT_FSST symbol table")?;
        reader.align(8)?;
        let lengths = read_bitpacked_values(&mut reader, dict_count, lengths_width, "DICT_FSST lengths")?;
        reader.align(8)?;
        let indices = read_bitpacked_values(
            &mut reader,
            segment_count,
            indices_width,
            "DICT_FSST dictionary indices",
        )?;
        // `Initialize`.
        let decoder = if mode == DictFsstMode::Dictionary {
            None
        } else {
            match FsstDecoder::import_checked(symbol_table.bytes()) {
                FsstImport::Imported(decoder, _) => Some(*decoder),
                FsstImport::VersionMismatch | FsstImport::OutOfBounds => {
                    return Err(dict_fsst_errors::invalid_symbol_table());
                }
            }
        };
        let mut string_lengths = vec![0u32; round_up_to_group(dict_count)];
        let lengths_bytes = &bytes[lengths.0..lengths.0 + lengths.1];
        let group_bytes = GROUP_SIZE * usize::from(lengths_width) / 8;
        let mut total_bytes = 0u64;
        for group in (0..dict_count).step_by(GROUP_SIZE) {
            let source = &lengths_bytes[group / GROUP_SIZE * group_bytes..];
            unpack_buffer_u32(
                source,
                GROUP_SIZE,
                lengths_width,
                &mut string_lengths[group..group + GROUP_SIZE],
            );
            let end = (group + GROUP_SIZE).min(dict_count);
            total_bytes += string_lengths[group..end]
                .iter()
                .map(|&length| u64::from(length))
                .sum::<u64>();
            if total_bytes > dictionary_size as u64 {
                return Err(dict_fsst_errors::string_lengths_out_of_bounds());
            }
        }
        if string_lengths[0] != 0 {
            return Err(dict_fsst_errors::invalid_null_length());
        }
        Ok(Self {
            data,
            mode,
            dict_count,
            dictionary_range: (dictionary_start, dictionary_size),
            indices_range: indices,
            indices_width,
            string_lengths,
            decoder,
            all_values_inlined: false,
            has_dictionary: false,
            dictionary: None,
            selected: 0,
            verdicts: None,
            decompress_position: 0,
            decompress_offset: 0,
            selection: Vec::new(),
        })
    }

    /// `FetchStringFromDict`: decodes entry `index` (stored at `offset` of the dictionary)
    /// onto `out`.
    fn fetch_string(
        &self,
        dictionary: &SegmentReader<'_>,
        offset: usize,
        index: usize,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        if index == 0 {
            return Ok(());
        }
        let length = self.string_lengths[index] as usize;
        let raw = dictionary.get_bytes(offset, length)?;
        let Some(decoder) = &self.decoder else {
            out.extend_from_slice(raw);
            return Ok(());
        };
        if length == 0 {
            return Ok(());
        }
        let begin = out.len();
        decoder.decompress_into(raw, out)?;
        if self.all_values_inlined && out.len() - begin > StringT::INLINE_LENGTH {
            return Err(super::fsst::decoded_string_too_large(out.len() - begin));
        }
        Ok(())
    }

    /// The dictionary's bytes, read bounds-checked.
    fn dictionary_reader(&self) -> SegmentReader<'_> {
        let (start, size) = self.dictionary_range;
        SegmentReader::new(&self.data.bytes()[start..start + size], "DICT_FSST dictionary")
    }

    /// Decodes the dictionary before `count` rows are read, all of them or, with
    /// `is_selection`, a part of many more. It is not decoded yet if so far only few strings
    /// were selected.
    fn prepare_dictionary(
        &mut self,
        segment: &ColumnSegment,
        count: usize,
        is_selection: bool,
    ) -> Result<()> {
        if !self.has_dictionary || self.dictionary.is_some() {
            return Ok(());
        }
        self.selected += count;
        if is_selection && self.selected < self.dict_count / 8 {
            return Ok(());
        }
        self.decode_dictionary(segment)
    }

    /// Decodes every dictionary entry (index 0 is NULL and stays empty).
    fn decode_dictionary(&mut self, segment: &ColumnSegment) -> Result<()> {
        let reader = self.dictionary_reader();
        let mut strings = Vec::new();
        let mut entries = Vec::with_capacity(self.dict_count);
        let mut offset = 0;
        for index in 0..self.dict_count {
            let begin = strings.len();
            self.fetch_string(&reader, offset, index, &mut strings)?;
            offset += self.string_lengths[index] as usize;
            entries.push(begin..strings.len());
        }
        let strings = Arc::new(strings);
        let mut vector = Vector::flat(segment.logical_type().clone(), self.dict_count);
        write_string_ranges(&mut vector, 0, &strings, entries)?;
        vector.set_null(0);
        self.dictionary = Some(Dictionary {
            vector: Arc::new(vector),
            info: Arc::new(DictionaryInfo::new(self.dict_count)),
            strings,
        });
        Ok(())
    }

    /// `GetSelVec`: the dictionary index of rows `start..start + count` (in
    /// `self.selection[..count]`), validated.
    fn unpack_selection(&mut self, start: usize, count: usize) -> Result<()> {
        let start_offset = start % GROUP_SIZE;
        let decompress_count = round_up_to_group(count + start_offset);
        self.selection.resize(decompress_count, 0);
        let group_bytes = GROUP_SIZE * usize::from(self.indices_width) / 8;
        let source_offset = (start / GROUP_SIZE) * group_bytes;
        let source_size = required_size(decompress_count, self.indices_width);
        let (indices_start, indices_size) = self.indices_range;
        let src = self.data.bytes()[indices_start..indices_start + indices_size]
            .get(source_offset..source_offset + source_size)
            .ok_or_else(|| Error::internal("DICT_FSST selection read past the dictionary indices"))?;
        unpack_buffer_u32(src, decompress_count, self.indices_width, &mut self.selection);
        self.selection.copy_within(start_offset..start_offset + count, 0);
        self.selection.truncate(count);
        // All of them, without an early exit, so that the loop vectorises.
        let largest = self.selection.iter().copied().fold(0, u32::max);
        if largest as usize >= self.dict_count {
            return Err(dict_fsst_errors::index_out_of_bounds());
        }
        Ok(())
    }

    /// `ScanToFlatVector` / `Select`: rows `start + row` for every `row` of `rows`
    /// (ascending, below `count`) into rows `result_offset + row` of `result`.
    pub(super) fn scan_rows(
        &mut self,
        start: usize,
        count: usize,
        rows: impl Iterator<Item = usize> + Clone,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        if self.mode != DictFsstMode::FsstOnly {
            self.unpack_selection(start, count)?;
        }
        let target_too_small = || Error::internal("scan target vector too small");
        let Some(dictionary) = &self.dictionary else {
            return self.decode_rows(start, rows, result, result_offset);
        };
        let entries = dictionary.vector.values::<StringT>();
        let target = result
            .values_mut::<StringT>()
            .get_mut(result_offset..result_offset + count)
            .ok_or_else(target_too_small)?;
        for row in rows {
            target[row] = entries[self.selection[row] as usize];
        }
        result.add_keep_alive(Arc::clone(&dictionary.strings));
        let selection = &self.selection;
        set_invalid_where(result, result_offset, count, |row| selection[row] != 0);
        Ok(())
    }

    /// [`Self::scan_rows`] without a dictionary: decodes the strings of `rows`.
    fn decode_rows(
        &mut self,
        start: usize,
        rows: impl Iterator<Item = usize> + Clone,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        // An FSST-only segment stores the string of row `i` as entry `i + 1`.
        let selection = (self.mode != DictFsstMode::FsstOnly).then_some(&self.selection);
        let entry = |row: usize| selection.map_or(start + row + 1, |selection| selection[row] as usize);
        // Room for every selected string decoded (at most 8 bytes per code, plus the last
        // word), so that `decoded` grows once.
        let encoded: usize = rows
            .clone()
            .map(|row| {
                self.string_lengths
                    .get(entry(row))
                    .map_or(0, |&length| length as usize)
            })
            .sum();
        let mut decoded = Vec::with_capacity(encoded * 8 + 8);
        let mut ranges = Vec::with_capacity(rows.size_hint().0);
        let (mut position, mut offset) = (self.decompress_position, self.decompress_offset);
        let reader = self.dictionary_reader();
        for row in rows.clone() {
            let number = entry(row);
            let begin = decoded.len();
            if number != 0 {
                if position > number {
                    // A scan that restarts (DuckDB's scans only move forward).
                    (position, offset) = (0, 0);
                }
                let skipped = &self.string_lengths[position..number];
                offset += skipped.iter().map(|&length| length as usize).sum::<usize>();
                position = number;
                self.fetch_string(&reader, offset, number, &mut decoded)?;
            }
            ranges.push(begin..decoded.len());
        }
        (self.decompress_position, self.decompress_offset) = (position, offset);
        let nulls = rows.clone().filter(|&row| entry(row) == 0).collect::<Vec<_>>();
        write_strings(
            result,
            rows.map(|row| result_offset + row).zip(ranges),
            &Arc::new(decoded),
        )?;
        for row in nulls {
            result.set_null(result_offset + row);
        }
        Ok(())
    }
}

impl SegmentScan for DictFsstScanState {
    /// `ScanToFlatVector`.
    fn scan(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        self.prepare_dictionary(segment, count, false)?;
        self.scan_rows(start, count, 0..count, result, result_offset)
    }

    fn select_part(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
        sel: &[u32],
    ) -> Result<bool> {
        self.prepare_dictionary(segment, sel.len(), true)?;
        self.scan_rows(
            start,
            count,
            sel.iter().map(|&row| row as usize),
            result,
            result_offset,
        )?;
        Ok(true)
    }

    /// `DictFSSTSelect`: a segment with a dictionary is scanned as a dictionary vector
    /// instead.
    fn select(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        sel: &[u32],
    ) -> Result<bool> {
        if !sel.is_sorted() {
            return Ok(false);
        }
        self.prepare_dictionary(segment, sel.len(), true)?;
        if self.dictionary.is_some() {
            return Ok(false);
        }
        self.scan_rows(start, count, sel.iter().map(|&row| row as usize), result, 0)?;
        Ok(true)
    }

    fn has_dictionary(&self) -> bool {
        self.has_dictionary
    }

    /// `ScanToDictionaryVector`.
    fn scan_dictionary(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        count: usize,
    ) -> Result<Option<Vector>> {
        self.prepare_dictionary(segment, count, false)?;
        let Some((vector, info)) = self
            .dictionary
            .as_ref()
            .map(|dictionary| (Arc::clone(&dictionary.vector), Arc::clone(&dictionary.info)))
        else {
            return Ok(None);
        };
        self.unpack_selection(start, count)?;
        let selection = SelectionVector::new(self.selection.clone());
        Ok(Some(Vector::storage_dictionary(vector, selection, info)))
    }

    /// `DictFSSTFilter`: evaluates `filter` once per dictionary entry.
    fn filter(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        sel: &mut Vec<u32>,
        all_rows: bool,
        filter: &TableFilter,
        needs_values: bool,
    ) -> Result<bool> {
        self.prepare_dictionary(segment, count, false)?;
        let Some(dictionary) = &self.dictionary else {
            return Ok(false);
        };
        filter_dictionary(&mut self.verdicts, filter, &dictionary.vector, self.dict_count)?;
        self.unpack_selection(start, count)?;
        let verdicts = self.verdicts.as_ref().map_or(&[][..], |(_, verdicts)| verdicts);
        keep_passing_rows(sel, all_rows, &self.selection, verdicts);
        if needs_values {
            self.scan_rows(start, count, sel.iter().map(|&row| row as usize), result, 0)?;
        }
        Ok(true)
    }
}

/// `DictFSSTCompression::STRING_SIZE_LIMIT`.
const STRING_SIZE_LIMIT: usize = 16384;
/// Where the dictionary starts (after the header, 8-byte aligned).
const DICTIONARY_START: usize = DICT_FSST_HEADER_SIZE.next_multiple_of(8);
/// `DICTIONARY_ENCODE_THRESHOLD`: dictionaries smaller than this are not FSST encoded.
const DICTIONARY_ENCODE_THRESHOLD: usize = 4096;

/// `MinimumBitWidth` of an unsigned value.
fn bit_width(value: usize) -> u8 {
    minimum_bit_width_unsigned(value as u128, 64)
}

/// `GetStringSizeLimit`: the exclusive limit of string lengths that fit an empty segment
/// (plain, or FSST encoded in the worst case of every byte escaped).
fn string_size_limit(available: usize, fsst_encoded: bool) -> usize {
    let mut max_string_length = STRING_SIZE_LIMIT - 1;
    if fsst_encoded {
        max_string_length *= 2;
    }
    let lengths_space = required_size(2, bit_width(max_string_length));
    let indices_space = required_size(1, bit_width(1));
    let mut metadata = align8(DICT_FSST_HEADER_SIZE);
    if fsst_encoded {
        metadata += 7;
    }
    metadata += 7;
    if fsst_encoded {
        metadata += align8(FSST_DECODER_SIZE);
    }
    metadata += align8(lengths_space);
    metadata += indices_space;
    let mut max_string_size = available - metadata;
    if fsst_encoded {
        max_string_size /= 2;
    }
    STRING_SIZE_LIMIT.min(max_string_size + 1)
}

/// `DictFSSTAnalyzeState`.
#[derive(Debug)]
struct DictFsstAnalyzer {
    ty: LogicalType,
    info: CompressionInfo,
    contains_nulls: bool,
    string_size_limit: usize,
    fsst_string_size_limit: usize,
    disable_fsst: bool,
    total_string_length: usize,
    total_count: usize,
}

impl Analyzer for DictFsstAnalyzer {
    fn analyze(&mut self, input: &Vector, count: usize) -> Result<bool> {
        for string in unified_strings(input, count) {
            let Some(bytes) = string else {
                self.contains_nulls = true;
                continue;
            };
            self.total_string_length += bytes.len();
            if bytes.len() >= self.string_size_limit {
                return Ok(false);
            }
            if bytes.len() >= self.fsst_string_size_limit {
                self.disable_fsst = true;
            }
        }
        self.total_count += count;
        Ok(true)
    }

    fn final_analyze(&mut self) -> Result<Option<u64>> {
        Ok(Some((self.total_string_length as f64 / 2.0) as u64))
    }

    fn into_compressor(self: Box<Self>) -> Result<Box<dyn Compressor>> {
        let map_capacity = self.total_count.min(self.info.block_size) / 2;
        let mut compressor = DictFsstCompressor {
            stats: StringStatsWriter::new(&self.ty),
            ty: self.ty,
            info: self.info,
            contains_nulls: self.contains_nulls,
            disable_fsst: self.disable_fsst,
            buffer: Vec::new(),
            dictionary_offset: 0,
            string_lengths_space: 0,
            string_lengths: Vec::new(),
            dict_count: 0,
            string_lengths_width: 0,
            real_string_lengths_width: 0,
            dictionary_indices_space: 0,
            dictionary_indices: Vec::new(),
            dictionary_indices_width: 0,
            map: StringMap::new(map_capacity),
            encoding_bytes: Vec::new(),
            encoding_lengths: Vec::new(),
            to_encode_string_sum: 0,
            tuple_count: 0,
            encoder: None,
            symbol_table: Vec::new(),
            append_state: AppendState::Regular,
        };
        compressor.create_empty_segment();
        Ok(Box::new(compressor))
    }
}

/// `DictionaryAppendState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AppendState {
    /// The symbol table threshold was not reached yet.
    Regular,
    /// The dictionary is FSST encoded; new entries are encoded lazily.
    Encoded,
    /// The threshold was reached and encoding did not pay off.
    NotEncoded,
    /// The dictionary is encoded and every row is its own entry (`FSST_ONLY`).
    EncodedAllUnique,
}

impl AppendState {
    fn is_encoded(self) -> bool {
        matches!(self, Self::Encoded | Self::EncodedAllUnique)
    }

    /// `ConvertToMode`.
    fn mode(self) -> DictFsstMode {
        match self {
            Self::Encoded => DictFsstMode::DictFsst,
            Self::Regular | Self::NotEncoded => DictFsstMode::Dictionary,
            Self::EncodedAllUnique => DictFsstMode::FsstOnly,
        }
    }
}

/// `DictFSSTCompressionState`.
#[derive(Debug)]
struct DictFsstCompressor {
    ty: LogicalType,
    info: CompressionInfo,
    contains_nulls: bool,
    disable_fsst: bool,
    buffer: Vec<u8>,
    stats: StringStatsWriter,
    /// Bytes of dictionary written (`dictionary_offset`).
    dictionary_offset: usize,
    string_lengths_space: usize,
    string_lengths: Vec<u32>,
    dict_count: u32,
    string_lengths_width: u8,
    real_string_lengths_width: u8,
    dictionary_indices_space: usize,
    dictionary_indices: Vec<u32>,
    dictionary_indices_width: u8,
    /// The plain strings of the dictionary (not used once every row is its own entry).
    map: StringMap,
    /// New entries waiting to be FSST encoded (`dictionary_encoding_buffer`): their bytes and
    /// lengths.
    encoding_bytes: Vec<u8>,
    encoding_lengths: Vec<usize>,
    to_encode_string_sum: usize,
    tuple_count: usize,
    encoder: Option<FsstEncoder>,
    symbol_table: Vec<u8>,
    append_state: AppendState,
}

/// The strings of `bytes`, which has them one after another.
fn split_strings(mut bytes: &[u8], lengths: impl Iterator<Item = usize>) -> Vec<&[u8]> {
    lengths
        .map(|length| {
            let (string, rest) = bytes.split_at(length);
            bytes = rest;
            string
        })
        .collect()
}

/// What to add in `CompressInternal`: a lookup of an existing entry or a new entry.
enum Addition<'a> {
    Lookup(u32),
    New(&'a [u8]),
}

impl DictFsstCompressor {
    /// `CreateEmptySegment`.
    fn create_empty_segment(&mut self) {
        self.buffer = vec![0; self.info.block_size];
        self.stats.clear();
        self.append_state = if self.disable_fsst {
            AppendState::NotEncoded
        } else {
            AppendState::Regular
        };
        self.string_lengths_width = 0;
        self.real_string_lengths_width = 0;
        self.dictionary_indices_width = 0;
        self.string_lengths_space = 0;
        self.dictionary_indices_space = 0;
        self.tuple_count = 0;
        self.string_lengths.clear();
        self.string_lengths.push(0);
        self.dict_count = 1;
        self.symbol_table.clear();
        self.dictionary_offset = 0;
    }

    /// The available space of the segment: `REGULAR` reserves room for a symbol table.
    fn available_space(&self, state: AppendState) -> usize {
        if state == AppendState::Regular {
            self.info.block_size - FSST_DECODER_SIZE
        } else {
            self.info.block_size
        }
    }

    /// `AddLookup`.
    fn add_lookup(&mut self, state: AppendState, lookup: u32, recalculate: bool) -> bool {
        let mut new_indices_space = self.dictionary_indices_space;
        if state != AppendState::EncodedAllUnique && recalculate {
            new_indices_space = required_size(self.tuple_count + 1, self.dictionary_indices_width);
        }
        let mut required = align8(DICT_FSST_HEADER_SIZE) + self.dictionary_offset;
        if state == AppendState::Encoded {
            required += self.to_encode_string_sum;
        }
        required = align8(required);
        if state.is_encoded() {
            required = align8(required + self.symbol_table.len());
        }
        required = align8(required + self.string_lengths_space) + new_indices_space;
        if required > self.available_space(state) {
            return false;
        }
        if recalculate {
            self.dictionary_indices_space = new_indices_space;
        }
        self.dictionary_indices.push(lookup);
        true
    }

    /// `AddToDictionary`.
    fn add_to_dictionary(&mut self, state: AppendState, string: &[u8], recalculate: bool) -> bool {
        let mut length = string.len();
        if state == AppendState::Encoded {
            // Encoding may double the size; entries are encoded lazily.
            length *= 2;
        }
        let requires_higher_length_width = length >= 1usize << self.string_lengths_width;
        let requires_higher_index_width = self.dict_count as usize >= 1usize << self.dictionary_indices_width;
        let recalculate_lengths_space = (self.dict_count as usize).is_multiple_of(GROUP_SIZE);
        let mut new_lengths_width = self.string_lengths_width;
        let mut new_lengths_space = self.string_lengths_space;
        if requires_higher_length_width {
            new_lengths_width = bit_width(length);
        }
        if requires_higher_length_width || recalculate_lengths_space {
            new_lengths_space = required_size(self.dict_count as usize + 1, new_lengths_width);
        }
        let mut new_indices_width = self.dictionary_indices_width;
        let mut new_indices_space = self.dictionary_indices_space;
        if state != AppendState::EncodedAllUnique {
            if requires_higher_index_width {
                new_indices_width = bit_width(self.dict_count as usize);
            }
            if requires_higher_index_width || recalculate {
                new_indices_space = required_size(self.tuple_count + 1, new_indices_width);
            }
        }
        let mut required = align8(DICT_FSST_HEADER_SIZE) + self.dictionary_offset + length;
        if state == AppendState::Encoded {
            if self.to_encode_string_sum == 0 {
                required += 7;
            }
            required += self.to_encode_string_sum;
        }
        required = align8(required);
        if state.is_encoded() {
            required = align8(required + self.symbol_table.len());
        }
        required = align8(required + new_lengths_space) + new_indices_space;
        if required > self.available_space(state) {
            return false;
        }
        self.dictionary_indices.push(self.dict_count);
        if state == AppendState::Encoded {
            self.encoding_bytes.extend_from_slice(string);
            self.encoding_lengths.push(string.len());
            if self.to_encode_string_sum == 0 {
                self.to_encode_string_sum = 7;
            }
            self.to_encode_string_sum += length;
            self.map.insert(string);
        } else {
            self.string_lengths.push(length as u32);
            let start = DICTIONARY_START + self.dictionary_offset;
            self.buffer[start..start + length].copy_from_slice(string);
            self.dictionary_offset += length;
            if state != AppendState::EncodedAllUnique {
                self.map.insert(string);
            }
        }
        self.dict_count += 1;
        if requires_higher_length_width {
            self.string_lengths_width = new_lengths_width;
        }
        if requires_higher_length_width || recalculate_lengths_space {
            self.string_lengths_space = new_lengths_space;
        }
        if requires_higher_index_width {
            self.dictionary_indices_width = new_indices_width;
        }
        if requires_higher_index_width || recalculate {
            self.dictionary_indices_space = new_indices_space;
        }
        true
    }

    /// Adds a lookup or a new entry in `state`.
    fn add(&mut self, state: AppendState, addition: &Addition<'_>, recalculate: bool) -> bool {
        match addition {
            Addition::Lookup(lookup) => self.add_lookup(state, *lookup, recalculate),
            Addition::New(string) => self.add_to_dictionary(state, string, recalculate),
        }
    }

    /// `FlushEncodingBuffer`: encodes the pending entries into the dictionary.
    fn flush_encoding_buffer(&mut self) -> Result<()> {
        if self.encoding_lengths.is_empty() {
            return Ok(());
        }
        let encoder = self
            .encoder
            .as_ref()
            .ok_or_else(|| Error::internal("DICT_FSST encoding without an encoder"))?;
        let mut taken = align8(DICT_FSST_HEADER_SIZE) + self.symbol_table.len();
        taken = align8(align8(taken) + self.string_lengths_space) + self.dictionary_indices_space;
        taken = align8(taken) + self.dictionary_offset;
        let strings = split_strings(&self.encoding_bytes, self.encoding_lengths.iter().copied());
        let compressed = encoder.compress_with_limit(&strings, self.info.block_size - taken);
        if compressed.len() != strings.len() {
            return Err(Error::new(
                ErrorKind::Fatal,
                "Somehow we did not have enough room in the segment to store the encoded strings",
            ));
        }
        self.string_lengths_width = self.real_string_lengths_width;
        let mut biggest = (1usize << self.string_lengths_width) - 1;
        let bytes = compressed.bytes();
        let start = DICTIONARY_START + self.dictionary_offset;
        self.buffer[start..start + bytes.len()].copy_from_slice(bytes);
        self.dictionary_offset += bytes.len();
        for encoded in compressed.iter() {
            biggest = biggest.max(encoded.len());
            self.string_lengths.push(encoded.len() as u32);
        }
        if biggest >= 1usize << self.string_lengths_width {
            self.string_lengths_width = bit_width(biggest);
        }
        self.real_string_lengths_width = self.string_lengths_width;
        self.string_lengths_space = required_size(self.dict_count as usize, self.string_lengths_width);
        self.to_encode_string_sum = 0;
        self.encoding_bytes.clear();
        self.encoding_lengths.clear();
        Ok(())
    }

    /// `AllUnique`: every row so far added its own entry.
    fn all_unique(&self) -> bool {
        self.string_lengths.len() - 1 == self.tuple_count
    }

    /// `TryEncode`: with a full plain dictionary, tries to FSST encode it.
    fn try_encode(&mut self) -> AppendState {
        if self.dictionary_offset < DICTIONARY_ENCODE_THRESHOLD {
            return AppendState::NotEncoded;
        }
        let new_state = if !self.contains_nulls && self.all_unique() {
            AppendState::EncodedAllUnique
        } else {
            AppendState::Encoded
        };
        let start = DICTIONARY_START;
        let dictionary = self.buffer[start..start + self.dictionary_offset].to_vec();
        let lengths = self.string_lengths[1..].iter();
        let strings = split_strings(&dictionary, lengths.map(|&length| length as usize));
        let encoder = FsstEncoder::create(&strings);
        let compressed = encoder.compress_with_limit(&strings, self.dictionary_offset);
        let new_size = compressed.bytes().len();
        let max_length = compressed.iter().map(<[u8]>::len).max().unwrap_or(0);
        let mut usable = compressed.len() == strings.len()
            && new_size + DICTIONARY_ENCODE_THRESHOLD <= self.dictionary_offset;
        let symbol_table = encoder.export();
        let new_lengths_width = bit_width(max_length);
        let new_lengths_space = required_size(self.dict_count as usize, new_lengths_width);
        if usable {
            let mut required = align8(align8(DICT_FSST_HEADER_SIZE) + new_size) + symbol_table.len();
            required = align8(align8(required) + new_lengths_space) + self.dictionary_indices_space;
            usable = required <= self.info.block_size;
        }
        if !usable {
            // The plain dictionary stays.
            return AppendState::NotEncoded;
        }
        // Rewrite the dictionary encoded.
        self.buffer[start..start + new_size].copy_from_slice(compressed.bytes());
        if new_state == AppendState::EncodedAllUnique {
            self.dictionary_indices_width = 0;
            self.dictionary_indices_space = 0;
        }
        self.map.clear();
        if new_state == AppendState::Encoded {
            for string in &strings {
                self.map.insert(string);
            }
        }
        for (length, encoded) in self.string_lengths[1..].iter_mut().zip(compressed.iter()) {
            *length = encoded.len() as u32;
        }
        self.dictionary_offset = new_size;
        self.string_lengths_width = new_lengths_width;
        self.string_lengths_space = new_lengths_space;
        self.real_string_lengths_width = new_lengths_width;
        self.symbol_table = symbol_table;
        self.encoder = Some(encoder);
        new_state
    }

    /// `Finalize`: writes the header, symbol table, string lengths and indices.
    fn finalize_segment(&mut self) -> FinishedSegment {
        let encoded = self.append_state.is_encoded();
        let symbol_table_size = if encoded { self.symbol_table.len() } else { 0 };
        let mut required = align8(align8(DICT_FSST_HEADER_SIZE) + self.dictionary_offset);
        if encoded {
            required = align8(required + symbol_table_size);
        }
        required = align8(required + self.string_lengths_space) + self.dictionary_indices_space;
        let symbol_table_dest = align8(DICTIONARY_START + self.dictionary_offset);
        let lengths_dest = align8(symbol_table_dest + symbol_table_size);
        let indices_dest = align8(lengths_dest + self.string_lengths_space);
        // 2.0.1 zeroes the header and the alignment gaps: the plain dictionary an
        // encoding replaced leaves bytes behind the shorter encoded one.
        for (start, end) in [
            (0, DICTIONARY_START),
            (DICTIONARY_START + self.dictionary_offset, symbol_table_dest),
            (symbol_table_dest + symbol_table_size, lengths_dest),
            (lengths_dest + self.string_lengths_space, indices_dest),
        ] {
            self.buffer[start..end].fill(0);
        }
        self.buffer[0..4].copy_from_slice(&(self.dictionary_offset as u32).to_le_bytes());
        self.buffer[4..8].copy_from_slice(&self.dict_count.to_le_bytes());
        self.buffer[8] = self.append_state.mode() as u8;
        self.buffer[9] = self.string_lengths_width;
        self.buffer[10] = self.dictionary_indices_width;
        self.buffer[12..16].copy_from_slice(&(symbol_table_size as u32).to_le_bytes());
        if encoded {
            self.buffer[symbol_table_dest..symbol_table_dest + symbol_table_size]
                .copy_from_slice(&self.symbol_table);
        }
        let lengths: Vec<u64> = self.string_lengths.iter().map(|&l| u64::from(l)).collect();
        let lengths_size = required_size(lengths.len(), self.string_lengths_width);
        pack_buffer_u64(
            &lengths,
            self.string_lengths_width,
            &mut self.buffer[lengths_dest..lengths_dest + lengths_size],
        );
        let indices: Vec<u64> = self.dictionary_indices.iter().map(|&i| u64::from(i)).collect();
        let indices_size = required_size(indices.len(), self.dictionary_indices_width);
        pack_buffer_u64(
            &indices,
            self.dictionary_indices_width,
            &mut self.buffer[indices_dest..indices_dest + indices_size],
        );
        let stats = take_string_stats(&mut self.stats, &self.ty);
        FinishedSegment {
            data: self.buffer[..required].to_vec(),
            count: self.tuple_count as u64,
            stats,
            compression: CompressionType::DictFsst,
            overflow_blocks: Vec::new(),
        }
    }

    /// `Flush`.
    fn flush(&mut self, sink: &mut SegmentSink<'_>, last: bool) -> Result<()> {
        if last {
            self.flush_encoding_buffer()?;
        }
        if self.tuple_count == 0 {
            return Ok(());
        }
        let segment = self.finalize_segment();
        sink.flush(segment)?;
        self.map.clear();
        self.string_lengths.clear();
        self.dictionary_indices.clear();
        self.encoder = None;
        self.symbol_table.clear();
        if !last {
            self.create_empty_segment();
        }
        Ok(())
    }

    /// `CompressInternal`: tries to add row `index` of `strings` (`encoded` holds the
    /// rows' encodings in `FSST_ONLY` mode). `None` if it does not fit, otherwise whether
    /// the string is new to the dictionary (`DictFSSTCompressResult`).
    fn compress_internal(
        &mut self,
        strings: &[Option<&[u8]>],
        index: usize,
        encoded: &mut Option<(usize, CompressedStrings)>,
    ) -> Result<Option<bool>> {
        let state = self.append_state;
        let recalculate =
            state != AppendState::EncodedAllUnique && self.tuple_count.is_multiple_of(GROUP_SIZE);
        let string = strings[index];
        let lookup = if state == AppendState::EncodedAllUnique || string.is_none() {
            Some(0)
        } else {
            string.and_then(|bytes| self.map.lookup(bytes)).map(|i| i + 1)
        };
        match state {
            AppendState::Regular | AppendState::NotEncoded => {
                let addition = match (lookup, string) {
                    (Some(lookup), _) => Addition::Lookup(lookup),
                    (None, Some(bytes)) => Addition::New(bytes),
                    (None, None) => Addition::Lookup(0),
                };
                let new_string = matches!(addition, Addition::New(_));
                Ok(self.add(state, &addition, recalculate).then_some(new_string))
            }
            AppendState::Encoded => {
                let addition = match (lookup, string) {
                    (Some(lookup), _) => Addition::Lookup(lookup),
                    (None, Some(bytes)) => Addition::New(bytes),
                    (None, None) => Addition::Lookup(0),
                };
                let new_string = matches!(addition, Addition::New(_));
                if self.add(state, &addition, recalculate) {
                    return Ok(Some(new_string));
                }
                if self.encoding_lengths.is_empty() {
                    return Ok(None);
                }
                self.flush_encoding_buffer()?;
                Ok(self.add(state, &addition, recalculate).then_some(new_string))
            }
            AppendState::EncodedAllUnique => {
                if encoded.is_none() {
                    let encoder = self
                        .encoder
                        .as_ref()
                        .ok_or_else(|| Error::internal("DICT_FSST encoding without an encoder"))?;
                    let inputs: Vec<&[u8]> = strings[index..].iter().map(|s| s.unwrap_or_default()).collect();
                    *encoded = Some((index, encoder.compress(&inputs)));
                }
                let Some((offset, values)) = encoded.as_ref() else {
                    return Err(Error::internal("DICT_FSST encoded input missing"));
                };
                let value = values
                    .get(index - offset)
                    .ok_or_else(|| Error::internal("DICT_FSST encoded input out of range"))?;
                Ok(self.add_to_dictionary(state, value, recalculate).then_some(true))
            }
        }
    }
}

impl Compressor for DictFsstCompressor {
    /// `DictFSSTCompressionState::Compress`.
    fn compress(&mut self, sink: &mut SegmentSink<'_>, input: &Vector, count: usize) -> Result<()> {
        let strings: Vec<Option<&[u8]>> = unified_strings(input, count).collect();
        let mut encoded = None;
        for index in 0..count {
            let mut new_string = self.compress_internal(&strings, index, &mut encoded)?;
            if new_string.is_none() && self.append_state == AppendState::Regular {
                self.append_state = self.try_encode();
                new_string = self.compress_internal(&strings, index, &mut encoded)?;
            }
            if new_string.is_none() {
                self.flush(sink, false)?;
                encoded = None;
                new_string = self.compress_internal(&strings, index, &mut encoded)?;
                if new_string.is_none() {
                    return Err(Error::new(
                        ErrorKind::Fatal,
                        "Compressing directly after Flush doesn't fit - expected to throw earlier!",
                    ));
                }
            }
            // A string found in the dictionary only adds to the total length again.
            match strings[index] {
                Some(bytes) if new_string == Some(false) => self.stats.update_repeated(bytes)?,
                Some(bytes) => self.stats.update(bytes)?,
                None => self.stats.set_has_null(),
            }
            self.tuple_count += 1;
        }
        Ok(())
    }

    fn finalize(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        self.flush(sink, true)
    }
}

/// `DictFSSTCompressionFun::GetFunction(type).init_analyze`: from storage version 5.
pub(crate) fn init_analyze(ty: &LogicalType, info: &CompressionInfo) -> Option<Box<dyn Analyzer>> {
    if info.storage_version < StorageVersion::V1_3_0 {
        return None;
    }
    Some(Box::new(DictFsstAnalyzer {
        ty: ty.clone(),
        info: *info,
        contains_nulls: false,
        string_size_limit: string_size_limit(info.block_size, false),
        fsst_string_size_limit: string_size_limit(info.block_size, true),
        disable_fsst: false,
        total_string_length: 0,
        total_count: 0,
    }))
}

/// `DictFSSTGetSegmentInfo`: the segment's mode with its row count.
pub(crate) fn segment_info(segment: &ColumnSegment) -> Result<Vec<(String, String)>> {
    let data = segment.pin_persistent()?;
    let mode = match load::<u8>(data.bytes(), 8)? {
        0 => "DICTIONARY",
        1 => "DICT_FSST",
        2 => "FSST_ONLY",
        _ => "UNKNOWN",
    };
    Ok(vec![(mode.to_owned(), segment.count().to_string())])
}
