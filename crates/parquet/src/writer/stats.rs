//! Column statistics collected while writing (DuckDB's `ColumnWriterStatistics` and its
//! numeric, floating-point, string, UUID, boolean and fixed-decimal subclasses).

use std::any::Any;
use std::cmp::Ordering;

/// The statistics of a column chunk (or, with the page index, of a page) as they are stored.
pub trait WriterStatistics: Send + Any + std::fmt::Debug {
    /// `HasStats`.
    fn has_stats(&self) -> bool {
        false
    }
    /// The deprecated `min` (signed order); empty when not written.
    fn min(&self) -> Vec<u8> {
        Vec::new()
    }
    fn max(&self) -> Vec<u8> {
        Vec::new()
    }
    fn min_value(&self) -> Vec<u8> {
        Vec::new()
    }
    fn max_value(&self) -> Vec<u8> {
        Vec::new()
    }
    fn can_have_nan(&self) -> bool {
        false
    }
    fn has_nan(&self) -> bool {
        false
    }
    fn min_is_exact(&self) -> bool {
        true
    }
    fn max_is_exact(&self) -> bool {
        true
    }
    /// The geometry statistics, once a value was seen (`HasGeoStats` / `GetGeoStats`).
    fn geo_stats(&self) -> Option<&crate::geo::GeoStats> {
        None
    }
    /// The NaN values seen (`GetNaNCount`).
    fn nan_count(&self) -> u64 {
        0
    }
    /// Folds the statistics of another accumulator of the same type into this one (page
    /// statistics into the column chunk's, `Merge`).
    fn merge(&mut self, other: &dyn WriterStatistics) {
        let _ = other;
    }
    /// `CompareMin` / `CompareMax` of two accumulators of the same type that both have
    /// statistics (the boundary order of the page index).
    fn compare_min(&self, other: &dyn WriterStatistics) -> Ordering {
        let _ = other;
        Ordering::Equal
    }
    fn compare_max(&self, other: &dyn WriterStatistics) -> Ordering {
        let _ = other;
        Ordering::Equal
    }
    fn as_any(&self) -> &dyn Any;
    /// A copy, to keep the statistics of a finished page.
    fn boxed(&self) -> Box<dyn WriterStatistics>;
}

/// The concrete statistics behind `other` (`Cast<T>`).
fn same<T: 'static>(other: &dyn WriterStatistics) -> Option<&T> {
    other.as_any().downcast_ref::<T>()
}

/// `as_any` and `boxed` of a statistics type.
macro_rules! any_stats {
    () => {
        fn as_any(&self) -> &dyn Any {
            self
        }
        fn boxed(&self) -> Box<dyn WriterStatistics> {
            Box::new(self.clone())
        }
    };
}

/// The statistics of GEOMETRY values (`GeoStatisticsState`): no min/max, but the types
/// and the bounding box.
#[derive(Clone, Debug, Default)]
pub struct GeoStatistics {
    pub has_stats: bool,
    pub stats: crate::geo::GeoStats,
}

impl WriterStatistics for GeoStatistics {
    fn geo_stats(&self) -> Option<&crate::geo::GeoStats> {
        self.has_stats.then_some(&self.stats)
    }
    fn merge(&mut self, other: &dyn WriterStatistics) {
        if let Some(other) = same::<Self>(other)
            && other.has_stats
        {
            if self.has_stats {
                self.stats.merge(&other.stats);
            } else {
                self.stats = other.stats;
            }
            self.has_stats = true;
        }
    }
    any_stats!();
}

/// Statistics that are never written (`ColumnWriterStatistics` itself).
#[derive(Clone, Debug, Default)]
pub struct NoStatistics;

impl WriterStatistics for NoStatistics {
    any_stats!();
}

/// A Parquet value with an order and a byte representation in statistics.
pub trait StatValue: Copy + PartialOrd + Send + std::fmt::Debug + 'static {
    /// `NumericLimits<T>::Maximum()` / `Minimum()`.
    const MAX: Self;
    const MIN: Self;
    fn to_bytes(self) -> Vec<u8>;
}

macro_rules! stat_value {
    ($($ty:ty),*) => {$(
        impl StatValue for $ty {
            const MAX: Self = <$ty>::MAX;
            const MIN: Self = <$ty>::MIN;
            fn to_bytes(self) -> Vec<u8> {
                self.to_le_bytes().to_vec()
            }
        }
    )*};
}
stat_value!(i32, i64, u32, u64);

macro_rules! stat_value_float {
    ($($ty:ty),*) => {$(
        impl StatValue for $ty {
            // `NumericLimits` of types with infinities are the infinities.
            const MAX: Self = <$ty>::INFINITY;
            const MIN: Self = <$ty>::NEG_INFINITY;
            fn to_bytes(self) -> Vec<u8> {
                self.to_le_bytes().to_vec()
            }
        }
    )*};
}
stat_value_float!(f32, f64);

/// `NumericStatisticsState<SRC, T>`: min/max of the Parquet values; the deprecated
/// `min`/`max` are only written for signed source types. Floating-point values count their
/// NaNs (`FloatingPointStatisticsState::nan_count`).
#[derive(Clone, Debug)]
pub struct NumericStatistics<T> {
    pub min: T,
    pub max: T,
    pub signed: bool,
    pub floating: bool,
    pub nan_count: u64,
}

impl<T: StatValue> NumericStatistics<T> {
    pub fn new(signed: bool, floating: bool) -> Self {
        // DuckDB's `NumericLimits<float>::Minimum()` is the lowest finite value.
        Self {
            min: T::MAX,
            max: T::MIN,
            signed,
            floating,
            nan_count: 0,
        }
    }

    /// `ParquetCastOperator::HandleStats` / `FloatingPointOperator::HandleStats`.
    #[inline]
    #[allow(clippy::eq_op, reason = "NaN check")]
    pub fn update(&mut self, value: T) {
        if self.floating && value != value {
            self.nan_count += 1;
            return;
        }
        if value < self.min {
            self.min = value;
        }
        if value > self.max {
            self.max = value;
        }
    }

    /// `update` with every one of `values`.
    #[allow(clippy::eq_op, reason = "NaN check")]
    pub fn update_all(&mut self, values: &[T]) {
        if self.floating {
            self.nan_count += values.iter().filter(|&&value| value != value).count() as u64;
        }
        // A NaN is neither below the minimum nor above the maximum.
        let (mut min, mut max) = (self.min, self.max);
        for &value in values {
            min = if value < min { value } else { min };
            max = if value > max { value } else { max };
        }
        (self.min, self.max) = (min, max);
    }
}

impl<T: StatValue> WriterStatistics for NumericStatistics<T> {
    fn has_stats(&self) -> bool {
        self.min <= self.max
    }
    fn min(&self) -> Vec<u8> {
        if self.signed { self.min_value() } else { Vec::new() }
    }
    fn max(&self) -> Vec<u8> {
        if self.signed { self.max_value() } else { Vec::new() }
    }
    fn min_value(&self) -> Vec<u8> {
        if self.has_stats() {
            self.min.to_bytes()
        } else {
            Vec::new()
        }
    }
    fn max_value(&self) -> Vec<u8> {
        if self.has_stats() {
            self.max.to_bytes()
        } else {
            Vec::new()
        }
    }
    fn can_have_nan(&self) -> bool {
        self.floating
    }
    fn has_nan(&self) -> bool {
        self.nan_count != 0
    }
    fn nan_count(&self) -> u64 {
        self.nan_count
    }
    fn merge(&mut self, other: &dyn WriterStatistics) {
        let Some(other) = same::<Self>(other) else {
            return;
        };
        self.nan_count += other.nan_count;
        // No value seen (the initial min is above the max), or NaN bounds.
        if other.min.partial_cmp(&other.max).is_none_or(std::cmp::Ordering::is_gt) {
            return;
        }
        if other.min < self.min {
            self.min = other.min;
        }
        if other.max > self.max {
            self.max = other.max;
        }
    }
    fn compare_min(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other)
            .and_then(|other| self.min.partial_cmp(&other.min))
            .unwrap_or(Ordering::Equal)
    }
    fn compare_max(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other)
            .and_then(|other| self.max.partial_cmp(&other.max))
            .unwrap_or(Ordering::Equal)
    }
    any_stats!();
}

/// The longest min/max string kept (`MAX_STRING_STATISTICS_SIZE`).
const MAX_STRING_STATISTICS_SIZE: usize = 256;

/// The first eight bytes of a string as a number that orders as they do, with zeros after the
/// end of a shorter one: strings with different prefixes compare like these.
#[inline]
fn string_prefix(string: &[u8]) -> u64 {
    if let Some(prefix) = string.first_chunk::<8>() {
        return u64::from_be_bytes(*prefix);
    }
    let mut prefix = [0; 8];
    for (slot, byte) in prefix.iter_mut().zip(string) {
        *slot = *byte;
    }
    u64::from_be_bytes(prefix)
}

/// `StringStatisticsState`.
#[derive(Clone, Debug, Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags of DuckDB's StringStatisticsState"
)]
pub struct StringStatistics {
    pub is_blob: bool,
    has_stats: bool,
    min_truncated: bool,
    max_truncated: bool,
    failed_truncate: bool,
    min: Vec<u8>,
    max: Vec<u8>,
    /// The first bytes of the bounds (`string_prefix`), which decide most comparisons.
    min_prefix: u64,
    max_prefix: u64,
    /// Enum statistics are never exact (`EnumStatisticsState`).
    pub inexact: bool,
}

impl StringStatistics {
    pub fn new(is_blob: bool) -> Self {
        Self {
            is_blob,
            ..Self::default()
        }
    }

    /// `StringStatisticsState::Update`.
    pub fn update(&mut self, value: &[u8]) {
        if self.failed_truncate {
            return;
        }
        let prefix = string_prefix(value);
        if self.has_stats && self.min_prefix < prefix && prefix < self.max_prefix {
            return;
        }
        if !self.has_stats || value < self.min.as_slice() {
            if value.len() > MAX_STRING_STATISTICS_SIZE {
                self.min = self.truncate_min(value);
                self.min_truncated = true;
            } else {
                value.clone_into(&mut self.min);
                self.min_truncated = false;
            }
        }
        if !self.has_stats || value > self.max.as_slice() {
            if value.len() > MAX_STRING_STATISTICS_SIZE {
                let Some(max) = self.try_truncate_max(value) else {
                    self.failed_truncate = true;
                    self.has_stats = false;
                    self.min.clear();
                    self.max.clear();
                    return;
                };
                self.max = max;
                self.max_truncated = true;
            } else {
                value.clone_into(&mut self.max);
                self.max_truncated = false;
            }
        }
        self.has_stats = true;
        self.set_prefixes();
    }

    fn set_prefixes(&mut self) {
        self.min_prefix = string_prefix(&self.min);
        self.max_prefix = string_prefix(&self.max);
    }

    /// `TruncateMin`: a prefix (at a UTF-8 character boundary for VARCHAR).
    fn truncate_min(&self, value: &[u8]) -> Vec<u8> {
        let mut size = MAX_STRING_STATISTICS_SIZE;
        if !self.is_blob {
            while size > 0 && value[size] & 0xc0 == 0x80 {
                size -= 1;
            }
        }
        value[..size].to_vec()
    }

    /// `TryTruncateMax`: a prefix with its last incrementable byte incremented.
    fn try_truncate_max(&self, value: &[u8]) -> Option<Vec<u8>> {
        let max_byte = if self.is_blob { 0xff } else { 0x7f };
        let mut position = MAX_STRING_STATISTICS_SIZE;
        while position > 0 && value[position - 1] >= max_byte {
            position -= 1;
        }
        if position == 0 {
            return None;
        }
        let mut result = value[..position].to_vec();
        result[position - 1] += 1;
        Some(result)
    }
}

impl WriterStatistics for StringStatistics {
    fn has_stats(&self) -> bool {
        self.has_stats
    }
    fn min(&self) -> Vec<u8> {
        self.min_value()
    }
    fn max(&self) -> Vec<u8> {
        self.max_value()
    }
    fn min_value(&self) -> Vec<u8> {
        if self.has_stats {
            self.min.clone()
        } else {
            Vec::new()
        }
    }
    fn max_value(&self) -> Vec<u8> {
        if self.has_stats {
            self.max.clone()
        } else {
            Vec::new()
        }
    }
    fn min_is_exact(&self) -> bool {
        !self.inexact && !self.min_truncated
    }
    fn max_is_exact(&self) -> bool {
        !self.inexact && !self.max_truncated
    }
    fn merge(&mut self, other: &dyn WriterStatistics) {
        let Some(other) = same::<Self>(other) else {
            return;
        };
        if other.failed_truncate {
            self.failed_truncate = true;
            self.has_stats = false;
            self.min.clear();
            self.max.clear();
            return;
        }
        if self.failed_truncate || !other.has_stats {
            return;
        }
        // A truncated bound stays a valid bound of the merged range, only its exactness is lost.
        if !self.has_stats || other.min < self.min {
            self.min.clone_from(&other.min);
            self.min_truncated = other.min_truncated;
        }
        if !self.has_stats || other.max > self.max {
            self.max.clone_from(&other.max);
            self.max_truncated = other.max_truncated;
        }
        self.has_stats = true;
        self.set_prefixes();
    }
    fn compare_min(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other).map_or(Ordering::Equal, |other| self.min.cmp(&other.min))
    }
    fn compare_max(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other).map_or(Ordering::Equal, |other| self.max.cmp(&other.max))
    }
    any_stats!();
}

/// Statistics of fixed-length byte values ordered by `memcmp` (`UUIDStatisticsState`).
#[derive(Clone, Debug, Default)]
pub struct BytesStatistics {
    has_stats: bool,
    min: Vec<u8>,
    max: Vec<u8>,
}

impl BytesStatistics {
    pub fn update(&mut self, value: &[u8]) {
        if !self.has_stats || value < self.min.as_slice() {
            value.clone_into(&mut self.min);
        }
        if !self.has_stats || value > self.max.as_slice() {
            value.clone_into(&mut self.max);
        }
        self.has_stats = true;
    }
}

impl WriterStatistics for BytesStatistics {
    fn has_stats(&self) -> bool {
        self.has_stats
    }
    fn min(&self) -> Vec<u8> {
        self.min_value()
    }
    fn max(&self) -> Vec<u8> {
        self.max_value()
    }
    fn min_value(&self) -> Vec<u8> {
        if self.has_stats {
            self.min.clone()
        } else {
            Vec::new()
        }
    }
    fn max_value(&self) -> Vec<u8> {
        if self.has_stats {
            self.max.clone()
        } else {
            Vec::new()
        }
    }
    fn merge(&mut self, other: &dyn WriterStatistics) {
        let Some(other) = same::<Self>(other) else {
            return;
        };
        if !other.has_stats {
            return;
        }
        if !self.has_stats || other.min < self.min {
            self.min.clone_from(&other.min);
        }
        if !self.has_stats || other.max > self.max {
            self.max.clone_from(&other.max);
        }
        self.has_stats = true;
    }
    fn compare_min(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other).map_or(Ordering::Equal, |other| self.min.cmp(&other.min))
    }
    fn compare_max(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other).map_or(Ordering::Equal, |other| self.max.cmp(&other.max))
    }
    any_stats!();
}

/// `BooleanStatisticsState`.
#[derive(Clone, Debug)]
pub struct BooleanStatistics {
    pub min: bool,
    pub max: bool,
}

impl Default for BooleanStatistics {
    fn default() -> Self {
        Self {
            min: true,
            max: false,
        }
    }
}

impl WriterStatistics for BooleanStatistics {
    fn has_stats(&self) -> bool {
        !self.min || self.max
    }
    fn min(&self) -> Vec<u8> {
        self.min_value()
    }
    fn max(&self) -> Vec<u8> {
        self.max_value()
    }
    fn min_value(&self) -> Vec<u8> {
        if self.has_stats() {
            vec![u8::from(self.min)]
        } else {
            Vec::new()
        }
    }
    fn max_value(&self) -> Vec<u8> {
        if self.has_stats() {
            vec![u8::from(self.max)]
        } else {
            Vec::new()
        }
    }
    fn merge(&mut self, other: &dyn WriterStatistics) {
        if let Some(other) = same::<Self>(other) {
            self.min = self.min && other.min;
            self.max = self.max || other.max;
        }
    }
    fn compare_min(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other).map_or(Ordering::Equal, |other| self.min.cmp(&other.min))
    }
    fn compare_max(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other).map_or(Ordering::Equal, |other| self.max.cmp(&other.max))
    }
    any_stats!();
}

/// `WriteParquetDecimal`: a 128-bit decimal as 16 big-endian two's complement bytes.
pub fn decimal_to_bytes(value: i128) -> [u8; 16] {
    value.to_be_bytes()
}

/// `FixedDecimalStatistics`.
#[derive(Clone, Debug)]
pub struct DecimalStatistics {
    pub min: i128,
    pub max: i128,
}

impl Default for DecimalStatistics {
    fn default() -> Self {
        Self {
            min: i128::MAX,
            max: i128::MIN,
        }
    }
}

impl WriterStatistics for DecimalStatistics {
    fn has_stats(&self) -> bool {
        self.min <= self.max
    }
    fn min(&self) -> Vec<u8> {
        self.min_value()
    }
    fn max(&self) -> Vec<u8> {
        self.max_value()
    }
    fn min_value(&self) -> Vec<u8> {
        if self.has_stats() {
            decimal_to_bytes(self.min).to_vec()
        } else {
            Vec::new()
        }
    }
    fn max_value(&self) -> Vec<u8> {
        if self.has_stats() {
            decimal_to_bytes(self.max).to_vec()
        } else {
            Vec::new()
        }
    }
    fn merge(&mut self, other: &dyn WriterStatistics) {
        let Some(other) = same::<Self>(other) else {
            return;
        };
        if other.min > other.max {
            return;
        }
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }
    fn compare_min(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other).map_or(Ordering::Equal, |other| self.min.cmp(&other.min))
    }
    fn compare_max(&self, other: &dyn WriterStatistics) -> Ordering {
        same::<Self>(other).map_or(Ordering::Equal, |other| self.max.cmp(&other.max))
    }
    any_stats!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_strings_are_truncated() {
        let mut stats = StringStatistics::new(false);
        let long = vec![b'a'; 300];
        stats.update(&long);
        assert_eq!(stats.min_value().len(), 256);
        let max = stats.max_value();
        assert_eq!(max.len(), 256);
        assert_eq!(max[255], b'b');
        assert!(!stats.max_is_exact());
    }

    #[test]
    fn negative_decimals_are_twos_complement() {
        assert_eq!(decimal_to_bytes(-1), [0xff; 16]);
        assert_eq!(decimal_to_bytes(1)[15], 1);
    }
}
