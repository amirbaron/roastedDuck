//! Patas floating point compression (DuckDB's `compression/patas/*`). DuckDB 1.5 no longer
//! writes Patas segments, but reads them from old database files.
//!
//! Values are XOR-ed with a reference among the previous 128 values; the significant bytes
//! of the XOR are stored byte aligned. Per group of [`PATAS_GROUP_SIZE`] values the
//! metadata (growing downwards from the end of the segment) holds the group's data offset
//! and one packed (index difference, significant bytes, trailing zeros) `u16` per value.

use std::marker::PhantomData;

use roastedduck_common::{Error, Result};
use roastedduck_types::{PhysicalType, Vector};

use super::chimp::ChimpFloat;
use super::primitive::write_values;
use super::segment_reader::SegmentReader;
use super::{CodecScan, SegmentScan, Sequential};
use crate::table::ColumnSegment;
use crate::table::column_segment::PersistentData;

/// Values per group (`PatasPrimitives::PATAS_GROUP_SIZE`).
pub(crate) const PATAS_GROUP_SIZE: usize = 1024;

/// The corruption messages of 2.0.1's `patas.cpp` (`ThrowPatas*`).
mod patas_errors {
    use super::super::segment_reader::data_corruption;
    use roastedduck_common::Error;

    pub(super) fn invalid_backward_reference() -> Error {
        data_corruption("Corrupted Patas segment: invalid backward reference")
    }
    pub(super) fn invalid_packed_value_metadata() -> Error {
        data_corruption("Corrupted Patas segment: invalid packed value metadata")
    }
    pub(super) fn metadata_before_header() -> Error {
        data_corruption("Corrupted Patas segment: metadata ends before the segment header")
    }
    pub(super) fn metadata_table_out_of_bounds() -> Error {
        data_corruption("Corrupted Patas segment: metadata table exceeds the segment")
    }
    pub(super) fn group_data_out_of_bounds() -> Error {
        data_corruption("Corrupted Patas segment: group data is outside the data region")
    }
}

/// `PatasPrimitives::HEADER_SIZE`, `GROUP_OFFSET_SIZE` and `PACKED_DATA_SIZE`.
const PATAS_HEADER_SIZE: usize = 4;
const GROUP_OFFSET_SIZE: usize = 4;
const PACKED_DATA_SIZE: usize = 2;

/// The scan state of a Patas segment (DuckDB's `PatasScanState` / `PatasGroupState`).
#[derive(Debug)]
pub(crate) struct PatasScanState<T> {
    data: PersistentData,
    count: usize,
    /// `SegmentLayout`: the data region `[HEADER_SIZE, metadata_start)` and the metadata
    /// region `[metadata_start, metadata_end)`.
    metadata_start: usize,
    metadata_end: usize,
    /// The position in the metadata region, which moves backwards group by group.
    metadata_position: usize,
    total_value_count: usize,
    values: Vec<T>,
    index: usize,
    _marker: PhantomData<T>,
}

impl<T: ChimpFloat> PatasScanState<T> {
    fn left_in_group(&self) -> usize {
        PATAS_GROUP_SIZE - self.total_value_count % PATAS_GROUP_SIZE
    }

    fn group_finished(&self) -> bool {
        self.total_value_count.is_multiple_of(PATAS_GROUP_SIZE)
    }

    /// `SkipGroup`.
    fn skip_group(&mut self) {
        let group_size = PATAS_GROUP_SIZE.min(self.count - self.total_value_count);
        self.metadata_position -= GROUP_OFFSET_SIZE + PACKED_DATA_SIZE * group_size;
        self.total_value_count += group_size;
    }

    /// `LoadGroup` + `PatasGroupState::LoadPackedData` / `LoadValues`.
    fn load_group(&mut self) -> Result<()> {
        let group_size = PATAS_GROUP_SIZE.min(self.count - self.total_value_count);
        let group_metadata_size = GROUP_OFFSET_SIZE + PACKED_DATA_SIZE * group_size;
        self.metadata_position -= group_metadata_size;
        let bytes = self.data.bytes();
        let metadata_region = SegmentReader::new(&bytes[self.metadata_start..self.metadata_end], "Patas metadata");
        let mut metadata =
            metadata_region.sub_reader(self.metadata_position, group_metadata_size, "Patas group metadata")?;
        metadata.set_position(metadata.size())?;
        let data_byte_offset = metadata.read_backward::<u32>()? as usize;
        let data_region_size = self.metadata_start - PATAS_HEADER_SIZE;
        if data_byte_offset < PATAS_HEADER_SIZE || data_byte_offset - PATAS_HEADER_SIZE > data_region_size {
            return Err(patas_errors::group_data_out_of_bounds());
        }
        let packed = metadata.get_array::<u16>(0, group_size)?;
        let type_size = (T::BITS / 8) as usize;
        let mut unpacked = Vec::with_capacity(group_size);
        let mut data_size = 0;
        for (row, raw) in packed.as_chunks::<2>().0.iter().enumerate() {
            let packed = u16::from_le_bytes(*raw);
            // `PackedDataUtils::Unpack` reinterpreted as `PatasUnpackedValueStats`.
            let index_diff = usize::from((packed >> 9) & 127);
            let significant_bytes = usize::from((packed >> 6) & 7);
            let trailing_zeros = u32::from(packed & if T::BITS == 64 { 63 } else { 31 });
            if index_diff > row || (row > 0 && index_diff == 0) {
                return Err(patas_errors::invalid_backward_reference());
            }
            if significant_bytes > type_size || trailing_zeros >= T::BITS {
                return Err(patas_errors::invalid_packed_value_metadata());
            }
            // `ByteReader::ReadValue(bytes, trailing_zero)`: 0 bytes means a full value
            // unless the value is equal to its reference.
            let read_bytes = match significant_bytes {
                0 if trailing_zeros < 8 => type_size,
                0 => 0,
                other => other,
            };
            data_size += read_bytes;
            unpacked.push((index_diff, read_bytes, trailing_zeros));
        }
        let data_offset = data_byte_offset - PATAS_HEADER_SIZE;
        if data_size > data_region_size - data_offset {
            return Err(patas_errors::group_data_out_of_bounds());
        }
        let stream = &bytes[PATAS_HEADER_SIZE + data_offset..PATAS_HEADER_SIZE + data_offset + data_size];
        let mut position = 0;
        let mut values: Vec<u64> = Vec::with_capacity(group_size);
        for (row, &(index_diff, read_bytes, trailing_zeros)) in unpacked.iter().enumerate() {
            let mut raw = [0u8; 8];
            raw[..read_bytes].copy_from_slice(&stream[position..position + read_bytes]);
            position += read_bytes;
            let value = u64::from_le_bytes(raw);
            let previous = if row == 0 { 0 } else { values[row - index_diff] };
            let mut decoded = (value << trailing_zeros) ^ previous;
            if T::BITS == 32 {
                decoded &= 0xFFFF_FFFF;
            }
            values.push(decoded);
        }
        self.values.clear();
        self.values.extend(values.into_iter().map(T::from_bits_u64));
        self.index = 0;
        Ok(())
    }

    /// `ScanGroup`.
    fn scan_group(&mut self, count: usize, out: Option<(&mut Vector, usize)>) -> Result<()> {
        if self.group_finished() && self.total_value_count < self.count {
            self.load_group()?;
        }
        if let Some((result, offset)) = out {
            let values = self
                .values
                .get(self.index..self.index + count)
                .ok_or_else(|| Error::internal("Patas group shorter than its count"))?;
            write_values(result, offset, values)?;
        }
        self.index += count;
        self.total_value_count += count;
        Ok(())
    }
}

impl<T: ChimpFloat> CodecScan for PatasScanState<T> {
    /// `PatasInitScan` / `ReadSegmentLayout`.
    fn init(segment: &ColumnSegment) -> Result<Self> {
        let data = segment.pin_persistent()?;
        let count = segment.count() as usize;
        let (metadata_start, metadata_end) = {
            let mut reader = SegmentReader::from_segment(data.bytes(), segment, "Patas segment")?;
            let metadata_end = reader.read::<u32>()? as usize;
            if metadata_end < PATAS_HEADER_SIZE {
                return Err(patas_errors::metadata_before_header());
            }
            let reader = reader.sub_reader(0, metadata_end, "Patas segment")?;
            let group_count = count.div_ceil(PATAS_GROUP_SIZE);
            let mut metadata_capacity = metadata_end - PATAS_HEADER_SIZE;
            if group_count > metadata_capacity / GROUP_OFFSET_SIZE {
                return Err(patas_errors::metadata_table_out_of_bounds());
            }
            let group_offsets_size = group_count * GROUP_OFFSET_SIZE;
            metadata_capacity -= group_offsets_size;
            if count > metadata_capacity / PACKED_DATA_SIZE {
                return Err(patas_errors::metadata_table_out_of_bounds());
            }
            let metadata_size = group_offsets_size + count * PACKED_DATA_SIZE;
            let metadata_start = metadata_end - metadata_size;
            reader.sub_reader(PATAS_HEADER_SIZE, metadata_start - PATAS_HEADER_SIZE, "Patas data")?;
            reader.sub_reader(metadata_start, metadata_size, "Patas metadata")?;
            (metadata_start, metadata_end)
        };
        Ok(Self {
            data,
            count,
            metadata_start,
            metadata_end,
            metadata_position: metadata_end - metadata_start,
            total_value_count: 0,
            values: Vec::with_capacity(PATAS_GROUP_SIZE),
            index: 0,
            _marker: PhantomData,
        })
    }

    /// `PatasScanState::Skip`.
    fn skip(&mut self, _segment: &ColumnSegment, mut skip_count: usize) -> Result<()> {
        if self.total_value_count != 0 && !self.group_finished() {
            let to_skip = skip_count.min(self.left_in_group());
            self.scan_group(to_skip, None)?;
            skip_count -= to_skip;
        }
        for _ in 0..skip_count / PATAS_GROUP_SIZE {
            self.skip_group();
        }
        skip_count %= PATAS_GROUP_SIZE;
        if skip_count > 0 {
            self.scan_group(skip_count, None)?;
        }
        Ok(())
    }

    /// `PatasScanPartial`.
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

/// `PatasCompressionFun::GetFunction(type).init_scan`.
pub(crate) fn init_scan(
    segment: &ColumnSegment,
    physical: PhysicalType,
) -> Option<Result<Box<dyn SegmentScan>>> {
    Some(match physical {
        PhysicalType::Float => Sequential::<PatasScanState<f32>>::boxed(segment),
        PhysicalType::Double => Sequential::<PatasScanState<f64>>::boxed(segment),
        _ => return None,
    })
}
