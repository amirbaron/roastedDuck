//! Chimp128 floating point compression (DuckDB's `compression/chimp/*`). DuckDB 1.5 no
//! longer writes Chimp segments, but reads them from old database files.
//!
//! Values are XOR-ed with a reference among the previous 128 values and the significant
//! bits are written to an MSB-first bit stream that runs through the whole segment. Per
//! group of [`CHIMP_SEQUENCE_SIZE`] values the metadata (growing downwards from the end of
//! the segment) holds the group's data offset, its leading-zero blocks (8 x 3 bits per 3
//! bytes), its 2-bit flags and its packed (index, leading zeros, significant bits) data.

use std::marker::PhantomData;

use roastedduck_common::{Error, Result};
use roastedduck_types::{PhysicalType, Vector};

use super::primitive::{Primitive, corrupt, write_values};
use super::segment_reader::SegmentReader;
use super::{CodecScan, SegmentScan, Sequential};
use crate::table::ColumnSegment;
use crate::table::column_segment::PersistentData;

/// Values per group (`ChimpPrimitives::CHIMP_SEQUENCE_SIZE`).
pub(crate) const CHIMP_SEQUENCE_SIZE: usize = 1024;
/// `ChimpConstants::BUFFER_SIZE`: the ring buffer of previous values.
const BUFFER_SIZE: usize = 128;
/// `ChimpConstants::Decompression::LEADING_REPRESENTATION`.
const LEADING_REPRESENTATION: [u8; 8] = [0, 8, 12, 16, 18, 20, 22, 24];

/// The flag of a value (`ChimpConstants::Flags`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flag {
    ValueIdentical,
    TrailingExceedsThreshold,
    LeadingZeroEquality,
    LeadingZeroLoad,
}

/// An MSB-first bit reader (DuckDB's `BitReader`).
#[derive(Debug, Default)]
pub(crate) struct BitReader {
    /// Offset of the stream in the segment.
    start: usize,
    /// Bits read so far.
    index: usize,
}

impl BitReader {
    /// `ReadValue(size)`: the next `size <= 64` bits as an integer.
    pub(crate) fn read(&mut self, bytes: &[u8], size: u32) -> Result<u64> {
        let mut value = 0u64;
        for _ in 0..size {
            let position = self.start + self.index / 8;
            let byte = *bytes
                .get(position)
                .ok_or_else(|| corrupt("Chimp bit stream out of range - corrupt database file"))?;
            let bit = (byte >> (7 - (self.index % 8))) & 1;
            value = (value << 1) | u64::from(bit);
            self.index += 1;
        }
        Ok(value)
    }
}

/// A float type stored by Chimp/Patas as its bits (`ChimpType` / `FloatingToExact`).
pub(crate) trait ChimpFloat: Primitive {
    const BITS: u32;
    fn from_bits_u64(bits: u64) -> Self;
}

impl ChimpFloat for f32 {
    const BITS: u32 = 32;
    fn from_bits_u64(bits: u64) -> Self {
        Self::from_bits(bits as u32)
    }
}

impl ChimpFloat for f64 {
    const BITS: u32 = 64;
    fn from_bits_u64(bits: u64) -> Self {
        Self::from_bits(bits)
    }
}

/// The corruption messages of 2.0.1's `chimp.cpp` (`ThrowChimp*`).
mod chimp_errors {
    use super::super::segment_reader::data_corruption;
    use roastedduck_common::Error;

    pub(super) fn metadata_before_header() -> Error {
        data_corruption("Corrupted Chimp segment: metadata ends before the segment header")
    }
    pub(super) fn leading_zero_block_count_out_of_bounds(block_count: u8) -> Error {
        data_corruption(format!(
            "Corrupted Chimp segment: leading-zero block count {block_count} exceeds 128"
        ))
    }
    pub(super) fn leading_zero_count_mismatch(stored: usize, required: usize) -> Error {
        data_corruption(format!(
            "Corrupted Chimp segment: leading-zero metadata contains {stored} values but {required} are required"
        ))
    }
    pub(super) fn packed_data_exceeds_type(leading_zero: u8, significant_bits: u32, bit_width: u32) -> Error {
        data_corruption(format!(
            "Corrupted Chimp segment: packed data uses {leading_zero} leading-zero and {significant_bits} \
             significant bits for a {bit_width}-bit value"
        ))
    }
    pub(super) fn leading_zero_state_missing() -> Error {
        data_corruption("Corrupted Chimp segment: leading-zero equality has no preceding leading-zero value")
    }
}

/// `ChimpPrimitives::HEADER_SIZE`.
const CHIMP_HEADER_SIZE: usize = 4;

/// The scan state of a Chimp segment (DuckDB's `ChimpScanState` / `ChimpGroupState`).
#[derive(Debug)]
pub(crate) struct ChimpScanState<T> {
    data: PersistentData,
    count: usize,
    /// The end of the metadata (`metadata_end`): the metadata reader covers `[0, metadata_end)`.
    metadata_end: usize,
    /// The metadata reader's position, which moves backwards group by group.
    metadata: usize,
    /// The bit position of the next group in the data stream (`data_bit_position`).
    data_bit_position: usize,
    total_value_count: usize,
    values: Vec<T>,
    index: usize,
    _marker: PhantomData<T>,
}

impl<T: ChimpFloat> ChimpScanState<T> {
    fn left_in_group(&self) -> usize {
        CHIMP_SEQUENCE_SIZE - self.total_value_count % CHIMP_SEQUENCE_SIZE
    }

    /// `LoadGroup`: reads the group's metadata, validates it and decodes its values.
    fn load_group(&mut self) -> Result<()> {
        let bytes = &self.data.bytes()[..self.metadata_end];
        let mut metadata = SegmentReader::new(bytes, "Chimp segment");
        metadata.set_position(self.metadata)?;
        // The stored group data offset is unused by scan and fetch.
        metadata.read_backward::<u32>()?;
        let leading_zero_block_count = metadata.read_backward::<u8>()?;
        if usize::from(leading_zero_block_count) > CHIMP_SEQUENCE_SIZE / 8 {
            return Err(chimp_errors::leading_zero_block_count_out_of_bounds(leading_zero_block_count));
        }
        let leading_zero_blocks = metadata.read_bytes_backward(3 * usize::from(leading_zero_block_count))?;
        let group_size = (self.count - self.total_value_count).min(CHIMP_SEQUENCE_SIZE);
        let flag_count = group_size - 1;
        let flag_bytes = flag_count.div_ceil(4);
        let flag_data = metadata.read_bytes_backward(flag_bytes)?;
        // `LoadFlags`: 2 bits per flag, most significant first; the first value has none.
        let mut flags = Vec::with_capacity(group_size);
        flags.push(Flag::ValueIdentical);
        for index in 0..flag_count {
            let byte = flag_data[index / 4];
            let value = (byte >> (6 - 2 * (index % 4))) & 3;
            flags.push(match value {
                0 => Flag::ValueIdentical,
                1 => Flag::TrailingExceedsThreshold,
                2 => Flag::LeadingZeroEquality,
                _ => Flag::LeadingZeroLoad,
            });
        }
        // `CalculateLeadingZeroCount`.
        let leading_zero_count = usize::from(leading_zero_block_count) * 8;
        let required = flags[1..]
            .iter()
            .filter(|&&flag| flag == Flag::LeadingZeroLoad)
            .count()
            .next_multiple_of(8);
        if leading_zero_count != required {
            return Err(chimp_errors::leading_zero_count_mismatch(leading_zero_count, required));
        }
        // `LoadLeadingZeros`: 8 values of 3 bits per 3 bytes, least significant first.
        let mut leading_zeros = Vec::with_capacity(leading_zero_count);
        for index in 0..leading_zero_count {
            let block = (index / 8) * 3;
            let raw = [
                leading_zero_blocks[block],
                leading_zero_blocks[block + 1],
                leading_zero_blocks[block + 2],
                0,
            ];
            let value = (u32::from_le_bytes(raw) >> (3 * (index % 8))) & 7;
            leading_zeros.push(LEADING_REPRESENTATION[value as usize]);
        }
        // `LoadPackedData` (aligned backwards on a two-byte boundary).
        let packed_count = flags[1..]
            .iter()
            .filter(|&&flag| flag == Flag::TrailingExceedsThreshold)
            .count();
        metadata.align_backward(2);
        let packed_bytes = metadata.read_array_backward::<u16>(packed_count)?;
        let significant_mask = if T::BITS == 64 { 63 } else { 31 };
        let packed: Vec<(usize, u8, u32)> = packed_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|raw| {
                let value = u16::from_le_bytes(*raw);
                let reference = usize::from((value >> 9) & 127);
                let leading = LEADING_REPRESENTATION[usize::from((value >> 6) & 7)];
                let mut significant = u32::from(value & significant_mask);
                if significant == 0 {
                    significant = 64;
                }
                (reference, leading, significant)
            })
            .collect();
        self.metadata = metadata.position();
        // `ValidateAndCalculateDataBitCount`.
        let bits = T::BITS;
        let mut data_bit_count = bits as usize;
        let (mut leading_position, mut packed_position) = (0, 0);
        let mut leading = u8::MAX;
        for &flag in &flags[1..] {
            match flag {
                Flag::ValueIdentical => data_bit_count += 7,
                Flag::TrailingExceedsThreshold => {
                    let (_, leading_zero, significant) = packed[packed_position];
                    packed_position += 1;
                    if u32::from(leading_zero) > bits || significant > bits - u32::from(leading_zero) {
                        return Err(chimp_errors::packed_data_exceeds_type(leading_zero, significant, bits));
                    }
                    leading = leading_zero;
                    data_bit_count += significant as usize;
                }
                Flag::LeadingZeroEquality => {
                    if u32::from(leading) > bits {
                        return Err(chimp_errors::leading_zero_state_missing());
                    }
                    data_bit_count += (bits - u32::from(leading)) as usize;
                }
                Flag::LeadingZeroLoad => {
                    leading = leading_zeros[leading_position];
                    leading_position += 1;
                    data_bit_count += (bits - u32::from(leading)) as usize;
                }
            }
        }
        let bit_offset = self.data_bit_position & 7;
        let data_byte_position = self.data_bit_position >> 3;
        let data_byte_count = (bit_offset + data_bit_count).div_ceil(8);
        let data = SegmentReader::new(bytes, "Chimp segment").sub_reader(
            CHIMP_HEADER_SIZE,
            bytes.len() - CHIMP_HEADER_SIZE,
            "Chimp data",
        )?;
        let stream = data.get_bytes(data_byte_position, data_byte_count)?;
        let mut input = BitReader {
            start: 0,
            index: bit_offset,
        };
        // `LoadValues` (`Chimp128Decompression`).
        let mut ring = [0u64; BUFFER_SIZE];
        let mut ring_index = 0usize;
        let mut reference_value = 0u64;
        let mut leading = u8::MAX;
        let (mut leading_index, mut packed_index) = (0, 0);
        self.values.clear();
        for (row, &flag) in flags.iter().enumerate() {
            let result = if row == 0 {
                let value = input.read(stream, bits)?;
                ring[0] = value;
                value
            } else {
                let value = match flag {
                    Flag::ValueIdentical => {
                        let index = input.read(stream, 7)? as usize;
                        ring[index]
                    }
                    Flag::TrailingExceedsThreshold => {
                        let (reference, leading_zero, significant) = packed[packed_index];
                        packed_index += 1;
                        leading = leading_zero;
                        let trailing = bits - significant - u32::from(leading);
                        let value = input.read(stream, significant)?;
                        value.checked_shl(trailing).unwrap_or(0) ^ ring[reference]
                    }
                    Flag::LeadingZeroEquality => {
                        input.read(stream, bits - u32::from(leading))? ^ reference_value
                    }
                    Flag::LeadingZeroLoad => {
                        leading = leading_zeros[leading_index];
                        leading_index += 1;
                        input.read(stream, bits - u32::from(leading))? ^ reference_value
                    }
                };
                let value = if bits == 32 { value & 0xFFFF_FFFF } else { value };
                ring_index += 1;
                ring[ring_index % BUFFER_SIZE] = value;
                value
            };
            reference_value = result;
            self.values.push(T::from_bits_u64(result));
        }
        self.data_bit_position += data_bit_count;
        self.index = 0;
        Ok(())
    }

    /// `ScanGroup`.
    fn scan_group(&mut self, count: usize, out: Option<(&mut Vector, usize)>) -> Result<()> {
        if self.total_value_count.is_multiple_of(CHIMP_SEQUENCE_SIZE) && self.total_value_count < self.count {
            self.load_group()?;
        }
        if let Some((result, offset)) = out {
            let values = self
                .values
                .get(self.index..self.index + count)
                .ok_or_else(|| Error::internal("Chimp group shorter than its count"))?;
            write_values(result, offset, values)?;
        }
        self.index += count;
        self.total_value_count += count;
        Ok(())
    }
}

impl<T: ChimpFloat> CodecScan for ChimpScanState<T> {
    fn init(segment: &ColumnSegment) -> Result<Self> {
        let data = segment.pin_persistent()?;
        let metadata_end = {
            let mut reader = SegmentReader::from_segment(data.bytes(), segment, "Chimp segment")?;
            let metadata_end = reader.read::<u32>()? as usize;
            if metadata_end < CHIMP_HEADER_SIZE {
                return Err(chimp_errors::metadata_before_header());
            }
            reader.sub_reader(0, metadata_end, "Chimp segment")?;
            metadata_end
        };
        Ok(Self {
            data,
            count: segment.count() as usize,
            metadata_end,
            metadata: metadata_end,
            data_bit_position: 0,
            total_value_count: 0,
            values: Vec::with_capacity(CHIMP_SEQUENCE_SIZE),
            index: 0,
            _marker: PhantomData,
        })
    }

    /// `ChimpScanState::Skip`: the bit stream is continuous, so every group is decoded.
    fn skip(&mut self, _segment: &ColumnSegment, mut skip_count: usize) -> Result<()> {
        while skip_count > 0 {
            let to_skip = skip_count.min(self.left_in_group());
            self.scan_group(to_skip, None)?;
            skip_count -= to_skip;
        }
        Ok(())
    }

    /// `ChimpScanPartial`.
    fn scan_partial(
        &mut self,
        _segment: &ColumnSegment,
        count: usize,
        result: &mut Vector,
        result_offset: usize,
    ) -> Result<()> {
        let mut scanned = 0;
        while scanned < count {
            let to_scan = (count - scanned).min(self.left_in_group());
            self.scan_group(to_scan, Some((&mut *result, result_offset + scanned)))?;
            scanned += to_scan;
        }
        Ok(())
    }
}

/// `ChimpCompressionFun::GetFunction(type).init_scan`.
pub(crate) fn init_scan(
    segment: &ColumnSegment,
    physical: PhysicalType,
) -> Option<Result<Box<dyn SegmentScan>>> {
    Some(match physical {
        PhysicalType::Float => Sequential::<ChimpScanState<f32>>::boxed(segment),
        PhysicalType::Double => Sequential::<ChimpScanState<f64>>::boxed(segment),
        _ => return None,
    })
}
