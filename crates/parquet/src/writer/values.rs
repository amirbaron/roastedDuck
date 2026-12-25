//! The value encoding of leaf columns (the type-specific parts of DuckDB's
//! `StandardColumnWriter`, `BooleanColumnWriter`, `FixedDecimalColumnWriter` and
//! `EnumColumnWriter`): dictionaries, page encodings and statistics.

use std::ops::Range;

use roastedduck_common::{Error, Result};
use roastedduck_types::{ValidityMask, Vector, VectorKind};

use super::bloom::BloomFilter;
use super::dictionary::Dictionary;
use super::encoders::{BssEncoder, DbpEncoder, DlbaEncoder, RleBpEncoder};
use super::stats::{
    BooleanStatistics, DecimalStatistics, StringStatistics, WriterStatistics, decimal_to_bytes,
};
use super::types::{FallbackEncoding, WriteType, xxhash64};
use super::{ParquetVersion, WriterOptions};
use crate::decode::bit_width_from_value_count;
use crate::thrift::{Encoding, Type};

/// A finished dictionary page.
#[derive(Debug)]
pub struct DictionaryPage {
    pub page: Vec<u8>,
    pub count: usize,
    pub bloom_filter: Option<BloomFilter>,
}

/// The type-specific part of a leaf column writer.
pub trait ValueWriter: Send + std::fmt::Debug {
    fn parquet_type(&self) -> Type;
    /// Starts a row group of `num_rows` rows (`InitializeWriteState`).
    fn begin_row_group(&mut self, num_rows: usize, options: &WriterOptions);
    fn has_analyze(&self) -> bool {
        false
    }
    /// Collects dictionary candidates (`Analyze`); `levels_len` is the number of levels
    /// already prepared for this column in the row group.
    fn analyze(
        &mut self,
        vector: &Vector,
        parent: Option<&super::column::Levels>,
        levels_len: usize,
        count: usize,
    ) -> Result<()> {
        let _ = (vector, parent, levels_len, count);
        Ok(())
    }
    fn finalize_analyze(&mut self, options: &WriterOptions) {
        let _ = options;
    }
    /// The encoding of the data pages (`GetEncoding`).
    fn encoding(&self) -> Encoding;
    /// Resets the statistics (`InitializeStatsState`).
    fn init_stats(&mut self);
    /// The statistics, `None` when the column has none.
    fn stats(&self) -> Option<&dyn WriterStatistics>;
    /// The statistics so far, with fresh ones in their place: those of a finished page when
    /// the page index is written.
    fn take_stats(&mut self) -> Option<Box<dyn WriterStatistics>> {
        let stats = self.stats().map(WriterStatistics::boxed);
        self.init_stats();
        stats
    }
    /// The estimated encoded size of a row (`GetRowSize`).
    fn row_size(&self, vector: &Vector, row: usize) -> usize;
    /// The estimated encoded size of the valid rows among the first `count`, by default of
    /// values that all have the same size (`TypeIsConstantSize`).
    fn rows_size(&self, vector: &Vector, count: usize) -> usize {
        vector.validity().count_valid(0..count) * self.row_size(vector, 0)
    }
    /// Starts a page holding `value_count` values of the estimated size (`InitializePageState`).
    fn begin_page(&mut self, value_count: usize, estimated_size: usize);
    /// Encodes rows `start..end` of `vector` (`WriteVector`).
    fn write_vector(&mut self, out: &mut Vec<u8>, vector: &Vector, start: usize, end: usize) -> Result<()>;
    /// Completes the page (`FlushPageState`).
    fn flush_page(&mut self, out: &mut Vec<u8>) -> Result<()>;
    fn has_dictionary(&self) -> bool {
        false
    }
    fn dictionary_size(&self) -> usize {
        0
    }
    /// The dictionary page (`FlushDictionary`).
    fn flush_dictionary(&mut self, options: &WriterOptions) -> Result<DictionaryPage> {
        let _ = options;
        Err(Error::internal("This page does not have a dictionary"))
    }
}

/// The page state of a [`StandardWriter`] (`StandardWriterPageState`).
#[derive(Debug)]
enum PageEncoder {
    Plain,
    Dictionary {
        encoder: Box<RleBpEncoder>,
        bit_width: u8,
        written_value: bool,
    },
    DeltaBinaryPacked {
        encoder: Box<DbpEncoder>,
        initialized: bool,
    },
    DeltaLengthByteArray {
        encoder: DlbaEncoder,
        initialized: bool,
    },
    ByteStreamSplit {
        encoder: BssEncoder,
        initialized: bool,
    },
}

/// Visits the rows of `rows` that are valid.
#[inline]
fn for_each_valid(
    validity: &ValidityMask,
    rows: Range<usize>,
    mut visit: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    if validity.count_valid(rows.clone()) == rows.len() {
        return rows.into_iter().try_for_each(visit);
    }
    for row in rows {
        if validity.is_valid(row) {
            visit(row)?;
        }
    }
    Ok(())
}

/// `StandardColumnWriter<SRC, TGT, OP>`.
#[derive(Debug)]
pub struct StandardWriter<T: WriteType> {
    encoding: Encoding,
    key_bit_width: u8,
    dictionary: Dictionary<T>,
    stats: Option<T::Stats>,
    page: PageEncoder,
    /// Whether dictionary pages update the statistics per row (`STATS_PER_OCCURRENCE`, or the
    /// page index, which needs the bounds of every page).
    stats_per_occurrence: bool,
}

impl<T: WriteType> StandardWriter<T>
where
    T::Key: std::fmt::Debug,
    T::Stats: std::fmt::Debug,
{
    pub fn new() -> Self {
        Self {
            encoding: Encoding::PLAIN,
            key_bit_width: 0,
            dictionary: Dictionary::new(0, 0),
            stats: None,
            page: PageEncoder::Plain,
            stats_per_occurrence: T::STATS_PER_OCCURRENCE,
        }
    }

    fn update_stats(&mut self, src: T::Src<'_>) -> Result<()> {
        if let Some(stats) = &mut self.stats {
            T::update_stats(stats, src)?;
        }
        Ok(())
    }
}

impl<T: WriteType> ValueWriter for StandardWriter<T>
where
    T::Key: std::fmt::Debug,
    T::Stats: std::fmt::Debug,
{
    fn parquet_type(&self) -> Type {
        T::PARQUET_TYPE
    }

    fn begin_row_group(&mut self, num_rows: usize, options: &WriterOptions) {
        let maximum_size = options.dictionary_size_limit.unwrap_or(num_rows / 5);
        self.dictionary = Dictionary::new(maximum_size, options.string_dictionary_page_size_limit);
        self.encoding = match options.version {
            ParquetVersion::V1 => Encoding::PLAIN_DICTIONARY,
            ParquetVersion::V2 => Encoding::RLE_DICTIONARY,
        };
        self.key_bit_width = 0;
        self.stats_per_occurrence = T::STATS_PER_OCCURRENCE || options.write_page_index;
    }

    fn has_analyze(&self) -> bool {
        true
    }

    fn analyze(
        &mut self,
        vector: &Vector,
        parent: Option<&super::column::Levels>,
        levels_len: usize,
        count: usize,
    ) -> Result<()> {
        if self.dictionary.is_full() {
            return Ok(());
        }
        // The entries that hold no value of this column are not in the vector.
        let rows = parent
            .and_then(|parent| parent.is_empty.get(levels_len..))
            .filter(|is_empty| !is_empty.is_empty())
            .map_or(count, |is_empty| {
                is_empty.iter().filter(|&&is_empty| is_empty == 0).count()
            });
        let batch = T::batch(vector);
        let validity = vector.validity();
        if validity.count_valid(0..rows) == rows {
            return self.dictionary.insert_rows(batch, 0..rows);
        }
        self.dictionary
            .insert_rows(batch, (0..rows).filter(|&row| validity.is_valid(row)))
    }

    fn finalize_analyze(&mut self, options: &WriterOptions) {
        if self.dictionary.len() == 0 || self.dictionary.is_full() {
            self.dictionary.reset();
            self.encoding = match options.version {
                ParquetVersion::V1 => Encoding::PLAIN,
                ParquetVersion::V2 => match T::FALLBACK {
                    FallbackEncoding::Plain => Encoding::PLAIN,
                    FallbackEncoding::DeltaBinaryPacked => Encoding::DELTA_BINARY_PACKED,
                    FallbackEncoding::DeltaLengthByteArray => Encoding::DELTA_LENGTH_BYTE_ARRAY,
                    FallbackEncoding::ByteStreamSplit => Encoding::BYTE_STREAM_SPLIT,
                },
            };
        } else {
            self.key_bit_width = bit_width_from_value_count(self.dictionary.len() as u64);
        }
    }

    fn encoding(&self) -> Encoding {
        self.encoding
    }

    fn init_stats(&mut self) {
        self.stats = T::HAS_STATISTICS.then(T::new_stats);
    }

    fn stats(&self) -> Option<&dyn WriterStatistics> {
        self.stats.as_ref().map(|stats| stats as &dyn WriterStatistics)
    }

    fn row_size(&self, vector: &Vector, row: usize) -> usize {
        if self.has_dictionary() {
            usize::from(self.key_bit_width).div_ceil(8)
        } else {
            T::row_size(T::get(T::batch(vector), row))
        }
    }

    fn rows_size(&self, vector: &Vector, count: usize) -> usize {
        let validity = vector.validity();
        if self.has_dictionary() || T::is_constant_size() {
            return validity.count_valid(0..count) * self.row_size(vector, 0);
        }
        let batch = T::batch(vector);
        (0..count)
            .filter(|&row| validity.is_valid(row))
            .map(|row| T::row_size(T::get(batch, row)))
            .sum()
    }

    fn begin_page(&mut self, value_count: usize, estimated_size: usize) {
        self.page = match self.encoding {
            Encoding::PLAIN_DICTIONARY | Encoding::RLE_DICTIONARY => {
                let bit_width = bit_width_from_value_count(self.dictionary.len() as u64);
                PageEncoder::Dictionary {
                    encoder: Box::new(RleBpEncoder::new(bit_width)),
                    bit_width,
                    written_value: false,
                }
            }
            Encoding::DELTA_BINARY_PACKED => PageEncoder::DeltaBinaryPacked {
                encoder: Box::new(DbpEncoder::new(value_count as u64)),
                initialized: false,
            },
            Encoding::DELTA_LENGTH_BYTE_ARRAY => PageEncoder::DeltaLengthByteArray {
                encoder: DlbaEncoder::new(value_count as u64, estimated_size),
                initialized: false,
            },
            Encoding::BYTE_STREAM_SPLIT => {
                let width = match T::PARQUET_TYPE {
                    Type::FLOAT | Type::INT32 => 4,
                    _ => 8,
                };
                PageEncoder::ByteStreamSplit {
                    encoder: BssEncoder::new(value_count, width),
                    initialized: false,
                }
            }
            _ => PageEncoder::Plain,
        };
    }

    fn write_vector(&mut self, out: &mut Vec<u8>, vector: &Vector, start: usize, end: usize) -> Result<()> {
        let validity = vector.validity().clone();
        let valid = validity.count_valid(start..end);
        if valid == 0 {
            return Ok(());
        }
        let all_valid = valid == end - start;
        let batch = T::batch(vector);
        let mut page = std::mem::replace(&mut self.page, PageEncoder::Plain);
        let result = (|| -> Result<()> {
            match &mut page {
                PageEncoder::Dictionary {
                    encoder,
                    bit_width,
                    written_value,
                } => {
                    // There is a value, as the vector has a valid row.
                    if !*written_value {
                        out.push(*bit_width);
                        encoder.begin_write();
                        *written_value = true;
                    }
                    if self.stats_per_occurrence {
                        for_each_valid(&validity, start..end, |row| self.update_stats(T::get(batch, row)))?;
                    }
                    let lookup = self.dictionary.lookup();
                    let write = |indexes: &[u32]| encoder.write_values(out, indexes);
                    if all_valid {
                        lookup.visit_indexes(batch, start..end, write)?;
                    } else {
                        let rows = (start..end).filter(|&row| validity.is_valid(row));
                        lookup.visit_indexes(batch, rows, write)?;
                    }
                }
                PageEncoder::DeltaBinaryPacked { encoder, initialized } => {
                    for row in start..end {
                        if !validity.is_valid(row) {
                            continue;
                        }
                        let src = T::get(batch, row);
                        self.update_stats(src)?;
                        let value = T::delta_value(src)?;
                        if *initialized {
                            encoder.write_value(out, value);
                        } else {
                            encoder.begin_write(out, value);
                            *initialized = true;
                        }
                    }
                }
                PageEncoder::DeltaLengthByteArray { encoder, initialized } => {
                    for row in start..end {
                        if !validity.is_valid(row) {
                            continue;
                        }
                        let src = T::get(batch, row);
                        self.update_stats(src)?;
                        let bytes = T::string_bytes(src)
                            .ok_or_else(|| Error::internal("DlbaEncoder should only be used with strings"))?;
                        if *initialized {
                            encoder.write_value(out, bytes);
                        } else {
                            encoder.begin_write(out, bytes);
                            *initialized = true;
                        }
                    }
                }
                PageEncoder::ByteStreamSplit { encoder, initialized } => {
                    if !*initialized {
                        encoder.begin_write();
                        *initialized = true;
                    }
                    let mut bytes = Vec::with_capacity(8);
                    for row in start..end {
                        if !validity.is_valid(row) {
                            continue;
                        }
                        let src = T::get(batch, row);
                        self.update_stats(src)?;
                        bytes.clear();
                        T::write_plain(src, &mut bytes)?;
                        encoder.write_value(&bytes);
                    }
                }
                PageEncoder::Plain if all_valid => {
                    T::write_plain_rows(batch, start..end, self.stats.as_mut(), out)?;
                }
                PageEncoder::Plain => {
                    for row in start..end {
                        if !validity.is_valid(row) {
                            continue;
                        }
                        let src = T::get(batch, row);
                        self.update_stats(src)?;
                        T::write_plain(src, out)?;
                    }
                }
            }
            Ok(())
        })();
        self.page = page;
        result
    }

    fn flush_page(&mut self, out: &mut Vec<u8>) -> Result<()> {
        match &mut self.page {
            PageEncoder::DeltaBinaryPacked { encoder, initialized } => {
                if !*initialized {
                    encoder.begin_write(out, 0);
                }
                encoder.finish_write(out);
            }
            PageEncoder::Dictionary {
                encoder,
                bit_width,
                written_value,
            } => {
                if *written_value {
                    encoder.finish_write(out);
                } else {
                    // Only NULLs: just the bit width.
                    out.push(*bit_width);
                }
            }
            PageEncoder::DeltaLengthByteArray { encoder, initialized } => {
                if !*initialized {
                    encoder.begin_write(out, b"");
                }
                encoder.finish_write(out);
            }
            PageEncoder::ByteStreamSplit { encoder, initialized } => {
                if !*initialized {
                    encoder.begin_write();
                }
                encoder.finish_write(out);
            }
            PageEncoder::Plain => {}
        }
        Ok(())
    }

    fn has_dictionary(&self) -> bool {
        matches!(
            self.encoding,
            Encoding::RLE_DICTIONARY | Encoding::PLAIN_DICTIONARY
        )
    }

    fn dictionary_size(&self) -> usize {
        self.dictionary.len()
    }

    fn flush_dictionary(&mut self, options: &WriterOptions) -> Result<DictionaryPage> {
        let bloom_filter = options.enable_bloom_filters.then(|| -> Result<_> {
            let mut filter = BloomFilter::new(
                self.dictionary.len() * T::BLOOM_ENTRIES_PER_VALUE,
                options.bloom_filter_false_positive_ratio,
            );
            self.dictionary.for_each(|src| {
                filter.insert(T::hash(src)?);
                if let Some(hash) = T::extra_hash(src) {
                    filter.insert(hash);
                }
                Ok(())
            })?;
            Ok(filter)
        });
        // The dictionary values make the statistics, unless every row updated them or the
        // chunk statistics are the merged page statistics (page index).
        if !self.stats_per_occurrence
            && let Some(stats) = &mut self.stats
        {
            self.dictionary.for_each(|src| T::update_stats(stats, src))?;
        }
        Ok(DictionaryPage {
            page: self.dictionary.take_target(),
            count: self.dictionary.len(),
            bloom_filter: bloom_filter.transpose()?,
        })
    }
}

/// `BooleanColumnWriter`: bit-packed booleans.
#[derive(Debug, Default)]
pub struct BooleanWriter {
    stats: BooleanStatistics,
    byte: u8,
    byte_position: u8,
}

impl ValueWriter for BooleanWriter {
    fn parquet_type(&self) -> Type {
        Type::BOOLEAN
    }
    fn begin_row_group(&mut self, _: usize, _: &WriterOptions) {}
    fn encoding(&self) -> Encoding {
        Encoding::PLAIN
    }
    fn init_stats(&mut self) {
        self.stats = BooleanStatistics::default();
    }
    fn stats(&self) -> Option<&dyn WriterStatistics> {
        Some(&self.stats)
    }
    fn row_size(&self, _: &Vector, _: usize) -> usize {
        1
    }
    fn begin_page(&mut self, _: usize, _: usize) {
        self.byte = 0;
        self.byte_position = 0;
    }
    fn write_vector(&mut self, out: &mut Vec<u8>, vector: &Vector, start: usize, end: usize) -> Result<()> {
        let validity = vector.validity();
        for (row, &value) in vector.values::<bool>().iter().enumerate().take(end).skip(start) {
            if !validity.is_valid(row) {
                continue;
            }
            self.stats.max |= value;
            self.stats.min &= value;
            self.byte |= u8::from(value) << self.byte_position;
            self.byte_position += 1;
            if self.byte_position == 8 {
                out.push(self.byte);
                self.byte = 0;
                self.byte_position = 0;
            }
        }
        Ok(())
    }
    fn flush_page(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if self.byte_position > 0 {
            out.push(self.byte);
            self.byte = 0;
            self.byte_position = 0;
        }
        Ok(())
    }
}

/// `FixedDecimalColumnWriter`: 128-bit decimals as 16 big-endian bytes.
#[derive(Debug, Default)]
pub struct FixedDecimalWriter {
    stats: DecimalStatistics,
}

impl ValueWriter for FixedDecimalWriter {
    fn parquet_type(&self) -> Type {
        Type::FIXED_LEN_BYTE_ARRAY
    }
    fn begin_row_group(&mut self, _: usize, _: &WriterOptions) {}
    fn encoding(&self) -> Encoding {
        Encoding::PLAIN
    }
    fn init_stats(&mut self) {
        self.stats = DecimalStatistics::default();
    }
    fn stats(&self) -> Option<&dyn WriterStatistics> {
        Some(&self.stats)
    }
    fn row_size(&self, _: &Vector, _: usize) -> usize {
        16
    }
    fn begin_page(&mut self, _: usize, _: usize) {}
    fn write_vector(&mut self, out: &mut Vec<u8>, vector: &Vector, start: usize, end: usize) -> Result<()> {
        let validity = vector.validity();
        for (row, &value) in vector.values::<i128>().iter().enumerate().take(end).skip(start) {
            if !validity.is_valid(row) {
                continue;
            }
            self.stats.min = self.stats.min.min(value);
            self.stats.max = self.stats.max.max(value);
            out.extend_from_slice(&decimal_to_bytes(value));
        }
        Ok(())
    }
    fn flush_page(&mut self, _: &mut Vec<u8>) -> Result<()> {
        Ok(())
    }
}

/// `EnumColumnWriter`: the enum's index, with the enum values as dictionary.
#[derive(Debug)]
pub struct EnumWriter {
    values: Vec<roastedduck_common::ByteString>,
    /// Which enum values the row group holds (`EnumColumnWriterState::seen_enum`).
    seen: Vec<bool>,
    bit_width: u8,
    stats: StringStatistics,
    encoder: RleBpEncoder,
    written_value: bool,
}

impl EnumWriter {
    pub fn new(values: Vec<roastedduck_common::ByteString>) -> Self {
        let bit_width = bit_width_from_value_count(values.len() as u64);
        Self {
            seen: vec![false; values.len()],
            values,
            bit_width,
            stats: StringStatistics::default(),
            encoder: RleBpEncoder::new(bit_width),
            written_value: false,
        }
    }

    fn write_indexes<T: Copy + Eq + Into<u32>>(
        &mut self,
        out: &mut Vec<u8>,
        indexes: &[T],
        validity: &ValidityMask,
        start: usize,
    ) {
        let mut mark_seen = |index: T| {
            if let Some(seen) = self.seen.get_mut(index.into() as usize) {
                *seen = true;
            }
        };
        if validity.count_valid(start..start + indexes.len()) == indexes.len() {
            indexes.iter().copied().for_each(mark_seen);
            self.encoder.write_values(out, indexes);
            return;
        }
        for (row, &index) in indexes.iter().enumerate() {
            if validity.is_valid(start + row) {
                mark_seen(index);
                self.encoder.write_value(out, index.into());
            }
        }
    }
}

impl ValueWriter for EnumWriter {
    fn parquet_type(&self) -> Type {
        Type::BYTE_ARRAY
    }
    fn begin_row_group(&mut self, _: usize, _: &WriterOptions) {
        self.seen.fill(false);
    }
    fn encoding(&self) -> Encoding {
        Encoding::RLE_DICTIONARY
    }
    fn init_stats(&mut self) {
        self.stats = StringStatistics::new(false);
        self.stats.inexact = true;
    }
    fn stats(&self) -> Option<&dyn WriterStatistics> {
        Some(&self.stats)
    }
    fn row_size(&self, _: &Vector, _: usize) -> usize {
        usize::from(self.bit_width).div_ceil(8)
    }
    fn begin_page(&mut self, _: usize, _: usize) {
        self.encoder = RleBpEncoder::new(self.bit_width);
        self.written_value = false;
    }
    fn write_vector(&mut self, out: &mut Vec<u8>, vector: &Vector, start: usize, end: usize) -> Result<()> {
        use roastedduck_types::PhysicalType as P;
        let validity = vector.validity();
        if validity.count_valid(start..end) == 0 {
            return Ok(());
        }
        if !self.written_value {
            out.push(self.bit_width);
            self.encoder.begin_write();
            self.written_value = true;
        }
        match vector.logical_type().physical_type() {
            P::UInt8 => self.write_indexes(out, &vector.values::<u8>()[start..end], validity, start),
            P::UInt16 => self.write_indexes(out, &vector.values::<u16>()[start..end], validity, start),
            P::UInt32 => self.write_indexes(out, &vector.values::<u32>()[start..end], validity, start),
            _ => return Err(Error::internal("Unsupported internal enum type")),
        }
        Ok(())
    }
    fn flush_page(&mut self, out: &mut Vec<u8>) -> Result<()> {
        if self.written_value {
            self.encoder.finish_write(out);
        } else {
            out.push(self.bit_width);
        }
        Ok(())
    }
    fn has_dictionary(&self) -> bool {
        true
    }
    fn dictionary_size(&self) -> usize {
        // The distinct values written (`EnumColumnWriter::DictionarySize`).
        self.seen.iter().filter(|&&seen| seen).count()
    }
    fn flush_dictionary(&mut self, _: &WriterOptions) -> Result<DictionaryPage> {
        // Only the values the row group holds count for the statistics; the others are
        // written as empty strings, keeping the indexes.
        let mut page = Vec::new();
        for (value, &seen) in self.values.iter().zip(&self.seen) {
            if seen {
                self.stats.update(value.as_bytes());
                page.extend_from_slice(&(value.len() as u32).to_le_bytes());
                page.extend_from_slice(value.as_bytes());
            } else {
                page.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        Ok(DictionaryPage {
            page,
            count: self.values.len(),
            bloom_filter: None,
        })
    }
}

/// Makes nested vectors flat all the way down, as the writers index slots directly.
pub fn deep_flatten(vector: &Vector, count: usize) -> Result<Vector> {
    if vector.kind() == VectorKind::Flat && children_flat(vector) {
        return Ok(vector.clone());
    }
    let mut flat = Vector::flat(vector.logical_type().clone(), count.max(1));
    roastedduck_types::vector_ops::copy_rows(vector, 0, count, &mut flat, 0)?;
    Ok(flat)
}

fn children_flat(vector: &Vector) -> bool {
    if let Some(children) = vector.struct_children() {
        return children
            .iter()
            .all(|child| child.kind() == VectorKind::Flat && children_flat(child));
    }
    if let Some((child, _)) = vector.list_child() {
        return child.kind() == VectorKind::Flat && children_flat(child);
    }
    if let Some(child) = vector.array_child() {
        return child.kind() == VectorKind::Flat && children_flat(child);
    }
    true
}

/// Hashes a value the way the writer's bloom filters do.
pub fn hash_bytes(bytes: &[u8]) -> u64 {
    xxhash64(bytes)
}
