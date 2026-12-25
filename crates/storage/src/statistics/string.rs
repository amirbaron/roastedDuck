//! Statistics of string columns (DuckDB 2.0's `StringStats` and `StatsWriter<string_t>`):
//! the smallest and largest value, exact or truncated to their first 12 bytes, whether any
//! value has non-ASCII characters, and the shortest, longest and total length.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::fmt;

use roastedduck_common::Result;
use roastedduck_common::utf8::{UnicodeType, analyze, invalid_unicode_error};
use roastedduck_types::compare::CompareOp;
use roastedduck_types::{LogicalType, LogicalTypeId};

use super::{BaseStatistics, FilterPropagateResult, GeometryStats, StatsMergeType};

/// Bytes of a value the statistics writer keeps for min and max
/// (`StringStatsData::CURRENT_MAX_STRING_MINMAX_SIZE`).
pub const MAX_STRING_MINMAX_SIZE: usize = 12;

/// Bytes of min and max in the statistics of storage versions before v2.0.0
/// (`StringStatsData::LEGACY_MAX_STRING_MINMAX_SIZE`).
pub const LEGACY_MAX_STRING_MINMAX_SIZE: usize = 8;

/// The largest minimum string length the packed statistics hold: longer ones are stored
/// as this value, meaning "at least this long" (`StringStatsData::MAXIMUM_MIN_STRING_LENGTH`).
pub const MAXIMUM_MIN_STRING_LENGTH: u32 = (1 << 21) - 1;

/// Constants up to this length keep their whole value as min and max
/// (`StringStats::FromConstant`'s `CONSTANT_STATS_BOUND`).
const CONSTANT_STATS_BOUND: usize = 100_000;

/// What a string bound says (DuckDB's `StringStatsType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StringStatsType {
    /// Nothing is known about the values.
    NoStats,
    /// There are no values, so there is no bound.
    EmptyStats,
    /// The bound is one of the values.
    ExactStats,
    /// The bound is a prefix of a value: values may extend it.
    TruncatedStats,
}

impl StringStatsType {
    /// Whether the bound holds a string (`StatsIsSet`).
    pub const fn is_set(self) -> bool {
        matches!(self, Self::ExactStats | Self::TruncatedStats)
    }
}

/// The bytes of a bound: up to 12 kept inline, longer ones (exact constants) on the heap,
/// as DuckDB keeps a `string_t` inlined or in `StringStatsExtraData`.
#[derive(Clone, PartialEq, Eq)]
enum Bound {
    Inline {
        len: u8,
        data: [u8; MAX_STRING_MINMAX_SIZE],
    },
    Heap(Box<[u8]>),
}

impl Bound {
    const EMPTY: Self = Self::Inline {
        len: 0,
        data: [0; MAX_STRING_MINMAX_SIZE],
    };

    fn new(bytes: &[u8]) -> Self {
        if bytes.len() <= MAX_STRING_MINMAX_SIZE {
            let mut data = [0; MAX_STRING_MINMAX_SIZE];
            data[..bytes.len()].copy_from_slice(bytes);
            Self::Inline {
                len: bytes.len() as u8,
                data,
            }
        } else {
            Self::Heap(bytes.into())
        }
    }

    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { len, data } => &data[..usize::from(*len)],
            Self::Heap(bytes) => bytes,
        }
    }
}

impl fmt::Debug for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.as_bytes().escape_ascii().to_string())
    }
}

/// String statistics (DuckDB's `StringStatsData`). The `has_*` flags say whether the
/// length next to them is known.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags of DuckDB's StringStatsData"
)]
pub struct StringStats {
    min: Bound,
    max: Bound,
    min_type: StringStatsType,
    max_type: StringStatsType,
    pub has_unicode: bool,
    pub has_max_string_length: bool,
    pub max_string_length: u32,
    pub has_min_string_length: bool,
    /// `u32::MAX` (with `has_min_string_length`) for statistics of no values.
    pub min_string_length: u32,
    pub has_total_string_length: bool,
    pub total_string_length: u64,
}

impl StringStats {
    /// Statistics of no values (`StringStats::CreateEmpty`).
    pub const fn empty() -> Self {
        Self {
            min: Bound::EMPTY,
            max: Bound::EMPTY,
            min_type: StringStatsType::EmptyStats,
            max_type: StringStatsType::EmptyStats,
            has_unicode: false,
            has_max_string_length: true,
            max_string_length: 0,
            has_min_string_length: true,
            min_string_length: u32::MAX,
            has_total_string_length: true,
            total_string_length: 0,
        }
    }

    /// Statistics that say nothing about the values (`StringStats::CreateUnknown`).
    pub const fn unknown() -> Self {
        Self {
            min: Bound::EMPTY,
            max: Bound::EMPTY,
            min_type: StringStatsType::NoStats,
            max_type: StringStatsType::NoStats,
            has_unicode: true,
            has_max_string_length: false,
            max_string_length: 0,
            has_min_string_length: false,
            min_string_length: 0,
            has_total_string_length: false,
            total_string_length: 0,
        }
    }

    /// The statistics of one value (`StringStats::FromConstant`): its own bytes are min and
    /// max unless it is very long, and constants have no total length.
    pub fn from_constant(bytes: &[u8], is_varchar: bool) -> Self {
        let mut writer = StringStatsWriter::strings(is_varchar);
        writer.update_value(bytes);
        let mut stats = Self::empty();
        stats.merge_writer(&writer);
        if bytes.len() <= CONSTANT_STATS_BOUND {
            stats.set_min(bytes, StringStatsType::ExactStats);
            stats.set_max(bytes, StringStatsType::ExactStats);
        }
        stats.has_total_string_length = false;
        stats
    }

    pub const fn min_type(&self) -> StringStatsType {
        self.min_type
    }

    pub const fn max_type(&self) -> StringStatsType {
        self.max_type
    }

    /// Whether both bounds hold a string (`StringStats::HasMinMax`).
    pub const fn has_min_max(&self) -> bool {
        self.min_type.is_set() && self.max_type.is_set()
    }

    /// The only value there is, when both bounds are exact and equal.
    pub fn constant(&self) -> Option<&[u8]> {
        (self.min_type == StringStatsType::ExactStats
            && self.max_type == StringStatsType::ExactStats
            && self.min == self.max)
            .then(|| self.min.as_bytes())
    }

    /// The lower bound, if there is one (`StringStats::Min`).
    pub fn min(&self) -> Option<&[u8]> {
        self.min_type.is_set().then(|| self.min.as_bytes())
    }

    /// The upper bound, if there is one (`StringStats::Max`).
    pub fn max(&self) -> Option<&[u8]> {
        self.max_type.is_set().then(|| self.max.as_bytes())
    }

    /// `StringStats::SetMin`.
    pub fn set_min(&mut self, bytes: &[u8], ty: StringStatsType) {
        self.min = Bound::new(bytes);
        self.min_type = ty;
    }

    /// `StringStats::SetMax`.
    pub fn set_max(&mut self, bytes: &[u8], ty: StringStatsType) {
        self.max = Bound::new(bytes);
        self.max_type = ty;
    }

    /// The length of the shortest value, if known (`StringStats::MinStringLength`).
    pub const fn min_string_length(&self) -> Option<u32> {
        if self.has_min_string_length && self.min_string_length != u32::MAX {
            Some(self.min_string_length)
        } else {
            None
        }
    }

    /// The summed length of the values, if known (`StringStats::TotalStringLength`).
    pub const fn total_string_length(&self) -> Option<u64> {
        if self.has_total_string_length {
            Some(self.total_string_length)
        } else {
            None
        }
    }

    /// Merges the statistics of more values (`StringStats::Merge`). With
    /// [`StatsMergeType::ExpandBounds`] the two sides may overlap, so the total length is
    /// no longer known.
    pub fn merge(&mut self, other: &Self, merge_type: StatsMergeType) {
        merge_bound(
            &mut self.min,
            &mut self.min_type,
            &other.min,
            other.min_type,
            true,
        );
        merge_bound(
            &mut self.max,
            &mut self.max_type,
            &other.max,
            other.max_type,
            false,
        );
        self.has_unicode |= other.has_unicode;
        self.has_max_string_length &= other.has_max_string_length;
        self.max_string_length = self.max_string_length.max(other.max_string_length);
        self.has_min_string_length &= other.has_min_string_length;
        self.min_string_length = self.min_string_length.min(other.min_string_length);
        match merge_type {
            StatsMergeType::ExpandBounds => self.has_total_string_length = false,
            StatsMergeType::MergeStats => {
                self.has_total_string_length &= other.has_total_string_length;
                if self.has_total_string_length {
                    self.total_string_length =
                        self.total_string_length.wrapping_add(other.total_string_length);
                }
            }
        }
    }

    /// Merges what a writer saw (`StringStats::Merge` of a `StatsWriter<string_t>`): bounds
    /// of at most 12 bytes are exact, longer ones truncated.
    pub fn merge_writer(&mut self, writer: &StringStatsWriter) {
        if !writer.has_valid {
            return;
        }
        let (min, min_type) = writer_bound(&writer.min, writer.min_size);
        let (max, max_type) = writer_bound(&writer.max, writer.max_size);
        let other = Self {
            min,
            max,
            min_type,
            max_type,
            has_unicode: writer.has_unicode,
            has_max_string_length: true,
            max_string_length: writer.max_string_length,
            has_min_string_length: true,
            min_string_length: writer.min_string_length,
            has_total_string_length: true,
            total_string_length: writer.total_string_length,
        };
        self.merge(&other, StatsMergeType::MergeStats);
    }

    /// Whether `x <op> constant` can hold (`StringStats::CheckZonemap`); several constants
    /// are OR-ed.
    pub fn check_zonemap(&self, op: CompareOp, constants: &[&[u8]]) -> FilterPropagateResult {
        for &constant in constants {
            let result = if self.has_min_max() {
                // A truncated minimum equal to the constant, with every value longer than
                // it, is really `min + "\0"` or more: the constant is below it.
                let mut min = self.min.as_bytes();
                let mut min_type = self.min_type;
                let min_bound;
                if min_type == StringStatsType::TruncatedStats
                    && constant.len() == min.len()
                    && self
                        .min_string_length()
                        .is_some_and(|length| length as usize > constant.len())
                    && compare_string_stats(constant, min, min_type) == Ordering::Equal
                {
                    min_bound = [min, b"\0"].concat();
                    min = &min_bound;
                    min_type = StringStatsType::ExactStats;
                }
                check_bounds(min, min_type, self.max.as_bytes(), self.max_type, op, constant)
            } else {
                FilterPropagateResult::NoPruningPossible
            };
            match result {
                FilterPropagateResult::FilterAlwaysFalse => {}
                other => return other,
            }
        }
        FilterPropagateResult::FilterAlwaysFalse
    }

    /// The least string above every value, or that no value exceeds: the maximum, or for a
    /// truncated one the next prefix, if there is one (`GetStringStatsMax`).
    pub fn upper_bound(&self) -> Option<Cow<'_, [u8]>> {
        let max = self.max()?;
        if self.max_type == StringStatsType::ExactStats {
            return Some(Cow::Borrowed(max));
        }
        let last = max.iter().rposition(|&byte| byte != 0xFF)?;
        let mut next = max[..=last].to_vec();
        next[last] += 1;
        Some(Cow::Owned(next))
    }

    /// A bound as storage versions before v2.0.0 write it (`LegacyConstructMinMax`): the
    /// first 8 bytes, zero padded; statistics of no values have min 0xFF.. and max 0x00..,
    /// unknown ones min 0x00.. and max 0xFF...
    pub fn legacy_bound(&self, is_min: bool) -> [u8; LEGACY_MAX_STRING_MINMAX_SIZE] {
        let (bound, ty) = if is_min {
            (&self.min, self.min_type)
        } else {
            (&self.max, self.max_type)
        };
        match ty {
            StringStatsType::EmptyStats => [if is_min { 0xFF } else { 0x00 }; LEGACY_MAX_STRING_MINMAX_SIZE],
            StringStatsType::NoStats => [if is_min { 0x00 } else { 0xFF }; LEGACY_MAX_STRING_MINMAX_SIZE],
            StringStatsType::ExactStats | StringStatsType::TruncatedStats => {
                let bytes = bound.as_bytes();
                let length = bytes.len().min(LEGACY_MAX_STRING_MINMAX_SIZE);
                let mut result = [0; LEGACY_MAX_STRING_MINMAX_SIZE];
                result[..length].copy_from_slice(&bytes[..length]);
                result
            }
        }
    }

    /// Statistics read from the form storage versions before v2.0.0 write
    /// (`StringStats::Deserialize`): trailing zero bytes are dropped from the bounds, and
    /// one type, worked out from the bounds and the maximum length, holds for both
    /// (`LegacyReadMinMax`, `LegacyGetMinMaxType`).
    pub fn from_legacy(
        min: &[u8; LEGACY_MAX_STRING_MINMAX_SIZE],
        max: &[u8; LEGACY_MAX_STRING_MINMAX_SIZE],
        has_unicode: bool,
        has_max_string_length: bool,
        max_string_length: u32,
    ) -> Self {
        let ty = legacy_min_max_type(*min, *max, has_max_string_length, max_string_length);
        Self {
            min: Bound::new(legacy_read(min)),
            max: Bound::new(legacy_read(max)),
            min_type: ty,
            max_type: ty,
            has_unicode,
            has_max_string_length,
            max_string_length,
            has_min_string_length: false,
            min_string_length: 0,
            has_total_string_length: false,
            total_string_length: 0,
        }
    }

    /// The statistics of the packed form of storage version v2.0.0, from its parts
    /// (`StringStats::Deserialize`): `min_max` holds both bounds when either is set.
    pub(super) fn from_packed(
        packed: PackedStringStats,
        min_max: Option<(&[u8], &[u8])>,
        max_string_length: Option<u32>,
        total_string_length: Option<u64>,
    ) -> Self {
        let mut stats = Self {
            min: Bound::EMPTY,
            max: Bound::EMPTY,
            min_type: packed.min_type(min_max.is_some()),
            max_type: packed.max_type(min_max.is_some()),
            has_unicode: packed.has_unicode(),
            has_max_string_length: max_string_length.is_some(),
            max_string_length: max_string_length.unwrap_or(0),
            has_min_string_length: false,
            min_string_length: 0,
            has_total_string_length: total_string_length.is_some(),
            total_string_length: total_string_length.unwrap_or(0),
        };
        if let Some((min, max)) = min_max {
            stats.min = Bound::new(min);
            stats.max = Bound::new(max);
        }
        if let Some(length) = packed.min_string_length() {
            stats.has_min_string_length = true;
            stats.min_string_length = length;
        }
        stats
    }

    /// The parts of the packed form of storage version v2.0.0 (`StringStats::Serialize`):
    /// the packed field and, when both bounds are set, the bounds truncated to 12 bytes.
    pub(super) fn to_packed(&self) -> (PackedStringStats, Option<[u8; 2 * MAX_STRING_MINMAX_SIZE]>) {
        let mut packed = PackedStringStats(0);
        packed.set_has_unicode(self.has_unicode);
        let mut min_type = self.min_type;
        let mut max_type = self.max_type;
        let mut min_max = None;
        if min_type.is_set() && max_type.is_set() {
            let mut data = [0u8; 2 * MAX_STRING_MINMAX_SIZE];
            let min = truncate_bound(self.min.as_bytes(), &mut min_type);
            let max = truncate_bound(self.max.as_bytes(), &mut max_type);
            packed.set_min_length(min.len());
            packed.set_max_length(max.len());
            data[..min.len()].copy_from_slice(min);
            data[MAX_STRING_MINMAX_SIZE..MAX_STRING_MINMAX_SIZE + max.len()].copy_from_slice(max);
            min_max = Some(data);
        }
        packed.set_min_type(min_type);
        packed.set_max_type(max_type);
        if self.has_min_string_length {
            packed.set_min_string_length(self.min_string_length);
        }
        (packed, min_max)
    }
}

/// `TruncateStatsIfRequired`: a bound longer than 12 bytes keeps its first 12, truncated.
fn truncate_bound<'a>(bytes: &'a [u8], ty: &mut StringStatsType) -> &'a [u8] {
    if bytes.len() > MAX_STRING_MINMAX_SIZE {
        *ty = StringStatsType::TruncatedStats;
        &bytes[..MAX_STRING_MINMAX_SIZE]
    } else {
        bytes
    }
}

/// The flags and lengths of the v2.0.0 string statistics, packed into one integer
/// (DuckDB's `StringStatsField`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PackedStringStats(pub u32);

impl PackedStringStats {
    const NO_UNICODE_FLAG: u32 = 1;
    const MIN_EXACT_OR_EMPTY_FLAG: u32 = 1 << 1;
    const MAX_EXACT_OR_EMPTY_FLAG: u32 = 1 << 2;
    const LENGTH_MASK: u32 = 0xF;
    const MIN_LENGTH_POSITION: u32 = 3;
    const MAX_LENGTH_POSITION: u32 = 7;
    const MIN_STRING_LENGTH_POSITION: u32 = 11;
    const MIN_STRING_LENGTH_MASK: u32 = MAXIMUM_MIN_STRING_LENGTH << Self::MIN_STRING_LENGTH_POSITION;

    fn set_flag(&mut self, flag: u32, set: bool) {
        if set {
            self.0 |= flag;
        } else {
            self.0 &= !flag;
        }
    }

    fn set_has_unicode(&mut self, has_unicode: bool) {
        self.set_flag(Self::NO_UNICODE_FLAG, !has_unicode);
    }

    fn has_unicode(self) -> bool {
        self.0 & Self::NO_UNICODE_FLAG == 0
    }

    /// One bit per bound: set for exact or empty, clear for truncated or unknown; whether
    /// the bounds are stored tells the two apart.
    fn set_min_type(&mut self, ty: StringStatsType) {
        let set = matches!(ty, StringStatsType::ExactStats | StringStatsType::EmptyStats);
        self.set_flag(Self::MIN_EXACT_OR_EMPTY_FLAG, set);
    }

    fn set_max_type(&mut self, ty: StringStatsType) {
        let set = matches!(ty, StringStatsType::ExactStats | StringStatsType::EmptyStats);
        self.set_flag(Self::MAX_EXACT_OR_EMPTY_FLAG, set);
    }

    fn bound_type(self, flag: u32, has_bound: bool) -> StringStatsType {
        match (self.0 & flag != 0, has_bound) {
            (true, true) => StringStatsType::ExactStats,
            (true, false) => StringStatsType::EmptyStats,
            (false, true) => StringStatsType::TruncatedStats,
            (false, false) => StringStatsType::NoStats,
        }
    }

    fn min_type(self, has_min: bool) -> StringStatsType {
        self.bound_type(Self::MIN_EXACT_OR_EMPTY_FLAG, has_min)
    }

    fn max_type(self, has_max: bool) -> StringStatsType {
        self.bound_type(Self::MAX_EXACT_OR_EMPTY_FLAG, has_max)
    }

    fn set_length(&mut self, position: u32, length: usize) {
        debug_assert!(length <= MAX_STRING_MINMAX_SIZE);
        self.0 =
            (self.0 & !(Self::LENGTH_MASK << position)) | ((length as u32 & Self::LENGTH_MASK) << position);
    }

    fn set_min_length(&mut self, length: usize) {
        self.set_length(Self::MIN_LENGTH_POSITION, length);
    }

    fn set_max_length(&mut self, length: usize) {
        self.set_length(Self::MAX_LENGTH_POSITION, length);
    }

    /// The stored length of a bound; more than 12 is a corrupt file.
    pub(super) fn length(self, is_min: bool) -> Option<usize> {
        let position = if is_min {
            Self::MIN_LENGTH_POSITION
        } else {
            Self::MAX_LENGTH_POSITION
        };
        let length = ((self.0 >> position) & Self::LENGTH_MASK) as usize;
        (length <= MAX_STRING_MINMAX_SIZE).then_some(length)
    }

    /// Stores the length plus one (zero means unknown); lengths of
    /// [`MAXIMUM_MIN_STRING_LENGTH`] or more are stored as that value.
    fn set_min_string_length(&mut self, length: u32) {
        let stored = if length >= MAXIMUM_MIN_STRING_LENGTH {
            MAXIMUM_MIN_STRING_LENGTH
        } else {
            length + 1
        };
        self.0 = (self.0 & !Self::MIN_STRING_LENGTH_MASK)
            | ((stored << Self::MIN_STRING_LENGTH_POSITION) & Self::MIN_STRING_LENGTH_MASK);
    }

    /// The minimum length, `u32::MAX` for "at least [`MAXIMUM_MIN_STRING_LENGTH`]".
    fn min_string_length(self) -> Option<u32> {
        match (self.0 & Self::MIN_STRING_LENGTH_MASK) >> Self::MIN_STRING_LENGTH_POSITION {
            0 => None,
            MAXIMUM_MIN_STRING_LENGTH => Some(u32::MAX),
            stored => Some(stored - 1),
        }
    }
}

/// A writer's bound of `size` bytes, of which it keeps the first 12 (`ReadWriterStats`).
fn writer_bound(data: &[u8; MAX_STRING_MINMAX_SIZE], size: usize) -> (Bound, StringStatsType) {
    if size <= MAX_STRING_MINMAX_SIZE {
        (Bound::new(&data[..size]), StringStatsType::ExactStats)
    } else {
        (Bound::new(data), StringStatsType::TruncatedStats)
    }
}

/// `StringStats::MergeStats`: merges one bound of `source` into `target`.
fn merge_bound(
    target: &mut Bound,
    target_type: &mut StringStatsType,
    source: &Bound,
    source_type: StringStatsType,
    is_min: bool,
) {
    use StringStatsType::{EmptyStats, NoStats, TruncatedStats};
    if *target_type == NoStats || source_type == NoStats {
        *target_type = NoStats;
        return;
    }
    if source_type == EmptyStats {
        return;
    }
    if *target_type == EmptyStats {
        target.clone_from(source);
        *target_type = source_type;
        return;
    }
    let (source_bytes, target_bytes) = (source.as_bytes(), target.as_bytes());
    let comparison = source_bytes.cmp(target_bytes);
    if comparison == Ordering::Equal {
        if *target_type == TruncatedStats || source_type == TruncatedStats {
            *target_type = TruncatedStats;
        }
        return;
    }
    let mut new_is_more_extreme = if is_min {
        comparison == Ordering::Less
    } else {
        comparison == Ordering::Greater
    };
    // For the max, a truncated prefix stands for unknown longer values and stays the bound.
    let common = source_bytes.len().min(target_bytes.len());
    if !is_min && source_bytes[..common] == target_bytes[..common] {
        new_is_more_extreme = if comparison == Ordering::Less {
            source_type == TruncatedStats
        } else {
            *target_type != TruncatedStats
        };
    }
    if new_is_more_extreme {
        target.clone_from(source);
        *target_type = source_type;
    }
}

/// `StringStats::CompareStringStats`: a truncated bound is compared with as many bytes of
/// `input` as it has.
pub fn compare_string_stats(input: &[u8], bound: &[u8], ty: StringStatsType) -> Ordering {
    if ty == StringStatsType::TruncatedStats && input.len() > bound.len() {
        return input[..bound.len()].cmp(bound);
    }
    input.cmp(bound)
}

/// `StringStats::CheckZonemap` for one constant.
fn check_bounds(
    min: &[u8],
    min_type: StringStatsType,
    max: &[u8],
    max_type: StringStatsType,
    op: CompareOp,
    constant: &[u8],
) -> FilterPropagateResult {
    use FilterPropagateResult::{FilterAlwaysFalse, FilterAlwaysTrue, NoPruningPossible};
    use StringStatsType::ExactStats;
    let min_comp = compare_string_stats(constant, min, min_type);
    let max_comp = compare_string_stats(constant, max, max_type);
    let exact_match = min_comp == Ordering::Equal
        && max_comp == Ordering::Equal
        && min_type == ExactStats
        && max_type == ExactStats;
    match op {
        CompareOp::Equal => {
            if exact_match {
                FilterAlwaysTrue
            } else if min_comp != Ordering::Less && max_comp != Ordering::Greater {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
        CompareOp::NotEqual => {
            if min_comp == Ordering::Less || max_comp == Ordering::Greater {
                FilterAlwaysTrue
            } else if exact_match {
                FilterAlwaysFalse
            } else {
                NoPruningPossible
            }
        }
        CompareOp::GreaterThan => {
            if max_comp == Ordering::Less || (max_comp == Ordering::Equal && max_type != ExactStats) {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
        CompareOp::GreaterThanOrEqual => {
            if max_comp == Ordering::Greater {
                FilterAlwaysFalse
            } else {
                NoPruningPossible
            }
        }
        CompareOp::LessThan => {
            // A truncated prefix is itself a lower bound. Only an
            // extension of that prefix could be greater than the minimum.
            if min_comp == Ordering::Greater
                || (min_comp == Ordering::Equal && min_type != ExactStats && constant.len() > min.len())
            {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
        CompareOp::LessThanOrEqual => {
            if min_comp == Ordering::Less {
                FilterAlwaysFalse
            } else {
                NoPruningPossible
            }
        }
    }
}

/// `LegacyReadMinMax`: the bound without its trailing zero bytes.
fn legacy_read(data: &[u8; LEGACY_MAX_STRING_MINMAX_SIZE]) -> &[u8] {
    let length = data
        .iter()
        .rposition(|&byte| byte != 0)
        .map_or(0, |last| last + 1);
    &data[..length]
}

/// `LegacyGetMinMaxType`: min above max means no values, 0x00.. to 0xFF.. nothing known;
/// bounds as long as the longest value (at most 8 bytes) are exact.
fn legacy_min_max_type(
    min: [u8; LEGACY_MAX_STRING_MINMAX_SIZE],
    max: [u8; LEGACY_MAX_STRING_MINMAX_SIZE],
    has_max_string_length: bool,
    max_string_length: u32,
) -> StringStatsType {
    if min[0] > max[0] {
        return StringStatsType::EmptyStats;
    }
    if min.iter().all(|&byte| byte == 0x00) && max.iter().all(|&byte| byte == 0xFF) {
        return StringStatsType::NoStats;
    }
    let length = max_string_length as usize;
    if has_max_string_length
        && length <= LEGACY_MAX_STRING_MINMAX_SIZE
        && (length == 0 || (min[length - 1] != 0 && max[length - 1] != 0))
    {
        return StringStatsType::ExactStats;
    }
    StringStatsType::TruncatedStats
}

/// Collects the statistics of the string values appended to a segment before they are
/// merged into its statistics (DuckDB's `StatsWriter<string_t>`). Min and max are the
/// values whose first 12 bytes, zero padded, are smallest and largest, the length breaking
/// ties. GEOMETRY columns collect geometry statistics instead.
#[derive(Clone, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the flags of DuckDB's StatsWriter<string_t>"
)]
pub struct StringStatsWriter {
    min: [u8; MAX_STRING_MINMAX_SIZE],
    max: [u8; MAX_STRING_MINMAX_SIZE],
    min_size: usize,
    max_size: usize,
    is_set: bool,
    has_unicode: bool,
    max_string_length: u32,
    min_string_length: u32,
    total_string_length: u64,
    is_varchar: bool,
    has_null: bool,
    has_valid: bool,
    geometry: Option<GeometryStats>,
}

/// The first 12 bytes of a value, zero padded: the inline part of a `string_t`.
#[inline]
fn inline_prefix(bytes: &[u8]) -> [u8; MAX_STRING_MINMAX_SIZE] {
    let mut prefix = [0; MAX_STRING_MINMAX_SIZE];
    let length = bytes.len().min(MAX_STRING_MINMAX_SIZE);
    prefix[..length].copy_from_slice(&bytes[..length]);
    prefix
}

impl StringStatsWriter {
    /// A writer for values of `ty`.
    pub fn new(ty: &LogicalType) -> Self {
        let mut writer = Self::strings(ty.id() == LogicalTypeId::Varchar);
        if ty.id() == LogicalTypeId::Geometry {
            writer.geometry = Some(GeometryStats::empty());
        }
        writer
    }

    fn strings(is_varchar: bool) -> Self {
        Self {
            min: [0; MAX_STRING_MINMAX_SIZE],
            max: [0; MAX_STRING_MINMAX_SIZE],
            min_size: 0,
            max_size: 0,
            is_set: false,
            has_unicode: false,
            max_string_length: 0,
            min_string_length: MAXIMUM_MIN_STRING_LENGTH,
            total_string_length: 0,
            is_varchar,
            has_null: false,
            has_valid: false,
            geometry: None,
        }
    }

    /// Forgets the values seen so far (`StatsWriter::Clear`).
    pub fn clear(&mut self) {
        let geometry = self.geometry.is_some();
        *self = Self::strings(self.is_varchar);
        if geometry {
            self.geometry = Some(GeometryStats::empty());
        }
    }

    /// Records a NULL.
    pub fn set_has_null(&mut self) {
        self.has_null = true;
    }

    /// Records a value (`StatsWriter<string_t>::Update`). VARCHAR values are checked to be
    /// valid UTF-8 until one with non-ASCII characters is met.
    #[inline]
    pub fn update(&mut self, bytes: &[u8]) -> Result<()> {
        if self.is_varchar
            && !self.has_unicode
            && !bytes.is_ascii()
            && let UnicodeType::Invalid(_) = analyze(bytes)
        {
            return Err(invalid_unicode_error(bytes, "segment statistics update"));
        }
        self.update_value(bytes);
        Ok(())
    }

    /// `update` for a value known to be valid: VARCHAR values of a `Value` are.
    fn update_value(&mut self, bytes: &[u8]) {
        self.has_valid = true;
        if let Some(geometry) = &mut self.geometry {
            geometry.update(bytes);
            return;
        }
        let size = bytes.len();
        let prefix = inline_prefix(bytes);
        if self.is_set {
            let min_cmp = prefix.cmp(&self.min);
            if min_cmp == Ordering::Less || (min_cmp == Ordering::Equal && size < self.min_size) {
                self.min = prefix;
                self.min_size = size;
            }
            let max_cmp = prefix.cmp(&self.max);
            if max_cmp == Ordering::Greater || (max_cmp == Ordering::Equal && size > self.max_size) {
                self.max = prefix;
                self.max_size = size;
            }
        } else {
            self.min = prefix;
            self.max = prefix;
            self.min_size = size;
            self.max_size = size;
            self.is_set = true;
        }
        let length = u32::try_from(size).unwrap_or(u32::MAX);
        self.max_string_length = self.max_string_length.max(length);
        self.min_string_length = self.min_string_length.min(length);
        self.total_string_length += size as u64;
        if self.is_varchar && !self.has_unicode && !bytes.is_ascii() {
            self.has_unicode = true;
        }
    }

    /// Records a value already passed to `update`: only the total length counts it again
    /// (`StatsWriter<string_t>::UpdateRepeated`).
    #[inline]
    pub fn update_repeated(&mut self, bytes: &[u8]) -> Result<()> {
        if self.geometry.is_some() {
            return self.update(bytes);
        }
        self.has_valid = true;
        self.total_string_length += bytes.len() as u64;
        Ok(())
    }

    /// Merges what was seen into `stats` (`StatsWriter<string_t>::Merge`).
    pub fn merge_into(&self, stats: &mut BaseStatistics) {
        if self.has_null {
            stats.set_has_null_fast();
        }
        if self.has_valid {
            stats.set_has_no_null_fast();
        }
        if let Some(geometry) = &self.geometry {
            if let Some(target) = stats.geometry_mut() {
                target.merge(geometry);
            }
        } else if let Some(target) = stats.string_mut() {
            target.merge_writer(self);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(values: &[&[u8]]) -> StringStats {
        let mut writer = StringStatsWriter::strings(true);
        for value in values {
            writer.update(value).unwrap();
        }
        let mut stats = StringStats::empty();
        stats.merge_writer(&writer);
        stats
    }

    #[test]
    fn bounds_lengths_and_unicode_are_tracked() {
        let stats = written(&[b"hello world, again", b"abc"]);
        assert_eq!(stats.min(), Some(&b"abc"[..]));
        assert_eq!(stats.min_type(), StringStatsType::ExactStats);
        assert_eq!(stats.max(), Some(&b"hello world,"[..]));
        assert_eq!(stats.max_type(), StringStatsType::TruncatedStats);
        assert_eq!(stats.max_string_length, 18);
        assert_eq!(stats.min_string_length(), Some(3));
        assert_eq!(stats.total_string_length(), Some(21));
        assert!(!stats.has_unicode);
        let mut writer = StringStatsWriter::strings(true);
        let error = writer.update(b"a\xff\xfeb").unwrap_err();
        assert_eq!(
            error.raw_message(),
            "Invalid unicode (byte sequence mismatch) detected in segment statistics update"
        );
        writer.update("ünï".as_bytes()).unwrap();
        assert!(writer.has_unicode);
    }

    #[test]
    fn the_shorter_value_wins_a_tie_of_prefixes() {
        // Both values start with the same 12 bytes: the shorter one is the exact minimum.
        let stats = written(&[b"abcdefghijklz", b"abcdefghijkl"]);
        assert_eq!(stats.min(), Some(&b"abcdefghijkl"[..]));
        assert_eq!(stats.min_type(), StringStatsType::ExactStats);
        assert_eq!(stats.max_type(), StringStatsType::TruncatedStats);
    }

    #[test]
    fn a_truncated_max_stays_above_its_extensions() {
        let mut stats = written(&[b"abcdefghijklmnop"]);
        stats.merge(
            &StringStats::from_constant(b"abcdefghijklm", true),
            StatsMergeType::MergeStats,
        );
        assert_eq!(stats.max(), Some(&b"abcdefghijkl"[..]));
        assert_eq!(stats.max_type(), StringStatsType::TruncatedStats);
    }

    #[test]
    fn zonemaps_use_exact_bounds() {
        let stats = written(&[b"b", b"d"]);
        assert_eq!(
            stats.check_zonemap(CompareOp::Equal, &[b"a"]),
            FilterPropagateResult::FilterAlwaysFalse
        );
        assert_eq!(
            stats.check_zonemap(CompareOp::Equal, &[b"c"]),
            FilterPropagateResult::NoPruningPossible
        );
        assert_eq!(
            stats.check_zonemap(CompareOp::GreaterThan, &[b"d"]),
            FilterPropagateResult::FilterAlwaysFalse
        );
        let constant = StringStats::from_constant(b"x", true);
        assert_eq!(
            constant.check_zonemap(CompareOp::Equal, &[b"x"]),
            FilterPropagateResult::FilterAlwaysTrue
        );
    }

    #[test]
    fn upper_bound_of_truncated_maximum() {
        let exact = written(&[b"b", b"d"]);
        assert_eq!(exact.upper_bound().as_deref(), Some(&b"d"[..]));
        let mut truncated = written(&[b"abcdefghijklmnop"]);
        assert_eq!(truncated.upper_bound().as_deref(), Some(&b"abcdefghijkm"[..]));
        truncated.set_max(&[b'a', 0xFF, 0xFF], StringStatsType::TruncatedStats);
        assert_eq!(truncated.upper_bound().as_deref(), Some(&b"b"[..]));
        truncated.set_max(&[0xFF; 3], StringStatsType::TruncatedStats);
        assert_eq!(truncated.upper_bound(), None);
    }

    #[test]
    fn legacy_bounds_round_trip() {
        let stats = written(&[b"abc", b"abd"]);
        let (min, max) = (stats.legacy_bound(true), stats.legacy_bound(false));
        assert_eq!(&min, b"abc\0\0\0\0\0");
        let read = StringStats::from_legacy(&min, &max, false, true, 3);
        assert_eq!(read.min(), Some(&b"abc"[..]));
        assert_eq!(read.min_type(), StringStatsType::ExactStats);
        assert_eq!(StringStats::empty().legacy_bound(true), [0xFF; 8]);
        assert_eq!(StringStats::unknown().legacy_bound(false), [0xFF; 8]);
    }

    #[test]
    fn packed_fields_round_trip() {
        let stats = written(&[b"hello world, again", b"abc"]);
        let (packed, min_max) = stats.to_packed();
        let min_max = min_max.unwrap();
        let read = StringStats::from_packed(
            packed,
            Some((
                &min_max[..packed.length(true).unwrap()],
                &min_max[MAX_STRING_MINMAX_SIZE..MAX_STRING_MINMAX_SIZE + packed.length(false).unwrap()],
            )),
            Some(stats.max_string_length),
            stats.total_string_length(),
        );
        assert_eq!(read, stats);
        let (packed, min_max) = StringStats::empty().to_packed();
        assert!(min_max.is_none());
        let read = StringStats::from_packed(packed, None, Some(0), Some(0));
        assert_eq!(read, StringStats::empty());
    }
}
