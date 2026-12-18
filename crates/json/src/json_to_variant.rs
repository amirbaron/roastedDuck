//! JSON to VARIANT (DuckDB's `json_to_variant.hpp`, `ConvertJSONToVariant`): values are
//! written depth first; objects become OBJECTs (first key order, last value), arrays
//! ARRAYs, strings VARCHAR, unsigned integers UINT64, signed ones INT64 and other numbers
//! (bignums included) DOUBLE. A JSON `null` at the top is a NULL VARIANT.

use roastedduck_common::{Error, Result};
use roastedduck_function::cast::text_parse::TextFloat;
use roastedduck_function::cast::{BoundCastInfo, CastParameters};
use roastedduck_types::Vector;
use roastedduck_types::variant::{
    VariantChild, VariantData, VariantEntry, VariantLogicalType, varint_encode, varint_size,
};

use crate::json_common::read_document;
use crate::json_executors::{StrInput, addressable};
use crate::yyjson::{Doc, JsonArena, ValId, ValType, tag};

/// Objects of up to this many members deduplicate their keys by a linear scan.
const SCANNED_KEYS: usize = 16;

/// `u32` of a list position.
fn index(position: usize) -> Result<u32> {
    u32::try_from(position).map_err(|_| Error::internal("VARIANT too large"))
}

/// Builds one VARIANT value (the lists of `ToVariantGlobalResultData` for one row).
#[derive(Debug, Default)]
struct VariantBuilder {
    data: VariantData,
}

impl VariantBuilder {
    /// `WriteVariantMetadata`: the value entry, with its payload at the end of the data.
    fn metadata(&mut self, type_id: VariantLogicalType) -> Result<()> {
        let byte_offset = index(self.data.data.len())?;
        self.data.values.push(VariantEntry {
            type_id: type_id as u8,
            byte_offset,
        });
        Ok(())
    }

    /// `WriteContainerData` and the reservation of the container's children (and keys).
    fn container(
        &mut self,
        count: usize,
        keys: Option<Vec<roastedduck_common::ByteString>>,
    ) -> Result<usize> {
        let children_offset = self.data.children.len();
        varint_encode(count as u64, &mut self.data.data);
        if count > 0 {
            varint_encode(children_offset as u64, &mut self.data.data);
        } else {
            // WriteContainerData reserves the children-offset width even when
            // an empty container does not write that offset. Keep it initialized.
            self.data
                .data
                .resize(self.data.data.len() + varint_size(children_offset as u64), 0);
        }
        let keys_offset = self.data.keys.len();
        let has_keys = keys.is_some();
        if let Some(keys) = keys {
            self.data.keys.extend(keys);
        }
        for i in 0..count {
            self.data.children.push(VariantChild {
                keys_index: if has_keys {
                    Some(index(keys_offset + i)?)
                } else {
                    None
                },
                values_index: 0,
            });
        }
        Ok(children_offset)
    }

    /// `ConvertJSON`: appends value `val`; `false` if it cannot be converted.
    fn convert(&mut self, doc: &Doc<'_>, val: ValId) -> Result<bool> {
        // Keep the destination slot with each pending child. Its value index
        // is known only after the preceding siblings and their descendants.
        let mut pending = Vec::new();
        if !self.append_node(doc, val, &mut pending)? {
            return Ok(false);
        }
        while let Some((slot, child)) = pending.pop() {
            self.data.children[slot].values_index = index(self.data.values.len())?;
            if !self.append_node(doc, child, &mut pending)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn append_node(&mut self, doc: &Doc<'_>, val: ValId, pending: &mut Vec<(usize, ValId)>) -> Result<bool> {
        match doc.get_type(val) {
            ValType::Null | ValType::None => self.metadata(VariantLogicalType::VariantNull)?,
            ValType::Arr => {
                self.metadata(VariantLogicalType::Array)?;
                let start = self.container(doc.len(val), None)?;
                let first = pending.len();
                pending.extend(doc.arr_iter(val).enumerate().map(|(i, child)| (start + i, child)));
                pending[first..].reverse();
            }
            ValType::Obj => {
                self.metadata(VariantLogicalType::Object)?;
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
                let keys = entries
                    .iter()
                    .map(|(key, _)| roastedduck_common::ByteString::from(*key))
                    .collect();
                let start = self.container(entries.len(), Some(keys))?;
                pending.extend(
                    entries
                        .into_iter()
                        .enumerate()
                        .rev()
                        .map(|(i, (_, child))| (start + i, child)),
                );
            }
            ValType::Str => {
                self.metadata(VariantLogicalType::Varchar)?;
                let bytes = doc.str(val);
                varint_encode(bytes.len() as u64, &mut self.data.data);
                self.data.data.extend_from_slice(bytes);
            }
            ValType::Bool => self.metadata(if doc.get_bool(val) {
                VariantLogicalType::BoolTrue
            } else {
                VariantLogicalType::BoolFalse
            })?,
            ValType::Num => match doc.tag(val) {
                tag::UINT => {
                    self.metadata(VariantLogicalType::Uint64)?;
                    self.data.data.extend_from_slice(&doc.get_uint(val).to_le_bytes());
                }
                tag::SINT => {
                    self.metadata(VariantLogicalType::Int64)?;
                    self.data.data.extend_from_slice(&doc.get_sint(val).to_le_bytes());
                }
                _ => {
                    self.metadata(VariantLogicalType::Double)?;
                    self.data.data.extend_from_slice(&doc.get_real(val).to_le_bytes());
                }
            },
            ValType::Raw => {
                let Some(value) = f64::parse_float_with(doc.str(val), b'.', true) else {
                    return Ok(false);
                };
                self.metadata(VariantLogicalType::Double)?;
                self.data.data.extend_from_slice(&value.to_le_bytes());
            }
        }
        Ok(true)
    }
}

/// The cast from JSON to VARIANT.
pub(crate) fn json_to_variant_cast() -> BoundCastInfo {
    BoundCastInfo::new(
        |source: &Vector, result: &mut Vector, count: usize, params: &mut CastParameters| {
            let rows = if source.is_constant() { count.min(1) } else { count };
            let column = addressable(source, rows);
            let input = StrInput::new(&column);
            let mut converted: Vec<Option<VariantData>> = Vec::with_capacity(rows);
            let mut arena = JsonArena::default();
            let mut success = true;
            for row in 0..rows {
                let Some(json) = input.get(row) else {
                    converted.push(None);
                    continue;
                };
                arena.reset();
                let doc = read_document(&mut arena, json)?;
                let view = arena.doc();
                if view.is_null(doc.root) {
                    converted.push(None);
                    continue;
                }
                let mut builder = VariantBuilder::default();
                if !builder.convert(&view, doc.root)? {
                    converted.push(None);
                    if success {
                        params.assign_error("Failed to convert JSON value to VARIANT".to_owned())?;
                        success = false;
                    }
                    continue;
                }
                converted.push(Some(builder.data));
            }
            let mut out = VariantData::write_vector(&converted, result.logical_type())?;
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

    #[test]
    fn deep_round_trip_preserves_siblings_and_last_duplicate() -> Result<()> {
        let deep = format!("{}42{}", "[".repeat(50_000), "]".repeat(50_000));
        let input = format!(r#"{{"z":false,"a":{deep},"z":true}}"#);
        let mut arena = JsonArena::default();
        let doc = read_document(&mut arena, input.as_bytes())?;
        let mut builder = VariantBuilder::default();
        assert!(builder.convert(&arena.doc(), doc.root)?);
        let mut output = Vec::new();
        crate::variant_to_json::write_variant(&builder.data, 0, &mut output)?;
        assert_eq!(output, format!(r#"{{"a":{deep},"z":true}}"#).as_bytes());
        Ok(())
    }
}
