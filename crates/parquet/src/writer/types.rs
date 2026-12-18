//! How DuckDB values become Parquet values (the `SRC`/`TGT` operator pairs of DuckDB's
//! `StandardColumnWriter`: `ParquetCastOperator`, `FloatingPointOperator`,
//! `ParquetStringOperator`, `ParquetUUIDOperator`, `ParquetIntervalOperator`,
//! `ParquetTimeTZOperator`, `ParquetHugeintOperator`, ...).

use std::hash::Hash;
use std::marker::PhantomData;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::{NativeType, Vector};

use super::stats::{
    BytesStatistics, NoStatistics, NumericStatistics, StatValue, StringStatistics, WriterStatistics,
};
use crate::thrift::Type;

/// The encodings a column type can use when it is not dictionary encoded (V2 files).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackEncoding {
    Plain,
    DeltaBinaryPacked,
    DeltaLengthByteArray,
    ByteStreamSplit,
}

/// A DuckDB column type as written to Parquet.
pub trait WriteType: Send + std::fmt::Debug + 'static {
    /// The value in the DuckDB vector (`SRC`).
    type Src<'a>: Copy;
    /// The dictionary identity of a source value (`PrimitiveDictionary` compares `SRC`s).
    type Key: Eq + Hash + Send + std::fmt::Debug;
    /// The statistics collected over the Parquet values.
    type Stats: WriterStatistics + std::fmt::Debug + 'static;

    const PARQUET_TYPE: Type;
    /// The encoding of V2 files when the dictionary is not used.
    const FALLBACK: FallbackEncoding;

    fn new_stats() -> Self::Stats;
    /// What `get` reads the values of a vector from (its typed slice, or the vector).
    type Batch<'a>: Copy;
    fn batch(vector: &Vector) -> Self::Batch<'_>;
    fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_>;
    fn src(vector: &Vector, row: usize) -> Self::Src<'_> {
        Self::get(Self::batch(vector), row)
    }
    fn key(src: Self::Src<'_>) -> Self::Key;
    /// The dictionary index of a value (without building its key when it can be
    /// looked up by reference).
    fn lookup(indexes: &FastMap<Self::Key, u32>, src: Self::Src<'_>) -> Option<u32> {
        indexes.get(&Self::key(src)).copied()
    }
    /// Appends the plain encoding of the Parquet value (`WriteToStream`).
    fn write_plain(src: Self::Src<'_>, out: &mut Vec<u8>) -> Result<()>;
    /// Updates the statistics with the value (`HandleStats`).
    fn update_stats(stats: &mut Self::Stats, src: Self::Src<'_>) -> Result<()>;
    /// The xxHash64 of the Parquet value for bloom filters (`XXHash64`).
    fn hash(src: Self::Src<'_>) -> Result<u64>;
    /// How many hashes a value adds to the bloom filter (`BloomFilterEntriesPerValue`).
    const BLOOM_ENTRIES_PER_VALUE: usize = 1;
    /// A second hash of the value for the bloom filter (`GetExtraBloomFilterHash`).
    fn extra_hash(src: Self::Src<'_>) -> Option<u64> {
        let _ = src;
        None
    }
    /// The estimated plain size of a value (`GetRowSize`).
    fn row_size(src: Self::Src<'_>) -> usize;
    /// The bytes of a string value (`DlbaEncoder::GetStringSize` uses their length).
    fn string_bytes(src: Self::Src<'_>) -> Option<&[u8]> {
        let _ = src;
        None
    }
    /// The Parquet value as an integer for `DELTA_BINARY_PACKED`.
    fn delta_value(src: Self::Src<'_>) -> Result<i64> {
        let _ = src;
        Err(Error::internal("DbpEncoder should only be used with integers"))
    }
    /// Whether the plain encoding has a constant size (`TypeIsConstantSize`).
    fn is_constant_size() -> bool {
        true
    }
    /// Whether the column chunk gets statistics at all (`InitializeStats` is not null).
    const HAS_STATISTICS: bool = true;
    /// Whether dictionary-encoded values update the statistics per row instead of once per
    /// distinct value (`STATS_PER_OCCURRENCE`: floating point statistics count every NaN).
    const STATS_PER_OCCURRENCE: bool = false;
}

/// A fast hasher for the dictionaries (multiply-rotate with a final fold).
#[derive(Default, Clone, Copy, Debug)]
pub struct FastHasher(u64);

const FAST_HASH_K: u64 = 0xf135_7aea_2e62_a9c5;

impl FastHasher {
    #[inline]
    fn add(&mut self, value: u64) {
        self.0 = (self.0.rotate_left(26) ^ value).wrapping_mul(FAST_HASH_K);
    }
}

impl std::hash::Hasher for FastHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rest) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.add(u64::from_le_bytes(*chunk));
        }
        if !rest.is_empty() {
            let mut last = [0u8; 8];
            last[..rest.len()].copy_from_slice(rest);
            self.add(u64::from_le_bytes(last));
        }
    }
    #[inline]
    fn write_u8(&mut self, value: u8) {
        self.add(u64::from(value));
    }
    #[inline]
    fn write_u16(&mut self, value: u16) {
        self.add(u64::from(value));
    }
    #[inline]
    fn write_u32(&mut self, value: u32) {
        self.add(u64::from(value));
    }
    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }
    #[inline]
    fn write_usize(&mut self, value: usize) {
        self.add(value as u64);
    }
    #[inline]
    fn finish(&self) -> u64 {
        let folded = u128::from(self.0) * u128::from(FAST_HASH_K);
        (folded as u64) ^ ((folded >> 64) as u64)
    }
}

/// The hash map of the dictionaries.
pub type FastMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<FastHasher>>;

/// `XXH64(data, len, 0)`.
pub fn xxhash64(bytes: &[u8]) -> u64 {
    twox_hash::XxHash64::oneshot(0, bytes)
}

/// An integer or floating-point Parquet value.
pub trait PlainNative: StatValue + Copy + Send + std::fmt::Debug + 'static {
    fn to_le(self, out: &mut Vec<u8>);
    fn as_delta(self) -> i64;
}

macro_rules! plain_native {
    ($($ty:ty),*) => {$(
        impl PlainNative for $ty {
            #[inline]
            fn to_le(self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            #[inline]
            fn as_delta(self) -> i64 {
                self as i64
            }
        }
    )*};
}
plain_native!(i32, i64, u32, u64, f32, f64);

/// How a fixed-width DuckDB value converts to a Parquet value.
pub trait NumericCast: Send + std::fmt::Debug + 'static {
    type Src: NativeType + Copy + Eq + Hash + std::fmt::Debug;
    type Tgt: PlainNative;
    const PARQUET_TYPE: Type;
    const FALLBACK: FallbackEncoding;
    /// Whether the source type is signed (only then the deprecated min/max are written).
    const SIGNED: bool;
    /// Whether the column gets statistics (`InitializeStats` of the operator).
    const HAS_STATISTICS: bool = true;
    fn cast(src: Self::Src) -> Result<Self::Tgt>;
}

/// A `StandardColumnWriter<SRC, TGT, ParquetCastOperator>`.
#[derive(Debug)]
pub struct Numeric<C>(PhantomData<C>);

impl<C: NumericCast> WriteType for Numeric<C> {
    type Src<'a> = C::Src;
    type Key = C::Src;
    type Stats = NumericStatistics<C::Tgt>;
    const PARQUET_TYPE: Type = C::PARQUET_TYPE;
    const FALLBACK: FallbackEncoding = C::FALLBACK;
    const HAS_STATISTICS: bool = C::HAS_STATISTICS;

    fn new_stats() -> Self::Stats {
        NumericStatistics::new(C::SIGNED, false)
    }
    type Batch<'a> = &'a [C::Src];
    #[inline]
    fn batch(vector: &Vector) -> Self::Batch<'_> {
        vector.values::<C::Src>()
    }
    #[inline]
    fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_> {
        batch[row]
    }
    #[inline]
    fn key(src: C::Src) -> C::Src {
        src
    }
    #[inline]
    fn write_plain(src: C::Src, out: &mut Vec<u8>) -> Result<()> {
        C::cast(src)?.to_le(out);
        Ok(())
    }
    #[inline]
    fn update_stats(stats: &mut Self::Stats, src: C::Src) -> Result<()> {
        stats.update(C::cast(src)?);
        Ok(())
    }
    fn hash(src: C::Src) -> Result<u64> {
        let mut bytes = Vec::with_capacity(8);
        C::cast(src)?.to_le(&mut bytes);
        Ok(xxhash64(&bytes))
    }
    fn row_size(_: C::Src) -> usize {
        size_of::<C::Tgt>()
    }
    fn delta_value(src: C::Src) -> Result<i64> {
        Ok(C::cast(src)?.as_delta())
    }
}

macro_rules! numeric_cast {
    ($(#[$meta:meta])* $name:ident, $src:ty => $tgt:ty, $parquet:ident, $fallback:ident, $signed:expr, |$value:ident| $body:expr) => {
        numeric_cast!($(#[$meta])* $name, $src => $tgt, $parquet, $fallback, $signed, true, |$value| $body);
    };
    ($(#[$meta:meta])* $name:ident, $src:ty => $tgt:ty, $parquet:ident, $fallback:ident, $signed:expr, $stats:expr, |$value:ident| $body:expr) => {
        $(#[$meta])*
        #[derive(Debug)]
        pub struct $name;

        impl NumericCast for $name {
            type Src = $src;
            type Tgt = $tgt;
            const PARQUET_TYPE: Type = Type::$parquet;
            const FALLBACK: FallbackEncoding = FallbackEncoding::$fallback;
            const SIGNED: bool = $signed;
            const HAS_STATISTICS: bool = $stats;
            #[inline]
            fn cast($value: $src) -> Result<$tgt> {
                $body
            }
        }
    };
}

numeric_cast!(
    /// TINYINT as INT32.
    TinyInt, i8 => i32, INT32, DeltaBinaryPacked, true, |value| Ok(i32::from(value))
);
numeric_cast!(
    /// SMALLINT (and DECIMAL(4)) as INT32.
    SmallInt, i16 => i32, INT32, DeltaBinaryPacked, true, |value| Ok(i32::from(value))
);
numeric_cast!(
    /// INTEGER, DATE and DECIMAL(9) as INT32.
    Integer, i32 => i32, INT32, DeltaBinaryPacked, true, |value| Ok(value)
);
numeric_cast!(
    /// BIGINT, TIME, TIMESTAMP(_TZ/_MS/_NS) and DECIMAL(18) as INT64.
    BigInt, i64 => i64, INT64, DeltaBinaryPacked, true, |value| Ok(value)
);
numeric_cast!(
    /// UTINYINT as INT32.
    UTinyInt, u8 => i32, INT32, DeltaBinaryPacked, false, |value| Ok(i32::from(value))
);
numeric_cast!(
    /// USMALLINT as INT32.
    USmallInt, u16 => i32, INT32, DeltaBinaryPacked, false, |value| Ok(i32::from(value))
);
numeric_cast!(
    /// UINTEGER as INT32 (bit pattern).
    UInteger, u32 => u32, INT32, DeltaBinaryPacked, false, |value| Ok(value)
);
numeric_cast!(
    /// UBIGINT as INT64 (bit pattern).
    UBigInt, u64 => u64, INT64, DeltaBinaryPacked, false, |value| Ok(value)
);
numeric_cast!(
    /// `TIMESTAMP_S` as INT64 microseconds (`ParquetTimestampSOperator`).
    TimestampSec, i64 => i64, INT64, DeltaBinaryPacked, true, |value| {
        // `FromEpochSecondsPossiblyInfinite` keeps the infinities and scales the rest.
        if value == i64::MAX || value == -i64::MAX {
            return Ok(value);
        }
        value
            .checked_mul(1_000_000)
            .ok_or_else(|| Error::conversion("Could not convert Timestamp(S) to Timestamp(US)"))
    }
);
numeric_cast!(
    /// TIME WITH TIME ZONE as INT64 UTC microseconds of the day (`ParquetTimeTZOperator`,
    /// `Time::NormalizeTimeTZ`), with the minimum and maximum of those values as statistics
    /// (`NumericStatisticsState<int64_t, int64_t>`).
    TimeTz, i64 => i64, INT64, DeltaBinaryPacked, true, |value| {
        const MICROS_PER_DAY: i64 = 86_400_000_000;
        let time = roastedduck_types::TimeTz(value as u64);
        let shift = -i64::from(time.offset()) * 1_000_000;
        let mut micros = time.time().0 + (shift - (shift / MICROS_PER_DAY) * MICROS_PER_DAY);
        if micros >= MICROS_PER_DAY {
            micros -= MICROS_PER_DAY;
        } else if micros < 0 {
            micros += MICROS_PER_DAY;
        }
        Ok(micros)
    }
);

/// A timestamp written as an Impala INT96 (`WRITE_TIMESTAMP_AS_INT96`,
/// `ParquetTimestamp*Int96Operator` and `TimestampToImpalaTimestamp`): nanoseconds of the day,
/// then the Julian day, without statistics. `UNIT` is the source's ticks per second (1 for
/// `TIMESTAMP_S`, 1,000 for `_MS`, 1,000,000 for microseconds, 1,000,000,000 for `_NS`).
#[derive(Debug)]
pub struct TimestampInt96<const UNIT: u64>;

/// `JULIAN_TO_UNIX_EPOCH_DAYS`.
const JULIAN_TO_UNIX_EPOCH_DAYS: i64 = 2_440_588;

impl<const UNIT: u64> TimestampInt96<UNIT> {
    /// The 12 bytes of the INT96 value of a source timestamp.
    fn impala(value: i64) -> Result<[u8; 12]> {
        const MICROS_PER_DAY: i64 = 86_400_000_000;
        let infinite = |value: i64| value == i64::MAX || value == -i64::MAX;
        // The operators' conversions to microseconds (`parquet_write_operators.hpp`).
        let micros = match UNIT {
            // `FromEpochSecondsPossiblyInfinite` keeps the infinities.
            1 if infinite(value) => value,
            1 => value
                .checked_mul(1_000_000)
                .ok_or_else(|| Error::conversion("Could not convert Timestamp(S) to Timestamp(US)"))?,
            // `FromEpochMsPossiblyInfinite` does not: an infinity overflows the multiplication.
            1_000 => value
                .checked_mul(1_000)
                .ok_or_else(|| Error::conversion("Could not convert Timestamp(MS) to Timestamp(US)"))?,
            // `FromEpochNanoSecondsPossiblyInfinite` divides, so an infinity becomes finite.
            1_000_000_000 => value / 1_000,
            _ => value,
        };
        // `TimestampToImpalaTimestamp` takes `Timestamp::GetTime`, which rejects the
        // infinities (`parquet_timestamp.cpp`, `timestamp.cpp`).
        if infinite(micros) {
            return Err(Error::conversion("Can't get TIME of infinite TIMESTAMP"));
        }
        let days = micros.div_euclid(MICROS_PER_DAY);
        let time = micros.rem_euclid(MICROS_PER_DAY);
        let mut bytes = [0u8; 12];
        bytes[..8].copy_from_slice(&((time as u64).wrapping_mul(1_000)).to_le_bytes());
        bytes[8..].copy_from_slice(&((days + JULIAN_TO_UNIX_EPOCH_DAYS) as u32).to_le_bytes());
        Ok(bytes)
    }
}

impl<const UNIT: u64> WriteType for TimestampInt96<UNIT> {
    type Src<'a> = i64;
    type Key = i64;
    type Stats = NoStatistics;
    const PARQUET_TYPE: Type = Type::INT96;
    const FALLBACK: FallbackEncoding = FallbackEncoding::Plain;
    const HAS_STATISTICS: bool = false;

    fn new_stats() -> NoStatistics {
        NoStatistics
    }
    type Batch<'a> = &'a [i64];
    fn batch(vector: &Vector) -> Self::Batch<'_> {
        vector.values::<i64>()
    }
    fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_> {
        batch[row]
    }
    fn key(src: i64) -> i64 {
        src
    }
    fn write_plain(src: i64, out: &mut Vec<u8>) -> Result<()> {
        out.extend_from_slice(&Self::impala(src)?);
        Ok(())
    }
    fn update_stats(_: &mut NoStatistics, _: i64) -> Result<()> {
        Ok(())
    }
    fn hash(src: i64) -> Result<u64> {
        Ok(xxhash64(&Self::impala(src)?))
    }
    fn row_size(_: i64) -> usize {
        12
    }
}

/// A floating-point value (`FloatingPointOperator` over `float_na_equal`): NaNs compare
/// equal in the dictionary and do not enter min/max.
#[derive(Debug)]
pub struct Float<T>(PhantomData<T>);

/// The dictionary key of a float (2.0.1's `double_na_equal` / `float_na_equal`): NaNs are one
/// key, and `0.0` and `-0.0` are two, since the comparison checks the sign bit as well.
#[derive(Clone, Copy, Debug)]
pub struct FloatKey(u64, bool);

impl PartialEq for FloatKey {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0 && self.1 == other.1
    }
}
impl Eq for FloatKey {}
impl Hash for FloatKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
        self.1.hash(state);
    }
}

macro_rules! float_type {
    ($ty:ty, $parquet:ident) => {
        impl WriteType for Float<$ty> {
            type Src<'a> = $ty;
            type Key = FloatKey;
            type Stats = NumericStatistics<$ty>;
            const PARQUET_TYPE: Type = Type::$parquet;
            const FALLBACK: FallbackEncoding = FallbackEncoding::ByteStreamSplit;
            const STATS_PER_OCCURRENCE: bool = true;

            fn new_stats() -> Self::Stats {
                NumericStatistics::new(true, true)
            }
            type Batch<'a> = &'a [$ty];
            #[inline]
            fn batch(vector: &Vector) -> Self::Batch<'_> {
                vector.values::<$ty>()
            }
            #[inline]
            fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_> {
                batch[row]
            }
            #[inline]
            fn key(src: $ty) -> FloatKey {
                if src.is_nan() {
                    FloatKey(0, true)
                } else {
                    FloatKey(src.to_bits() as u64, false)
                }
            }
            #[inline]
            fn write_plain(src: $ty, out: &mut Vec<u8>) -> Result<()> {
                out.extend_from_slice(&src.to_le_bytes());
                Ok(())
            }
            #[inline]
            fn update_stats(stats: &mut Self::Stats, src: $ty) -> Result<()> {
                stats.update(src);
                Ok(())
            }
            fn hash(src: $ty) -> Result<u64> {
                Ok(xxhash64(&src.to_le_bytes()))
            }
            fn row_size(_: $ty) -> usize {
                size_of::<$ty>()
            }
        }
    };
}
float_type!(f32, FLOAT);
float_type!(f64, DOUBLE);

/// A 128-bit integer written as DOUBLE without statistics (`ParquetHugeintOperator`).
#[derive(Debug)]
pub struct HugeIntAsDouble<T>(PhantomData<T>);

macro_rules! huge_type {
    ($ty:ty) => {
        impl WriteType for HugeIntAsDouble<$ty> {
            type Src<'a> = $ty;
            type Key = $ty;
            type Stats = NoStatistics;
            const PARQUET_TYPE: Type = Type::DOUBLE;
            const FALLBACK: FallbackEncoding = FallbackEncoding::ByteStreamSplit;

            fn new_stats() -> NoStatistics {
                NoStatistics
            }
            type Batch<'a> = &'a [$ty];
            fn batch(vector: &Vector) -> Self::Batch<'_> {
                vector.values::<$ty>()
            }
            fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_> {
                batch[row]
            }
            fn key(src: $ty) -> $ty {
                src
            }
            fn write_plain(src: $ty, out: &mut Vec<u8>) -> Result<()> {
                out.extend_from_slice(&(src as f64).to_le_bytes());
                Ok(())
            }
            fn update_stats(_: &mut NoStatistics, _: $ty) -> Result<()> {
                Ok(())
            }
            fn hash(src: $ty) -> Result<u64> {
                Ok(xxhash64(&(src as f64).to_le_bytes()))
            }
            fn row_size(_: $ty) -> usize {
                8
            }
        }
    };
}
huge_type!(i128);
huge_type!(u128);

/// VARCHAR / BLOB values (`ParquetStringOperator` / `ParquetBlobOperator`).
#[derive(Debug)]
pub struct Bytes<const BLOB: bool>;

impl<const BLOB: bool> WriteType for Bytes<BLOB> {
    type Src<'a> = &'a [u8];
    type Key = Box<[u8]>;
    type Stats = StringStatistics;
    const PARQUET_TYPE: Type = Type::BYTE_ARRAY;
    const FALLBACK: FallbackEncoding = FallbackEncoding::DeltaLengthByteArray;

    fn new_stats() -> StringStatistics {
        StringStatistics::new(BLOB)
    }
    type Batch<'a> = &'a Vector;
    #[inline]
    fn batch(vector: &Vector) -> Self::Batch<'_> {
        vector
    }
    #[inline]
    fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_> {
        batch.string_bytes(row)
    }
    fn key(src: &[u8]) -> Box<[u8]> {
        src.into()
    }
    #[inline]
    fn lookup(indexes: &FastMap<Box<[u8]>, u32>, src: &[u8]) -> Option<u32> {
        indexes.get(src).copied()
    }
    #[inline]
    fn write_plain(src: &[u8], out: &mut Vec<u8>) -> Result<()> {
        out.extend_from_slice(&(src.len() as u32).to_le_bytes());
        out.extend_from_slice(src);
        Ok(())
    }
    #[inline]
    fn update_stats(stats: &mut StringStatistics, src: &[u8]) -> Result<()> {
        stats.update(src);
        Ok(())
    }
    fn hash(src: &[u8]) -> Result<u64> {
        Ok(xxhash64(src))
    }
    fn row_size(src: &[u8]) -> usize {
        4 + src.len()
    }
    fn string_bytes(src: Self::Src<'_>) -> Option<&[u8]> {
        Some(src)
    }
    fn is_constant_size() -> bool {
        false
    }
}

/// GEOMETRY values: their WKB bytes, with geometry statistics (`ParquetGeometryOperator`).
#[derive(Debug)]
pub struct Geometry;

impl WriteType for Geometry {
    type Src<'a> = &'a [u8];
    type Key = Box<[u8]>;
    type Stats = super::stats::GeoStatistics;
    const PARQUET_TYPE: Type = Type::BYTE_ARRAY;
    const FALLBACK: FallbackEncoding = FallbackEncoding::DeltaLengthByteArray;

    fn new_stats() -> super::stats::GeoStatistics {
        super::stats::GeoStatistics::default()
    }
    type Batch<'a> = &'a Vector;
    #[inline]
    fn batch(vector: &Vector) -> Self::Batch<'_> {
        vector
    }
    #[inline]
    fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_> {
        batch.string_bytes(row)
    }
    fn key(src: &[u8]) -> Box<[u8]> {
        src.into()
    }
    #[inline]
    fn lookup(indexes: &FastMap<Box<[u8]>, u32>, src: &[u8]) -> Option<u32> {
        indexes.get(src).copied()
    }
    #[inline]
    fn write_plain(src: &[u8], out: &mut Vec<u8>) -> Result<()> {
        out.extend_from_slice(&(src.len() as u32).to_le_bytes());
        out.extend_from_slice(src);
        Ok(())
    }
    fn update_stats(stats: &mut super::stats::GeoStatistics, src: &[u8]) -> Result<()> {
        stats.stats.update(src);
        stats.has_stats = true;
        Ok(())
    }
    fn hash(src: &[u8]) -> Result<u64> {
        Ok(xxhash64(src))
    }
    fn row_size(src: &[u8]) -> usize {
        4 + src.len()
    }
    fn string_bytes(src: Self::Src<'_>) -> Option<&[u8]> {
        Some(src)
    }
    fn is_constant_size() -> bool {
        false
    }
}

/// UUIDs as 16 big-endian bytes (`ParquetUUIDOperator`, `BaseUUID::ToBlob`).
#[derive(Debug)]
pub struct Uuid;

fn uuid_bytes(value: i128) -> [u8; 16] {
    ((value as u128) ^ (1u128 << 127)).to_be_bytes()
}

impl WriteType for Uuid {
    type Src<'a> = i128;
    type Key = i128;
    type Stats = BytesStatistics;
    const PARQUET_TYPE: Type = Type::FIXED_LEN_BYTE_ARRAY;
    const FALLBACK: FallbackEncoding = FallbackEncoding::Plain;

    fn new_stats() -> BytesStatistics {
        BytesStatistics::default()
    }
    type Batch<'a> = &'a [i128];
    fn batch(vector: &Vector) -> Self::Batch<'_> {
        vector.values::<i128>()
    }
    fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_> {
        batch[row]
    }
    fn key(src: i128) -> i128 {
        src
    }
    fn write_plain(src: i128, out: &mut Vec<u8>) -> Result<()> {
        out.extend_from_slice(&uuid_bytes(src));
        Ok(())
    }
    fn update_stats(stats: &mut BytesStatistics, src: i128) -> Result<()> {
        stats.update(&uuid_bytes(src));
        Ok(())
    }
    fn hash(src: i128) -> Result<u64> {
        Ok(xxhash64(&uuid_bytes(src)))
    }
    fn row_size(_: i128) -> usize {
        16
    }
}

/// INTERVALs as 12 bytes of months, days and milliseconds (`ParquetIntervalOperator`).
#[derive(Debug)]
pub struct IntervalType;

/// An interval read from a vector slot: months, days, micros.
pub type IntervalParts = (i32, i32, i64);

const MICROS_PER_DAY: i64 = 86_400_000_000;

fn interval_bytes((months, input_days, input_micros): IntervalParts) -> Result<[u8; 12]> {
    let (days, micros) = (input_days, input_micros);
    if days < 0 || months < 0 || micros < 0 {
        return Err(Error::new(
            ErrorKind::Io,
            "Parquet files do not support negative intervals",
        ));
    }
    // `ParquetIntervalUtils::Encode`: milliseconds that do not fit in 32 bits move their
    // whole days into the days field.
    let mut days = i64::from(days);
    let mut micros = micros;
    if micros / 1000 > i64::from(u32::MAX) {
        days += micros / MICROS_PER_DAY;
        micros %= MICROS_PER_DAY;
    }
    // The reader loads the days as a signed 32-bit integer.
    if days > i64::from(i32::MAX) {
        return Err(Error::new(
            ErrorKind::OutOfRange,
            format!(
                "Cannot write the interval {} to Parquet, as its days plus the whole days of its time exceed {}",
                roastedduck_types::Interval::new(months, input_days, input_micros),
                i32::MAX
            ),
        ));
    }
    let mut bytes = [0; 12];
    bytes[..4].copy_from_slice(&(months as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&(days as u32).to_le_bytes());
    bytes[8..].copy_from_slice(&((micros / 1000) as u32).to_le_bytes());
    Ok(bytes)
}

/// `ParquetIntervalUtils::TryHashNormalized`: the hash DuckDB adds to the bloom filters of
/// intervals (normalized-v1), of the normalized interval with its whole days in the days
/// field; none for a negative part.
pub fn normalized_interval_hash(interval: roastedduck_types::Interval) -> Option<u64> {
    let normalized = interval.normalize();
    let days = i64::from(normalized.days) + normalized.micros / MICROS_PER_DAY;
    let micros = normalized.micros % MICROS_PER_DAY;
    if normalized.months < 0 || days < 0 || micros < 0 {
        return None;
    }
    let mut bytes = [0u8; 12];
    bytes[..4].copy_from_slice(&(normalized.months as u32).to_le_bytes());
    bytes[4..8].copy_from_slice(&(days as u32).to_le_bytes());
    bytes[8..].copy_from_slice(&((micros / 1000) as u32).to_le_bytes());
    Some(xxhash64(&bytes))
}

impl WriteType for IntervalType {
    type Src<'a> = IntervalParts;
    type Key = IntervalParts;
    type Stats = NoStatistics;
    const PARQUET_TYPE: Type = Type::FIXED_LEN_BYTE_ARRAY;
    const FALLBACK: FallbackEncoding = FallbackEncoding::Plain;
    const HAS_STATISTICS: bool = false;

    fn new_stats() -> NoStatistics {
        NoStatistics
    }
    type Batch<'a> = &'a [u8];
    fn batch(vector: &Vector) -> Self::Batch<'_> {
        vector.data_bytes()
    }
    fn get(batch: Self::Batch<'_>, row: usize) -> Self::Src<'_> {
        let bytes = &batch[row * 16..row * 16 + 16];
        let months = i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let days = i32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let mut micros = [0u8; 8];
        micros.copy_from_slice(&bytes[8..16]);
        (months, days, i64::from_le_bytes(micros))
    }
    fn key(src: IntervalParts) -> IntervalParts {
        src
    }
    fn write_plain(src: IntervalParts, out: &mut Vec<u8>) -> Result<()> {
        out.extend_from_slice(&interval_bytes(src)?);
        Ok(())
    }
    fn update_stats(_: &mut NoStatistics, src: IntervalParts) -> Result<()> {
        // The conversion still rejects negative intervals.
        interval_bytes(src).map(|_| ())
    }
    fn hash(src: IntervalParts) -> Result<u64> {
        Ok(xxhash64(&interval_bytes(src)?))
    }
    // The Parquet plain-encoding hash and the hash DuckDB comparisons use.
    const BLOOM_ENTRIES_PER_VALUE: usize = 2;
    fn extra_hash((months, days, micros): IntervalParts) -> Option<u64> {
        normalized_interval_hash(roastedduck_types::Interval::new(months, days, micros))
    }
    fn row_size(_: IntervalParts) -> usize {
        12
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int96_rejects_infinite_timestamps() {
        // `TimestampToImpalaTimestamp` takes `Timestamp::GetTime`, which throws.
        for value in [i64::MAX, -i64::MAX] {
            let error = TimestampInt96::<1_000_000>::impala(value).unwrap_err();
            assert_eq!(error.to_string(), "Conversion Error: Can't get TIME of infinite TIMESTAMP");
            let error = TimestampInt96::<1>::impala(value).unwrap_err();
            assert_eq!(error.to_string(), "Conversion Error: Can't get TIME of infinite TIMESTAMP");
        }
        // `FromEpochMsPossiblyInfinite` multiplies the infinity and overflows.
        let error = TimestampInt96::<1_000>::impala(i64::MAX).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Conversion Error: Could not convert Timestamp(MS) to Timestamp(US)"
        );
        // `FromEpochNanoSecondsPossiblyInfinite` divides it into a finite value.
        assert!(TimestampInt96::<1_000_000_000>::impala(i64::MAX).is_ok());
        // 1960-01-01 01:02:03.456: Julian day 2,436,935, nanoseconds of the day.
        let bytes = TimestampInt96::<1_000_000>::impala(-315_615_476_544_000).unwrap();
        assert_eq!(u64::from_le_bytes(bytes[..8].try_into().unwrap()), 3_723_456_000_000);
        assert_eq!(u32::from_le_bytes(bytes[8..].try_into().unwrap()), 2_436_935);
    }

    #[test]
    fn float_dictionary_keys_keep_the_zero_sign() {
        // `double_na_equal::operator==`: NaNs are equal, zeros compare their sign bit too.
        assert_ne!(<Float<f64>>::key(-0.0), <Float<f64>>::key(0.0));
        assert_ne!(<Float<f32>>::key(-0.0), <Float<f32>>::key(0.0));
        assert_eq!(<Float<f64>>::key(f64::NAN), <Float<f64>>::key(-f64::NAN));
        assert_eq!(<Float<f64>>::key(1.5), <Float<f64>>::key(1.5));
    }
}
