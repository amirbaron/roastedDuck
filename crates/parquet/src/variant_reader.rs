//! Reading Parquet's VARIANT columns: `metadata` dictionaries with `value`/`typed_value` groups,
//! which nest in shredded columns.

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_types::parquet_variant::{ValueDecoder, VariantMetadata, for_each_field, is_null, is_object};
use roastedduck_types::variant_shredding::{Leftover, Leftovers, Level, typed_struct, unshred};
use roastedduck_types::variant_vector::VariantVectorBuilder;
use roastedduck_types::{
    LogicalType, LogicalTypeId, MergedVariants, Sel, StringT, TypedVariants, Unified, Vector, VectorKind,
};

/// The strings of a VARCHAR or BLOB vector.
#[derive(Clone, Copy)]
struct Strings<'a> {
    vector: &'a Vector,
    values: Unified<'a, StringT>,
}

impl<'a> Strings<'a> {
    fn new(vector: &'a Vector) -> Self {
        Self {
            vector,
            values: vector.unified(),
        }
    }

    /// The string of row `row`; `None` for NULL.
    #[inline]
    fn get(&self, row: usize) -> Option<&'a [u8]> {
        let slot = self.values.slot(row);
        let is_valid = self.values.validity.is_valid(slot);
        is_valid.then(|| self.vector.string_value(&self.values.values[slot]))
    }

    /// Whether the first `count` rows are NULL.
    fn are_null(&self, count: usize) -> bool {
        matches!(self.values.sel, Sel::Identity) && self.values.validity.count_valid(0..count) == 0
    }
}

/// The `value` and `typed_value` vectors of a variant group.
struct Group<'a> {
    value: Strings<'a>,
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
    Ok(Group {
        value: Strings::new(value),
        typed_value,
    })
}

/// Whether typed values of type `ty` stand for VARIANTs (`ShreddedLeafTypeId`).
fn is_supported_leaf(ty: &LogicalType) -> bool {
    use LogicalTypeId as L;
    matches!(
        ty.id(),
        L::Boolean
            | L::TinyInt
            | L::SmallInt
            | L::Integer
            | L::BigInt
            | L::Float
            | L::Double
            | L::Decimal
            | L::Date
            | L::Time
            | L::TimestampTz
            | L::TimestampTzNs
            | L::Timestamp
            | L::TimestampNs
            | L::Blob
            | L::Varchar
            | L::Uuid
    )
}

/// Checks the strings of a typed column of `count` rows.
fn check_strings(typed_value: &Vector, count: usize) -> Result<()> {
    if typed_value.logical_type().id() != LogicalTypeId::Varchar {
        return Ok(());
    }
    let strings = Strings::new(typed_value);
    let is_valid = |bytes: &[u8]| bytes.is_ascii() || std::str::from_utf8(bytes).is_ok();
    if (0..count).filter_map(|row| strings.get(row)).all(is_valid) {
        Ok(())
    } else {
        Err(Error::internal(
            "Can't decode Variant string, it isn't valid UTF8",
        ))
    }
}

/// What a level of the shredded tree says about its `value` column.
struct BinaryColumn<'a> {
    values: Strings<'a>,
    /// Whether the level holds a field of an OBJECT, which can be missing.
    is_field: bool,
    /// Whether the typed values of the level are OBJECTs, of which a binary value may have more
    /// fields.
    is_object: bool,
}

/// The binary values of a VARIANT column, with the key dictionary of each row.
struct BinaryValues<'a> {
    metadata: Vec<Option<VariantMetadata<'a>>>,
    decoder: ValueDecoder<'a>,
}

impl<'a> BinaryValues<'a> {
    fn metadata(&self, row: usize) -> Result<&VariantMetadata<'a>> {
        self.metadata[row].as_ref().ok_or_else(|| {
            Error::new(
                roastedduck_common::ErrorKind::DataCorruption,
                "VARIANT metadata cannot be NULL",
            )
        })
    }
}

impl<'a> Leftovers<'a> for BinaryValues<'a> {
    type Column = BinaryColumn<'a>;
    /// A buffer and the offset of the value in it.
    type Value = (&'a [u8], usize);

    fn find(&self, column: &BinaryColumn<'a>, row: usize, slot: usize) -> Result<Leftover<Self::Value>> {
        let Some(value) = column.values.get(slot) else {
            return Ok(if column.is_field {
                Leftover::Missing
            } else {
                Leftover::Null
            });
        };
        self.metadata(row)?;
        if column.is_object && is_object(value)? {
            return Err(Error::invalid_input(
                "When 'typed_value' for a shredded Object is NULL, 'value' can not contain an Object value",
            ));
        }
        Ok(if is_null(value) {
            Leftover::Null
        } else {
            Leftover::Value((value, 0))
        })
    }

    fn for_each_field(
        &self,
        column: &BinaryColumn<'a>,
        row: usize,
        slot: usize,
        mut field: impl FnMut(&'a [u8], Self::Value),
    ) -> Result<()> {
        let Some(value) = column.values.get(slot) else {
            return Ok(());
        };
        let metadata = self.metadata(row)?;
        if !is_object(value)? {
            return Err(Error::invalid_input(
                "Partially shredded objects have to encode Object Variants in the 'value'",
            ));
        }
        for_each_field(metadata, value, |key, offset| field(key, (value, offset)))
    }

    fn write(
        &mut self,
        row: usize,
        (value, offset): Self::Value,
        out: &mut VariantVectorBuilder,
    ) -> Result<()> {
        let metadata = *self.metadata(row)?;
        self.decoder.decode(&metadata, value, offset, out)
    }
}

/// The level of the shredded tree that `group`, of `count` rows in the slots `rows`, holds.
fn level_of<'a>(
    group: &Group<'a>,
    rows: Sel<'a>,
    count: usize,
    is_field: bool,
) -> Result<Level<'a, BinaryColumn<'a>>> {
    let mut typed = group.typed_value;
    if let Some(leaf) = typed.filter(|typed| !typed.logical_type().is_nested()) {
        let ty = leaf.logical_type();
        if is_supported_leaf(ty) {
            check_strings(leaf, count)?;
        } else if (0..count).all(|row| leaf.is_null(row)) {
            // Writers make such columns of values that do not have the type, too.
            typed = None;
        } else {
            return Err(Error::not_implemented(format!(
                "Variant shredding on type: '{ty}' is not implemented"
            )));
        }
    }
    let is_object = typed.is_some_and(|typed| typed.logical_type().id() == LogicalTypeId::Struct);
    let column = BinaryColumn {
        values: group.value,
        is_field,
        is_object,
    };
    Level::new(rows, typed, Some(column), |child| {
        let count = typed.and_then(Vector::list_child).map_or(count, |(_, size)| size);
        level_of(&group_of(child)?, child.sel(), count, is_object)
    })
}

/// The typed vector, of scalars or STRUCTs, that `group` stands for if the values of its rows
/// `rows`, of `count`, all are typed or VARIANT nulls and no field is missing.
fn typed_values(group: &Group<'_>, rows: &[u32], count: usize, is_field: bool) -> Result<Option<Vector>> {
    let Some(typed) = group.typed_value else {
        return Ok(None);
    };
    let is_flat = |vector: &Vector| vector.kind() == VectorKind::Flat;
    let is_typed = |&row: &u32| {
        let row = row as usize;
        match group.value.get(row) {
            Some(value) => typed.is_null(row) && is_null(value),
            None => !is_field || !typed.is_null(row),
        }
    };
    // Mostly there are no binary values at all.
    let is_all_typed =
        group.value.are_null(count) && (!is_field || is_flat(typed) && typed.validity().is_all_valid());
    if !is_all_typed && !rows.iter().all(is_typed) {
        return Ok(None);
    }
    if !typed.logical_type().is_nested() {
        if !is_supported_leaf(typed.logical_type()) {
            return Ok(None);
        }
        check_strings(typed, count)?;
        return Ok(Some(typed.clone()));
    }
    let (Some(names), Some(fields)) = (typed.logical_type().struct_children(), typed.struct_children())
    else {
        return Ok(None);
    };
    if !is_flat(typed) || !fields.iter().all(is_flat) {
        return Ok(None);
    }
    let present: Vec<u32> = rows
        .iter()
        .copied()
        .filter(|&row| !typed.is_null(row as usize))
        .collect();
    let mut columns = Vec::with_capacity(fields.len());
    for field in fields {
        let Some(column) = typed_values(&group_of(field)?, &present, count, true)? else {
            return Ok(None);
        };
        columns.push(column);
    }
    let names = names.iter().map(|(name, _)| name);
    Ok(typed_struct(names, columns, typed.validity(), count))
}

/// `VariantColumnReader::Convert`: the VARIANTs of `count` rows. Typed values are kept as they
/// are if there are no others.
pub fn convert_column(
    metadata: &Vector,
    value: &Vector,
    typed_value: Option<&Vector>,
    count: usize,
    result: &mut Vector,
) -> Result<()> {
    let mut dictionaries: Vec<Option<VariantMetadata<'_>>> = Vec::with_capacity(count);
    let mut last: Option<(&[u8], VariantMetadata<'_>)> = None;
    let metadata = Strings::new(metadata);
    for row in 0..count {
        let Some(bytes) = metadata.get(row) else {
            dictionaries.push(None);
            continue;
        };
        // Rows often have the same keys.
        let dictionary = match last {
            Some((last_bytes, dictionary)) if last_bytes == bytes => dictionary,
            _ => VariantMetadata::new(bytes)?,
        };
        last = Some((bytes, dictionary));
        dictionaries.push(Some(dictionary));
    }
    let group = Group {
        value: Strings::new(value),
        typed_value,
    };
    if dictionaries.iter().all(Option::is_some) {
        let rows: Vec<u32> = (0..count as u32).collect();
        if let Some(values) = typed_values(&group, &rows, count, false)? {
            *result = Vector::shredded(Arc::new(TypedVariants::new(values, count)?));
            return Ok(());
        }
    }
    let root = level_of(&group, Sel::Identity, count, false)?;
    let values = BinaryValues {
        metadata: dictionaries,
        decoder: ValueDecoder::default(),
    };
    let merged = unshred(&root, values, count, |_| false, &LogicalType::variant())?;
    *result = Vector::shredded(Arc::new(MergedVariants::new(merged)));
    Ok(())
}
