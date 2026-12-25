//! JSON to VARIANT (DuckDB's `json_to_variant.hpp`, `ConvertJSONToVariant`): values are
//! written depth first; objects become OBJECTs (first key order, last value), arrays
//! ARRAYs, strings VARCHAR, unsigned integers UINT64, signed ones INT64 and other numbers
//! (bignums included) DOUBLE. A JSON `null` at the top is a NULL VARIANT.

use roastedduck_common::Result;
use roastedduck_function::cast::text_parse::TextFloat;
use roastedduck_function::cast::{BoundCastInfo, CastParameters};
use roastedduck_types::Vector;
use roastedduck_types::variant::{VariantChild, VariantLogicalType};
use roastedduck_types::variant_vector::VariantVectorBuilder;

use crate::json_common::read_document;
use crate::json_executors::{StrInput, addressable};
use crate::yyjson::{Doc, JsonArena, ValId, ValType, tag};

/// Objects of up to this many members deduplicate their keys by a linear scan.
const SCANNED_KEYS: usize = 16;

/// A value still to convert: the entry in the row's `children` and the key it is for, if it is in
/// an OBJECT or ARRAY.
struct Pending {
    child: u32,
    key: Option<u32>,
    value: ValId,
}

/// `ConvertJSON`: adds value `val` to the last row of `out`; `false` if it cannot be converted.
fn convert(doc: &Doc<'_>, val: ValId, out: &mut VariantVectorBuilder) -> Result<bool> {
    // Values can be tens of thousands of levels deep. The index of a child's value is known only
    // after the siblings before it and all their descendants.
    let mut pending = Vec::new();
    if !append_node(doc, val, out, &mut pending)? {
        return Ok(false);
    }
    while let Some(Pending { child, key, value }) = pending.pop() {
        let entry = VariantChild {
            keys_index: key,
            values_index: out.value_count()?,
        };
        out.set_child(child, entry);
        if !append_node(doc, value, out, &mut pending)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Adds one value, and its children to `pending`, the next one last.
fn append_node(
    doc: &Doc<'_>,
    val: ValId,
    out: &mut VariantVectorBuilder,
    pending: &mut Vec<Pending>,
) -> Result<bool> {
    match doc.get_type(val) {
        ValType::Null | ValType::None => out.push_scalar(VariantLogicalType::VariantNull, &[])?,
        ValType::Arr => {
            let first_child = out.push_container(VariantLogicalType::Array, doc.len(val))?;
            let first = pending.len();
            let children = (first_child..).zip(doc.arr_iter(val));
            pending.extend(children.map(|(child, value)| Pending {
                child,
                key: None,
                value,
            }));
            pending[first..].reverse();
        }
        ValType::Obj => {
            // 2.0.1 deduplicates the keys of an object: the first occurrence keeps its
            // position, the last occurrence's value wins (`key_to_entry`). Small objects
            // look their keys up by a scan, larger ones through a map.
            let length = doc.len(val);
            let mut entries: Vec<(&[u8], ValId)> = Vec::with_capacity(length);
            if length <= SCANNED_KEYS {
                for (key, child) in doc.obj_iter(val) {
                    let key = doc.str(key);
                    match entries.iter_mut().find(|(existing, _)| *existing == key) {
                        Some(entry) => entry.1 = child,
                        None => entries.push((key, child)),
                    }
                }
            } else {
                let mut key_to_entry: std::collections::HashMap<&[u8], usize> =
                    std::collections::HashMap::with_capacity(length);
                for (key, child) in doc.obj_iter(val) {
                    let key = doc.str(key);
                    match key_to_entry.entry(key) {
                        std::collections::hash_map::Entry::Occupied(entry) => {
                            entries[*entry.get()].1 = child;
                        }
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            entry.insert(entries.len());
                            entries.push((key, child));
                        }
                    }
                }
            }
            let first_child = out.push_container(VariantLogicalType::Object, entries.len())?;
            let first = pending.len();
            for (child, (key, value)) in (first_child..).zip(entries) {
                pending.push(Pending {
                    child,
                    key: Some(out.push_key(key)?),
                    value,
                });
            }
            pending[first..].reverse();
        }
        ValType::Str => out.push_string(VariantLogicalType::Varchar, doc.str(val))?,
        ValType::Bool => {
            let type_id = if doc.get_bool(val) {
                VariantLogicalType::BoolTrue
            } else {
                VariantLogicalType::BoolFalse
            };
            out.push_scalar(type_id, &[])?;
        }
        ValType::Num => match doc.tag(val) {
            tag::UINT => out.push_scalar(VariantLogicalType::Uint64, &doc.get_uint(val).to_le_bytes())?,
            tag::SINT => out.push_scalar(VariantLogicalType::Int64, &doc.get_sint(val).to_le_bytes())?,
            _ => out.push_scalar(VariantLogicalType::Double, &doc.get_real(val).to_le_bytes())?,
        },
        ValType::Raw => {
            let Some(value) = f64::parse_float_with(doc.str(val), b'.', true) else {
                return Ok(false);
            };
            out.push_scalar(VariantLogicalType::Double, &value.to_le_bytes())?;
        }
    }
    Ok(true)
}

/// The cast from JSON to VARIANT.
pub(crate) fn json_to_variant_cast() -> BoundCastInfo {
    BoundCastInfo::new(
        |source: &Vector, result: &mut Vector, count: usize, params: &mut CastParameters| {
            let rows = if source.is_constant() { count.min(1) } else { count };
            let column = addressable(source, rows);
            let input = StrInput::new(&column);
            let mut out = VariantVectorBuilder::with_capacity(rows);
            let mut arena = JsonArena::default();
            let mut success = true;
            for row in 0..rows {
                let Some(json) = input.get(row) else {
                    out.push_null();
                    continue;
                };
                arena.reset();
                let doc = read_document(&mut arena, json)?;
                let view = arena.doc();
                if view.is_null(doc.root) {
                    out.push_null();
                    continue;
                }
                out.start_row();
                if !convert(&view, doc.root, &mut out)? {
                    out.clear_row();
                    if success {
                        params.assign_error("Failed to convert JSON value to VARIANT".to_owned())?;
                        success = false;
                    }
                }
            }
            let mut out = out.finish(result.logical_type());
            if source.is_constant() {
                out.make_constant();
            }
            *result = out;
            Ok(success)
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_types::LogicalType;
    use roastedduck_types::variant_vector::VariantVectorView;

    #[test]
    fn deep_round_trip_preserves_siblings_and_last_duplicate() -> Result<()> {
        let deep = format!("{}42{}", "[".repeat(50_000), "]".repeat(50_000));
        let input = format!(r#"{{"z":false,"a":{deep},"z":true}}"#);
        let mut arena = JsonArena::default();
        let doc = read_document(&mut arena, input.as_bytes())?;
        let mut out = VariantVectorBuilder::default();
        out.start_row();
        assert!(convert(&arena.doc(), doc.root, &mut out)?);
        let vector = out.finish(&LogicalType::variant());
        let view = VariantVectorView::new(&vector)?;
        let mut output = Vec::new();
        crate::variant_to_json::write_variant(&view.row(0).unwrap(), 0, &mut output)?;
        assert_eq!(output, format!(r#"{{"a":{deep},"z":true}}"#).as_bytes());
        Ok(())
    }
}
