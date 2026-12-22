//! VARIANT columns: the Parquet variant binary encoding (`variant_binary_decoder.cpp`)
//! and shredded variants (`variant_shredded_conversion.cpp`), decoded into
//! [`VariantValue`]s.

pub mod read;
pub mod write;

pub use roastedduck_types::variant_value::{VariantValue, to_variant};

use roastedduck_function::{NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{LogicalType, Vector};

use std::collections::BTreeMap;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::Value;
use roastedduck_types::variant::VariantData;

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message.into())
}

fn corrupt_value() -> Error {
    io_error("Corrupted VARIANT 'value' buffer")
}

/// `ReadVariableLengthLittleEndian`.
fn read_le(length_in_bytes: usize, data: &[u8], offset: &mut usize) -> Result<usize> {
    if length_in_bytes > 8 {
        return Err(Error::not_implemented(format!(
            "Can't read little-endian value of {length_in_bytes} bytes"
        )));
    }
    let end = offset
        .checked_add(length_in_bytes)
        .filter(|&end| end <= data.len());
    let Some(end) = end else {
        return Err(io_error(format!(
            "Data corruption detected, read of length_in_bytes ({length_in_bytes}) would exceed buffer capacity"
        )));
    };
    let mut buffer = [0u8; 8];
    buffer[..length_in_bytes].copy_from_slice(&data[*offset..end]);
    *offset = end;
    Ok(u64::from_le_bytes(buffer) as usize)
}

/// The dictionary of a variant `metadata` buffer (`VariantMetadata`).
#[derive(Debug)]
pub struct VariantMetadata {
    pub strings: Vec<roastedduck_common::ByteString>,
    /// The length of the metadata in its buffer (`total_size`).
    pub total_size: usize,
}

impl VariantMetadata {
    /// Parses a `metadata` buffer.
    pub fn new(metadata: &[u8]) -> Result<Self> {
        let Some(&header) = metadata.first() else {
            return Err(io_error("Corrupted VARIANT 'metadata' buffer, empty or nullptr"));
        };
        let version = header & 0xF;
        if version != 1 {
            return Err(Error::not_implemented(format!(
                "Only version 1 of the Variant encoding scheme is supported, found version: {version}"
            )));
        }
        let offset_size = usize::from((header >> 6) & 0x3) + 1;
        let mut position = 1;
        let dictionary_size = read_le(offset_size, metadata, &mut position)?;
        let data_start = dictionary_size
            .checked_add(1)
            .and_then(|count| count.checked_mul(offset_size))
            .and_then(|size| size.checked_add(position))
            .ok_or_else(|| io_error("Corrupted VARIANT 'metadata' buffer"))?;
        let mut last_offset = read_le(offset_size, metadata, &mut position)?;
        let mut strings = Vec::with_capacity(dictionary_size.min(metadata.len()));
        for _ in 0..dictionary_size {
            let next_offset = read_le(offset_size, metadata, &mut position)?;
            if next_offset < last_offset {
                return Err(io_error(
                    "Corrupted VARIANT 'metadata' buffer, the next dictionary offset is smaller than the last offset",
                ));
            }
            let start = data_start.checked_add(last_offset);
            let end = data_start.checked_add(next_offset);
            let Some(bytes) = start.zip(end).and_then(|(start, end)| metadata.get(start..end)) else {
                return Err(io_error("Corrupted VARIANT 'metadata' buffer"));
            };
            if std::str::from_utf8(bytes).is_err() {
                return Err(io_error(
                    "Corrupted VARIANT 'metadata' buffer, a dictionary key isn't valid UTF8",
                ));
            }
            strings.push(bytes.into());
            last_offset = next_offset;
        }
        Ok(Self {
            strings,
            total_size: position + last_offset,
        })
    }
}

/// The value of `bytes[offset..offset + N]` as an array.
fn fixed<const N: usize>(data: &[u8], offset: usize) -> Result<[u8; N]> {
    offset
        .checked_add(N)
        .and_then(|end| data.get(offset..end))
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(corrupt_value)
}

/// The number of decimal digits of `value` (`floor(log10(|value|)) + 1`), 1 for 0.
fn decimal_digits(value: i64) -> u8 {
    let mut magnitude = value.unsigned_abs();
    let mut digits = 0;
    while magnitude > 0 {
        magnitude /= 10;
        digits += 1;
    }
    digits.max(1)
}

fn checked_string(bytes: &[u8]) -> Result<Value> {
    if std::str::from_utf8(bytes).is_err() {
        return Err(io_error(
            "Can't decode Variant short-string, string isn't valid UTF8",
        ));
    }
    Ok(Value::bytes(roastedduck_types::LogicalType::VARCHAR, bytes))
}

/// `VariantBinaryDecoder::PrimitiveTypeDecode`.
fn decode_primitive(primitive_type: u8, data: &[u8], offset: usize) -> Result<VariantValue> {
    use roastedduck_types::{Date, Time, Timestamp, Uuid};
    let value = match primitive_type {
        0 => return Ok(VariantValue::null()),
        1 => Value::boolean(true),
        2 => Value::boolean(false),
        3 => Value::tinyint(i8::from_le_bytes(fixed(data, offset)?)),
        4 => Value::smallint(i16::from_le_bytes(fixed(data, offset)?)),
        5 => Value::integer(i32::from_le_bytes(fixed(data, offset)?)),
        6 => Value::bigint(i64::from_le_bytes(fixed(data, offset)?)),
        7 => Value::double(f64::from_le_bytes(fixed(data, offset)?)),
        8..=10 => {
            let scale = *data.get(offset).ok_or_else(corrupt_value)?;
            if scale > 38 {
                return Err(io_error(format!(
                    "Corrupted VARIANT 'value' buffer, decimal scale {scale} exceeds the maximum of 38"
                )));
            }
            let (unscaled, width) = match primitive_type {
                8 => {
                    let n = i32::from_le_bytes(fixed(data, offset + 1)?);
                    (i128::from(n), decimal_digits(i64::from(n)))
                }
                9 => {
                    let n = i64::from_le_bytes(fixed(data, offset + 1)?);
                    (i128::from(n), decimal_digits(n))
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
            Value::decimal(unscaled, width.max(scale), scale)
        }
        11 => Value::date(Date(i32::from_le_bytes(fixed(data, offset)?))),
        12 => Value::timestamp_tz(Timestamp(i64::from_le_bytes(fixed(data, offset)?))),
        13 => Value::timestamp(Timestamp(i64::from_le_bytes(fixed(data, offset)?))),
        14 => Value::float(f32::from_le_bytes(fixed(data, offset)?)),
        15 | 16 => {
            let size = u32::from_le_bytes(fixed(data, offset)?) as usize;
            let start = offset + 4;
            let bytes = start
                .checked_add(size)
                .and_then(|end| data.get(start..end))
                .ok_or_else(corrupt_value)?;
            if primitive_type == 15 {
                Value::blob(bytes)
            } else {
                checked_string(bytes)?
            }
        }
        17 => {
            let micros = i64::from_le_bytes(fixed(data, offset)?);
            if !(0..=roastedduck_types::Interval::MICROS_PER_DAY).contains(&micros) {
                return Err(io_error(format!(
                    "Corrupted VARIANT 'value' buffer, TIME value ({micros}) is out of range"
                )));
            }
            Value::time(Time(micros))
        }
        // 2.0.1 keeps the nanoseconds (`TIMESTAMP_NANOS_TZ`).
        18 => Value::timestamp_tz_ns(i64::from_le_bytes(fixed(data, offset)?)),
        19 => Value::timestamp_ns(i64::from_le_bytes(fixed(data, offset)?)),
        20 => {
            let bytes: [u8; 16] = fixed(data, offset)?;
            // `ReadParquetUUID`: big-endian bytes with the sign bit flipped.
            Value::uuid(Uuid((u128::from_be_bytes(bytes) ^ (1u128 << 127)) as i128))
        }
        other => {
            return Err(Error::not_implemented(format!(
                "Variant PrimitiveType ({other}) is not supported"
            )));
        }
    };
    Ok(VariantValue::Primitive(value))
}

/// One unfinished Parquet container. Offsets are relative to the start of
/// the payload, after the optional object field ids and the offset table.
struct DecodeFrame {
    value: VariantValue,
    remaining: usize,
    id_width: usize,
    ids: usize,
    offset_width: usize,
    offsets: usize,
    payload: usize,
    next: usize,
}

impl DecodeFrame {
    fn new(data: &[u8], offset: usize, header: u8) -> Result<Self> {
        let object = header & 3 == 2;
        let id_width = if object {
            usize::from((header >> 4) & 3) + 1
        } else {
            0
        };
        let offset_width = usize::from((header >> 2) & 3) + 1;
        let large = header & (if object { 0x40 } else { 0x10 }) != 0;
        let (count, ids) = element_count(data, offset, large)?;
        let mut offsets = count
            .checked_mul(id_width)
            .and_then(|size| ids.checked_add(size))
            .ok_or_else(corrupt_value)?;
        let payload = count
            .checked_add(1)
            .and_then(|n| n.checked_mul(offset_width))
            .and_then(|size| offsets.checked_add(size))
            .ok_or_else(corrupt_value)?;
        let next = read_le(offset_width, data, &mut offsets)?;
        let value = if object {
            VariantValue::Object(BTreeMap::new())
        } else {
            VariantValue::Array(Vec::with_capacity(count.min(data.len())))
        };
        Ok(Self {
            value,
            remaining: count,
            id_width,
            ids,
            offset_width,
            offsets,
            payload,
            next,
        })
    }

    fn next_child(&mut self, data: &[u8]) -> Result<Option<usize>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        self.remaining -= 1;
        let offset = self.payload.checked_add(self.next).ok_or_else(corrupt_value)?;
        self.next = read_le(self.offset_width, data, &mut self.offsets)?;
        Ok(Some(offset))
    }

    fn append(&mut self, metadata: &VariantMetadata, data: &[u8], child: VariantValue) -> Result<()> {
        match &mut self.value {
            VariantValue::Object(fields) => {
                let id = read_le(self.id_width, data, &mut self.ids)?;
                let key = metadata.strings.get(id).ok_or_else(corrupt_value)?;
                // Field IDs may alias the same dictionary text. Uniqueness
                // applies to decoded keys within this object only.
                if fields.insert(key.clone(), child).is_some() {
                    return Err(Error::new_bytes(
                        ErrorKind::InvalidInput,
                        roastedduck_common::byte_format!(
                            "Invalid VARIANT: object contains the key \"{key}\" more than once"
                        )
                        .into_bytes(),
                    ));
                }
            }
            VariantValue::Array(items) => items.push(child),
            _ => return Err(corrupt_value()),
        }
        Ok(())
    }
}

/// `VariantBinaryDecoder::Decode`: decode depth first without using a call
/// frame for each nested value. Close parents as their last children finish.
pub fn decode(metadata: &VariantMetadata, data: &[u8], mut offset: usize) -> Result<VariantValue> {
    let mut stack = Vec::new();
    'visit: loop {
        let header = *data.get(offset).ok_or_else(corrupt_value)?;
        offset += 1;
        let mut value = match header & 3 {
            0 => decode_primitive(header >> 2, data, offset)?,
            1 => {
                let size = usize::from(header >> 2);
                let bytes = data.get(offset..offset + size).ok_or_else(corrupt_value)?;
                VariantValue::Primitive(checked_string(bytes)?)
            }
            _ => {
                let mut frame = DecodeFrame::new(data, offset, header)?;
                if let Some(child) = frame.next_child(data)? {
                    stack.push(frame);
                    offset = child;
                    continue;
                }
                frame.value
            }
        };
        while let Some(mut frame) = stack.pop() {
            frame.append(metadata, data, value)?;
            if let Some(child) = frame.next_child(data)? {
                stack.push(frame);
                offset = child;
                continue 'visit;
            }
            value = frame.value;
        }
        return Ok(value);
    }
}

/// The element count of an OBJECT or ARRAY: 1 or 4 bytes.
fn element_count(data: &[u8], offset: usize, is_large: bool) -> Result<(usize, usize)> {
    if is_large {
        Ok((u32::from_le_bytes(fixed(data, offset)?) as usize, offset + 4))
    } else {
        let count = *data.get(offset).ok_or_else(corrupt_value)?;
        Ok((usize::from(count), offset + 1))
    }
}

/// `GetParquetVariantType`: the Parquet layout of an unshredded VARIANT.
pub fn parquet_variant_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("metadata".into(), LogicalType::BLOB),
        ("value".into(), LogicalType::BLOB),
    ])
    .with_alias("PARQUET_VARIANT")
}

/// `variant_to_parquet_variant(VARIANT)` and `variant_bytes_to_variant(BLOB)`.
pub fn functions() -> Vec<ScalarFunctionSet> {
    let mut to_parquet = ScalarFunctionSet::new("variant_to_parquet_variant");
    let mut function = ScalarFunction::new(
        "variant_to_parquet_variant",
        vec![LogicalType::variant()],
        LogicalType::ANY,
        |args, _, result| {
            let input = args.column(0);
            let count = args.len();
            let rows = (0..count)
                .map(|row| VariantData::from_vector(input, row))
                .collect::<Result<Vec<_>>>()?;
            let ty = parquet_variant_type();
            let values = write::to_parquet_variant(&rows, None, &ty)?;
            let mut output = Vector::flat(ty, count.max(1));
            for (row, value) in values.iter().enumerate() {
                output.set_value(row, value)?;
            }
            *result = output;
            Ok(())
        },
    );
    function = function.with_bind(|function, _| {
        function.return_type = parquet_variant_type();
        Ok(None)
    });
    function.null_handling = NullHandling::Special;
    to_parquet.add(function.fallible());

    let mut from_bytes = ScalarFunctionSet::new("variant_bytes_to_variant");
    let mut function = ScalarFunction::new(
        "variant_bytes_to_variant",
        vec![LogicalType::BLOB],
        LogicalType::variant(),
        |args, _, result| {
            // `ConvertBinaryToVariant`: the value follows the metadata in each blob.
            let input = args.column(0);
            let count = args.len();
            let mut values = Vec::with_capacity(count);
            for row in 0..count {
                if input.is_null(row) {
                    values.push(VariantValue::Missing);
                    continue;
                }
                let bytes = input.string_bytes(row);
                let metadata = VariantMetadata::new(bytes)?;
                values.push(decode(&metadata, bytes, metadata.total_size)?);
            }
            let mut output = Vector::flat(LogicalType::variant(), count.max(1));
            for (row, variant) in to_variant(&values)?.into_iter().enumerate() {
                let value = variant.unwrap_or_else(|| Value::null(LogicalType::variant()));
                output.set_value(row, &value)?;
            }
            *result = output;
            Ok(())
        },
    );
    function.null_handling = NullHandling::Special;
    from_bytes.add(function);
    vec![to_parquet.fallible(), from_bytes.fallible()]
}
