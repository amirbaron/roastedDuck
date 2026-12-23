//! Fixed-width values as they are stored in compressed segments, and helpers shared by
//! the codecs: bounds-checked loads (DuckDB's `Load<T>` with the corruption checks the
//! codecs perform) and writing decoded values into result vectors.

use std::any::Any;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::{LogicalType, PhysicalType, StringT, ValidityMask, Vector};

use crate::statistics::{BaseStatistics, StringStatsWriter};

/// A value with a little-endian on-disk representation of `SIZE` bytes (the `T` of
/// DuckDB's templated codecs).
pub(crate) trait Primitive: Copy + Default + PartialEq + Send + Sync + fmt::Debug + 'static {
    const SIZE: usize;
    /// `NullValue<T>()`: the value DuckDB uses for NULL rows.
    const NULL_VALUE: Self;
    /// Reads the value from the first `SIZE` bytes of `bytes`.
    fn load(bytes: &[u8]) -> Self;
    /// Writes the value to the first `SIZE` bytes of `out`.
    fn store(self, out: &mut [u8]);
    /// Whether the two values have the same bits (2.0.1's `RLEValueEqual`: floats are not
    /// compared with IEEE `==`, which merges +0 and -0 and never NaN).
    fn bit_eq(self, other: Self) -> bool;
}

macro_rules! primitive {
    ($($ty:ty => $null:expr),* $(,)?) => {$(
        impl Primitive for $ty {
            const SIZE: usize = size_of::<$ty>();
            const NULL_VALUE: Self = $null;

            #[inline]
            fn load(bytes: &[u8]) -> Self {
                let mut raw = [0u8; size_of::<$ty>()];
                raw.copy_from_slice(&bytes[..size_of::<$ty>()]);
                <$ty>::from_le_bytes(raw)
            }

            #[inline]
            fn store(self, out: &mut [u8]) {
                out[..size_of::<$ty>()].copy_from_slice(&self.to_le_bytes());
            }

            #[inline]
            fn bit_eq(self, other: Self) -> bool {
                self.to_le_bytes() == other.to_le_bytes()
            }
        }
    )*};
}

primitive!(
    i8 => i8::MIN, i16 => i16::MIN, i32 => i32::MIN, i64 => i64::MIN, i128 => i128::MIN,
    u8 => 0, u16 => 0, u32 => 0, u64 => 0, u128 => 0, f32 => f32::NAN, f64 => f64::NAN,
);

/// DuckDB's `IOException` for a corrupted segment.
pub(crate) fn corrupt(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message.into())
}

/// `Load<T>(data + offset)`, failing on reads past the end of the segment's block.
#[inline]
pub(crate) fn load<T: Primitive>(data: &[u8], offset: usize) -> Result<T> {
    data.get(offset..offset.saturating_add(T::SIZE))
        .filter(|bytes| bytes.len() == T::SIZE)
        .map(T::load)
        .ok_or_else(|| {
            corrupt(format!(
                "read of {} bytes at offset {offset} is out of the segment",
                T::SIZE
            ))
        })
}

/// Rounds `value` up to a multiple of 8 (`AlignValue`).
#[inline]
pub(crate) const fn align8(value: usize) -> usize {
    value.next_multiple_of(8)
}

/// The data bytes of rows `offset..offset + count` of a flat result vector holding values of
/// `T::SIZE` bytes.
pub(crate) fn result_bytes<T: Primitive>(
    result: &mut Vector,
    offset: usize,
    count: usize,
) -> Result<&mut [u8]> {
    let start = offset * T::SIZE;
    result
        .data_bytes_mut()
        .get_mut(start..start + count * T::SIZE)
        .ok_or_else(|| Error::internal("scan target vector too small"))
}

/// Writes `values` to rows `offset..` of a flat result vector.
#[inline]
pub(crate) fn write_values<T: Primitive>(result: &mut Vector, offset: usize, values: &[T]) -> Result<()> {
    let target = result_bytes::<T>(result, offset, values.len())?;
    for (chunk, value) in target.chunks_exact_mut(T::SIZE).zip(values) {
        value.store(chunk);
    }
    Ok(())
}

/// Marks rows of a result vector as NULL wherever `is_valid(row)` is false, for rows
/// `offset..offset + count` (`row` counts from 0 at `offset`).
pub(crate) fn set_invalid_where(
    result: &mut Vector,
    offset: usize,
    count: usize,
    is_valid: impl Fn(usize) -> bool,
) {
    let mut words: Option<Vec<u64>> = None;
    let capacity = result.capacity().max(offset + count);
    for row in 0..count {
        if is_valid(row) {
            continue;
        }
        let words = words.get_or_insert_with(|| {
            let mut words = result
                .validity()
                .words()
                .map_or_else(|| vec![u64::MAX; capacity.div_ceil(64)], <[u64]>::to_vec);
            words.resize(capacity.div_ceil(64), u64::MAX);
            words
        });
        let target = offset + row;
        words[target / 64] &= !(1u64 << (target % 64));
    }
    if let Some(words) = words {
        result.set_validity(ValidityMask::from_words(words));
    }
}

/// Marks rows `offset..offset + count` of a result vector as NULL where the bits of `valid`
/// from `start` on are not set.
pub(crate) fn set_invalid_bits(
    result: &mut Vector,
    offset: usize,
    valid: &[u64],
    start: usize,
    count: usize,
) {
    // The bits of `valid` from `position` on; those past its end count as valid.
    let load = |position: usize| {
        let word = |index: usize| valid.get(index).copied().unwrap_or(u64::MAX);
        let (index, shift) = (position / 64, position % 64);
        match shift {
            0 => word(index),
            _ => word(index) >> shift | word(index + 1) << (64 - shift),
        }
    };
    let mut row = 0;
    while row < count {
        let target = offset + row;
        let rows = (64 - target % 64).min(count - row);
        let invalid = !load(start + row) & (u64::MAX >> (64 - rows));
        if invalid != 0 {
            let capacity = result.capacity().max(offset + count);
            let words = result.validity_mut().ensure_writable(capacity);
            words[target / 64] &= !(invalid << (target % 64));
        }
        row += rows;
    }
}

/// Reads bit `index` of a little-endian bitmap of 64-bit words (bit set = 1).
#[inline]
pub(crate) fn bit(words: &[u64], index: usize) -> bool {
    words
        .get(index / 64)
        .is_some_and(|word| word >> (index % 64) & 1 == 1)
}

/// Writes strings to rows `offset..` of a flat VARCHAR result vector without copying them:
/// each value points into `owner`'s bytes at one of `ranges`, and `owner` is kept alive by
/// the vector.
pub(crate) fn write_string_ranges<O>(
    result: &mut Vector,
    offset: usize,
    owner: &Arc<O>,
    ranges: impl IntoIterator<Item = Range<usize>>,
) -> Result<()>
where
    O: AsRef<[u8]> + Send + Sync + 'static,
{
    write_strings(result, (offset..).zip(ranges), owner)
}

/// [`write_string_ranges`] to chosen rows: `strings` holds each row with its range.
pub(crate) fn write_strings<O>(
    result: &mut Vector,
    strings: impl IntoIterator<Item = (usize, Range<usize>)>,
    owner: &Arc<O>,
) -> Result<()>
where
    O: AsRef<[u8]> + Send + Sync + 'static,
{
    let bytes = (**owner).as_ref();
    let values = result.values_mut::<StringT>();
    let mut written = Ok(());
    for (row, range) in strings {
        let string = bytes
            .get(range)
            .ok_or_else(|| corrupt("string out of range of its segment - corrupt database file"));
        let target = values
            .get_mut(row)
            .ok_or_else(|| Error::internal("scan target vector too small"));
        match (string, target) {
            // SAFETY: the bytes belong to `owner`, which is immutable behind its `Arc` and
            // is kept alive by `result` below for as long as the vector (and its copies)
            // exist, also when a later string fails.
            (Ok(string), Ok(target)) => *target = unsafe { StringT::from_raw(string) },
            (Err(error), _) | (_, Err(error)) => {
                written = Err(error);
                break;
            }
        }
    }
    let keep_alive: Arc<dyn Any + Send + Sync> = Arc::clone(owner) as Arc<dyn Any + Send + Sync>;
    result.add_keep_alive(keep_alive);
    written
}

/// The rows `0..count` of a fixed-width vector as `(value, valid)` pairs (DuckDB's
/// `UnifiedVectorFormat` access of the scan vector).
pub(crate) fn unified_values<T: Primitive>(
    input: &Vector,
    count: usize,
) -> impl Iterator<Item = (T, bool)> + '_ {
    let bytes = input.data_bytes();
    let sel = input.sel();
    let validity = input.validity();
    (0..count).map(move |row| {
        let slot = sel.slot(row);
        let value = bytes.get(slot * T::SIZE..).map_or(T::NULL_VALUE, T::load);
        (value, validity.is_valid(slot))
    })
}

/// `UpdateNumericStats` with a value of the segment's physical type `physical`, given as
/// the `T` the codec stores it as (booleans are stored as `i8`).
pub(crate) fn update_numeric_stats<T: Primitive>(
    stats: &mut BaseStatistics,
    physical: PhysicalType,
    value: T,
) {
    let mut bytes = [0u8; 16];
    value.store(&mut bytes);
    let Some(numeric) = stats.numeric_mut() else {
        return;
    };
    match physical {
        PhysicalType::Bool => numeric.update(std::iter::once(bytes[0] != 0)),
        PhysicalType::Int8 => numeric.update(std::iter::once(i8::load(&bytes))),
        PhysicalType::Int16 => numeric.update(std::iter::once(i16::load(&bytes))),
        PhysicalType::Int32 => numeric.update(std::iter::once(i32::load(&bytes))),
        PhysicalType::Int64 => numeric.update(std::iter::once(i64::load(&bytes))),
        PhysicalType::Int128 => numeric.update(std::iter::once(i128::load(&bytes))),
        PhysicalType::UInt8 => numeric.update(std::iter::once(u8::load(&bytes))),
        PhysicalType::UInt16 => numeric.update(std::iter::once(u16::load(&bytes))),
        PhysicalType::UInt32 => numeric.update(std::iter::once(u32::load(&bytes))),
        PhysicalType::UInt64 => numeric.update(std::iter::once(u64::load(&bytes))),
        PhysicalType::UInt128 => numeric.update(std::iter::once(u128::load(&bytes))),
        PhysicalType::Float => numeric.update(std::iter::once(f32::load(&bytes))),
        PhysicalType::Double => numeric.update(std::iter::once(f64::load(&bytes))),
        _ => {}
    }
}

/// `AlignValueFloor` to a multiple of 8.
#[inline]
pub(crate) const fn align8_floor(value: usize) -> usize {
    value & !7
}

/// The strings of rows `0..count` of a VARCHAR vector (`None` for NULL rows).
pub(crate) fn unified_strings(input: &Vector, count: usize) -> impl Iterator<Item = Option<&[u8]>> + '_ {
    let validity = input.validity();
    let sel = input.sel();
    let values = input.values::<StringT>();
    (0..count).map(move |row| {
        let slot = sel.slot(row);
        validity.is_valid(slot).then(|| input.string_value(&values[slot]))
    })
}

/// The statistics of a finished segment of type `ty`: what `writer` saw, merged into empty
/// statistics; the writer starts over for the next segment (`FlushCurrentSegment`).
pub(crate) fn take_string_stats(writer: &mut StringStatsWriter, ty: &LogicalType) -> BaseStatistics {
    let mut stats = BaseStatistics::create_empty(ty.clone());
    writer.merge_into(&mut stats);
    writer.clear();
    stats
}

#[cfg(test)]
mod tests {
    use roastedduck_types::{LogicalType, Vector};

    use super::{bit, set_invalid_bits};

    #[test]
    fn invalid_bits_are_copied_from_any_position_to_any_row() {
        let valid = [0xF0F0_1234_5678_9ABD, u64::MAX, 0, 0x8000_0000_0000_0001];
        for start in [0, 1, 63, 64, 100, 128, 190] {
            for offset in [0, 5, 63, 64, 130] {
                for count in [0, 1, 2, 63, 64, 65] {
                    let mut result = Vector::flat(LogicalType::INTEGER, 256);
                    result.validity_mut().set_invalid(offset + 1, 256);
                    set_invalid_bits(&mut result, offset, &valid, start, count);
                    for row in 0..256 {
                        let copied = row >= offset && row < offset + count;
                        let expected = row != offset + 1 && (!copied || bit(&valid, start + row - offset));
                        assert_eq!(
                            result.validity().is_valid(row),
                            expected,
                            "{start} {offset} {count} {row}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn valid_bits_leave_the_mask_unallocated() {
        let mut result = Vector::flat(LogicalType::INTEGER, 256);
        set_invalid_bits(&mut result, 3, &[u64::MAX; 4], 7, 200);
        assert!(result.validity().is_all_valid());
    }
}
