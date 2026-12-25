//! The VARIANT type (DuckDB's `common/types/variant.hpp`, `variant_value_convert.hpp`,
//! the `to_variant` casts and `variant_normalize`).
//!
//! A VARIANT value is stored as
//! `STRUCT(keys VARCHAR[], children STRUCT(keys_index UINTEGER, values_index UINTEGER)[],
//! values STRUCT(type_id UTINYINT, byte_offset UINTEGER)[], data BLOB)`: `values` lists
//! every (nested) value of the row with its [`VariantLogicalType`] and the offset of its
//! payload in `data`; value 0 is the root. OBJECT and ARRAY payloads are a child count
//! and the index of their first entry in `children`, whose entries point at a key (OBJECT
//! only) and a value. Integers in `data` are LEB128 varints.
//!
//! [`encode_vector`] converts whole vectors like DuckDB's `ConvertToVariant`, so that the layout
//! (and therefore hashing and grouping) matches. [`VariantAccess`] reads a value, wherever it is.

use roastedduck_common::ByteString;

use roastedduck_common::{Error, Result};

pub use crate::variant_encoder::{encode_object, encode_value, encode_vector};
use crate::variant_vector::{VariantVectorBuilder, VariantVectorView};
use crate::{
    Date, Interval, LogicalType, LogicalTypeId, Time, TimeNs, TimeTz, Timestamp, Uuid, Value, Vector,
};

/// `VariantUtils::VariantSupportsType`: scalar types that a VARIANT can
/// reference directly without an extension conversion.
pub fn supports_typed_value(target: &LogicalType) -> bool {
    use LogicalTypeId as L;
    if target.is_json_type() {
        return false;
    }
    matches!(
        target.id(),
        L::Boolean
            | L::TinyInt
            | L::SmallInt
            | L::Integer
            | L::BigInt
            | L::HugeInt
            | L::UTinyInt
            | L::USmallInt
            | L::UInteger
            | L::UBigInt
            | L::UHugeInt
            | L::Float
            | L::Double
            | L::Varchar
            | L::Blob
            | L::Uuid
            | L::Date
            | L::Time
            | L::TimeNs
            | L::TimestampSec
            | L::TimestampMs
            | L::Timestamp
            | L::TimestampNs
            | L::TimeTz
            | L::TimestampTz
            | L::TimestampTzNs
            | L::Interval
            | L::Bit
            | L::Geometry
            | L::Decimal
    )
}

/// Defines [`VariantLogicalType`] with its tags, its names and [`VariantLogicalType::ALL`] from one
/// list, so that the tag count ([`VariantLogicalType::ENUM_SIZE`]) can't fall behind a new tag.
macro_rules! variant_logical_types {
    ($($(#[$meta:meta])* $variant:ident = $tag:literal => $name:literal,)+) => {
        /// The type tag of a value inside a VARIANT (DuckDB's `VariantLogicalType`).
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
        #[repr(u8)]
        pub enum VariantLogicalType {
            $($(#[$meta])* $variant = $tag,)+
        }

        impl VariantLogicalType {
            /// Every tag, in tag order.
            pub const ALL: [Self; [$($tag),+].len()] = [$(Self::$variant),+];

            /// `VariantLogicalType::ENUM_SIZE`: the number of tags, for tables indexed by tag.
            pub const ENUM_SIZE: usize = Self::ALL.len();

            /// DuckDB's `EnumUtil::ToString(VariantLogicalType)`.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }
        }
    };
}

variant_logical_types! {
    VariantNull = 0 => "VARIANT_NULL",
    BoolTrue = 1 => "BOOL_TRUE",
    BoolFalse = 2 => "BOOL_FALSE",
    Int8 = 3 => "INT8",
    Int16 = 4 => "INT16",
    Int32 = 5 => "INT32",
    Int64 = 6 => "INT64",
    Int128 = 7 => "INT128",
    Uint8 = 8 => "UINT8",
    Uint16 = 9 => "UINT16",
    Uint32 = 10 => "UINT32",
    Uint64 = 11 => "UINT64",
    Uint128 = 12 => "UINT128",
    Float = 13 => "FLOAT",
    Double = 14 => "DOUBLE",
    Decimal = 15 => "DECIMAL",
    Varchar = 16 => "VARCHAR",
    Blob = 17 => "BLOB",
    Uuid = 18 => "UUID",
    Date = 19 => "DATE",
    TimeMicros = 20 => "TIME_MICROS",
    TimeNanos = 21 => "TIME_NANOS",
    TimestampSec = 22 => "TIMESTAMP_SEC",
    TimestampMilis = 23 => "TIMESTAMP_MILIS",
    TimestampMicros = 24 => "TIMESTAMP_MICROS",
    TimestampNanos = 25 => "TIMESTAMP_NANOS",
    TimeMicrosTz = 26 => "TIME_MICROS_TZ",
    TimestampMicrosTz = 27 => "TIMESTAMP_MICROS_TZ",
    Interval = 28 => "INTERVAL",
    Object = 29 => "OBJECT",
    Array = 30 => "ARRAY",
    Bignum = 31 => "BIGNUM",
    Bitstring = 32 => "BITSTRING",
    Geometry = 33 => "GEOMETRY",
    /// 2.0.1: `TIMESTAMPTZ_NS`.
    TimestampNanosTz = 34 => "TIMESTAMP_NANOS_TZ",
}

// The tags are dense and in order: `from_u8` and the tables sized by `ENUM_SIZE` index by tag.
const _: () = {
    let mut index = 0;
    while index < VariantLogicalType::ENUM_SIZE {
        assert!(VariantLogicalType::ALL[index] as usize == index);
        index += 1;
    }
};

impl VariantLogicalType {
    /// The tag stored in `values.type_id`.
    #[inline]
    pub fn from_u8(tag: u8) -> Result<Self> {
        Self::ALL
            .get(usize::from(tag))
            .copied()
            .ok_or_else(|| Error::internal(format!("Unrecognized VariantLogicalType: {tag}")))
    }

    /// Whether the value is an OBJECT or ARRAY (`VariantUtils::IsNestedType`).
    pub const fn is_nested(self) -> bool {
        matches!(self, Self::Object | Self::Array)
    }

    /// The type of the VARIANTs made from the scalar type `ty`; `BOOL_TRUE` for BOOLEAN.
    pub fn of_scalar(ty: &LogicalType) -> Option<Self> {
        use LogicalTypeId as L;
        Some(match ty.id() {
            L::Boolean => Self::BoolTrue,
            L::TinyInt => Self::Int8,
            L::SmallInt => Self::Int16,
            L::Integer => Self::Int32,
            L::BigInt => Self::Int64,
            L::HugeInt => Self::Int128,
            L::UTinyInt => Self::Uint8,
            L::USmallInt => Self::Uint16,
            L::UInteger => Self::Uint32,
            L::UBigInt => Self::Uint64,
            L::UHugeInt => Self::Uint128,
            L::Float => Self::Float,
            L::Double => Self::Double,
            L::Decimal => Self::Decimal,
            L::Varchar | L::Char => Self::Varchar,
            L::Blob => Self::Blob,
            L::Uuid => Self::Uuid,
            L::Date => Self::Date,
            L::Time => Self::TimeMicros,
            L::TimeNs => Self::TimeNanos,
            L::TimeTz => Self::TimeMicrosTz,
            L::Timestamp => Self::TimestampMicros,
            L::TimestampSec => Self::TimestampSec,
            L::TimestampMs => Self::TimestampMilis,
            L::TimestampNs => Self::TimestampNanos,
            L::TimestampTz => Self::TimestampMicrosTz,
            L::TimestampTzNs => Self::TimestampNanosTz,
            L::Interval => Self::Interval,
            L::Bignum => Self::Bignum,
            L::Bit => Self::Bitstring,
            L::Geometry => Self::Geometry,
            _ => return None,
        })
    }

    /// The SQL type of a scalar; `None` for a DECIMAL, which has a width and scale of its own, an
    /// OBJECT, an ARRAY and a VARIANT null.
    pub fn sql_type(self) -> Option<LogicalType> {
        Some(match self {
            Self::BoolTrue | Self::BoolFalse => LogicalType::BOOLEAN,
            Self::Int8 => LogicalType::TINYINT,
            Self::Int16 => LogicalType::SMALLINT,
            Self::Int32 => LogicalType::INTEGER,
            Self::Int64 => LogicalType::BIGINT,
            Self::Int128 => LogicalType::HUGEINT,
            Self::Uint8 => LogicalType::UTINYINT,
            Self::Uint16 => LogicalType::USMALLINT,
            Self::Uint32 => LogicalType::UINTEGER,
            Self::Uint64 => LogicalType::UBIGINT,
            Self::Uint128 => LogicalType::UHUGEINT,
            Self::Float => LogicalType::FLOAT,
            Self::Double => LogicalType::DOUBLE,
            Self::Varchar => LogicalType::VARCHAR,
            Self::Blob => LogicalType::BLOB,
            Self::Uuid => LogicalType::UUID,
            Self::Date => LogicalType::DATE,
            Self::TimeMicros => LogicalType::TIME,
            Self::TimeNanos => LogicalType::simple(LogicalTypeId::TimeNs),
            Self::TimeMicrosTz => LogicalType::simple(LogicalTypeId::TimeTz),
            Self::TimestampSec => LogicalType::simple(LogicalTypeId::TimestampSec),
            Self::TimestampMilis => LogicalType::simple(LogicalTypeId::TimestampMs),
            Self::TimestampMicros => LogicalType::TIMESTAMP,
            Self::TimestampNanos => LogicalType::TIMESTAMP_NS,
            Self::TimestampMicrosTz => LogicalType::TIMESTAMP_TZ,
            Self::TimestampNanosTz => LogicalType::TIMESTAMP_TZ_NS,
            Self::Interval => LogicalType::INTERVAL,
            Self::Bignum => LogicalType::BIGNUM,
            Self::Bitstring => LogicalType::BIT,
            Self::Geometry => LogicalType::GEOMETRY,
            Self::VariantNull | Self::Decimal | Self::Object | Self::Array => return None,
        })
    }

    /// The size of a fixed-width payload.
    pub(crate) const fn fixed_size(self) -> Option<usize> {
        Some(match self {
            Self::VariantNull | Self::BoolTrue | Self::BoolFalse => 0,
            Self::Int8 | Self::Uint8 => 1,
            Self::Int16 | Self::Uint16 => 2,
            Self::Int32 | Self::Uint32 | Self::Float | Self::Date => 4,
            Self::Int64
            | Self::Uint64
            | Self::Double
            | Self::TimeMicros
            | Self::TimeNanos
            | Self::TimeMicrosTz
            | Self::TimestampSec
            | Self::TimestampMilis
            | Self::TimestampMicros
            | Self::TimestampNanos
            | Self::TimestampMicrosTz
            | Self::TimestampNanosTz => 8,
            Self::Int128 | Self::Uint128 | Self::Uuid | Self::Interval => 16,
            _ => return None,
        })
    }
}

/// `GetVarintSize`: the number of bytes of the LEB128 encoding of `value`.
pub fn varint_size(mut value: u64) -> usize {
    let mut size = 1;
    while value >= 0x80 {
        value >>= 7;
        size += 1;
    }
    size
}

/// `VarintEncode`: writes the LEB128 encoding of `value` to the start of `out`; returns its size.
#[inline]
pub fn varint_write(mut value: u64, out: &mut [u8]) -> usize {
    let mut size = 0;
    while value >= 0x80 {
        out[size] = value as u8 | 0x80;
        value >>= 7;
        size += 1;
    }
    out[size] = value as u8;
    size + 1
}

/// Appends the LEB128 encoding of `value`.
#[inline]
pub fn varint_encode(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// `VarintDecode`: reads a LEB128 integer at `*pos`, advancing it.
#[inline]
pub fn varint_decode(data: &[u8], pos: &mut usize) -> Result<u64> {
    let mut result = 0u64;
    let mut shift = 0;
    loop {
        let byte = *data
            .get(*pos)
            .ok_or_else(|| Error::internal("VARIANT data ends inside a varint"))?;
        *pos += 1;
        if shift < 64 {
            result |= u64::from(byte & 0x7f) << shift;
        }
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

/// An entry of `children`: the key (OBJECT children only) and the value of a child.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VariantChild {
    pub keys_index: Option<u32>,
    pub values_index: u32,
}

/// An entry of `values`: the type of a value and the offset of its payload in `data`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VariantEntry {
    pub type_id: u8,
    pub byte_offset: u32,
}

/// The `count` and first `children` index of an OBJECT or ARRAY (`VariantNestedData`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VariantNested {
    pub child_count: u32,
    pub children_idx: u32,
}

/// One non-NULL VARIANT value, unpacked from its STRUCT representation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VariantData {
    pub keys: Vec<ByteString>,
    pub children: Vec<VariantChild>,
    pub values: Vec<VariantEntry>,
    pub data: Vec<u8>,
}

/// The types of the STRUCT representation's lists.
struct Layout {
    variant: LogicalType,
    child: LogicalType,
    entry: LogicalType,
}

impl Layout {
    fn new() -> Self {
        let variant = LogicalType::variant();
        let list_child = |index: usize| {
            variant
                .struct_children()
                .and_then(|fields| fields.get(index))
                .and_then(|(_, ty)| ty.child_type())
                .cloned()
                .unwrap_or(LogicalType::INVALID)
        };
        let (child, entry) = (list_child(1), list_child(2));
        Self {
            variant,
            child,
            entry,
        }
    }
}

#[inline]
fn u32_of(value: usize) -> Result<u32> {
    u32::try_from(value).map_err(|_| Error::internal("VARIANT exceeds 4 GiB"))
}

impl VariantData {
    /// Unpacks a VARIANT value; `None` for NULL.
    pub fn from_value(value: &Value) -> Result<Option<Self>> {
        if value.is_null() {
            return Ok(None);
        }
        let malformed = || Error::internal("malformed VARIANT value");
        let [keys, children, values, data] = value.children().ok_or_else(malformed)? else {
            return Err(malformed());
        };
        let list = |list: &Value| list.children().map(<[Value]>::to_vec).unwrap_or_default();
        let field =
            |entry: &Value, index: usize| entry.children().and_then(|fields| fields.get(index)).cloned();
        let as_u32 = |value: Option<Value>| -> Option<u32> { value.and_then(|v| v.as_u32()) };
        let keys = list(keys)
            .iter()
            .map(|key| ByteString::from(key.as_bytes().unwrap_or_default()))
            .collect();
        let children = list(children)
            .iter()
            .map(|child| {
                Ok(VariantChild {
                    keys_index: as_u32(field(child, 0)),
                    values_index: as_u32(field(child, 1)).ok_or_else(malformed)?,
                })
            })
            .collect::<Result<_>>()?;
        let values = list(values)
            .iter()
            .map(|entry| {
                Ok(VariantEntry {
                    type_id: field(entry, 0).and_then(|v| v.as_u8()).ok_or_else(malformed)?,
                    byte_offset: as_u32(field(entry, 1)).ok_or_else(malformed)?,
                })
            })
            .collect::<Result<_>>()?;
        Ok(Some(Self {
            keys,
            children,
            values,
            data: data.as_bytes().unwrap_or_default().to_vec(),
        }))
    }

    /// Unpacks row `row` of a vector with the VARIANT layout (a VARIANT or its unshredded
    /// STRUCT) without building a `Value`; `None` for NULL.
    pub fn from_vector(vector: &Vector, row: usize) -> Result<Option<Self>> {
        VariantVectorView::new(vector)?
            .row(row)
            .map(|row| row.to_data())
            .transpose()
    }

    /// A flat vector of type `ty` (a VARIANT or its unshredded STRUCT) holding `rows`
    /// (`None` for NULL), built without `Value`s.
    pub fn write_vector(rows: &[Option<Self>], ty: &LogicalType) -> Vector {
        let mut builder = VariantVectorBuilder::with_capacity(rows.len());
        for row in rows {
            builder.push_variant(row.as_ref());
        }
        builder.finish(ty)
    }

    /// Packs this value into its STRUCT representation.
    pub fn to_value(&self) -> Value {
        let layout = Layout::new();
        let keys = self
            .keys
            .iter()
            .map(|key| Value::bytes(LogicalType::VARCHAR, key.as_bytes()))
            .collect();
        let children = self
            .children
            .iter()
            .map(|child| {
                let keys_index = child
                    .keys_index
                    .map_or_else(|| Value::null(LogicalType::UINTEGER), Value::uinteger);
                Value::from_children(
                    layout.child.clone(),
                    vec![keys_index, Value::uinteger(child.values_index)],
                )
            })
            .collect();
        let values = self
            .values
            .iter()
            .map(|entry| {
                Value::from_children(
                    layout.entry.clone(),
                    vec![Value::utinyint(entry.type_id), Value::uinteger(entry.byte_offset)],
                )
            })
            .collect();
        Value::from_children(
            layout.variant.clone(),
            vec![
                Value::list(LogicalType::VARCHAR, keys),
                Value::list(layout.child.clone(), children),
                Value::list(layout.entry.clone(), values),
                Value::blob(&self.data),
            ],
        )
    }
}

/// One VARIANT, wherever it is stored: DuckDB's readers of a VARIANT row
/// (`UnifiedVariantVectorData` and the helpers of `VariantUtils`). Corrupted values give errors.
pub trait VariantAccess {
    /// The `type_id` of value `value_index` as it is stored.
    fn type_tag(&self, value_index: u32) -> Result<u8>;

    /// Where the payload of value `value_index` begins in the data.
    fn byte_offset(&self, value_index: u32) -> Result<u32>;

    /// Entry `index` of `children`.
    fn child_at(&self, index: u32) -> Result<VariantChild>;

    /// Entry `index` of `keys`.
    fn key(&self, index: u32) -> Result<&[u8]>;

    /// The number of keys, those that nothing refers to included.
    fn key_count(&self) -> u32;

    /// The payloads of the values.
    fn data(&self) -> &[u8];

    /// The number of values, those that nothing refers to included.
    fn value_count(&self) -> u32;

    /// The type of value `value_index`.
    #[inline]
    fn type_id(&self, value_index: u32) -> Result<VariantLogicalType> {
        VariantLogicalType::from_u8(self.type_tag(value_index)?)
    }

    /// The payload of value `value_index` and everything after it.
    #[inline]
    fn payload(&self, value_index: u32) -> Result<&[u8]> {
        let offset = self.byte_offset(value_index)? as usize;
        self.data()
            .get(offset..)
            .ok_or_else(|| Error::internal("VARIANT byte offset out of range"))
    }

    /// The `N` bytes of a fixed-width value (`VariantNode::GetData<T>`).
    #[inline]
    fn fixed<const N: usize>(&self, value_index: u32) -> Result<[u8; N]> {
        self.payload(value_index)?
            .first_chunk()
            .copied()
            .ok_or_else(|| Error::internal("VARIANT data too short"))
    }

    /// The count and first child of an OBJECT or ARRAY (`DecodeNestedData`).
    #[inline]
    fn nested(&self, value_index: u32) -> Result<VariantNested> {
        let data = self.payload(value_index)?;
        let mut pos = 0;
        let child_count = u32_of(varint_decode(data, &mut pos)? as usize)?;
        let children_idx = if child_count == 0 {
            0
        } else {
            u32_of(varint_decode(data, &mut pos)? as usize)?
        };
        Ok(VariantNested {
            child_count,
            children_idx,
        })
    }

    /// The bytes of a VARCHAR/BLOB/BIT/BIGNUM/GEOMETRY value (`DecodeStringData`).
    fn string(&self, value_index: u32) -> Result<&[u8]> {
        let data = self.payload(value_index)?;
        let mut pos = 0;
        let length = varint_decode(data, &mut pos)? as usize;
        data[pos..]
            .get(..length)
            .ok_or_else(|| Error::internal("VARIANT string exceeds its data"))
    }

    /// `(width, scale, unscaled value)` of a DECIMAL (`DecodeDecimalData`).
    fn decimal(&self, value_index: u32) -> Result<(u32, u32, i128)> {
        let data = self.payload(value_index)?;
        let mut pos = 0;
        let width = u32_of(varint_decode(data, &mut pos)? as usize)?;
        let scale = u32_of(varint_decode(data, &mut pos)? as usize)?;
        let size = decimal_size(width)?;
        let bytes = data[pos..]
            .get(..size)
            .ok_or_else(|| Error::internal("VARIANT decimal exceeds its data"))?;
        let mut buffer = [0u8; 16];
        buffer[..size].copy_from_slice(bytes);
        if bytes.last().is_some_and(|byte| byte & 0x80 != 0) {
            buffer[size..].fill(0xff);
        }
        Ok((width, scale, i128::from_le_bytes(buffer)))
    }

    /// Child `index` of a nested value.
    #[inline]
    fn child(&self, nested: VariantNested, index: u32) -> Result<VariantChild> {
        let index = nested
            .children_idx
            .checked_add(index)
            .ok_or_else(|| Error::internal("VARIANT child index out of range"))?;
        self.child_at(index)
    }

    /// The key of an OBJECT child.
    #[inline]
    fn child_key(&self, child: VariantChild) -> Result<&[u8]> {
        let index = child
            .keys_index
            .ok_or_else(|| Error::internal("VARIANT key index out of range"))?;
        self.key(index)
    }

    /// The children of an OBJECT in key order (2.0.1's `VariantVisitor::VisitObjectItems`, a
    /// stable sort by the key's bytes): rendering, JSON and conversion to SQL values see the
    /// keys sorted, whatever order they were stored in.
    fn sorted_object_children(&self, nested: VariantNested) -> Result<Vec<VariantChild>> {
        let mut children = Vec::new();
        self.push_sorted_object_children(nested, 0..nested.child_count, &mut children)?;
        Ok(children)
    }

    /// Appends the children at `positions` of an OBJECT to `children`, in key order like
    /// [`Self::sorted_object_children`].
    fn push_sorted_object_children(
        &self,
        nested: VariantNested,
        positions: impl Iterator<Item = u32>,
        children: &mut Vec<VariantChild>,
    ) -> Result<()> {
        let start = children.len();
        let mut last_key: &[u8] = &[];
        let mut is_sorted = true;
        for index in positions {
            let child = self.child(nested, index)?;
            let key = self.child_key(child)?;
            is_sorted &= last_key <= key;
            last_key = key;
            children.push(child);
        }
        if !is_sorted {
            // Every key was read above.
            children[start..].sort_by_key(|&child| self.child_key(child).unwrap_or_default());
        }
        Ok(())
    }

    /// The keys of an OBJECT (`VariantUtils::GetObjectKeys`).
    fn object_keys(&self, nested: VariantNested) -> Result<Vec<ByteString>> {
        (0..nested.child_count)
            .map(|index| Ok(self.child_key(self.child(nested, index)?)?.into()))
            .collect()
    }

    /// Finds the child value of an OBJECT by key, or of an ARRAY by 0-based index
    /// (`VariantUtils::FindChildValues`).
    fn find_child(&self, nested: VariantNested, component: &VariantPathComponent) -> Result<Option<u32>> {
        match component {
            VariantPathComponent::Index(index) => {
                if *index >= nested.child_count {
                    return Ok(None);
                }
                Ok(Some(self.child(nested, *index)?.values_index))
            }
            VariantPathComponent::Key(key) => self.find_key(nested, key.as_bytes()),
        }
    }

    /// The value of the first field of an OBJECT with the key `key`.
    #[inline]
    fn find_key(&self, nested: VariantNested, key: &[u8]) -> Result<Option<u32>> {
        for index in 0..nested.child_count {
            let child = self.child(nested, index)?;
            if self.child_key(child)? == key {
                return Ok(Some(child.values_index));
            }
        }
        Ok(None)
    }

    /// The value `path` leads to from the root, if every level is an OBJECT (ARRAY for an
    /// index) with that child and the value is not a VARIANT NULL (the lookups of
    /// `VariantUtils::VariantExtract`).
    fn find_path(&self, path: &[VariantPathComponent]) -> Result<Option<u32>> {
        let mut value_index = 0;
        for component in path {
            let expected = match component {
                VariantPathComponent::Index(_) => VariantLogicalType::Array,
                VariantPathComponent::Key(_) => VariantLogicalType::Object,
            };
            if self.type_id(value_index)? != expected {
                return Ok(None);
            }
            let Some(child) = self.find_child(self.nested(value_index)?, component)? else {
                return Ok(None);
            };
            if self.type_id(child)? == VariantLogicalType::VariantNull {
                return Ok(None);
            }
            value_index = child;
        }
        Ok(Some(value_index))
    }

    /// The SQL value of value `value_index` (`VariantUtils::ConvertVariantToValue`):
    /// OBJECTs become STRUCTs, ARRAYs LISTs of their common type or else of VARIANT.
    fn to_sql_value(&self, value_index: u32) -> Result<Value> {
        use VariantLogicalType as V;
        let type_id = self.type_id(value_index)?;
        Ok(match type_id {
            V::VariantNull => Value::null(LogicalType::SQLNULL),
            V::BoolTrue => Value::boolean(true),
            V::BoolFalse => Value::boolean(false),
            V::Int8 => Value::tinyint(i8::from_le_bytes(self.fixed(value_index)?)),
            V::Int16 => Value::smallint(i16::from_le_bytes(self.fixed(value_index)?)),
            V::Int32 => Value::integer(i32::from_le_bytes(self.fixed(value_index)?)),
            V::Int64 => Value::bigint(i64::from_le_bytes(self.fixed(value_index)?)),
            V::Int128 => Value::hugeint(i128::from_le_bytes(self.fixed(value_index)?)),
            V::Uint8 => Value::utinyint(u8::from_le_bytes(self.fixed(value_index)?)),
            V::Uint16 => Value::usmallint(u16::from_le_bytes(self.fixed(value_index)?)),
            V::Uint32 => Value::uinteger(u32::from_le_bytes(self.fixed(value_index)?)),
            V::Uint64 => Value::ubigint(u64::from_le_bytes(self.fixed(value_index)?)),
            V::Uint128 => Value::uhugeint(u128::from_le_bytes(self.fixed(value_index)?)),
            V::Float => Value::float(f32::from_le_bytes(self.fixed(value_index)?)),
            V::Double => Value::double(f64::from_le_bytes(self.fixed(value_index)?)),
            V::Uuid => Value::uuid(Uuid(i128::from_le_bytes(self.fixed(value_index)?))),
            V::Date => Value::date(Date(i32::from_le_bytes(self.fixed(value_index)?))),
            V::Interval => {
                let bytes: [u8; 16] = self.fixed(value_index)?;
                let (months, rest) = bytes.split_at(4);
                let (days, micros) = rest.split_at(4);
                let read4 = |b: &[u8]| <[u8; 4]>::try_from(b).unwrap_or_default();
                let read8 = |b: &[u8]| <[u8; 8]>::try_from(b).unwrap_or_default();
                Value::interval(Interval {
                    months: i32::from_le_bytes(read4(months)),
                    days: i32::from_le_bytes(read4(days)),
                    micros: i64::from_le_bytes(read8(micros)),
                })
            }
            V::TimeMicros => Value::time(Time(i64::from_le_bytes(self.fixed(value_index)?))),
            V::TimeNanos => Value::time_ns(TimeNs(i64::from_le_bytes(self.fixed(value_index)?))),
            V::TimeMicrosTz => Value::time_tz(TimeTz(u64::from_le_bytes(self.fixed(value_index)?))),
            V::TimestampSec => Value::timestamp_s(i64::from_le_bytes(self.fixed(value_index)?)),
            V::TimestampMilis => Value::timestamp_ms(i64::from_le_bytes(self.fixed(value_index)?)),
            V::TimestampMicros => Value::timestamp(Timestamp(i64::from_le_bytes(self.fixed(value_index)?))),
            V::TimestampNanos => Value::timestamp_ns(i64::from_le_bytes(self.fixed(value_index)?)),
            V::TimestampMicrosTz => {
                Value::timestamp_tz(Timestamp(i64::from_le_bytes(self.fixed(value_index)?)))
            }
            V::TimestampNanosTz => Value::timestamp_tz_ns(i64::from_le_bytes(self.fixed(value_index)?)),
            V::Varchar => Value::bytes(LogicalType::VARCHAR, self.string(value_index)?),
            V::Blob => Value::blob(self.string(value_index)?),
            V::Bignum => Value::bytes(LogicalType::BIGNUM, self.string(value_index)?),
            V::Geometry => Value::bytes(LogicalType::GEOMETRY, self.string(value_index)?),
            V::Bitstring => Value::bytes(LogicalType::BIT, self.string(value_index)?),
            V::Decimal => {
                let (width, scale, unscaled) = self.decimal(value_index)?;
                let (width, scale) = (
                    u8::try_from(width).map_err(|_| Error::internal("VARIANT decimal width"))?,
                    u8::try_from(scale).map_err(|_| Error::internal("VARIANT decimal scale"))?,
                );
                Value::decimal(unscaled, width, scale)
            }
            V::Array => {
                let nested = self.nested(value_index)?;
                let items = (0..nested.child_count)
                    .map(|index| self.to_sql_value(self.child(nested, index)?.values_index))
                    .collect::<Result<Vec<_>>>()?;
                let common = items.first().map(|first| first.logical_type().clone());
                match common {
                    Some(ty) if items.iter().all(|item| has_equal_types(item.logical_type(), &ty)) => {
                        // The LIST has the names of the first item.
                        let items = items.into_iter().map(|item| item.with_names_of(&ty)).collect();
                        Value::list(ty, items)
                    }
                    _ => {
                        // `Value::LIST(VARIANT, items)` casts every item to VARIANT.
                        let encoded =
                            items
                                .iter()
                                .map(|item| {
                                    Ok(encode_value(item)?
                                        .unwrap_or_else(|| Value::null(LogicalType::variant())))
                                })
                                .collect::<Result<Vec<_>>>()?;
                        Value::list(LogicalType::variant(), encoded)
                    }
                }
            }
            V::Object => {
                let nested = self.nested(value_index)?;
                let fields = self
                    .sorted_object_children(nested)?
                    .into_iter()
                    .map(|child| {
                        Ok((
                            ByteString::from(self.child_key(child)?),
                            self.to_sql_value(child.values_index)?,
                        ))
                    })
                    .collect::<Result<Vec<_>>>()?;
                if let [(key, child)] = fields.as_slice()
                    && key.is_empty()
                {
                    // 2.0.1 `ValueConverter::VisitObject`: an empty key can't be a STRUCT member
                    // name (it would become a TUPLE), so the object is a MAP (`{''=1}`).
                    let child_type = child.logical_type().clone();
                    return Ok(Value::map(
                        LogicalType::VARCHAR,
                        child_type,
                        vec![(Value::varchar(""), child.clone())],
                    ));
                }
                Value::struct_value(fields)
            }
        })
    }

    /// `variant_typeof` of value `value_index`.
    fn type_name(&self, value_index: u32) -> Result<ByteString> {
        let mut name = Vec::new();
        self.write_type_name(value_index, &mut name)?;
        Ok(ByteString::from(name))
    }

    /// Appends the `variant_typeof` name of value `value_index` to `out` (2.0.1
    /// `VariantTypeofFunction`, which sorts the keys of an OBJECT).
    fn write_type_name(&self, value_index: u32, out: &mut Vec<u8>) -> Result<()> {
        use std::io::Write as _;
        let type_id = self.type_id(value_index)?;
        let written = match type_id {
            VariantLogicalType::Decimal => {
                let (width, scale, _) = self.decimal(value_index)?;
                write!(out, "DECIMAL({width}, {scale})")
            }
            VariantLogicalType::Object => {
                let nested = self.nested(value_index)?;
                let mut keys = (0..nested.child_count)
                    .map(|index| self.child_key(self.child(nested, index)?))
                    .collect::<Result<Vec<&[u8]>>>()?;
                keys.sort_unstable();
                out.extend_from_slice(b"OBJECT(");
                for (index, key) in keys.iter().enumerate() {
                    if index > 0 {
                        out.extend_from_slice(b", ");
                    }
                    out.extend_from_slice(key);
                }
                out.push(b')');
                Ok(())
            }
            VariantLogicalType::Array => write!(out, "ARRAY({})", self.nested(value_index)?.child_count),
            other => {
                out.extend_from_slice(other.name().as_bytes());
                Ok(())
            }
        };
        written.map_err(|error| Error::internal(error.to_string()))
    }

    /// The length in bytes of the payload of value `value_index`, for copying it verbatim.
    fn payload_size(&self, value_index: u32) -> Result<usize> {
        let type_id = self.type_id(value_index)?;
        if let Some(size) = type_id.fixed_size() {
            return Ok(size);
        }
        let data = self.payload(value_index)?;
        let mut pos = 0;
        if type_id == VariantLogicalType::Decimal {
            let width = varint_decode(data, &mut pos)?;
            varint_decode(data, &mut pos)?;
            return Ok(pos + decimal_size(u32_of(width as usize)?)?);
        }
        let length = varint_decode(data, &mut pos)? as usize;
        Ok(pos + length)
    }

    /// The payload bytes of a non-nested value.
    fn raw_payload(&self, value_index: u32) -> Result<&[u8]> {
        let size = self.payload_size(value_index)?;
        self.payload(value_index)?
            .get(..size)
            .ok_or_else(|| Error::internal("VARIANT payload exceeds its data"))
    }
}

impl VariantData {
    fn entry(&self, value_index: u32) -> Result<VariantEntry> {
        self.values
            .get(value_index as usize)
            .copied()
            .ok_or_else(|| Error::internal("VARIANT value index out of range"))
    }
}

impl VariantAccess for VariantData {
    fn type_tag(&self, value_index: u32) -> Result<u8> {
        Ok(self.entry(value_index)?.type_id)
    }

    fn byte_offset(&self, value_index: u32) -> Result<u32> {
        Ok(self.entry(value_index)?.byte_offset)
    }

    fn child_at(&self, index: u32) -> Result<VariantChild> {
        self.children
            .get(index as usize)
            .copied()
            .ok_or_else(|| Error::internal("VARIANT child index out of range"))
    }

    fn key(&self, index: u32) -> Result<&[u8]> {
        self.keys
            .get(index as usize)
            .map(ByteString::as_bytes)
            .ok_or_else(|| Error::internal("VARIANT key index out of range"))
    }

    fn data(&self) -> &[u8] {
        &self.data
    }

    fn key_count(&self) -> u32 {
        self.keys.len() as u32
    }

    fn value_count(&self) -> u32 {
        self.values.len() as u32
    }
}

/// Whether two types of [`VariantAccess::to_sql_value`] are equal for DuckDB, which ignores the case
/// of the names of STRUCT fields.
fn has_equal_types(left: &LogicalType, right: &LogicalType) -> bool {
    if let (Some(left), Some(right)) = (left.struct_children(), right.struct_children()) {
        return left.len() == right.len()
            && left
                .iter()
                .zip(right)
                .all(|((name, ty), (other_name, other_ty))| {
                    name.as_bytes().eq_ignore_ascii_case(other_name.as_bytes())
                        && has_equal_types(ty, other_ty)
                });
    }
    match (left.child_type(), right.child_type()) {
        (Some(child), Some(other_child)) => left.id() == right.id() && has_equal_types(child, other_child),
        _ => left == right,
    }
}

/// The error for a vector without the VARIANT layout.
pub(crate) fn malformed_vector() -> Error {
    Error::internal("malformed VARIANT vector")
}

/// The size of a DECIMAL payload of `width` digits.
pub(crate) fn decimal_size(width: u32) -> Result<usize> {
    Ok(match width {
        0..=4 => 2,
        5..=9 => 4,
        10..=18 => 8,
        19..=38 => 16,
        _ => return Err(Error::internal(format!("Can't handle decimal of width: {width}"))),
    })
}

/// The STRUCT with the layout of a VARIANT, which stores the values a shredded VARIANT
/// column does not shred (`VariantShredding::GetUnshreddedType`).
pub fn unshredded_type() -> LogicalType {
    LogicalType::struct_type(
        LogicalType::variant()
            .struct_children()
            .unwrap_or_default()
            .to_vec(),
    )
}

/// One step of a VARIANT path (DuckDB's `VariantPathComponent`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VariantPathComponent {
    /// An OBJECT field.
    Key(ByteString),
    /// A 0-based ARRAY index.
    Index(u32),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(value: &Value) -> Value {
        let encoded = encode_value(value).unwrap().unwrap();
        VariantData::from_value(&encoded)
            .unwrap()
            .unwrap()
            .to_sql_value(0)
            .unwrap()
    }

    #[test]
    fn varints_roundtrip() {
        for value in [0u64, 1, 127, 128, 300, u64::from(u32::MAX)] {
            let mut out = Vec::new();
            varint_encode(value, &mut out);
            assert_eq!(out.len(), varint_size(value));
            let mut pos = 0;
            assert_eq!(varint_decode(&out, &mut pos).unwrap(), value);
        }
    }

    #[test]
    fn primitives_roundtrip() {
        for value in [
            Value::integer(42),
            Value::varchar("hello"),
            Value::decimal(15, 3, 1),
            Value::boolean(false),
            Value::double(1.5),
        ] {
            assert_eq!(roundtrip(&value), value);
        }
    }

    #[test]
    fn struct_becomes_object() {
        let value = Value::struct_value(vec![
            ("a".into(), Value::integer(42)),
            (
                "b".into(),
                Value::list(
                    LogicalType::INTEGER,
                    vec![Value::integer(1), Value::null(LogicalType::INTEGER)],
                ),
            ),
        ]);
        let encoded = encode_value(&value).unwrap().unwrap();
        let data = VariantData::from_value(&encoded).unwrap().unwrap();
        assert_eq!(data.type_name(0).unwrap(), "OBJECT(a, b)");
        assert_eq!(data.keys, ["a", "b"]);
        // [1, NULL] has items of different types: a LIST of VARIANT.
        let decoded = data.to_sql_value(0).unwrap();
        assert_eq!(decoded.to_varchar().unwrap(), "{'a': 42, 'b': [1, NULL]}");
    }

    #[test]
    fn vectors_roundtrip() {
        let object = Value::struct_value(vec![
            ("k".into(), Value::varchar("text")),
            (
                "l".into(),
                Value::list(LogicalType::INTEGER, vec![Value::integer(1), Value::integer(2)]),
            ),
        ]);
        let rows: Vec<Option<VariantData>> = [Some(object), None, Some(Value::bigint(7))]
            .iter()
            .map(|value| {
                value
                    .as_ref()
                    .and_then(|value| encode_value(value).unwrap())
                    .map(|encoded| VariantData::from_value(&encoded).unwrap().unwrap())
            })
            .collect();
        for ty in [LogicalType::variant(), unshredded_type()] {
            let vector = VariantData::write_vector(&rows, &ty);
            for (row, expected) in rows.iter().enumerate() {
                assert_eq!(&VariantData::from_vector(&vector, row).unwrap(), expected);
                let value = VariantData::from_value(&vector.get_value(row)).unwrap();
                assert_eq!(&value, expected);
            }
        }
    }
}
