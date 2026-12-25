//! Reading shredded VARIANTs (DuckDB's `VariantIterator` and `UnshredVariantData`).
//!
//! Shredded VARIANTs are a tree of typed columns. A [`Level`] of the tree has the values of one
//! place in the VARIANTs, the root, a field or the elements of an ARRAY, and next to them says
//! where the values are that do not have the type of the column: the [`Leftovers`], which native
//! storage and Parquet files keep in different forms.

use roastedduck_common::{ByteString, Error, Result};

use crate::variant::{VariantAccess, VariantChild, VariantLogicalType as V};
use crate::variant_vector::{VariantRow, VariantVectorBuilder, VariantVectorView};
use crate::{
    ListEntry, LogicalType, LogicalTypeId, PhysicalType, Sel, StringT, Unified, ValidityMask, Vector,
    VectorKind,
};

/// The value of a [`Level`] that has no typed value for it.
#[derive(Clone, Copy, Debug)]
pub enum Leftover<T> {
    /// The OBJECT does not have the field.
    Missing,
    /// A VARIANT null.
    Null,
    /// The value with this place in the leftovers of its row.
    Value(T),
}

/// The values of shredded VARIANTs that are not in typed columns.
pub trait Leftovers<'a> {
    /// What a [`Level`] says about its leftovers.
    type Column;
    /// The place of a value in the leftovers of its row.
    type Value: Copy;

    /// The value of `row` at slot `slot` of a level without a typed value there.
    fn find(&self, column: &Self::Column, row: usize, slot: usize) -> Result<Leftover<Self::Value>>;

    /// Calls `field` with the fields that the typed OBJECT at slot `slot` of a level has besides
    /// its typed ones, sorted by key.
    fn for_each_field(
        &self,
        column: &Self::Column,
        row: usize,
        slot: usize,
        field: impl FnMut(&'a [u8], Self::Value),
    ) -> Result<()>;

    /// Adds a value and all values in it to the last row of `out`.
    fn write(&mut self, row: usize, value: Self::Value, out: &mut VariantVectorBuilder) -> Result<()>;
}

/// One level of shredded VARIANTs (`VariantShreddedNode`); `C` is the [`Leftovers::Column`].
#[derive(Debug)]
pub struct Level<'a, C> {
    /// The slots in `typed` and `leftovers` of the rows.
    rows: Sel<'a>,
    typed: Option<TypedColumn<'a, C>>,
    /// Without any, a value that is not typed is a VARIANT null.
    leftovers: Option<C>,
}

#[derive(Debug)]
struct TypedColumn<'a, C> {
    sel: Sel<'a>,
    validity: &'a ValidityMask,
    values: TypedValues<'a, C>,
}

#[derive(Debug)]
enum TypedValues<'a, C> {
    Scalar(Scalars<'a>),
    /// The fields, sorted by key.
    Object(Vec<(&'a [u8], Level<'a, C>)>),
    Array {
        entries: &'a [ListEntry],
        /// The number of elements of all rows.
        count: usize,
        elements: Box<Level<'a, C>>,
    },
}

impl<'a, C> Level<'a, C> {
    /// The level with the rows `rows` of `typed`, a scalar, STRUCT or LIST vector, whose fields
    /// and elements `child` makes levels of.
    pub fn new(
        rows: Sel<'a>,
        typed: Option<&'a Vector>,
        leftovers: Option<C>,
        mut child: impl FnMut(&'a Vector) -> Result<Self>,
    ) -> Result<Self> {
        let typed = typed
            .map(|typed| {
                let values = match typed.logical_type().id() {
                    LogicalTypeId::Struct => {
                        let names = typed.logical_type().struct_children().unwrap_or_default();
                        let vectors = typed.struct_children().unwrap_or_default();
                        let mut fields = names
                            .iter()
                            .zip(vectors)
                            .map(|((name, _), vector)| Ok((name.as_bytes(), child(vector)?)))
                            .collect::<Result<Vec<_>>>()?;
                        fields.sort_by_key(|&(name, _)| name);
                        TypedValues::Object(fields)
                    }
                    LogicalTypeId::List => {
                        let (elements, count) = typed
                            .list_child()
                            .ok_or_else(|| Error::internal("shredded ARRAY without its elements"))?;
                        TypedValues::Array {
                            entries: typed.values(),
                            count,
                            elements: Box::new(child(elements)?),
                        }
                    }
                    _ => TypedValues::Scalar(Scalars::new(typed)?),
                };
                Ok::<_, Error>(TypedColumn {
                    sel: typed.sel(),
                    validity: typed.validity(),
                    values,
                })
            })
            .transpose()?;
        Ok(Self {
            rows,
            typed,
            leftovers,
        })
    }

    /// The value that `row` has at index `index` of the level (`ResolveShredded`).
    fn find<'l, L: Leftovers<'a, Column = C>>(
        &'l self,
        leftovers: &L,
        row: usize,
        index: usize,
    ) -> Result<Found<'l, 'a, C, L::Value>> {
        let slot = self.rows.slot(index);
        if let Some(typed) = &self.typed {
            let typed_slot = typed.sel.slot(slot);
            if typed.validity.is_valid(typed_slot) {
                return Ok(Found::Typed {
                    level: self,
                    values: &typed.values,
                    typed_slot,
                    slot,
                });
            }
        }
        let Some(column) = &self.leftovers else {
            return Ok(Found::Leftover(Leftover::Null));
        };
        Ok(Found::Leftover(leftovers.find(column, row, slot)?))
    }
}

/// Where the value of a [`Level`] is.
enum Found<'l, 'a, C, T> {
    Typed {
        level: &'l Level<'a, C>,
        values: &'l TypedValues<'a, C>,
        /// Its slot in `values`.
        typed_slot: usize,
        /// Its slot in the leftovers of `level`.
        slot: usize,
    },
    Leftover(Leftover<T>),
}

/// Puts VARIANTs back together, value by value in the order in which `VariantBuilder` visits
/// them: depth first, with OBJECTs sorted by key.
struct Unshredder<'l, 'a, L: Leftovers<'a>> {
    leftovers: L,
    out: VariantVectorBuilder,
    /// The fields of the OBJECTs being written, the innermost one last.
    fields: Vec<(&'a [u8], Found<'l, 'a, L::Column, L::Value>)>,
}

impl<'l, 'a, L: Leftovers<'a>> Unshredder<'l, 'a, L> {
    /// Adds a value to the last row, which is row `row` of the source.
    fn write(&mut self, row: usize, found: Found<'l, 'a, L::Column, L::Value>) -> Result<()> {
        let (level, values, typed_slot, slot) = match found {
            Found::Typed {
                level,
                values,
                typed_slot,
                slot,
            } => (level, values, typed_slot, slot),
            Found::Leftover(Leftover::Value(value)) => {
                return self.leftovers.write(row, value, &mut self.out);
            }
            // An ARRAY element cannot be missing.
            Found::Leftover(Leftover::Missing | Leftover::Null) => {
                return self.out.push_scalar(V::VariantNull, &[]);
            }
        };
        match values {
            TypedValues::Scalar(scalars) => scalars.write(typed_slot, &mut self.out),
            TypedValues::Object(fields) => {
                self.write_object(row, fields, typed_slot, level.leftovers.as_ref(), slot)
            }
            TypedValues::Array {
                entries,
                count,
                elements,
            } => {
                let range = entries[typed_slot].range();
                if range.end > *count {
                    return Err(Error::invalid_input("Invalid VARIANT list offsets"));
                }
                let first_child = self.out.push_container(V::Array, range.len())?;
                for (entry, element) in (first_child..).zip(range) {
                    self.set_child(entry, None)?;
                    let found = elements.find(&self.leftovers, row, element)?;
                    self.write(row, found)?;
                }
                Ok(())
            }
        }
    }

    /// Adds an OBJECT (`VariantObjectIterator`): the typed `fields` it has, and those among the
    /// leftovers with other keys.
    fn write_object(
        &mut self,
        row: usize,
        fields: &'l [(&'a [u8], Level<'a, L::Column>)],
        typed_slot: usize,
        leftovers: Option<&L::Column>,
        slot: usize,
    ) -> Result<()> {
        let first = self.fields.len();
        for (key, field) in fields {
            let found = field.find(&self.leftovers, row, typed_slot)?;
            if !matches!(found, Found::Leftover(Leftover::Missing)) {
                self.fields.push((key, found));
            }
        }
        if let Some(column) = leftovers {
            let typed_end = self.fields.len();
            self.leftovers.for_each_field(column, row, slot, |key, value| {
                self.fields
                    .push((key, Found::Leftover(Leftover::Value(value))));
            })?;
            if self.fields.len() > typed_end {
                self.fields[first..].sort_by_key(|&(key, _)| key);
                // The first of equal keys, the typed one, wins.
                if self.fields[first..].windows(2).any(|pair| pair[0].0 == pair[1].0) {
                    let mut fields = self.fields.split_off(first);
                    fields.dedup_by_key(|&mut (key, _)| key);
                    self.fields.extend(fields);
                }
            }
        }
        let first_child = self
            .out
            .push_container(V::Object, self.fields.len() - first)?;
        // The fields of OBJECTs in this one come and go after its own.
        let end = self.fields.len();
        for (entry, field) in (first_child..).zip(first..end) {
            let null = Found::Leftover(Leftover::Null);
            let (key, found) = std::mem::replace(&mut self.fields[field], (&[], null));
            self.set_child(entry, Some(key))?;
            self.write(row, found)?;
        }
        self.fields.truncate(first);
        Ok(())
    }

    /// Makes child `entry` of the last row point at the value added next.
    fn set_child(&mut self, entry: u32, key: Option<&[u8]>) -> Result<()> {
        let keys_index = key.map(|key| self.out.push_key(key)).transpose()?;
        let values_index = self.out.value_count()?;
        self.out.set_child(
            entry,
            VariantChild {
                keys_index,
                values_index,
            },
        );
        Ok(())
    }
}

/// The VARIANTs of type `ty` that the level `root` and its `leftovers` hold for the rows
/// `0..count`. A VARIANT null is a NULL row, and so are the rows for which `is_null`.
pub fn unshred<'a, L: Leftovers<'a>>(
    root: &Level<'a, L::Column>,
    leftovers: L,
    count: usize,
    is_null: impl Fn(usize) -> bool,
    ty: &LogicalType,
) -> Result<Vector> {
    let mut unshredder = Unshredder {
        leftovers,
        out: VariantVectorBuilder::with_capacity(count),
        fields: Vec::new(),
    };
    for row in 0..count {
        if !is_null(row) {
            let found = root.find(&unshredder.leftovers, row, row)?;
            if !matches!(found, Found::Leftover(Leftover::Missing | Leftover::Null)) {
                unshredder.out.start_row();
                unshredder.write(row, found)?;
                continue;
            }
        }
        unshredder.out.push_null();
    }
    Ok(unshredder.out.finish(ty))
}

/// The values of a typed column of scalars, stored as a VARIANT stores them.
#[derive(Clone, Copy, Debug)]
enum Scalars<'a> {
    Boolean(&'a [bool]),
    /// Values of `width` bytes.
    Fixed {
        type_id: V,
        width: usize,
        bytes: &'a [u8],
    },
    /// Unscaled values of `size` bytes.
    Decimal {
        width: u8,
        scale: u8,
        size: usize,
        bytes: &'a [u8],
    },
    Strings {
        type_id: V,
        values: &'a [StringT],
        vector: &'a Vector,
    },
}

impl<'a> Scalars<'a> {
    fn new(vector: &'a Vector) -> Result<Self> {
        let ty = vector.logical_type();
        let type_id = V::of_scalar(ty).ok_or_else(|| {
            Error::internal(format!(
                "Encountered unrecognized LogicalType in VariantValue::ConvertValue: {ty}"
            ))
        })?;
        let physical = ty.physical_type();
        Ok(match type_id {
            V::BoolTrue => Self::Boolean(vector.values()),
            V::Decimal => {
                let (width, scale) = ty
                    .decimal_properties()
                    .ok_or_else(|| Error::internal("DECIMAL without width and scale"))?;
                Self::Decimal {
                    width,
                    scale,
                    size: physical.size(),
                    bytes: vector.data_bytes(),
                }
            }
            _ if physical == PhysicalType::Varchar => Self::Strings {
                type_id,
                values: vector.values(),
                vector,
            },
            _ => Self::Fixed {
                type_id,
                width: physical.size(),
                bytes: vector.data_bytes(),
            },
        })
    }

    /// Adds the value at slot `slot`, which is not NULL, to the last row of `out`.
    #[inline]
    fn write(&self, slot: usize, out: &mut VariantVectorBuilder) -> Result<()> {
        match *self {
            Self::Boolean(values) => {
                out.push_scalar(if values[slot] { V::BoolTrue } else { V::BoolFalse }, &[])
            }
            Self::Fixed {
                type_id,
                width,
                bytes,
            } => out.push_scalar(type_id, &bytes[slot * width..][..width]),
            Self::Decimal {
                width,
                scale,
                size,
                bytes,
            } => out.push_decimal(width, scale, &bytes[slot * size..][..size]),
            Self::Strings {
                type_id,
                values,
                vector,
            } => out.push_string(type_id, vector.string_value(&values[slot])),
        }
    }
}

/// The position of the typed values in a level of natively shredded VARIANTs, a
/// `STRUCT(typed_value, [untyped_value_index])`.
pub const TYPED_VALUE_INDEX: usize = 0;
/// The position of the 1-based indexes of the leftovers.
pub const UNTYPED_VALUE_INDEX: usize = 1;

/// The fields of a level that also has leftovers; `None` for one whose values all are typed or
/// NULL, a column of scalars.
fn level_fields(level: &Vector) -> Option<&[Vector]> {
    (level.logical_type().id() == LogicalTypeId::Struct)
        .then(|| level.struct_children())
        .flatten()
}

/// The leftovers of natively shredded VARIANTs: one VARIANT per row with all of them.
struct Pool<'a> {
    rows: &'a VariantVectorView<'a>,
    /// The values still to copy with their entries in `children`, the next one last.
    pending: Vec<(u32, VariantChild)>,
    children: Vec<VariantChild>,
}

impl<'a> Leftovers<'a> for Pool<'a> {
    /// The index of a value plus 1; 0 for a missing one and NULL for a VARIANT null.
    type Column = (Sel<'a>, Unified<'a, u32>);
    type Value = u32;

    fn find(&self, column: &Self::Column, row: usize, slot: usize) -> Result<Leftover<u32>> {
        let index = match column.1.get(column.0.slot(slot)) {
            None => return Ok(Leftover::Null),
            Some(0) => return Ok(Leftover::Missing),
            Some(index) => index - 1,
        };
        Ok(match self.rows.row(row) {
            Some(variant) if variant.type_id(index)? != V::VariantNull => Leftover::Value(index),
            _ => Leftover::Null,
        })
    }

    fn for_each_field(
        &self,
        column: &Self::Column,
        row: usize,
        slot: usize,
        mut field: impl FnMut(&'a [u8], u32),
    ) -> Result<()> {
        let Leftover::Value(value) = self.find(column, row, slot)? else {
            return Ok(());
        };
        let Some(variant) = self.rows.row(row) else {
            return Ok(());
        };
        if variant.type_id(value)? != V::Object {
            return Ok(());
        }
        for child in variant.sorted_object_children(variant.nested(value)?)? {
            field(child_key(&variant, child)?, child.values_index);
        }
        Ok(())
    }

    fn write(&mut self, row: usize, value: u32, out: &mut VariantVectorBuilder) -> Result<()> {
        let Some(variant) = self.rows.row(row) else {
            return out.push_scalar(V::VariantNull, &[]);
        };
        // Without a call per level: a value can be tens of thousands of levels deep.
        self.pending.clear();
        let mut remaining = variant.value_count();
        let mut value = value;
        loop {
            remaining = remaining
                .checked_sub(1)
                .ok_or_else(|| Error::invalid_input("Cyclic VARIANT data"))?;
            let type_id = variant.type_id(value)?;
            if type_id.is_nested() {
                let nested = variant.nested(value)?;
                if nested.child_count > remaining {
                    return Err(Error::invalid_input("Invalid VARIANT child count"));
                }
                self.children.clear();
                if type_id == V::Object {
                    variant.push_sorted_object_children(nested, 0..nested.child_count, &mut self.children)?;
                    // Every key was read above.
                    let key = |child: &mut VariantChild| child_key(&variant, *child).ok();
                    self.children.dedup_by_key(key);
                } else {
                    for index in 0..nested.child_count {
                        let values_index = variant.child(nested, index)?.values_index;
                        self.children.push(VariantChild {
                            keys_index: None,
                            values_index,
                        });
                    }
                }
                let first = out.push_container(type_id, self.children.len())?;
                let entries = first..first + self.children.len() as u32;
                self.pending
                    .extend(entries.zip(self.children.iter().copied()).rev());
            } else {
                out.push_scalar(type_id, variant.raw_payload(value)?)?;
            }
            let Some((entry, child)) = self.pending.pop() else {
                return Ok(());
            };
            let keys_index = match child.keys_index {
                Some(_) => Some(out.push_key(child_key(&variant, child)?)?),
                None => None,
            };
            let values_index = out.value_count()?;
            out.set_child(
                entry,
                VariantChild {
                    keys_index,
                    values_index,
                },
            );
            value = child.values_index;
        }
    }
}

/// The key of a child of an OBJECT.
fn child_key<'a>(variant: &VariantRow<'a>, child: VariantChild) -> Result<&'a [u8]> {
    let index = child
        .keys_index
        .ok_or_else(|| Error::internal("VARIANT key index out of range"))?;
    variant.key_bytes(index)
}

/// The level that vector `level` holds, natively shredded.
fn native_level(level: &Vector) -> Result<Level<'_, <Pool<'_> as Leftovers<'_>>::Column>> {
    let Some(fields) = level_fields(level) else {
        return Level::new(Sel::Identity, Some(level), None, native_level);
    };
    let typed = fields
        .get(TYPED_VALUE_INDEX)
        .ok_or_else(|| Error::internal("shredded level without its fields"))?;
    let indexes = fields
        .get(UNTYPED_VALUE_INDEX)
        .map(|indexes| (Sel::Identity, indexes.unified()));
    Level::new(level.sel(), Some(typed), indexes, native_level)
}

/// `UnshredVariantData`: the VARIANTs of type `ty` of the first `count` rows of natively shredded
/// VARIANTs, whose typed tree is `shredded` and whose leftovers are `unshredded`.
pub fn unshred_vector(
    unshredded: &Vector,
    shredded: &Vector,
    count: usize,
    ty: &LogicalType,
) -> Result<Vector> {
    let rows = VariantVectorView::new(unshredded)?;
    let pool = Pool {
        rows: &rows,
        pending: Vec::new(),
        children: Vec::new(),
    };
    let is_null = |row| level_fields(shredded).is_some() && shredded.is_null(row);
    unshred(&native_level(shredded)?, pool, count, is_null, ty)
}

/// The typed vector, of scalars or STRUCTs, that the first `count` rows of a natively shredded
/// tree without leftovers stand for ([`TypedVariants`]). `None` if there may be a missing field
/// or an ARRAY.
///
/// [`TypedVariants`]: crate::TypedVariants
pub fn typed_vector(shredded: &Vector, count: usize) -> Option<Vector> {
    let Some(fields) = level_fields(shredded) else {
        return (!shredded.logical_type().is_nested()).then(|| shredded.clone());
    };
    let typed = fields.get(TYPED_VALUE_INDEX)?;
    let is_flat = |vector: &Vector| matches!(vector.kind(), VectorKind::Flat);
    let is_typed = |row| {
        fields
            .get(UNTYPED_VALUE_INDEX)
            .is_none_or(|index| index.is_null(row))
            && (shredded.validity().is_valid(row) || typed.is_null(row))
    };
    if !is_flat(shredded) || !(0..count).all(is_typed) {
        return None;
    }
    if !typed.logical_type().is_nested() {
        return Some(typed.clone());
    }
    let names = typed.logical_type().struct_children()?;
    if typed.logical_type().id() != LogicalTypeId::Struct || !is_flat(typed) {
        return None;
    }
    let columns = typed
        .struct_children()?
        .iter()
        .map(|field| typed_vector(field, count))
        .collect::<Option<Vec<_>>>()?;
    typed_struct(names.iter().map(|(name, _)| name), columns, typed.validity(), count)
}

/// A STRUCT vector of `count` rows with the fields `names` and their `columns`, whose values are
/// the OBJECTs with those fields; `None` if a STRUCT cannot stand for them.
pub fn typed_struct<'n>(
    names: impl Iterator<Item = &'n ByteString>,
    columns: Vec<Vector>,
    validity: &ValidityMask,
    count: usize,
) -> Option<Vector> {
    let mut types: Vec<(ByteString, LogicalType)> = Vec::with_capacity(columns.len());
    for (name, column) in names.zip(&columns) {
        // Only the first of equal keys counts, and a STRUCT has no empty ones.
        if name.is_empty() || types.iter().any(|(other, _)| other == name) {
            return None;
        }
        types.push((name.clone(), column.logical_type().clone()));
    }
    if types.is_empty() {
        return None;
    }
    let mut result = Vector::flat_with_children(LogicalType::struct_type(types), columns, count.max(1));
    result.set_validity(validity.clone());
    Some(result)
}
