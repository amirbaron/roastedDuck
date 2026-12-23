//! VARIANTs in canonical form (`function/variant/variant_normalize.cpp`).

use roastedduck_common::{Error, Result};

use crate::variant::{VariantAccess, VariantChild, VariantLogicalType, VariantNested};
use crate::variant_vector::VariantVectorBuilder;
use crate::{LogicalType, Vector};

/// Builds a VARIANT vector of values copied from other VARIANTs in canonical form (DuckDB's
/// `VariantNormalizer` with its `VariantNormalizerState`): values in visit order, OBJECT
/// fields sorted by key, no unused data.
#[derive(Debug)]
pub struct VariantNormalizer {
    builder: VariantVectorBuilder,
    /// The children still to copy, the next one last: their entries in the children of the row,
    /// their keys there and their values in the source.
    pending: Vec<(u32, VariantChild)>,
    /// The sorted fields of the OBJECT being added.
    fields: Vec<VariantChild>,
}

impl VariantNormalizer {
    /// A normalizer for about `rows` rows.
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            builder: VariantVectorBuilder::with_capacity(rows),
            pending: Vec::new(),
            fields: Vec::new(),
        }
    }

    /// Begins a row, which ends the one before it.
    pub fn start_row(&mut self) {
        self.builder.start_row();
    }

    /// Adds a NULL row.
    pub fn push_null(&mut self) {
        self.builder.push_null();
    }

    /// The number of values of the last row (`values_size`).
    pub fn value_count(&self) -> Result<u32> {
        self.builder.value_count()
    }

    /// The rows as a flat vector of type `ty`, a VARIANT or its unshredded STRUCT.
    pub fn finish(self, ty: &LogicalType) -> Vector {
        self.builder.finish(ty)
    }

    /// Adds value `value_index` of `source` and its children to the last row
    /// (`VariantVisitor<VariantNormalizer>::Visit`).
    pub fn visit(&mut self, source: &impl VariantAccess, value_index: u32) -> Result<()> {
        self.add(source, value_index)?;
        self.visit_children(source)
    }

    /// Adds the OBJECT value `value_index` of `source` with only its children at
    /// `positions` (the `VisitObject` of `ShredVariantData`, for the fields of a
    /// partially shredded OBJECT that are not shredded).
    pub fn visit_object_fields(
        &mut self,
        source: &impl VariantAccess,
        value_index: u32,
        positions: &[u32],
    ) -> Result<()> {
        let nested = source.nested(value_index)?;
        self.add_object(source, nested, positions.iter().copied(), 0)?;
        self.visit_children(source)
    }

    /// Adds the pending children and everything in them, depth first. There is no call per level:
    /// a value can be tens of thousands of levels deep.
    fn visit_children(&mut self, source: &impl VariantAccess) -> Result<()> {
        let mut remaining = source.value_count();
        while let Some((entry, child)) = self.pending.pop() {
            remaining = remaining
                .checked_sub(1)
                .ok_or_else(|| Error::invalid_input("Cyclic VARIANT data"))?;
            let values_index = self.builder.value_count()?;
            let keys_index = child.keys_index;
            self.builder.set_child(
                entry,
                VariantChild {
                    keys_index,
                    values_index,
                },
            );
            self.add(source, child.values_index)?;
        }
        Ok(())
    }

    /// Adds value `value_index` of `source`, whose children become pending.
    fn add(&mut self, source: &impl VariantAccess, value_index: u32) -> Result<()> {
        let type_id = source.type_id(value_index)?;
        match type_id {
            VariantLogicalType::Array => {
                let nested = source.nested(value_index)?;
                // Every child must exist before room is made for it.
                if nested.child_count > 0 {
                    source.child(nested, nested.child_count - 1)?;
                }
                let first = self
                    .builder
                    .push_container(type_id, nested.child_count as usize)?;
                for index in (0..nested.child_count).rev() {
                    let child = VariantChild {
                        keys_index: None,
                        values_index: source.child(nested, index)?.values_index,
                    };
                    self.pending.push((first + index, child));
                }
                Ok(())
            }
            VariantLogicalType::Object => {
                let nested = source.nested(value_index)?;
                self.add_object(source, nested, 0..nested.child_count, nested.child_count as usize)
            }
            _ => self
                .builder
                .push_scalar(type_id, source.raw_payload(value_index)?),
        }
    }

    /// Adds an OBJECT with the children at `positions` of the OBJECT `nested`, sorted by key; the
    /// first of equal keys wins. The OBJECT has at least `reserved` children, of which those
    /// without a field are empty.
    fn add_object(
        &mut self,
        source: &impl VariantAccess,
        nested: VariantNested,
        positions: impl Iterator<Item = u32>,
        reserved: usize,
    ) -> Result<()> {
        self.fields.clear();
        source.push_sorted_object_children(nested, positions, &mut self.fields)?;
        // Every key was read above.
        self.fields.dedup_by_key(|child| source.child_key(*child).ok());

        let reserved = reserved.max(self.fields.len());
        let first_child = self
            .builder
            .push_container(VariantLogicalType::Object, reserved)?;
        let first_key = self.builder.push_empty_keys(reserved)?;
        for (slot, &field) in (0..).zip(&self.fields) {
            self.builder.set_key(first_key + slot, source.child_key(field)?);
            let child = VariantChild {
                keys_index: Some(first_key + slot),
                values_index: field.values_index,
            };
            self.pending.push((first_child + slot, child));
        }
        let added = self.pending.len() - self.fields.len();
        self.pending[added..].reverse();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;
    use crate::variant::{VariantData, encode_value};

    fn data(value: &Value) -> VariantData {
        VariantData::from_value(&encode_value(value).unwrap().unwrap())
            .unwrap()
            .unwrap()
    }

    /// `rows` in canonical form.
    fn normalized(rows: &[Option<VariantData>]) -> Vec<Option<VariantData>> {
        let mut normalizer = VariantNormalizer::with_capacity(rows.len());
        for row in rows {
            match row {
                Some(row) => {
                    normalizer.start_row();
                    normalizer.visit(row, 0).unwrap();
                }
                None => normalizer.push_null(),
            }
        }
        let vector = normalizer.finish(&LogicalType::variant());
        (0..rows.len())
            .map(|row| VariantData::from_vector(&vector, row).unwrap())
            .collect()
    }

    #[test]
    fn sorts_the_fields_of_objects() {
        let object = data(&Value::struct_value(vec![
            ("b".into(), Value::integer(1)),
            (
                "a".into(),
                Value::list(LogicalType::INTEGER, vec![Value::integer(7)]),
            ),
        ]));
        let rows = normalized(&[Some(object.clone()), None, Some(object)]);
        assert!(rows[1].is_none());
        assert_eq!(rows[0], rows[2]);
        let first = rows[0].as_ref().unwrap();
        assert_eq!(first.keys, ["a", "b"]);
        assert_eq!(first.type_name(0).unwrap(), "OBJECT(a, b)");
        assert_eq!(first.type_id(1).unwrap(), VariantLogicalType::Array);
    }

    #[test]
    fn the_first_of_equal_keys_wins() {
        let mut object = data(&Value::struct_value(vec![
            ("a".into(), Value::integer(1)),
            ("b".into(), Value::integer(2)),
        ]));
        object.keys[1] = "a".into();
        let rows = normalized(&[Some(object)]);
        let first = rows[0].as_ref().unwrap();
        assert_eq!(first.keys, ["a", ""]);
        assert_eq!(first.children.len(), 2);
        assert_eq!(first.children[1], VariantChild::default());
        assert_eq!(first.values.len(), 2);
    }
}
