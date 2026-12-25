//! `variant_comparator` and `variant_contains` (DuckDB 2.0.1's
//! `function/scalar/variant/variant_comparator.cpp` and `variant_contains.cpp`).
//!
//! VARIANT is physically a STRUCT, but ordering it by that representation does not match the
//! logical order of the values it stores. `variant_comparator` traverses a variant and emits a
//! byte-comparable sort key per value, `[type rank][value]`, so values sort by comparison rank first
//! and value second; object keys are processed in sorted order, so objects that differ only in key
//! order compare equal. It is the collation of VARIANT (`collation_binding.cpp`): comparisons,
//! ordering, grouping, joins and `hash` see the logical values.

use roastedduck_common::{Error, Result};
use roastedduck_function::{ScalarFunction, ScalarFunctionSet};
use roastedduck_types::variant::{VariantAccess, VariantLogicalType};
use roastedduck_types::variant_comparison::{
    self as cmp, VariantComparisonType, VariantNumberKey, comparison_type,
};
use roastedduck_types::variant_vector::VariantVectorView;
use roastedduck_types::{Interval, LogicalType, StringVectorBuilder, TimeTz, Vector};

/// The delimiter after a string, list or object (`STRING_DELIMITER`, `LIST_DELIMITER`).
const DELIMITER: u8 = 0;
/// The escape before a 0x00/0x01 byte of a BLOB (`BLOB_ESCAPE_CHARACTER`).
const BLOB_ESCAPE_CHARACTER: u8 = 1;
/// The bytes a bit of a BITSTRING expands to (`BIT_SORT_KEY_ZERO`, `BIT_SORT_KEY_ONE`).
const BIT_SORT_KEY_ZERO: u8 = 2;
const BIT_SORT_KEY_ONE: u8 = 3;

/// `Radix::EncodeData<int64_t>`: big-endian with the sign bit flipped.
fn encode_i64(out: &mut Vec<u8>, value: i64) {
    let mut bytes = value.to_be_bytes();
    bytes[0] ^= 0x80;
    out.extend_from_slice(&bytes);
}

/// `Radix::EncodeData<int32_t>`.
fn encode_i32(out: &mut Vec<u8>, value: i32) {
    let mut bytes = value.to_be_bytes();
    bytes[0] ^= 0x80;
    out.extend_from_slice(&bytes);
}

/// `Radix::EncodeData<hugeint_t>`: the signed upper half, then the lower half.
fn encode_i128(out: &mut Vec<u8>, value: i128) {
    encode_i64(out, (value >> 64) as i64);
    out.extend_from_slice(&(value as u64).to_be_bytes());
}

/// `Radix::EncodeDouble`, big-endian.
fn encode_f64(out: &mut Vec<u8>, value: f64) {
    out.extend_from_slice(&radix_f64(value).to_be_bytes());
}

/// `Radix::EncodeDouble`: zero and NaN are canonical, so -0.0 = 0.0 and NaN = NaN.
fn radix_f64(value: f64) -> u64 {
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

/// `VariantEncodeNumber`: the class byte, then the adjusted exponent and the digits (1..=10,
/// so the 0 terminator sorts a prefix first), complemented for negatives.
fn encode_number(out: &mut Vec<u8>, key: &VariantNumberKey) {
    out.push(key.number_class);
    if key.number_class == 1 {
        return;
    }
    let negative = key.number_class == 0;
    let start = out.len();
    encode_i64(out, key.adjusted_exponent);
    out.extend(key.digits.iter().map(|digit| digit - b'0' + 1));
    out.push(0);
    if negative {
        for byte in &mut out[start..] {
            *byte = !*byte;
        }
    }
}

/// `VariantEncodeString`: VARCHAR bytes + 1 (valid UTF-8 never holds 0xFF); other bytes with
/// 0x00/0x01 escaped; then the delimiter.
fn encode_string(out: &mut Vec<u8>, bytes: &[u8], is_varchar: bool) {
    if is_varchar {
        out.extend(bytes.iter().map(|byte| byte.wrapping_add(1)));
    } else {
        for &byte in bytes {
            if byte <= 1 {
                out.push(BLOB_ESCAPE_CHARACTER);
            }
            out.push(byte);
        }
    }
    out.push(DELIMITER);
}

/// A part of a sort key still to write.
enum Step<'a> {
    Value(u32),
    Key(&'a [u8]),
    /// The end of an ARRAY or OBJECT.
    End,
}

/// `EncodeVariantValue`: the sort key of `data`. There is no call per level: a value can be tens
/// of thousands of levels deep.
fn encode_variant(data: &impl VariantAccess, out: &mut Vec<u8>) -> Result<()> {
    // The next step is the last one.
    let mut pending = Vec::new();
    encode_value(data, 0, &mut pending, out)?;
    let mut remaining = data.value_count();
    while let Some(step) = pending.pop() {
        match step {
            Step::Value(index) => {
                remaining = remaining
                    .checked_sub(1)
                    .ok_or_else(|| Error::invalid_input("Cyclic VARIANT data"))?;
                encode_value(data, index, &mut pending, out)?;
            }
            Step::Key(key) => encode_string(out, key, true),
            Step::End => out.push(DELIMITER),
        }
    }
    Ok(())
}

/// The sort key of value `index`, whose children become `pending`.
fn encode_value<'a>(
    data: &'a impl VariantAccess,
    index: u32,
    pending: &mut Vec<Step<'a>>,
    out: &mut Vec<u8>,
) -> Result<()> {
    use VariantComparisonType as C;
    let type_id = data.type_id(index)?;
    let rank = comparison_type(type_id);
    out.push(rank as u8);
    match rank {
        C::NullValue => {}
        C::Boolean => out.push(u8::from(type_id == VariantLogicalType::BoolTrue)),
        C::Number => encode_number(out, &cmp::number_key(data, index)?),
        C::Real => encode_f64(out, cmp::real_value(data, index)?),
        C::Uuid => encode_i128(out, i128::from_le_bytes(data.fixed(index)?)),
        C::Timestamp => encode_i128(out, cmp::timestamp_value(data, index)?),
        C::TimestampTz => encode_i128(out, cmp::timestamp_tz_value(data, index)?),
        C::Time => encode_i64(out, cmp::time_value(data, index)?),
        C::TimeTz => {
            let value = TimeTz(u64::from_le_bytes(data.fixed(index)?));
            out.extend_from_slice(&value.sort_key().to_be_bytes());
        }
        C::Interval => {
            let bytes: [u8; 16] = data.fixed(index)?;
            let interval = Interval {
                months: i32::from_le_bytes(bytes[0..4].try_into().unwrap_or_default()),
                days: i32::from_le_bytes(bytes[4..8].try_into().unwrap_or_default()),
                micros: i64::from_le_bytes(bytes[8..16].try_into().unwrap_or_default()),
            }
            .normalize();
            encode_i32(out, interval.months);
            encode_i32(out, interval.days);
            encode_i64(out, interval.micros);
        }
        C::Varchar => encode_string(out, data.string(index)?, true),
        C::Blob | C::Geometry => encode_string(out, data.string(index)?, false),
        C::Bitstring => {
            // BIT orders by its logical bit sequence (`bitstring_byte_comparable`).
            let bits = data.string(index)?;
            for bit in 0..roastedduck_types::bit::bit_length(bits) {
                out.push(if roastedduck_types::bit::get_bit(bits, bit) {
                    BIT_SORT_KEY_ONE
                } else {
                    BIT_SORT_KEY_ZERO
                });
            }
            out.push(DELIMITER);
        }
        C::Array => {
            let nested = data.nested(index)?;
            pending.push(Step::End);
            for child in (0..nested.child_count).rev() {
                pending.push(Step::Value(data.child(nested, child)?.values_index));
            }
        }
        C::Object => {
            // children in string-sorted key order (`VariantIterationOrder::LEXICOGRAPHIC`)
            let nested = data.nested(index)?;
            pending.push(Step::End);
            for child in data.sorted_object_children(nested)?.into_iter().rev() {
                pending.push(Step::Value(child.values_index));
                pending.push(Step::Key(data.child_key(child)?));
            }
        }
    }
    Ok(())
}

/// `VariantComparatorFunction`: NULL propagates, so `NULL = NULL` stays NULL and ORDER BY
/// places NULLs itself.
fn comparator_rows(input: &Vector, count: usize) -> Result<Vector> {
    let rows = if input.is_constant() { count.min(1) } else { count };
    let view = VariantVectorView::new(input)?;
    let mut keys = StringVectorBuilder::default();
    for row in 0..rows {
        match view.row(row) {
            Some(data) => {
                encode_variant(&data, keys.buffer())?;
                keys.finish_row();
            }
            None => keys.push_null(),
        }
    }
    let mut out = keys.finish(LogicalType::BLOB);
    if input.is_constant() {
        out.make_constant();
    }
    Ok(out)
}

/// `variant_comparator(VARIANT) -> BLOB` (`VariantComparatorFun::GetFunction`).
pub fn variant_comparator_functions() -> ScalarFunctionSet {
    let function = ScalarFunction::new(
        "variant_comparator",
        vec![LogicalType::variant()],
        LogicalType::BLOB,
        |args, _, result| {
            *result = comparator_rows(args.column(0), args.len())?;
            Ok(())
        },
    );
    let mut set = ScalarFunctionSet::new("variant_comparator");
    set.add(function);
    set
}

// ---------------------------------------------------------------------------------- contains

/// `IsObjectEqual`: every needle field is matched by an equal haystack field of the same key
/// (haystack fields are not consumed).
fn is_object_equal(
    haystack: &impl VariantAccess,
    h: u32,
    needle: &impl VariantAccess,
    n: u32,
) -> Result<bool> {
    let (h_nested, n_nested) = (haystack.nested(h)?, needle.nested(n)?);
    for n_child in 0..n_nested.child_count {
        let n_child = needle.child(n_nested, n_child)?;
        let n_key = needle.child_key(n_child)?;
        let mut found = false;
        for h_child in 0..h_nested.child_count {
            let h_child = haystack.child(h_nested, h_child)?;
            if haystack.child_key(h_child)? != n_key {
                continue;
            }
            if is_equal(haystack, h_child.values_index, needle, n_child.values_index)? {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `IsArrayEqual`: every needle element is matched by an equal haystack element.
fn is_array_equal(
    haystack: &impl VariantAccess,
    h: u32,
    needle: &impl VariantAccess,
    n: u32,
) -> Result<bool> {
    let (h_nested, n_nested) = (haystack.nested(h)?, needle.nested(n)?);
    for n_child in 0..n_nested.child_count {
        let n_index = needle.child(n_nested, n_child)?.values_index;
        let mut found = false;
        for h_child in 0..h_nested.child_count {
            if is_equal(
                haystack,
                haystack.child(h_nested, h_child)?.values_index,
                needle,
                n_index,
            )? {
                found = true;
                break;
            }
        }
        if !found {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `IsEqual` of `variant_contains`: equality within a comparison rank.
#[allow(
    clippy::match_same_arms,
    reason = "one arm per comparison category, as in the C++ switch"
)]
fn is_equal(haystack: &impl VariantAccess, h: u32, needle: &impl VariantAccess, n: u32) -> Result<bool> {
    use VariantComparisonType as C;
    let (h_type, n_type) = (haystack.type_id(h)?, needle.type_id(n)?);
    let category = comparison_type(h_type);
    if category != comparison_type(n_type) {
        return Ok(false);
    }
    Ok(match category {
        C::Array => is_array_equal(haystack, h, needle, n)?,
        C::Object => is_object_equal(haystack, h, needle, n)?,
        C::NullValue => true,
        C::Boolean => h_type == n_type,
        C::Uuid => haystack.fixed::<16>(h)? == needle.fixed::<16>(n)?,
        // encoded so NaN = NaN, -0.0 = 0.0 and infinity = infinity
        C::Real => radix_f64(cmp::real_value(haystack, h)?) == radix_f64(cmp::real_value(needle, n)?),
        C::Number => cmp::number_key(haystack, h)? == cmp::number_key(needle, n)?,
        C::Time => cmp::time_value(haystack, h)? == cmp::time_value(needle, n)?,
        C::TimeTz => haystack.fixed::<8>(h)? == needle.fixed::<8>(n)?,
        C::Timestamp => cmp::timestamp_value(haystack, h)? == cmp::timestamp_value(needle, n)?,
        C::TimestampTz => cmp::timestamp_tz_value(haystack, h)? == cmp::timestamp_tz_value(needle, n)?,
        C::Interval => haystack.fixed::<16>(h)? == needle.fixed::<16>(n)?,
        C::Blob | C::Bitstring | C::Geometry | C::Varchar => haystack.string(h)? == needle.string(n)?,
    })
}

/// `RecursiveHaystackWalk`: whether the needle equals the haystack or any value nested in it.
fn haystack_walk(haystack: &impl VariantAccess, h: u32, needle: &impl VariantAccess) -> Result<bool> {
    if is_equal(haystack, h, needle, 0)? {
        return Ok(true);
    }
    match haystack.type_id(h)? {
        VariantLogicalType::Array | VariantLogicalType::Object => {
            let nested = haystack.nested(h)?;
            for child in 0..nested.child_count {
                if haystack_walk(haystack, haystack.child(nested, child)?.values_index, needle)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// `variant_contains(variant_haystack, variant_needle) -> BOOLEAN` (`VariantContainsFun`).
pub fn variant_contains_functions() -> ScalarFunctionSet {
    let function = ScalarFunction::new(
        "variant_contains",
        vec![LogicalType::variant(), LogicalType::variant()],
        LogicalType::BOOLEAN,
        |args, _, result| {
            let count = args.len();
            let (haystacks, needles) = (args.column(0), args.column(1));
            let constant = haystacks.is_constant() && needles.is_constant();
            let rows = if constant { count.min(1) } else { count };
            let (haystacks, needles) = (
                VariantVectorView::new(haystacks)?,
                VariantVectorView::new(needles)?,
            );
            let mut out = Vector::flat(LogicalType::BOOLEAN, rows.max(1));
            for row in 0..rows {
                match (haystacks.row(row), needles.row(row)) {
                    (Some(haystack), Some(needle)) => {
                        out.values_mut::<bool>()[row] = haystack_walk(&haystack, 0, &needle)?;
                    }
                    _ => out.set_null(row),
                }
            }
            if constant {
                out.make_constant();
            }
            *result = out;
            Ok(())
        },
    );
    let mut set = ScalarFunctionSet::new("variant_contains");
    set.add(function);
    set
}
