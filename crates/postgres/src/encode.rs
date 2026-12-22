//! Encoding of vectors as binary COPY data (`postgres_binary_writer.hpp`).
mod nulls;
mod numeric;
mod text;

pub use nulls::replace_nulls;
pub use text::{TEXT_FOOTER, append_text_rows, quote_nested};

use crate::types::{element_oid, geometry_srid};
use roastedduck_common::{Error, Result};
use roastedduck_types::{
    Date, Interval, ListEntry, LogicalType, LogicalTypeId as L, PhysicalType, Sel, StringT, Time, TimeTz,
    Timestamp, Uuid, Value, Vector,
};
use std::ops::Range;

pub const COPY_HEADER: &[u8] = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0";
pub const COPY_FOOTER: &[u8] = &[0xff, 0xff];

const EPOCH_DAYS: i32 = 10_957;
const EPOCH_MICROS: i64 = 946_684_800_000_000;
/// The ranges of PostgreSQL's DATE and TIMESTAMP types, which are smaller than DuckDB's.
const MIN_DATE: i32 = -2_440_589;
const MAX_DATE: i32 = 2_145_042_906;
const TIMESTAMPS: Range<i64> = -211_813_488_000_000_000..9_223_371_331_200_000_000;

/// Appends rows of `columns` to `output`. NUL bytes in text, which PostgreSQL cannot store,
/// are replaced by `null_replacement` or are an error.
pub fn append_rows(
    columns: &[&Vector],
    rows: Range<usize>,
    null_replacement: Option<&[u8]>,
    output: &mut Vec<u8>,
) -> Result<()> {
    let columns = columns
        .iter()
        .map(|vector| Column::new(vector))
        .collect::<Result<Vec<_>>>()?;
    let count = i16::try_from(columns.len())
        .map_err(|_| Error::invalid_input("Too many columns for Postgres COPY"))?;
    let mut writer = Writer {
        output,
        null_replacement,
    };
    for row in rows {
        writer.output.extend_from_slice(&count.to_be_bytes());
        for column in &columns {
            writer.value(column, row)?;
        }
    }
    Ok(())
}

/// A vector with its values in the form that is written.
struct Column<'a> {
    vector: &'a Vector,
    selection: Sel<'a>,
    values: Values<'a>,
}

enum Values<'a> {
    Bool(&'a [bool]),
    I16(&'a [i16]),
    I32(&'a [i32]),
    I64(&'a [i64]),
    F32(&'a [f32]),
    F64(&'a [f64]),
    Decimal(Integers<'a>, u8),
    Date(&'a [Date]),
    Time(&'a [Time]),
    TimeTz(&'a [TimeTz]),
    Timestamp(&'a [Timestamp]),
    Interval(&'a [Interval]),
    Uuid(&'a [Uuid]),
    Text(&'a [StringT]),
    Blob(&'a [StringT]),
    Geometry(&'a [StringT], Option<i32>),
    Enum(Labels<'a>),
    List {
        entries: &'a [ListEntry],
        child: Box<Column<'a>>,
        oid: u32,
    },
    Struct(Vec<(u32, Column<'a>)>),
    /// Only NULLs of this type can be written.
    Unsupported(&'a LogicalType),
}

/// Unscaled decimals in the width that their precision needs.
enum Integers<'a> {
    I16(&'a [i16]),
    I32(&'a [i32]),
    I64(&'a [i64]),
    I128(&'a [i128]),
}

struct Labels<'a> {
    labels: &'a [roastedduck_common::ByteString],
    positions: Positions<'a>,
}

enum Positions<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
    U32(&'a [u32]),
}

impl<'a> Labels<'a> {
    fn new(vector: &'a Vector) -> Self {
        Self {
            labels: vector.logical_type().enum_values().unwrap_or_default(),
            positions: match vector.logical_type().physical_type() {
                PhysicalType::UInt8 => Positions::U8(vector.values()),
                PhysicalType::UInt16 => Positions::U16(vector.values()),
                _ => Positions::U32(vector.values()),
            },
        }
    }
    fn get(&self, slot: usize) -> &'a [u8] {
        let position = match self.positions {
            Positions::U8(positions) => usize::from(positions[slot]),
            Positions::U16(positions) => usize::from(positions[slot]),
            Positions::U32(positions) => positions[slot] as usize,
        };
        self.labels.get(position).map_or(&[], |label| label.as_bytes())
    }
}

impl<'a> Column<'a> {
    fn new(vector: &'a Vector) -> Result<Self> {
        let ty = vector.logical_type();
        let values = match ty.id() {
            L::Boolean => Values::Bool(vector.values()),
            L::SmallInt => Values::I16(vector.values()),
            L::Integer => Values::I32(vector.values()),
            L::BigInt => Values::I64(vector.values()),
            L::Float => Values::F32(vector.values()),
            L::Double => Values::F64(vector.values()),
            L::Decimal => {
                let scale = ty.decimal_properties().map_or(0, |(_, scale)| scale);
                let integers = match ty.physical_type() {
                    PhysicalType::Int16 => Integers::I16(vector.values()),
                    PhysicalType::Int32 => Integers::I32(vector.values()),
                    PhysicalType::Int64 => Integers::I64(vector.values()),
                    _ => Integers::I128(vector.values()),
                };
                Values::Decimal(integers, scale)
            }
            L::Date => Values::Date(vector.values()),
            L::Time => Values::Time(vector.values()),
            L::TimeTz => Values::TimeTz(vector.values()),
            L::Timestamp | L::TimestampTz => Values::Timestamp(vector.values()),
            L::Interval => Values::Interval(vector.values()),
            L::Uuid => Values::Uuid(vector.values()),
            L::Varchar => Values::Text(vector.values()),
            L::Blob => Values::Blob(vector.values()),
            L::Geometry => Values::Geometry(vector.values(), geometry_srid(ty)),
            L::Enum => Values::Enum(Labels::new(vector)),
            L::List => {
                let (child, _) = vector
                    .list_child()
                    .ok_or_else(|| Error::internal("Postgres list vector without a child"))?;
                Values::List {
                    entries: vector.values(),
                    child: Box::new(Self::new(child)?),
                    oid: element_oid(child.logical_type())?,
                }
            }
            L::Struct => Values::Struct(
                vector
                    .struct_children()
                    .unwrap_or_default()
                    .iter()
                    .map(|child| Ok((element_oid(child.logical_type())?, Self::new(child)?)))
                    .collect::<Result<_>>()?,
            ),
            _ => Values::Unsupported(ty),
        };
        Ok(Self {
            vector,
            selection: vector.sel(),
            values,
        })
    }
}

struct Writer<'a> {
    output: &'a mut Vec<u8>,
    null_replacement: Option<&'a [u8]>,
}

impl Writer<'_> {
    fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        let length = i32::try_from(bytes.len())
            .map_err(|_| Error::invalid_input("Postgres COPY field is too large"))?;
        self.output.extend_from_slice(&length.to_be_bytes());
        self.output.extend_from_slice(bytes);
        Ok(())
    }

    fn value(&mut self, column: &Column<'_>, row: usize) -> Result<()> {
        if column.vector.is_null(row) {
            self.output.extend_from_slice(&(-1i32).to_be_bytes());
            return Ok(());
        }
        let slot = column.selection.slot(row);
        match &column.values {
            Values::Bool(values) => self.bytes(&[u8::from(values[slot])]),
            Values::I16(values) => self.bytes(&values[slot].to_be_bytes()),
            Values::I32(values) => self.bytes(&values[slot].to_be_bytes()),
            Values::I64(values) => self.bytes(&values[slot].to_be_bytes()),
            Values::F32(values) => self.bytes(&values[slot].to_be_bytes()),
            Values::F64(values) => self.bytes(&values[slot].to_be_bytes()),
            Values::Decimal(values, scale) => {
                match values {
                    Integers::I16(values) => numeric::write(i128::from(values[slot]), *scale, self.output),
                    Integers::I32(values) => numeric::write(i128::from(values[slot]), *scale, self.output),
                    Integers::I64(values) => numeric::write(i128::from(values[slot]), *scale, self.output),
                    Integers::I128(values) => numeric::write(values[slot], *scale, self.output),
                }
                Ok(())
            }
            Values::Date(values) => self.bytes(&date(values[slot])?.to_be_bytes()),
            Values::Time(values) => self.bytes(&values[slot].0.to_be_bytes()),
            Values::TimeTz(values) => {
                let mut bytes = [0; 12];
                bytes[..8].copy_from_slice(&values[slot].time().0.to_be_bytes());
                bytes[8..].copy_from_slice(&(-values[slot].offset()).to_be_bytes());
                self.bytes(&bytes)
            }
            Values::Timestamp(values) => self.bytes(&timestamp(values[slot])?.to_be_bytes()),
            Values::Interval(values) => {
                let mut bytes = [0; 16];
                bytes[..8].copy_from_slice(&values[slot].micros.to_be_bytes());
                bytes[8..12].copy_from_slice(&values[slot].days.to_be_bytes());
                bytes[12..].copy_from_slice(&values[slot].months.to_be_bytes());
                self.bytes(&bytes)
            }
            Values::Uuid(values) => self.bytes(&values[slot].to_u128().to_be_bytes()),
            Values::Text(values) => {
                let text = column.vector.string_value(&values[slot]);
                self.text(text)
            }
            Values::Blob(values) => self.bytes(column.vector.string_value(&values[slot])),
            Values::Geometry(values, srid) => self.geometry(column.vector.string_value(&values[slot]), *srid),
            Values::Enum(labels) => self.text(labels.get(slot)),
            Values::List { entries, child, oid } => self.list(entries[slot], child, *oid),
            Values::Struct(children) => self.sized(|writer| {
                writer
                    .output
                    .extend_from_slice(&(children.len() as u32).to_be_bytes());
                for (oid, child) in children {
                    writer.output.extend_from_slice(&oid.to_be_bytes());
                    writer.value(child, slot)?;
                }
                Ok(())
            }),
            Values::Unsupported(ty) => Err(Error::not_implemented(format!(
                "Type \"{ty}\" is not supported for Postgres binary copy"
            ))),
        }
    }

    fn text(&mut self, text: &[u8]) -> Result<()> {
        if text.contains(&0) {
            let replaced = replace_nulls(text, self.null_replacement)?;
            self.bytes(&replaced)
        } else {
            self.bytes(text)
        }
    }

    /// Well-known binary, with the number of the coordinate system if the type has one.
    fn geometry(&mut self, wkb: &[u8], srid: Option<i32>) -> Result<()> {
        const HAS_SRID: u8 = 0x20;
        let (Some(srid), Some((header, rest))) = (srid, wkb.split_first_chunk::<5>()) else {
            return self.bytes(wkb);
        };
        self.sized(|writer| {
            // DuckDB's geometries are little-endian: the flag is in the last byte of the type.
            let mut header = *header;
            header[4] |= HAS_SRID;
            writer.output.extend_from_slice(&header);
            writer.output.extend_from_slice(&srid.to_le_bytes());
            writer.output.extend_from_slice(rest);
            Ok(())
        })
    }

    /// Writes content before its length is known.
    fn sized(&mut self, write: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let start = self.output.len();
        self.output.extend_from_slice(&[0; 4]);
        write(self)?;
        let length = i32::try_from(self.output.len() - start - 4)
            .map_err(|_| Error::invalid_input("Postgres COPY field is too large"))?;
        self.output[start..start + 4].copy_from_slice(&length.to_be_bytes());
        Ok(())
    }

    fn list(&mut self, entry: ListEntry, child: &Column<'_>, oid: u32) -> Result<()> {
        // The first list of each level tells the length that all of that level must have.
        let mut lengths = Vec::new();
        if entry.length > 0 {
            let (mut entry, mut column) = (entry, child);
            loop {
                lengths.push(entry.length);
                let Values::List { entries, child, .. } = &column.values else {
                    break;
                };
                let first = entry.offset as usize;
                entry = if entry.length == 0 || column.vector.is_null(first) {
                    ListEntry::new(0, 0)
                } else {
                    entries[column.selection.slot(first)]
                };
                column = child;
            }
        }
        self.sized(|writer| {
            let words = [lengths.len() as u32, u32::from(!lengths.is_empty()), oid];
            for word in words {
                writer.output.extend_from_slice(&word.to_be_bytes());
            }
            for length in &lengths {
                writer.output.extend_from_slice(&(*length as u32).to_be_bytes());
                // Arrays start at 1.
                writer.output.extend_from_slice(&1u32.to_be_bytes());
            }
            if lengths.is_empty() {
                return Ok(());
            }
            writer.elements(entry, child, &lengths)
        })
    }

    fn elements(&mut self, entry: ListEntry, child: &Column<'_>, lengths: &[u64]) -> Result<()> {
        let expected = lengths.first().copied().unwrap_or_default();
        if entry.length != expected {
            return Err(Error::invalid_input(format!(
                "Postgres multidimensional arrays must all have matching dimensions - found a length mismatch (found {} entries, expected {expected})",
                entry.length
            )));
        }
        for row in entry.range() {
            if let Values::List {
                entries,
                child: inner,
                ..
            } = &child.values
            {
                let entry = if child.vector.is_null(row) {
                    ListEntry::new(0, 0)
                } else {
                    entries[child.selection.slot(row)]
                };
                self.elements(entry, inner, &lengths[1..])?;
            } else {
                self.value(child, row)?;
            }
        }
        Ok(())
    }
}

fn date(date: Date) -> Result<i32> {
    match date {
        Date::INFINITY => Ok(i32::MAX),
        Date::NEG_INFINITY => Ok(i32::MIN),
        Date(days) if days > MIN_DATE && days < MAX_DATE => Ok(days - EPOCH_DAYS),
        _ => Err(Error::invalid_input(format!(
            "DATE \"{}\" is out of range for Postgres' DATE field",
            Value::date(date).to_varchar()?
        ))),
    }
}

fn timestamp(timestamp: Timestamp) -> Result<i64> {
    match timestamp {
        Timestamp::INFINITY => Ok(i64::MAX),
        Timestamp::NEG_INFINITY => Ok(i64::MIN),
        Timestamp(micros) => match micros.checked_sub(EPOCH_MICROS) {
            Some(micros) if TIMESTAMPS.contains(&micros) => Ok(micros),
            _ => Err(Error::invalid_input(format!(
                "TIMESTAMP \"{}\" is out of range for Postgres' TIMESTAMP field",
                Value::timestamp(timestamp).to_varchar()?
            ))),
        },
    }
}
