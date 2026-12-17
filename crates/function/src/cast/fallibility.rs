//! Whether a cast can raise an error and whether it can be undone (DuckDB 2.0.1's
//! `BoundCastExpression::CastCanThrow` and `CastIsInvertible`, and `BoundCastCanThrow` of
//! `cast.cpp`). Casts decide the error mode of the expressions that hold them, so they decide
//! where the optimizer may move a filter.

use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType};

use super::BoundCastInfo;

/// Whether a bound cast can raise an error: because its types allow it, or because no cast
/// exists between them (DuckDB's `BoundCastCanThrow` in `cast.cpp`).
pub fn bound_cast_can_throw(
    bound_cast: &BoundCastInfo,
    source_type: &LogicalType,
    target_type: &LogicalType,
    try_cast: bool,
) -> bool {
    if bound_cast.is_nop_cast() {
        return false;
    }
    if bound_cast.is_null_cast() {
        // No cast exists: it fails for every non-NULL value, unless it is a TRY_CAST.
        return !try_cast;
    }
    cast_can_throw(source_type, target_type, try_cast)
}

/// Whether casting `source_type` to `target_type` can raise an error (DuckDB's
/// `BoundCastExpression::CastCanThrow`).
pub fn cast_can_throw(source_type: &LogicalType, target_type: &LogicalType, try_cast: bool) -> bool {
    use LogicalTypeId as L;
    if source_type == target_type {
        return false;
    }
    // Casts of types with an alias (JSON, ...) are an extension's: they can throw, even
    // under TRY_CAST (casting JSON into a MAP throws when a key fails to cast).
    if source_type.alias().is_some() || target_type.alias().is_some() {
        return true;
    }
    if try_cast {
        return false;
    }
    // Every value has a string representation.
    if target_type.id() == L::Varchar {
        return false;
    }
    // A GEOMETRY to GEOMETRY cast only changes the CRS metadata.
    if source_type.id() == L::Geometry && target_type.id() == L::Geometry {
        return false;
    }
    // Casting from a string parses it; ENUM values are cast through their string.
    if matches!(source_type.id(), L::Varchar | L::Enum) {
        return true;
    }
    // A BIGNUM does not necessarily fit any other type.
    if source_type.id() == L::Bignum {
        return true;
    }
    // NaN and infinity have no BIGNUM.
    if target_type.id() == L::Bignum && matches!(source_type.id(), L::Float | L::Double) {
        return true;
    }
    if is_nested(source_type) || is_nested(target_type) {
        return nested_cast_can_throw(source_type, target_type);
    }
    // A DECIMAL overflows unless it holds every value of the source type.
    if target_type.id() == L::Decimal {
        return !decimal_holds_every_value(source_type, target_type);
    }
    // Values outside the timestamp range overflow, even when widening (a DATE far in the
    // future does not fit in a TIMESTAMP).
    if is_timestamp(target_type.id()) || target_type.id() == LogicalTypeId::TimestampTzNs {
        return true;
    }
    // Only a cast to the maximum of both types succeeds for every input.
    match LogicalType::try_max_logical_type(source_type, target_type) {
        Some(max_type) => &max_type != target_type,
        None => true,
    }
}

/// DuckDB's `LogicalType::IsNested`: a STRUCT, LIST or ARRAY physical type (so MAP, UNION
/// and VARIANT too).
fn is_nested(ty: &LogicalType) -> bool {
    matches!(
        ty.physical_type(),
        PhysicalType::Struct | PhysicalType::List | PhysicalType::Array
    )
}

/// DuckDB's `LogicalType::TypeIsTimestamp`.
fn is_timestamp(id: LogicalTypeId) -> bool {
    use LogicalTypeId as L;
    matches!(
        id,
        L::Timestamp | L::TimestampMs | L::TimestampNs | L::TimestampSec | L::TimestampTz
    )
}

/// The child type of a LIST or ARRAY.
fn list_or_array_child(ty: &LogicalType) -> Option<&LogicalType> {
    ty.child_type()
}

/// Whether a cast of a nested type can throw: when a child cast can, or when the source's
/// structure does not fit the target's (DuckDB's `NestedCastCanThrow`).
fn nested_cast_can_throw(source_type: &LogicalType, target_type: &LogicalType) -> bool {
    use LogicalTypeId as L;
    // Casts to and from UNION validate the union tags.
    if source_type.id() == L::Union || target_type.id() == L::Union {
        return true;
    }
    match source_type.id() {
        L::List | L::Array => {
            if target_type.id() == L::Array {
                // A fixed-size ARRAY throws whenever the source length differs.
                let same_size = match (source_type.array_child(), target_type.array_child()) {
                    (Some((_, source_size)), Some((_, target_size))) => {
                        source_size != 0 && target_size != 0 && source_size == target_size
                    }
                    _ => false,
                };
                if !same_size {
                    return true;
                }
            } else if target_type.id() != L::List {
                return true;
            }
            match (list_or_array_child(source_type), list_or_array_child(target_type)) {
                (Some(source_child), Some(target_child)) => cast_can_throw(source_child, target_child, false),
                _ => true,
            }
        }
        // A TUPLE is an unnamed STRUCT: it can throw exactly when a STRUCT of the same
        // children can.
        L::Struct | L::Tuple => {
            if !target_type.is_struct() {
                return true;
            }
            let (Some(source_children), Some(target_children)) =
                (source_type.struct_children(), target_type.struct_children())
            else {
                return true;
            };
            // Pair the fields as the cast does. A failing mapping fails to bind, which
            // throws when the cast is bound lazily.
            let Some(pairs) = struct_field_mapping(source_type, target_type) else {
                return true;
            };
            pairs.into_iter().any(|(source_index, target_index)| {
                cast_can_throw(
                    &source_children[source_index].1,
                    &target_children[target_index].1,
                    false,
                )
            })
        }
        L::Map => {
            if target_type.id() != L::Map {
                return true;
            }
            let (Some((source_key, source_value)), Some((target_key, target_value))) =
                (source_type.map_key_value(), target_type.map_key_value())
            else {
                return true;
            };
            // Keys must stay unique: a key cast that can map distinct keys onto one key
            // throws the duplicate-key error even when no child cast throws.
            if source_key != target_key && !cast_is_invertible(source_key, target_key) {
                return true;
            }
            // Keys cannot be NULL, so a failing key cast throws.
            cast_can_throw(source_key, target_key, false) || cast_can_throw(source_value, target_value, false)
        }
        _ => true,
    }
}

/// The `(source, target)` field pairs of a STRUCT to STRUCT cast, positional when either
/// side is unnamed and by name otherwise (DuckDB's `StructBoundCastData::GetFieldMapping`);
/// `None` when the cast cannot bind (different sizes, a duplicate target name, no field in
/// common).
fn struct_field_mapping(source_type: &LogicalType, target_type: &LogicalType) -> Option<Vec<(usize, usize)>> {
    let source_children = source_type.struct_children()?;
    let target_children = target_type.struct_children()?;
    let target_unnamed = target_children.is_empty() || target_type.is_unnamed_struct();
    let source_unnamed = source_children.is_empty() || source_type.is_unnamed_struct();
    if target_unnamed || source_unnamed {
        if source_children.len() != target_children.len() {
            return None;
        }
        return Some((0..source_children.len()).map(|index| (index, index)).collect());
    }
    // Names match case-insensitively (`identifier_map_t`).
    let mut target_names: Vec<Vec<u8>> = Vec::with_capacity(target_children.len());
    for (name, _) in target_children {
        let lowered = name.as_bytes().to_ascii_lowercase();
        if target_names.contains(&lowered) {
            return None;
        }
        target_names.push(lowered);
    }
    let mut matched = vec![false; target_children.len()];
    let mut pairs = Vec::new();
    for (source_index, (name, _)) in source_children.iter().enumerate() {
        let lowered = name.as_bytes().to_ascii_lowercase();
        let Some(target_index) = target_names.iter().position(|target| *target == lowered) else {
            continue;
        };
        if matched[target_index] {
            continue;
        }
        matched[target_index] = true;
        pairs.push((source_index, target_index));
    }
    (!pairs.is_empty()).then_some(pairs)
}

/// The decimal digits every value of an integer type fits in (5 for SMALLINT); 0 for other
/// types, and for HUGEINT and UHUGEINT, whose 39-digit values no DECIMAL holds (DuckDB's
/// `IntegerTypeDecimalDigits`).
fn integer_type_decimal_digits(ty: &LogicalType) -> u8 {
    use LogicalTypeId as L;
    match ty.id() {
        L::TinyInt | L::UTinyInt => 3,
        L::SmallInt | L::USmallInt => 5,
        L::Integer | L::UInteger => 10,
        L::BigInt => 19,
        L::UBigInt => 20,
        _ => 0,
    }
}

/// Whether a DECIMAL target holds every value of the source type, so that the cast cannot
/// overflow (DuckDB's `DecimalHoldsEveryValue`).
fn decimal_holds_every_value(source_type: &LogicalType, target_type: &LogicalType) -> bool {
    let Some((target_width, target_scale)) = target_type.decimal_properties() else {
        return false;
    };
    let target_integral_digits = i32::from(target_width) - i32::from(target_scale);
    if let Some((source_width, source_scale)) = source_type.decimal_properties() {
        // Scaling down rounds, which can carry into one more integral digit.
        let source_integral_digits = i32::from(source_width) - i32::from(source_scale);
        return target_scale >= source_scale && target_integral_digits >= source_integral_digits;
    }
    let source_digits = integer_type_decimal_digits(source_type);
    source_digits > 0 && target_integral_digits >= i32::from(source_digits)
}

/// DuckDB's `LogicalType::GetDecimalProperties`: the DECIMAL that holds the values of a
/// numeric type, `(0, 0)` for NULL.
fn get_decimal_properties(ty: &LogicalType) -> Option<(u8, u8)> {
    if ty.id() == LogicalTypeId::SqlNull {
        return Some((0, 0));
    }
    ty.numeric_decimal_properties()
}

fn is_signed(id: LogicalTypeId) -> bool {
    use LogicalTypeId as L;
    matches!(id, L::TinyInt | L::SmallInt | L::Integer | L::BigInt | L::HugeInt)
}

fn is_unsigned(id: LogicalTypeId) -> bool {
    use LogicalTypeId as L;
    matches!(
        id,
        L::UTinyInt | L::USmallInt | L::UInteger | L::UBigInt | L::UHugeInt
    )
}

/// Whether casting from `source_type` to `target_type` and back gives the original value,
/// so that a comparison can be done on the uncast side (DuckDB 2.0.1's
/// `BoundCastExpression::CastIsInvertible`).
pub fn cast_is_invertible(source_type: &LogicalType, target_type: &LogicalType) -> bool {
    use LogicalTypeId as L;
    let (source_id, target_id) = (source_type.id(), target_type.id());
    let either = |id: LogicalTypeId| source_id == id || target_id == id;
    if either(L::Boolean) || either(L::Float) || either(L::Double) || either(L::Variant) {
        return false;
    }
    if is_nested(source_type) || is_nested(target_type) {
        return nested_cast_is_invertible(source_type, target_type);
    }
    if source_id == L::Enum && target_id == L::Enum {
        return false;
    }
    if either(L::Decimal) {
        // Only a strictly widening cast to or from DECIMAL is invertible.
        let (Some((source_width, source_scale)), Some((target_width, target_scale))) = (
            get_decimal_properties(source_type),
            get_decimal_properties(target_type),
        ) else {
            return false;
        };
        if target_scale < source_scale {
            return false;
        }
        if is_unsigned(target_id) {
            // Decimals can be negative.
            return false;
        }
        // The target needs every digit before the decimal point; an integral type does
        // not hold every number of its decimal width (SMALLINT, width 5, not 99999).
        let mut source_digits = i32::from(source_width) - i32::from(source_scale);
        let mut target_digits = i32::from(target_width) - i32::from(target_scale);
        if matches!(source_id, L::HugeInt | L::UHugeInt) {
            // (U)HUGEINT values have up to 39 digits.
            source_digits += 1;
        }
        if target_id != L::Decimal {
            target_digits -= 1;
        }
        return source_digits <= target_digits;
    }
    match source_id {
        L::Timestamp
        | L::TimestampTz
        | L::TimestampTzNs
        | L::TimestampSec
        | L::TimestampMs
        | L::TimestampNs => match target_id {
            L::Timestamp => return (source_id as u8) <= (L::Timestamp as u8),
            L::TimestampSec => return (source_id as u8) <= (L::TimestampSec as u8),
            L::TimestampMs => return (source_id as u8) <= (L::TimestampMs as u8),
            L::TimestampNs => return (source_id as u8) <= (L::TimestampNs as u8),
            L::Date | L::Time | L::TimeTz => return false,
            L::TimestampTz => return source_id == L::TimestampTz,
            L::TimestampTzNs => {
                return (L::TimestampTz as u8) <= (source_id as u8)
                    && (source_id as u8) <= (L::TimestampTzNs as u8);
            }
            _ => {}
        },
        // A cast to microseconds rounds the nanoseconds.
        L::TimeNs if target_id == L::Time => return false,
        L::Varchar | L::Bit | L::TimeTz => return false,
        _ => {}
    }
    if target_id == L::Varchar {
        return matches!(
            source_id,
            L::Date
                | L::Time
                | L::TimeNs
                | L::Timestamp
                | L::TimestampNs
                | L::TimestampMs
                | L::TimestampSec
                | L::TimeTz
                | L::TimestampTz
                | L::TimestampTzNs
        );
    }
    if is_signed(source_id) && is_unsigned(target_id) {
        return false;
    }
    if source_type.is_integral() && target_type.is_integral() {
        // A narrowing integer cast loses the source values outside the target's range.
        let source_size = source_type.physical_type().size();
        let target_size = target_type.physical_type().size();
        if is_unsigned(source_id) && is_signed(target_id) {
            // The sign bit costs a byte of range.
            return target_size > source_size;
        }
        return target_size >= source_size;
    }
    true
}

/// Whether a cast between nested types is invertible: the structure stays the same and
/// every child cast is invertible (DuckDB's `NestedCastIsInvertible`).
fn nested_cast_is_invertible(source_type: &LogicalType, target_type: &LogicalType) -> bool {
    use LogicalTypeId as L;
    if source_type.id() != target_type.id() {
        return false;
    }
    match source_type.id() {
        L::List => match (source_type.child_type(), target_type.child_type()) {
            (Some(source_child), Some(target_child)) => cast_is_invertible(source_child, target_child),
            _ => false,
        },
        L::Array => match (source_type.array_child(), target_type.array_child()) {
            (Some((source_child, source_size)), Some((target_child, target_size))) => {
                source_size != 0
                    && target_size != 0
                    && source_size == target_size
                    && cast_is_invertible(source_child, target_child)
            }
            _ => false,
        },
        L::Map => match (source_type.map_key_value(), target_type.map_key_value()) {
            (Some((source_key, source_value)), Some((target_key, target_value))) => {
                cast_is_invertible(source_key, target_key) && cast_is_invertible(source_value, target_value)
            }
            _ => false,
        },
        L::Struct | L::Tuple => {
            // Adding or removing fields is not invertible.
            let (Some(source_children), Some(target_children)) =
                (source_type.struct_children(), target_type.struct_children())
            else {
                return false;
            };
            source_children.len() == target_children.len()
                && source_children.iter().zip(target_children).all(
                    |((source_name, source_child), (target_name, target_child))| {
                        source_name == target_name && cast_is_invertible(source_child, target_child)
                    },
                )
        }
        _ => false,
    }
}
