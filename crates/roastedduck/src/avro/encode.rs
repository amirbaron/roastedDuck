//! Encodes the rows of chunks as the data of blocks.

use roastedduck_common::{Error, Result, stack};
use roastedduck_csv::multi_file::schema::type_id_name;
use roastedduck_types::{
    DataChunk, ListEntry, LogicalType, LogicalTypeId, NativeType, Sel, StringT, Unified, Uuid, ValidityMask,
    Vector,
};

use super::copy_options::EMPTY_STRUCT_MARKER;
use super::schema::{Document, NamedType, Schema};

/// A block is complete with this many bytes, also if it has few rows.
const BLOCK_BYTES: usize = 16 << 20;

/// The rows of a block before they are compressed.
#[derive(Debug, Default)]
pub(super) struct Rows {
    pub data: Vec<u8>,
    pub count: u64,
}

/// Appends a zigzag variable-length integer.
#[inline]
pub(super) fn write_long(value: i64, out: &mut Vec<u8>) {
    let mut value = ((value << 1) ^ (value >> 63)) as u64;
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Appends a length and the bytes.
#[inline]
pub(super) fn write_bytes(bytes: &[u8], out: &mut Vec<u8>) {
    write_long(bytes.len() as i64, out);
    out.extend_from_slice(bytes);
}

/// The rows of `chunk`, in more than one block if they are large. The fields of the record at
/// the root of `document` are the columns.
pub(super) fn encode(document: &Document, chunk: &DataChunk) -> Result<Vec<Rows>> {
    let fields = fields(document, &document.root)?;
    let columns = fields
        .iter()
        .zip(chunk.columns())
        .map(|(schema, vector)| Column::new(document, schema, vector))
        .collect::<Result<Vec<_>>>()?;
    let mut blocks = Vec::new();
    let mut rows = Rows::default();
    for row in 0..chunk.len() {
        for column in &columns {
            column.write(row, &mut rows.data)?;
        }
        rows.count += 1;
        if rows.data.len() >= BLOCK_BYTES {
            blocks.push(std::mem::take(&mut rows));
        }
    }
    if rows.count > 0 {
        blocks.push(rows);
    }
    Ok(blocks)
}

/// The types of the fields of a record.
fn fields<'a>(document: &'a Document, schema: &Schema) -> Result<Vec<&'a Schema>> {
    match schema {
        Schema::Named(index) => match &document.named[*index].ty {
            NamedType::Record(fields) => Ok(fields.iter().map(|field| &field.schema).collect()),
            _ => Err(mismatch()),
        },
        _ => Err(mismatch()),
    }
}

#[cold]
fn mismatch() -> Error {
    Error::internal("Mismatched Avro schema and column")
}

/// The values of a column or nested field of a chunk.
struct Column<'a> {
    ty: &'a LogicalType,
    /// Whether the values are in a union with null.
    nullable: bool,
    values: Values<'a>,
}

enum Values<'a> {
    Null,
    Boolean(Unified<'a, bool>),
    Int8(Unified<'a, i8>),
    Int16(Unified<'a, i16>),
    Int32(Unified<'a, i32>),
    Int64(Unified<'a, i64>),
    UInt8(Unified<'a, u8>),
    UInt16(Unified<'a, u16>),
    UInt32(Unified<'a, u32>),
    /// Timestamps in a unit of this many microseconds.
    Scaled(Unified<'a, i64>, i64),
    Float(Unified<'a, f32>),
    Double(Unified<'a, f64>),
    Uuid(Unified<'a, Uuid>),
    Bytes(&'a Vector, Unified<'a, StringT>),
    Decimal(Decimals<'a>, usize),
    Struct {
        sel: Sel<'a>,
        validity: &'a ValidityMask,
        fields: Vec<Column<'a>>,
    },
    List(Unified<'a, ListEntry>, Box<Column<'a>>),
}

/// The values of a DECIMAL column.
enum Decimals<'a> {
    Int16(Unified<'a, i16>),
    Int32(Unified<'a, i32>),
    Int64(Unified<'a, i64>),
    Int128(Unified<'a, i128>),
}

impl Decimals<'_> {
    #[inline]
    fn get(&self, row: usize) -> Option<i128> {
        match self {
            Self::Int16(values) => values.get(row).map(i128::from),
            Self::Int32(values) => values.get(row).map(i128::from),
            Self::Int64(values) => values.get(row).map(i128::from),
            Self::Int128(values) => values.get(row),
        }
    }
}

impl<'a> Column<'a> {
    fn new(document: &Document, schema: &Schema, vector: &'a Vector) -> Result<Self> {
        let (schema, nullable) = match schema {
            Schema::Union(branches) => (branches.last().ok_or_else(mismatch)?, true),
            schema => (schema, false),
        };
        Ok(Self {
            ty: vector.logical_type(),
            nullable,
            values: stack::grow(|| Values::new(document, schema, vector))?,
        })
    }

    fn write(&self, row: usize, out: &mut Vec<u8>) -> Result<()> {
        match &self.values {
            Values::Null => {}
            Values::Boolean(values) => self.put(values, row, out, |value, out| out.push(u8::from(value)))?,
            Values::Int8(values) => self.put(values, row, out, |value, out| write_long(value.into(), out))?,
            Values::Int16(values) => {
                self.put(values, row, out, |value, out| write_long(value.into(), out))?;
            }
            Values::Int32(values) => {
                self.put(values, row, out, |value, out| write_long(value.into(), out))?;
            }
            Values::Int64(values) => self.put(values, row, out, write_long)?,
            Values::UInt8(values) => {
                self.put(values, row, out, |value, out| write_long(value.into(), out))?;
            }
            Values::UInt16(values) => {
                self.put(values, row, out, |value, out| write_long(value.into(), out))?;
            }
            Values::UInt32(values) => {
                self.put(values, row, out, |value, out| write_long(value.into(), out))?;
            }
            Values::Scaled(values, unit) => {
                if let Some(value) = self.begin(values.get(row), out)? {
                    // The infinities are the same in every unit.
                    let micros = if value.unsigned_abs() == i64::MAX as u64 {
                        value
                    } else {
                        value.checked_mul(*unit).ok_or_else(|| {
                            Error::conversion(format!("Could not convert {} to microseconds", self.ty))
                        })?
                    };
                    write_long(micros, out);
                }
            }
            Values::Float(values) => {
                self.put(values, row, out, |value, out| out.extend(value.to_le_bytes()))?;
            }
            Values::Double(values) => {
                self.put(values, row, out, |value, out| out.extend(value.to_le_bytes()))?;
            }
            Values::Uuid(values) => {
                self.put(values, row, out, |value, out| {
                    out.extend(value.to_u128().to_be_bytes());
                })?;
            }
            Values::Bytes(vector, values) => {
                if let Some(value) = self.begin(values.get(row), out)? {
                    write_bytes(vector.string_value(&value), out);
                }
            }
            Values::Decimal(values, size) => {
                if let Some(value) = self.begin(values.get(row), out)? {
                    out.extend_from_slice(&value.to_be_bytes()[16 - size..]);
                }
            }
            Values::Struct {
                sel,
                validity,
                fields,
            } => {
                let slot = sel.slot(row);
                if self.begin(validity.is_valid(slot).then_some(()), out)?.is_some() {
                    stack::grow(|| fields.iter().try_for_each(|field| field.write(slot, out)))?;
                }
            }
            Values::List(entries, child) => {
                if let Some(entry) = self.begin(entries.get(row), out)? {
                    if entry.length > 0 {
                        write_long(entry.length as i64, out);
                        stack::grow(|| {
                            (entry.offset..entry.offset + entry.length)
                                .try_for_each(|row| child.write(row as usize, out))
                        })?;
                    }
                    out.push(0);
                }
            }
        }
        Ok(())
    }

    /// Writes the branch of the union, and returns the value to write after it.
    #[inline]
    fn begin<T>(&self, value: Option<T>, out: &mut Vec<u8>) -> Result<Option<T>> {
        if self.nullable {
            // The branches are 0 and 1, of which 1 is written as 2.
            out.push(if value.is_some() { 2 } else { 0 });
        } else if value.is_none() {
            return Err(self.unexpected_null());
        }
        Ok(value)
    }

    #[inline]
    fn put<T: NativeType>(
        &self,
        values: &Unified<'_, T>,
        row: usize,
        out: &mut Vec<u8>,
        write: impl FnOnce(T, &mut Vec<u8>),
    ) -> Result<()> {
        if let Some(value) = self.begin(values.get(row), out)? {
            write(value, out);
        }
        Ok(())
    }

    #[cold]
    fn unexpected_null(&self) -> Error {
        Error::invalid_input(format!(
            "Cannot insert NULL to non-nullable field of type {}",
            type_id_name(self.ty)
        ))
    }
}

impl<'a> Values<'a> {
    fn new(document: &Document, schema: &Schema, vector: &'a Vector) -> Result<Self> {
        use LogicalTypeId as Id;

        Ok(match vector.logical_type().id() {
            Id::SqlNull => Self::Null,
            Id::Boolean => Self::Boolean(vector.unified()),
            Id::TinyInt => Self::Int8(vector.unified()),
            Id::SmallInt => Self::Int16(vector.unified()),
            Id::Integer | Id::Date => Self::Int32(vector.unified()),
            Id::UTinyInt => Self::UInt8(vector.unified()),
            Id::USmallInt => Self::UInt16(vector.unified()),
            Id::UInteger => Self::UInt32(vector.unified()),
            Id::TimestampSec => Self::Scaled(vector.unified(), 1_000_000),
            Id::TimestampMs => Self::Scaled(vector.unified(), 1000),
            Id::BigInt | Id::Time | Id::Timestamp | Id::TimestampTz | Id::TimestampNs | Id::TimestampTzNs => {
                Self::Int64(vector.unified())
            }
            Id::Float => Self::Float(vector.unified()),
            Id::Double => Self::Double(vector.unified()),
            Id::Uuid => Self::Uuid(vector.unified()),
            Id::Varchar | Id::Blob => Self::Bytes(vector, vector.unified()),
            Id::Decimal => {
                let (width, _) = vector.logical_type().decimal_properties().ok_or_else(mismatch)?;
                let values = match width {
                    0..=4 => Decimals::Int16(vector.unified()),
                    5..=9 => Decimals::Int32(vector.unified()),
                    10..=18 => Decimals::Int64(vector.unified()),
                    _ => Decimals::Int128(vector.unified()),
                };
                Self::Decimal(values, super::copy_options::decimal_size(width))
            }
            Id::Struct => {
                let children = vector.struct_children().ok_or_else(mismatch)?;
                let names = vector.logical_type().struct_children().ok_or_else(mismatch)?;
                let children = children
                    .iter()
                    .zip(names)
                    .filter(|(_, (name, _))| name.as_bytes() != EMPTY_STRUCT_MARKER);
                Self::Struct {
                    sel: vector.sel(),
                    validity: vector.validity(),
                    fields: fields(document, schema)?
                        .into_iter()
                        .zip(children)
                        .map(|(schema, (child, _))| Column::new(document, schema, child))
                        .collect::<Result<_>>()?,
                }
            }
            Id::List | Id::Map => {
                let Schema::Array { items, .. } = schema else {
                    return Err(mismatch());
                };
                let (child, _) = vector.list_child().ok_or_else(mismatch)?;
                Self::List(vector.unified(), Box::new(Column::new(document, items, child)?))
            }
            _ => return Err(mismatch()),
        })
    }
}
