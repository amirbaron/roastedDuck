//! Casting vectors to VARIANT (DuckDB's `CastToVARIANT` and the `ConvertToVariant` family of
//! `function/cast/variant`).
//!
//! A cast works on whole vectors and goes over them twice with the same code: the first pass
//! only adds up how many keys, children, values and data bytes each row needs, then the lists
//! of the result are allocated at once and the second pass writes into them. Nested types
//! convert one child vector after the other for all rows, so the order of a row's values,
//! children and keys, which hashing and grouping see, is that of DuckDB's cast.

use roastedduck_common::{ByteString, Error, Result};

use crate::variant::{VariantAccess, VariantLogicalType, varint_size, varint_write};
use crate::variant_vector::{ARRAY_CHILD, RowSizes, VariantVectorBuilder, VariantVectorView};
use crate::{
    ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType, StringT, TypedVariants, Value, Vector,
};

/// Where the keys of the OBJECTs made from STRUCTs go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyOrder {
    /// The fields in their declared order, the keys of a STRUCT before those of its fields
    /// (`ConvertStructToVariant`).
    Declared,
    /// The fields sorted by name, and each key right before those of its value: the order in
    /// which `VariantBuilder` visits a value.
    Visited,
}

/// The first `count` rows of `source` as a flat VARIANT vector (`CastToVARIANT`), laid out as
/// `VariantBuilder` does for the types that DuckDB makes shredded vectors of.
pub fn encode_vector(source: &Vector, count: usize) -> Result<Vector> {
    let order = if TypedVariants::supports(source.logical_type()) {
        KeyOrder::Visited
    } else {
        KeyOrder::Declared
    };
    encode(source, count, order)
}

/// The VARIANT of one value; `None` if the value is NULL.
pub fn encode_value(value: &Value) -> Result<Option<Value>> {
    let encoded = encode_vector(&Vector::constant(value)?, 1)?.get_value(0);
    Ok((!encoded.is_null()).then_some(encoded))
}

/// The VARIANT OBJECT of `fields` (VARIANT values), in their order; an empty first key, which
/// would make a STRUCT type a TUPLE, is a key like any other.
pub fn encode_object(fields: &[(ByteString, Value)]) -> Result<Value> {
    let object = Object {
        names: fields.iter().map(|(name, _)| name).collect(),
        children: fields
            .iter()
            .map(|(_, value)| Vector::constant(value))
            .collect::<Result<_>>()?,
    };
    Ok(encode(&object, 1, KeyOrder::Declared)?.get_value(0))
}

/// One OBJECT whose fields are given one by one.
struct Object<'a> {
    names: Vec<&'a ByteString>,
    children: Vec<Vector>,
}

/// What both passes convert to VARIANTs.
trait Source {
    fn convert<const WRITE: bool>(&self, encoder: &mut Encoder<'_, WRITE>, roots: &Items) -> Result<()>;
}

impl Source for Vector {
    fn convert<const WRITE: bool>(&self, encoder: &mut Encoder<'_, WRITE>, roots: &Items) -> Result<()> {
        encoder.convert(self, roots, false)
    }
}

impl Source for Object<'_> {
    fn convert<const WRITE: bool>(&self, encoder: &mut Encoder<'_, WRITE>, roots: &Items) -> Result<()> {
        let mut objects = Items::default();
        encoder.object(roots, 0, 0, self.names.len(), &mut objects)?;
        encoder.fields(&self.names, &self.children, objects)
    }
}

fn encode(source: &impl Source, count: usize, order: KeyOrder) -> Result<Vector> {
    let roots = Items::roots(count);
    let mut rows = vec![RowSizes::default(); count];
    source.convert(
        &mut Encoder::<false> {
            order,
            rows: &mut rows,
            out: &mut VariantVectorBuilder::default(),
        },
        &roots,
    )?;
    let mut out = VariantVectorBuilder::with_rows(&rows);
    rows.fill(RowSizes::default());
    source.convert(
        &mut Encoder::<true> {
            order,
            rows: &mut rows,
            out: &mut out,
        },
        &roots,
    )?;
    Ok(out.finish(&LogicalType::variant()))
}

/// The values to convert from one vector, in the order in which their rows get them
/// (`ContainerSelectionVectors`).
#[derive(Clone, Default)]
struct Items {
    /// The logical row of the source vector that holds each value.
    source: Vec<u32>,
    /// The result row each value belongs to.
    rows: Vec<u32>,
    /// The entry of the result's `children` that points at each value; empty while sizes are
    /// counted, and for the roots.
    children: Vec<usize>,
    /// Whether the values are the rows themselves.
    is_root: bool,
}

impl Items {
    /// The values of `count` rows.
    fn roots(count: usize) -> Self {
        let rows: Vec<u32> = (0..count as u32).collect();
        Self {
            source: rows.clone(),
            rows,
            children: Vec::new(),
            is_root: true,
        }
    }

    /// The `children` entry of value `item`, if it has one to write.
    #[inline]
    fn child(&self, item: usize) -> Option<usize> {
        self.children.get(item).copied()
    }

    /// Moves on to the next child of every parent.
    fn advance(&mut self) {
        for child in &mut self.children {
            *child += 1;
        }
    }
}

/// The data bytes of a value.
trait Payload {
    fn size(&self) -> usize;
    /// Writes the bytes to `out`, which has their size.
    fn write(&self, out: &mut [u8]);
}

impl<const N: usize> Payload for [u8; N] {
    #[inline]
    fn size(&self) -> usize {
        N
    }

    #[inline]
    fn write(&self, out: &mut [u8]) {
        out.copy_from_slice(self);
    }
}

/// Bytes copied as they are.
impl Payload for &[u8] {
    #[inline]
    fn size(&self) -> usize {
        self.len()
    }

    #[inline]
    fn write(&self, out: &mut [u8]) {
        crate::copy_string(out, self);
    }
}

/// A DECIMAL: its width and scale, which fit a one-byte varint each, and its unscaled value.
struct Decimal<const N: usize> {
    width: u8,
    scale: u8,
    unscaled: [u8; N],
}

impl<const N: usize> Payload for Decimal<N> {
    #[inline]
    fn size(&self) -> usize {
        2 + N
    }

    #[inline]
    fn write(&self, out: &mut [u8]) {
        out[0] = self.width;
        out[1] = self.scale;
        out[2..].copy_from_slice(&self.unscaled);
    }
}

/// A string: its length and its bytes.
struct Text<'a>(&'a [u8]);

impl Payload for Text<'_> {
    #[inline]
    fn size(&self) -> usize {
        varint_size(self.0.len() as u64) + self.0.len()
    }

    #[inline]
    fn write(&self, out: &mut [u8]) {
        let length = varint_write(self.0.len() as u64, out);
        crate::copy_string(&mut out[length..], self.0);
    }
}

/// An OBJECT or ARRAY: its number of children and the first of them, if there is one.
struct Container {
    length: u32,
    first_child: u32,
}

impl Payload for Container {
    #[inline]
    fn size(&self) -> usize {
        let first_child = if self.length == 0 {
            0
        } else {
            varint_size(self.first_child.into())
        };
        varint_size(self.length.into()) + first_child
    }

    #[inline]
    fn write(&self, out: &mut [u8]) {
        let length = varint_write(self.length.into(), out);
        if self.length > 0 {
            varint_write(self.first_child.into(), &mut out[length..]);
        }
    }
}

/// One pass over the source: counts what the rows need or, if `WRITE`, writes it.
struct Encoder<'o, const WRITE: bool> {
    order: KeyOrder,
    /// How much of each row is counted or written so far.
    rows: &'o mut [RowSizes],
    /// The result, with room for all rows; without any while sizes are counted.
    out: &'o mut VariantVectorBuilder,
}

impl<const WRITE: bool> Encoder<'_, WRITE> {
    /// `WriteVariantMetadata`: adds a value to `row` that `children` entry `child` points at,
    /// if any, and whose data is added next.
    #[inline]
    fn value(&mut self, row: usize, child: Option<usize>, type_id: VariantLogicalType) {
        let sizes = &mut self.rows[row];
        if WRITE {
            let position = self.out.rows[row].values + sizes.values as usize;
            self.out.type_ids[position] = type_id as u8;
            self.out.byte_offsets[position] = sizes.data;
            if let Some(child) = child {
                self.out.child_values[child] = sizes.values;
            }
        }
        sizes.values += 1;
    }

    /// `HandleVariantNull`: a NULL is a VARIANT NULL inside of a value, and a NULL row at the
    /// root.
    #[inline]
    fn null(&mut self, items: &Items, item: usize) {
        let row = items.rows[item] as usize;
        if !items.is_root {
            self.value(row, items.child(item), VariantLogicalType::VariantNull);
        } else if WRITE {
            self.out.rows[row].null = true;
        }
    }

    /// Adds the data of the value added last to `row`.
    #[inline]
    fn data(&mut self, row: usize, payload: &impl Payload) -> Result<()> {
        let size = payload.size();
        let sizes = &mut self.rows[row];
        let offset = sizes.data as usize;
        sizes.data = u32::try_from(offset + size).map_err(|_| row_too_large())?;
        if WRITE {
            let start = self.out.rows[row].data + offset;
            payload.write(&mut self.out.data[start..start + size]);
        }
        Ok(())
    }

    /// Adds the data of an OBJECT or ARRAY that gets the next `length` children of `row`
    /// (`WriteContainerData`).
    fn container(&mut self, row: usize, length: usize) -> Result<()> {
        let container = Container {
            length: length as u32,
            first_child: self.rows[row].children,
        };
        self.data(row, &container)
    }

    /// `ConvertToVariant`: converts `items` of `source`, or only those that are not NULL.
    fn convert(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        use LogicalTypeId as L;
        match source.logical_type().id() {
            L::List | L::Map => self.convert_list(source, items, ignore_nulls),
            L::Array => self.convert_array(source, items, ignore_nulls),
            L::Struct => self.convert_struct(source, items, ignore_nulls),
            L::Tuple => self.convert_tuple(source, items, ignore_nulls),
            L::Union => self.convert_union(source, items, ignore_nulls),
            L::Variant => self.convert_variant(source, items, ignore_nulls),
            _ => self.convert_scalar(source, items, ignore_nulls),
        }
    }

    /// Calls `convert` with every item of `source` that is not NULL and its slot, and adds a
    /// NULL for the others.
    #[inline]
    fn each_item(
        &mut self,
        source: &Vector,
        items: &Items,
        ignore_nulls: bool,
        mut convert: impl FnMut(&mut Self, usize, usize) -> Result<()>,
    ) -> Result<()> {
        let (sel, validity) = (source.sel(), source.validity());
        for (item, &row) in items.source.iter().enumerate() {
            let slot = sel.slot(row as usize);
            if validity.is_valid(slot) {
                convert(self, item, slot)?;
            } else if !ignore_nulls {
                self.null(items, item);
            }
        }
        Ok(())
    }

    /// `ConvertStructToVariant`.
    fn convert_struct(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        let fields = source.logical_type().struct_children().unwrap_or_default();
        let children = struct_children(source)?;
        let mut objects = Items::default();
        self.each_item(source, items, ignore_nulls, |encoder, item, slot| {
            encoder.object(items, item, slot, children.len(), &mut objects)
        })?;
        let names: Vec<&ByteString> = fields.iter().map(|(name, _)| name).collect();
        self.fields(&names, children, objects)
    }

    /// Adds an OBJECT with `count` fields for value `item` of `items`, and its first field,
    /// which is at `slot` of its vector, to `objects`.
    fn object(
        &mut self,
        items: &Items,
        item: usize,
        slot: usize,
        count: usize,
        objects: &mut Items,
    ) -> Result<()> {
        let row = items.rows[item] as usize;
        self.value(row, items.child(item), VariantLogicalType::Object);
        self.container(row, count)?;
        objects.source.push(slot as u32);
        objects.rows.push(row as u32);
        let sizes = &mut self.rows[row];
        if WRITE {
            let first_child = self.out.rows[row].children + sizes.children as usize;
            objects.children.push(first_child);
            if self.order == KeyOrder::Declared {
                let children = &mut self.out.child_keys[first_child..][..count];
                for (child, key) in children.iter_mut().zip(sizes.keys..) {
                    *child = key;
                }
            }
        }
        sizes.children += count as u32;
        if self.order == KeyOrder::Declared {
            sizes.keys += count as u32;
        }
        Ok(())
    }

    /// Adds the fields `names` with the vectors `children` to `objects`.
    fn fields(&mut self, names: &[&ByteString], children: &[Vector], mut objects: Items) -> Result<()> {
        let mut order: Vec<usize> = (0..names.len()).collect();
        if self.order == KeyOrder::Visited {
            order.sort_by_key(|&field| names[field].as_bytes());
        } else if WRITE && !names.is_empty() {
            let keys: Vec<StringT> = names
                .iter()
                .map(|name| self.out.key_heap.add(name.as_bytes()))
                .collect();
            for (&row, &child) in objects.rows.iter().zip(&objects.children) {
                let first_key = self.out.rows[row as usize].keys + self.out.child_keys[child] as usize;
                self.out.keys[first_key..][..keys.len()].copy_from_slice(&keys);
            }
        }
        for field in order {
            if self.order == KeyOrder::Visited {
                self.key(names[field], &objects);
            }
            self.convert(&children[field], &objects, false)?;
            objects.advance();
        }
        Ok(())
    }

    /// Adds the key `name` for the current field of `objects`.
    fn key(&mut self, name: &ByteString, objects: &Items) {
        if WRITE {
            let key = self.out.key_heap.add(name.as_bytes());
            for (&row, &child) in objects.rows.iter().zip(&objects.children) {
                let index = self.rows[row as usize].keys;
                self.out.child_keys[child] = index;
                self.out.keys[self.out.rows[row as usize].keys + index as usize] = key;
            }
        }
        for &row in &objects.rows {
            self.rows[row as usize].keys += 1;
        }
    }

    /// Adds an ARRAY of `count` elements for value `item` of `items`; returns the entry of its
    /// first child, whose keys are NULL.
    fn array(&mut self, items: &Items, item: usize, count: usize) -> Result<usize> {
        let row = items.rows[item] as usize;
        self.value(row, items.child(item), VariantLogicalType::Array);
        self.container(row, count)?;
        let mut first_child = 0;
        if WRITE {
            first_child = self.out.rows[row].children + self.rows[row].children as usize;
            self.out.child_keys[first_child..][..count].fill(ARRAY_CHILD);
        }
        self.rows[row].children += count as u32;
        Ok(first_child)
    }

    /// Adds an ARRAY for value `item` of `items` whose elements are the rows `range` of the
    /// element vector, and them to `elements` (`WriteArrayChildren`).
    fn list(
        &mut self,
        items: &Items,
        item: usize,
        range: std::ops::Range<usize>,
        elements: &mut Items,
    ) -> Result<()> {
        let count = range.len();
        let first_child = self.array(items, item, count)?;
        elements.source.extend(range.map(|element| element as u32));
        elements.rows.resize(elements.source.len(), items.rows[item]);
        if WRITE {
            elements.children.extend(first_child..first_child + count);
        }
        Ok(())
    }

    /// `ConvertListToVariant`.
    fn convert_list(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        let (child, _) = source
            .list_child()
            .ok_or_else(|| Error::internal("LIST vector without its elements"))?;
        let entries = source.values::<ListEntry>();
        let mut elements = Items::default();
        self.each_item(source, items, ignore_nulls, |encoder, item, slot| {
            encoder.list(items, item, entries[slot].range(), &mut elements)
        })?;
        self.convert(child, &elements, false)
    }

    /// `ConvertArrayToVariant`.
    fn convert_array(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        let child = source
            .array_child()
            .ok_or_else(|| Error::internal("ARRAY vector without its elements"))?;
        let size = source
            .logical_type()
            .array_child()
            .map_or(0, |(_, size)| size as usize);
        let mut elements = Items::default();
        self.each_item(source, items, ignore_nulls, |encoder, item, slot| {
            encoder.list(items, item, slot * size..(slot + 1) * size, &mut elements)
        })?;
        self.convert(child, &elements, false)
    }

    /// `ConvertTupleToVariant`: a TUPLE is an ARRAY of its members (no keys, like its JSON),
    /// converted member by member like a STRUCT.
    fn convert_tuple(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        let members = struct_children(source)?;
        let mut tuples = Items::default();
        self.each_item(source, items, ignore_nulls, |encoder, item, slot| {
            let first_child = encoder.array(items, item, members.len())?;
            tuples.source.push(slot as u32);
            tuples.rows.push(items.rows[item]);
            if WRITE {
                tuples.children.push(first_child);
            }
            Ok(())
        })?;
        for member in members {
            self.convert(member, &tuples, false)?;
            tuples.advance();
        }
        Ok(())
    }

    /// `ConvertUnionToVariant`: each member converts its rows that are not NULL.
    fn convert_union(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        let members = struct_children(source)?.get(1..).unwrap_or_default();
        let (sel, validity) = (source.sel(), source.validity());
        // The fields of a NULL UNION may hold values, which are not its own.
        let present = |slot: usize| validity.is_valid(slot);
        let mut values = Items {
            is_root: items.is_root,
            ..Items::default()
        };
        for (item, &row) in items.source.iter().enumerate() {
            let slot = sel.slot(row as usize);
            if present(slot) {
                values.source.push(slot as u32);
                values.rows.push(items.rows[item]);
                values.children.extend(items.child(item));
            }
        }
        for member in members {
            self.convert(member, &values, true)?;
        }
        if ignore_nulls {
            return Ok(());
        }
        for (item, &row) in items.source.iter().enumerate() {
            let slot = sel.slot(row as usize);
            if !present(slot) || !members.iter().any(|member| has_union_value(member, slot)) {
                self.null(items, item);
            }
        }
        Ok(())
    }

    /// `ConvertVariantToVariant`: copies the values, whose keys, children and values come
    /// after those that their rows have already.
    fn convert_variant(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        let source = VariantVectorView::new(source)?;
        for (item, &source_row) in items.source.iter().enumerate() {
            let Some(variant) = source.row(source_row as usize) else {
                if !ignore_nulls {
                    self.null(items, item);
                }
                continue;
            };
            let row = items.rows[item] as usize;
            let first = self.rows[row];
            for index in 0..variant.child_count() {
                let child = variant.child_at(index)?;
                let sizes = &mut self.rows[row];
                if WRITE {
                    let start = self.out.rows[row];
                    let position = start.children + sizes.children as usize;
                    self.out.child_values[position] = first.values.wrapping_add(child.values_index);
                    self.out.child_keys[position] = if let Some(key) = child.keys_index {
                        self.out.keys[start.keys + sizes.keys as usize] =
                            self.out.key_heap.add(variant.key(key)?);
                        sizes.keys
                    } else {
                        ARRAY_CHILD
                    };
                }
                sizes.children += 1;
                sizes.keys += u32::from(child.keys_index.is_some());
            }
            for index in 0..variant.value_count() {
                let type_id = variant.type_id(index)?;
                let parent = if index == 0 { items.child(item) } else { None };
                self.value(row, parent, type_id);
                if type_id.is_nested() {
                    let nested = variant.nested(index)?;
                    let container = Container {
                        length: nested.child_count,
                        first_child: first.children.wrapping_add(nested.children_idx),
                    };
                    self.data(row, &container)?;
                } else {
                    self.data(row, &variant.raw_payload(index)?)?;
                }
            }
        }
        Ok(())
    }

    /// `ConvertPrimitiveToVariant`.
    fn convert_scalar(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        use LogicalTypeId as L;
        use VariantLogicalType as V;
        let ty = source.logical_type();
        match ty.id() {
            L::SqlNull => {
                if !ignore_nulls {
                    (0..items.rows.len()).for_each(|item| self.null(items, item));
                }
                return Ok(());
            }
            L::Boolean => {
                let values = source.values::<bool>();
                return self.scalars(source, items, ignore_nulls, |slot| {
                    Ok((if values[slot] { V::BoolTrue } else { V::BoolFalse }, []))
                });
            }
            L::Decimal => return self.convert_decimal(source, items, ignore_nulls),
            L::Enum => return self.convert_enum(source, items, ignore_nulls),
            _ => {}
        }
        let Some(type_id) = V::of_scalar(ty) else {
            let error = if ty.id() == L::Type {
                "Cannot convert TYPE to VARIANT".to_owned()
            } else {
                format!("Invalid LogicalType ({}) for ConvertToVariant", ty.id().name())
            };
            return self.each_item(source, items, ignore_nulls, |_, _, _| {
                Err(Error::not_implemented(error.clone()))
            });
        };
        match ty.physical_type().size() {
            _ if ty.physical_type() == PhysicalType::Varchar => {
                let values = source.values::<StringT>();
                self.scalars(source, items, ignore_nulls, |slot| {
                    Ok((type_id, Text(source.string_value(&values[slot]))))
                })
            }
            1 => self.convert_fixed::<1>(source, items, ignore_nulls, type_id),
            2 => self.convert_fixed::<2>(source, items, ignore_nulls, type_id),
            4 => self.convert_fixed::<4>(source, items, ignore_nulls, type_id),
            8 => self.convert_fixed::<8>(source, items, ignore_nulls, type_id),
            _ => self.convert_fixed::<16>(source, items, ignore_nulls, type_id),
        }
    }

    /// `ConvertPrimitiveTemplated`: adds the type and payload that `scalar` gives for a slot,
    /// for each item.
    #[inline]
    fn scalars<P: Payload>(
        &mut self,
        source: &Vector,
        items: &Items,
        ignore_nulls: bool,
        scalar: impl Fn(usize) -> Result<(VariantLogicalType, P)>,
    ) -> Result<()> {
        self.each_item(source, items, ignore_nulls, |encoder, item, slot| {
            let (type_id, payload) = scalar(slot)?;
            let row = items.rows[item] as usize;
            encoder.value(row, items.child(item), type_id);
            encoder.data(row, &payload)
        })
    }

    /// Scalars that are stored as the `N` bytes of their slots.
    fn convert_fixed<const N: usize>(
        &mut self,
        source: &Vector,
        items: &Items,
        ignore_nulls: bool,
        type_id: VariantLogicalType,
    ) -> Result<()> {
        let (values, _) = source.data_bytes().as_chunks::<N>();
        self.scalars(source, items, ignore_nulls, |slot| Ok((type_id, values[slot])))
    }

    fn convert_decimal(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        match source.logical_type().physical_type().size() {
            2 => self.convert_fixed_decimal::<2>(source, items, ignore_nulls),
            4 => self.convert_fixed_decimal::<4>(source, items, ignore_nulls),
            8 => self.convert_fixed_decimal::<8>(source, items, ignore_nulls),
            _ => self.convert_fixed_decimal::<16>(source, items, ignore_nulls),
        }
    }

    fn convert_fixed_decimal<const N: usize>(
        &mut self,
        source: &Vector,
        items: &Items,
        ignore_nulls: bool,
    ) -> Result<()> {
        let (width, scale) = source
            .logical_type()
            .decimal_properties()
            .ok_or_else(|| Error::internal("DECIMAL without a width"))?;
        let (values, _) = source.data_bytes().as_chunks::<N>();
        self.scalars(source, items, ignore_nulls, |slot| {
            let decimal = Decimal {
                width,
                scale,
                unscaled: values[slot],
            };
            Ok((VariantLogicalType::Decimal, decimal))
        })
    }

    /// An ENUM value is its text.
    fn convert_enum(&mut self, source: &Vector, items: &Items, ignore_nulls: bool) -> Result<()> {
        match source.logical_type().physical_type() {
            PhysicalType::UInt8 => self.convert_enum_indexes::<u8>(source, items, ignore_nulls),
            PhysicalType::UInt16 => self.convert_enum_indexes::<u16>(source, items, ignore_nulls),
            _ => self.convert_enum_indexes::<u32>(source, items, ignore_nulls),
        }
    }

    fn convert_enum_indexes<T: NativeType + Into<u32>>(
        &mut self,
        source: &Vector,
        items: &Items,
        ignore_nulls: bool,
    ) -> Result<()> {
        let texts = source.logical_type().enum_values().unwrap_or_default();
        let indexes = source.values::<T>();
        self.scalars(source, items, ignore_nulls, |slot| {
            let index: u32 = indexes[slot].into();
            let text = texts.get(index as usize).ok_or_else(|| {
                Error::internal(format!(
                    "ENUM index {index} is out of range for an ENUM with {} values",
                    texts.len()
                ))
            })?;
            Ok((VariantLogicalType::Varchar, Text(text.as_bytes())))
        })
    }
}

/// Whether row `row` of the UNION member `member` is a value, which a UNION without one is not.
fn has_union_value(member: &Vector, row: usize) -> bool {
    if member.is_null(row) || member.logical_type().id() == LogicalTypeId::SqlNull {
        return false;
    }
    if member.logical_type().id() != LogicalTypeId::Union {
        return true;
    }
    let slot = member.sel().slot(row);
    member
        .struct_children()
        .and_then(|children| children.get(1..))
        .is_some_and(|members| members.iter().any(|member| has_union_value(member, slot)))
}

/// The field vectors of a STRUCT, TUPLE or UNION.
fn struct_children(vector: &Vector) -> Result<&[Vector]> {
    vector
        .struct_children()
        .ok_or_else(|| Error::internal(format!("{} vector without its fields", vector.logical_type())))
}

/// `OffsetData::AddBlobOffset`'s error.
#[cold]
fn row_too_large() -> Error {
    Error::invalid_input(format!(
        "Cannot convert value to VARIANT: encoded row size exceeds the maximum supported {} bytes",
        u32::MAX
    ))
}
