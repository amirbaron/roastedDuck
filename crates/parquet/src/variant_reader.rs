//! Convert Parquet's `value/typed_value` groups into the same column tree
//! and row-local VARIANT pools used by native storage.

use roastedduck_common::{Error, Result};
use roastedduck_storage::table::variant_column_data::from_shredded_columns;
use roastedduck_types::variant::{VariantData, unshredded_type};
use roastedduck_types::variant_value::append_value;
use roastedduck_types::{ListEntry, LogicalType, LogicalTypeId, PhysicalType, Vector};

use roastedduck_types::parquet_variant::{VariantMetadata, decode};
use roastedduck_types::variant_value::VariantValue;

/// The `value` and `typed_value` vectors of a variant group.
struct Group<'a> {
    value: &'a Vector,
    typed_value: Option<&'a Vector>,
}

/// `VariantShreddedConversion::Convert`'s lookup of a group's children by name.
fn group_of(vector: &Vector) -> Result<Group<'_>> {
    let fields = vector.logical_type().struct_children().unwrap_or_default();
    let children = vector
        .struct_children()
        .ok_or_else(|| Error::internal("variant group is not a STRUCT"))?;
    let mut value = None;
    let mut typed_value = None;
    for ((name, _), child) in fields.iter().zip(children) {
        match name.as_bytes() {
            b"value" => value = Some(child),
            b"typed_value" => typed_value = Some(child),
            other => {
                return Err(Error::invalid_input(roastedduck_common::byte_format!(
                    "Variant group can only contain 'value'/'typed_value', not: \"{other}\""
                )));
            }
        }
    }
    let value =
        value.ok_or_else(|| Error::invalid_input("Required column 'value' not found in Variant group"))?;
    Ok(Group { value, typed_value })
}

fn check_leaf(typed_value: &Vector, count: usize) -> Result<()> {
    use LogicalTypeId as L;
    let ty = typed_value.logical_type();
    let supported = match ty.id() {
        L::Boolean
        | L::TinyInt
        | L::SmallInt
        | L::Integer
        | L::BigInt
        | L::Float
        | L::Double
        | L::Date
        | L::Time
        | L::TimestampTz
        | L::TimestampTzNs
        | L::Timestamp
        | L::TimestampNs
        | L::Blob
        | L::Varchar
        | L::Uuid => true,
        L::Decimal => {
            if !matches!(
                ty.physical_type(),
                PhysicalType::Int16 | PhysicalType::Int32 | PhysicalType::Int64 | PhysicalType::Int128
            ) {
                return Err(Error::not_implemented(format!(
                    "Decimal with PhysicalType ({:?}) not implemented for shredded Variant",
                    ty.physical_type()
                )));
            }
            true
        }
        _ => false,
    };
    if !supported {
        return Err(Error::not_implemented(format!(
            "Variant shredding on type: '{ty}' is not implemented"
        )));
    }
    if ty.id() == L::Varchar {
        for row in 0..count {
            if !typed_value.is_null(row) && std::str::from_utf8(typed_value.string_bytes(row)).is_err() {
                return Err(Error::internal(
                    "Can't decode Variant string, it isn't valid UTF8",
                ));
            }
        }
    }
    Ok(())
}

/// Assemble a struct by reference. The field vectors already own their buffers.
fn structure(fields: Vec<(roastedduck_common::ByteString, Vector)>, count: usize) -> Result<Vector> {
    let ty = LogicalType::struct_type(
        fields
            .iter()
            .map(|(name, v)| (name.clone(), v.logical_type().clone()))
            .collect(),
    );
    let mut out = Vector::flat(ty, 0);
    out.resize(count);
    let children = out
        .struct_children_mut()
        .ok_or_else(|| Error::internal("missing VARIANT fields"))?;
    for (child, (_, source)) in children.iter_mut().zip(fields) {
        *child = source;
    }
    Ok(out)
}

struct Shredder {
    metadata: Vec<Option<VariantMetadata>>,
    pools: Vec<VariantData>,
}

impl Shredder {
    /// An object can have both a typed part and a binary part. For all
    /// other nodes a present typed value is the complete value.
    fn leftover(&mut self, root: usize, bytes: &[u8], object: Option<bool>) -> Result<Option<u32>> {
        let metadata = self.metadata[root].as_ref().ok_or_else(|| {
            Error::new(
                roastedduck_common::ErrorKind::DataCorruption,
                "VARIANT metadata cannot be NULL",
            )
        })?;
        let value = decode(metadata, bytes, 0)?;
        match (object, &value) {
            (Some(false), VariantValue::Object(_)) => {
                return Err(Error::invalid_input(
                    "When 'typed_value' for a shredded Object is NULL, 'value' can not contain an Object value",
                ));
            }
            (Some(true), VariantValue::Object(_)) => {}
            (Some(true), _) => {
                return Err(Error::invalid_input(
                    "Partially shredded objects have to encode Object Variants in the 'value'",
                ));
            }
            _ => {}
        }
        if value.is_null() {
            return Ok(None);
        }
        let pool = &mut self.pools[root];
        let index = u32::try_from(pool.values.len() + 1)
            .map_err(|_| Error::invalid_input("VARIANT exceeds 4 GiB"))?;
        // The decoded object already has unique, ordered keys. Append
        // directly so deep binary subtrees never re-enter a recursive visitor.
        append_value(&value, pool)?;
        Ok(Some(index))
    }

    /// Each element of a nested list uses its top-level row's dictionary
    /// and pool. A None root masks descendants of an absent parent.
    fn node(&mut self, group: &Group<'_>, roots: &[Option<usize>], object_field: bool) -> Result<Vector> {
        let count = roots.len();
        let typed = group.typed_value;
        if let Some(leaf) = typed.filter(|v| !v.logical_type().is_nested()) {
            check_leaf(leaf, count)?;
            if (0..count).all(|i| group.value.is_null(i) && (!object_field || !leaf.is_null(i))) {
                return Ok(leaf.clone());
            }
        }

        // NULL index means a VARIANT NULL, zero means a missing field.
        // Positive indices address a binary leftover in this row's pool.
        let object = typed.is_some_and(|v| v.logical_type().id() == LogicalTypeId::Struct);
        let mut indices = Vector::flat(LogicalType::UINTEGER, count);
        for (i, root) in roots.iter().enumerate() {
            let present = typed.is_some_and(|v| !v.is_null(i));
            let index = if let Some(root) = *root
                && (!present || object)
                && !group.value.is_null(i)
            {
                self.leftover(root, group.value.string_bytes(i), object.then_some(present))?
            } else {
                object_field.then_some(0)
            };
            if let Some(index) = index {
                indices.values_mut::<u32>()[i] = index;
            } else {
                indices.set_null(i);
            }
        }

        let typed = match typed {
            None => Vector::constant_null(LogicalType::INTEGER),
            Some(v) if object => {
                let children = v
                    .struct_children()
                    .ok_or_else(|| Error::internal("missing VARIANT object"))?;
                let names = v.logical_type().struct_children().unwrap_or_default();
                let active: Vec<_> = roots
                    .iter()
                    .enumerate()
                    .map(|(i, root)| root.filter(|_| !v.is_null(i)))
                    .collect();
                let mut fields = Vec::with_capacity(names.len());
                for ((name, _), field) in names.iter().zip(children) {
                    fields.push((name.clone(), self.node(&group_of(field)?, &active, true)?));
                }
                let mut result = structure(fields, count)?;
                for (i, root) in active.iter().enumerate() {
                    if root.is_none() {
                        result.set_null(i);
                    }
                }
                result
            }
            Some(v) if v.logical_type().id() == LogicalTypeId::List => {
                let (child, size) = v
                    .list_child()
                    .ok_or_else(|| Error::internal("missing VARIANT list child"))?;
                let mut active = vec![None; size];
                let entries = v.values::<ListEntry>();
                for (i, root) in roots.iter().enumerate() {
                    if !v.is_null(i) {
                        let range = entries[i].range();
                        active
                            .get_mut(range)
                            .ok_or_else(|| Error::invalid_input("Invalid VARIANT list offsets"))?
                            .fill(*root);
                    }
                }
                let elements = self.node(&group_of(child)?, &active, false)?;
                let mut result = Vector::flat(LogicalType::list(elements.logical_type().clone()), count);
                result.values_mut::<ListEntry>()[..count].copy_from_slice(&entries[..count]);
                result.set_validity(v.validity().clone());
                result.set_list_child(elements, size);
                result
            }
            Some(v) => v.clone(),
        };
        structure(
            vec![
                ("typed_value".into(), typed),
                ("untyped_value_index".into(), indices),
            ],
            count,
        )
    }
}

/// `VariantColumnReader::Convert` builds the typed tree directly from the
/// Parquet child vectors. Only leftover binary values enter a row's pool.
pub fn convert_column(
    metadata: &Vector,
    value: &Vector,
    typed_value: Option<&Vector>,
    count: usize,
    result: &mut Vector,
) -> Result<()> {
    let entries = (0..count)
        .map(|row| {
            if metadata.is_null(row) {
                Ok(None)
            } else {
                VariantMetadata::new(metadata.string_bytes(row)).map(Some)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let mut shredder = Shredder {
        metadata: entries,
        pools: (0..count).map(|_| VariantData::default()).collect(),
    };
    let roots: Vec<_> = (0..count).map(Some).collect();
    let tree = shredder.node(&Group { value, typed_value }, &roots, false)?;
    let rows: Vec<_> = shredder
        .pools
        .into_iter()
        .map(|pool| (!pool.values.is_empty()).then_some(pool))
        .collect();
    let pool = if rows.iter().all(Option::is_none) {
        Vector::constant_null(unshredded_type())
    } else {
        VariantData::write_vector(&rows, &unshredded_type())?
    };
    *result = from_shredded_columns(pool, tree, count)?;
    Ok(())
}
