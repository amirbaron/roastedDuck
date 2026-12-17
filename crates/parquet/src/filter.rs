//! Row group pruning (the zone map and bloom filter checks of DuckDB's
//! `ParquetReader::PrepareRowGroupBuffer`, `CheckParquetStringFilter`,
//! `CheckParquetFloatFilter` and `ParquetStatisticsUtils::BloomFilterExcludes`).

use std::cmp::Ordering;

use roastedduck_common::{Error, Result};
use roastedduck_function::cast::CastFunctionSet;
use roastedduck_storage::TableFilter;
use roastedduck_storage::statistics::{BaseStatistics, FilterPropagateResult, NumericValue, StatsData};
use roastedduck_types::compare::CompareOp;
use roastedduck_types::{LogicalTypeId, Value, Vector};

use crate::metadata::read_bloom_filter;
use crate::reader::ParquetReader;
use crate::schema::{ColumnSchema, SchemaKind};
use crate::thrift::{ColumnMetaData, Statistics};
use crate::writer::bloom::BloomFilter;

/// `StringValueComparison`: compares the first `len` bytes of `data` with `comparison`.
fn string_value_comparison(data: &[u8], len: usize, comparison: &[u8]) -> Ordering {
    for i in 0..len {
        let left = data.get(i).copied().unwrap_or(0);
        let right = comparison.get(i).copied().unwrap_or(0);
        match left.cmp(&right) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

/// `StringStats::CheckZonemap` over the complete min/max strings of a column chunk.
fn check_string_zonemap(min: &[u8], max: &[u8], op: CompareOp, constant: &[u8]) -> FilterPropagateResult {
    use FilterPropagateResult::{FilterAlwaysFalse, FilterAlwaysTrue, NoPruningPossible};
    let min_comp = string_value_comparison(constant, min.len().min(constant.len()), min);
    let max_comp = string_value_comparison(constant, max.len().min(constant.len()), max);
    match op {
        CompareOp::Equal => {
            if min_comp != Ordering::Less && max_comp != Ordering::Greater {
                NoPruningPossible
            } else {
                FilterAlwaysFalse
            }
        }
        CompareOp::NotEqual => {
            if min_comp == Ordering::Less || max_comp == Ordering::Greater {
                FilterAlwaysTrue
            } else {
                NoPruningPossible
            }
        }
        CompareOp::GreaterThanOrEqual | CompareOp::GreaterThan => {
            if max_comp == Ordering::Greater {
                FilterAlwaysFalse
            } else {
                NoPruningPossible
            }
        }
        CompareOp::LessThan | CompareOp::LessThanOrEqual => {
            if min_comp == Ordering::Less {
                FilterAlwaysFalse
            } else {
                NoPruningPossible
            }
        }
    }
}

/// `CheckParquetStringFilter`: string comparisons use the full-length statistics.
fn check_string_filter(
    stats: &BaseStatistics,
    parquet: &Statistics,
    filter: &TableFilter,
) -> FilterPropagateResult {
    use FilterPropagateResult::{FilterAlwaysFalse, FilterAlwaysTrue, NoPruningPossible};
    match filter {
        TableFilter::And(children) => {
            let mut result = FilterAlwaysTrue;
            for child in children {
                let child_result = check_string_filter(stats, parquet, child);
                if child_result == FilterAlwaysFalse {
                    return FilterAlwaysFalse;
                }
                if child_result != result {
                    result = NoPruningPossible;
                }
            }
            result
        }
        TableFilter::ConstantComparison { op, constant } => {
            let (Some(min), Some(max)) = (&parquet.min_value, &parquet.max_value) else {
                return filter.check_statistics(stats);
            };
            let text = constant.to_varchar().unwrap_or_default();
            check_string_zonemap(min, max, *op, text.as_bytes())
        }
        _ => filter.check_statistics(stats),
    }
}

/// `CheckParquetFloatFilter`: NaNs lie outside the min/max of the file.
fn check_float_filter(
    stats: &BaseStatistics,
    filter: &TableFilter,
    ty: &roastedduck_types::LogicalType,
) -> FilterPropagateResult {
    let mut nan_stats = BaseStatistics::create_unknown(ty.clone());
    let nan = if ty.id() == LogicalTypeId::Float {
        Value::float(f32::NAN)
    } else {
        Value::double(f64::NAN)
    };
    if let StatsData::Numeric(numeric) = nan_stats.data_mut() {
        numeric.min = NumericValue::from_value(&nan);
        numeric.max = NumericValue::from_value(&nan);
    }
    let nan_prune = filter.check_statistics(&nan_stats);
    let prune = filter.check_statistics(stats);
    if prune == FilterPropagateResult::NoPruningPossible
        || nan_prune == FilterPropagateResult::NoPruningPossible
    {
        return FilterPropagateResult::NoPruningPossible;
    }
    if prune == nan_prune {
        prune
    } else {
        FilterPropagateResult::NoPruningPossible
    }
}

/// The key-value metadata entry a writer adds when its interval bloom filters also hold
/// the normalized hashes (`INTERVAL_BLOOM_FILTER_KEY`, `INTERVAL_BLOOM_FILTER_VALUE`).
pub const INTERVAL_BLOOM_FILTER_KEY: &str = "duckdb.interval_bloom_filter";
pub const INTERVAL_BLOOM_FILTER_VALUE: &str = "normalized-v1";

/// How the values of a column are hashed into its bloom filter
/// (`ParquetBloomFilterHashStrategy`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BloomHashStrategy {
    Standard,
    NormalizedIntervalV1,
}

/// `GetIntervalBloomFilterVersion`: whether the file's interval bloom filters hold the
/// normalized hashes.
pub fn normalized_interval_blooms(metadata: &crate::thrift::FileMetaData) -> bool {
    metadata.key_value_metadata.iter().flatten().any(|entry| {
        entry.key.0 == INTERVAL_BLOOM_FILTER_KEY.as_bytes()
            && entry
                .value
                .as_ref()
                .is_some_and(|value| value.0 == INTERVAL_BLOOM_FILTER_VALUE.as_bytes())
    })
}

/// `GetBloomFilterHashStrategy`: how the column's bloom filter can be probed, if at all.
pub fn bloom_hash_strategy(schema: &ColumnSchema, normalized_intervals: bool) -> Option<BloomHashStrategy> {
    use crate::schema::ExtraTypeInfo as I;
    use crate::thrift::Type as P;
    use LogicalTypeId as L;
    let standard = Some(BloomHashStrategy::Standard);
    let physical = schema.parquet_type;
    let info = schema.type_info;
    match schema.logical_type.id() {
        L::TinyInt
        | L::UTinyInt
        | L::SmallInt
        | L::USmallInt
        | L::Integer
        | L::UInteger
        | L::BigInt
        | L::UBigInt
        | L::Float
        | L::Double
        | L::Varchar
        | L::Blob
        | L::Date => standard,
        L::Interval => (normalized_intervals && physical == P::FIXED_LEN_BYTE_ARRAY && schema.type_length == 12)
            .then_some(BloomHashStrategy::NormalizedIntervalV1),
        L::Uuid => (physical == P::FIXED_LEN_BYTE_ARRAY && schema.type_length == 16).then_some(BloomHashStrategy::Standard),
        // Only decimals backed by 32-bit or 64-bit integers.
        L::Decimal => matches!(physical, P::INT32 | P::INT64).then_some(BloomHashStrategy::Standard),
        L::Timestamp | L::TimestampTz => (physical == P::INT64 && matches!(info, I::UnitMs | I::UnitMicros))
            .then_some(BloomHashStrategy::Standard),
        L::TimestampNs | L::TimestampTzNs => {
            (physical == P::INT64 && info == I::UnitNs).then_some(BloomHashStrategy::Standard)
        }
        // Nanosecond values lose sub-microsecond precision when read as TIME or TIME_TZ.
        L::Time | L::TimeTz => ((physical == P::INT32 && info == I::UnitMs)
            || (physical == P::INT64 && info == I::UnitMicros))
            .then_some(BloomHashStrategy::Standard),
        L::TimeNs => ((physical == P::INT32 && info == I::UnitMs)
            || (physical == P::INT64 && matches!(info, I::UnitMicros | I::UnitNs)))
            .then_some(BloomHashStrategy::Standard),
        _ => None,
    }
}

fn hash_i32(value: i32) -> u64 {
    crate::writer::types::xxhash64(&value.to_le_bytes())
}

fn hash_i64(value: i64) -> u64 {
    crate::writer::types::xxhash64(&value.to_le_bytes())
}

/// `ValueXXH64`: the hash of a constant as the column stores it, if it can be recovered.
pub fn value_xxh64(constant: &Value, schema: &ColumnSchema, strategy: BloomHashStrategy) -> Option<u64> {
    use crate::schema::ExtraTypeInfo as I;
    use crate::writer::types::xxhash64;
    use roastedduck_types::PhysicalType as P;
    use LogicalTypeId as L;
    let ty = constant.logical_type();
    match ty.id() {
        L::Uuid => {
            let value = constant.as_uuid()?.0;
            return Some(xxhash64(&((value as u128) ^ (1u128 << 127)).to_be_bytes()));
        }
        L::Time => {
            let micros = i64::try_from(constant.as_i128()?).ok()?;
            return match schema.type_info {
                I::UnitMs => Some(hash_i32(i32::try_from(micros / 1000).ok()?)),
                I::UnitMicros => Some(hash_i64(micros)),
                _ => None,
            };
        }
        L::TimeNs => {
            let nanos = i64::try_from(constant.as_i128()?).ok()?;
            return match schema.type_info {
                I::UnitMs => Some(hash_i32(i32::try_from(nanos / 1_000_000).ok()?)),
                I::UnitMicros => Some(hash_i64(nanos / 1000)),
                I::UnitNs => Some(hash_i64(nanos)),
                _ => None,
            };
        }
        // Gap: TIME WITH TIME ZONE constants are not normalized for the hash.
        L::TimeTz => return None,
        L::Timestamp | L::TimestampTz => {
            let mut value = i64::try_from(constant.as_i128()?).ok()?;
            return match schema.type_info {
                I::UnitMs => {
                    // The file hashes the stored milliseconds.
                    if roastedduck_types::Timestamp::is_finite_raw(value) {
                        value /= 1000;
                    }
                    Some(hash_i64(value))
                }
                I::UnitMicros => Some(hash_i64(value)),
                _ => None,
            };
        }
        L::Interval => {
            if strategy != BloomHashStrategy::NormalizedIntervalV1 {
                return None;
            }
            let interval = constant.as_interval()?;
            // Files of different versions hash an interval whose normalization saturates
            // and keeps whole days in its microseconds differently.
            if interval.normalize().micros >= 86_400_000_000 {
                return None;
            }
            return crate::writer::types::normalized_interval_hash(interval);
        }
        L::Decimal => {
            let unscaled = constant.as_i128()?;
            return match schema.parquet_type {
                crate::thrift::Type::INT32 => Some(hash_i32(unscaled as i32)),
                crate::thrift::Type::INT64 => Some(hash_i64(unscaled as i64)),
                // FIXED_LEN_BYTE_ARRAY and BYTE_ARRAY decimals are not hashed.
                _ => None,
            };
        }
        _ => {}
    }
    let integer = || constant.as_i128();
    match ty.physical_type() {
        P::UInt8 | P::Int8 | P::UInt16 | P::Int16 | P::Int32 => Some(hash_i32(integer()? as i32)),
        P::UInt32 => Some(xxhash64(&(integer()? as u32).to_le_bytes())),
        P::UInt64 => Some(xxhash64(&(integer()? as u64).to_le_bytes())),
        P::Int64 => Some(hash_i64(integer()? as i64)),
        P::Float => Some(xxhash64(&(constant.as_f64()? as f32).to_le_bytes())),
        P::Double => Some(xxhash64(&constant.as_f64()?.to_le_bytes())),
        P::Varchar => {
            let bytes = constant
                .as_bytes()
                .map(<[u8]>::to_vec)
                .or_else(|| constant.to_varchar().ok().map(String::into_bytes))?;
            Some(xxhash64(&bytes))
        }
        _ => None,
    }
}

/// `BloomFilterExcludes` of a constant: positive and negative zero compare equal but hash
/// differently, and no single hash rules out the NaNs.
pub fn bloom_excludes_constant(
    constant: &Value,
    bloom: &BloomFilter,
    schema: &ColumnSchema,
    strategy: BloomHashStrategy,
) -> bool {
    use crate::writer::types::xxhash64;
    use roastedduck_types::PhysicalType as P;
    match constant.logical_type().physical_type() {
        P::Float => {
            let value = constant.as_f64().unwrap_or(0.0) as f32;
            if value.is_nan() {
                return false;
            }
            if value == 0.0 {
                return !bloom.check(xxhash64(&0.0f32.to_le_bytes())) && !bloom.check(xxhash64(&(-0.0f32).to_le_bytes()));
            }
        }
        P::Double => {
            let value = constant.as_f64().unwrap_or(0.0);
            if value.is_nan() {
                return false;
            }
            if value == 0.0 {
                return !bloom.check(xxhash64(&0.0f64.to_le_bytes())) && !bloom.check(xxhash64(&(-0.0f64).to_le_bytes()));
            }
        }
        _ => {}
    }
    value_xxh64(constant, schema, strategy).is_some_and(|hash| !bloom.check(hash))
}

/// `HasFilterConstants`: whether the filter tests equality with a constant or an IN list.
fn has_filter_constants(filter: &TableFilter) -> bool {
    match filter {
        TableFilter::ConstantComparison { op, constant } => *op == CompareOp::Equal && !constant.is_null(),
        TableFilter::In(values) => !values.is_empty(),
        TableFilter::Optional(Some(child)) => has_filter_constants(child),
        TableFilter::SelectivityOptional(filter) => has_filter_constants(&filter.child),
        TableFilter::And(children) | TableFilter::Or(children) => children.iter().any(has_filter_constants),
        _ => false,
    }
}

/// `ApplyBloomFilter`: whether the filter excludes every value of the bloom filter.
fn apply_bloom_filter(
    filter: &TableFilter,
    bloom: &BloomFilter,
    schema: &ColumnSchema,
    strategy: BloomHashStrategy,
) -> bool {
    match filter {
        TableFilter::ConstantComparison { op, constant } => {
            *op == CompareOp::Equal
                && !constant.is_null()
                && bloom_excludes_constant(constant, bloom, schema, strategy)
        }
        // An IN filter is excluded only when every candidate is absent.
        TableFilter::In(values) => values
            .iter()
            .filter(|value| !value.is_null())
            .all(|value| bloom_excludes_constant(value, bloom, schema, strategy)),
        TableFilter::Optional(Some(child)) => apply_bloom_filter(child, bloom, schema, strategy),
        TableFilter::SelectivityOptional(filter) => apply_bloom_filter(&filter.child, bloom, schema, strategy),
        TableFilter::And(children) => children
            .iter()
            .any(|child| apply_bloom_filter(child, bloom, schema, strategy)),
        TableFilter::Or(children) => children
            .iter()
            .all(|child| apply_bloom_filter(child, bloom, schema, strategy)),
        _ => false,
    }
}

/// `ParquetStatisticsUtils::BloomFilterExcludes`.
fn bloom_filter_excludes(
    reader: &ParquetReader,
    filter: &TableFilter,
    meta: &ColumnMetaData,
    schema: &ColumnSchema,
    strategy: BloomHashStrategy,
) -> Result<bool> {
    if !has_filter_constants(filter) {
        return Ok(false);
    }
    let Some(bloom) = read_bloom_filter(reader, meta)? else {
        return Ok(false);
    };
    Ok(apply_bloom_filter(filter, &bloom, schema, strategy))
}

/// Whether the statistics of row group `group_index` show that no row passes `filters`
/// (pairs of a file column and the filter on it).
pub fn prune_row_group(
    reader: &ParquetReader,
    group_index: usize,
    filters: &[(usize, &TableFilter)],
    can_have_nan: bool,
    casts: &CastFunctionSet,
) -> Result<bool> {
    let metadata = reader.metadata();
    let Some(group) = metadata.row_groups.get(group_index) else {
        return Ok(false);
    };
    if group.num_rows < 0 {
        return Err(Error::invalid_input(format!(
            "Parquet metadata is corrupt. Row group has invalid number of rows ({})",
            group.num_rows
        )));
    }
    // `FiltersExcludeRowGroup`: the statistics of every filter column first.
    let mut bloom_candidates = Vec::new();
    for &(file_column, filter) in filters {
        let Some(schema) = reader.root_schema.children.get(file_column) else {
            continue;
        };
        // `ParquetColumnSchema::Stats` validates the column chunk first.
        if schema.kind == SchemaKind::Column
            && schema.children.is_empty()
            && let Some(chunk) = group.columns.get(schema.column_index)
        {
            crate::schema::validate_column_metadata(schema, chunk, group.num_rows, true, None)?;
        }
        let repairs_invalid_utf8 = reader.options.utf8_validation != crate::schema::Utf8Validation::Strict;
        let Some(stats) = crate::statistics::transform_column_statistics_with(
            schema,
            &group.columns,
            can_have_nan,
            repairs_invalid_utf8,
            casts,
        )?
        else {
            bloom_candidates.push((schema, filter));
            continue;
        };
        let is_leaf = schema.kind == SchemaKind::Column && schema.children.is_empty();
        let meta = group
            .columns
            .get(schema.column_index)
            .and_then(|column| column.meta_data.as_ref());
        let parquet_stats = meta.and_then(|meta| meta.statistics.as_ref());
        let has_min_max =
            parquet_stats.is_some_and(|stats| stats.min_value.is_some() && stats.max_value.is_some());
        let type_id = schema.logical_type.id();
        let result = match parquet_stats {
            Some(parquet) if is_leaf && has_min_max && type_id == LogicalTypeId::Varchar && !repairs_invalid_utf8 => {
                check_string_filter(&stats, parquet, filter)
            }
            Some(parquet)
                if is_leaf
                    && has_min_max
                    && matches!(type_id, LogicalTypeId::Float | LogicalTypeId::Double)
                    && crate::statistics::can_have_nan(parquet, can_have_nan) =>
            {
                // `CheckParquetFloatFilter`: the [min, max] of the file, and NaN.
                let min_max = crate::statistics::transform_parquet_statistics(
                    &schema.logical_type,
                    schema,
                    parquet,
                    false,
                    false,
                    None,
                    casts,
                )?;
                check_float_filter(&min_max, filter, &schema.logical_type)
            }
            _ => filter.check_statistics(&stats),
        };
        if matches!(
            result,
            FilterPropagateResult::FilterAlwaysFalse | FilterPropagateResult::FilterFalseOrNull
        ) {
            return Ok(true);
        }
        if result == FilterPropagateResult::NoPruningPossible {
            bloom_candidates.push((schema, filter));
        }
    }
    // The bloom filters only of row groups the statistics did not rule out.
    let normalized_intervals = normalized_interval_blooms(metadata);
    for (schema, filter) in bloom_candidates {
        if schema.kind != SchemaKind::Column || !schema.children.is_empty() {
            continue;
        }
        let Some(strategy) = bloom_hash_strategy(schema, normalized_intervals) else {
            continue;
        };
        if reader.options.utf8_validation != crate::schema::Utf8Validation::Strict
            && schema.logical_type.id() == LogicalTypeId::Varchar
        {
            // The bloom filter holds the stored bytes, which repairing invalid UTF-8 changes.
            continue;
        }
        let Some(meta) = group
            .columns
            .get(schema.column_index)
            .and_then(|column| column.meta_data.as_ref())
        else {
            continue;
        };
        if bloom_filter_excludes(reader, filter, meta, schema, strategy)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a constant value passes `filter` (for filename and hive partition columns).
pub fn constant_passes(filter: &TableFilter, value: &Value) -> Result<bool> {
    let vector = Vector::constant(value)?;
    let mut sel = vec![0u32];
    filter.select(&vector, 1, &mut sel)?;
    Ok(!sel.is_empty())
}
