//! The part of a normalized key a fixed-width value takes up (DuckDB's `Radix::EncodeData` and
//! `DecodeData`), for one value and for a whole column at a time.

use roastedduck_types::PhysicalType;

use super::encode::OrderModifiers;
use crate::format::VectorFormat;

/// A value of `N` bytes, stored natively in vectors and in byte order in keys.
trait FixedValue<const N: usize> {
    fn encode(native: [u8; N]) -> [u8; N];
    fn decode(encoded: [u8; N]) -> [u8; N];
}

/// Implements [`FixedValue`] for a type of one number: big-endian after a conversion to a number that
/// has the order of the values.
macro_rules! fixed_value {
    ($name:ident, $native:ty, $ordered:ty, $encode:expr, $decode:expr) => {
        struct $name;

        impl FixedValue<{ size_of::<$native>() }> for $name {
            #[inline]
            fn encode(native: [u8; size_of::<$native>()]) -> [u8; size_of::<$native>()] {
                let encode: fn($native) -> $ordered = $encode;
                encode(<$native>::from_ne_bytes(native)).to_be_bytes()
            }

            #[inline]
            fn decode(encoded: [u8; size_of::<$native>()]) -> [u8; size_of::<$native>()] {
                let decode: fn($ordered) -> $native = $decode;
                decode(<$ordered>::from_be_bytes(encoded)).to_ne_bytes()
            }
        }
    };
}

fixed_value!(Int8, i8, i8, |v| v ^ i8::MIN, |v| v ^ i8::MIN);
fixed_value!(Int16, i16, i16, |v| v ^ i16::MIN, |v| v ^ i16::MIN);
fixed_value!(Int32, i32, i32, |v| v ^ i32::MIN, |v| v ^ i32::MIN);
fixed_value!(Int64, i64, i64, |v| v ^ i64::MIN, |v| v ^ i64::MIN);
fixed_value!(Int128, i128, i128, |v| v ^ i128::MIN, |v| v ^ i128::MIN);
fixed_value!(UInt16, u16, u16, |v| v, |v| v);
fixed_value!(UInt32, u32, u32, |v| v, |v| v);
fixed_value!(UInt64, u64, u64, |v| v, |v| v);
fixed_value!(UInt128, u128, u128, |v| v, |v| v);
fixed_value!(Float, f32, u32, encode_f32, decode_f32);
fixed_value!(Double, f64, u64, encode_f64, decode_f64);

struct Bool;

impl FixedValue<1> for Bool {
    #[inline]
    fn encode(native: [u8; 1]) -> [u8; 1] {
        [u8::from(native[0] != 0)]
    }

    #[inline]
    fn decode(encoded: [u8; 1]) -> [u8; 1] {
        encoded
    }
}

struct UInt8;

impl FixedValue<1> for UInt8 {
    #[inline]
    fn encode(native: [u8; 1]) -> [u8; 1] {
        native
    }

    #[inline]
    fn decode(encoded: [u8; 1]) -> [u8; 1] {
        encoded
    }
}

/// `(months, days, micros)`, each as a signed number.
struct Interval;

impl Interval {
    /// The conversion of the parts between native and big-endian order, which is its own inverse.
    #[inline]
    fn swap(bytes: [u8; 16], from: fn(i32) -> i32, from_long: fn(i64) -> i64) -> [u8; 16] {
        let [m0, m1, m2, m3, d0, d1, d2, d3, micros @ ..] = bytes;
        let mut result = [0; 16];
        result[..4].copy_from_slice(&from(i32::from_ne_bytes([m0, m1, m2, m3])).to_ne_bytes());
        result[4..8].copy_from_slice(&from(i32::from_ne_bytes([d0, d1, d2, d3])).to_ne_bytes());
        result[8..].copy_from_slice(&from_long(i64::from_ne_bytes(micros)).to_ne_bytes());
        result
    }
}

impl FixedValue<16> for Interval {
    #[inline]
    fn encode(native: [u8; 16]) -> [u8; 16] {
        Self::swap(native, |v| (v ^ i32::MIN).to_be(), |v| (v ^ i64::MIN).to_be())
    }

    #[inline]
    fn decode(encoded: [u8; 16]) -> [u8; 16] {
        Self::swap(
            encoded,
            |v| i32::from_be(v) ^ i32::MIN,
            |v| i64::from_be(v) ^ i64::MIN,
        )
    }
}

/// Calls `$body` with `$T` bound to the [`FixedValue`] of a physical type; other types do nothing.
macro_rules! dispatch_fixed {
    ($physical:expr, $T:ident => $body:expr) => {
        dispatch_fixed!(@arms $physical, $T, $body, Bool Int8 UInt8 Int16 UInt16 Int32 UInt32 Int64 UInt64
            Int128 UInt128 Float Double Interval)
    };
    (@arms $physical:expr, $T:ident, $body:expr, $($name:ident)*) => {
        match $physical {
            $(PhysicalType::$name => {
                type $T = $name;
                $body
            })*
            _ => {}
        }
    };
}

/// `Radix::EncodeFloat`.
fn encode_f32(value: f32) -> u32 {
    if value == 0.0 {
        return 1 << 31;
    }
    if value.is_nan() {
        return u32::MAX;
    }
    if value > f32::MAX {
        return u32::MAX - 1;
    }
    if value < -f32::MAX {
        return 0;
    }
    let bits = value.to_bits();
    if bits & (1 << 31) == 0 {
        bits | (1 << 31)
    } else {
        !bits
    }
}

fn decode_f32(input: u32) -> f32 {
    match input {
        u32::MAX => f32::NAN,
        x if x == u32::MAX - 1 => f32::INFINITY,
        0 => f32::NEG_INFINITY,
        x if x & (1 << 31) != 0 => f32::from_bits(x ^ (1 << 31)),
        x => f32::from_bits(!x),
    }
}

/// `Radix::EncodeDouble`.
fn encode_f64(value: f64) -> u64 {
    if value == 0.0 {
        return 1 << 63;
    }
    if value.is_nan() {
        return u64::MAX;
    }
    if value > f64::MAX {
        return u64::MAX - 1;
    }
    if value < -f64::MAX {
        return 0;
    }
    let bits = value.to_bits();
    if bits < (1 << 63) { bits + (1 << 63) } else { !bits }
}

fn decode_f64(input: u64) -> f64 {
    match input {
        u64::MAX => f64::NAN,
        x if x == u64::MAX - 1 => f64::INFINITY,
        0 => f64::NEG_INFINITY,
        x if x & (1 << 63) != 0 => f64::from_bits(x ^ (1 << 63)),
        x => f64::from_bits(!x),
    }
}

#[inline]
fn flipped<const N: usize>(bytes: [u8; N], flip: bool) -> [u8; N] {
    if flip { bytes.map(|byte| !byte) } else { bytes }
}

/// Appends the encoding of the value stored in `native` to `out`.
pub(super) fn encode_value(physical: PhysicalType, native: &[u8], flip: bool, out: &mut Vec<u8>) {
    fn encode<const N: usize, T: FixedValue<N>>(native: &[u8], flip: bool, out: &mut Vec<u8>) {
        if let Some((&native, _)) = native.split_first_chunk::<N>() {
            out.extend_from_slice(&flipped(T::encode(native), flip));
        }
    }
    dispatch_fixed!(physical, T => encode::<_, T>(native, flip, out));
}

/// Writes the value encoded in `encoded` to `out`, which has the value's width.
pub(super) fn decode_value(physical: PhysicalType, encoded: &[u8], flip: bool, out: &mut [u8]) {
    fn decode<const N: usize, T: FixedValue<N>>(encoded: &[u8], flip: bool, out: &mut [u8]) {
        if let (Some((&encoded, _)), Some((out, _))) =
            (encoded.split_first_chunk::<N>(), out.split_first_chunk_mut::<N>())
        {
            *out = T::decode(flipped(encoded, flip));
        }
    }
    dispatch_fixed!(physical, T => decode::<_, T>(encoded, flip, out));
}

/// Writes the first rows of a fixed-width column into the keys in `data`. `ends` has the end of each
/// row's key so far, and moves on by what was written: a NULL has no bytes after its validity.
pub(super) fn encode_column(
    format: &VectorFormat<'_>,
    modifiers: OrderModifiers,
    ends: &mut [usize],
    data: &mut [u8],
) {
    fn encode<const N: usize, T: FixedValue<N>>(
        format: &VectorFormat<'_>,
        modifiers: OrderModifiers,
        ends: &mut [usize],
        data: &mut [u8],
    ) {
        let (null_byte, valid_byte) = modifiers.validity_bytes();
        let flip = modifiers.flip();
        for (row, end) in ends.iter_mut().enumerate() {
            let slot = format.slot(row);
            let Some((validity, rest)) = data[*end..].split_first_mut() else {
                return;
            };
            *end += 1;
            if !format.slot_is_valid(slot) {
                *validity = null_byte;
                continue;
            }
            *validity = valid_byte;
            if let (Some((&native, _)), Some((out, _))) = (
                format.slot_bytes(slot, N).split_first_chunk::<N>(),
                rest.split_first_chunk_mut::<N>(),
            ) {
                *out = flipped(T::encode(native), flip);
                *end += N;
            }
        }
    }
    let physical = format.vector.logical_type().physical_type();
    dispatch_fixed!(physical, T => encode::<_, T>(format, modifiers, ends, data));
}

/// The keys a column is decoded from: `stride` bytes for each row, zero after the key's end.
pub(super) struct KeyBytes<'a> {
    pub(super) data: &'a [u8],
    pub(super) stride: usize,
    /// How much of each row's key was read.
    pub(super) positions: &'a mut [usize],
}

impl KeyBytes<'_> {
    /// Reads one column of every row into the native values `out`; returns the rows that are NULL.
    pub(super) fn decode_column(
        &mut self,
        physical: PhysicalType,
        modifiers: OrderModifiers,
        out: &mut [u8],
    ) -> Vec<usize> {
        let mut nulls = Vec::new();
        dispatch_fixed!(physical, T => self.decode::<_, T>(modifiers, out, &mut nulls));
        nulls
    }

    fn decode<const N: usize, T: FixedValue<N>>(
        &mut self,
        modifiers: OrderModifiers,
        out: &mut [u8],
        nulls: &mut Vec<usize>,
    ) {
        let (null_byte, _) = modifiers.validity_bytes();
        let flip = modifiers.flip();
        let rows = self.data.chunks_exact(self.stride).zip(&mut *self.positions);
        for (row, ((key, position), out)) in rows.zip(out.as_chunks_mut::<N>().0).enumerate() {
            let Some((&validity, rest)) = key[*position..].split_first() else {
                return;
            };
            *position += 1;
            if validity == null_byte {
                nulls.push(row);
            } else if let Some((&encoded, _)) = rest.split_first_chunk::<N>() {
                *out = T::decode(flipped(encoded, flip));
                *position += N;
            }
        }
    }
}
