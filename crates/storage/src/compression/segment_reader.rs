//! A bounds-checked view over the bytes of a compressed segment (DuckDB 2.0.1's
//! `CompressionSegmentReader`, `storage/compression/compression_segment_reader.{hpp,cpp}`).
//!
//! The codecs read every offset, count and width of a segment from the database file, so a
//! corrupt file must not make them read outside the segment. The reader validates the byte
//! ranges a codec asks for and raises 2.0.1's `DataCorruptionException` texts, which name the
//! region being read (its `context`, e.g. "RLE segment"). It checks physical ranges only; the
//! codecs check their own invariants (counts, widths, offsets ordering) on top.

use roastedduck_common::{Error, ErrorKind, Result};

use super::primitive::Primitive;
use crate::table::ColumnSegment;

/// A `DataCorruptionException` with `message`.
pub(crate) fn data_corruption(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::DataCorruption, message.into())
}

/// A non-owning, bounds-checked view over `[0, size)` of a block or page, with a byte position.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SegmentReader<'a> {
    data: &'a [u8],
    position: usize,
    /// Short codec/region label used in the corruption messages, e.g. "RLE value stream".
    context: &'static str,
}

impl<'a> SegmentReader<'a> {
    pub(crate) fn new(data: &'a [u8], context: &'static str) -> Self {
        Self {
            data,
            position: 0,
            context,
        }
    }

    /// `CompressionSegmentReader::FromSegment`: a reader over the segment's recorded bytes
    /// (`byte_size`), or the rest of the block for segments written before v2.0.0. `bytes`
    /// are the bytes from the segment's start to the end of its block.
    pub(crate) fn from_segment(bytes: &'a [u8], segment: &ColumnSegment, context: &'static str) -> Result<Self> {
        let block_offset = segment.block_offset();
        let block_size = segment.block_size();
        if block_offset > block_size {
            return Err(data_corruption(format!(
                "Corrupted {context}: block offset exceeds the block size"
            )));
        }
        let mut size = (block_size - block_offset).min(bytes.len());
        if let Some(byte_size) = segment.byte_size() {
            let byte_size = byte_size as usize;
            if byte_size > block_size - block_offset {
                return Err(data_corruption(format!(
                    "Corrupted {context}: segment byte size exceeds the remaining block size"
                )));
            }
            size = byte_size.min(bytes.len());
        }
        Ok(Self::new(&bytes[..size], context))
    }

    pub(crate) fn size(&self) -> usize {
        self.data.len()
    }

    pub(crate) fn position(&self) -> usize {
        self.position
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.position
    }

    pub(crate) fn finished(&self) -> bool {
        self.position == self.data.len()
    }

    /// The whole range the reader covers.
    pub(crate) fn bytes(&self) -> &'a [u8] {
        self.data
    }

    pub(crate) fn context(&self) -> &'static str {
        self.context
    }

    fn error(&self, what: &str) -> Error {
        data_corruption(format!("Corrupted {}: {what}", self.context))
    }

    pub(crate) fn forward_read_error(&self) -> Error {
        self.error("attempted to read past the end of the segment")
    }

    fn backward_read_error(&self) -> Error {
        self.error("attempted to read before the start of the segment")
    }

    fn offset_error(&self) -> Error {
        self.error("offset is outside the segment")
    }

    fn range_error(&self) -> Error {
        self.error("requested range extends past the end of the segment")
    }

    fn misaligned_error(&self) -> Error {
        self.error("array offset is misaligned")
    }

    pub(crate) fn array_error(&self) -> Error {
        self.error("array count extends past the end of the segment")
    }

    fn destination_error(&self) -> Error {
        self.error("read does not fit the destination buffer")
    }

    /// `CheckForwardRead`.
    pub(crate) fn check_forward_read(&self, length: usize) -> Result<()> {
        if length > self.data.len() - self.position {
            return Err(self.forward_read_error());
        }
        Ok(())
    }

    /// `CheckBackwardRead`.
    pub(crate) fn check_backward_read(&self, length: usize) -> Result<()> {
        if length > self.position {
            return Err(self.backward_read_error());
        }
        Ok(())
    }

    /// `CheckRange`.
    pub(crate) fn check_range(&self, offset: usize, length: usize) -> Result<()> {
        if offset > self.data.len() {
            return Err(self.offset_error());
        }
        if length > self.data.len() - offset {
            return Err(self.range_error());
        }
        Ok(())
    }

    /// `CheckAlignment`: DuckDB checks the alignment of the address in memory; block buffers
    /// are aligned, so the alignment of the offset from the block start is what decides.
    pub(crate) fn check_alignment(&self, offset: usize, align: usize) -> Result<()> {
        let address = self.data.as_ptr() as usize;
        if (address.wrapping_add(offset)) % align != 0 {
            return Err(self.misaligned_error());
        }
        Ok(())
    }

    /// `CheckArray`: `count` aligned elements of `T` fit at byte `offset`.
    pub(crate) fn check_array<T: Primitive>(&self, offset: usize, count: usize) -> Result<()> {
        self.check_range(offset, 0)?;
        self.check_alignment(offset, align_of_stored::<T>())?;
        if count > (self.data.len() - offset) / T::SIZE {
            return Err(self.array_error());
        }
        Ok(())
    }

    /// `Read<T>`: one element at the position, which moves past it.
    pub(crate) fn read<T: Primitive>(&mut self) -> Result<T> {
        self.check_forward_read(T::SIZE)?;
        let value = T::load(&self.data[self.position..]);
        self.position += T::SIZE;
        Ok(value)
    }

    /// `ReadBackward<T>`: one element before the position, which moves back over it.
    pub(crate) fn read_backward<T: Primitive>(&mut self) -> Result<T> {
        self.check_backward_read(T::SIZE)?;
        self.position -= T::SIZE;
        Ok(T::load(&self.data[self.position..]))
    }

    /// `Get<T>`: one element at `offset`, without moving the position.
    pub(crate) fn get<T: Primitive>(&self, offset: usize) -> Result<T> {
        self.check_range(offset, T::SIZE)?;
        Ok(T::load(&self.data[offset..]))
    }

    /// `ReadBytes`: the next `length` bytes.
    pub(crate) fn read_bytes(&mut self, length: usize) -> Result<&'a [u8]> {
        self.check_forward_read(length)?;
        let result = &self.data[self.position..self.position + length];
        self.position += length;
        Ok(result)
    }

    /// `ReadBytesBackward`: the `length` bytes before the position.
    pub(crate) fn read_bytes_backward(&mut self, length: usize) -> Result<&'a [u8]> {
        self.check_backward_read(length)?;
        self.position -= length;
        Ok(&self.data[self.position..self.position + length])
    }

    /// `ReadBytesAligned<T>`: the next `length` bytes, which must start aligned for `align`.
    pub(crate) fn read_bytes_aligned(&mut self, length: usize, align: usize) -> Result<&'a [u8]> {
        self.check_forward_read(length)?;
        self.check_alignment(self.position, align)?;
        let result = &self.data[self.position..self.position + length];
        self.position += length;
        Ok(result)
    }

    /// `ReadBytesInto`: copies the next `destination.len()` bytes.
    pub(crate) fn read_bytes_into(&mut self, destination: &mut [u8]) -> Result<()> {
        let source = self.read_bytes(destination.len())?;
        destination.copy_from_slice(source);
        Ok(())
    }

    /// `ReadBytesIntoArray`: copies `length` bytes into a fixed-size buffer of `capacity`
    /// bytes (a codec's vector state).
    pub(crate) fn read_bytes_into_capacity(&mut self, length: usize, capacity: usize) -> Result<&'a [u8]> {
        if length > capacity {
            return Err(self.destination_error());
        }
        self.read_bytes(length)
    }

    /// `ReadIntoArray`: the next `count` elements into a fixed-size array of `capacity` elements.
    pub(crate) fn read_into_array<T: Primitive>(&mut self, count: usize, capacity: usize) -> Result<&'a [u8]> {
        if count > capacity {
            return Err(self.destination_error());
        }
        self.read_bytes(count * T::SIZE)
    }

    /// `GetBytes`: `length` bytes at `offset`.
    pub(crate) fn get_bytes(&self, offset: usize, length: usize) -> Result<&'a [u8]> {
        self.check_range(offset, length)?;
        Ok(&self.data[offset..offset + length])
    }

    /// `GetArray<T>`: the bytes of `count` aligned elements of `T` at byte `offset`.
    pub(crate) fn get_array<T: Primitive>(&self, offset: usize, count: usize) -> Result<&'a [u8]> {
        self.get_array_slice::<T>(offset, 0, count)
    }

    /// `GetArraySlice<T>`: elements `[start, start + count)` of the array at byte `offset`.
    pub(crate) fn get_array_slice<T: Primitive>(&self, offset: usize, start: usize, count: usize) -> Result<&'a [u8]> {
        self.check_array::<T>(offset, start)?;
        let capacity = (self.data.len() - offset) / T::SIZE;
        if count > capacity - start {
            return Err(self.array_error());
        }
        let begin = offset + start * T::SIZE;
        Ok(&self.data[begin..begin + count * T::SIZE])
    }

    /// [`Self::get_array_slice`] for elements of `size` bytes (a fixed-size type chosen at
    /// run time); they are aligned like the C++ type (at most 8).
    pub(crate) fn get_array_slice_sized(&self, offset: usize, start: usize, count: usize, size: usize) -> Result<&'a [u8]> {
        self.check_range(offset, 0)?;
        self.check_alignment(offset, size.min(8))?;
        if start > (self.data.len() - offset) / size {
            return Err(self.array_error());
        }
        let capacity = (self.data.len() - offset) / size;
        if count > capacity - start {
            return Err(self.array_error());
        }
        let begin = offset + start * size;
        Ok(&self.data[begin..begin + count * size])
    }

    /// [`Self::get_array_element`] for elements of `size` bytes.
    pub(crate) fn get_array_element_sized(
        &self,
        offset: usize,
        array_count: usize,
        index: usize,
        size: usize,
    ) -> Result<&'a [u8]> {
        self.check_range(offset, 0)?;
        self.check_alignment(offset, size.min(8))?;
        if array_count > (self.data.len() - offset) / size || index >= array_count {
            return Err(self.array_error());
        }
        let begin = offset + index * size;
        Ok(&self.data[begin..begin + size])
    }

    /// `ReadArray<T>`: the next `count` aligned elements.
    pub(crate) fn read_array<T: Primitive>(&mut self, count: usize) -> Result<&'a [u8]> {
        let result = self.get_array::<T>(self.position, count)?;
        self.position += count * T::SIZE;
        Ok(result)
    }

    /// `ReadArrayBackward<T>`: the `count` aligned elements before the position.
    pub(crate) fn read_array_backward<T: Primitive>(&mut self, count: usize) -> Result<&'a [u8]> {
        if count > self.position / T::SIZE {
            return Err(self.backward_read_error());
        }
        let offset = self.position - count * T::SIZE;
        let result = self.get_array::<T>(offset, count)?;
        self.position = offset;
        Ok(result)
    }

    /// `GetArrayElement<T>`: element `index` of the `array_count` elements at byte `offset`.
    pub(crate) fn get_array_element<T: Primitive>(&self, offset: usize, array_count: usize, index: usize) -> Result<T> {
        self.check_array::<T>(offset, array_count)?;
        if index >= array_count {
            return Err(self.array_error());
        }
        Ok(T::load(&self.data[offset + index * T::SIZE..]))
    }

    /// `ReadSubReader`: a reader over the next `length` bytes; this one moves past them.
    pub(crate) fn read_sub_reader(&mut self, length: usize, context: &'static str) -> Result<Self> {
        self.check_forward_read(length)?;
        let sub = Self::new(&self.data[self.position..self.position + length], context);
        self.position += length;
        Ok(sub)
    }

    /// `GetSubReader`: a reader over `[offset, offset + length)`.
    pub(crate) fn sub_reader(&self, offset: usize, length: usize, context: &'static str) -> Result<Self> {
        self.check_range(offset, length)?;
        Ok(Self::new(&self.data[offset..offset + length], context))
    }

    /// `GetArraySubReader<T>`: a reader over `count` elements of `T` at byte `offset`.
    pub(crate) fn array_sub_reader<T: Primitive>(&self, offset: usize, count: usize, context: &'static str) -> Result<Self> {
        self.check_array::<T>(offset, count)?;
        self.sub_reader(offset, count * T::SIZE, context)
    }

    /// `Skip`.
    pub(crate) fn skip(&mut self, length: usize) -> Result<()> {
        self.check_forward_read(length)?;
        self.position += length;
        Ok(())
    }

    /// `SetPosition`.
    pub(crate) fn set_position(&mut self, position: usize) -> Result<()> {
        self.check_range(position, 0)?;
        self.position = position;
        Ok(())
    }

    /// `Align`: moves the position forward to a multiple of `alignment` from the reader's start.
    pub(crate) fn align(&mut self, alignment: usize) -> Result<()> {
        let remainder = self.position % alignment;
        if remainder == 0 {
            return Ok(());
        }
        let padding = alignment - remainder;
        self.check_forward_read(padding)?;
        self.position += padding;
        Ok(())
    }

    /// `AlignBackward`.
    pub(crate) fn align_backward(&mut self, alignment: usize) {
        self.position -= self.position % alignment;
    }
}

/// `alignof(T)` of the C++ type stored: at most 8 (`hugeint_t` is two 64-bit words).
pub(crate) const fn align_of_stored<T: Primitive>() -> usize {
    if T::SIZE < 8 { T::SIZE } else { 8 }
}

/// Little-endian elements of `T` in `bytes` (an array the reader validated).
pub(crate) fn array_get<T: Primitive>(bytes: &[u8], index: usize) -> T {
    T::load(&bytes[index * T::SIZE..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_bounds() {
        let data: Vec<u8> = (0u8..16).collect();
        let mut reader = SegmentReader::new(&data, "test segment");
        assert_eq!(reader.read::<u32>().unwrap(), u32::from_le_bytes([0, 1, 2, 3]));
        assert_eq!(reader.position(), 4);
        assert_eq!(reader.get::<u8>(15).unwrap(), 15);
        let error = reader.get::<u16>(15).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::DataCorruption);
        assert_eq!(
            error.raw_message(),
            "Corrupted test segment: requested range extends past the end of the segment"
        );
        let error = reader.get::<u8>(17).unwrap_err();
        assert_eq!(error.raw_message(), "Corrupted test segment: offset is outside the segment");
        let error = reader.read_bytes(13).unwrap_err();
        assert_eq!(
            error.raw_message(),
            "Corrupted test segment: attempted to read past the end of the segment"
        );
        let sub = reader.sub_reader(8, 8, "sub").unwrap();
        assert_eq!(sub.size(), 8);
        let error = reader.read_array_backward::<u64>(1).unwrap_err();
        assert_eq!(
            error.raw_message(),
            "Corrupted test segment: attempted to read before the start of the segment"
        );
    }
}
