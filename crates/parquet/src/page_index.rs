//! The Parquet page index (DuckDB's `parquet_page_index.cpp`): the `ColumnIndex` (page
//! bounds and NULL counts) and `OffsetIndex` (page locations) of column chunks, see
//! <https://parquet.apache.org/docs/file-format/pageindex/>.

use roastedduck_common::{Error, Result};

use roastedduck_function::cast::CastFunctionSet;
use roastedduck_function::caching_file_system::CachedRead;
use roastedduck_storage::TableFilter;
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult};

use crate::file::ParquetFile;
use crate::schema::ColumnSchema;
use crate::thrift::{ColumnChunk, ColumnIndex, CompactReader, OffsetIndex, Statistics, ThriftValue};

/// A range of rows `[begin, end)` of a row group that may still contain matching rows
/// (`ParquetPageRowRange`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageRowRange {
    pub begin: u64,
    pub end: u64,
}

/// The page index of the column chunks of one row group that a scan uses
/// (`ParquetRowGroupPageIndex`).
#[derive(Debug, Default)]
pub struct RowGroupPageIndex {
    /// The `OffsetIndex` per column chunk of the row group (`None` for chunks without one).
    pub offset_indexes: Vec<Option<OffsetIndex>>,
    /// The value count of each column chunk (`meta_data.num_values`).
    pub chunk_rows: Vec<u64>,
    /// The rows of the row group that may match the filters, sorted and non-overlapping.
    pub row_ranges: Vec<PageRowRange>,
}

impl RowGroupPageIndex {
    pub fn has_offset_index(&self, column_chunk: usize) -> bool {
        self.offset_index(column_chunk).is_some()
    }

    pub fn offset_index(&self, column_chunk: usize) -> Option<&OffsetIndex> {
        self.offset_indexes.get(column_chunk).and_then(Option::as_ref)
    }

    pub fn chunk_rows(&self, column_chunk: usize) -> u64 {
        self.chunk_rows.get(column_chunk).copied().unwrap_or(0)
    }
}

/// `ParquetPageIndexUtils::HasColumnIndex`.
pub fn has_column_index(chunk: &ColumnChunk) -> bool {
    matches!(
        (chunk.column_index_offset, chunk.column_index_length),
        (Some(offset), Some(length)) if offset > 0 && length > 0
    )
}

/// `ParquetPageIndexUtils::HasOffsetIndex`.
pub fn has_offset_index(chunk: &ColumnChunk) -> bool {
    matches!(
        (chunk.offset_index_offset, chunk.offset_index_length),
        (Some(offset), Some(length)) if offset > 0 && length > 0
    )
}

/// `ValidateIndexLocation`.
fn validate_index_location(file_size: u64, offset: i64, length: i32, index_name: &str) -> Result<()> {
    let outside = offset < 0
        || length <= 0
        || (offset as u64).saturating_add(u64::from(length.unsigned_abs())) > file_size;
    if outside {
        return Err(Error::invalid_input(format!(
            "Parquet file is corrupt: {index_name} at offset {offset} with length {length} lies outside the file"
        )));
    }
    Ok(())
}

/// The bytes of a range of the file read once (`ThriftFileTransport::Prefetch`): the
/// indexes of a row group lie next to each other.
#[derive(Debug)]
pub struct IndexBuffer {
    begin: u64,
    bytes: CachedRead,
}

impl IndexBuffer {
    /// Reads `[begin, end)` of `file`.
    pub fn read(file: &ParquetFile, begin: u64, end: u64) -> Result<Self> {
        if end < begin || end > file.size() {
            return Err(Error::invalid_input("Parquet page index is outside the file"));
        }
        Ok(Self { begin, bytes: file.read_cached(begin, end - begin)? })
    }

    /// Decodes the structure at `offset`. Like the C++ transport, a structure that runs
    /// past the prefetched range is read on from the file.
    fn decode<T: ThriftValue>(&self, file: &ParquetFile, offset: u64) -> Result<T> {
        if let Some(start) = offset
            .checked_sub(self.begin)
            .and_then(|start| usize::try_from(start).ok())
            .filter(|&start| start <= self.bytes.bytes().len())
        {
            let mut reader = CompactReader::new(&self.bytes.bytes()[start..]);
            if let Ok(value) = T::read(&mut reader) {
                return Ok(value);
            }
        }
        let rest = usize::try_from(file.size().saturating_sub(offset))
            .map_err(|_| Error::invalid_input("Parquet page index is too large"))?;
        let bytes = file.read_range(offset, rest)?;
        T::read(&mut CompactReader::new(&bytes))
    }
}

/// `ParquetPageIndexUtils::ReadColumnIndex`.
pub fn read_column_index(file: &ParquetFile, buffer: &IndexBuffer, chunk: &ColumnChunk) -> Result<ColumnIndex> {
    let (offset, length) = (
        chunk.column_index_offset.unwrap_or(0),
        chunk.column_index_length.unwrap_or(0),
    );
    validate_index_location(file.size(), offset, length, "ColumnIndex")?;
    buffer.decode(file, offset as u64)
}

/// `ParquetPageIndexUtils::ReadOffsetIndex`.
pub fn read_offset_index(file: &ParquetFile, buffer: &IndexBuffer, chunk: &ColumnChunk) -> Result<OffsetIndex> {
    let (offset, length) = (
        chunk.offset_index_offset.unwrap_or(0),
        chunk.offset_index_length.unwrap_or(0),
    );
    validate_index_location(file.size(), offset, length, "OffsetIndex")?;
    buffer.decode(file, offset as u64)
}

/// The byte range `[begin, end)` holding the indexes of a row group's `columns` (`end`
/// is 0 without any index).
pub fn index_range(columns: &[ColumnChunk]) -> (u64, u64) {
    let mut begin = u64::MAX;
    let mut end = 0u64;
    for column in columns {
        if has_column_index(column) {
            let offset = column.column_index_offset.unwrap_or(0) as u64;
            begin = begin.min(offset);
            end = end.max(offset + u64::from(column.column_index_length.unwrap_or(0).unsigned_abs()));
        }
        if has_offset_index(column) {
            let offset = column.offset_index_offset.unwrap_or(0) as u64;
            begin = begin.min(offset);
            end = end.max(offset + u64::from(column.offset_index_length.unwrap_or(0).unsigned_abs()));
        }
    }
    (begin, end)
}

/// `ParquetPageIndexUtils::OffsetIndexIsValid`: consecutive pages that start at the first
/// row and lie inside the byte range of their own column chunk.
pub fn offset_index_is_valid(
    offset_index: &OffsetIndex,
    row_group_num_rows: u64,
    file_size: u64,
    chunk: &ColumnChunk,
) -> bool {
    let locations = &offset_index.page_locations;
    let Some(meta) = &chunk.meta_data else {
        return false;
    };
    if locations.first().is_none_or(|first| first.first_row_index != 0) {
        return false;
    }
    let mut chunk_begin = meta.data_page_offset;
    if let Some(dictionary) = meta.dictionary_page_offset
        && dictionary >= 4
    {
        chunk_begin = chunk_begin.min(dictionary);
    }
    if chunk_begin < 0 || meta.total_compressed_size < 0 {
        return false;
    }
    let chunk_begin = chunk_begin as u64;
    let chunk_end = chunk_begin.saturating_add(meta.total_compressed_size as u64);
    for (page_index, location) in locations.iter().enumerate() {
        if location.offset <= 0 || location.compressed_page_size <= 0 || location.first_row_index < 0 {
            return false;
        }
        let offset = location.offset as u64;
        let end = offset.saturating_add(location.compressed_page_size as u64);
        if end > file_size || offset < chunk_begin || end > chunk_end {
            return false;
        }
        if location.first_row_index as u64 >= row_group_num_rows {
            return false;
        }
        if page_index > 0 {
            // Pages are stored in row order: both the rows and the bytes increase.
            let previous = &locations[page_index - 1];
            if location.first_row_index <= previous.first_row_index {
                return false;
            }
            if offset < (previous.offset as u64).saturating_add(previous.compressed_page_size as u64) {
                return false;
            }
        }
    }
    true
}

/// `ParquetPageIndexUtils::ColumnIndexIsValid`.
pub fn column_index_is_valid(column_index: &ColumnIndex, page_count: usize) -> bool {
    column_index.null_pages.len() == page_count
        && column_index.min_values.len() == page_count
        && column_index.max_values.len() == page_count
        && column_index
            .null_counts
            .as_ref()
            .is_none_or(|counts| counts.len() == page_count)
}

/// `ParquetPageIndexUtils::PageRowCount`.
pub fn page_row_count(offset_index: &OffsetIndex, page_index: usize, row_group_num_rows: u64) -> u64 {
    let locations = &offset_index.page_locations;
    let begin = locations[page_index].first_row_index as u64;
    let end = locations
        .get(page_index + 1)
        .map_or(row_group_num_rows, |next| next.first_row_index as u64);
    end - begin
}

/// `ParquetPageIndexUtils::FilterPages`: evaluates `filter` against the bounds of every
/// page; false for the pages that cannot match.
pub fn filter_pages(
    schema: &ColumnSchema,
    column_index: &ColumnIndex,
    filter: &TableFilter,
    repairs_invalid_utf8: bool,
    can_have_nan: bool,
    casts: &CastFunctionSet,
) -> Result<Vec<bool>> {
    let page_count = column_index.null_pages.len();
    let mut result = vec![true; page_count];
    let null_counts = column_index.null_counts.as_ref();
    for (page, may_match) in result.iter_mut().enumerate() {
        let stats = if column_index.null_pages[page] {
            // A page that holds only NULL values.
            let mut stats = BaseStatistics::create_unknown(schema.logical_type.clone());
            stats.set_validity(true, false);
            stats
        } else {
            // The bounds of a page are stored like those of a column chunk, but may be
            // truncated.
            let page_stats = Statistics {
                min_value: Some(column_index.min_values[page].clone()),
                max_value: Some(column_index.max_values[page].clone()),
                null_count: null_counts.map(|counts| counts[page]),
                ..Statistics::default()
            };
            let mut stats = crate::statistics::transform_parquet_statistics(
                &schema.logical_type,
                schema,
                &page_stats,
                repairs_invalid_utf8,
                can_have_nan,
                None,
                casts,
            )?;
            let no_nulls = null_counts.is_some_and(|counts| counts[page] == 0);
            stats.set_validity(!no_nulls, true);
            stats
        };
        if matches!(
            filter.check_statistics(&stats),
            FilterPropagateResult::FilterAlwaysFalse | FilterPropagateResult::FilterFalseOrNull
        ) {
            *may_match = false;
        }
    }
    Ok(result)
}

/// `ParquetPageIndexUtils::PagesToRowRanges`: the rows of the pages that may match.
pub fn pages_to_row_ranges(
    offset_index: &OffsetIndex,
    page_may_match: &[bool],
    row_group_num_rows: u64,
) -> Vec<PageRowRange> {
    let mut result: Vec<PageRowRange> = Vec::new();
    for (page_index, location) in offset_index.page_locations.iter().enumerate() {
        if !page_may_match[page_index] {
            continue;
        }
        let begin = location.first_row_index as u64;
        let end = begin + page_row_count(offset_index, page_index, row_group_num_rows);
        match result.last_mut() {
            // Consecutive pages form one range.
            Some(last) if last.end == begin => last.end = end,
            _ => result.push(PageRowRange { begin, end }),
        }
    }
    result
}

/// `ParquetPageIndexUtils::IntersectRowRanges` of two sorted range lists.
pub fn intersect_row_ranges(left: &[PageRowRange], right: &[PageRowRange]) -> Vec<PageRowRange> {
    let mut result = Vec::new();
    let (mut left_index, mut right_index) = (0, 0);
    while left_index < left.len() && right_index < right.len() {
        let (l, r) = (left[left_index], right[right_index]);
        let begin = l.begin.max(r.begin);
        let end = l.end.min(r.end);
        if begin < end {
            result.push(PageRowRange { begin, end });
        }
        // Advance the range that ends first.
        if l.end < r.end {
            left_index += 1;
        } else {
            right_index += 1;
        }
    }
    result
}

/// `ParquetPageIndexUtils::RowCount`.
pub fn row_count(ranges: &[PageRowRange]) -> u64 {
    ranges.iter().map(|range| range.end - range.begin).sum()
}

/// `ParquetPageIndexUtils::PageOverlapsRowRanges`: whether rows `[begin, end)` overlap
/// any of the sorted, non-overlapping `ranges`.
pub fn page_overlaps_row_ranges(ranges: &[PageRowRange], begin: u64, end: u64) -> bool {
    // The first range that ends after the page begins is the only one that can overlap.
    let index = ranges.partition_point(|range| range.end <= begin);
    ranges.get(index).is_some_and(|range| range.begin < end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(begin: u64, end: u64) -> PageRowRange {
        PageRowRange { begin, end }
    }

    #[test]
    fn intersects_and_overlaps() {
        let left = [range(0, 10), range(20, 30)];
        let right = [range(5, 25)];
        assert_eq!(intersect_row_ranges(&left, &right), vec![range(5, 10), range(20, 25)]);
        assert_eq!(row_count(&left), 20);
        assert!(page_overlaps_row_ranges(&left, 9, 12));
        assert!(!page_overlaps_row_ranges(&left, 10, 20));
        assert!(page_overlaps_row_ranges(&left, 15, 21));
        assert!(!page_overlaps_row_ranges(&left, 30, 40));
    }
}
