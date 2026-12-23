//! The text of nested VARIANT values, written without converting them to SQL values.

use std::collections::HashSet;

use roastedduck_common::Result;

use crate::format::{self, NestedQuoting, write_nested_string};
use crate::variant::{VariantAccess, VariantLogicalType as V};
use crate::{Date, Time, Timestamp};

/// Appends the text that the OBJECT or ARRAY `value_index` has as the SQL value it converts to
/// ([`VariantAccess::to_sql_value`]): `{'a': 1, 'b': [x, NULL]}`.
///
/// Returns `false`, with part of the text written, if only the casts of that SQL value can tell
/// the text: for types whose text depends on settings, and for OBJECTs that are not plain
/// STRUCTs.
pub fn write_nested_text(data: &impl VariantAccess, value_index: u32, out: &mut Vec<u8>) -> Result<bool> {
    TextWriter {
        data,
        out,
        has_distinct_keys: false,
    }
    .write_nested(value_index)
}

struct TextWriter<'a, D> {
    data: &'a D,
    out: &'a mut Vec<u8>,
    /// Whether it is known that no two keys of the VARIANT are equal if case is ignored.
    has_distinct_keys: bool,
}

impl<D: VariantAccess> TextWriter<'_, D> {
    fn write_nested(&mut self, value_index: u32) -> Result<bool> {
        let data = self.data;
        let nested = data.nested(value_index)?;
        if data.type_id(value_index)? == V::Array {
            self.out.push(b'[');
            for index in 0..nested.child_count {
                let child = data.child(nested, index)?.values_index;
                if index > 0 {
                    self.out.extend_from_slice(b", ");
                } else if nested.child_count > 1 && !self.has_text_of_elements(child)? {
                    return Ok(false);
                }
                if !self.write_element(child)? {
                    return Ok(false);
                }
            }
            self.out.push(b']');
            return Ok(true);
        }
        let children = data.sorted_object_children(nested)?;
        let keys = children
            .iter()
            .map(|&child| data.child_key(child))
            .collect::<Result<Vec<_>>>()?;
        // An OBJECT with nothing but an empty key converts to a MAP, and a STRUCT cannot have
        // names that only differ by case.
        if keys == [b""] || !self.has_distinct_keys && has_equal_names(&keys) {
            return Ok(false);
        }
        self.out.push(b'{');
        for (index, (key, child)) in keys.iter().zip(&children).enumerate() {
            if index > 0 {
                self.out.extend_from_slice(b", ");
            }
            write_nested_string(key, NestedQuoting::Key, self.out);
            self.out.extend_from_slice(b": ");
            if !self.write_element(child.values_index)? {
                return Ok(false);
            }
        }
        self.out.push(b'}');
        Ok(true)
    }

    /// Whether the elements of an ARRAY that begins with `first` are written like they would be
    /// on their own. Elements with the same STRUCT type take the names of the first one, which
    /// can differ by case.
    fn has_text_of_elements(&mut self, first: u32) -> Result<bool> {
        if !self.has_distinct_keys && matches!(self.data.type_id(first)?, V::Object | V::Array) {
            let keys = (0..self.data.key_count())
                .map(|index| self.data.key(index))
                .collect::<Result<Vec<_>>>()?;
            self.has_distinct_keys = !has_equal_names(&keys);
            return Ok(self.has_distinct_keys);
        }
        Ok(true)
    }

    /// Appends a value inside of an OBJECT or ARRAY: scalars are quoted if their text needs it.
    fn write_element(&mut self, value_index: u32) -> Result<bool> {
        let data = self.data;
        let out = &mut *self.out;
        let type_id = data.type_id(value_index)?;
        match type_id {
            V::Object | V::Array => return self.write_nested(value_index),
            V::VariantNull => out.extend_from_slice(b"NULL"),
            V::BoolTrue => out.extend_from_slice(b"true"),
            V::BoolFalse => out.extend_from_slice(b"false"),
            V::Int8 => format::write_i64(i8::from_le_bytes(data.fixed(value_index)?).into(), out),
            V::Int16 => format::write_i64(i16::from_le_bytes(data.fixed(value_index)?).into(), out),
            V::Int32 => format::write_i64(i32::from_le_bytes(data.fixed(value_index)?).into(), out),
            V::Int64 => format::write_i64(i64::from_le_bytes(data.fixed(value_index)?), out),
            V::Int128 => format::write_i128(i128::from_le_bytes(data.fixed(value_index)?), out),
            V::Uint8 => format::write_u64(u8::from_le_bytes(data.fixed(value_index)?).into(), out),
            V::Uint16 => format::write_u64(u16::from_le_bytes(data.fixed(value_index)?).into(), out),
            V::Uint32 => format::write_u64(u32::from_le_bytes(data.fixed(value_index)?).into(), out),
            V::Uint64 => format::write_u64(u64::from_le_bytes(data.fixed(value_index)?), out),
            V::Uint128 => format::write_u128(u128::from_le_bytes(data.fixed(value_index)?), out),
            V::Varchar => write_nested_string(data.string(value_index)?, NestedQuoting::Value, out),
            _ => {
                let mut text = Vec::with_capacity(32);
                match type_id {
                    V::Float => format::write_f32(f32::from_le_bytes(data.fixed(value_index)?), &mut text),
                    V::Double => format::write_f64(f64::from_le_bytes(data.fixed(value_index)?), &mut text),
                    V::Decimal => {
                        let (width, scale, unscaled) = data.decimal(value_index)?;
                        let (Ok(width), Ok(scale)) = (u8::try_from(width), u8::try_from(scale)) else {
                            return Ok(false);
                        };
                        format::write_decimal(unscaled, width, scale, &mut text);
                    }
                    V::Date => Date(i32::from_le_bytes(data.fixed(value_index)?)).write_to(&mut text),
                    V::TimeMicros => {
                        Time(i64::from_le_bytes(data.fixed(value_index)?)).write_to(&mut text)?;
                    }
                    V::TimestampMicros => {
                        Timestamp(i64::from_le_bytes(data.fixed(value_index)?)).write_to(&mut text)?;
                    }
                    _ => return Ok(false),
                }
                write_nested_string(&text, NestedQuoting::Value, out);
            }
        }
        Ok(true)
    }
}

/// Whether two of `names` are equal if case is ignored.
fn has_equal_names(names: &[&[u8]]) -> bool {
    if names.len() <= 16 {
        return names.iter().enumerate().any(|(index, name)| {
            names[..index]
                .iter()
                .any(|other| other.eq_ignore_ascii_case(name))
        });
    }
    let mut seen = HashSet::with_capacity(names.len());
    !names.iter().all(|name| seen.insert(name.to_ascii_lowercase()))
}
