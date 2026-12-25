use std::ops::Range;
use std::sync::Arc;

/// Per-row NULL bitmap; a set bit means "valid". `None` means every row is valid.
///
/// Same bit layout as DuckDB's `ValidityMask` (64-bit words, LSB first), which is also
/// the on-disk and C API layout.
#[derive(Clone, Debug, Default)]
pub struct ValidityMask {
    words: Option<Arc<Vec<u64>>>,
}

impl ValidityMask {
    pub const fn all_valid() -> Self {
        Self { words: None }
    }

    pub fn is_all_valid(&self) -> bool {
        self.words.is_none()
    }

    #[inline]
    pub fn is_valid(&self, row: usize) -> bool {
        match &self.words {
            None => true,
            // Rows past the materialised words were never invalidated.
            Some(words) => words.get(row / 64).is_none_or(|word| word >> (row % 64) & 1 == 1),
        }
    }

    /// The number of valid rows in `rows`.
    pub fn count_valid(&self, rows: Range<usize>) -> usize {
        let Range { start, end } = rows;
        if start >= end {
            return 0;
        }
        let Some(words) = &self.words else {
            return end - start;
        };
        let (first, last) = (start / 64, (end - 1) / 64);
        let mut count = 0;
        for index in first..=last {
            let mut word = words.get(index).copied().unwrap_or(u64::MAX);
            if index == first {
                word &= u64::MAX << (start % 64);
            }
            if index == last {
                word &= u64::MAX >> (63 - (end - 1) % 64);
            }
            count += word.count_ones() as usize;
        }
        count
    }

    /// A mask with the first `count` rows NULL.
    pub fn all_invalid(count: usize) -> Self {
        Self::from_words(vec![0; count.div_ceil(64)])
    }

    pub fn set_invalid(&mut self, row: usize, capacity: usize) {
        let words = self
            .words
            .get_or_insert_with(|| Arc::new(vec![u64::MAX; capacity.div_ceil(64)]));
        let words = Arc::make_mut(words);
        if words.len() <= row / 64 {
            words.resize(row / 64 + 1, u64::MAX);
        }
        words[row / 64] &= !(1 << (row % 64));
    }

    /// [`Self::set_invalid`] of several rows, with one check for shared words for all of them.
    pub fn set_all_invalid(&mut self, rows: impl IntoIterator<Item = usize>, capacity: usize) {
        let mut rows = rows.into_iter().peekable();
        if rows.peek().is_none() {
            return;
        }
        let words = self
            .words
            .get_or_insert_with(|| Arc::new(vec![u64::MAX; capacity.div_ceil(64)]));
        let words = Arc::make_mut(words);
        for row in rows {
            if words.len() <= row / 64 {
                words.resize(row / 64 + 1, u64::MAX);
            }
            words[row / 64] &= !(1 << (row % 64));
        }
    }

    /// Makes the rows NULL whose bit is set in `nulls`, which starts at `row`. They must share a
    /// word of the mask.
    pub fn set_word_invalid(&mut self, row: usize, nulls: u64, capacity: usize) {
        debug_assert!(nulls.leading_zeros() as usize >= row % 64);
        let words = self.ensure_writable(capacity.max(row + 1));
        words[row / 64] &= !(nulls << (row % 64));
    }

    /// The validity of the 64 rows from `row` on, the first in the lowest bit.
    #[inline]
    pub fn word_from(&self, row: usize) -> u64 {
        let Some(words) = &self.words else {
            return u64::MAX;
        };
        let word = |index| words.get(index).copied().unwrap_or(u64::MAX);
        let (index, shift) = (row / 64, row % 64);
        if shift == 0 {
            word(index)
        } else {
            word(index) >> shift | word(index + 1) << (64 - shift)
        }
    }

    /// Takes over the validity of the rows `rows` of `source`, for as many rows from `start` on.
    /// `capacity` is the number of rows this mask is for.
    pub fn copy_rows(&mut self, source: &Self, rows: Range<usize>, start: usize, capacity: usize) {
        if source.is_all_valid() && self.is_all_valid() {
            return;
        }
        let words = self.ensure_writable(capacity.max(start + rows.len()));
        let mut copied = 0;
        while copied < rows.len() {
            let target = start + copied;
            let shift = target % 64;
            let count = (64 - shift).min(rows.len() - copied);
            let bits = u64::MAX >> (64 - count) << shift;
            let valid = source.word_from(rows.start + copied) << shift;
            let word = &mut words[target / 64];
            *word = *word & !bits | valid & bits;
            copied += count;
        }
    }

    pub fn set_valid(&mut self, row: usize) {
        if let Some(words) = &mut self.words
            && words.len() > row / 64
        {
            Arc::make_mut(words)[row / 64] |= 1 << (row % 64);
        }
    }

    /// Sets row `row` to `valid`.
    pub fn set(&mut self, row: usize, valid: bool, capacity: usize) {
        if valid {
            self.set_valid(row);
        } else {
            self.set_invalid(row, capacity);
        }
    }

    /// Builds a mask from raw words (bit set = valid).
    pub fn from_words(words: Vec<u64>) -> Self {
        Self {
            words: Some(Arc::new(words)),
        }
    }

    /// Raw words, if any row is NULL.
    pub fn words(&self) -> Option<&[u64]> {
        self.words.as_deref().map(Vec::as_slice)
    }

    /// The materialised words for writing, covering at least `capacity` rows (new rows
    /// valid), or `None` while no words exist (DuckDB's `ValidityMask::GetData`). Shared
    /// words are copied first, so writes affect this mask only.
    pub fn writable_words(&mut self, capacity: usize) -> Option<&mut [u64]> {
        let words = Arc::make_mut(self.words.as_mut()?);
        if words.len() < capacity.div_ceil(64) {
            words.resize(capacity.div_ceil(64), u64::MAX);
        }
        Some(words)
    }

    /// Materialises the words, all valid, for `capacity` rows (DuckDB's
    /// `ValidityMask::EnsureWritable`).
    pub fn ensure_writable(&mut self, capacity: usize) -> &mut [u64] {
        let words = Arc::make_mut(
            self.words
                .get_or_insert_with(|| Arc::new(vec![u64::MAX; capacity.div_ceil(64)])),
        );
        if words.len() < capacity.div_ceil(64) {
            words.resize(capacity.div_ceil(64), u64::MAX);
        }
        words
    }
}

/// Collects the NULL rows of a vector that is built row by row.
#[derive(Debug, Default)]
pub(crate) struct NullRows {
    /// The words of the mask up to the last NULL row.
    words: Vec<u64>,
}

impl NullRows {
    /// Makes row `row`, which is not before the last one, NULL.
    #[inline]
    pub(crate) fn push(&mut self, row: usize) {
        if self.words.len() <= row / 64 {
            self.words.resize(row / 64 + 1, u64::MAX);
        }
        self.words[row / 64] &= !(1 << (row % 64));
    }

    pub(crate) fn finish(self) -> ValidityMask {
        if self.words.is_empty() {
            ValidityMask::all_valid()
        } else {
            ValidityMask::from_words(self.words)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ValidityMask;

    #[test]
    fn a_word_of_nulls_is_the_same_as_its_rows_one_by_one() {
        for (row, nulls) in [(0, u64::MAX), (3, 0b1011), (64, 1), (127, 1), (200, 0)] {
            let (mut by_word, mut by_row) = (ValidityMask::all_valid(), ValidityMask::all_valid());
            by_word.set_word_invalid(row, nulls, 256);
            for bit in (0..64).filter(|bit| nulls >> bit & 1 == 1) {
                by_row.set_invalid(row + bit, 256);
            }
            for row in 0..256 {
                assert_eq!(by_word.is_valid(row), by_row.is_valid(row), "row {row}");
            }
        }
    }

    #[test]
    fn count_valid_matches_row_checks() {
        // Two words of rows; rows past them are valid.
        let mask = ValidityMask::from_words(vec![0xF0F0_1234_5678_9ABD, 0x8000_0000_0000_0001]);
        for start in 0..200 {
            for end in start..200 {
                let expected = (start..end).filter(|&row| mask.is_valid(row)).count();
                assert_eq!(mask.count_valid(start..end), expected, "{start}..{end}");
            }
        }
        assert_eq!(ValidityMask::all_valid().count_valid(3..70), 67);
        assert_eq!(mask.count_valid(9..9), 0);
    }

    #[test]
    fn rows_become_invalid_past_the_capacity() {
        // A STRUCT without fields has rows but no capacity.
        let mut mask = ValidityMask::all_valid();
        mask.set_all_invalid([1, 130], 0);
        assert!(mask.is_valid(0) && !mask.is_valid(1) && !mask.is_valid(130));
    }

    #[test]
    fn copied_rows_are_as_valid_as_their_source() {
        let source = ValidityMask::from_words(vec![0xF0F0_1234_5678_9ABD, 0x8000_0000_0000_0001]);
        for (start, count, target) in [
            (0, 200, 0),
            (3, 1, 63),
            (60, 70, 5),
            (1, 64, 64),
            (130, 20, 10),
            (0, 0, 9),
        ] {
            let before = ValidityMask::from_words(vec![0x5555_5555_5555_5555; 5]);
            let mut mask = before.clone();
            mask.copy_rows(&source, start..start + count, target, 320);
            for row in 0..320 {
                let expected = if (target..target + count).contains(&row) {
                    source.is_valid(start + row - target)
                } else {
                    before.is_valid(row)
                };
                assert_eq!(
                    mask.is_valid(row),
                    expected,
                    "row {row} of {start}, {count}, {target}"
                );
            }
        }
    }
}
