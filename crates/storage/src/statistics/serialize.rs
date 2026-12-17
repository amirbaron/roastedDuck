//! Serialization of statistics (DuckDB's `BaseStatistics::Serialize/Deserialize`,
//! `NumericStats`, `StringStats`, `ListStats`, `StructStats`, `ArrayStats`, and the
//! `ColumnStatistics` / `TableStatistics` wrappers). Deserialization needs the type,
//! which DuckDB passes through the deserializer context.

use roastedduck_common::{Error, Result};
use roastedduck_serde::{DeserializeObject, Deserializer, SerializeObject, Serializer, StorageVersion};
use roastedduck_types::{Interval, LogicalType, LogicalTypeId, PhysicalType};

use super::numeric::NumericValue;
use super::string::{LEGACY_MAX_STRING_MINMAX_SIZE, MAX_STRING_MINMAX_SIZE, PackedStringStats};
use super::{BaseStatistics, DistinctStatistics, GeometryStats, HyperLogLog, StatsData, StringStats};

/// `SerializeNumericStatsValue`.
fn write_numeric_value(serializer: &mut dyn Serializer, value: Option<NumericValue>) -> Result<()> {
    serializer.write_property(100, "has_value", &value.is_some())?;
    let Some(value) = value else {
        return Ok(());
    };
    serializer.on_property_begin(101, "value");
    match value {
        NumericValue::Bool(v) => serializer.write_bool(v),
        NumericValue::I8(v) => serializer.write_i8(v),
        NumericValue::I16(v) => serializer.write_i16(v),
        NumericValue::I32(v) => serializer.write_i32(v),
        NumericValue::I64(v) => serializer.write_i64(v),
        NumericValue::I128(v) => serializer.write_i128(v),
        NumericValue::U8(v) => serializer.write_u8(v),
        NumericValue::U16(v) => serializer.write_u16(v),
        NumericValue::U32(v) => serializer.write_u32(v),
        NumericValue::U64(v) => serializer.write_u64(v),
        NumericValue::U128(v) => serializer.write_u128(v),
        NumericValue::F32(v) => serializer.write_f32(v),
        NumericValue::F64(v) => serializer.write_f64(v),
        NumericValue::Interval(v) => {
            serializer.on_object_begin();
            v.serialize_fields(serializer)?;
            serializer.on_object_end();
        }
    }
    serializer.on_property_end();
    Ok(())
}

/// `DeserializeNumericStatsValue`.
fn read_numeric_value(deserializer: &mut dyn Deserializer, ty: &LogicalType) -> Result<Option<NumericValue>> {
    let has_value: bool = deserializer.read_property(100, "has_value")?;
    if !has_value {
        return Ok(None);
    }
    deserializer.on_property_begin(101, "value")?;
    let value = match ty.physical_type() {
        PhysicalType::Bool => NumericValue::Bool(deserializer.read_bool()?),
        PhysicalType::Int8 => NumericValue::I8(deserializer.read_i8()?),
        PhysicalType::Int16 => NumericValue::I16(deserializer.read_i16()?),
        PhysicalType::Int32 => NumericValue::I32(deserializer.read_i32()?),
        PhysicalType::Int64 => NumericValue::I64(deserializer.read_i64()?),
        PhysicalType::Int128 => NumericValue::I128(deserializer.read_i128()?),
        PhysicalType::UInt8 => NumericValue::U8(deserializer.read_u8()?),
        PhysicalType::UInt16 => NumericValue::U16(deserializer.read_u16()?),
        PhysicalType::UInt32 => NumericValue::U32(deserializer.read_u32()?),
        PhysicalType::UInt64 => NumericValue::U64(deserializer.read_u64()?),
        PhysicalType::UInt128 => NumericValue::U128(deserializer.read_u128()?),
        PhysicalType::Float => NumericValue::F32(deserializer.read_f32()?),
        PhysicalType::Double => NumericValue::F64(deserializer.read_f64()?),
        PhysicalType::Interval => {
            deserializer.on_object_begin()?;
            let interval = Interval::deserialize_fields(deserializer)?;
            deserializer.on_object_end()?;
            NumericValue::Interval(interval)
        }
        other => {
            return Err(Error::internal(format!(
                "Unsupported type for deserializing numeric statistics: {other:?}"
            )));
        }
    };
    deserializer.on_property_end()?;
    Ok(Some(value))
}

/// `StringStats::Serialize`: the packed form from storage version v2.0.0 on, the 8-byte
/// bounds before.
fn write_string_stats(serializer: &mut dyn Serializer, string: &StringStats) -> Result<()> {
    if !serializer.should_serialize(StorageVersion::V2_0_0) {
        serializer.on_property_begin(200, "min");
        serializer.write_data(&string.legacy_bound(true));
        serializer.on_property_end();
        serializer.on_property_begin(201, "max");
        serializer.write_data(&string.legacy_bound(false));
        serializer.on_property_end();
        serializer.write_property(202, "has_unicode", &string.has_unicode)?;
        serializer.write_property(203, "has_max_string_length", &string.has_max_string_length)?;
        return serializer.write_property(204, "max_string_length", &string.max_string_length);
    }
    let (packed, min_max) = string.to_packed();
    if string.has_max_string_length {
        serializer.write_property(204, "max_string_length", &string.max_string_length)?;
    }
    if let Some(min_max) = min_max {
        serializer.on_property_begin(205, "min_max");
        serializer.write_data(&min_max);
        serializer.on_property_end();
    }
    serializer.write_property(206, "packed_field", &packed.0)?;
    // An unknown total is the invalid `optional_idx`, the property's default.
    let total = string.total_string_length();
    serializer.write_optional(207, "total_string_length", total.is_none(), &total.unwrap_or(u64::MAX))
}

/// `StringStats::Deserialize`: the 8-byte bounds of storage versions before v2.0.0, or
/// the packed form of v2.0.0.
fn read_string_stats(deserializer: &mut dyn Deserializer) -> Result<StringStats> {
    let mut read_legacy = |id, tag| -> Result<Option<[u8; LEGACY_MAX_STRING_MINMAX_SIZE]>> {
        if !deserializer.on_optional_property_begin(id, tag)? {
            deserializer.on_optional_property_end(false)?;
            return Ok(None);
        }
        let data = deserializer.read_data(LEGACY_MAX_STRING_MINMAX_SIZE)?;
        deserializer.on_optional_property_end(true)?;
        let mut bound = [0; LEGACY_MAX_STRING_MINMAX_SIZE];
        bound.copy_from_slice(&data);
        Ok(Some(bound))
    };
    let min = read_legacy(200, "min")?;
    let max = read_legacy(201, "max")?;
    if let (Some(min), Some(max)) = (min, max) {
        let has_unicode = deserializer.read_property(202, "has_unicode")?;
        let has_max_string_length = deserializer.read_property(203, "has_max_string_length")?;
        let max_string_length = deserializer.read_property(204, "max_string_length")?;
        return Ok(StringStats::from_legacy(
            &min,
            &max,
            has_unicode,
            has_max_string_length,
            max_string_length,
        ));
    }
    let max_string_length: u32 =
        deserializer.read_property_with_explicit_default(204, "max_string_length", u32::MAX)?;
    let min_max = if deserializer.on_optional_property_begin(205, "min_max")? {
        let data = deserializer.read_data(2 * MAX_STRING_MINMAX_SIZE)?;
        deserializer.on_optional_property_end(true)?;
        Some(data)
    } else {
        deserializer.on_optional_property_end(false)?;
        None
    };
    let packed = PackedStringStats(deserializer.read_property(206, "packed_field")?);
    let total: Option<u64> = deserializer.read_optional(207, "total_string_length")?;
    let bounds = match &min_max {
        Some(data) => {
            let invalid = || Error::serialization("Invalid string stats - min length cannot be more than 12");
            let min_length = packed.length(true).ok_or_else(invalid)?;
            let max_length = packed.length(false).ok_or_else(invalid)?;
            Some((
                &data[..min_length],
                &data[MAX_STRING_MINMAX_SIZE..MAX_STRING_MINMAX_SIZE + max_length],
            ))
        }
        None => None,
    };
    Ok(StringStats::from_packed(
        packed,
        bounds,
        (max_string_length != u32::MAX).then_some(max_string_length),
        total.filter(|&total| total != u64::MAX),
    ))
}

/// The version that added GEOMETRY to the core (`Geometry::VERSION_ADDED`).
const GEOMETRY_VERSION_ADDED: roastedduck_serde::StorageVersion = roastedduck_serde::StorageVersion::V1_5_0;

/// `GeometryStats::Serialize`: older storage versions get unknown string statistics, as
/// the spatial extension's GEOMETRY wrote.
fn write_geometry_stats(serializer: &mut dyn Serializer, geometry: &GeometryStats) -> Result<()> {
    if !serializer.should_serialize(GEOMETRY_VERSION_ADDED) {
        return write_string_stats(serializer, &StringStats::unknown());
    }
    let extent = &geometry.extent;
    serializer.write_object_property(300, "extent", |s| {
        s.write_property(101, "x_min", &extent.x_min)?;
        s.write_property(102, "x_max", &extent.x_max)?;
        s.write_property(103, "y_min", &extent.y_min)?;
        s.write_property(104, "y_max", &extent.y_max)?;
        s.write_property(105, "z_min", &extent.z_min)?;
        s.write_property(106, "z_max", &extent.z_max)?;
        s.write_property(107, "m_min", &extent.m_min)?;
        s.write_property(108, "m_max", &extent.m_max)
    })?;
    let sets = &geometry.types.sets;
    serializer.write_object_property(301, "types", |s| {
        s.write_property(101, "types_xy", &sets[0])?;
        s.write_property(102, "types_xyz", &sets[1])?;
        s.write_property(103, "types_xym", &sets[2])?;
        s.write_property(104, "types_xyzm", &sets[3])
    })?;
    serializer.write_property_with_default(302, "flags", &geometry.flags.flags)
}

/// `GeometryStats::Deserialize`: the string statistics of the spatial extension's
/// GEOMETRY are read and ignored, leaving unknown geometry statistics.
fn read_geometry_stats(deserializer: &mut dyn Deserializer, geometry: &mut GeometryStats) -> Result<()> {
    if deserializer.can_deserialize_property(200, "min")? {
        read_string_stats(deserializer)?;
        *geometry = GeometryStats::unknown();
        return Ok(());
    }
    let extent = &mut geometry.extent;
    deserializer.read_object_property(300, "extent", |d| {
        extent.x_min = d.read_property(101, "x_min")?;
        extent.x_max = d.read_property(102, "x_max")?;
        extent.y_min = d.read_property(103, "y_min")?;
        extent.y_max = d.read_property(104, "y_max")?;
        extent.z_min = d.read_property(105, "z_min")?;
        extent.z_max = d.read_property(106, "z_max")?;
        extent.m_min = d.read_property(107, "m_min")?;
        extent.m_max = d.read_property(108, "m_max")?;
        Ok(())
    })?;
    let sets = &mut geometry.types.sets;
    deserializer.read_object_property(301, "types", |d| {
        sets[0] = d.read_property(101, "types_xy")?;
        sets[1] = d.read_property(102, "types_xyz")?;
        sets[2] = d.read_property(103, "types_xym")?;
        sets[3] = d.read_property(104, "types_xyzm")?;
        Ok(())
    })?;
    geometry.flags.flags = deserializer.read_property_with_default(302, "flags")?;
    Ok(())
}

impl BaseStatistics {
    /// Writes the properties of these statistics (`BaseStatistics::Serialize`).
    pub fn serialize_fields(&self, serializer: &mut dyn Serializer) -> Result<()> {
        serializer.write_property(100, "has_null", &self.has_null)?;
        serializer.write_property(101, "has_no_null", &self.has_no_null)?;
        serializer.write_property(102, "distinct_count", &self.distinct_count)?;
        serializer.write_object_property(103, "type_stats", |serializer| match &self.data {
            StatsData::Numeric(numeric) => {
                // INTERVAL statistics are only written from storage version v2.0.0 on.
                if self.ty.id() == LogicalTypeId::Interval && !serializer.should_serialize(StorageVersion::V2_0_0) {
                    return Ok(());
                }
                serializer.write_object_property(200, "min", |s| write_numeric_value(s, numeric.min))?;
                serializer.write_object_property(201, "max", |s| write_numeric_value(s, numeric.max))
            }
            StatsData::String(string) => write_string_stats(serializer, string),
            StatsData::Geometry(geometry) => write_geometry_stats(serializer, geometry),
            StatsData::List(child) | StatsData::Array(child) => {
                serializer.write_object_property(200, "child_stats", |s| child.serialize_fields(s))
            }
            StatsData::Struct(children) => {
                serializer.write_list_property(200, "child_stats", children.len(), |s, i| {
                    s.on_object_begin();
                    children[i].serialize_fields(s)?;
                    s.on_object_end();
                    Ok(())
                })
            }
            StatsData::Variant(variant) => super::variant::write_variant_stats(serializer, variant),
            StatsData::Base => Ok(()),
        })
    }

    /// Reads statistics of type `ty` (`BaseStatistics::Deserialize`).
    pub fn deserialize_fields(deserializer: &mut dyn Deserializer, ty: &LogicalType) -> Result<Self> {
        let has_null: bool = deserializer.read_property(100, "has_null")?;
        let has_no_null: bool = deserializer.read_property(101, "has_no_null")?;
        let distinct_count: u64 = deserializer.read_property(102, "distinct_count")?;
        let mut stats = Self::create_empty(ty.clone());
        stats.has_null = has_null;
        stats.has_no_null = has_no_null;
        stats.distinct_count = distinct_count;
        deserializer.read_object_property(103, "type_stats", |deserializer| {
            match &mut stats.data {
                StatsData::Numeric(numeric) => {
                    // Files before v2.0.0 have no INTERVAL statistics: the range is unknown.
                    if !deserializer.can_deserialize_property(200, "min")? {
                        *numeric = super::NumericStats::unknown();
                        return Ok(());
                    }
                    numeric.min = deserializer.read_object_property(200, "min", |d| read_numeric_value(d, ty))?;
                    numeric.max = deserializer.read_object_property(201, "max", |d| read_numeric_value(d, ty))?;
                }
                StatsData::String(string) => *string = read_string_stats(deserializer)?,
                StatsData::Geometry(geometry) => read_geometry_stats(deserializer, geometry)?,
                StatsData::List(child) | StatsData::Array(child) => {
                    let child_type = child.logical_type().clone();
                    **child = deserializer.read_object_property(200, "child_stats", |d| {
                        Self::deserialize_fields(d, &child_type)
                    })?;
                }
                StatsData::Struct(children) => {
                    let types: Vec<LogicalType> = children.iter().map(|c| c.logical_type().clone()).collect();
                    deserializer.read_list_property(200, "child_stats", |d, i| {
                        let child_type = types
                            .get(i)
                            .ok_or_else(|| Error::serialization("too many struct statistics"))?;
                        d.on_object_begin()?;
                        let child = Self::deserialize_fields(d, child_type)?;
                        d.on_object_end()?;
                        children[i] = child;
                        Ok(())
                    })?;
                }
                StatsData::Variant(variant) => super::variant::read_variant_stats(deserializer, variant)?,
                StatsData::Base => {}
            }
            Ok(())
        })?;
        Ok(stats)
    }
}

/// `DistinctStatistics::Serialize` (with `HyperLogLog::Serialize`), as the optional
/// "distinct" property of a `ColumnStatistics`.
fn write_distinct(s: &mut dyn Serializer, distinct: Option<&DistinctStatistics>) -> Result<()> {
    let Some(distinct) = distinct else {
        s.on_optional_property_begin(101, "distinct", false);
        s.on_optional_property_end(false);
        return Ok(());
    };
    s.on_optional_property_begin(101, "distinct", true);
    s.on_nullable_begin(true);
    s.on_object_begin();
    s.write_property_with_default(100, "sample_count", &distinct.sample_count)?;
    s.write_property_with_default(101, "total_count", &distinct.total_count)?;
    s.on_optional_property_begin(102, "log", true);
    s.on_nullable_begin(true);
    s.on_object_begin();
    let (storage_type, data) = distinct
        .log
        .to_storage(s.should_serialize(roastedduck_serde::StorageVersion::V1_2_0));
    s.write_property(100, "type", &storage_type)?;
    s.on_property_begin(101, "data");
    s.write_data(&data);
    s.on_property_end();
    s.on_object_end();
    s.on_nullable_end();
    s.on_optional_property_end(true);
    s.on_object_end();
    s.on_nullable_end();
    s.on_optional_property_end(true);
    Ok(())
}

/// `DistinctStatistics::Deserialize`, from the "distinct" property; `None` if absent or
/// unreadable.
fn read_distinct(d: &mut dyn Deserializer) -> Result<Option<DistinctStatistics>> {
    if !d.on_optional_property_begin(101, "distinct")? {
        return Ok(None);
    }
    let mut result = None;
    if d.on_nullable_begin()? {
        d.on_object_begin()?;
        let sample_count: Option<u64> = d.read_optional(100, "sample_count")?;
        let total_count: Option<u64> = d.read_optional(101, "total_count")?;
        let mut log = None;
        if d.on_optional_property_begin(102, "log")? {
            if d.on_nullable_begin()? {
                d.on_object_begin()?;
                let storage_type: u8 = d.read_property(100, "type")?;
                let len = HyperLogLog::storage_size(storage_type)
                    .ok_or_else(|| Error::serialization("Unknown HyperLogLog storage type!"))?;
                d.on_property_begin(101, "data")?;
                let data = d.read_data(len)?;
                d.on_property_end()?;
                d.on_object_end()?;
                let sketch = HyperLogLog::from_storage(storage_type, &data);
                if let Some(register) = sketch.as_ref().and_then(HyperLogLog::invalid_register) {
                    return Err(Error::serialization(format!(
                        "Invalid HyperLogLog register value {register}"
                    )));
                }
                log = sketch;
            }
            d.on_nullable_end()?;
            d.on_optional_property_end(true)?;
        }
        d.on_object_end()?;
        result = log.map(|log| DistinctStatistics {
            log,
            sample_count: sample_count.unwrap_or(0),
            total_count: total_count.unwrap_or(0),
        });
    }
    d.on_nullable_end()?;
    d.on_optional_property_end(true)?;
    Ok(result)
}

/// The table sample of a table's statistics (`TableStatistics::table_sample`). DuckDB 2.0.1
/// never adds rows to it (`RowGroupCollection::GetSample` is gone), so it is an empty
/// `ReservoirSample` of `sample_count` rows; ALTERs destroy it, and a file without one
/// loads as a destroyed sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableSample {
    pub sample_count: u64,
    pub destroyed: bool,
}

impl Default for TableSample {
    /// `make_uniq<ReservoirSample>(FIXED_SAMPLE_SIZE)`.
    fn default() -> Self {
        Self {
            sample_count: 2048,
            destroyed: false,
        }
    }
}

impl TableSample {
    /// The sample of a table loaded without one (`TableStatistics::Deserialize`).
    pub const fn destroyed() -> Self {
        Self {
            sample_count: 2048,
            destroyed: true,
        }
    }

    /// `ReservoirSample::Merge` of two empty samples: a destroyed one destroys the result.
    pub fn merge(&mut self, other: &Self) {
        if other.destroyed {
            self.destroyed = true;
        }
    }

    /// `ReservoirSample::Serialize` of an empty sample (`BlockingSample::Serialize` with a
    /// fresh `BaseReservoirSampling`).
    fn serialize(&self, s: &mut dyn Serializer) -> Result<()> {
        s.on_nullable_begin(true);
        s.on_object_begin();
        s.on_optional_property_begin(100, "base_reservoir_sample", true);
        s.on_nullable_begin(true);
        s.on_object_begin();
        // `next_index_to_sample`, `min_weighted_entry_index`, `num_entries_to_skip_b4_next_sample`,
        // `num_entries_seen_total` (all 0) and `reservoir_weights` (empty) are defaults.
        s.write_property(101, "min_weight_threshold", &0.0f64)?;
        s.on_object_end();
        s.on_nullable_end();
        s.on_optional_property_end(true);
        // `SampleType::RESERVOIR_SAMPLE`.
        s.write_property(101, "type", &1u8)?;
        if self.destroyed {
            s.write_property(102, "destroyed", &true)?;
        }
        if self.sample_count != 0 {
            s.write_property(200, "sample_count", &self.sample_count)?;
        }
        s.on_object_end();
        s.on_nullable_end();
        Ok(())
    }
}

/// `TableStatistics::Serialize`: per column a nullable `ColumnStatistics` object holding
/// the statistics and the distinct statistics, and the (empty) table sample.
pub fn serialize_table_statistics(
    serializer: &mut dyn Serializer,
    columns: &[BaseStatistics],
    distinct: &[Option<DistinctStatistics>],
    sample: &TableSample,
) -> Result<()> {
    serializer.write_list_property(100, "column_stats", columns.len(), |s, i| {
        s.on_nullable_begin(true);
        s.on_object_begin();
        s.write_object_property(100, "statistics", |s| columns[i].serialize_fields(s))?;
        write_distinct(s, distinct.get(i).and_then(Option::as_ref))?;
        s.on_object_end();
        s.on_nullable_end();
        Ok(())
    })?;
    serializer.on_optional_property_begin(101, "table_sample", true);
    sample.serialize(serializer)?;
    serializer.on_optional_property_end(true);
    Ok(())
}

/// `TableStatistics::Deserialize` for columns of `types`: the statistics and distinct
/// statistics of each column.
pub fn deserialize_table_statistics(
    d: &mut dyn Deserializer,
    types: &[LogicalType],
) -> Result<(Vec<BaseStatistics>, Vec<Option<DistinctStatistics>>, TableSample)> {
    let mut result = Vec::with_capacity(types.len());
    let mut distinct = Vec::with_capacity(types.len());
    d.on_property_begin(100, "column_stats")?;
    let count = d.on_list_begin()?;
    for index in 0..count {
        let ty = types
            .get(index)
            .ok_or_else(|| Error::serialization("more column statistics than columns"))?;
        if !d.on_nullable_begin()? {
            result.push(BaseStatistics::create_empty(ty.clone()));
            distinct.push(None);
            d.on_nullable_end()?;
            continue;
        }
        d.on_object_begin()?;
        let stats =
            d.read_object_property(100, "statistics", |d| BaseStatistics::deserialize_fields(d, ty))?;
        distinct.push(read_distinct(d)?);
        d.on_object_end()?;
        d.on_nullable_end()?;
        result.push(stats);
    }
    d.on_list_end()?;
    d.on_property_end()?;
    let mut sample = TableSample::destroyed();
    if d.on_optional_property_begin(101, "table_sample")? {
        if let Some(read) = read_table_sample(d)? {
            sample = read;
        }
        d.on_optional_property_end(true)?;
    }
    Ok((result, distinct, sample))
}

/// Reads a `unique_ptr<BlockingSample>` (`BlockingSample::Deserialize`): its sample count
/// and whether it is destroyed. The rows of a sample written by an older version are not
/// kept (2.0.1 no longer uses them).
fn read_table_sample(d: &mut dyn Deserializer) -> Result<Option<TableSample>> {
    if !d.on_nullable_begin()? {
        d.on_nullable_end()?;
        return Ok(None);
    }
    let mut sample = TableSample::default();
    d.on_object_begin()?;
    if d.on_optional_property_begin(100, "base_reservoir_sample")? {
        if d.on_nullable_begin()? {
            d.on_object_begin()?;
            let _: Option<u64> = d.read_optional(100, "next_index_to_sample")?;
            let _: f64 = d.read_property(101, "min_weight_threshold")?;
            let _: Option<u64> = d.read_optional(102, "min_weighted_entry_index")?;
            let _: Option<u64> = d.read_optional(103, "num_entries_to_skip_b4_next_sample")?;
            let _: Option<u64> = d.read_optional(104, "num_entries_seen_total")?;
            if d.on_optional_property_begin(105, "reservoir_weights")? {
                d.read_list(|d, _| {
                    d.on_object_begin()?;
                    let _: f64 = d.read_property(0, "first")?;
                    let _: u64 = d.read_property(1, "second")?;
                    d.on_object_end()
                })?;
                d.on_optional_property_end(true)?;
            }
            d.on_object_end()?;
        }
        d.on_nullable_end()?;
        d.on_optional_property_end(true)?;
    }
    // `SampleType`: RESERVOIR_SAMPLE = 1, RESERVOIR_PERCENTAGE_SAMPLE = 2.
    let sample_type: u8 = d.read_property(101, "type")?;
    sample.destroyed = d.read_optional::<bool>(102, "destroyed")?.unwrap_or(false);
    match sample_type {
        2 => {
            let _: f64 = d.read_property(200, "sample_percentage")?;
            let _: Option<u64> = d.read_optional(201, "reservoir_sample_size")?;
        }
        1 => {
            sample.sample_count = d.read_optional::<u64>(200, "sample_count")?.unwrap_or(0);
            if d.on_optional_property_begin(201, "reservoir_chunk")? {
                if d.on_nullable_begin()? {
                    d.on_object_begin()?;
                    crate::checkpoint::vector_serde::deserialize_chunk(d)?;
                    d.on_object_end()?;
                }
                d.on_nullable_end()?;
                d.on_optional_property_end(true)?;
            }
        }
        _ => {
            return Err(Error::serialization(
                "Unsupported type for deserialization of BlockingSample!",
            ));
        }
    }
    d.on_object_end()?;
    d.on_nullable_end()?;
    Ok(Some(sample))
}

#[cfg(test)]
mod tests {
    use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
    use roastedduck_serde::{SerializationOptions, StorageCompatibility};
    use roastedduck_types::{Interval, LogicalType, Value};

    use super::super::{BaseStatistics, StringStatsType, StringStatsWriter};
    use super::NumericValue;

    /// The statistics written for storage version `version`, read back.
    fn round_trip(stats: &BaseStatistics, version: &str) -> BaseStatistics {
        let options = SerializationOptions {
            compatibility: StorageCompatibility::from_version_name(version).unwrap(),
            ..SerializationOptions::default()
        };
        let mut serializer = BinarySerializer::new(options);
        serializer.begin();
        stats.serialize_fields(&mut serializer).unwrap();
        serializer.end();
        let bytes = serializer.into_bytes();
        let mut deserializer = BinaryDeserializer::new(&bytes);
        deserializer.begin().unwrap();
        let read = BaseStatistics::deserialize_fields(&mut deserializer, stats.logical_type()).unwrap();
        deserializer.end().unwrap();
        read
    }

    #[test]
    fn v2_statistics_keep_string_lengths_and_interval_bounds() {
        let mut strings = BaseStatistics::create_empty(LogicalType::VARCHAR);
        let mut writer = StringStatsWriter::new(&LogicalType::VARCHAR);
        for value in [&b"prefix_0"[..], b"prefix_4999 and more", b"\xc3\xbc"] {
            writer.update(value).unwrap();
        }
        writer.set_has_null();
        writer.merge_into(&mut strings);
        let mut intervals = BaseStatistics::create_empty(LogicalType::INTERVAL);
        intervals.set_has_no_null_fast();
        let days = |days| Interval { months: 0, days, micros: 0 };
        intervals.numeric_mut().unwrap().update([days(3), days(-2), days(40)]);

        // v2.0.0 keeps all of it.
        assert_eq!(round_trip(&strings, "v2.0.0"), strings);
        assert_eq!(round_trip(&intervals, "v2.0.0"), intervals);
        let string = strings.string().unwrap();
        assert_eq!(string.min_string_length(), Some(2));
        assert_eq!(string.total_string_length(), Some(30));
        assert_eq!(string.max(), Some(&b"\xc3\xbc"[..]));
        assert_eq!(string.max_type(), StringStatsType::ExactStats);
        assert!(string.has_unicode);
        assert_eq!(intervals.numeric_min(), Some(Value::interval(days(-2))));

        // Before v2.0.0: 8-byte bounds without the lengths, and no INTERVAL statistics.
        let legacy = round_trip(&strings, "v1.5.0");
        let legacy_string = legacy.string().unwrap();
        assert_eq!(legacy_string.min(), Some(&b"prefix_0"[..]));
        assert_eq!(legacy_string.max(), Some(&b"\xc3\xbc"[..]));
        assert_eq!(legacy_string.min_string_length(), None);
        assert_eq!(legacy_string.total_string_length(), None);
        assert!(legacy.can_have_null() && legacy.can_have_no_null());
        let legacy = round_trip(&intervals, "v1.5.0");
        assert_eq!(legacy.numeric().unwrap().min, None::<NumericValue>);
        assert_eq!(legacy.numeric().unwrap().max, None);
    }
}
