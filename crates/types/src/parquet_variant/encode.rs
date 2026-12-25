//! Writing VARIANT columns (`VariantColumnWriter`, `convert_variant.cpp`,
//! `analyze_variant.cpp` and the core `VariantShredding`): each DuckDB VARIANT value
//! becomes a Parquet variant `metadata` dictionary and binary `value`, optionally with
//! (part of) it shredded into a `typed_value` column.

use std::collections::{HashMap, HashSet};

use roastedduck_common::libcxx::{UnorderedOrder, ci_hash};
use roastedduck_common::{ByteString, Error, Result};

use crate::validity::NullRows;
use crate::variant::{VariantAccess, VariantChild, VariantLogicalType as V, decimal_size};
use crate::variant_vector::VariantVectorView;
use crate::{ListEntry, LogicalType, LogicalTypeId, PhysicalType, StringVectorBuilder, Vector};

/// `CalculateByteLength`: the bytes needed for `value` (at least 1).
fn byte_length(value: u64) -> usize {
    if value == 0 {
        return 1;
    }
    8 - (value.leading_zeros() as usize / 8)
}

fn push_le(out: &mut Vec<u8>, value: u64, bytes: usize) {
    out.extend_from_slice(&value.to_le_bytes()[..bytes]);
}

/// `CreateMetadata`: appends the dictionary of a row's keys (unsorted).
pub fn write_metadata<'k>(
    keys: impl ExactSizeIterator<Item = &'k [u8]> + Clone,
    out: &mut Vec<u8>,
) -> Result<()> {
    let dictionary_size: u64 = keys.clone().map(|key| key.len() as u64).sum();
    if dictionary_size >= u64::from(u32::MAX) {
        return Err(Error::invalid_input(
            "The total length of the dictionary exceeds a 4 byte value (uint32_t), failed to export VARIANT to Parquet",
        ));
    }
    let width = byte_length(dictionary_size);
    // Version 1, `sorted_strings` unset.
    out.push(1 | ((width as u8 - 1) << 6));
    push_le(out, keys.len() as u64, width);
    let mut offset = 0u64;
    push_le(out, offset, width);
    for key in keys.clone() {
        offset += key.len() as u64;
        push_le(out, offset, width);
    }
    for key in keys {
        out.extend_from_slice(key);
    }
    Ok(())
}

/// Whether Parquet VARIANTs hold values of type `type_id`.
fn has_encoding(type_id: V) -> bool {
    !matches!(
        type_id,
        V::TimeNanos
            | V::TimeMicrosTz
            | V::TimestampSec
            | V::TimestampMilis
            | V::TimestampNanosTz
            | V::Interval
            | V::Bignum
            | V::Bitstring
            | V::Geometry
    )
}

fn unsupported(type_id: V) -> Error {
    Error::invalid_input(format!(
        "Can't convert VARIANT of type '{}' to Parquet VARIANT",
        type_id.name()
    ))
}

const fn primitive_header(primitive_type: u8) -> u8 {
    primitive_type << 2
}

/// An unsigned or 128-bit integer, given as `wide` if it fits that, as an `i64`
/// (`Cast::Operation<SRC, int64_t>`).
fn int64_of(data: &impl VariantAccess, index: u32, wide: Option<i128>) -> Result<i64> {
    if let Some(value) = wide.and_then(|wide| i64::try_from(wide).ok()) {
        return Ok(value);
    }
    let value = data.to_sql_value(index)?;
    Err(Error::invalid_input(format!(
        "Type {} with value {} can't be cast because the value is out of range for the destination type INT64",
        value.logical_type().physical_type().name(),
        value.to_varchar().unwrap_or_default()
    )))
}

/// `WritePrimitiveValueData`: appends a scalar in the Parquet variant encoding.
fn encode_primitive(data: &impl VariantAccess, index: u32, type_id: V, out: &mut Vec<u8>) -> Result<()> {
    /// The header of `primitive_type` and the `N` bytes the VARIANT stores.
    fn copy<const N: usize>(
        data: &impl VariantAccess,
        index: u32,
        primitive_type: u8,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let bytes = data.fixed::<N>(index)?;
        out.push(primitive_header(primitive_type));
        out.extend_from_slice(&bytes);
        Ok(())
    }
    match type_id {
        V::Blob | V::Varchar => {
            let bytes = data.string(index)?;
            if type_id == V::Blob || bytes.len() >= 64 {
                out.push(primitive_header(if type_id == V::Blob { 15 } else { 16 }));
                out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            } else {
                // A short string; like DuckDB the length is stored in 6 bits.
                out.push(1 | ((bytes.len() as u8) << 2));
            }
            out.extend_from_slice(bytes);
        }
        V::VariantNull => out.push(primitive_header(0)),
        V::BoolTrue => out.push(primitive_header(1)),
        V::BoolFalse => out.push(primitive_header(2)),
        V::Int8 => copy::<1>(data, index, 3, out)?,
        V::Int16 => copy::<2>(data, index, 4, out)?,
        V::Int32 => copy::<4>(data, index, 5, out)?,
        V::Int64 => copy::<8>(data, index, 6, out)?,
        V::Double => copy::<8>(data, index, 7, out)?,
        V::Date => copy::<4>(data, index, 11, out)?,
        V::TimestampMicrosTz => copy::<8>(data, index, 12, out)?,
        V::TimestampMicros => copy::<8>(data, index, 13, out)?,
        V::Float => copy::<4>(data, index, 14, out)?,
        V::TimeMicros => copy::<8>(data, index, 17, out)?,
        V::TimestampNanos => copy::<8>(data, index, 19, out)?,
        V::Uuid => {
            // `BaseUUID::ToBlob`: big-endian with the sign bit flipped.
            let uuid = u128::from_le_bytes(data.fixed(index)?) ^ (1 << 127);
            out.push(primitive_header(20));
            out.extend_from_slice(&uuid.to_be_bytes());
        }
        V::Decimal => {
            let (width, scale, unscaled) = data.decimal(index)?;
            let (header, size) = match width {
                0..=9 => (8, 4),
                10..=18 => (9, 8),
                _ => (10, 16),
            };
            out.push(primitive_header(header));
            out.push(scale as u8);
            out.extend_from_slice(&unscaled.to_le_bytes()[..size]);
        }
        V::Uint8 => {
            let value = i16::from(u8::from_le_bytes(data.fixed(index)?));
            out.push(primitive_header(4));
            out.extend_from_slice(&value.to_le_bytes());
        }
        V::Uint16 => {
            let value = i32::from(u16::from_le_bytes(data.fixed(index)?));
            out.push(primitive_header(5));
            out.extend_from_slice(&value.to_le_bytes());
        }
        V::Uint32 => {
            let value = i64::from(u32::from_le_bytes(data.fixed(index)?));
            out.push(primitive_header(6));
            out.extend_from_slice(&value.to_le_bytes());
        }
        V::Uint64 | V::Uint128 | V::Int128 => {
            let wide = match type_id {
                V::Uint64 => Some(u64::from_le_bytes(data.fixed(index)?).into()),
                V::Uint128 => i128::try_from(u128::from_le_bytes(data.fixed(index)?)).ok(),
                _ => Some(i128::from_le_bytes(data.fixed(index)?)),
            };
            let value = int64_of(data, index, wide)?;
            out.push(primitive_header(6));
            out.extend_from_slice(&value.to_le_bytes());
        }
        _ => return Err(unsupported(type_id)),
    }
    Ok(())
}

/// A value of the tree that [`ValueEncoder`] encodes.
#[derive(Clone, Copy, Debug)]
struct Node {
    kind: NodeKind,
    /// The size of its encoding.
    size: usize,
    /// The node after it and the nodes in it.
    end: usize,
}

#[derive(Clone, Copy, Debug)]
enum NodeKind {
    /// The bytes of a scalar are the next ones in `scalars`.
    Scalar,
    Array {
        count: usize,
    },
    /// The field ids start at `first_id` of `ids` and take `id_width` bytes each.
    Object {
        count: usize,
        first_id: usize,
        id_width: usize,
    },
}

impl NodeKind {
    /// The number of children of an OBJECT or ARRAY, and the width of the field ids.
    fn container(self) -> Option<(usize, usize)> {
        match self {
            Self::Scalar => None,
            Self::Array { count } => Some((count, 0)),
            Self::Object { count, id_width, .. } => Some((count, id_width)),
        }
    }
}

fn is_large(count: usize) -> bool {
    count > usize::from(u8::MAX)
}

/// The binary encoding of values (`AnalyzeValueData` and `WriteValueData`).
///
/// A container begins with the offsets of its children, so their sizes must be known before
/// anything is written. The nodes of a value are listed in the order of their bytes, sized from
/// the last to the first, and then written, all without a call per level: values can be tens of
/// thousands of levels deep.
#[derive(Debug, Default)]
pub struct ValueEncoder {
    nodes: Vec<Node>,
    /// The encoded scalars, one after the other.
    scalars: Vec<u8>,
    /// The field ids of the OBJECTs.
    ids: Vec<u32>,
    /// The values still to list, the next one last.
    pending: Vec<u32>,
    children: Vec<VariantChild>,
}

impl ValueEncoder {
    /// Appends the encoding of value `index`, without the fields `excluded` if it is an OBJECT.
    /// Returns whether there is one: there is none if all fields are excluded.
    pub fn encode(
        &mut self,
        data: &impl VariantAccess,
        index: u32,
        excluded: Option<&HashSet<&[u8]>>,
        out: &mut Vec<u8>,
    ) -> Result<bool> {
        let root = data.type_id(index)?;
        if !root.is_nested() {
            encode_primitive(data, index, root, out)?;
            return Ok(true);
        }
        self.nodes.clear();
        self.scalars.clear();
        self.ids.clear();
        self.pending.clear();
        self.add_node(data, index, root, excluded)?;
        if let Some((0, _)) = self.nodes[0].kind.container()
            && data.nested(index)?.child_count > 0
        {
            return Ok(false);
        }
        // Types without an encoding are reported before integers that do not fit theirs.
        let mut error = None;
        while let Some(value) = self.pending.pop() {
            let type_id = data.type_id(value)?;
            if !has_encoding(type_id) {
                return Err(unsupported(type_id));
            }
            if let Err(failed) = self.add_node(data, value, type_id, None) {
                error.get_or_insert(failed);
            }
        }
        if let Some(error) = error {
            return Err(error);
        }
        self.size_nodes();
        out.reserve(self.nodes[0].size);
        self.write_nodes(out);
        Ok(true)
    }

    /// Lists value `index`, whose children come next.
    fn add_node(
        &mut self,
        data: &impl VariantAccess,
        index: u32,
        type_id: V,
        excluded: Option<&HashSet<&[u8]>>,
    ) -> Result<()> {
        let mut size = 0;
        let kind = match type_id {
            V::Object => {
                // Field ids refer to dictionary positions, but the fields and their offsets
                // are in the order of the keys, also in partially shredded objects.
                self.children.clear();
                let nested = data.nested(index)?;
                data.push_sorted_object_children(nested, 0..nested.child_count, &mut self.children)?;
                let first_id = self.ids.len();
                let mut highest = 0;
                let first_child = self.pending.len();
                for &child in &self.children {
                    if let Some(excluded) = excluded
                        && excluded.contains(data.child_key(child)?)
                    {
                        continue;
                    }
                    let id = child
                        .keys_index
                        .ok_or_else(|| Error::internal("VARIANT object child without a key"))?;
                    highest = highest.max(id);
                    self.ids.push(id);
                    self.pending.push(child.values_index);
                }
                self.pending[first_child..].reverse();
                NodeKind::Object {
                    count: self.ids.len() - first_id,
                    first_id,
                    id_width: byte_length(highest.into()),
                }
            }
            V::Array => {
                let nested = data.nested(index)?;
                for position in (0..nested.child_count).rev() {
                    self.pending.push(data.child(nested, position)?.values_index);
                }
                NodeKind::Array {
                    count: nested.child_count as usize,
                }
            }
            _ => {
                let start = self.scalars.len();
                encode_primitive(data, index, type_id, &mut self.scalars)?;
                size = self.scalars.len() - start;
                NodeKind::Scalar
            }
        };
        self.nodes.push(Node {
            kind,
            size,
            end: self.nodes.len() + 1,
        });
        Ok(())
    }

    /// The total size of the `count` children of node `node`, and the node after them.
    fn children_size(&self, node: usize, count: usize) -> (usize, usize) {
        let mut child = node + 1;
        let mut size = 0;
        for _ in 0..count {
            size += self.nodes[child].size;
            child = self.nodes[child].end;
        }
        (size, child)
    }

    /// Sets the sizes and ends of the containers.
    fn size_nodes(&mut self) {
        for node in (0..self.nodes.len()).rev() {
            let Some((count, id_width)) = self.nodes[node].kind.container() else {
                continue;
            };
            let (children, end) = self.children_size(node, count);
            let header = 1 + if is_large(count) { 4 } else { 1 };
            let offsets = (count + 1) * byte_length(children as u64);
            self.nodes[node].size = header + count * id_width + offsets + children;
            self.nodes[node].end = end;
        }
    }

    fn write_nodes(&self, out: &mut Vec<u8>) {
        let mut scalars = self.scalars.as_slice();
        for (index, node) in self.nodes.iter().enumerate() {
            let Some((count, id_width)) = node.kind.container() else {
                let (scalar, rest) = scalars.split_at(node.size);
                out.extend_from_slice(scalar);
                scalars = rest;
                continue;
            };
            let (children, _) = self.children_size(index, count);
            let offset_width = byte_length(children as u64);
            let widths = (offset_width as u8 - 1) << 2;
            let large = u8::from(is_large(count));
            if let NodeKind::Object { first_id, .. } = node.kind {
                out.push(2 | widths | (id_width as u8 - 1) << 4 | large << 6);
                write_count(count, out);
                for &id in &self.ids[first_id..first_id + count] {
                    push_le(out, id.into(), id_width);
                }
            } else {
                out.push(3 | widths | large << 4);
                write_count(count, out);
            }
            let mut offset = 0;
            let mut child = index + 1;
            for _ in 0..count {
                push_le(out, offset as u64, offset_width);
                offset += self.nodes[child].size;
                child = self.nodes[child].end;
            }
            push_le(out, offset as u64, offset_width);
        }
    }
}

fn write_count(count: usize, out: &mut Vec<u8>) {
    if is_large(count) {
        out.extend_from_slice(&(count as u32).to_le_bytes());
    } else {
        out.push(count as u8);
    }
}

/// `TransformTypedValueRecursive`: the `typed_value` column type of a shredding type.
pub fn transform_typed_value(ty: &LogicalType) -> Result<LogicalType> {
    let group = |child: &LogicalType| -> Result<LogicalType> {
        let mut fields = vec![("value".into(), LogicalType::BLOB)];
        if !matches!(child.id(), LogicalTypeId::Variant | LogicalTypeId::SqlNull) {
            fields.push(("typed_value".into(), transform_typed_value(child)?));
        }
        Ok(LogicalType::struct_type(fields))
    };
    match ty.id() {
        LogicalTypeId::Struct => {
            let fields = ty
                .struct_children()
                .unwrap_or_default()
                .iter()
                .map(|(name, child)| Ok((name.clone(), group(child)?)))
                .collect::<Result<Vec<_>>>()?;
            Ok(LogicalType::struct_type(fields))
        }
        LogicalTypeId::List => {
            let child = ty.child_type().cloned().unwrap_or(LogicalType::INVALID);
            Ok(LogicalType::list(group(&child)?))
        }
        LogicalTypeId::Union | LogicalTypeId::Map | LogicalTypeId::Variant | LogicalTypeId::Array => {
            Err(Error::binder(format!(
                "'{ty}' can't appear inside a 'typed_value' shredded type!"
            )))
        }
        _ => Ok(ty.clone()),
    }
}

/// The type of the values that go into a column shredded on `ty`, `BOOL_TRUE` for both BOOLEANs
/// (`GetVariantType`); `None` if there is none.
fn stored_type(ty: &LogicalType) -> Option<V> {
    use LogicalTypeId as L;
    Some(match ty.id() {
        L::Struct => V::Object,
        L::List => V::Array,
        L::Boolean => V::BoolTrue,
        L::TinyInt => V::Int8,
        L::SmallInt => V::Int16,
        L::Integer => V::Int32,
        L::BigInt => V::Int64,
        L::Float => V::Float,
        L::Double => V::Double,
        L::Decimal => V::Decimal,
        L::Date => V::Date,
        L::Time => V::TimeMicros,
        L::TimestampTz => V::TimestampMicrosTz,
        L::Timestamp => V::TimestampMicros,
        L::TimestampNs => V::TimestampNanos,
        L::TimestampTzNs => V::TimestampNanosTz,
        L::Blob => V::Blob,
        L::Varchar => V::Varchar,
        L::Uuid => V::Uuid,
        _ => return None,
    })
}

/// A `{value, typed_value}` group under construction (`WriteVariantValues`).
struct Group<'t> {
    value: StringVectorBuilder,
    typed_value: Option<TypedValue<'t>>,
    /// The first error of a value of the group itself. The other groups and the rows after it go
    /// on: DuckDB writes one group after the other, so an error of a group before this one wins.
    error: Option<Error>,
}

/// The `typed_value` of a [`Group`] (`WriteTypedValues`).
struct TypedValue<'t> {
    /// The type the values are shredded on, and that of the VARIANTs it holds.
    shredding: &'t LogicalType,
    stored: Option<V>,
    values: TypedValues<'t>,
    count: usize,
    nulls: NullRows,
}

enum TypedValues<'t> {
    Object {
        fields: Vec<(&'t ByteString, Group<'t>)>,
        /// The keys of `fields`, which leave the `value`. The rest stays there.
        keys: HashSet<&'t [u8]>,
    },
    Array {
        entries: Vec<ListEntry>,
        elements: Box<Group<'t>>,
    },
    /// Values of `width` bytes, as a VARIANT stores them.
    Fixed {
        width: usize,
        bytes: Vec<u8>,
    },
    Strings(StringVectorBuilder),
}

impl<'t> Group<'t> {
    /// A group shredded on `shredding`; only a `value` without a type or for VARIANT and ANY.
    fn new(shredding: Option<&'t LogicalType>, rows: usize) -> Self {
        use LogicalTypeId as L;
        Self {
            value: StringVectorBuilder::with_capacity(rows),
            typed_value: shredding
                .filter(|ty| !matches!(ty.id(), L::Variant | L::Any | L::SqlNull))
                .map(|ty| TypedValue::new(ty, rows)),
            error: None,
        }
    }

    /// Fails for a type that no VARIANT has, which does not matter before the group gets values.
    fn check_type(&self) -> Result<()> {
        match &self.typed_value {
            Some(typed) if typed.stored.is_none() => Err(Error::binder(format!(
                "Type '{}' can't be translated to a VARIANT type",
                typed.shredding
            ))),
            _ => Ok(()),
        }
    }

    /// The error of the first group with one, in the order that DuckDB writes the groups.
    fn take_error(&mut self) -> Option<Error> {
        self.error
            .take()
            .or_else(|| match &mut self.typed_value.as_mut()?.values {
                TypedValues::Object { fields, .. } => {
                    fields.iter_mut().find_map(|(_, group)| group.take_error())
                }
                TypedValues::Array { elements, .. } => elements.take_error(),
                TypedValues::Fixed { .. } | TypedValues::Strings(_) => None,
            })
    }

    /// Adds a field that is missing, or a NULL row.
    fn push_missing(&mut self) {
        self.value.push_null();
        if let Some(typed) = &mut self.typed_value {
            typed.push_null();
        }
    }

    /// Adds the VARIANT null that a NULL row holds.
    fn push_null_row(&mut self) {
        self.value.push(&[primitive_header(0)]);
        if let Some(typed) = &mut self.typed_value {
            typed.push_null();
        }
    }

    /// Adds value `index` of `data`.
    fn push(&mut self, data: &impl VariantAccess, index: u32, encoder: &mut ValueEncoder) {
        if self.error.is_none() {
            self.error = self.try_push(data, index, encoder).err();
        }
    }

    fn try_push(&mut self, data: &impl VariantAccess, index: u32, encoder: &mut ValueEncoder) -> Result<()> {
        self.check_type()?;
        if let Some(typed) = &mut self.typed_value {
            if typed.takes(data, index)? {
                return typed.push(data, index, &mut self.value, encoder);
            }
            typed.push_null();
        }
        encoder.encode(data, index, None, self.value.buffer())?;
        self.value.finish_row();
        Ok(())
    }

    /// The columns of the group, whose types are `fields`.
    fn finish(self, fields: &[(ByteString, LogicalType)]) -> Vec<Vector> {
        let mut columns = vec![self.value.finish(LogicalType::BLOB)];
        if let (Some(typed), Some((_, ty))) = (self.typed_value, fields.last()) {
            columns.push(typed.finish(ty));
        }
        columns
    }

    /// The group as a STRUCT of type `ty`.
    fn finish_struct(self, ty: &LogicalType) -> Vector {
        let count = self.value.len();
        let columns = self.finish(ty.struct_children().unwrap_or_default());
        Vector::flat_with_children(ty.clone(), columns, count.max(1))
    }
}

impl<'t> TypedValue<'t> {
    fn new(shredding: &'t LogicalType, rows: usize) -> Self {
        let values = match shredding.id() {
            LogicalTypeId::Struct => {
                let fields = shredding.struct_children().unwrap_or_default();
                TypedValues::Object {
                    keys: fields.iter().map(|(name, _)| name.as_bytes()).collect(),
                    fields: fields
                        .iter()
                        .map(|(name, ty)| (name, Group::new(Some(ty), rows)))
                        .collect(),
                }
            }
            LogicalTypeId::List => TypedValues::Array {
                entries: Vec::with_capacity(rows),
                elements: Box::new(Group::new(shredding.child_type(), rows)),
            },
            _ if shredding.physical_type() == PhysicalType::Varchar => {
                TypedValues::Strings(StringVectorBuilder::with_capacity(rows))
            }
            _ => {
                let width = shredding.physical_type().size();
                TypedValues::Fixed {
                    width,
                    bytes: Vec::with_capacity(rows * width),
                }
            }
        };
        Self {
            shredding,
            stored: stored_type(shredding),
            values,
            count: 0,
            nulls: NullRows::default(),
        }
    }

    /// Whether value `index` is stored here (`VariantShreddingState::ValueIsShredded`).
    fn takes(&self, data: &impl VariantAccess, index: u32) -> Result<bool> {
        let type_id = data.type_id(index)?;
        if self.stored != Some(type_id) && !(self.stored == Some(V::BoolTrue) && type_id == V::BoolFalse) {
            return Ok(false);
        }
        if type_id == V::Decimal {
            let (width, scale, _) = data.decimal(index)?;
            // The typed column stores the unscaled integer. A different
            // scale changes the value even when the storage widths match.
            return Ok(decimal_size(width)? == self.shredding.physical_type().size()
                && self
                    .shredding
                    .decimal_properties()
                    .is_some_and(|(precision, digits)| {
                        scale == u32::from(digits) && width <= u32::from(precision)
                    }));
        }
        Ok(true)
    }

    fn push_null(&mut self) {
        self.nulls.push(self.count);
        self.count += 1;
        match &mut self.values {
            TypedValues::Object { fields, .. } => {
                for (_, group) in fields {
                    group.push_missing();
                }
            }
            TypedValues::Array { entries, .. } => entries.push(ListEntry::default()),
            TypedValues::Fixed { width, bytes } => bytes.resize(bytes.len() + *width, 0),
            TypedValues::Strings(strings) => strings.finish_row(),
        }
    }

    /// Adds a value that it [takes](Self::takes), and what is left of it to `value`.
    fn push(
        &mut self,
        data: &impl VariantAccess,
        index: u32,
        value: &mut StringVectorBuilder,
        encoder: &mut ValueEncoder,
    ) -> Result<()> {
        self.count += 1;
        match &mut self.values {
            TypedValues::Object { fields, keys } => {
                if encoder.encode(data, index, Some(keys), value.buffer())? {
                    value.finish_row();
                } else {
                    value.push_null();
                }
                let nested = data.nested(index)?;
                for (name, group) in fields {
                    // `FindChildValues` by key.
                    match data.find_key(nested, name.as_bytes())? {
                        Some(child) => group.push(data, child, encoder),
                        None => group.push_missing(),
                    }
                }
                return Ok(());
            }
            TypedValues::Array { entries, elements } => {
                let nested = data.nested(index)?;
                entries.push(ListEntry::new(elements.value.len(), nested.child_count as usize));
                for position in 0..nested.child_count {
                    elements.push(data, data.child(nested, position)?.values_index, encoder);
                }
                if elements.error.is_none() {
                    elements.error = elements.check_type().err();
                }
            }
            TypedValues::Fixed { width, bytes } => match data.type_id(index)? {
                V::BoolTrue => bytes.push(1),
                V::BoolFalse => bytes.push(0),
                V::Decimal => bytes.extend_from_slice(&data.decimal(index)?.2.to_le_bytes()[..*width]),
                _ => match *width {
                    1 => bytes.extend_from_slice(&data.fixed::<1>(index)?),
                    2 => bytes.extend_from_slice(&data.fixed::<2>(index)?),
                    4 => bytes.extend_from_slice(&data.fixed::<4>(index)?),
                    8 => bytes.extend_from_slice(&data.fixed::<8>(index)?),
                    _ => bytes.extend_from_slice(&data.fixed::<16>(index)?),
                },
            },
            TypedValues::Strings(strings) => strings.push(data.string(index)?),
        }
        value.push_null();
        Ok(())
    }

    /// The values as a vector of type `ty`, the [`transform_typed_value`] of the shredding type.
    fn finish(self, ty: &LogicalType) -> Vector {
        let capacity = self.count.max(1);
        let validity = self.nulls.finish();
        let mut vector = match self.values {
            TypedValues::Object { fields, .. } => {
                let types = ty.struct_children().unwrap_or_default();
                let groups = fields
                    .into_iter()
                    .zip(types)
                    .map(|((_, group), (_, ty))| {
                        // The columns of a group are NULL where the OBJECT is.
                        let mut group = group.finish_struct(ty);
                        group.set_validity(validity.clone());
                        group
                    })
                    .collect();
                Vector::flat_with_children(ty.clone(), groups, capacity)
            }
            TypedValues::Array { entries, elements } => {
                let count = elements.value.len();
                let elements = elements.finish_struct(ty.child_type().unwrap_or(&LogicalType::INVALID));
                Vector::flat_list(ty.clone(), &entries, elements, count)
            }
            TypedValues::Fixed { bytes, .. } => {
                let mut vector = Vector::flat_for_overwrite(ty.clone(), capacity);
                vector.data_bytes_mut()[..bytes.len()].copy_from_slice(&bytes);
                vector
            }
            TypedValues::Strings(strings) => strings.finish(ty.clone()),
        };
        vector.set_validity(validity);
        vector
    }
}

/// `ToParquetVariant`: `count` VARIANT rows as `{metadata, value[, typed_value]}` of type
/// `struct_type`, shredded on `shredding` (`None` or ANY for no shredding). A NULL row holds a
/// VARIANT null.
pub fn to_parquet_variant(
    source: &Vector,
    count: usize,
    shredding: Option<&LogicalType>,
    struct_type: &LogicalType,
) -> Result<Vector> {
    let view = VariantVectorView::new(source)?;
    let mut metadata = StringVectorBuilder::with_capacity(count);
    let mut group = Group::new(shredding, count);
    group.check_type()?;
    let mut encoder = ValueEncoder::default();
    for row in 0..count {
        if let Some(variant) = view.row(row) {
            write_metadata(variant.keys(), metadata.buffer())?;
            group.push(&variant, 0, &mut encoder);
        } else {
            write_metadata([].into_iter(), metadata.buffer())?;
            group.push_null_row();
        }
        metadata.finish_row();
    }
    if let Some(error) = group.take_error() {
        return Err(error);
    }
    let mut columns = vec![metadata.finish(LogicalType::BLOB)];
    columns.extend(group.finish(struct_type.struct_children().unwrap_or_default()));
    Ok(Vector::flat_with_children(
        struct_type.clone(),
        columns,
        count.max(1),
    ))
}

/// The OBJECT fields of a VARIANT analysis (`case_insensitive_map_t<VariantAnalyzeData>`):
/// a case-insensitive map whose first spelling of a key names the field, iterated in
/// the order of the C++ standard library's `unordered_map` (libc++, which DuckDB's
/// builds on this platform use), since that order picks the shredded field order.
#[derive(Debug, Default)]
struct ObjectFields {
    /// The fields in insertion order, with their hashes.
    entries: Vec<(ByteString, u64, AnalyzeData)>,
    /// The position in `entries` of each lowercased key.
    positions: HashMap<ByteString, usize>,
    /// The position after that of the last field looked up: rows often have the same keys.
    next: usize,
}

impl ObjectFields {
    /// `operator[]`: the field of `key`, inserted if new.
    fn entry(&mut self, key: &[u8]) -> &mut AnalyzeData {
        if self.next >= self.entries.len() {
            self.next = 0;
        }
        let expected = self.entries.get(self.next).map(|(name, ..)| name.as_bytes());
        let position = if expected == Some(key) {
            self.next
        } else {
            *self
                .positions
                .entry(key.to_ascii_lowercase().into())
                .or_insert_with(|| {
                    self.entries
                        .push((key.into(), ci_hash(key), AnalyzeData::default()));
                    self.entries.len() - 1
                })
        };
        self.next = position + 1;
        &mut self.entries[position].2
    }

    /// The fields in the iteration order of libc++'s `unordered_map` after inserting
    /// them in this order.
    fn iter_in_map_order(&self) -> impl Iterator<Item = (&ByteString, &AnalyzeData)> {
        let mut table = UnorderedOrder::default();
        for (position, (_, hash, _)) in self.entries.iter().enumerate() {
            table.insert(*hash, position, |a, b| a == b);
        }
        table
            .order()
            .into_iter()
            .map(|position| (&self.entries[position].0, &self.entries[position].2))
    }
}

/// The type statistics of a VARIANT column (`VariantAnalyzeData`).
#[derive(Debug, Default)]
pub struct AnalyzeData {
    /// How many values have each type.
    type_counts: TypeCounts,
    decimal_width: u32,
    decimal_scale: u32,
    decimal_consistent: bool,
    total_count: u64,
    object: Option<ObjectFields>,
    array: Option<Box<AnalyzeData>>,
}

/// A count per [`VariantLogicalType`](V).
#[derive(Debug)]
struct TypeCounts([u64; V::ENUM_SIZE]);

impl Default for TypeCounts {
    fn default() -> Self {
        Self([0; V::ENUM_SIZE])
    }
}

/// Match 2.0.1's automatic Parquet schema depth limit. Deeper containers
/// remain intact in the binary value column, without their own typed column.
const MAX_SHREDDING_DEPTH: usize = 32;

impl AnalyzeData {
    fn count(&self, type_id: V) -> u64 {
        self.type_counts.0[type_id as usize]
    }

    /// `AnalyzeSchemaInternal`.
    pub fn analyze(&mut self, data: &impl VariantAccess, index: u32) -> Result<()> {
        self.analyze_level(data, index, 0)
    }

    /// Adds a NULL row, which counts as a VARIANT null.
    pub fn analyze_null(&mut self) {
        self.total_count += 1;
        self.type_counts.0[V::VariantNull as usize] += 1;
    }

    fn analyze_level(&mut self, data: &impl VariantAccess, index: u32, depth: usize) -> Result<()> {
        self.total_count += 1;
        let type_id = match data.type_id(index)? {
            V::BoolFalse => V::BoolTrue,
            type_id => type_id,
        };
        self.type_counts.0[type_id as usize] += 1;
        match type_id {
            V::Object | V::Array if depth >= MAX_SHREDDING_DEPTH => return Ok(()),
            V::Object => {
                let fields = self.object.get_or_insert_with(ObjectFields::default);
                let nested = data.nested(index)?;
                for position in 0..nested.child_count {
                    let child = data.child(nested, position)?;
                    let key = data.child_key(child)?;
                    fields
                        .entry(key)
                        .analyze_level(data, child.values_index, depth + 1)?;
                }
            }
            V::Array => {
                let element = self.array.get_or_insert_with(Box::default);
                let nested = data.nested(index)?;
                for position in 0..nested.child_count {
                    element.analyze_level(data, data.child(nested, position)?.values_index, depth + 1)?;
                }
            }
            V::Decimal => {
                let (width, scale, _) = data.decimal(index)?;
                if self.count(V::Decimal) == 1 {
                    self.decimal_width = width;
                    self.decimal_scale = scale;
                    self.decimal_consistent = true;
                } else if self.decimal_consistent
                    && (width != self.decimal_width || scale != self.decimal_scale)
                {
                    self.decimal_consistent = false;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// `ConstructShreddedType`: the type to shred on, if any.
    pub fn shredded_type(&self) -> Option<LogicalType> {
        self.shredded_type_at(0)
    }

    fn shredded_type_at(&self, depth: usize) -> Option<LogicalType> {
        if self.count(V::VariantNull) == self.total_count {
            return Some(LogicalType::INTEGER);
        }
        let candidates = [
            (V::BoolTrue, LogicalType::BOOLEAN),
            (V::Int8, LogicalType::TINYINT),
            (V::Int16, LogicalType::SMALLINT),
            (V::Int32, LogicalType::INTEGER),
            (V::Int64, LogicalType::BIGINT),
            (V::Float, LogicalType::FLOAT),
            (V::Double, LogicalType::DOUBLE),
            (V::Decimal, LogicalType::INVALID),
            (V::Date, LogicalType::DATE),
            (V::TimeMicros, LogicalType::TIME),
            (V::TimestampMicros, LogicalType::TIMESTAMP),
            (V::TimestampNanos, LogicalType::TIMESTAMP_NS),
            (V::TimestampMicrosTz, LogicalType::TIMESTAMP_TZ),
            (V::TimestampNanosTz, LogicalType::TIMESTAMP_TZ_NS),
            (V::Blob, LogicalType::BLOB),
            (V::Varchar, LogicalType::VARCHAR),
            (V::Uuid, LogicalType::UUID),
            (V::Uint8, LogicalType::SMALLINT),
            (V::Uint16, LogicalType::INTEGER),
            (V::Uint32, LogicalType::BIGINT),
            (V::Uint64, LogicalType::BIGINT),
            (V::Uint128, LogicalType::BIGINT),
            (V::Int128, LogicalType::BIGINT),
        ];
        let mut highest = 0;
        let mut best = None;
        for (type_id, ty) in candidates {
            let count = self.count(type_id);
            if count <= highest {
                continue;
            }
            if type_id == V::Decimal {
                if !self.decimal_consistent {
                    continue;
                }
                highest = count;
                best = Some(LogicalType::decimal(
                    self.decimal_width as u8,
                    self.decimal_scale as u8,
                ));
            } else {
                highest = count;
                best = Some(ty);
            }
        }
        let arrays = self.count(V::Array);
        let objects = self.count(V::Object);
        if depth >= MAX_SHREDDING_DEPTH && arrays.max(objects) > highest {
            return Some(LogicalType::variant());
        }
        if arrays > objects {
            if arrays > highest {
                let element = self.array.as_ref()?.shredded_type_at(depth + 1)?;
                return Some(LogicalType::list(element));
            }
        } else if objects > highest {
            let fields: Vec<(ByteString, LogicalType)> = self
                .object
                .as_ref()?
                .iter_in_map_order()
                .filter(|(name, _)| !name.is_empty())
                .filter_map(|(name, field)| field.shredded_type_at(depth + 1).map(|ty| (name.to_owned(), ty)))
                .collect();
            if fields.is_empty() {
                return None;
            }
            return Some(LogicalType::struct_type(fields));
        }
        best
    }
}

/// `ConvertShreddingTypeRecursive`'s check of an explicit `SHREDDING` type.
pub fn check_shredding_type(ty: &LogicalType) -> Result<()> {
    match ty.id() {
        LogicalTypeId::Variant => Ok(()),
        LogicalTypeId::Struct => ty
            .struct_children()
            .unwrap_or_default()
            .iter()
            .try_for_each(|(_, child)| check_shredding_type(child)),
        LogicalTypeId::List => check_shredding_type(ty.child_type().unwrap_or(&LogicalType::INVALID)),
        // The values are written without further conversion or validation, so types with an
        // alias (e.g. JSON) and types without a Parquet typed_value cannot be shredded on.
        _ if !ty.is_nested()
            && (ty.alias().is_some() || matches!(ty.id(), LogicalTypeId::Bit | LogicalTypeId::Bignum)) =>
        {
            Err(Error::binder(format!(
                "VARIANT cannot be shredded on type {ty} in Parquet"
            )))
        }
        _ if !ty.is_nested() => Ok(()),
        _ => Err(Error::binder(format!(
            "VARIANT can only be shredded on LIST/STRUCT/ANY/non-nested type, not {ty}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::variant::{VariantData, encode_value};
    use crate::{SelectionVector, Value};

    /// The rows NULL, 7, {'raw': [NULL, a blob]} and ['text', false].
    fn variants() -> Vector {
        let mixed = |items: &[Value]| {
            let items = items
                .iter()
                .map(|item| {
                    encode_value(item)
                        .unwrap()
                        .unwrap_or_else(|| Value::null(LogicalType::variant()))
                })
                .collect();
            Value::list(LogicalType::variant(), items)
        };
        let raw = mixed(&[Value::null(LogicalType::SQLNULL), Value::blob(&[0, 255])]);
        let values = [
            Value::null(LogicalType::INTEGER),
            Value::integer(7),
            Value::struct_value(vec![("raw".into(), raw)]),
            mixed(&[Value::varchar("text"), Value::boolean(false)]),
        ];
        let rows: Vec<Option<VariantData>> = values
            .iter()
            .map(|value| {
                encode_value(value)
                    .unwrap()
                    .and_then(|value| VariantData::from_value(&value).unwrap())
            })
            .collect();
        VariantData::write_vector(&rows, &LogicalType::variant())
    }

    #[test]
    fn vector_input_matches_value_input_for_nested_selections_and_constants() {
        let flat = variants();
        let first = flat.slice(&SelectionVector::new(vec![3, 0, 2, 1, 2, 0]));
        let second = first.slice(&SelectionVector::new(vec![5, 4, 0, 2, 3, 1]));
        let constant = Vector::constant(&flat.get_value(2)).unwrap();
        let repeated = flat.reference_row(2, 6).unwrap();
        let ty = crate::parquet_variant::storage_type();
        let encoded = to_parquet_variant(&flat, 4, None, &ty).unwrap();
        for (vector, rows) in [
            (&flat, vec![0, 1, 2, 3]),
            (&first, vec![3, 0, 2, 1, 2, 0]),
            (&second, vec![0, 2, 3, 2, 1, 0]),
            (&constant, vec![2; 6]),
            (&repeated, vec![2; 6]),
        ] {
            let output = to_parquet_variant(vector, rows.len(), None, &ty).unwrap();
            for (row, &source) in rows.iter().enumerate() {
                assert_eq!(
                    VariantData::from_vector(vector, row).unwrap(),
                    VariantData::from_value(&flat.get_value(source)).unwrap()
                );
                assert_eq!(output.get_value(row), encoded.get_value(source));
            }
        }
    }

    #[test]
    fn parquet_variant_preserves_null_encoding_and_outer_alias_behavior() {
        let ty = crate::parquet_variant::storage_type().with_alias("PARQUET_VARIANT");
        let boolean = Value::boolean(true);
        let rows = [
            None,
            VariantData::from_value(&encode_value(&boolean).unwrap().unwrap()).unwrap(),
        ];
        let rows = VariantData::write_vector(&rows, &LogicalType::variant());
        let output = to_parquet_variant(&rows, 2, None, &ty).unwrap();
        assert_eq!(output.logical_type(), &ty);
        let blobs = |row: usize| {
            let fields = output.struct_children().unwrap();
            (fields[0].get_value(row), fields[1].get_value(row))
        };
        assert_eq!(blobs(0), (Value::blob(&[1, 0, 0]), Value::blob(&[0])));
        assert_eq!(blobs(1), (Value::blob(&[1, 0, 0]), Value::blob(&[4])));
        let shredded = LogicalType::struct_type(vec![
            ("metadata".into(), LogicalType::BLOB),
            ("value".into(), LogicalType::BLOB),
            ("typed_value".into(), LogicalType::BOOLEAN),
        ]);
        let output = to_parquet_variant(&rows, 2, Some(&LogicalType::BOOLEAN), &shredded).unwrap();
        assert_eq!(
            [output.get_value(0), output.get_value(1)],
            [
                Value::struct_value(vec![
                    ("metadata".into(), Value::blob(&[1, 0, 0])),
                    ("value".into(), Value::blob(&[0])),
                    ("typed_value".into(), Value::null(LogicalType::BOOLEAN))
                ]),
                Value::struct_value(vec![
                    ("metadata".into(), Value::blob(&[1, 0, 0])),
                    ("value".into(), Value::null(LogicalType::BLOB)),
                    ("typed_value".into(), Value::boolean(true))
                ]),
            ]
        );
    }
}
