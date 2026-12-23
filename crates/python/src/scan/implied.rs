//! Whether a value is of the kind of a type that was implied, not stated.
//!
//! It is when it has the type, or when each of its parts is of the kind of the type's part in the
//! same place, so that a function that changed what a column holds is refused, not cast back. The
//! converted value is checked, which is exactly what would be written.

use roastedduck_common::{ByteString, Error};
use roastedduck_function::cast::{CastFunctionSet, ValueCast};
use roastedduck_types::{LogicalType, LogicalTypeId as Id, Value};
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Fits,
    Refused,
    /// The kinds agree, but whether the type holds the value depends on the value.
    ByValue,
}

impl Verdict {
    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Refused, _) | (_, Self::Refused) => Self::Refused,
            (Self::ByValue, _) | (_, Self::ByValue) => Self::ByValue,
            _ => Self::Fits,
        }
    }
}

pub struct ImpliedKinds<'a> {
    casts: &'a CastFunctionSet,
    /// The cells of a column, and the elements of a list, share a type, so a pair is judged once.
    judged: Vec<(LogicalType, LogicalType, Verdict)>,
}

/// Dicts give a STRUCT type for each set of keys, so only the first pairs are kept.
const KEPT_PAIRS: usize = 32;

/// Every decimal of this many significant digits survives a round trip through a double.
const EXACT_DIGITS: i64 = 15;

type Fields = [(ByteString, LogicalType)];

fn field_named(fields: &Fields, name: &[u8]) -> Option<usize> {
    fields
        .iter()
        .position(|(field, _)| field.eq_ignore_ascii_case(name))
}

fn is_nested(kind: &LogicalType) -> bool {
    matches!(
        kind.id(),
        Id::Struct | Id::Tuple | Id::List | Id::Map | Id::Array | Id::Union | Id::Variant
    )
}

fn is_zoned(kind: &LogicalType) -> bool {
    matches!(kind.id(), Id::TimeTz | Id::TimestampTz | Id::TimestampTzNs)
}

/// The family of a type of naive times or timestamps, and how fine its unit is.
fn naive_unit(kind: &LogicalType) -> Option<(u8, u8)> {
    Some(match kind.id() {
        Id::TimestampSec => (0, 1),
        Id::TimestampMs => (0, 2),
        Id::Timestamp => (0, 3),
        Id::TimestampNs => (0, 4),
        Id::Time => (1, 3),
        Id::TimeNs => (1, 4),
        _ => return None,
    })
}

impl<'a> ImpliedKinds<'a> {
    pub fn new(casts: &'a CastFunctionSet) -> Self {
        Self {
            casts,
            judged: Vec::new(),
        }
    }

    pub fn fits(&mut self, value: &Value, kind: &LogicalType) -> Result<bool, Error> {
        if value.is_null() {
            return Ok(true);
        }
        match self.judge(value.logical_type(), kind) {
            Verdict::Fits => Ok(true),
            Verdict::Refused => Ok(false),
            Verdict::ByValue => self.fits_by_value(value, kind),
        }
    }

    fn judge(&mut self, source: &LogicalType, kind: &LogicalType) -> Verdict {
        if source == kind {
            return Verdict::Fits;
        }
        let known = self
            .judged
            .iter()
            .find(|(from, to, _)| from == source && to == kind);
        if let Some((_, _, verdict)) = known {
            return *verdict;
        }
        let verdict = self.judge_types(source, kind);
        if self.judged.len() < KEPT_PAIRS {
            self.judged.push((source.clone(), kind.clone(), verdict));
        }
        verdict
    }

    fn judge_types(&mut self, source: &LogicalType, kind: &LogicalType) -> Verdict {
        if source.id() == Id::SqlNull {
            return Verdict::Fits;
        }
        match (source.id(), kind.id()) {
            (Id::Struct, Id::Struct) => {
                return self.judge_fields(
                    source.struct_children().unwrap_or_default(),
                    kind.struct_children().unwrap_or_default(),
                );
            }
            // The engine casts any MAP into any other without a look at its keys and values.
            (Id::Map, Id::Map) => {
                let Some(((key, value), (to_key, to_value))) =
                    source.map_key_value().zip(kind.map_key_value())
                else {
                    return Verdict::Refused;
                };
                return self.judge(key, to_key).and(self.judge(value, to_value));
            }
            // A list is a LIST, which the cast takes into an ARRAY of its length or refuses.
            (Id::List, Id::List | Id::Array) | (Id::Array, Id::Array) => {
                return match source.child_type().zip(kind.child_type()) {
                    Some((from, to)) => self.judge(from, to),
                    None => Verdict::Refused,
                };
            }
            _ if is_nested(source) || is_nested(kind) => return Verdict::Refused,
            _ => {}
        }
        // The cast between a naive value and one with a zone reads the time in the session's zone.
        if is_zoned(source) != is_zoned(kind) {
            return Verdict::Refused;
        }
        // Another unit holds only what the cast keeps: a coarser one rounds, and a finer one covers
        // fewer years.
        if let Some(((family, unit), (to_family, to_unit))) = naive_unit(source).zip(naive_unit(kind))
            && family == to_family
        {
            return if unit == to_unit {
                Verdict::Fits
            } else {
                Verdict::ByValue
            };
        }
        let is_zoned_timestamp =
            |kind: &LogicalType| matches!(kind.id(), Id::TimestampTz | Id::TimestampTzNs);
        if is_zoned_timestamp(source) && is_zoned_timestamp(kind) {
            return if source.id() == kind.id() {
                Verdict::Fits
            } else {
                Verdict::ByValue
            };
        }
        let casts_implicitly = || self.casts.implicit_cast_cost(source, kind) >= 0;
        match (source.id(), kind.id()) {
            (Id::Varchar, Id::Varchar) | (Id::Double, Id::Float) => return Verdict::Fits,
            // A data frame has a BIT as its storage bytes, which the cast from BLOB would misread.
            (Id::Blob, Id::Bit) => return Verdict::Refused,
            _ => {}
        }
        // A number fits an integer or a DECIMAL when the cast into it and back gives it again,
        // whatever kind of number it was in Python: 2.0 is the integer 2, and 2.5 is none.
        if source.is_integral() && kind.is_integral() {
            return if casts_implicitly() {
                Verdict::Fits
            } else {
                Verdict::ByValue
            };
        }
        if source.id() == Id::Decimal
            && kind.id() == Id::Decimal
            && let Some(((width, scale), (to_width, to_scale))) =
                source.decimal_properties().zip(kind.decimal_properties())
        {
            let fits = scale <= to_scale && width - scale <= to_width - to_scale;
            return if fits { Verdict::Fits } else { Verdict::ByValue };
        }
        let is_number = source.is_integral() || matches!(source.id(), Id::Decimal | Id::Double | Id::Float);
        if is_number && (kind.is_integral() || kind.id() == Id::Decimal) {
            return Verdict::ByValue;
        }
        if casts_implicitly() {
            Verdict::Fits
        } else {
            Verdict::Refused
        }
    }

    /// The cast would drop a key the STRUCT has no field for, and a second key for one field. A field
    /// without a key is NULL.
    fn judge_fields(&mut self, source: &Fields, fields: &Fields) -> Verdict {
        let mut claimed = vec![false; fields.len()];
        let mut verdict = Verdict::Fits;
        for (name, from) in source {
            let Some(field) = field_named(fields, name).filter(|&field| !claimed[field]) else {
                return Verdict::Refused;
            };
            claimed[field] = true;
            verdict = verdict.and(self.judge(from, &fields[field].1));
        }
        verdict
    }

    fn fits_by_value(&mut self, value: &Value, kind: &LogicalType) -> Result<bool, Error> {
        if value.is_null() {
            return Ok(true);
        }
        let source = value.logical_type();
        let children = value.children().unwrap_or_default();
        match kind.id() {
            Id::Struct => {
                let names = source.struct_children().unwrap_or_default();
                let fields = kind.struct_children().unwrap_or_default();
                for (child, (name, _)) in children.iter().zip(names) {
                    let Some(field) = field_named(fields, name) else {
                        return Ok(false);
                    };
                    if !self.fits(child, &fields[field].1)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Id::Map => {
                let Some((key, value)) = kind.map_key_value() else {
                    return Ok(false);
                };
                for entry in children {
                    let Some([entry_key, entry_value]) = entry.children() else {
                        return Ok(false);
                    };
                    if !self.fits(entry_key, key)? || !self.fits(entry_value, value)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Id::List | Id::Array => {
                let Some(element) = kind.child_type() else {
                    return Ok(false);
                };
                for child in children {
                    if !self.fits(child, element)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => scalar_fits(value, kind),
        }
    }
}

/// Whether the type holds the value: the cast into it and back gives the value again.
fn scalar_fits(value: &Value, kind: &LogicalType) -> Result<bool, Error> {
    let source = value.logical_type();
    // Python's int is quicker to compare with the range of a type than to cast.
    if source.is_integral()
        && let Some(number) = value.as_i128()
    {
        let range = match kind.id() {
            Id::TinyInt => Some((i128::from(i8::MIN), i128::from(i8::MAX))),
            Id::SmallInt => Some((i128::from(i16::MIN), i128::from(i16::MAX))),
            Id::Integer => Some((i128::from(i32::MIN), i128::from(i32::MAX))),
            Id::BigInt => Some((i128::from(i64::MIN), i128::from(i64::MAX))),
            Id::UTinyInt => Some((0, i128::from(u8::MAX))),
            Id::USmallInt => Some((0, i128::from(u16::MAX))),
            Id::UInteger => Some((0, i128::from(u32::MAX))),
            Id::UBigInt => Some((0, i128::from(u64::MAX))),
            Id::UHugeInt => Some((0, i128::MAX)),
            _ => None,
        };
        if let Some((smallest, largest)) = range {
            return Ok((smallest..=largest).contains(&number));
        }
    }
    if matches!(source.id(), Id::Double | Id::Float) && !float_is_its_text(value, kind)? {
        return Ok(false);
    }
    Ok(cast_keeps(value, kind))
}

fn cast_keeps(value: &Value, kind: &LogicalType) -> bool {
    value
        .try_cast(kind)
        .and_then(|cast| cast.try_cast(value.logical_type()))
        .is_ok_and(|back| back.compare_not_distinct(value) == Some(Ordering::Equal))
}

/// How many digits the shortest text of a number has before its point: none for "0.1", one for
/// "2.0", 21 for "1e+20".
fn integer_digits(text: &str) -> i64 {
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let (integer, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let integer = integer.trim_start_matches('-');
    let units = integer.len() as i64 + exponent.trim_start_matches('+').parse::<i64>().unwrap_or(0);
    let digits = integer.bytes().chain(fraction.bytes());
    let zeros = digits
        .take(units.max(0) as usize)
        .take_while(|digit| *digit == b'0')
        .count();
    (units - zeros as i64).max(0)
}

/// Whether a float stands for the value it was made from. It does only when that had at most 15
/// significant digits: a data frame has a HUGEINT or a DECIMAL as a float64, already rounded when it
/// had more. And the engine's cast into a DECIMAL rounds in double precision, so it must also give
/// the value of the float's shortest text.
fn float_is_its_text(value: &Value, kind: &LogicalType) -> Result<bool, Error> {
    let Some(number) = value.as_f64().filter(|number| number.is_finite()) else {
        return Ok(false);
    };
    let text = Value::double(number).to_varchar()?;
    let scale = kind.decimal_properties().filter(|_| kind.id() == Id::Decimal);
    let digits = integer_digits(&text) + i64::from(scale.map_or(0, |(_, scale)| scale));
    if digits > EXACT_DIGITS {
        return Ok(false);
    }
    if scale.is_none() {
        return Ok(true);
    }
    let (Ok(cast), Ok(exact)) = (value.try_cast(kind), Value::varchar(&text).try_cast(kind)) else {
        return Ok(false);
    };
    Ok(cast.compare_not_distinct(&exact) == Some(Ordering::Equal))
}

/// Whether the value holds bytes where the type holds a BIT, at any depth. A data frame has a BIT as
/// its storage bytes, which no cast reads back.
pub fn holds_bit_storage(value: &Value, kind: &LogicalType) -> bool {
    if value.is_null() {
        return false;
    }
    let source = value.logical_type();
    let children = value.children().unwrap_or_default();
    match (source.id(), kind.id()) {
        (Id::Blob, Id::Bit) => true,
        (Id::Struct, Id::Struct) => {
            let names = source.struct_children().unwrap_or_default();
            let fields = kind.struct_children().unwrap_or_default();
            children.iter().zip(names).any(|(child, (name, _))| {
                field_named(fields, name).is_some_and(|field| holds_bit_storage(child, &fields[field].1))
            })
        }
        (Id::Map, Id::Map) => kind.map_key_value().is_some_and(|(key, value)| {
            children
                .iter()
                .filter_map(Value::children)
                .any(|entry| match entry {
                    [entry_key, entry_value] => {
                        holds_bit_storage(entry_key, key) || holds_bit_storage(entry_value, value)
                    }
                    _ => false,
                })
        }),
        (Id::List | Id::Array, Id::List | Id::Array) => kind
            .child_type()
            .is_some_and(|element| children.iter().any(|child| holds_bit_storage(child, element))),
        _ => false,
    }
}
