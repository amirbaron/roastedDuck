//! The binary encoding of VARIANT that Parquet and Arrow share (`parquet_variant_encoding.cpp`,
//! `parquet_variant_iterator.cpp` and `variant_binary_decoder.cpp`): a `metadata` dictionary of keys
//! and a `value`, decoded here and written by [`encode`].

pub mod encode;

use roastedduck_common::{Error, ErrorKind, Result};

use crate::variant::{VariantChild, VariantLogicalType as V};
use crate::variant_vector::VariantVectorBuilder;
use crate::{Interval, LogicalType, Vector};

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message.into())
}

fn corrupt_value() -> Error {
    io_error("Corrupted VARIANT 'value' buffer")
}

/// The `size` bytes at `offset`, or DuckDB's error if they are not all in `data`
/// (`CheckBinaryRead`).
fn read(data: &[u8], offset: usize, size: usize) -> Result<&[u8]> {
    data.get(offset..)
        .and_then(|data| data.get(..size))
        .ok_or_else(|| {
            io_error(format!(
                "Data corruption detected, read of length_in_bytes ({size}) would exceed buffer capacity"
            ))
        })
}

/// `LoadChecked`: the `N` bytes at `offset`.
fn fixed<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N]> {
    let mut bytes = [0; N];
    bytes.copy_from_slice(read(data, offset, N)?);
    Ok(bytes)
}

/// `ReadVariableLengthLittleEndian`: the number of 1 to 4 bytes at `offset`, which moves behind it.
fn read_le(width: usize, data: &[u8], offset: &mut usize) -> Result<usize> {
    let mut buffer = [0; 8];
    buffer[..width].copy_from_slice(read(data, *offset, width)?);
    *offset += width;
    Ok(u64::from_le_bytes(buffer) as usize)
}

/// The dictionary of a variant `metadata` buffer (`VariantMetadata`), read in place.
#[derive(Clone, Copy, Debug)]
pub struct VariantMetadata<'a> {
    /// The buffer up to the end of the last key.
    data: &'a [u8],
    key_count: usize,
    offset_width: usize,
    /// Where the keys begin, which their offsets count from.
    keys: usize,
}

impl<'a> VariantMetadata<'a> {
    /// Reads the metadata at the start of `metadata`, and checks all its keys.
    pub fn new(metadata: &'a [u8]) -> Result<Self> {
        let Some(&header) = metadata.first() else {
            return Err(io_error("Corrupted VARIANT 'metadata' buffer, empty or nullptr"));
        };
        let version = header & 0xF;
        if version != 1 {
            return Err(Error::not_implemented(format!(
                "Only version 1 of the Variant encoding scheme is supported, found version: {version}"
            )));
        }
        let offset_width = usize::from((header >> 6) & 0x3) + 1;
        let mut position = 1;
        let key_count = read_le(offset_width, metadata, &mut position)?;
        let keys = key_count
            .checked_add(1)
            .and_then(|count| count.checked_mul(offset_width))
            .and_then(|size| size.checked_add(position))
            .ok_or_else(|| io_error("Corrupted VARIANT 'metadata' buffer"))?;
        let mut last_offset = read_le(offset_width, metadata, &mut position)?;
        for _ in 0..key_count {
            let next_offset = read_le(offset_width, metadata, &mut position)?;
            if next_offset < last_offset {
                return Err(io_error(
                    "Corrupted VARIANT 'metadata' buffer, the next dictionary offset is smaller than the last offset",
                ));
            }
            let start = keys.checked_add(last_offset);
            let end = keys.checked_add(next_offset);
            let Some(key) = start.zip(end).and_then(|(start, end)| metadata.get(start..end)) else {
                return Err(io_error("Corrupted VARIANT 'metadata' buffer"));
            };
            if std::str::from_utf8(key).is_err() {
                return Err(io_error(
                    "Corrupted VARIANT 'metadata' buffer, a dictionary key isn't valid UTF8",
                ));
            }
            last_offset = next_offset;
        }
        Ok(Self {
            data: &metadata[..(keys + last_offset).min(metadata.len())],
            key_count,
            offset_width,
            keys,
        })
    }

    /// Entry `id` of the dictionary.
    pub fn key(&self, id: usize) -> Result<&'a [u8]> {
        if id >= self.key_count {
            return Err(corrupt_value());
        }
        let mut position = 1 + (id + 1) * self.offset_width;
        let start = read_le(self.offset_width, self.data, &mut position)?;
        let end = read_le(self.offset_width, self.data, &mut position)?;
        self.data
            .get(self.keys + start..self.keys + end)
            .ok_or_else(corrupt_value)
    }

    /// The size of the metadata in its buffer (`total_size`).
    pub fn size(&self) -> usize {
        self.data.len()
    }
}

/// `ComputeDecimalWidth`: the number of digits of `value`. The logarithm of a value with 15 or more
/// digits can round up to the next power of ten, which gives one more, like in DuckDB.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    reason = "the logarithm is between 0 and 19"
)]
fn decimal_width(value: i64) -> u8 {
    if value == 0 {
        return 1;
    }
    (value.unsigned_abs() as f64).log10().floor() as u8 + 1
}

/// `VariantBinaryDecoder::PrimitiveTypeDecode`: adds the scalar at `offset` to the last row of
/// `out`.
fn decode_primitive(
    primitive_type: u8,
    data: &[u8],
    offset: usize,
    out: &mut VariantVectorBuilder,
) -> Result<()> {
    let fixed_type = match primitive_type {
        0 => V::VariantNull,
        1 => V::BoolTrue,
        2 => V::BoolFalse,
        3 => V::Int8,
        4 => V::Int16,
        5 => V::Int32,
        6 => V::Int64,
        7 => V::Double,
        8..=10 => return decode_decimal(primitive_type, data, offset, out),
        11 => V::Date,
        12 => V::TimestampMicrosTz,
        13 => V::TimestampMicros,
        14 => V::Float,
        15 | 16 => {
            let size = u32::from_le_bytes(fixed(data, offset)?) as usize;
            let bytes = read(data, offset + 4, size)?;
            if primitive_type == 15 {
                return out.push_string(V::Blob, bytes);
            }
            if std::str::from_utf8(bytes).is_err() {
                return Err(io_error("Can't decode Variant string, it isn't valid UTF8"));
            }
            return out.push_string(V::Varchar, bytes);
        }
        17 => {
            let micros = i64::from_le_bytes(fixed(data, offset)?);
            if !(0..=Interval::MICROS_PER_DAY).contains(&micros) {
                return Err(io_error(format!(
                    "Corrupted VARIANT 'value' buffer, TIME value ({micros}) is out of range"
                )));
            }
            V::TimeMicros
        }
        // 2.0.1 keeps the nanoseconds (`TIMESTAMP_NANOS_TZ`).
        18 => V::TimestampNanosTz,
        19 => V::TimestampNanos,
        20 => {
            // `ReadParquetUUID`: big-endian bytes with the sign bit flipped.
            let uuid = u128::from_be_bytes(fixed(data, offset)?) ^ (1 << 127);
            return out.push_scalar(V::Uuid, &uuid.to_le_bytes());
        }
        other => {
            return Err(Error::not_implemented(format!(
                "Variant PrimitiveType ({other}) is not supported"
            )));
        }
    };
    // Both encodings store the other scalars the same way.
    let size = fixed_type.fixed_size().unwrap_or_default();
    out.push_scalar(fixed_type, read(data, offset, size)?)
}

fn decode_decimal(
    primitive_type: u8,
    data: &[u8],
    offset: usize,
    out: &mut VariantVectorBuilder,
) -> Result<()> {
    let [scale] = fixed(data, offset)?;
    if scale > 38 {
        return Err(io_error(format!(
            "Corrupted VARIANT 'value' buffer, decimal scale {scale} exceeds the maximum of 38"
        )));
    }
    let (unscaled, width) = match primitive_type {
        8 => {
            let n = i32::from_le_bytes(fixed(data, offset + 1)?);
            (i128::from(n), decimal_width(n.into()))
        }
        9 => {
            let n = i64::from_le_bytes(fixed(data, offset + 1)?);
            (i128::from(n), decimal_width(n))
        }
        _ => {
            let n = i128::from_le_bytes(fixed(data, offset + 1)?);
            if n.unsigned_abs() >= 10u128.pow(38) {
                return Err(io_error(
                    "Corrupted VARIANT 'value' buffer, DECIMAL16 value exceeds the maximum width of 38",
                ));
            }
            (n, 38)
        }
    };
    out.push_decimal(width.max(scale), scale, &unscaled.to_le_bytes())
}

/// Whether the value at the start of `data` is an OBJECT.
pub fn is_object(data: &[u8]) -> Result<bool> {
    Ok(read(data, 0, 1)?[0] & 3 == 2)
}

/// Whether the value at the start of `data` is a VARIANT null.
pub fn is_null(data: &[u8]) -> bool {
    data.first() == Some(&0)
}

/// A child of an OBJECT or ARRAY that is not decoded yet.
#[derive(Clone, Copy, Debug)]
struct Child<'a> {
    /// The key of a field.
    key: Option<&'a [u8]>,
    /// Where it is in the buffer.
    offset: usize,
}

/// Appends the children of the OBJECT or ARRAY with the header `header`, whose contents are at
/// `offset`, to `children`: the fields of an OBJECT in the order of their keys.
fn read_children<'a>(
    metadata: &VariantMetadata<'a>,
    data: &[u8],
    header: u8,
    offset: usize,
    children: &mut Vec<Child<'a>>,
) -> Result<()> {
    let is_object = header & 3 == 2;
    let (id_width, is_large) = if is_object {
        (usize::from((header >> 4) & 3) + 1, header & 0x40 != 0)
    } else {
        (0, header & 0x10 != 0)
    };
    let offset_width = usize::from((header >> 2) & 3) + 1;
    // The number of children takes 1 or 4 bytes. Their field ids come next, then the offsets of
    // their values and the end of the last one, then the values.
    let mut ids = offset;
    let count = read_le(if is_large { 4 } else { 1 }, data, &mut ids)?;
    let mut offsets = ids + count * id_width;
    let values = offsets + (count + 1) * offset_width;
    let first = children.len();
    let mut is_sorted = true;
    for _ in 0..count {
        let key = if is_object {
            let key = metadata.key(read_le(id_width, data, &mut ids)?)?;
            is_sorted &= children[first..].last().is_none_or(|last| last.key < Some(key));
            Some(key)
        } else {
            None
        };
        let offset = values + read_le(offset_width, data, &mut offsets)?;
        // DuckDB looks at the headers of all fields first, and at an element's when it gets there.
        // An element cannot be there if the list of offsets is cut off.
        if is_object || values > data.len() {
            read(data, offset, 1)?;
        }
        children.push(Child { key, offset });
    }
    if is_object && !is_sorted {
        let fields = &mut children[first..];
        fields.sort_by_key(|field| field.key);
        // Field ids may alias the same dictionary text. Uniqueness applies to the keys within
        // this object only.
        if let Some([field, _]) = fields.array_windows().find(|[a, b]| a.key == b.key) {
            let mut message = b"Invalid VARIANT: object contains the key \"".to_vec();
            message.extend_from_slice(field.key.unwrap_or_default());
            message.extend_from_slice(b"\" more than once");
            return Err(Error::new_bytes(ErrorKind::InvalidInput, message));
        }
    }
    Ok(())
}

/// Calls `field` with the key and the offset of each field of the OBJECT at the start of `data`,
/// in the order of the keys.
pub fn for_each_field<'a>(
    metadata: &VariantMetadata<'a>,
    data: &[u8],
    mut field: impl FnMut(&'a [u8], usize),
) -> Result<()> {
    let [header] = fixed(data, 0)?;
    let mut fields = Vec::new();
    read_children(metadata, data, header, 1, &mut fields)?;
    for child in fields {
        field(child.key.unwrap_or_default(), child.offset);
    }
    Ok(())
}

/// Decodes binary values (`VariantBinaryDecoder`), depth first but without a call per level:
/// values can be tens of thousands of levels deep.
#[derive(Debug, Default)]
pub struct ValueDecoder<'a> {
    /// The children still to decode with their entries in the row, the next one last.
    pending: Vec<(u32, Child<'a>)>,
    children: Vec<Child<'a>>,
}

impl<'a> ValueDecoder<'a> {
    /// Adds the value at `offset` of `data` to the last row of `out`, laid out like
    /// `VariantBuilder` does: the values in the order it visits them, with OBJECTs sorted by key.
    pub fn decode(
        &mut self,
        metadata: &VariantMetadata<'a>,
        data: &[u8],
        mut offset: usize,
        out: &mut VariantVectorBuilder,
    ) -> Result<()> {
        self.pending.clear();
        loop {
            let [header] = fixed(data, offset)?;
            offset += 1;
            match header & 3 {
                0 => decode_primitive(header >> 2, data, offset, out)?,
                1 => {
                    let bytes = read(data, offset, usize::from(header >> 2))?;
                    if std::str::from_utf8(bytes).is_err() {
                        return Err(io_error(
                            "Can't decode Variant short-string, string isn't valid UTF8",
                        ));
                    }
                    out.push_string(V::Varchar, bytes)?;
                }
                kind => {
                    self.children.clear();
                    read_children(metadata, data, header, offset, &mut self.children)?;
                    let type_id = if kind == 2 { V::Object } else { V::Array };
                    let first = out.push_container(type_id, self.children.len())?;
                    let entries = first..first + self.children.len() as u32;
                    self.pending
                        .extend(entries.zip(self.children.iter().copied()).rev());
                }
            }
            let Some((entry, child)) = self.pending.pop() else {
                return Ok(());
            };
            let keys_index = child.key.map(|key| out.push_key(key)).transpose()?;
            let values_index = out.value_count()?;
            out.set_child(
                entry,
                VariantChild {
                    keys_index,
                    values_index,
                },
            );
            offset = child.offset;
        }
    }
}

/// The two binary fields of an unshredded VARIANT.
pub fn storage_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("metadata".into(), LogicalType::BLOB),
        ("value".into(), LogicalType::BLOB),
    ])
}

/// `ToParquetVariant` without shredding: `count` VARIANT rows as [`storage_type`]. A NULL row is a
/// VARIANT null.
pub fn encode_vector(source: &Vector, count: usize) -> Result<Vector> {
    encode::to_parquet_variant(source, count, None, &storage_type())
}

/// `ConvertBinary`: VARIANT rows of `count` blobs that hold the metadata and then the value.
pub fn decode_vector(source: &Vector, count: usize) -> Result<Vector> {
    let mut decoder = ValueDecoder::default();
    let mut out = VariantVectorBuilder::with_capacity(count);
    for row in 0..count {
        if source.is_null(row) {
            out.push_null();
            continue;
        }
        let bytes = source.string_bytes(row);
        let metadata = VariantMetadata::new(bytes)?;
        let value = &bytes[metadata.size()..];
        if is_null(value) {
            out.push_null();
        } else {
            out.start_row();
            decoder.decode(&metadata, value, 0, &mut out)?;
        }
    }
    Ok(out.finish(&LogicalType::variant()))
}
