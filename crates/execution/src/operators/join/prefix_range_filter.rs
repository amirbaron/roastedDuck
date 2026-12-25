//! The prefix-range filter a hash join builds over its keys and pushes into its
//! probe-side scans (DuckDB 2.0.1's `PrefixRangeFilter`, `PrefixRangeBitmap` and the
//! `IN PRF` table filter function in `table_filter_prefix_range_function.cpp`): a bitmap
//! over the key range `[min, min + span]`, one bit per bucket of `2^shift` keys. Integer
//! keys are mapped to their unsigned representation of the same width, strings to their
//! first four bytes as a big-endian integer (`GetPrefixIntegerComparable`).

use std::any::Any;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use roastedduck_common::{ByteString, Result};
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult, NumericValue, StatsData};
use roastedduck_storage::table_filter::ExpressionFilter;
use roastedduck_types::{LogicalType, PhysicalType, Sel, StringT, Vector, VectorKind};

const WORD_SHIFT: u32 = 6;
const WORD_MASK: u64 = 63;

/// The key representation of a prefix-range filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyKind {
    /// An integer of the physical type, `signed` or not, `bits` wide.
    Integer {
        physical: PhysicalType,
        signed: bool,
        bits: u32,
    },
    /// A string by its four-byte prefix.
    StringPrefix,
}

impl KeyKind {
    /// DuckDB's `PrefixRangeFilter::SupportedType`.
    fn of(ty: &LogicalType) -> Option<Self> {
        let physical = ty.physical_type();
        let (signed, bits) = match physical {
            PhysicalType::UInt8 => (false, 8),
            PhysicalType::UInt16 => (false, 16),
            PhysicalType::UInt32 => (false, 32),
            PhysicalType::UInt64 => (false, 64),
            PhysicalType::Int8 => (true, 8),
            PhysicalType::Int16 => (true, 16),
            PhysicalType::Int32 => (true, 32),
            PhysicalType::Int64 => (true, 64),
            PhysicalType::Varchar => return Some(Self::StringPrefix),
            _ => return None,
        };
        Some(Self::Integer {
            physical,
            signed,
            bits,
        })
    }

    /// The mask of the comparable's width: arithmetic on comparables wraps at it, like
    /// DuckDB's `MakeUnsigned<T>::type` arithmetic.
    const fn mask(self) -> u64 {
        match self {
            Self::Integer { bits: 64, .. } => u64::MAX,
            Self::Integer { bits, .. } => (1 << bits) - 1,
            Self::StringPrefix => u32::MAX as u64,
        }
    }

    /// An integer key as its comparable (`NumericConverter::Convert`, a plain cast to
    /// the unsigned type of the same width).
    #[allow(clippy::cast_sign_loss, reason = "the two's complement representation")]
    fn integer_comparable(self, value: i128) -> u64 {
        (value as u64) & self.mask()
    }
}

/// A string's first four bytes as a big-endian integer, zero padded
/// (`string_t::GetPrefixIntegerComparable`).
fn string_comparable(bytes: &[u8]) -> u64 {
    let mut prefix = [0u8; 4];
    let len = bytes.len().min(4);
    prefix[..len].copy_from_slice(&bytes[..len]);
    u64::from(u32::from_be_bytes(prefix))
}

/// The comparable of an upper string bound, padded with `0xFF` when shorter than the
/// prefix (`StringMaxComparable`).
fn string_max_comparable(bytes: &[u8]) -> u64 {
    if bytes.len() >= 4 {
        return string_comparable(bytes);
    }
    let mut prefix = [0xFFu8; 4];
    prefix[..bytes.len()].copy_from_slice(bytes);
    u64::from(u32::from_be_bytes(prefix))
}

/// A numeric statistic as a signed 128-bit integer.
fn numeric_i128(value: NumericValue) -> Option<i128> {
    Some(match value {
        NumericValue::I8(v) => v.into(),
        NumericValue::I16(v) => v.into(),
        NumericValue::I32(v) => v.into(),
        NumericValue::I64(v) => v.into(),
        NumericValue::U8(v) => v.into(),
        NumericValue::U16(v) => v.into(),
        NumericValue::U32(v) => v.into(),
        NumericValue::U64(v) => v.into(),
        _ => return None,
    })
}

/// The bounds of a prefix-range filter: integer keys by value, strings by bytes.
#[derive(Clone, Debug)]
pub(super) enum PrefixBounds {
    Integer(i128, i128),
    Bytes(Vec<u8>, Vec<u8>),
}

/// DuckDB's `PrefixRangeFilter` with its `PrefixRangeBitmap`.
#[derive(Debug)]
pub struct PrefixRangeFilter {
    kind: KeyKind,
    /// The comparable of the smallest key and the span to the largest.
    min: u64,
    span: u64,
    /// For integer keys, the smallest and largest key, for pruning by statistics.
    min_value: i128,
    max_value: i128,
    shift: u32,
    /// Set by the hash join's finalize tasks in parallel (`InsertKeysParallel`).
    bitmap: Box<[AtomicU64]>,
    /// Every bucket of the span is set (`dense`): the filter is its bounds.
    dense: AtomicBool,
}

impl PrefixRangeFilter {
    /// Whether keys of `ty` can form a prefix-range filter (`SupportedType`).
    pub(super) fn supported_type(ty: &LogicalType) -> bool {
        KeyKind::of(ty).is_some()
    }

    /// The span from `min` to `max` (`TryComputeSpan`): `None` if it overflows the
    /// key type.
    pub(super) fn try_compute_span(ty: &LogicalType, bounds: &PrefixBounds) -> Option<u64> {
        match (KeyKind::of(ty)?, bounds) {
            (KeyKind::Integer { signed, bits, .. }, PrefixBounds::Integer(min, max)) => {
                // `TrySubtractOperator` in the key type.
                let span = max.checked_sub(*min)?;
                let limit = if signed {
                    (1i128 << (bits - 1)) - 1
                } else {
                    (1i128 << bits) - 1
                };
                if span < 0 || span > limit {
                    return None;
                }
                u64::try_from(span).ok()
            }
            (KeyKind::StringPrefix, PrefixBounds::Bytes(min, max)) => {
                string_comparable(max).checked_sub(string_comparable(min))
            }
            _ => None,
        }
    }

    /// An empty filter over `[min, max]` with at most about `max_bits` buckets
    /// (`Initialize`).
    pub(super) fn new(ty: &LogicalType, bounds: &PrefixBounds, max_bits: u64) -> Option<Self> {
        let kind = KeyKind::of(ty)?;
        let (min, max, min_value, max_value) = match (kind, bounds) {
            (KeyKind::Integer { .. }, PrefixBounds::Integer(min, max)) => (
                kind.integer_comparable(*min),
                kind.integer_comparable(*max),
                *min,
                *max,
            ),
            (KeyKind::StringPrefix, PrefixBounds::Bytes(min, max)) => {
                (string_comparable(min), string_comparable(max), 0, 0)
            }
            _ => return None,
        };
        let span = max.wrapping_sub(min) & kind.mask();
        let mut shift = 0;
        while (span >> shift) >= max_bits {
            shift += 1;
        }
        let buckets = (span >> shift) + 1;
        let word_count = if buckets == 0 {
            1
        } else {
            (buckets + 63) >> WORD_SHIFT
        };
        Some(Self {
            kind,
            min,
            span,
            min_value,
            max_value,
            shift,
            bitmap: (0..usize::try_from(word_count).ok()?)
                .map(|_| AtomicU64::new(0))
                .collect(),
            dense: AtomicBool::new(false),
        })
    }

    /// The bit of a comparable, if it is within the span.
    #[inline]
    fn bit_of(&self, comparable: u64) -> Option<u64> {
        let y = comparable.wrapping_sub(self.min) & self.kind.mask();
        (y <= self.span).then_some(y >> self.shift)
    }

    #[inline]
    fn set_bit(&self, bit: u64) {
        self.bitmap[(bit >> WORD_SHIFT) as usize].fetch_or(1 << (bit & WORD_MASK), Ordering::Relaxed);
    }

    #[inline]
    fn has_bit(&self, bit: u64) -> bool {
        (self.bitmap[(bit >> WORD_SHIFT) as usize].load(Ordering::Relaxed) >> (bit & WORD_MASK)) & 1 == 1
    }

    /// Whether a comparable may be a key (`LookupOne`).
    #[inline]
    fn contains(&self, comparable: u64) -> bool {
        match self.bit_of(comparable) {
            None => false,
            Some(_) if self.dense.load(Ordering::Relaxed) => true,
            Some(bit) => self.has_bit(bit),
        }
    }

    /// Calls `f` with the comparable of every valid row among the first `count`.
    fn for_each_comparable(&self, keys: &Vector, count: usize, mut f: impl FnMut(usize, u64)) {
        macro_rules! integers {
            ($native:ty) => {{
                let values = keys.unified::<$native>();
                for row in 0..count {
                    if let Some(value) = values.get(row) {
                        f(row, self.kind.integer_comparable(i128::from(value)));
                    }
                }
            }};
        }
        match self.kind {
            KeyKind::Integer { physical, .. } => match physical {
                PhysicalType::UInt8 => integers!(u8),
                PhysicalType::UInt16 => integers!(u16),
                PhysicalType::UInt32 => integers!(u32),
                PhysicalType::UInt64 => integers!(u64),
                PhysicalType::Int8 => integers!(i8),
                PhysicalType::Int16 => integers!(i16),
                PhysicalType::Int32 => integers!(i32),
                PhysicalType::Int64 => integers!(i64),
                _ => {}
            },
            KeyKind::StringPrefix => {
                let values = keys.unified::<StringT>();
                for row in 0..count {
                    if let Some(value) = values.get(row) {
                        f(row, string_comparable(keys.string_value(&value)));
                    }
                }
            }
        }
    }

    /// Sets the buckets of the first `count` keys (`InsertKeys`); NULL keys are skipped.
    pub(crate) fn insert_keys(&self, keys: &Vector, count: usize) {
        self.for_each_comparable(keys, count, |_, comparable| {
            // Every key is within the range by construction.
            let y = comparable.wrapping_sub(self.min) & self.kind.mask();
            self.set_bit(y >> self.shift);
        });
    }

    /// Sets the buckets from a slot bitmap with bit `i` for key `min + i` (`None`: every
    /// slot), when each bucket holds one key; `false` (nothing set) otherwise.
    pub(super) fn set_buckets_from_slots(&self, words: Option<&[u64]>) -> bool {
        if self.shift != 0 {
            return false;
        }
        let bits = self.span + 1;
        match words {
            None => self
                .bitmap
                .iter()
                .for_each(|word| word.store(u64::MAX, Ordering::Relaxed)),
            Some(words) => {
                for (target, &word) in self.bitmap.iter().zip(words) {
                    target.store(word, Ordering::Relaxed);
                }
            }
        }
        // Bits past the span stay clear.
        let last = (bits - 1) >> WORD_SHIFT;
        let tail = bits & WORD_MASK;
        if tail != 0
            && let Some(word) = self.bitmap.get(last as usize)
        {
            word.fetch_and((1u64 << tail) - 1, Ordering::Relaxed);
        }
        true
    }

    /// Marks the filter complete (`MergeBuildState`): notes whether every bucket is set.
    pub(super) fn seal(&self) {
        let last_word_mask = u64::MAX >> (WORD_MASK - ((self.span >> self.shift) & WORD_MASK));
        let words = self.bitmap.len();
        let dense = self.bitmap.iter().enumerate().all(|(index, word)| {
            word.load(Ordering::Relaxed)
                == if index + 1 == words {
                    last_word_mask
                } else {
                    u64::MAX
                }
        });
        self.dense.store(dense, Ordering::Relaxed);
    }

    /// Whether any bucket between two comparables within the span is set
    /// (`PrefixRangeBitmap::LookupRange`).
    fn lookup_range(&self, lower: u64, upper: u64) -> FilterPropagateResult {
        let lower_bit = (lower.wrapping_sub(self.min) & self.kind.mask()) >> self.shift;
        let upper_bit = (upper.wrapping_sub(self.min) & self.kind.mask()) >> self.shift;
        let (lower_word, upper_word) = (
            (lower_bit >> WORD_SHIFT) as usize,
            (upper_bit >> WORD_SHIFT) as usize,
        );
        let (lower_offset, upper_offset) = (lower_bit & WORD_MASK, upper_bit & WORD_MASK);
        let any = if lower_word == upper_word {
            let range_mask = (u64::MAX << lower_offset) & (u64::MAX >> (WORD_MASK - upper_offset));
            self.bitmap[lower_word].load(Ordering::Relaxed) & range_mask != 0
        } else {
            self.bitmap[lower_word].load(Ordering::Relaxed) & (u64::MAX << lower_offset) != 0
                || self.bitmap[lower_word + 1..upper_word]
                    .iter()
                    .any(|word| word.load(Ordering::Relaxed) != 0)
                || self.bitmap[upper_word].load(Ordering::Relaxed) & (u64::MAX >> (WORD_MASK - upper_offset))
                    != 0
        };
        if any {
            FilterPropagateResult::NoPruningPossible
        } else {
            FilterPropagateResult::FilterAlwaysFalse
        }
    }

    /// What a column range says about the filter (`LookupRange` of the numeric and
    /// string filters).
    fn check_integer_range(&self, lower: i128, upper: i128) -> FilterPropagateResult {
        if upper < self.min_value || lower > self.max_value {
            return FilterPropagateResult::FilterAlwaysFalse;
        }
        if self.dense.load(Ordering::Relaxed) && lower >= self.min_value && upper <= self.max_value {
            return FilterPropagateResult::FilterAlwaysTrue;
        }
        let lower = self.kind.integer_comparable(lower.max(self.min_value));
        let upper = self.kind.integer_comparable(upper.min(self.max_value));
        self.lookup_range(lower, upper)
    }

    fn check_string_range(&self, lower: &[u8], upper: &[u8]) -> FilterPropagateResult {
        let lower = string_comparable(lower);
        let upper = string_max_comparable(upper);
        if lower > upper {
            return FilterPropagateResult::NoPruningPossible;
        }
        let max = self.min + self.span;
        if upper < self.min || lower > max {
            return FilterPropagateResult::FilterAlwaysFalse;
        }
        self.lookup_range(lower.max(self.min), upper.min(max))
    }
}

/// `column IN PRF(key)`: keeps the rows whose key may be in the build side
/// (`PrefixRangeScalarFun` with `filters_null_values`: NULL keys never match).
#[derive(Debug)]
pub struct PrefixRangeTableFilter {
    filter: std::sync::Arc<PrefixRangeFilter>,
    /// The build key, as `EXPLAIN` shows it.
    key_column_name: ByteString,
}

impl PrefixRangeTableFilter {
    pub(super) fn new(filter: std::sync::Arc<PrefixRangeFilter>, key_column_name: ByteString) -> Self {
        Self {
            filter,
            key_column_name,
        }
    }
}

impl ExpressionFilter for PrefixRangeTableFilter {
    /// `SelectPrefixRange`: keeps the selected rows whose key's bucket is set.
    fn select(&self, vector: &Vector, count: usize, sel: &mut Vec<u32>) -> Result<()> {
        let filter = &self.filter;
        if vector.kind() == VectorKind::Constant {
            let mut found = false;
            filter.for_each_comparable(vector, 1, |_, comparable| found = filter.contains(comparable));
            if !found {
                sel.clear();
            }
            return Ok(());
        }
        let _ = count;
        filter.retain(vector, sel);
        Ok(())
    }

    /// `PrefixRangeScalarFun::FilterPrune`.
    fn check_statistics(&self, stats: &BaseStatistics) -> FilterPropagateResult {
        if !stats.can_have_no_null() {
            return FilterPropagateResult::FilterAlwaysFalse;
        }
        let result = match stats.data() {
            StatsData::Numeric(numeric) if numeric.has_min_max() => {
                match (
                    numeric.min.and_then(numeric_i128),
                    numeric.max.and_then(numeric_i128),
                    self.filter.kind,
                ) {
                    (Some(min), Some(max), KeyKind::Integer { .. }) if min <= max => {
                        self.filter.check_integer_range(min, max)
                    }
                    _ => FilterPropagateResult::NoPruningPossible,
                }
            }
            StatsData::String(string) if self.filter.kind == KeyKind::StringPrefix => {
                match (string.min(), string.max()) {
                    (Some(min), Some(max)) => self.filter.check_string_range(min, max),
                    _ => FilterPropagateResult::NoPruningPossible,
                }
            }
            _ => FilterPropagateResult::NoPruningPossible,
        };
        if result == FilterPropagateResult::FilterAlwaysTrue && stats.can_have_null() {
            return FilterPropagateResult::NoPruningPossible;
        }
        result
    }

    /// A join runtime filter like the bloom filter: index scans ignore it (2.0.1 handles
    /// `BloomFilterScalarFun` and `PrefixRangeScalarFun` alike).
    fn is_bloom_filter(&self) -> bool {
        true
    }

    fn to_sql(&self, column_name: &[u8]) -> ByteString {
        roastedduck_common::byte_format!("{column_name} IN PRF({})", self.key_column_name)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

impl PrefixRangeFilter {
    /// Keeps the selected rows whose key may be in the build side (`LookupKeys` with a
    /// selection); NULL keys are dropped.
    fn retain(&self, keys: &Vector, sel: &mut Vec<u32>) {
        let (min, span, shift, mask) = (self.min, self.span, self.shift, self.kind.mask());
        let in_bounds = move |comparable: u64| comparable.wrapping_sub(min) & mask <= span;
        // Every bucket of a dense filter is set: it is its bounds.
        if self.dense.load(Ordering::Relaxed) {
            self.retain_where(keys, sel, in_bounds, in_bounds);
        } else {
            let bitmap = &self.bitmap[..];
            assert!(((span >> shift) >> WORD_SHIFT) < bitmap.len() as u64);
            self.retain_where(keys, sel, in_bounds, move |comparable| {
                let distance = comparable.wrapping_sub(min) & mask;
                let in_range = distance <= span;
                let bit = distance >> shift;
                let word = if in_range { (bit >> WORD_SHIFT) as usize } else { 0 };
                // SAFETY: a distance in range is at most `span`, whose word was checked above.
                let word = unsafe { bitmap.get_unchecked(word) }.load(Ordering::Relaxed);
                in_range & ((word >> (bit & WORD_MASK)) & 1 == 1)
            });
        }
    }

    /// Keeps the selected rows whose key is valid and whose comparable `matches`, without a
    /// branch per row. Only comparables `in_bounds` can match. The bits of a comparable above
    /// the width of the key are undefined. The conditions own what they compare with, which
    /// keeps it in registers during the loop.
    #[inline]
    fn retain_where(
        &self,
        keys: &Vector,
        sel: &mut Vec<u32>,
        in_bounds: impl Fn(u64) -> bool + Copy,
        matches: impl Fn(u64) -> bool + Copy,
    ) {
        macro_rules! retain {
            ($native:ty, $comparable:expr) => {{
                let values = keys.unified::<$native>();
                if values.validity.is_all_valid() && matches!(values.sel, Sel::Identity) {
                    let values = values.values;
                    // Most vectors of a large table have no key of a small build side. One look
                    // at all of them is much faster than one per row.
                    let any = |found, value: &$native| found | in_bounds($comparable(*value));
                    if !values.iter().fold(false, any) {
                        sel.clear();
                        return;
                    }
                    let last = sel.iter().fold(0, |last, &row| last.max(row));
                    assert!(sel.is_empty() || (last as usize) < values.len());
                    // SAFETY: every row of `sel` was checked together.
                    compact(sel, move |row| {
                        matches($comparable(unsafe { *values.get_unchecked(row) }))
                    });
                } else {
                    compact(sel, |row| {
                        values
                            .get(row)
                            .is_some_and(|value| matches($comparable(value)))
                    });
                }
            }};
        }
        #[allow(clippy::cast_sign_loss, reason = "the two's complement representation")]
        match self.kind {
            KeyKind::Integer { physical, .. } => match physical {
                PhysicalType::UInt8 => retain!(u8, u64::from),
                PhysicalType::UInt16 => retain!(u16, u64::from),
                PhysicalType::UInt32 => retain!(u32, u64::from),
                PhysicalType::UInt64 => retain!(u64, |value| value),
                PhysicalType::Int8 => retain!(i8, |value| value as u64),
                PhysicalType::Int16 => retain!(i16, |value| value as u64),
                PhysicalType::Int32 => retain!(i32, |value| value as u64),
                PhysicalType::Int64 => retain!(i64, |value| value as u64),
                _ => {}
            },
            KeyKind::StringPrefix => {
                retain!(StringT, |value: StringT| string_comparable(
                    keys.string_value(&value)
                ));
            }
        }
    }
}

/// Keeps the rows of `sel` for which `keep` holds.
#[inline]
fn compact(sel: &mut Vec<u32>, keep: impl Fn(usize) -> bool) {
    let mut kept = 0;
    let rows = sel.as_mut_slice();
    for index in 0..rows.len() {
        // SAFETY: `kept` is at most `index`. The compiler does not see that, and a panic path
        // makes the loop slower.
        unsafe {
            let row = *rows.get_unchecked(index);
            *rows.get_unchecked_mut(kept) = row;
            kept += usize::from(keep(row as usize));
        }
    }
    sel.truncate(kept);
}
