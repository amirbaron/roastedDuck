//! DuckDB's hash function (`common/types/hash.cpp`, `VectorOperations::Hash` and
//! `CombineHash`), bit-for-bit: hashes decide partitions, and SQL `hash()` exposes them.

use std::ops::Range;

use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{
    ListEntry, LogicalType, NativeType, PhysicalType, StringT, TimeTz, Vector, VectorKind,
};

use crate::compare::Interval;
use crate::format::{FormatKind, VectorFormat};

pub use roastedduck_common::hash::{hash_bytes, murmur_hash64};

/// Hash of NULL.
pub const NULL_HASH: u64 = 0xbf58_476d_1ce4_e5b9;
/// Hash of every row of an empty STRUCT or TUPLE, NULL rows included (2.0.1
/// `StructLoopHash`: "some (arbitrary) constant").
pub const EMPTY_STRUCT_HASH: u64 = 0x9e37_79b9_7f4a_7c15;
const MULTIPLIER: u64 = 0xd6e8_feb8_6659_fd93;

/// Combines a running hash with the next one (`CombineHashScalar`).
#[inline]
pub const fn combine_hash(mut a: u64, b: u64) -> u64 {
    a ^= a >> 32;
    a = a.wrapping_mul(MULTIPLIER);
    a ^ b
}

/// Hash of a fixed-width value of physical type `physical` stored in `bytes`.
#[inline]
pub fn hash_fixed(physical: PhysicalType, bytes: &[u8]) -> u64 {
    macro_rules! read {
        ($ty:ty) => {{
            let mut buffer = [0u8; size_of::<$ty>()];
            buffer.copy_from_slice(&bytes[..size_of::<$ty>()]);
            <$ty>::from_ne_bytes(buffer)
        }};
    }
    match physical {
        // Small integers are hashed as their (sign-extended) 32-bit value.
        PhysicalType::Bool | PhysicalType::Int8 => murmur_hash64(u64::from(i32::from(read!(i8)) as u32)),
        PhysicalType::UInt8 => murmur_hash64(u64::from(read!(u8))),
        PhysicalType::Int16 => murmur_hash64(u64::from(i32::from(read!(i16)) as u32)),
        PhysicalType::UInt16 => murmur_hash64(u64::from(read!(u16))),
        PhysicalType::Int32 => murmur_hash64(u64::from(read!(i32) as u32)),
        PhysicalType::UInt32 => murmur_hash64(u64::from(read!(u32))),
        PhysicalType::Int64 => murmur_hash64(read!(i64) as u64),
        PhysicalType::UInt64 => murmur_hash64(read!(u64)),
        PhysicalType::Int128 => {
            let value = read!(i128);
            murmur_hash64(value as u64) ^ murmur_hash64((value >> 64) as u64)
        }
        PhysicalType::UInt128 => {
            let value = read!(u128);
            murmur_hash64(value as u64) ^ murmur_hash64((value >> 64) as u64)
        }
        PhysicalType::Float => {
            // -0.0 hashes like 0.0 and every NaN like the canonical quiet NaN.
            let value = read!(f32);
            let bits = if value == 0.0 {
                0
            } else if value.is_nan() {
                0x7fc0_0000
            } else {
                value.to_bits()
            };
            murmur_hash64(u64::from(bits))
        }
        PhysicalType::Double => {
            let value = read!(f64);
            let bits = if value == 0.0 {
                0
            } else if value.is_nan() {
                0x7ff8_0000_0000_0000
            } else {
                value.to_bits()
            };
            murmur_hash64(bits)
        }
        PhysicalType::Interval => {
            let (months, days, micros) = Interval::from_bytes(bytes).normalize();
            murmur_hash64(days as u64) ^ murmur_hash64(months as u64) ^ murmur_hash64(micros as u64)
        }
        _ => hash_bytes(bytes),
    }
}

/// Hash of row `row` of a formatted vector (`HashOp`), recursing into nested types.
fn hash_row(format: &VectorFormat<'_>, row: usize) -> u64 {
    let slot = format.slot(row);
    match format.kind {
        FormatKind::Fixed(width) => {
            if format.slot_is_valid(slot) {
                hash_fixed(format.physical, format.slot_bytes(slot, width))
            } else {
                NULL_HASH
            }
        }
        FormatKind::Varchar => {
            if format.slot_is_valid(slot) {
                hash_bytes(format.string_bytes(slot))
            } else {
                NULL_HASH
            }
        }
        // Structs hash their fields only; the struct's own validity is ignored. A struct
        // without fields hashes to a constant.
        FormatKind::Struct => {
            let mut children = format.children.iter();
            let first = children
                .next()
                .map_or(EMPTY_STRUCT_HASH, |child| hash_row(child, row));
            children.fold(first, |hash, child| combine_row(child, row, hash))
        }
        FormatKind::List => {
            if !format.slot_is_valid(slot) {
                return NULL_HASH;
            }
            let (offset, length) = format.list_entry(slot);
            if length == 0 {
                return NULL_HASH;
            }
            let child = &format.children[0];
            let first = hash_row(child, offset);
            hash_elements(child, offset + 1..offset + length, first)
        }
        FormatKind::Array(_) => {
            if !format.slot_is_valid(slot) {
                return NULL_HASH;
            }
            let (offset, length) = format.list_entry(slot);
            let child = &format.children[0];
            hash_elements(child, offset..offset + length, 0)
        }
    }
}

/// Combines the elements `rows` of a list with the hash of those before them.
fn hash_elements(format: &VectorFormat<'_>, rows: Range<usize>, first: u64) -> u64 {
    if let FormatKind::Fixed(width) = format.kind
        && let Some(run) = format.run(rows.clone(), width)
    {
        return run.chunks_exact(width).fold(first, |hash, element| {
            combine_hash(hash, hash_fixed(format.physical, element))
        });
    }
    rows.fold(first, |hash, element| {
        combine_hash(hash, hash_row(format, element))
    })
}

/// Combines one row into an existing hash (`CombineHashTypeSwitch`). Nested
/// values cannot first be reduced to one hash: combining is not associative.
fn combine_row(format: &VectorFormat<'_>, row: usize, hash: u64) -> u64 {
    let slot = format.slot(row);
    match format.kind {
        FormatKind::Fixed(_) | FormatKind::Varchar => combine_hash(hash, hash_row(format, row)),
        FormatKind::Struct => format
            .children
            .iter()
            .fold(hash, |hash, child| combine_row(child, row, hash)),
        FormatKind::List | FormatKind::Array(_) => {
            // DuckDB leaves an existing hash unchanged for null/empty nested
            // sequences. Each element contributes its standalone hash.
            if !format.slot_is_valid(slot) {
                return hash;
            }
            let (offset, length) = format.list_entry(slot);
            let child = &format.children[0];
            (offset..offset + length).fold(hash, |hash, element| combine_hash(hash, hash_row(child, element)))
        }
    }
}

fn check_result(result: &Vector) -> Result<()> {
    if result.logical_type().physical_type() == PhysicalType::UInt64 {
        Ok(())
    } else {
        Err(Error::internal(format!(
            "hash result vector has type {}",
            result.logical_type()
        )))
    }
}

/// A fixed-width value with DuckDB's per-type hash (`Hash<T>`), so that vector hashing
/// can run a loop monomorphised per type.
pub trait HashNative: NativeType {
    fn hash_value(self) -> u64;
}

macro_rules! hash_native {
    ($($ty:ty => |$value:ident| $hash:expr),* $(,)?) => {$(
        impl HashNative for $ty {
            #[inline]
            fn hash_value(self) -> u64 {
                let $value = self;
                $hash
            }
        }
    )*};
}

hash_native!(
    // Small integers are hashed as their (sign-extended) 32-bit value.
    bool => |value| murmur_hash64(u64::from(value)),
    i8 => |value| murmur_hash64(u64::from(i32::from(value) as u32)),
    u8 => |value| murmur_hash64(u64::from(value)),
    i16 => |value| murmur_hash64(u64::from(i32::from(value) as u32)),
    u16 => |value| murmur_hash64(u64::from(value)),
    i32 => |value| murmur_hash64(u64::from(value as u32)),
    u32 => |value| murmur_hash64(u64::from(value)),
    i64 => |value| murmur_hash64(value as u64),
    u64 => |value| murmur_hash64(value),
    i128 => |value| murmur_hash64(value as u64) ^ murmur_hash64((value >> 64) as u64),
    u128 => |value| murmur_hash64(value as u64) ^ murmur_hash64((value >> 64) as u64),
    f32 => |value| hash_fixed(PhysicalType::Float, &value.to_ne_bytes()),
    f64 => |value| hash_fixed(PhysicalType::Double, &value.to_ne_bytes()),
    TimeTz => |value| murmur_hash64(value.sort_key()),
    roastedduck_types::Interval => |value| {
        let (months, days, micros) = value.normalized_parts();
        murmur_hash64(days as u64) ^ murmur_hash64(months as u64) ^ murmur_hash64(micros as u64)
    },
);

/// Stores `hash` in `target`, or combines it with the hash already there.
#[inline]
fn emit(target: &mut u64, hash: u64, combine: bool) {
    *target = if combine {
        combine_hash(*target, hash)
    } else {
        hash
    };
}

/// Hashes (or, with `combine`, combines into `out`) the `out.len()` rows from `start` on of a
/// fixed-width vector.
#[inline]
fn hash_native<T: HashNative>(input: &Vector, start: usize, out: &mut [u64], combine: bool) {
    if combine {
        hash_native_impl::<T, true>(input, start, out);
    } else {
        hash_native_impl::<T, false>(input, start, out);
    }
}

/// [`hash_native`] with the combination and, without NULLs, the selection resolved
/// outside the loop.
fn hash_native_impl<T: HashNative, const COMBINE: bool>(input: &Vector, start: usize, out: &mut [u64]) {
    let data = input.unified::<T>();
    let combine = COMBINE;
    if data.validity.is_all_valid() {
        let rows = start..start + out.len();
        match data.sel {
            roastedduck_types::Sel::Identity => {
                for (target, value) in out.iter_mut().zip(&data.values[rows]) {
                    emit(target, value.hash_value(), combine);
                }
            }
            roastedduck_types::Sel::Indices(indices) => {
                for (target, &slot) in out.iter_mut().zip(&indices[rows]) {
                    emit(target, data.values[slot as usize].hash_value(), combine);
                }
            }
            roastedduck_types::Sel::Constant => {
                let hash = data.values[0].hash_value();
                for target in out.iter_mut() {
                    emit(target, hash, combine);
                }
            }
        }
        return;
    }
    for (row, target) in (start..).zip(out) {
        let slot = data.slot(row);
        let hash = if data.validity.is_valid(slot) {
            data.values[slot].hash_value()
        } else {
            NULL_HASH
        };
        emit(target, hash, combine);
    }
}

/// [`hash_native`] for VARCHAR/BLOB vectors.
fn hash_strings(input: &Vector, start: usize, out: &mut [u64], combine: bool) {
    let data = input.unified::<StringT>();
    for (row, target) in (start..).zip(out) {
        let slot = data.slot(row);
        let hash = if data.validity.is_valid(slot) {
            hash_string(input, &data.values[slot])
        } else {
            NULL_HASH
        };
        emit(target, hash, combine);
    }
}

/// [`hash_bytes`] of a string of `vector` (`Hash(string_t)`): an inlined string is hashed
/// from its 16 bytes, its first 8 bytes and the rest each as one block, without a loop.
#[inline]
fn hash_string(vector: &Vector, value: &StringT) -> u64 {
    if !value.is_inlined() {
        return hash_bytes(vector.string_value(value));
    }
    let len = value.len();
    let bits = value.inlined_bits();
    let mut h = 0xe17a_1465 ^ (len as u64).wrapping_mul(0xc6a4_a793_5bd1_e995);
    if len != 0 {
        h ^= bits as u64;
        h = h.wrapping_mul(MULTIPLIER);
    }
    if len > 8 {
        h ^= (bits >> 64) as u64;
        h = h.wrapping_mul(MULTIPLIER);
    }
    murmur_hash64(h)
}

/// Hashes rows of a vector, or combines their hashes into those that are there.
type RunHasher = fn(&Vector, usize, &mut [u64], bool);

/// The loop over the values of a type, unless it is nested or needs a [`VectorFormat`].
fn run_hasher(physical: PhysicalType) -> Option<RunHasher> {
    Some(match physical {
        PhysicalType::Bool => hash_native::<bool>,
        PhysicalType::Int8 => hash_native::<i8>,
        PhysicalType::UInt8 => hash_native::<u8>,
        PhysicalType::Int16 => hash_native::<i16>,
        PhysicalType::UInt16 => hash_native::<u16>,
        PhysicalType::Int32 => hash_native::<i32>,
        PhysicalType::UInt32 => hash_native::<u32>,
        PhysicalType::Int64 => hash_native::<i64>,
        PhysicalType::UInt64 => hash_native::<u64>,
        PhysicalType::Int128 => hash_native::<i128>,
        PhysicalType::UInt128 => hash_native::<u128>,
        PhysicalType::Float => hash_native::<f32>,
        PhysicalType::Double => hash_native::<f64>,
        PhysicalType::Varchar => hash_strings,
        _ => return None,
    })
}

/// Whether [`hash_run`] can hash `count` rows of `input`: the rows of nested vectors must follow
/// each other all the way down. The only row of a constant does, too.
fn has_runs(input: &Vector, count: usize) -> bool {
    let is_flat = match input.kind() {
        VectorKind::Flat => true,
        VectorKind::Constant => count == 1,
        _ => false,
    };
    match input.logical_type().physical_type() {
        PhysicalType::Struct => {
            is_flat
                && input
                    .struct_children()
                    .is_some_and(|children| children.iter().all(|child| has_runs(child, count)))
        }
        PhysicalType::List => {
            is_flat
                && input
                    .list_child()
                    .is_some_and(|(child, size)| has_runs(child, size.max(2)))
        }
        PhysicalType::Array => {
            is_flat
                && input
                    .array_child()
                    .is_some_and(|child| has_runs(child, child.row_capacity().max(2)))
        }
        physical => (is_flat || input.kind() == VectorKind::Dictionary) && run_hasher(physical).is_some(),
    }
}

/// Hashes the `out.len()` rows of `input` from `start` on, column by column. The result is that of
/// [`hash_row`] or, with `combine`, [`combine_row`] for each.
fn hash_run(input: &Vector, start: usize, out: &mut [u64], combine: bool) {
    match input.logical_type().physical_type() {
        PhysicalType::Struct => {
            let children = input.struct_children().unwrap_or_default();
            if children.is_empty() && !combine {
                out.fill(EMPTY_STRUCT_HASH);
            }
            for (i, child) in children.iter().enumerate() {
                hash_run(child, start, out, combine || i > 0);
            }
        }
        PhysicalType::List | PhysicalType::Array => hash_lists(input, start, out, combine),
        physical => {
            if let Some(hasher) = run_hasher(physical) {
                hasher(input, start, out, combine);
            }
        }
    }
}

/// [`hash_run`] of lists or arrays. The elements are hashed in blocks, which short lists that
/// follow each other share.
fn hash_lists(input: &Vector, start: usize, out: &mut [u64], combine: bool) {
    let array_size = input.logical_type().array_child().map(|(_, size)| size as usize);
    let list_child = input.list_child().map(|(child, _)| child);
    let Some(child) = list_child.or_else(|| input.array_child()) else {
        return;
    };
    let entries = if array_size.is_none() {
        input.values::<ListEntry>()
    } else {
        &[]
    };
    let validity = input.validity();
    // The elements of a list, unless it is NULL or empty.
    let elements = |row: usize| {
        let row = start + row;
        if !validity.is_valid(row) {
            return None;
        }
        let elements = if let Some(size) = array_size {
            row * size..(row + 1) * size
        } else {
            let ListEntry { offset, length } = entries[row];
            offset as usize..(offset + length) as usize
        };
        (!elements.is_empty()).then_some(elements)
    };
    let mut hashes: Vec<u64> = Vec::new();
    let mut hashed = 0..0;
    for row in 0..out.len() {
        let Some(elements_of_row) = elements(row) else {
            if !combine {
                out[row] = NULL_HASH;
            }
            continue;
        };
        let Range { start: mut next, end } = elements_of_row;
        // An array starts from 0, a list from the hash of its first element.
        let mut hash = match (combine, array_size) {
            (true, _) => Some(out[row]),
            (false, Some(_)) => Some(0),
            (false, None) => None,
        };
        while next < end {
            if !hashed.contains(&next) {
                hashed = next..end.min(next + STANDARD_VECTOR_SIZE);
                if hashed.end == end {
                    for following in (row + 1..out.len()).filter_map(&elements) {
                        if following.start != hashed.end || following.end - next > STANDARD_VECTOR_SIZE {
                            break;
                        }
                        hashed.end = following.end;
                    }
                }
                hashes.resize(hashed.len(), 0);
                hash_run(child, next, &mut hashes, false);
            }
            let block_end = end.min(hashed.end);
            let block = &hashes[next - hashed.start..block_end - hashed.start];
            hash = match hash {
                Some(hash) => Some(
                    block
                        .iter()
                        .fold(hash, |hash, &element| combine_hash(hash, element)),
                ),
                None => block.split_first().map(|(&first, rest)| {
                    rest.iter()
                        .fold(first, |hash, &element| combine_hash(hash, element))
                }),
            };
            next = block_end;
        }
        out[row] = hash.unwrap_or(NULL_HASH);
    }
}

/// Hashes rows `0..out.len()` of `input` into `out` (combining with the hashes already
/// there if `combine`), with a loop monomorphised per type where the vector allows one.
fn hash_rows(input: &Vector, out: &mut [u64], combine: bool) -> Result<()> {
    // The strings of a dictionary are hashed once and shared by every vector made of it
    // (DuckDB's `DictionaryVector::GetCachedHashes`); other types hash as fast as they load.
    if let Some((dictionary, sel, info)) = input.storage_dictionary_parts()
        && dictionary.logical_type().physical_type() == PhysicalType::Varchar
    {
        let hashes = info.hashes(out.len(), || {
            let mut hashes = vec![0; info.size()];
            hash_strings(dictionary, 0, &mut hashes, false);
            hashes
        });
        if let Some(hashes) = hashes {
            for (target, &index) in out.iter_mut().zip(sel.as_slice()) {
                emit(target, hashes[index as usize], combine);
            }
            return Ok(());
        }
    }
    if has_runs(input, out.len()) {
        hash_run(input, 0, out, combine);
        return Ok(());
    }
    let format = VectorFormat::new(input, out.len())?;
    if combine {
        for (row, target) in out.iter_mut().enumerate() {
            *target = combine_row(&format, row, *target);
        }
        return Ok(());
    }
    // A join repeats the nested values of one side, one row after the other.
    let mut previous = None;
    for (row, target) in out.iter_mut().enumerate() {
        let slot = format.slot(row);
        *target = match previous {
            Some((same, hash)) if same == slot => hash,
            _ => hash_row(&format, row),
        };
        previous = Some((slot, *target));
    }
    Ok(())
}

/// Hashes rows `rows` of `input` into `out` (`out[i]` = the hash of row `rows[i]`), like
/// hashing `input` sliced by `rows` (`VectorOperations::Hash` of a sliced vector).
pub fn hash_selected(input: &Vector, rows: &[u32], out: &mut [u64]) -> Result<()> {
    fn native<T: HashNative>(input: &Vector, rows: &[u32], out: &mut [u64]) {
        let data = input.unified::<T>();
        if data.validity.is_all_valid() {
            match data.sel {
                roastedduck_types::Sel::Identity => {
                    for (target, &row) in out.iter_mut().zip(rows) {
                        *target = data.values[row as usize].hash_value();
                    }
                }
                roastedduck_types::Sel::Indices(indices) => {
                    for (target, &row) in out.iter_mut().zip(rows) {
                        *target = data.values[indices[row as usize] as usize].hash_value();
                    }
                }
                roastedduck_types::Sel::Constant => out.fill(data.values[0].hash_value()),
            }
            return;
        }
        for (target, &row) in out.iter_mut().zip(rows) {
            let slot = data.slot(row as usize);
            *target = if data.validity.is_valid(slot) {
                data.values[slot].hash_value()
            } else {
                NULL_HASH
            };
        }
    }
    fn strings(input: &Vector, rows: &[u32], out: &mut [u64]) {
        let data = input.unified::<StringT>();
        for (target, &row) in out.iter_mut().zip(rows) {
            let slot = data.slot(row as usize);
            *target = if data.validity.is_valid(slot) {
                hash_string(input, &data.values[slot])
            } else {
                NULL_HASH
            };
        }
    }
    let out = &mut out[..rows.len()];
    let cached = input.logical_type().physical_type() == PhysicalType::Varchar
        && input.storage_dictionary_parts().is_some();
    if !cached && matches!(input.kind(), VectorKind::Flat | VectorKind::Dictionary) {
        type Hasher = fn(&Vector, &[u32], &mut [u64]);
        let typed: Option<Hasher> = match input.logical_type().physical_type() {
            PhysicalType::Int8 => Some(native::<i8>),
            PhysicalType::UInt8 => Some(native::<u8>),
            PhysicalType::Int16 => Some(native::<i16>),
            PhysicalType::UInt16 => Some(native::<u16>),
            PhysicalType::Int32 => Some(native::<i32>),
            PhysicalType::UInt32 => Some(native::<u32>),
            PhysicalType::Int64 => Some(native::<i64>),
            PhysicalType::UInt64 => Some(native::<u64>),
            PhysicalType::Int128 => Some(native::<i128>),
            PhysicalType::UInt128 => Some(native::<u128>),
            PhysicalType::Float => Some(native::<f32>),
            PhysicalType::Double => Some(native::<f64>),
            PhysicalType::Varchar => Some(strings),
            _ => None,
        };
        if let Some(typed) = typed {
            typed(input, rows, out);
            return Ok(());
        }
    }
    // Everything else: hash all rows up to the last selected one, then pick.
    let count = rows.iter().max().map_or(0, |&row| row as usize + 1);
    let mut all = vec![0; count];
    hash_rows(input, &mut all, false)?;
    for (target, &row) in out.iter_mut().zip(rows) {
        *target = all[row as usize];
    }
    Ok(())
}

/// Hashes the first `count` rows of `input` into `result` (`VectorOperations::Hash`).
/// A constant input yields a constant result.
pub fn hash_vector(input: &Vector, count: usize, result: &mut Vector) -> Result<()> {
    check_result(result)?;
    if input.kind() == VectorKind::Constant {
        *result = Vector::flat(result.logical_type().clone(), 1);
        hash_rows(input, &mut result.values_mut::<u64>()[..1], false)?;
        result.make_constant();
        return Ok(());
    }
    result.reset_flat(count.max(1));
    hash_rows(input, &mut result.values_mut::<u64>()[..count], false)
}

/// Combines the hashes of `input` into `hashes` (`VectorOperations::CombineHash`).
pub fn combine_hash_vector(hashes: &mut Vector, input: &Vector, count: usize) -> Result<()> {
    check_result(hashes)?;
    if hashes.kind() == VectorKind::Constant && input.kind() == VectorKind::Constant {
        let current = hashes.unified::<u64>().values[0];
        let mut constant = Vector::flat(hashes.logical_type().clone(), 1);
        constant.values_mut::<u64>()[0] = current;
        hash_rows(input, &mut constant.values_mut::<u64>()[..1], true)?;
        constant.make_constant();
        *hashes = constant;
        return Ok(());
    }
    if hashes.kind() != VectorKind::Flat || hashes.row_capacity() < count {
        let mut flat = Vector::flat(hashes.logical_type().clone(), count.max(1));
        {
            let unified = hashes.unified::<u64>();
            for (row, hash) in flat.values_mut::<u64>()[..count].iter_mut().enumerate() {
                *hash = unified.values[unified.slot(row)];
            }
        }
        *hashes = flat;
    }
    hash_rows(input, &mut hashes.values_mut::<u64>()[..count], true)
}

/// Hashes several columns into one hash per row (first column hashed, the rest combined),
/// as DuckDB does for multi-column keys.
pub fn hash_columns(columns: &[&Vector], count: usize) -> Result<Vector> {
    let Some((first, rest)) = columns.split_first() else {
        return Ok(Vector::flat(LogicalType::UBIGINT, count.max(1)));
    };
    // Every slot is written by the hash.
    let mut hashes = Vector::flat_for_overwrite(LogicalType::UBIGINT, count.max(1));
    hash_vector(first, count, &mut hashes)?;
    for column in rest {
        combine_hash_vector(&mut hashes, column, count)?;
    }
    Ok(hashes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_types::{LogicalTypeId, TypeInfo, Value};

    fn hash_one(vector: &Vector) -> u64 {
        let mut result = Vector::flat(LogicalType::UBIGINT, 1);
        hash_vector(vector, 1, &mut result).unwrap();
        result.unified::<u64>().get(0).unwrap()
    }

    fn single(value: &Value) -> Vector {
        let mut vector = Vector::flat(value.logical_type().clone(), 1);
        vector.set_value(0, value).unwrap();
        vector
    }

    #[test]
    fn inlined_strings_hash_like_their_bytes() {
        let vector = Vector::flat(LogicalType::VARCHAR, 1);
        let all = "abcdefghijklm";
        for text in (0..=all.len()).map(|len| &all[..len]) {
            // SAFETY: `text` outlives the value.
            let value = unsafe { StringT::from_raw(text.as_bytes()) };
            let expected = hash_bytes(text.as_bytes());
            assert_eq!(hash_string(&vector, &value), expected, "{text}");
        }
    }

    /// Expected values from `SELECT hash(...)` in DuckDB 1.5.6.
    #[test]
    fn matches_duckdb_hash() {
        assert_eq!(hash_one(&single(&Value::tinyint(1))), 4_717_996_019_076_358_352);
        assert_eq!(hash_one(&single(&Value::tinyint(-1))), 4_739_667_815_145_166_545);
        assert_eq!(
            hash_one(&single(&Value::varchar("hello"))),
            8_628_213_525_773_890_682
        );
        assert_eq!(
            hash_one(&single(&Value::varchar("a long string that is not inlined"))),
            15_284_163_451_695_641_710
        );
        assert_eq!(
            hash_one(&single(&Value::null(LogicalType::INTEGER))),
            13_787_848_793_156_543_929
        );
        assert_eq!(hash_one(&single(&Value::double(1.5))), 1_706_605_666_616_485_939);

        let mut interval = Vector::flat(LogicalType::INTERVAL, 1);
        interval.data_bytes_mut()[4..8].copy_from_slice(&1i32.to_ne_bytes());
        assert_eq!(hash_one(&interval), 4_717_996_019_076_358_352);

        let mut list = Vector::flat(LogicalType::list(LogicalType::INTEGER), 1);
        let child = list.list_child_mut().unwrap();
        child.resize(2);
        child.values_mut::<i32>()[..2].copy_from_slice(&[1, 2]);
        list.set_list_size(2);
        list.values_mut::<ListEntry>()[0] = ListEntry { offset: 0, length: 2 };
        assert_eq!(hash_one(&list), 6_530_802_887_144_669_425);

        let struct_type = LogicalType::with_info(
            LogicalTypeId::Struct,
            TypeInfo::Struct(roastedduck_types::StructTypeInfo {
                child_types: vec![
                    ("a".into(), LogicalType::INTEGER),
                    ("b".into(), LogicalType::VARCHAR),
                ],
            }),
        );
        let mut row = Vector::flat(struct_type, 1);
        let children = row.struct_children_mut().unwrap();
        children[0].set_value(0, &Value::integer(1)).unwrap();
        children[1].set_value(0, &Value::varchar("x")).unwrap();
        assert_eq!(hash_one(&row), 14_110_061_903_442_261_593);
    }

    #[test]
    fn nested_sequences_combine_like_cpp_for_constant_flat_and_selected_vectors() {
        // Frozen DuckDB 1.5.6 SELECT hash(42, <value>) controls.
        let values = [
            (
                Value::list(LogicalType::INTEGER, vec![Value::integer(1), Value::integer(2)]),
                2_330_544_478_907_178_959,
            ),
            (
                Value::list(LogicalType::INTEGER, vec![]),
                7_199_933_130_570_745_587,
            ),
            (
                Value::null(LogicalType::list(LogicalType::INTEGER)),
                7_199_933_130_570_745_587,
            ),
            (
                Value::array(LogicalType::INTEGER, vec![Value::integer(1), Value::integer(2)]),
                2_330_544_478_907_178_959,
            ),
            (
                Value::null(LogicalType::array(LogicalType::INTEGER, 2)),
                7_199_933_130_570_745_587,
            ),
            (
                Value::struct_value(vec![
                    ("a".into(), Value::integer(42)),
                    (
                        "b".into(),
                        Value::list(LogicalType::INTEGER, vec![Value::integer(1), Value::integer(2)]),
                    ),
                ]),
                13_504_997_306_263_010_542,
            ),
        ];
        let seed = hash_one(&single(&Value::integer(42)));
        for (value, expected) in values {
            let constant = Vector::constant(&value).unwrap();
            let mut hashes = Vector::constant(&Value::ubigint(seed)).unwrap();
            combine_hash_vector(&mut hashes, &constant, 3).unwrap();
            assert_eq!(hashes.kind(), VectorKind::Constant);
            assert_eq!(hashes.get_value(0), Value::ubigint(expected));

            let mut flat = Vector::flat(value.logical_type().clone(), 3);
            for row in 0..3 {
                flat.set_value(row, &value).unwrap();
            }
            for input in [
                flat.clone(),
                flat.slice(&roastedduck_types::SelectionVector::new(vec![2, 0, 2])),
            ] {
                let mut hashes = Vector::flat(LogicalType::UBIGINT, 3);
                hashes.values_mut::<u64>().fill(seed);
                combine_hash_vector(&mut hashes, &input, 3).unwrap();
                assert_eq!(hashes.values::<u64>(), &[expected; 3]);
                let mut selected = [0; 2];
                hash_selected(&input, &[2, 0], &mut selected).unwrap();
                assert_eq!(selected, [hash_one(&constant); 2]);
            }
        }
    }

    /// Elements without NULLs are read together, and a repeated row keeps its hash.
    #[test]
    fn repeated_arrays_hash_like_single_ones() {
        let array = |values: [Option<f32>; 3]| {
            let values = values.map(|value| value.map_or(Value::null(LogicalType::FLOAT), Value::float));
            Value::array(LogicalType::FLOAT, values.to_vec())
        };
        let without_nulls = [
            array([Some(1.0), Some(-0.0), Some(f32::NAN)]),
            array([Some(2.0); 3]),
        ];
        let with_nulls = [array([Some(1.0), None, Some(3.0)]), array([Some(2.0); 3])];
        for values in [without_nulls, with_nulls] {
            let mut flat = Vector::flat(values[0].logical_type().clone(), 2);
            for (row, value) in values.iter().enumerate() {
                flat.set_value(row, value).unwrap();
            }
            let rows = vec![1, 1, 0, 0, 0, 1];
            let expected: Vec<u64> = rows
                .iter()
                .map(|&row| hash_one(&single(&values[row as usize])))
                .collect();
            let repeated = flat.slice(&roastedduck_types::SelectionVector::new(rows));
            let mut hashes = Vector::flat(LogicalType::UBIGINT, expected.len());
            hash_vector(&repeated, expected.len(), &mut hashes).unwrap();
            assert_eq!(hashes.values::<u64>(), expected);
        }
        assert_ne!(
            hash_one(&single(&array([Some(1.0), None, Some(3.0)]))),
            hash_one(&single(&array([Some(1.0), Some(0.0), Some(3.0)])))
        );
    }

    #[test]
    fn constant_inputs_hash_to_constants() {
        let constant = Vector::constant(&Value::bigint(42)).unwrap();
        let mut result = Vector::flat(LogicalType::UBIGINT, 1);
        hash_vector(&constant, 100, &mut result).unwrap();
        assert_eq!(result.kind(), VectorKind::Constant);
        let flat = single(&Value::bigint(42));
        assert_eq!(result.unified::<u64>().get(57), Some(hash_one(&flat)));
        let other = Vector::constant(&Value::varchar("x")).unwrap();
        combine_hash_vector(&mut result, &other, 100).unwrap();
        assert_eq!(result.kind(), VectorKind::Constant);
    }
}
