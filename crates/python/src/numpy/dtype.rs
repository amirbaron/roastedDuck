//! The dtypes of NumPy and pandas, and the types of the engine they stand for.

use crate::error::Result;
use pyo3::prelude::*;
use roastedduck_common::{Error, byte_format};
use roastedduck_types::{LogicalType, LogicalTypeId as Id};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    Bool,
    Int8,
    UInt8,
    Int16,
    UInt16,
    Int32,
    UInt32,
    Int64,
    UInt64,
    Float16,
    Float32,
    Float64,
    Object,
    DatetimeS,
    DatetimeMs,
    DatetimeUs,
    DatetimeNs,
    TimedeltaS,
    TimedeltaMs,
    TimedeltaUs,
    TimedeltaNs,
    Category,
    String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dtype {
    pub item: Item,
    /// Whether the datetimes have a time zone.
    pub zoned: bool,
}

/// The names of the dtypes that carry no parameters, in NumPy and in pandas.
const NAMES: &[(&str, Item)] = &[
    ("bool", Item::Bool),
    ("boolean", Item::Bool),
    ("uint8", Item::UInt8),
    ("UInt8", Item::UInt8),
    ("uint16", Item::UInt16),
    ("UInt16", Item::UInt16),
    ("uint32", Item::UInt32),
    ("UInt32", Item::UInt32),
    ("uint64", Item::UInt64),
    ("UInt64", Item::UInt64),
    ("int8", Item::Int8),
    ("Int8", Item::Int8),
    ("int16", Item::Int16),
    ("Int16", Item::Int16),
    ("int32", Item::Int32),
    ("Int32", Item::Int32),
    ("int64", Item::Int64),
    ("Int64", Item::Int64),
    ("float16", Item::Float16),
    ("Float16", Item::Float16),
    ("float32", Item::Float32),
    ("Float32", Item::Float32),
    ("float64", Item::Float64),
    ("Float64", Item::Float64),
    ("string", Item::String),
    ("str", Item::String),
    ("object", Item::Object),
    ("timedelta64[ns]", Item::TimedeltaNs),
    ("timedelta64[us]", Item::TimedeltaUs),
    ("timedelta64[ms]", Item::TimedeltaMs),
    ("timedelta64[s]", Item::TimedeltaS),
    ("category", Item::Category),
];

/// How the names of the datetimes start; a time zone may follow the unit.
const DATETIMES: &[(&str, Item)] = &[
    ("datetime64[ns", Item::DatetimeNs),
    ("datetime64[us", Item::DatetimeUs),
    ("datetime64[ms", Item::DatetimeMs),
    ("datetime64[s", Item::DatetimeS),
    ("<M8[ns", Item::DatetimeNs),
    ("<M8[us", Item::DatetimeUs),
    ("<M8[ms", Item::DatetimeMs),
    ("<M8[s", Item::DatetimeS),
];

impl Dtype {
    pub const fn of(item: Item) -> Self {
        Self { item, zoned: false }
    }

    pub fn read(dtype: &Bound<'_, PyAny>) -> Result<Self> {
        let name = dtype.str()?;
        let name = name.to_str()?;
        if let Some((_, item)) = NAMES.iter().find(|(known, _)| *known == name) {
            return Ok(Self::of(*item));
        }
        match DATETIMES.iter().find(|(start, _)| name.starts_with(start)) {
            Some((_, item)) => Ok(Self {
                item: *item,
                zoned: dtype.hasattr("tz")?,
            }),
            None => Err(Error::not_implemented(format!("Data type '{name}' not recognized")).into()),
        }
    }

    pub fn logical_type(self) -> LogicalType {
        match self.item {
            Item::Bool => LogicalType::BOOLEAN,
            Item::Int8 => LogicalType::TINYINT,
            Item::UInt8 => LogicalType::UTINYINT,
            Item::Int16 => LogicalType::SMALLINT,
            Item::UInt16 => LogicalType::USMALLINT,
            Item::Int32 => LogicalType::INTEGER,
            Item::UInt32 => LogicalType::UINTEGER,
            Item::Int64 => LogicalType::BIGINT,
            Item::UInt64 => LogicalType::UBIGINT,
            Item::Float16 | Item::Float32 => LogicalType::FLOAT,
            Item::Float64 => LogicalType::DOUBLE,
            Item::Object | Item::Category | Item::String => LogicalType::VARCHAR,
            Item::TimedeltaS | Item::TimedeltaMs | Item::TimedeltaUs | Item::TimedeltaNs => {
                LogicalType::INTERVAL
            }
            _ if self.zoned => LogicalType::TIMESTAMP_TZ,
            Item::DatetimeS => LogicalType::TIMESTAMP_S,
            Item::DatetimeMs => LogicalType::TIMESTAMP_MS,
            Item::DatetimeUs => LogicalType::TIMESTAMP,
            Item::DatetimeNs => LogicalType::TIMESTAMP_NS,
        }
    }
}

/// The dtype a column of a result has.
pub fn name_for(kind: &LogicalType) -> Result<&'static str> {
    Ok(match kind.id() {
        Id::Boolean => "bool",
        Id::TinyInt => "int8",
        Id::SmallInt => "int16",
        Id::Integer => "int32",
        Id::BigInt => "int64",
        Id::UTinyInt => "uint8",
        Id::USmallInt => "uint16",
        Id::UInteger => "uint32",
        Id::UBigInt => "uint64",
        Id::Float => "float32",
        Id::HugeInt | Id::Double | Id::Decimal => "float64",
        Id::Timestamp | Id::TimestampTz | Id::Date => "datetime64[us]",
        Id::TimestampNs | Id::TimestampTzNs => "datetime64[ns]",
        Id::TimestampMs => "datetime64[ms]",
        Id::TimestampSec => "datetime64[s]",
        Id::Interval => "timedelta64[us]",
        Id::Time
        | Id::TimeNs
        | Id::TimeTz
        | Id::Varchar
        | Id::Bit
        | Id::Blob
        | Id::List
        | Id::Map
        | Id::Struct
        | Id::Tuple
        | Id::Union
        | Id::Uuid
        | Id::Array
        | Id::Variant
        | Id::Geometry
        | Id::SqlNull => "object",
        Id::Enum => match kind.enum_values().unwrap_or_default().len() {
            0..=0x7F => "int8",
            0x80..=0x7FFF => "int16",
            0x8000..=0x7FFF_FFFF => "int32",
            _ => return Err(Error::internal("Size not supported on ENUM types").into()),
        },
        _ => {
            return Err(Error::not_implemented(byte_format!(
                "Unsupported type \"{}\" for DuckDB -> NumPy conversion",
                kind.to_bytes()
            ))
            .into());
        }
    })
}
