//! Decoding of PostgreSQL's binary values into vectors (`postgres_binary_parser.cpp`).
//!
//! Values are decoded by column. The elements of arrays and the fields of composite values
//! are first located in all rows, and then decoded as columns themselves.
mod nested;
mod numeric;

use crate::rows::{Batch, Field, out_of_buffer};
use crate::types::{Annotation, PostgresType};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::{
    Date, Interval, LogicalType, LogicalTypeId as L, NativeType, PhysicalType, StringHeap, StringT, Time,
    TimeTz, Timestamp, Uuid, Vector,
};
use std::collections::HashMap;

/// 2000-01-01, the day from which PostgreSQL counts.
const EPOCH_DAYS: i32 = 10_957;
const EPOCH_MICROS: i64 = 946_684_800_000_000;
const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Reads the values of one type.
#[derive(Clone, Debug)]
pub struct Decoder {
    ty: LogicalType,
    encoding: Encoding,
}

#[derive(Clone, Debug)]
enum Encoding {
    Bool,
    I16,
    I32,
    U32,
    I64,
    F32,
    F64,
    Ctid,
    String,
    /// Without the trailing spaces.
    PaddedString,
    Jsonb,
    Geometry,
    Date,
    Time,
    TimeTz,
    Timestamp,
    Interval,
    IntervalMonths,
    IntervalMicros,
    Uuid,
    /// The number of digits and of digits after the decimal point; whether NaN and the
    /// infinities, which DECIMAL does not have, are read as NULL.
    Decimal {
        width: u8,
        scale: u8,
        null: bool,
    },
    NumericAsDouble,
    Enum(HashMap<Box<[u8]>, u32>),
    Point,
    /// A list of coordinates.
    Coordinates(nested::Shape),
    Array {
        element: Box<Decoder>,
        dimensions: usize,
    },
    Composite(Vec<Decoder>),
    Unsupported,
}

/// A column of fields: every `stride`-th one from `first`.
#[derive(Clone, Copy)]
struct Fields<'a> {
    bytes: &'a [u8],
    all: &'a [Field],
    first: usize,
    stride: usize,
}

impl<'a> Fields<'a> {
    fn len(&self) -> usize {
        self.all.len() / self.stride
    }
    fn get(&self, row: usize) -> Field {
        self.all[self.first + row * self.stride]
    }
    fn bytes(&self, field: Field) -> &'a [u8] {
        &self.bytes[field.start..field.start + field.length as usize]
    }
}

impl Decoder {
    /// The decoder of a value of type `ty` that the server sends as `postgres`.
    /// `nan_as_null` applies to numbers that are read as DECIMAL.
    pub fn new(ty: &LogicalType, postgres: &PostgresType, nan_as_null: bool) -> Self {
        let encoding = Encoding::new(ty, postgres, nan_as_null);
        Self {
            ty: ty.clone(),
            encoding,
        }
    }

    /// Decodes a column of `batch` into the rows of `vector` from `offset`.
    pub fn read(&self, batch: Batch<'_>, column: usize, vector: &mut Vector, offset: usize) -> Result<()> {
        if batch.rows() == 0 {
            return Ok(());
        }
        let fields = Fields {
            bytes: batch.bytes,
            all: batch.fields,
            first: column,
            stride: batch.columns,
        };
        self.decode(fields, vector, offset)
    }

    fn decode(&self, fields: Fields<'_>, vector: &mut Vector, offset: usize) -> Result<()> {
        use Encoding as E;
        match &self.encoding {
            E::Bool => self.fixed(fields, vector, offset, |[byte]| Ok(byte > 0)),
            E::I16 => self.fixed(fields, vector, offset, |bytes| Ok(i16::from_be_bytes(bytes))),
            E::I32 => self.fixed(fields, vector, offset, |bytes| Ok(i32::from_be_bytes(bytes))),
            E::U32 => self.fixed(fields, vector, offset, |bytes| Ok(u32::from_be_bytes(bytes))),
            E::I64 => self.fixed(fields, vector, offset, |bytes| Ok(i64::from_be_bytes(bytes))),
            E::F32 => self.fixed(fields, vector, offset, |bytes| Ok(f32::from_be_bytes(bytes))),
            E::F64 => self.fixed(fields, vector, offset, |bytes| Ok(f64::from_be_bytes(bytes))),
            E::Ctid => self.fixed(fields, vector, offset, |[a, b, c, d, e, f]| {
                let page = i64::from(i32::from_be_bytes([a, b, c, d]));
                Ok((page << 16) + i64::from(i16::from_be_bytes([e, f])))
            }),
            E::Date => self.fixed(fields, vector, offset, |bytes| {
                Ok(match i32::from_be_bytes(bytes) {
                    i32::MAX => Date::INFINITY,
                    i32::MIN => Date::NEG_INFINITY,
                    days => Date(days.wrapping_add(EPOCH_DAYS)),
                })
            }),
            E::Time => self.fixed(fields, vector, offset, |bytes| {
                Ok(Time(i64::from_be_bytes(bytes)))
            }),
            E::TimeTz => self.fixed(fields, vector, offset, |bytes: [u8; 12]| {
                let (micros, offset) = (head(&bytes), tail(&bytes));
                Ok(TimeTz::new(
                    Time(i64::from_be_bytes(micros)),
                    i32::from_be_bytes(offset).wrapping_neg(),
                ))
            }),
            E::Timestamp => self.fixed(fields, vector, offset, |bytes| {
                timestamp(i64::from_be_bytes(bytes))
            }),
            E::Interval => self.fixed(fields, vector, offset, |bytes: [u8; 16]| {
                let rest: [u8; 8] = tail(&bytes);
                Ok(Interval {
                    micros: i64::from_be_bytes(head(&bytes)),
                    days: i32::from_be_bytes(head(&rest)),
                    months: i32::from_be_bytes(tail(&rest)),
                })
            }),
            E::IntervalMonths => self.fixed(fields, vector, offset, |bytes| {
                Ok(Interval {
                    months: i32::from_be_bytes(bytes),
                    days: 0,
                    micros: 0,
                })
            }),
            E::IntervalMicros => self.fixed(fields, vector, offset, |bytes| {
                let micros = i64::from_be_bytes(bytes);
                Ok(Interval {
                    months: 0,
                    days: (micros / MICROS_PER_DAY) as i32,
                    micros: micros % MICROS_PER_DAY,
                })
            }),
            E::Uuid => self.fixed(fields, vector, offset, |bytes| {
                Ok(Uuid::from_u128(u128::from_be_bytes(bytes)))
            }),
            E::String => strings(fields, vector, offset, |bytes, heap| Ok(heap.add(bytes))),
            E::PaddedString => strings(fields, vector, offset, |bytes, heap| {
                Ok(heap.add(trim_padding(bytes)))
            }),
            E::Jsonb => strings(fields, vector, offset, |bytes, heap| match bytes {
                [1, json @ ..] => Ok(heap.add(json)),
                [version, ..] => Err(Error::not_implemented(format!(
                    "JSONB version number mismatch, expected 1, got {version}"
                ))),
                [] => Err(out_of_buffer("ReadInteger")),
            }),
            E::Geometry => strings(fields, vector, offset, |bytes, heap| {
                let geometry = roastedduck_types::geometry::from_binary(bytes, true)?
                    .ok_or_else(|| Error::invalid_input("Failed to parse Postgres geometry data"))?;
                Ok(heap.add(&geometry))
            }),
            E::Decimal { width, scale, null } => {
                self.decode_decimal(fields, vector, offset, (*width, *scale), *null)
            }
            E::NumericAsDouble => variable(fields, vector, offset, |bytes| {
                numeric::Digits::parse(bytes)?.to_double().map(Some)
            }),
            E::Enum(labels) => self.decode_enum(fields, vector, offset, labels),
            E::Point => self.decode_point(fields, vector, offset),
            E::Coordinates(shape) => nested::coordinates(*shape, fields, vector, offset),
            E::Array { element, dimensions } => {
                nested::arrays(&self.ty, element, *dimensions, fields, vector, offset)
            }
            E::Composite(children) => nested::composites(children, fields, vector, offset),
            E::Unsupported => {
                for row in 0..fields.len() {
                    if fields.get(row).length >= 0 {
                        return Err(Error::internal(format!("Unsupported Type {}", self.ty)));
                    }
                    vector.set_null(offset + row);
                }
                Ok(())
            }
        }
    }

    /// Values of `N` bytes each. Their length is all that shows whether the data has the
    /// expected type.
    fn fixed<T: NativeType, const N: usize>(
        &self,
        fields: Fields<'_>,
        vector: &mut Vector,
        offset: usize,
        convert: impl Fn([u8; N]) -> Result<T>,
    ) -> Result<()> {
        variable(fields, vector, offset, |bytes| {
            let value = <[u8; N]>::try_from(bytes).map_err(|_| self.length_error(N, bytes.len()))?;
            convert(value).map(Some)
        })
    }

    #[cold]
    fn length_error(&self, expected: usize, length: usize) -> Error {
        Error::invalid_input(format!(
            "Postgres binary reader - expected {expected} bytes for a value of type {}, got {length}",
            self.ty
        ))
    }

    fn decode_decimal(
        &self,
        fields: Fields<'_>,
        vector: &mut Vector,
        offset: usize,
        (width, scale): (u8, u8),
        null: bool,
    ) -> Result<()> {
        let read = |bytes: &[u8]| {
            if bytes.len() < 8 {
                return Err(Error::invalid_input(format!(
                    "Need at least 8 bytes to read a Postgres decimal. Got {}",
                    bytes.len()
                )));
            }
            numeric::Digits::parse(bytes)?.to_decimal(width, scale, null)
        };
        match self.ty.physical_type() {
            PhysicalType::Int16 => variable(fields, vector, offset, |b| Ok(read(b)?.map(|v| v as i16))),
            PhysicalType::Int32 => variable(fields, vector, offset, |b| Ok(read(b)?.map(|v| v as i32))),
            PhysicalType::Int64 => variable(fields, vector, offset, |b| Ok(read(b)?.map(|v| v as i64))),
            _ => variable(fields, vector, offset, read),
        }
    }

    fn decode_enum(
        &self,
        fields: Fields<'_>,
        vector: &mut Vector,
        offset: usize,
        labels: &HashMap<Box<[u8]>, u32>,
    ) -> Result<()> {
        let read = |bytes: &[u8]| {
            labels.get(bytes).copied().map(Some).ok_or_else(|| {
                Error::new(
                    ErrorKind::Io,
                    format!("Could not map ENUM value {}", String::from_utf8_lossy(bytes)),
                )
            })
        };
        match self.ty.physical_type() {
            PhysicalType::UInt8 => variable(fields, vector, offset, |b| Ok(read(b)?.map(|v| v as u8))),
            PhysicalType::UInt16 => variable(fields, vector, offset, |b| Ok(read(b)?.map(|v| v as u16))),
            _ => variable(fields, vector, offset, read),
        }
    }

    fn decode_point(&self, fields: Fields<'_>, vector: &mut Vector, offset: usize) -> Result<()> {
        for row in 0..fields.len() {
            let field = fields.get(row);
            if field.length < 0 {
                vector.set_null(offset + row);
                continue;
            }
            let bytes = fields.bytes(field);
            let point = <[u8; 16]>::try_from(bytes).map_err(|_| self.length_error(16, bytes.len()))?;
            if let Some([x, y]) = vector.struct_children_mut() {
                x.values_mut()[offset + row] = f64::from_be_bytes(head(&point));
                y.values_mut()[offset + row] = f64::from_be_bytes(tail(&point));
            }
        }
        Ok(())
    }
}

impl Encoding {
    fn new(ty: &LogicalType, postgres: &PostgresType, nan_as_null: bool) -> Self {
        let child = |index: usize, ty: &LogicalType| {
            let standard = PostgresType::default();
            Decoder::new(ty, postgres.children.get(index).unwrap_or(&standard), nan_as_null)
        };
        match (ty.id(), postgres.annotation) {
            (L::Boolean, _) => Self::Bool,
            (L::SmallInt, _) => Self::I16,
            (L::Integer, _) => Self::I32,
            (L::UInteger, _) => Self::U32,
            (L::BigInt, Annotation::Ctid) => Self::Ctid,
            (L::BigInt, _) => Self::I64,
            (L::Float, _) => Self::F32,
            (L::Double, Annotation::NumericAsDouble) => Self::NumericAsDouble,
            (L::Double, _) => Self::F64,
            (L::Varchar | L::Blob, Annotation::Jsonb) => Self::Jsonb,
            (L::Varchar | L::Blob, Annotation::FixedLengthChar) => Self::PaddedString,
            (L::Varchar | L::Blob, _) => Self::String,
            (L::Geometry, _) => Self::Geometry,
            (L::Decimal, _) => {
                let (width, scale) = ty.decimal_properties().unwrap_or_default();
                Self::Decimal {
                    width,
                    scale,
                    null: nan_as_null,
                }
            }
            (L::Date, _) => Self::Date,
            (L::Time, _) => Self::Time,
            (L::TimeTz, _) => Self::TimeTz,
            (L::Timestamp | L::TimestampTz, _) => Self::Timestamp,
            (L::Enum, _) => Self::Enum(
                ty.enum_values()
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .map(|(index, label)| (label.as_bytes().into(), index as u32))
                    .collect(),
            ),
            (L::Interval, Annotation::IntervalYearToMonth) => Self::IntervalMonths,
            (L::Interval, Annotation::IntervalDayToSecond) => Self::IntervalMicros,
            (L::Interval, _) => Self::Interval,
            (L::Uuid, _) => Self::Uuid,
            (L::List, Annotation::Line | Annotation::Circle) => Self::Coordinates(nested::Shape::Fixed(3)),
            (L::List, Annotation::LineSegment | Annotation::Box) => {
                Self::Coordinates(nested::Shape::Fixed(4))
            }
            (L::List, Annotation::Path) => Self::Coordinates(nested::Shape::Path),
            (L::List, Annotation::Polygon) => Self::Coordinates(nested::Shape::Polygon),
            (L::List, _) => {
                let mut dimensions = 0;
                let (mut element, mut element_type) = (ty, postgres);
                let standard = PostgresType::default();
                while element.id() == L::List
                    && let Some(child) = element.child_type()
                {
                    dimensions += 1;
                    element = child;
                    element_type = element_type.children.first().unwrap_or(&standard);
                    // A geometric type is itself a list, and not another dimension.
                    if element_type.annotation != Annotation::Standard {
                        break;
                    }
                }
                Self::Array {
                    element: Box::new(Decoder::new(element, element_type, nan_as_null)),
                    dimensions,
                }
            }
            (L::Struct, Annotation::Point) => Self::Point,
            (L::Struct, _) => Self::Composite(
                ty.struct_children()
                    .unwrap_or_default()
                    .iter()
                    .enumerate()
                    .map(|(index, (_, field))| child(index, field))
                    .collect(),
            ),
            _ => Self::Unsupported,
        }
    }
}

/// Converts the values that are not NULL; `convert` may still make one NULL.
#[inline]
fn variable<T: NativeType>(
    fields: Fields<'_>,
    vector: &mut Vector,
    offset: usize,
    mut convert: impl FnMut(&[u8]) -> Result<Option<T>>,
) -> Result<()> {
    let count = fields.len();
    let mut nulls = Vec::new();
    let values = &mut vector.values_mut::<T>()[offset..offset + count];
    for (row, value) in values.iter_mut().enumerate() {
        let field = fields.get(row);
        if field.length >= 0
            && let Some(converted) = convert(fields.bytes(field))?
        {
            *value = converted;
        } else {
            nulls.push(row);
        }
    }
    for row in nulls {
        vector.set_null(offset + row);
    }
    Ok(())
}

/// Like [`variable`], with a heap for strings that do not fit into the vector.
fn strings(
    fields: Fields<'_>,
    vector: &mut Vector,
    offset: usize,
    mut convert: impl FnMut(&[u8], &mut StringHeap) -> Result<StringT>,
) -> Result<()> {
    let mut heap = StringHeap::default();
    let result = variable(fields, vector, offset, |bytes| {
        convert(bytes, &mut heap).map(Some)
    });
    vector.add_heap(heap);
    result
}

fn timestamp(value: i64) -> Result<Timestamp> {
    match value {
        i64::MAX => Ok(Timestamp::INFINITY),
        i64::MIN => Ok(Timestamp::NEG_INFINITY),
        micros => micros
            .checked_add(EPOCH_MICROS)
            .map(Timestamp)
            .filter(|timestamp| timestamp.is_finite())
            .ok_or_else(|| Error::conversion("timestamp out of range")),
    }
}

/// Only spaces are padding, not tabs or line breaks.
fn trim_padding(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .rposition(|byte| *byte != b' ')
        .map_or(0, |last| last + 1);
    &bytes[..end]
}

/// The first `N` bytes of an array that is at least that long.
fn head<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut head = [0; N];
    head.copy_from_slice(&bytes[..N]);
    head
}
fn tail<const N: usize>(bytes: &[u8]) -> [u8; N] {
    let mut tail = [0; N];
    tail.copy_from_slice(&bytes[bytes.len() - N..]);
    tail
}
