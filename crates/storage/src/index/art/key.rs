//! ART keys: values encoded so that byte-wise comparison matches value order (DuckDB's
//! `ARTKey` and `Radix`).
//!
//! Integers are stored big-endian with the sign bit flipped, floats are mapped to
//! order-preserving unsigned integers, and strings are escaped (bytes 0 and 1 get a `\x01`
//! prefix) and terminated by `\x00`. Compound keys concatenate their column keys; a key
//! with a NULL column is empty and never inserted.

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_types::{DataChunk, LogicalType, PhysicalType, StringT, Value, Vector, VectorKind};

/// An encoded key.
pub type ArtKey = Vec<u8>;

/// Size of an encoded row id (`sizeof(row_t)`).
pub const ROW_ID_SIZE: usize = 8;

/// Whether `ty` can be indexed by an ART.
pub fn is_supported_key_type(ty: &LogicalType) -> bool {
    matches!(
        ty.physical_type(),
        PhysicalType::Bool
            | PhysicalType::Int8
            | PhysicalType::Int16
            | PhysicalType::Int32
            | PhysicalType::Int64
            | PhysicalType::Int128
            | PhysicalType::UInt8
            | PhysicalType::UInt16
            | PhysicalType::UInt32
            | PhysicalType::UInt64
            | PhysicalType::UInt128
            | PhysicalType::Float
            | PhysicalType::Double
            | PhysicalType::Varchar
    )
}

/// The error for an unsupported key type (`InvalidTypeException`).
pub fn invalid_key_type(ty: &LogicalType) -> Error {
    Error::new(
        ErrorKind::InvalidType,
        format!("Invalid Type [{ty}]: Invalid type for index key."),
    )
}

/// Encodes a row id (`ARTKey::CreateARTKey<row_t>`).
pub fn row_id_key(row_id: i64) -> [u8; ROW_ID_SIZE] {
    let mut bytes = row_id.to_be_bytes();
    bytes[0] ^= 0x80;
    bytes
}

/// Decodes a key made by [`row_id_key`] (`ARTKey::GetRowId`).
pub fn decode_row_id(key: &[u8]) -> i64 {
    let mut bytes = [0u8; ROW_ID_SIZE];
    bytes.copy_from_slice(&key[..ROW_ID_SIZE]);
    bytes[0] ^= 0x80;
    i64::from_be_bytes(bytes)
}

/// `Radix::EncodeFloat`.
pub fn encode_float(x: f32) -> u32 {
    if x == 0.0 {
        return 1 << 31;
    }
    if x.is_nan() {
        return u32::MAX;
    }
    if x > f32::MAX {
        return u32::MAX - 1;
    }
    if x < -f32::MAX {
        return 0;
    }
    let bits = x.to_bits();
    if bits & (1 << 31) == 0 {
        bits | (1 << 31)
    } else {
        !bits
    }
}

/// `Radix::EncodeDouble`.
pub fn encode_double(x: f64) -> u64 {
    if x == 0.0 {
        return 1 << 63;
    }
    if x.is_nan() {
        return u64::MAX;
    }
    if x > f64::MAX {
        return u64::MAX - 1;
    }
    if x < -f64::MAX {
        return 0;
    }
    let bits = x.to_bits();
    if bits < (1 << 63) { bits + (1 << 63) } else { !bits }
}

fn push_string(out: &mut Vec<u8>, bytes: &[u8]) {
    for &byte in bytes {
        if byte <= 1 {
            out.push(1);
        }
        out.push(byte);
    }
    out.push(0);
}

fn push_i128(out: &mut Vec<u8>, value: i128) {
    // upper as a signed 64-bit integer, lower as an unsigned one
    let mut upper = ((value >> 64) as i64).to_be_bytes();
    upper[0] ^= 0x80;
    out.extend_from_slice(&upper);
    out.extend_from_slice(&(value as u64).to_be_bytes());
}

/// Appends the encoding of `value` (non-NULL) to `out` (`ARTKey::CreateKey`).
pub fn encode_value(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    let ty = value.logical_type();
    let missing = || Error::internal("Invalid type for the ART key.");
    match ty.physical_type() {
        PhysicalType::Bool => out.push(u8::from(value.as_bool().ok_or_else(missing)?)),
        PhysicalType::Int8 => out.push((value.as_i8().ok_or_else(missing)? as u8) ^ 0x80),
        PhysicalType::Int16 => {
            let mut b = value.as_i16().ok_or_else(missing)?.to_be_bytes();
            b[0] ^= 0x80;
            out.extend_from_slice(&b);
        }
        PhysicalType::Int32 => {
            let mut b = value.as_i32().ok_or_else(missing)?.to_be_bytes();
            b[0] ^= 0x80;
            out.extend_from_slice(&b);
        }
        PhysicalType::Int64 => out.extend_from_slice(&row_id_key(value.as_i64().ok_or_else(missing)?)),
        PhysicalType::Int128 => push_i128(out, value.as_i128().ok_or_else(missing)?),
        PhysicalType::UInt8 => out.push(value.as_u8().ok_or_else(missing)?),
        PhysicalType::UInt16 => out.extend_from_slice(&value.as_u16().ok_or_else(missing)?.to_be_bytes()),
        PhysicalType::UInt32 => out.extend_from_slice(&value.as_u32().ok_or_else(missing)?.to_be_bytes()),
        PhysicalType::UInt64 => out.extend_from_slice(&value.as_u64().ok_or_else(missing)?.to_be_bytes()),
        PhysicalType::UInt128 => out.extend_from_slice(&value.as_u128().ok_or_else(missing)?.to_be_bytes()),
        PhysicalType::Float => {
            out.extend_from_slice(&encode_float(value.as_f32().ok_or_else(missing)?).to_be_bytes());
        }
        PhysicalType::Double => {
            out.extend_from_slice(&encode_double(value.as_f64().ok_or_else(missing)?).to_be_bytes());
        }
        PhysicalType::Varchar => push_string(out, value.as_bytes().ok_or_else(missing)?),
        _ => return Err(missing()),
    }
    Ok(())
}

/// The key of a single non-NULL value.
pub fn create_key(value: &Value) -> Result<ArtKey> {
    let mut key = Vec::new();
    encode_value(value, &mut key)?;
    Ok(key)
}

/// The keys of the rows of a chunk, one after the other. A row with a NULL has no key.
#[derive(Clone, Debug)]
pub struct ArtKeys {
    bytes: Vec<u8>,
    /// Where the key of each row begins, and the end of the last one. A key has at least one
    /// byte, so no key is one of length zero (`ARTKey::Empty`).
    offsets: Vec<usize>,
}

impl ArtKeys {
    /// The number of rows.
    pub fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The key of `row`, unless one of its columns is NULL.
    #[inline]
    pub fn get(&self, row: usize) -> Option<&[u8]> {
        let key = &self.bytes[self.offsets[row]..self.offsets[row + 1]];
        (!key.is_empty()).then_some(key)
    }

    pub fn iter(&self) -> impl Iterator<Item = Option<&[u8]>> {
        (0..self.len()).map(|row| self.get(row))
    }
}

#[cfg(test)]
impl From<&[Option<ArtKey>]> for ArtKeys {
    fn from(keys: &[Option<ArtKey>]) -> Self {
        let mut result = Self {
            bytes: Vec::new(),
            offsets: vec![0],
        };
        for key in keys {
            result.bytes.extend_from_slice(key.as_deref().unwrap_or_default());
            result.offsets.push(result.bytes.len());
        }
        result
    }
}

/// Calls `$visit` with the native type of a fixed-size key column and the function that
/// encodes one of its values.
macro_rules! with_fixed_encoding {
    ($physical_type:expr, $visit:ident, $otherwise:expr) => {
        match $physical_type {
            PhysicalType::Bool => $visit!(bool, |v: bool| [u8::from(v)]),
            PhysicalType::Int8 => $visit!(i8, |v: i8| [(v as u8) ^ 0x80]),
            PhysicalType::Int16 => $visit!(i16, |v: i16| ((v as u16) ^ (1 << 15)).to_be_bytes()),
            PhysicalType::Int32 => $visit!(i32, |v: i32| ((v as u32) ^ (1 << 31)).to_be_bytes()),
            PhysicalType::Int64 => $visit!(i64, row_id_key),
            PhysicalType::Int128 => $visit!(i128, |v: i128| ((v as u128) ^ (1 << 127)).to_be_bytes()),
            PhysicalType::UInt8 => $visit!(u8, |v: u8| [v]),
            PhysicalType::UInt16 => $visit!(u16, u16::to_be_bytes),
            PhysicalType::UInt32 => $visit!(u32, u32::to_be_bytes),
            PhysicalType::UInt64 => $visit!(u64, u64::to_be_bytes),
            PhysicalType::UInt128 => $visit!(u128, u128::to_be_bytes),
            PhysicalType::Float => $visit!(f32, |v: f32| encode_float(v).to_be_bytes()),
            PhysicalType::Double => $visit!(f64, |v: f64| encode_double(v).to_be_bytes()),
            _ => $otherwise,
        }
    };
}

/// The size of the keys of a column of type `ty`, if they all have the same.
pub(super) fn fixed_key_size(ty: &LogicalType) -> Option<usize> {
    let physical_type = ty.physical_type();
    (physical_type != PhysicalType::Varchar && is_supported_key_type(ty)).then(|| physical_type.size())
}

/// Adds the size of each row's key part to `sizes`; a row with a NULL gets no key.
fn add_sizes(vector: &Vector, sizes: &mut [Option<usize>]) -> Result<()> {
    macro_rules! fixed {
        ($ty:ty, $encode:expr) => {{
            let data = vector.unified::<$ty>();
            for (row, size) in sizes.iter_mut().enumerate() {
                *size = match (*size, data.get(row)) {
                    (Some(size), Some(_)) => Some(size + size_of::<$ty>()),
                    _ => None,
                };
            }
        }};
    }
    with_fixed_encoding!(vector.logical_type().physical_type(), fixed, {
        if vector.logical_type().physical_type() != PhysicalType::Varchar {
            return Err(Error::internal("Invalid type for index"));
        }
        let data = vector.unified::<StringT>();
        for (row, size) in sizes.iter_mut().enumerate() {
            *size = match (*size, data.get(row)) {
                (Some(size), Some(value)) => {
                    let bytes = vector.string_value(&value);
                    let escaped = bytes.iter().filter(|&&byte| byte <= 1).count();
                    Some(size + bytes.len() + escaped + 1)
                }
                _ => None,
            };
        }
    });
    Ok(())
}

/// Writes each row's key part at its position in `bytes` and moves the position behind it.
/// Rows whose key is empty are skipped.
fn write_parts(vector: &Vector, bytes: &mut [u8], positions: &mut [usize], ends: &[usize]) -> Result<()> {
    let corrupt = || Error::internal("the size of an index key changed");
    macro_rules! fixed {
        ($ty:ty, $encode:expr) => {{
            let data = vector.unified::<$ty>();
            for (row, (position, &end)) in positions.iter_mut().zip(ends).enumerate() {
                if *position == end {
                    continue;
                }
                let encoded = $encode(data.get(row).ok_or_else(corrupt)?);
                let next = *position + encoded.len();
                bytes[*position..next].copy_from_slice(&encoded);
                *position = next;
            }
        }};
    }
    with_fixed_encoding!(vector.logical_type().physical_type(), fixed, {
        let data = vector.unified::<StringT>();
        for (row, (position, &end)) in positions.iter_mut().zip(ends).enumerate() {
            if *position == end {
                continue;
            }
            let value = data.get(row).ok_or_else(corrupt)?;
            let mut out = bytes[*position..end].iter_mut();
            let mut push = |byte| out.next().map(|slot| *slot = byte).ok_or_else(corrupt);
            for &byte in vector.string_value(&value) {
                if byte <= 1 {
                    push(1)?;
                }
                push(byte)?;
            }
            push(0)?;
            *position = end - out.len();
        }
    });
    Ok(())
}

/// The keys of the rows of `chunk`, one column per key part (`ART::GenerateKeys`); rows
/// with a NULL in any column have none.
pub fn generate_keys(chunk: &DataChunk) -> Result<ArtKeys> {
    let count = chunk.len();
    let flattened: Vec<Vector>;
    let columns = if chunk
        .columns()
        .iter()
        .any(|column| column.kind() == VectorKind::Sequence)
    {
        flattened = chunk
            .columns()
            .iter()
            .map(|column| column.flattened(count))
            .collect();
        &flattened
    } else {
        chunk.columns()
    };
    let mut sizes = vec![Some(0); count];
    for column in columns {
        add_sizes(column, &mut sizes)?;
    }
    let mut offsets = Vec::with_capacity(count + 1);
    let mut end = 0;
    offsets.push(end);
    for size in sizes {
        end += size.unwrap_or(0);
        offsets.push(end);
    }
    let mut bytes = vec![0; end];
    let mut positions = offsets[..count].to_vec();
    for column in columns {
        write_parts(column, &mut bytes, &mut positions, &offsets[1..])?;
    }
    Ok(ArtKeys { bytes, offsets })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_keys_sort_like_values() {
        let values = [i64::MIN, -5, -1, 0, 1, 42, i64::MAX];
        let keys: Vec<_> = values.iter().map(|&v| row_id_key(v)).collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        for &v in &values {
            assert_eq!(decode_row_id(&row_id_key(v)), v);
        }
    }

    #[test]
    fn float_keys_sort_like_values() {
        let values = [
            f64::NEG_INFINITY,
            -1e300,
            -1.5,
            0.0,
            1e-300,
            2.5,
            f64::INFINITY,
            f64::NAN,
        ];
        let keys: Vec<_> = values.iter().map(|&v| encode_double(v)).collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(encode_double(-0.0), encode_double(0.0));
    }

    #[test]
    fn strings_are_escaped_and_terminated() {
        let mut out = Vec::new();
        push_string(&mut out, b"a\x00b\x01");
        assert_eq!(out, b"a\x01\x00b\x01\x01\x00");
        let mut a = Vec::new();
        push_string(&mut a, b"ab");
        let mut b = Vec::new();
        push_string(&mut b, b"abc");
        assert!(a < b);
    }

    #[test]
    fn hugeint_keys_sort_like_values() {
        let values = [i128::MIN, -1, 0, 1, i128::MAX];
        let keys: Vec<_> = values
            .iter()
            .map(|&v| {
                let mut out = Vec::new();
                push_i128(&mut out, v);
                out
            })
            .collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
    }
}
