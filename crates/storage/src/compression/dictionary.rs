//! Dictionary compression of strings (DuckDB's `dictionary_compression.cpp` and
//! `compression/dictionary/*`; written by storage versions before `DICT_FSST`).
//!
//! Segment layout: a header (`dict_size`, `dict_end`, `index_buffer_offset`,
//! `index_buffer_count`, `bitpacking_width`, all `u32`), the bit-packed selection buffer
//! (row -> dictionary index, index 0 = NULL), the index buffer (`u32` cumulative dictionary
//! sizes per index) and the dictionary, whose strings grow backwards from `dict_end`.

use roastedduck_serde::StorageVersion;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_types::{DictionaryInfo, LogicalType, SelectionVector, StringT, Vector};

use super::bitpacking_primitives::{
    GROUP_SIZE, minimum_bit_width_unsigned, pack_buffer_u64, required_size, round_up_to_group,
    unpack_buffer_u32,
};
use super::primitive::{take_string_stats, unified_strings};
use super::segment_reader::SegmentReader;
use super::uncompressed::string_block_limit;
use super::{Analyzer, CompressionInfo, CompressionType, Compressor, SegmentScan};
use crate::checkpoint::column_checkpointer::{FinishedSegment, SegmentSink};
use crate::statistics::StringStatsWriter;
use crate::table::ColumnSegment;
use crate::table::column_segment::PersistentData;
use crate::table_filter::TableFilter;

/// The size of `dictionary_compression_header_t` (`DICTIONARY_HEADER_SIZE`).
pub(crate) const DICTIONARY_HEADER_SIZE: usize = 20;

/// The corruption messages of 2.0.1's `dictionary/decompression.cpp`.
mod dictionary_errors {
    use super::super::segment_reader::data_corruption;
    use roastedduck_common::Error;

    pub(super) fn index_out_of_range() -> Error {
        data_corruption(
            "Failed to scan dictionary string - dictionary index was out of range. Database file appears to be corrupted.",
        )
    }
    pub(super) fn offset_out_of_range() -> Error {
        data_corruption(
            "Failed to scan dictionary string - dictionary offset was out of range. Database file appears to be corrupted.",
        )
    }
    pub(super) fn dictionary_out_of_range() -> Error {
        data_corruption(
            "Failed to scan dictionary string - dictionary was out of range. Database file appears to be corrupted.",
        )
    }
    pub(super) fn invalid_width() -> Error {
        data_corruption(
            "Failed to scan dictionary string - bitpacking width was invalid. Database file appears to be corrupted.",
        )
    }
    pub(super) fn selection_out_of_range() -> Error {
        data_corruption(
            "Failed to scan dictionary string - selection buffer was out of range. Database file appears to be \
             corrupted.",
        )
    }
}

/// The scan state of a dictionary segment (DuckDB's `CompressedStringScanState` with its
/// validated `SegmentLayout`).
#[derive(Debug)]
pub(crate) struct DictionaryScanState {
    data: Arc<PersistentData>,
    /// `current_width`: the bit width of the selection buffer.
    width: u8,
    /// The selection buffer: `[selection_start, selection_start + selection_size)`.
    selection_start: usize,
    selection_size: usize,
    /// The dictionary strings: `[dictionary_start, dictionary_start + dictionary_size)`.
    dictionary_start: usize,
    dictionary_size: usize,
    /// The cumulative dictionary size of every index.
    index_buffer: Vec<u32>,
    /// Unpacked selection values (`sel_vec`).
    selection: Vec<u32>,
    /// Every dictionary string, decoded once per segment after the index buffer was
    /// validated (`InitializeDictionary`).
    strings: Option<Vec<StringT>>,
    /// The dictionary as a vector shared by the dictionary vectors scanned from the
    /// segment.
    dictionary: Option<(Arc<Vector>, Arc<DictionaryInfo>)>,
    /// The filter last evaluated on the dictionary (by address) and whether each entry
    /// passes it.
    verdicts: Option<(usize, Vec<bool>)>,
}

impl DictionaryScanState {
    /// `StringInitScan`: the layout, and the whole index buffer validated once
    /// (`InitializeDictionary`).
    pub(crate) fn new(segment: &ColumnSegment) -> Result<Self> {
        let state = Self::read_layout(segment)?;
        state.validate_index_buffer()?;
        Ok(state)
    }

    /// `CompressedStringScanState::ReadLayout`.
    fn read_layout(segment: &ColumnSegment) -> Result<Self> {
        let data = segment.pin_persistent()?;
        let bytes = data.bytes();
        let mut reader = SegmentReader::from_segment(bytes, segment, "dictionary segment")?;
        let dict_size = reader.read::<u32>()? as usize;
        let dict_end = reader.read::<u32>()? as usize;
        let index_buffer_offset = reader.read::<u32>()? as usize;
        let index_buffer_count = reader.read::<u32>()? as usize;
        let bitpacking_width = reader.read::<u32>()?;
        // Index zero represents NULL, so even an all-NULL segment needs one offset.
        if index_buffer_count == 0 {
            return Err(dictionary_errors::dictionary_out_of_range());
        }
        let expected_width = bit_width(index_buffer_count - 1);
        if bitpacking_width != u32::from(expected_width) {
            return Err(dictionary_errors::invalid_width());
        }
        if index_buffer_offset < reader.position() {
            return Err(dictionary_errors::selection_out_of_range());
        }
        let selection_start = reader.position();
        let selection = reader.read_sub_reader(index_buffer_offset - selection_start, "dictionary selections")?;
        let row_count = segment.count() as usize;
        let group_count = row_count.div_ceil(GROUP_SIZE);
        let group_bytes = GROUP_SIZE * usize::from(expected_width) / 8;
        if group_bytes == 0 {
            if selection.size() != 0 {
                return Err(dictionary_errors::selection_out_of_range());
            }
        } else if !selection.size().is_multiple_of(group_bytes) || selection.size() / group_bytes != group_count {
            return Err(dictionary_errors::selection_out_of_range());
        }
        let index_bytes = reader.get_array::<u32>(index_buffer_offset, index_buffer_count)?;
        let index_buffer_end = index_buffer_offset + 4 * index_buffer_count;
        if dict_size > dict_end || dict_end - dict_size < index_buffer_end {
            return Err(dictionary_errors::dictionary_out_of_range());
        }
        reader.sub_reader(dict_end - dict_size, dict_size, "dictionary strings")?;
        let index_buffer = index_bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|raw| u32::from_le_bytes(*raw))
            .collect();
        let selection_size = selection.size();
        Ok(Self {
            data: Arc::new(data),
            width: expected_width,
            selection_start,
            selection_size,
            dictionary_start: dict_end - dict_size,
            dictionary_size: dict_size,
            index_buffer,
            selection: Vec::new(),
            strings: None,
            dictionary: None,
            verdicts: None,
        })
    }

    /// `ValidateIndexBuffer`: offsets increase and stay within the dictionary.
    fn validate_index_buffer(&self) -> Result<()> {
        let decreasing = self.index_buffer.windows(2).any(|pair| pair[1] < pair[0]);
        let last = self.index_buffer.last().copied().unwrap_or_default() as usize;
        if decreasing || last > self.dictionary_size {
            return Err(dictionary_errors::offset_out_of_range());
        }
        Ok(())
    }

    /// `FetchStringFromDict(index_buffer[index], GetStringLength(index))` of a validated
    /// entry.
    fn string(&self, index: usize) -> StringT {
        let dict_offset = self.index_buffer[index] as usize;
        if dict_offset == 0 {
            return StringT::default();
        }
        let length = if index == 0 {
            0
        } else {
            dict_offset - self.index_buffer[index - 1] as usize
        };
        let start = self.dictionary_start + self.dictionary_size - dict_offset;
        let bytes = &self.data.bytes()[start..start + length];
        // SAFETY: the bytes belong to the pinned segment data, which every result vector
        // holding these strings keeps alive.
        unsafe { StringT::from_raw(bytes) }
    }

    /// The `string_t` of every dictionary entry (the index buffer is validated).
    fn decode_dictionary(&mut self) -> &[StringT] {
        if self.strings.is_none() {
            let strings = (0..self.index_buffer.len()).map(|index| self.string(index)).collect();
            self.strings = Some(strings);
        }
        self.strings.as_deref().unwrap_or_default()
    }

    /// Builds the shared dictionary vector, once (`InitializeDictionary`).
    fn build_dictionary(&mut self, segment: &ColumnSegment) -> (Arc<Vector>, Arc<DictionaryInfo>) {
        if let Some((vector, info)) = &self.dictionary {
            return (Arc::clone(vector), Arc::clone(info));
        }
        let strings = self.decode_dictionary().to_vec();
        let mut vector = Vector::flat(segment.logical_type().clone(), strings.len().max(1));
        vector.values_mut::<StringT>()[..strings.len()].copy_from_slice(&strings);
        let keep_alive: Arc<dyn std::any::Any + Send + Sync> = Arc::clone(&self.data) as _;
        vector.add_keep_alive(keep_alive);
        let built = (Arc::new(vector), Arc::new(DictionaryInfo::new(strings.len())));
        self.dictionary = Some((Arc::clone(&built.0), Arc::clone(&built.1)));
        built
    }

    /// Unpacks the dictionary indexes of rows `start..start + count` into
    /// `self.selection[start % GROUP_SIZE..]` (`GetSelectionBytes`); returns that offset.
    fn unpack_selection(&mut self, start: usize, count: usize) -> Result<usize> {
        let start_offset = start % GROUP_SIZE;
        let decompress_count = round_up_to_group(count + start_offset);
        self.selection.clear();
        self.selection.resize(decompress_count, 0);
        let group_bytes = GROUP_SIZE * usize::from(self.width) / 8;
        let source_offset = (start / GROUP_SIZE) * group_bytes;
        let source_size = required_size(decompress_count, self.width);
        let bytes = self.data.bytes();
        let selection = SegmentReader::new(
            &bytes[self.selection_start..self.selection_start + self.selection_size],
            "dictionary selections",
        );
        let src = selection.get_bytes(source_offset, source_size)?;
        unpack_buffer_u32(src, decompress_count, self.width, &mut self.selection);
        Ok(start_offset)
    }

    /// `ScanToFlatVector<NEEDS_STRING_OFFSET_CHECK>`: without the check the index buffer
    /// was validated by the scan's initialization.
    fn scan_to_flat(
        &mut self,
        start: usize,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
        check_offsets: bool,
    ) -> Result<()> {
        let start_offset = self.unpack_selection(start, count)?;
        let mut has_error = false;
        let mut strings = Vec::with_capacity(count);
        for &index in &self.selection[start_offset..start_offset + count] {
            let mut index = index as usize;
            let mut error = index >= self.index_buffer.len();
            if error {
                index = 0;
            }
            if check_offsets {
                let offset = self.index_buffer[index] as usize;
                error |= offset > self.dictionary_size;
                if index > 0 {
                    error |= self.index_buffer[index] < self.index_buffer[index - 1];
                }
                if error {
                    index = 0;
                }
            }
            has_error |= error;
            strings.push(if error { StringT::default() } else { self.string(index) });
        }
        if has_error {
            return Err(dictionary_errors::index_out_of_range());
        }
        result
            .values_mut::<StringT>()
            .get_mut(result_offset..result_offset + count)
            .ok_or_else(|| Error::internal("scan target vector too small"))?
            .copy_from_slice(&strings);
        let keep_alive: Arc<dyn std::any::Any + Send + Sync> = Arc::clone(&self.data) as _;
        result.add_keep_alive(keep_alive);
        Ok(())
    }
}

/// `DictionaryCompressionStorage::StringFetchRow`: the layout without the whole-buffer
/// validation, and the row's entry checked on its own.
pub(crate) fn fetch_row(segment: &ColumnSegment, row: usize, result: &mut Vector, result_index: usize) -> Result<()> {
    let mut state = DictionaryScanState::read_layout(segment)?;
    state.scan_to_flat(row, 1, result, result_index, true)
}

impl SegmentScan for DictionaryScanState {
    /// `ScanToDictionaryVector`: the dictionary is built into a vector once per segment.
    fn scan_dictionary(
        &mut self,
        segment: &ColumnSegment,
        start: usize,
        count: usize,
    ) -> Result<Option<Vector>> {
        let (dictionary, info) = self.build_dictionary(segment);
        let size = self.index_buffer.len();
        let start_offset = self.unpack_selection(start, count)?;
        let codes = &self.selection[start_offset..start_offset + count];
        // `ValidateDictionaryIndices`.
        if codes.iter().any(|&code| code as usize >= size) {
            return Err(dictionary_errors::index_out_of_range());
        }
        Ok(Some(Vector::storage_dictionary(
            dictionary,
            SelectionVector::new(codes.to_vec()),
            info,
        )))
    }

    /// Evaluates `filter` once per dictionary entry, then keeps the rows whose entry
    /// passes: comparisons and IN lists cost one lookup per row instead of a string
    /// comparison.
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
        let (dictionary, _) = self.build_dictionary(segment);
        let size = self.index_buffer.len();
        let key = std::ptr::from_ref(filter) as usize;
        if self.verdicts.as_ref().is_none_or(|(cached, _)| *cached != key) {
            let mut passing: Vec<u32> = (0..size as u32).collect();
            filter.select(&dictionary, size, &mut passing)?;
            let mut verdicts = vec![false; size];
            for &entry in &passing {
                verdicts[entry as usize] = true;
            }
            self.verdicts = Some((key, verdicts));
        }
        let start_offset = self.unpack_selection(start, count)?;
        let codes = &self.selection[start_offset..start_offset + count];
        if codes.iter().any(|&code| code as usize >= size) {
            return Err(dictionary_errors::index_out_of_range());
        }
        let verdicts = self.verdicts.as_ref().map_or(&[][..], |(_, verdicts)| verdicts);
        // Branch-free: every row is written, and kept if its entry passes.
        let mut kept = 0;
        if all_rows {
            sel.clear();
            sel.reserve(count);
            let slots = sel.spare_capacity_mut();
            for (row, &code) in codes.iter().enumerate() {
                slots[kept].write(row as u32);
                kept += usize::from(verdicts[code as usize]);
            }
            // SAFETY: the first `kept` slots were written above.
            unsafe { sel.set_len(kept) };
        } else {
            for index in 0..sel.len() {
                let row = sel[index];
                sel[kept] = row;
                kept += usize::from(verdicts[codes[row as usize] as usize]);
            }
        }
        sel.truncate(kept);
        if needs_values {
            let strings = self.strings.as_deref().unwrap_or_default();
            let target = result
                .values_mut::<StringT>()
                .get_mut(..count)
                .ok_or_else(|| Error::internal("scan target vector too small"))?;
            for &row in sel.iter() {
                let code = codes[row as usize] as usize;
                target[row as usize] = strings[code];
            }
            let keep_alive: Arc<dyn std::any::Any + Send + Sync> = Arc::clone(&self.data) as _;
            result.add_keep_alive(keep_alive);
        }
        Ok(true)
    }

    /// `ScanToFlatVector`.
    fn scan(
        &mut self,
        _segment: &ColumnSegment,
        start: usize,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        self.scan_to_flat(start, count, result, result_offset, false)
    }
}

/// `DictionaryCompression::MINIMUM_COMPRESSION_RATIO`.
const MINIMUM_COMPRESSION_RATIO: f32 = 1.2;

/// `DictionaryCompression::RequiredSpace`.
fn required_space(count: usize, index_count: usize, dict_size: usize, width: u8) -> usize {
    DICTIONARY_HEADER_SIZE + dict_size + required_size(count, width) + index_count * 4
}

/// `MinimumBitWidth(idx_t)`.
fn bit_width(value: usize) -> u8 {
    minimum_bit_width_unsigned(value as u128, 64)
}

/// The space accounting shared by the analysis and the compression
/// (`DictionaryCompressionState::UpdateState`): every row is checked to fit the segment
/// (as a NULL, a known string or a new one); a full segment is flushed first.
trait DictionaryState {
    fn block_size(&self) -> usize;
    fn lookup(&mut self, string: &[u8]) -> bool;
    fn calculate_space_requirements(&mut self, new_string: bool, size: usize) -> bool;
    fn flush(&mut self, sink: Option<&mut SegmentSink<'_>>) -> Result<()>;
    fn add_null(&mut self);
    fn add_new_string(&mut self, string: &[u8]) -> Result<()>;
    fn add_last_lookup(&mut self, string: &[u8]) -> Result<()>;

    /// `UpdateState`; `false` when a string is too big for dictionary compression.
    fn update_state(
        &mut self,
        mut sink: Option<&mut SegmentSink<'_>>,
        input: &Vector,
        count: usize,
    ) -> Result<bool> {
        let limit = string_block_limit(self.block_size());
        for string in unified_strings(input, count) {
            let (size, mut new_string) = match string {
                Some(bytes) => {
                    if bytes.len() >= limit {
                        return Ok(false);
                    }
                    (bytes.len(), !self.lookup(bytes))
                }
                None => (0, false),
            };
            if !self.calculate_space_requirements(new_string, size) {
                self.flush(sink.as_deref_mut())?;
                new_string = true;
                if !self.calculate_space_requirements(new_string, size) {
                    return Err(Error::internal(
                        "Dictionary compression could not write to new segment",
                    ));
                }
            }
            match string {
                None => self.add_null(),
                Some(bytes) if new_string => self.add_new_string(bytes)?,
                Some(bytes) => self.add_last_lookup(bytes)?,
            }
        }
        Ok(true)
    }
}

/// `DictionaryAnalyzeState`.
#[derive(Debug)]
struct DictionaryAnalyzer {
    ty: LogicalType,
    info: CompressionInfo,
    segment_count: usize,
    tuple_count: usize,
    unique_count: usize,
    max_unique_count: usize,
    dict_size: usize,
    set: HashSet<Vec<u8>>,
    current_width: u8,
    next_width: u8,
}

impl DictionaryState for DictionaryAnalyzer {
    fn block_size(&self) -> usize {
        self.info.block_size
    }

    fn lookup(&mut self, string: &[u8]) -> bool {
        self.set.contains(string)
    }

    fn calculate_space_requirements(&mut self, new_string: bool, size: usize) -> bool {
        if !new_string {
            return required_space(
                self.tuple_count + 1,
                self.unique_count,
                self.dict_size,
                self.current_width,
            ) <= self.info.block_size;
        }
        self.next_width = bit_width(self.unique_count + 2);
        required_space(
            self.tuple_count + 1,
            self.unique_count + 1,
            self.dict_size + size,
            self.next_width,
        ) <= self.info.block_size
    }

    fn flush(&mut self, _sink: Option<&mut SegmentSink<'_>>) -> Result<()> {
        self.segment_count += 1;
        self.tuple_count = 0;
        self.max_unique_count = self.max_unique_count.max(self.unique_count);
        self.unique_count = 0;
        self.dict_size = 0;
        self.set.clear();
        Ok(())
    }

    fn add_null(&mut self) {
        self.tuple_count += 1;
    }

    fn add_new_string(&mut self, string: &[u8]) -> Result<()> {
        self.tuple_count += 1;
        self.unique_count += 1;
        self.dict_size += string.len();
        self.set.insert(string.to_vec());
        self.current_width = self.next_width;
        Ok(())
    }

    fn add_last_lookup(&mut self, _string: &[u8]) -> Result<()> {
        self.tuple_count += 1;
        Ok(())
    }
}

impl Analyzer for DictionaryAnalyzer {
    fn analyze(&mut self, input: &Vector, count: usize) -> Result<bool> {
        self.update_state(None, input, count)
    }

    /// `StringFinalAnalyze`.
    fn final_analyze(&mut self) -> Result<Option<u64>> {
        if self.tuple_count != 0 {
            self.max_unique_count = self.max_unique_count.max(self.unique_count);
        }
        let width = bit_width(self.unique_count + 1);
        let required = required_space(self.tuple_count, self.unique_count, self.dict_size, width);
        let total = self.segment_count * self.info.block_size + required;
        Ok(Some((MINIMUM_COMPRESSION_RATIO * total as f32) as u64))
    }

    fn into_compressor(self: Box<Self>) -> Result<Box<dyn Compressor>> {
        let mut compressor = DictionaryCompressor {
            stats: StringStatsWriter::new(&self.ty),
            ty: self.ty,
            info: self.info,
            buffer: Vec::new(),
            count: 0,
            dict_size: 0,
            map: HashMap::new(),
            index_buffer: Vec::new(),
            selection_buffer: Vec::new(),
            current_width: 0,
            next_width: 0,
            latest_lookup: 0,
            finished: Vec::new(),
        };
        compressor.create_empty_segment();
        Ok(Box::new(compressor))
    }
}

/// `DictionaryCompressionCompressState`: new strings are written backwards from the end of
/// the block, the selection and index buffers are written when the segment is finished.
#[derive(Debug)]
struct DictionaryCompressor {
    ty: LogicalType,
    info: CompressionInfo,
    buffer: Vec<u8>,
    count: u64,
    stats: StringStatsWriter,
    dict_size: usize,
    /// String -> its index in the index buffer minus one.
    map: HashMap<Vec<u8>, u32>,
    index_buffer: Vec<u32>,
    selection_buffer: Vec<u64>,
    current_width: u8,
    next_width: u8,
    latest_lookup: u32,
    /// Segments finished while appending, to be handed to the sink.
    finished: Vec<FinishedSegment>,
}

impl DictionaryCompressor {
    /// `CreateEmptySegment`.
    fn create_empty_segment(&mut self) {
        self.buffer = vec![0; self.info.block_size];
        self.count = 0;
        self.stats.clear();
        self.dict_size = 0;
        self.map.clear();
        self.index_buffer.clear();
        self.index_buffer.push(0);
        self.selection_buffer.clear();
        self.current_width = 0;
        self.next_width = 0;
    }

    /// `Finalize`: writes the selection and index buffers and the header; compacts the
    /// dictionary next to them when the segment is not full enough.
    fn finalize_segment(&mut self) -> FinishedSegment {
        let block_size = self.info.block_size;
        let selection_size = required_size(self.count as usize, self.current_width);
        let index_size = self.index_buffer.len() * 4;
        let total = DICTIONARY_HEADER_SIZE + selection_size + index_size + self.dict_size;
        let index_offset = DICTIONARY_HEADER_SIZE + selection_size;
        pack_buffer_u64(
            &self.selection_buffer,
            self.current_width,
            &mut self.buffer[DICTIONARY_HEADER_SIZE..index_offset],
        );
        for (index, value) in self.index_buffer.iter().enumerate() {
            self.buffer[index_offset + index * 4..index_offset + index * 4 + 4]
                .copy_from_slice(&value.to_le_bytes());
        }
        self.buffer[8..12].copy_from_slice(&(index_offset as u32).to_le_bytes());
        self.buffer[12..16].copy_from_slice(&(self.index_buffer.len() as u32).to_le_bytes());
        self.buffer[16..20].copy_from_slice(&u32::from(self.current_width).to_le_bytes());
        let mut dict_end = block_size;
        let segment_size = if total >= self.info.compaction_flush_limit() {
            block_size
        } else {
            let new_offset = index_offset + index_size;
            self.buffer
                .copy_within(block_size - self.dict_size..block_size, new_offset);
            dict_end -= block_size - total;
            total
        };
        self.buffer[..4].copy_from_slice(&(self.dict_size as u32).to_le_bytes());
        self.buffer[4..8].copy_from_slice(&(dict_end as u32).to_le_bytes());
        let stats = take_string_stats(&mut self.stats, &self.ty);
        FinishedSegment {
            data: self.buffer[..segment_size].to_vec(),
            count: self.count,
            stats,
            compression: CompressionType::Dictionary,
            overflow_blocks: Vec::new(),
        }
    }
}

impl DictionaryState for DictionaryCompressor {
    fn block_size(&self) -> usize {
        self.info.block_size
    }

    fn lookup(&mut self, string: &[u8]) -> bool {
        match self.map.get(string) {
            Some(&index) => {
                self.latest_lookup = index + 1;
                true
            }
            None => false,
        }
    }

    fn calculate_space_requirements(&mut self, new_string: bool, size: usize) -> bool {
        let block_size = self.info.block_size;
        let count = self.count as usize;
        if !new_string {
            return required_space(
                count + 1,
                self.index_buffer.len(),
                self.dict_size,
                self.current_width,
            ) <= block_size;
        }
        self.next_width = bit_width(self.index_buffer.len());
        required_space(
            count + 1,
            self.index_buffer.len() + 1,
            self.dict_size + size,
            self.next_width,
        ) <= block_size
    }

    /// `Flush(false)`.
    fn flush(&mut self, _sink: Option<&mut SegmentSink<'_>>) -> Result<()> {
        let segment = self.finalize_segment();
        self.finished.push(segment);
        self.create_empty_segment();
        Ok(())
    }

    fn add_null(&mut self) {
        self.stats.set_has_null();
        self.selection_buffer.push(0);
        self.count += 1;
    }

    fn add_new_string(&mut self, string: &[u8]) -> Result<()> {
        self.stats.update(string)?;
        self.dict_size += string.len();
        let position = self.info.block_size - self.dict_size;
        self.buffer[position..position + string.len()].copy_from_slice(string);
        self.index_buffer.push(self.dict_size as u32);
        self.selection_buffer.push((self.index_buffer.len() - 1) as u64);
        self.map.insert(string.to_vec(), self.map.len() as u32);
        self.current_width = self.next_width;
        self.count += 1;
        Ok(())
    }

    /// The string is in the dictionary already: only the total length counts it again.
    fn add_last_lookup(&mut self, string: &[u8]) -> Result<()> {
        self.stats.update_repeated(string)?;
        self.selection_buffer.push(u64::from(self.latest_lookup));
        self.count += 1;
        Ok(())
    }
}

impl Compressor for DictionaryCompressor {
    fn compress(&mut self, sink: &mut SegmentSink<'_>, input: &Vector, count: usize) -> Result<()> {
        self.update_state(None, input, count)?;
        for segment in std::mem::take(&mut self.finished) {
            sink.flush(segment)?;
        }
        Ok(())
    }

    /// `Flush(true)`.
    fn finalize(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        let segment = self.finalize_segment();
        sink.flush(segment)
    }
}

/// `DictionaryCompressionFun::GetFunction(type).init_analyze`: only before `DICT_FSST`
/// (storage version 5).
pub(crate) fn init_analyze(ty: &LogicalType, info: &CompressionInfo) -> Option<Box<dyn Analyzer>> {
    if info.storage_version >= StorageVersion::V1_3_0 {
        return None;
    }
    Some(Box::new(DictionaryAnalyzer {
        ty: ty.clone(),
        info: *info,
        segment_count: 0,
        tuple_count: 0,
        unique_count: 0,
        max_unique_count: 0,
        dict_size: 0,
        set: HashSet::new(),
        current_width: 0,
        next_width: 0,
    }))
}
