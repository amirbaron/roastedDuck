//! Uncompressed segments (DuckDB's `FixedSizeUncompressed`, `ValidityUncompressed` and
//! `UncompressedStringStorage`). The byte layouts are DuckDB's on-disk layouts:
//!
//! - fixed-size values: `count` values back to back (LIST columns store the cumulative
//!   end offset of each list as a `u64`);
//! - validity: 64-bit little-endian words, bit set = valid, initialised to all valid;
//! - strings: a header `(dictionary size: u32, dictionary end: u32)`, then one `i32`
//!   per row with the cumulative dictionary size after the row (negative for a marker of
//!   a big string stored in an overflow block), and the string bytes growing backwards
//!   from the dictionary end.

use std::ptr::NonNull;
use std::sync::Arc;

use roastedduck_buffer::{MAXIMUM_BLOCK, MemoryTag};
use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{Interval, LogicalType, PhysicalType, Sel, StringT, ValidityMask, Vector};

use super::segment_reader::{SegmentReader, data_corruption};
use super::{Analyzer, CompressionInfo, CompressionType, Compressor};
use crate::checkpoint::column_checkpointer::{FinishedSegment, SegmentSink};
use crate::checkpoint::table_writer::segment_bytes;
use crate::data_table::TableIoManager;
use crate::statistics::{BaseStatistics, StringStatsWriter};
use crate::table::column_segment::SegmentType;
use crate::table::column_segment::{ColumnSegment, Layout, OverflowBlock, SegmentAppendState, SegmentBuffer};

/// Size of the string dictionary header (`DICTIONARY_HEADER_SIZE`).
pub(crate) const DICTIONARY_HEADER_SIZE: usize = 8;
/// Size of a big string marker: block id and offset (`BIG_STRING_MARKER_SIZE`).
pub(crate) const BIG_STRING_MARKER_SIZE: usize = 12;
/// Bytes of validity per standard vector (`ValidityMask::STANDARD_MASK_SIZE`).
pub(crate) const STANDARD_MASK_SIZE: usize = STANDARD_VECTOR_SIZE / 8;

/// Strings at least this long are stored in overflow blocks
/// (`StringUncompressed::GetStringBlockLimit`).
pub(crate) fn string_block_limit(block_size: usize) -> usize {
    (block_size / 4 / 8 * 8).min(4096)
}

/// Writes the initial contents of a fresh transient segment (`init_segment`).
pub(crate) fn init_segment(segment: &ColumnSegment) -> Result<()> {
    let buffer = segment.pin()?;
    match segment.layout() {
        Layout::Validity => {
            let fill = vec![0xFF; segment.segment_size()];
            // SAFETY: the segment is being constructed and is not shared yet.
            unsafe { buffer.write(0, &fill) }
        }
        Layout::Strings => {
            let end = u32::try_from(segment.segment_size())
                .map_err(|_| Error::internal("string segment larger than 4 GiB"))?;
            let mut header = [0u8; DICTIONARY_HEADER_SIZE];
            header[4..].copy_from_slice(&end.to_le_bytes());
            // SAFETY: the segment is being constructed and is not shared yet.
            unsafe { buffer.write(0, &header) }
        }
        Layout::Fixed(_) => Ok(()),
    }
}

/// `NullValue<T>()`: the bytes DuckDB writes for NULL rows of a fixed-size type.
fn null_bytes(physical: PhysicalType, width: usize) -> Vec<u8> {
    match physical {
        // BOOLEAN segments store `int8_t` (`FixedSizeGetFunction<int8_t>`).
        PhysicalType::Bool | PhysicalType::Int8 => i8::MIN.to_le_bytes().to_vec(),
        PhysicalType::Int16 => i16::MIN.to_le_bytes().to_vec(),
        PhysicalType::Int32 => i32::MIN.to_le_bytes().to_vec(),
        PhysicalType::Int64 => i64::MIN.to_le_bytes().to_vec(),
        // hugeint_t{lower: 0, upper: INT64_MIN}
        PhysicalType::Int128 => i128::MIN.to_le_bytes().to_vec(),
        PhysicalType::Float => f32::NAN.to_le_bytes().to_vec(),
        PhysicalType::Double => f64::NAN.to_le_bytes().to_vec(),
        PhysicalType::Interval => {
            let mut bytes = Vec::with_capacity(16);
            bytes.extend_from_slice(&i32::MIN.to_le_bytes());
            bytes.extend_from_slice(&i32::MIN.to_le_bytes());
            bytes.extend_from_slice(&i64::MIN.to_le_bytes());
            bytes
        }
        _ => vec![0; width],
    }
}

/// Appends rows `offset..offset + count` of `vector` to a transient segment and returns
/// how many fit.
pub(crate) fn append(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    stats: &mut BaseStatistics,
    vector: &Vector,
    offset: usize,
    count: usize,
) -> Result<usize> {
    match segment.layout() {
        Layout::Fixed(width) => append_fixed(segment, buffer, stats, vector, offset, count, width),
        Layout::Validity => append_validity(segment, buffer, stats, vector, offset, count),
        Layout::Strings => append_strings(segment, buffer, stats, vector, offset, count),
    }
}

fn append_fixed(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    stats: &mut BaseStatistics,
    vector: &Vector,
    offset: usize,
    count: usize,
    width: usize,
) -> Result<usize> {
    let base = segment.count() as usize;
    let max_tuples = segment.segment_size() / width;
    let copy_count = count.min(max_tuples.saturating_sub(base));
    if copy_count == 0 {
        return Ok(0);
    }
    let physical = vector.logical_type().physical_type();
    let source = vector.data_bytes();
    let sel = vector.sel();
    let validity = vector.validity();
    let is_list = segment.logical_type().physical_type() == PhysicalType::List;
    if !is_list && matches!(sel, Sel::Identity) && validity.is_all_valid() {
        // A flat vector without NULLs is copied as it is (`StandardFixedSizeAppend`).
        stats.set_has_no_null_fast();
        update_numeric_stats(stats, vector, offset, copy_count);
        // SAFETY: rows at and after the published count are not visible to readers yet.
        unsafe {
            buffer.write(
                base * width,
                &source[offset * width..(offset + copy_count) * width],
            )?;
        }
        segment.set_count((base + copy_count) as u64);
        return Ok(copy_count);
    }
    let mut target = vec![0u8; copy_count * width];
    let null_value = null_bytes(physical, width);
    let mut any_valid = false;
    let mut any_null = false;
    for (index, chunk) in target.chunks_exact_mut(width).enumerate() {
        let slot = sel.slot(offset + index);
        if is_list {
            // List offsets are appended from a UBIGINT vector by the list column.
            chunk.copy_from_slice(&source[slot * width..(slot + 1) * width]);
            continue;
        }
        if validity.is_valid(slot) {
            any_valid = true;
            chunk.copy_from_slice(&source[slot * width..(slot + 1) * width]);
        } else {
            any_null = true;
            chunk.copy_from_slice(&null_value);
        }
    }
    if !is_list {
        if any_valid {
            stats.set_has_no_null_fast();
        }
        if any_null {
            stats.set_has_null_fast();
        }
        update_numeric_stats(stats, vector, offset, copy_count);
    }
    // SAFETY: rows at and after the published count are not visible to readers yet.
    unsafe { buffer.write(base * width, &target)? };
    segment.set_count((base + copy_count) as u64);
    Ok(copy_count)
}

/// Widens the numeric statistics by the valid rows `offset..offset + count`.
fn update_numeric_stats(stats: &mut BaseStatistics, vector: &Vector, offset: usize, count: usize) {
    let Some(numeric) = stats.numeric_mut() else {
        return;
    };
    macro_rules! update {
        ($ty:ty) => {{
            let data = vector.unified::<$ty>();
            if matches!(data.sel, Sel::Identity) && data.validity.is_all_valid() {
                numeric.update_slice(&data.values[offset..offset + count]);
            } else {
                numeric.update((offset..offset + count).filter_map(|row| data.get(row)));
            }
        }};
    }
    match vector.logical_type().physical_type() {
        PhysicalType::Bool => update!(bool),
        PhysicalType::Int8 => update!(i8),
        PhysicalType::Int16 => update!(i16),
        PhysicalType::Int32 => update!(i32),
        PhysicalType::Int64 => update!(i64),
        PhysicalType::Int128 => update!(i128),
        PhysicalType::UInt8 => update!(u8),
        PhysicalType::UInt16 => update!(u16),
        PhysicalType::UInt32 => update!(u32),
        PhysicalType::UInt64 => update!(u64),
        PhysicalType::UInt128 => update!(u128),
        PhysicalType::Float => update!(f32),
        PhysicalType::Double => update!(f64),
        PhysicalType::Interval => update!(Interval),
        _ => {}
    }
}

fn append_validity(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    stats: &mut BaseStatistics,
    vector: &Vector,
    offset: usize,
    count: usize,
) -> Result<usize> {
    let base = segment.count() as usize;
    let max_tuples = segment.segment_size() / STANDARD_MASK_SIZE * STANDARD_VECTOR_SIZE;
    let append_count = count.min(max_tuples.saturating_sub(base));
    let validity = vector.validity();
    if validity.is_all_valid() {
        if append_count > 0 {
            stats.set_has_no_null_fast();
        }
        segment.set_count((base + append_count) as u64);
        return Ok(append_count);
    }
    let sel = vector.sel();
    // Rewrite the words covering the new rows; bits below `base` keep their values.
    let first_word = base / 64;
    let last_word = (base + append_count).div_ceil(64);
    // SAFETY: the words are only read by this writer: rows below `base` in the first
    // word are immutable and preserved by reading them back before the rewrite, and
    // readers never look at bits at or after the published count.
    let current = unsafe { buffer.bytes(first_word * 8, (last_word - first_word) * 8)? }.to_vec();
    let mut words: Vec<u64> = current
        .as_chunks::<8>()
        .0
        .iter()
        .map(|chunk| u64::from_le_bytes(*chunk))
        .collect();
    for index in 0..append_count {
        let row = base + index;
        if validity.is_valid(sel.slot(offset + index)) {
            stats.set_has_no_null_fast();
        } else {
            stats.set_has_null_fast();
            words[row / 64 - first_word] &= !(1u64 << (row % 64));
        }
    }
    let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    // SAFETY: see above; the first word's bits below `base` are written back unchanged.
    unsafe { buffer.write(first_word * 8, &bytes)? };
    segment.set_count((base + append_count) as u64);
    Ok(append_count)
}

fn append_strings(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    stats: &mut BaseStatistics,
    vector: &Vector,
    offset: usize,
    count: usize,
) -> Result<usize> {
    let base = segment.count() as usize;
    let segment_size = segment.segment_size();
    let block_limit = string_block_limit(segment.block_size());
    // The appended strings' statistics are merged in once, after the loop.
    let mut writer = StringStatsWriter::new(stats.logical_type());
    // SAFETY: the header and the offsets of published rows are only written by this
    // appender; the dictionary end does not change while appending.
    let (mut dictionary_size, dictionary_end) =
        unsafe { (buffer.read_u32(0)? as usize, buffer.read_u32(4)? as usize) };
    let data = vector.unified::<StringT>();
    let mut offsets = Vec::with_capacity(count);
    let mut previous = if base > 0 {
        // SAFETY: a published row's offset is immutable.
        let bytes = unsafe { buffer.bytes(DICTIONARY_HEADER_SIZE + (base - 1) * 4, 4)? };
        i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
    } else {
        0
    };
    let mut appended = 0;
    for index in 0..count {
        let used = DICTIONARY_HEADER_SIZE + (base + index) * 4 + dictionary_size;
        let mut remaining = segment_size.saturating_sub(used);
        if remaining < 4 {
            break;
        }
        remaining -= 4;
        let Some(value) = data.get(offset + index) else {
            writer.set_has_null();
            offsets.push(previous);
            appended += 1;
            continue;
        };
        let bytes = vector.string_value(&value);
        let big = bytes.len() >= block_limit;
        let required = if big { BIG_STRING_MARKER_SIZE } else { bytes.len() };
        if required > remaining {
            break;
        }
        writer.update(bytes)?;
        dictionary_size += required;
        let position = dictionary_end - dictionary_size;
        if big {
            let (block_id, block_offset) = write_overflow_string(segment, bytes)?;
            let mut marker = [0u8; BIG_STRING_MARKER_SIZE];
            marker[..8].copy_from_slice(&block_id.to_le_bytes());
            marker[8..].copy_from_slice(&block_offset.to_le_bytes());
            // SAFETY: the dictionary grows downwards into unpublished space.
            unsafe { buffer.write(position, &marker)? };
            previous = -(dictionary_size as i32);
        } else {
            // SAFETY: as above.
            unsafe { buffer.write(position, bytes)? };
            previous = dictionary_size as i32;
        }
        offsets.push(previous);
        appended += 1;
    }
    writer.merge_into(stats);
    let offset_bytes: Vec<u8> = offsets.iter().flat_map(|value| value.to_le_bytes()).collect();
    // SAFETY: offsets of unpublished rows and the dictionary size are only read by this
    // appender.
    unsafe {
        buffer.write(DICTIONARY_HEADER_SIZE + base * 4, &offset_bytes)?;
        buffer.write(0, &(dictionary_size as u32).to_le_bytes())?;
    }
    segment.set_count((base + appended) as u64);
    Ok(appended)
}

/// Stores a big string in an in-memory overflow block as `[length: u32][bytes]` and
/// returns its location (`WriteStringMemory`).
fn write_overflow_string(segment: &ColumnSegment, bytes: &[u8]) -> Result<(i64, i32)> {
    let total = bytes.len() + 4;
    let mut state = segment.string_state();
    let needs_block = state
        .memory_blocks
        .last()
        .is_none_or(|block| block.used + total >= block.size);
    if needs_block {
        let size = total.max(segment.block_size());
        let pin = segment
            .buffer_manager()
            .allocate(MemoryTag::OverflowStrings, size, false)?;
        state.memory_blocks.push(OverflowBlock {
            block: Arc::clone(pin.block()),
            size,
            used: 0,
        });
    }
    let Some(block) = state.memory_blocks.last_mut() else {
        return Err(Error::internal("overflow block missing"));
    };
    let pin = SegmentBuffer::new(segment.buffer_manager().pin(&block.block)?, 0);
    let mut record = Vec::with_capacity(total);
    record.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    record.extend_from_slice(bytes);
    // SAFETY: the region past `used` of an overflow block is unpublished.
    unsafe { pin.write(block.used, &record)? };
    let location = (block.block.block_id(), block.used as i32);
    block.used += total;
    Ok(location)
}

/// `ThrowInvalidOverflowStringBlock`, `ThrowOverflowStringOffsetOutOfBounds` and the
/// ownership check of `UncompressedStringSegmentState::GetHandle` / `FindOverflowBlock`.
fn invalid_overflow_block() -> Error {
    data_corruption("Corrupted uncompressed string segment: invalid overflow string block ID")
}

fn overflow_offset_out_of_bounds() -> Error {
    data_corruption("Corrupted uncompressed string segment: overflow string offset is outside its block")
}

fn overflow_block_not_owned() -> Error {
    data_corruption(
        "Corrupted uncompressed string segment: overflow string block is not owned by the segment",
    )
}

/// The big strings read for one vector.
#[derive(Default)]
struct OverflowStrings {
    /// The buffers the strings point into, which the vector keeps alive.
    pins: Vec<SegmentBuffer>,
    /// The on-disk block read last. It stays pinned, as the next string is mostly in it too and
    /// overflow blocks leave the memory once they are unpinned.
    block: Option<(i64, SegmentBuffer)>,
    /// How much of the last buffer in `pins` holds strings copied from on-disk blocks.
    copied: usize,
}

impl OverflowStrings {
    /// Reads the string at `block_id`/`offset`, which lives as long as `pins`.
    fn read(&mut self, segment: &ColumnSegment, block_id: i64, offset: i32) -> Result<StringT> {
        let (pin, start, length) = self.locate(segment, block_id, offset)?;
        // SAFETY: published overflow strings are immutable.
        let bytes = unsafe { pin.bytes(start, length)? };
        // SAFETY: the caller keeps `pins` alive in the vector it stores the string in.
        Ok(unsafe { StringT::from_raw(bytes) })
    }

    fn keep_alive_in(&self, result: &mut Vector) {
        for pin in &self.pins {
            pin.keep_alive_in(result);
        }
    }

    /// The buffer that holds the string at `block_id`/`offset`, and its range there
    /// (`UncompressedStringStorage::ReadOverflowString`). [`write_overflow_string`] or a
    /// checkpoint wrote it.
    fn locate(
        &mut self,
        segment: &ColumnSegment,
        block_id: i64,
        offset: i32,
    ) -> Result<(&SegmentBuffer, usize, usize)> {
        if block_id < 0 {
            return Err(invalid_overflow_block());
        }
        if offset < 0 {
            return Err(overflow_offset_out_of_bounds());
        }
        if block_id < MAXIMUM_BLOCK {
            return self.copy_from_disk(segment, block_id, offset);
        }
        let (handle, size) = {
            let state = segment.string_state();
            let block = state
                .memory_blocks
                .iter()
                .find(|block| block.block.block_id() == block_id)
                .ok_or_else(overflow_block_not_owned)?;
            (Arc::clone(&block.block), block.size)
        };
        let pin = SegmentBuffer::new(segment.buffer_manager().pin(&handle)?, 0);
        // `ReadStringWithLength` over the block.
        // SAFETY: published overflow strings are immutable; the reader only reads a length and
        // the string's bytes, which were written before the string was published.
        let length = {
            let header = unsafe { pin.bytes(0, size.min(pin.len()))? };
            let mut reader = SegmentReader::new(header, "in-memory overflow string block");
            reader.set_position(offset as usize)?;
            let length = reader.read::<u32>()? as usize;
            reader.check_forward_read(length)?;
            length
        };
        self.copied = pin.len(); // Nothing is copied into this block.
        Ok((self.pins.push_mut(pin), offset as usize + 4, length))
    }

    /// The on-disk overflow block `block_id`.
    fn pin_block(&mut self, segment: &ColumnSegment, block_id: i64) -> Result<SegmentBuffer> {
        if let Some((last, pin)) = &self.block
            && *last == block_id
        {
            return Ok(pin.clone());
        }
        let block = segment
            .overflow_block(block_id)
            .ok_or_else(overflow_block_not_owned)?;
        let pin = SegmentBuffer::new(segment.buffer_manager().pin(block)?, 0);
        self.block = Some((block_id, pin.clone()));
        Ok(pin)
    }

    /// Room for a string of `length` bytes that is copied: those after the first share buffers
    /// of a block, unless they are too long for that.
    fn reserve(&mut self, segment: &ColumnSegment, length: usize) -> Result<usize> {
        let fits = self
            .pins
            .last()
            .is_some_and(|buffer| buffer.len() - self.copied >= length);
        if !fits {
            let size = if self.pins.is_empty() || length > segment.block_size() / 4 {
                length.max(1)
            } else {
                segment.block_size()
            };
            let buffer = segment
                .buffer_manager()
                .allocate(MemoryTag::OverflowStrings, size, false)?;
            self.pins.push(SegmentBuffer::new(buffer, 0));
            self.copied = 0;
        }
        let start = self.copied;
        self.copied += length;
        Ok(start)
    }

    /// Copies a big string from on-disk overflow blocks (`ReadOverflowString` for persistent
    /// blocks): `[length: u32][bytes]`, continuing in the block whose id is stored in the
    /// last 8 bytes of a full block.
    fn copy_from_disk(
        &mut self,
        segment: &ColumnSegment,
        block_id: i64,
        offset: i32,
    ) -> Result<(&SegmentBuffer, usize, usize)> {
        let block_size = segment.block_size();
        let string_space = block_size - 8;
        let mut pin = self.pin_block(segment, block_id)?;
        // SAFETY: on-disk blocks are immutable.
        let block = unsafe { pin.bytes(0, block_size.min(pin.len()))? };
        let mut reader = SegmentReader::new(block, "overflow string block").sub_reader(
            0,
            string_space,
            "overflow string data",
        )?;
        reader.set_position(offset as usize)?;
        let length = reader.read::<u32>()? as usize;
        let mut position = reader.position();
        let start = self.reserve(segment, length)?;
        let mut written = 0;
        while written < length {
            let to_copy = (length - written).min(string_space - position);
            if let Some(target) = self.pins.last() {
                // SAFETY: on-disk blocks are immutable, and no string of the target buffer lies
                // in the range just reserved.
                unsafe { target.write(start + written, pin.bytes(position, to_copy)?)? };
            }
            written += to_copy;
            if written < length {
                // SAFETY: as above.
                let block = unsafe { pin.bytes(0, block_size.min(pin.len()))? };
                let next = SegmentReader::new(block, "overflow string block").get::<i64>(string_space)?;
                pin = self.pin_block(segment, next)?;
                position = 0;
            }
        }
        let target = self
            .pins
            .last()
            .ok_or_else(|| Error::internal("no buffer for an overflow string"))?;
        Ok((target, start, length))
    }
}

/// The bytes of a big string stored at `block_id`/`offset`, in memory or on disk.
pub(crate) fn read_overflow_string_bytes(
    segment: &ColumnSegment,
    block_id: i64,
    offset: i32,
) -> Result<Vec<u8>> {
    let mut strings = OverflowStrings::default();
    let (pin, start, length) = strings.locate(segment, block_id, offset)?;
    // SAFETY: published overflow strings are immutable.
    Ok(unsafe { pin.bytes(start, length)? }.to_vec())
}

/// The corruption messages of 2.0.1's `string_uncompressed.cpp`.
mod string_errors {
    use super::data_corruption;
    use roastedduck_common::Error;

    pub(super) fn invalid_dictionary() -> Error {
        data_corruption("Corrupted uncompressed string segment: dictionary is outside the segment")
    }
    pub(super) fn offset_table_out_of_bounds() -> Error {
        data_corruption("Corrupted uncompressed string segment: offset table overlaps the dictionary")
    }
    pub(super) fn offset_minimum_value() -> Error {
        data_corruption("Corrupted uncompressed string segment: dictionary offset is INT32_MIN")
    }
    pub(super) fn offset_out_of_bounds(offset: u32, dictionary_size: u32) -> Error {
        data_corruption(format!(
            "Corrupted uncompressed string segment: dictionary offset {offset} exceeds dictionary size {dictionary_size}"
        ))
    }
    pub(super) fn decreasing_offset(offset: u32, previous: u32) -> Error {
        data_corruption(format!(
            "Corrupted uncompressed string segment: dictionary offset {offset} is smaller than preceding offset {previous}"
        ))
    }
    pub(super) fn invalid_entry_marker() -> Error {
        data_corruption(
            "Corrupted uncompressed string segment: negative dictionary offset does not describe an overflow marker",
        )
    }
}

/// The validated layout of a persistent uncompressed string segment (2.0.1's
/// `StringSegmentLayout`): the dictionary bytes and the offset table.
struct StringSegmentLayout<'a> {
    /// Dictionary bytes `[DICTIONARY_HEADER_SIZE + count * 4, dictionary end)`.
    dictionary: &'a [u8],
    /// The `i32` offsets of the segment's rows.
    offsets: &'a [u8],
}

impl<'a> StringSegmentLayout<'a> {
    /// `StringSegmentLayout::Read`.
    fn read(bytes: &'a [u8], segment: &ColumnSegment) -> Result<Self> {
        let reader = SegmentReader::from_segment(bytes, segment, "uncompressed string segment")?;
        let dictionary_end = reader.get::<u32>(4)? as usize;
        if dictionary_end > reader.size() {
            return Err(string_errors::invalid_dictionary());
        }
        let offset_count = segment.count() as usize;
        if dictionary_end < DICTIONARY_HEADER_SIZE
            || offset_count > (dictionary_end - DICTIONARY_HEADER_SIZE) / 4
        {
            return Err(string_errors::offset_table_out_of_bounds());
        }
        let dictionary_start = DICTIONARY_HEADER_SIZE + offset_count * 4;
        let dictionary = reader.get_bytes(dictionary_start, dictionary_end - dictionary_start)?;
        let offsets = reader.get_array::<i32>(DICTIONARY_HEADER_SIZE, offset_count)?;
        Ok(Self { dictionary, offsets })
    }

    fn offset(&self, row: usize) -> i32 {
        i32::from_le_bytes(self.offsets[row * 4..row * 4 + 4].try_into().unwrap_or_default())
    }

    fn dictionary_size(&self) -> u32 {
        self.dictionary.len() as u32
    }

    /// `ValidateAndGetDictionaryOffset`.
    fn validate_offset(encoded: i32, dictionary_size: u32) -> Result<u32> {
        if encoded == i32::MIN {
            return Err(string_errors::offset_minimum_value());
        }
        let offset = encoded.unsigned_abs();
        if offset > dictionary_size {
            return Err(string_errors::offset_out_of_bounds(offset, dictionary_size));
        }
        Ok(offset)
    }

    /// `ValidateDictionaryEntry`.
    fn validate_entry(current: i32, previous: i32, dictionary_size: u32) -> Result<()> {
        let previous_offset = Self::validate_offset(previous, dictionary_size)?;
        let current_offset = Self::validate_offset(current, dictionary_size)?;
        if current_offset < previous_offset {
            return Err(string_errors::decreasing_offset(current_offset, previous_offset));
        }
        let length = current_offset - previous_offset;
        if current < 0
            && ((length == 0 && current != previous)
                || (length > 0 && length as usize != BIG_STRING_MARKER_SIZE))
        {
            return Err(string_errors::invalid_entry_marker());
        }
        Ok(())
    }

    /// `ValidateRange`: validates rows `start..start + count`.
    fn validate_range(&self, start: usize, count: usize) -> Result<()> {
        let dictionary_size = self.dictionary_size();
        let mut previous = if start > 0 { self.offset(start - 1) } else { 0 };
        Self::validate_offset(previous, dictionary_size)?;
        for row in start..start + count {
            let current = self.offset(row);
            Self::validate_entry(current, previous, dictionary_size)?;
            previous = current;
        }
        Ok(())
    }

    /// `ValidatedStringRange::GetEntry` of row `row` (validated): the string's dictionary
    /// bytes and whether they are an overflow marker.
    fn entry(&self, row: usize) -> (&'a [u8], bool) {
        let current = self.offset(row);
        let previous = if row > 0 {
            self.offset(row - 1).unsigned_abs()
        } else {
            0
        };
        let offset = current.unsigned_abs() as usize;
        let length = offset - previous as usize;
        let start = self.dictionary.len() - offset;
        (&self.dictionary[start..start + length], current < 0 && length > 0)
    }
}

/// Scans `source`, fixed-size values of `segment` in the block `buffer` pins, into `result`
/// at `result_offset`.
///
/// Values that fill the vector are read in place (`FixedSizeScan`), others are copied
/// (`FixedSizeScanPartial`), as are those of a BOOLEAN segment (see [`copy_fixed`]).
fn scan_fixed(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    width: usize,
    source: &[u8],
    result: &mut Vector,
    result_offset: usize,
) -> Result<()> {
    let is_bool = segment.logical_type().physical_type() == PhysicalType::Bool;
    if result_offset == 0 && !is_bool && result.data_bytes().len() == source.len() {
        let values = NonNull::from(source).cast::<u8>();
        if values.addr().get().is_multiple_of(width) {
            // SAFETY: `source` holds a value for every slot, aligned to its width, and any
            // bytes are a value of a type other than BOOLEAN. The pin the vector shares
            // keeps the block, and rows below the published count do not change.
            unsafe { result.borrow_values(values, buffer.pin()) };
            return Ok(());
        }
    }
    copy_fixed(segment, source, result, result_offset * width)
}

/// Copies fixed-size values of `segment` into the data of `result` at byte `start`. A
/// BOOLEAN segment holds `int8_t` values whose NULL rows are `NullValue<int8_t>()` (0x80),
/// which a `bool` vector cannot hold: its bytes are read as `value != 0`.
fn copy_fixed(segment: &ColumnSegment, source: &[u8], result: &mut Vector, start: usize) -> Result<()> {
    let target = result
        .data_bytes_mut()
        .get_mut(start..start + source.len())
        .ok_or_else(|| Error::internal("scan target vector too small"))?;
    if segment.logical_type().physical_type() == PhysicalType::Bool {
        for (target, &byte) in target.iter_mut().zip(source) {
            *target = u8::from(byte != 0);
        }
    } else {
        target.copy_from_slice(source);
    }
    Ok(())
}

/// The bytes of a persistent segment (`CompressionSegmentReader::FromSegment`'s input).
fn persistent_bytes(buffer: &SegmentBuffer) -> Result<&[u8]> {
    // SAFETY: persistent segments are immutable; the pin of `buffer` keeps them alive.
    unsafe { buffer.bytes(0, buffer.len()) }
}

/// Scans rows `start..start + count` into `result` at `result_offset`.
pub(crate) fn scan(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    start: usize,
    count: usize,
    result: &mut Vector,
    result_offset: usize,
) -> Result<()> {
    if count == 0 {
        return Ok(());
    }
    let persistent = segment.segment_type() == SegmentType::Persistent;
    match segment.layout() {
        Layout::Fixed(width) if persistent => {
            // `FixedSizeScanPartial`: `GetArraySlice<T>(0, start, scan_count)`.
            let reader =
                SegmentReader::from_segment(persistent_bytes(buffer)?, segment, "fixed-size segment")?;
            let source = reader.get_array_slice_sized(0, start, count, width)?;
            scan_fixed(segment, buffer, width, source, result, result_offset)
        }
        Layout::Validity if persistent => {
            // `ValidityScanData`: the words covering the rows.
            let reader = SegmentReader::from_segment(persistent_bytes(buffer)?, segment, "validity segment")?;
            let entry_start = start / 64;
            let entry_end = (start + count - 1) / 64;
            reader.get_array_slice::<u64>(0, entry_start, entry_end - entry_start + 1)?;
            scan_validity(buffer, start, count, result, result_offset)
        }
        Layout::Fixed(width) => {
            // SAFETY: rows below the published count are immutable.
            let source = unsafe { buffer.bytes(start * width, count * width)? };
            scan_fixed(segment, buffer, width, source, result, result_offset)
        }
        Layout::Validity => scan_validity(buffer, start, count, result, result_offset),
        Layout::Strings => scan_strings(segment, buffer, start, count, result, result_offset),
    }
}

/// Copies `count` validity bits starting at bit `start` of the segment into the mask of
/// `result` starting at `result_offset` (`ValidityUncompressed::UnalignedScan`).
fn scan_validity(
    buffer: &SegmentBuffer,
    start: usize,
    count: usize,
    result: &mut Vector,
    result_offset: usize,
) -> Result<()> {
    let first_word = start / 64;
    let last_word = (start + count).div_ceil(64);
    // SAFETY: words covering published rows; bits beyond the count are ignored below.
    let bytes = unsafe { buffer.bytes(first_word * 8, (last_word - first_word) * 8)? };
    let source = bytes.as_chunks::<8>().0;
    let word = |index: usize| {
        source
            .get(index)
            .map_or(u64::MAX, |chunk| u64::from_le_bytes(*chunk))
    };
    // The validity bits of rows `row..row + 64` (fewer at the end: the rest read as valid).
    let bits_at = |row: usize| {
        let bit = start - first_word * 64 + row;
        let shift = bit % 64;
        let low = word(bit / 64) >> shift;
        let bits = if shift == 0 {
            low
        } else {
            low | (word(bit / 64 + 1) << (64 - shift))
        };
        let len = (count - row).min(64);
        if len == 64 { bits } else { bits | (u64::MAX << len) }
    };
    if (0..count).step_by(64).all(|row| bits_at(row) == u64::MAX) {
        return Ok(());
    }
    let capacity = result.capacity().max(result_offset + count);
    let mut words = match result.validity().words() {
        Some(words) => words.to_vec(),
        None => Vec::new(),
    };
    words.resize(capacity.div_ceil(64), u64::MAX);
    // Clear the invalid rows, 64 at a time, at their (possibly unaligned) target bits.
    for row in (0..count).step_by(64) {
        let invalid = !bits_at(row);
        if invalid == 0 {
            continue;
        }
        let target = result_offset + row;
        let (index, shift) = (target / 64, target % 64);
        words[index] &= !(invalid << shift);
        if shift > 0 && invalid >> (64 - shift) != 0 {
            words[index + 1] &= !(invalid >> (64 - shift));
        }
    }
    result.set_validity(ValidityMask::from_words(words));
    Ok(())
}

fn scan_strings(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    start: usize,
    count: usize,
    result: &mut Vector,
    result_offset: usize,
) -> Result<()> {
    if segment.segment_type() == SegmentType::Persistent {
        return scan_persistent_strings(segment, buffer, start, count, result, result_offset);
    }
    // SAFETY: the dictionary end never changes after a segment is published.
    let dictionary_end = unsafe { buffer.read_u32(4)? } as usize;
    let first = start.saturating_sub(1);
    let offset_count = start + count - first;
    // SAFETY: offsets of published rows are immutable.
    let offset_bytes = unsafe { buffer.bytes(DICTIONARY_HEADER_SIZE + first * 4, offset_count * 4)? };
    let mut offsets = offset_bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| i32::from_le_bytes(*chunk));
    let mut previous = if start > 0 { offsets.next().unwrap_or(0) } else { 0 };
    let mut overflow = OverflowStrings::default();
    let strings = result
        .values_mut::<StringT>()
        .get_mut(result_offset..result_offset + count)
        .ok_or_else(|| Error::internal("scan target vector too small"))?;
    // The strings of these rows lie one before the other.
    let last = offsets.clone().next_back().unwrap_or(previous).unsigned_abs();
    let data_length = (last - previous.unsigned_abs()) as usize;
    // SAFETY: dictionary bytes of published rows are immutable; the pin of `buffer` is kept
    // alive in the result vector below.
    let data = unsafe { buffer.bytes(dictionary_end - last as usize, data_length)? };
    for (string, current) in strings.iter_mut().zip(offsets) {
        let length = (current.unsigned_abs() - previous.unsigned_abs()) as usize;
        previous = current;
        if current >= 0 {
            let position = (last - current.unsigned_abs()) as usize;
            // SAFETY: the bytes live in the pinned block kept alive by `result`.
            *string = unsafe { StringT::from_raw(&data[position..position + length]) };
        } else if length == 0 {
            *string = StringT::default();
        } else {
            let position = dictionary_end - current.unsigned_abs() as usize;
            // SAFETY: published markers are immutable.
            let marker = unsafe { buffer.bytes(position, BIG_STRING_MARKER_SIZE)? };
            let block_id = i64::from_le_bytes(marker[..8].try_into().unwrap_or_default());
            let block_offset = i32::from_le_bytes(marker[8..].try_into().unwrap_or_default());
            *string = overflow.read(segment, block_id, block_offset)?;
        }
    }
    buffer.keep_alive_in(result);
    overflow.keep_alive_in(result);
    Ok(())
}

/// Materialize only the selected strings at their original vector
/// positions. The caller applies the validity mask before slicing.
pub(crate) fn select_strings(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    start: usize,
    result: &mut Vector,
    result_offset: usize,
    selected: &[u32],
) -> Result<()> {
    if selected.is_empty() {
        return Ok(());
    }
    if segment.segment_type() != SegmentType::Persistent {
        for run in selected.chunk_by(|a, b| *b == *a + 1) {
            let offset = run[0] as usize;
            scan_strings(
                segment,
                buffer,
                start + (offset - result_offset),
                run.len(),
                result,
                offset,
            )?;
        }
        return Ok(());
    }
    let layout = StringSegmentLayout::read(persistent_bytes(buffer)?, segment)?;
    let mut overflow = OverflowStrings::default();
    let mut strings = Vec::with_capacity(selected.len());
    for &position in selected {
        let row = start + (position as usize - result_offset);
        layout.validate_range(row, 1)?;
        strings.push(persistent_string(segment, &layout, row, &mut overflow)?);
    }
    let values = result.values_mut::<StringT>();
    for (&position, string) in selected.iter().zip(strings) {
        values[position as usize] = string;
    }
    buffer.keep_alive_in(result);
    overflow.keep_alive_in(result);
    Ok(())
}

/// `StringScanPartial` of a persistent segment: the layout and the scanned range are
/// validated first (2.0.1's `StringSegmentLayout`).
fn scan_persistent_strings(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    start: usize,
    count: usize,
    result: &mut Vector,
    result_offset: usize,
) -> Result<()> {
    let layout = StringSegmentLayout::read(persistent_bytes(buffer)?, segment)?;
    layout.validate_range(start, count)?;
    let mut overflow = OverflowStrings::default();
    let mut strings = Vec::with_capacity(count);
    for row in start..start + count {
        strings.push(persistent_string(segment, &layout, row, &mut overflow)?);
    }
    let values = result.values_mut::<StringT>();
    values
        .get_mut(result_offset..result_offset + count)
        .ok_or_else(|| Error::internal("scan target vector too small"))?
        .copy_from_slice(&strings);
    buffer.keep_alive_in(result);
    overflow.keep_alive_in(result);
    Ok(())
}

/// `FetchStringFromEntry` of validated row `row`.
fn persistent_string(
    segment: &ColumnSegment,
    layout: &StringSegmentLayout<'_>,
    row: usize,
    overflow_strings: &mut OverflowStrings,
) -> Result<StringT> {
    let (bytes, overflow) = layout.entry(row);
    if !overflow {
        // SAFETY: the bytes live in the pinned block kept alive by the result.
        return Ok(unsafe { StringT::from_raw(bytes) });
    }
    let block_id = i64::from_le_bytes(bytes[..8].try_into().unwrap_or_default());
    let block_offset = i32::from_le_bytes(bytes[8..12].try_into().unwrap_or_default());
    overflow_strings.read(segment, block_id, block_offset)
}

/// `FetchRow` of an uncompressed segment: reads row `row` into `result[result_index]`.
/// Persistent segments are validated as 2.0.1's `FixedSizeFetchRow`, `ValidityFetchRow`
/// and `StringFetchRow` do.
pub(crate) fn fetch_row(
    segment: &ColumnSegment,
    buffer: &SegmentBuffer,
    row: usize,
    result: &mut Vector,
    result_index: usize,
) -> Result<()> {
    if segment.segment_type() != SegmentType::Persistent {
        return scan(segment, buffer, row, 1, result, result_index);
    }
    match segment.layout() {
        Layout::Fixed(width) => {
            let reader =
                SegmentReader::from_segment(persistent_bytes(buffer)?, segment, "fixed-size segment")?;
            let value = reader.get_array_element_sized(0, segment.count() as usize, row, width)?;
            copy_fixed(segment, value, result, result_index * width)
        }
        Layout::Validity => {
            let reader = SegmentReader::from_segment(persistent_bytes(buffer)?, segment, "validity segment")?;
            let entry = reader.get::<u64>(row / 64 * 8)?;
            if entry & (1 << (row % 64)) == 0 {
                result.set_null(result_index);
            }
            Ok(())
        }
        Layout::Strings => {
            let layout = StringSegmentLayout::read(persistent_bytes(buffer)?, segment)?;
            let current = layout.offset(row);
            let previous = if row > 0 { layout.offset(row - 1) } else { 0 };
            StringSegmentLayout::validate_entry(current, previous, layout.dictionary_size())?;
            let mut overflow = OverflowStrings::default();
            let string = persistent_string(segment, &layout, row, &mut overflow)?;
            result.values_mut::<StringT>()[result_index] = string;
            buffer.keep_alive_in(result);
            overflow.keep_alive_in(result);
            Ok(())
        }
    }
}

/// Truncates the segment's contents to `new_count` rows (`RevertAppend`).
pub(crate) fn revert_append(segment: &ColumnSegment, new_count: u64) -> Result<()> {
    let new_count = new_count as usize;
    let count = segment.count() as usize;
    if new_count >= count {
        return Ok(());
    }
    let buffer = segment.pin()?;
    match segment.layout() {
        Layout::Fixed(_) => Ok(()),
        Layout::Validity => {
            // Reset the bits of the removed rows to valid.
            let first_word = new_count / 64;
            let size = segment.segment_size();
            // SAFETY: the removed rows were never visible to readers (reverted appends are
            // uncommitted) and the append lock excludes other writers.
            let current = unsafe { buffer.bytes(first_word * 8, 8)? };
            let mut word = u64::from_le_bytes(current.try_into().unwrap_or([0xFF; 8]));
            word |= !((1u64 << (new_count % 64)) - 1);
            // SAFETY: as above.
            unsafe {
                buffer.write(first_word * 8, &word.to_le_bytes())?;
                let rest = size.saturating_sub((first_word + 1) * 8);
                buffer.write((first_word + 1) * 8, &vec![0xFF; rest])?;
            }
            Ok(())
        }
        Layout::Strings => {
            let dictionary_size = if new_count == 0 {
                0
            } else {
                // SAFETY: as above.
                let bytes = unsafe { buffer.bytes(DICTIONARY_HEADER_SIZE + (new_count - 1) * 4, 4)? };
                i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).unsigned_abs()
            };
            // SAFETY: as above.
            unsafe { buffer.write(0, &dictionary_size.to_le_bytes()) }
        }
    }
}

/// The analysis of uncompressed storage (`FixedSizeAnalyze`, `ValidityAnalyze` and
/// `UncompressedStringStorage::StringAnalyze`): its size is known exactly.
#[derive(Debug)]
struct UncompressedAnalyzer {
    ty: LogicalType,
    layout: Layout,
    info: CompressionInfo,
    io: Arc<TableIoManager>,
    count: u64,
    total_string_size: u64,
    overflow_strings: u64,
}

/// `UncompressedFun::GetFunction(type).init_analyze`.
pub(crate) fn init_analyze(
    ty: &LogicalType,
    info: &CompressionInfo,
    io: &Arc<TableIoManager>,
) -> Result<Box<dyn Analyzer>> {
    Ok(Box::new(UncompressedAnalyzer {
        ty: ty.clone(),
        layout: Layout::of(ty)?,
        info: *info,
        io: Arc::clone(io),
        count: 0,
        total_string_size: 0,
        overflow_strings: 0,
    }))
}

impl Analyzer for UncompressedAnalyzer {
    fn analyze(&mut self, input: &Vector, count: usize) -> Result<bool> {
        self.count += count as u64;
        if self.layout == Layout::Strings {
            let limit = string_block_limit(self.info.block_size);
            let data = input.unified::<StringT>();
            for row in 0..count {
                if let Some(value) = data.get(row) {
                    let size = value.len();
                    self.total_string_size += size as u64;
                    if size >= limit {
                        self.overflow_strings += 1;
                    }
                }
            }
        }
        Ok(true)
    }

    fn final_analyze(&mut self) -> Result<Option<u64>> {
        Ok(Some(match self.layout {
            Layout::Fixed(width) => width as u64 * self.count,
            Layout::Validity => self.count.div_ceil(8),
            Layout::Strings => {
                self.count * 4
                    + self.total_string_size
                    + self.overflow_strings * BIG_STRING_MARKER_SIZE as u64
            }
        }))
    }

    fn into_compressor(self: Box<Self>) -> Result<Box<dyn Compressor>> {
        Ok(Box::new(UncompressedCompressor {
            ty: self.ty,
            io: self.io,
            current: None,
        }))
    }
}

/// Uncompressed storage (`UncompressedCompressState`): values are appended to a transient
/// segment of a full block, which is flushed when full.
#[derive(Debug)]
struct UncompressedCompressor {
    ty: LogicalType,
    io: Arc<TableIoManager>,
    current: Option<(ColumnSegment, SegmentAppendState)>,
}

impl UncompressedCompressor {
    /// `CreateEmptySegment`.
    fn create_empty_segment(&self, block_size: usize) -> Result<(ColumnSegment, SegmentAppendState)> {
        let segment = ColumnSegment::create_transient(
            self.io.buffer_manager(),
            self.io.block_manager().as_ref(),
            self.ty.clone(),
            block_size,
        )?;
        let state = segment.init_append()?;
        Ok((segment, state))
    }

    /// `FlushSegment` of the current segment (`FinalizeAppend` + `FlushSegmentInternal`).
    fn flush_segment(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        let Some((segment, _)) = self.current.take() else {
            return Ok(());
        };
        let (data, overflow_blocks) = segment_bytes(&segment, sink.writer)?;
        let stats = segment.statistics().clone();
        sink.flush(FinishedSegment {
            data,
            count: segment.count(),
            stats,
            compression: CompressionType::Uncompressed,
            overflow_blocks,
        })
    }
}

impl Compressor for UncompressedCompressor {
    /// `UncompressedFunctions::Compress`.
    fn compress(&mut self, sink: &mut SegmentSink<'_>, input: &Vector, count: usize) -> Result<()> {
        let mut offset = 0;
        while offset < count {
            if self.current.is_none() {
                self.current = Some(self.create_empty_segment(sink.info.block_size)?);
            }
            let Some((segment, state)) = &mut self.current else {
                return Err(Error::internal("uncompressed segment missing"));
            };
            let mut append_stats = BaseStatistics::create_empty(segment.logical_type().clone());
            let appended = segment.append(state, input, offset, count - offset, &mut append_stats)?;
            offset += appended;
            if offset < count {
                self.flush_segment(sink)?;
            }
        }
        Ok(())
    }

    fn finalize(&mut self, sink: &mut SegmentSink<'_>) -> Result<()> {
        self.flush_segment(sink)
    }
}
