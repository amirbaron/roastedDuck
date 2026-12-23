//! VARIANT vectors read, extracted and built in place (DuckDB's `UnifiedVariantVectorData`,
//! `VariantUtils::VariantExtract` and `VariantBuilder`), without a copy of each row.
#![allow(
    clippy::inline_always,
    reason = "called several times for each value; the callers' loops need them inlined"
)]

use roastedduck_common::{Error, Result};

use crate::variant::{
    VariantAccess, VariantChild, VariantData, VariantEntry, VariantLogicalType, VariantPathComponent,
    decimal_size, malformed_vector, varint_encode,
};
use crate::{
    ListEntry, LogicalType, NativeType, Sel, SelectionVector, StringHeap, StringT, Unified, ValidityMask,
    Vector,
};

/// The values of a field or of the elements of a LIST field.
#[derive(Clone, Copy, Debug)]
struct Elements<'a, T> {
    /// The values, if they are stored one after the other without NULLs, as they mostly are.
    plain: Option<&'a [T]>,
    /// The slots of the STRUCT the values are a field of; all of them for other elements.
    parent: Sel<'a>,
    values: Unified<'a, T>,
}

impl<'a, T: NativeType> Elements<'a, T> {
    fn new(parent: Sel<'a>, vector: &'a Vector) -> Self {
        let values = vector.unified();
        let is_plain =
            matches!((parent, values.sel), (Sel::Identity, Sel::Identity)) && values.validity.is_all_valid();
        Self {
            plain: is_plain.then_some(values.values),
            parent,
            values,
        }
    }

    /// Field `index` of the STRUCT elements `vector`.
    fn field(vector: &'a Vector, index: usize) -> Result<Self> {
        let field = vector
            .struct_children()
            .and_then(|fields| fields.get(index))
            .ok_or_else(malformed_vector)?;
        Ok(Self::new(vector.sel(), field))
    }

    /// Where the value of element `index` is in the storage; `None` for NULL.
    #[inline(always)]
    fn position(&self, index: usize) -> Option<usize> {
        if self.plain.is_some() {
            return Some(index);
        }
        let slot = self.values.slot(self.parent.slot(index));
        self.values.validity.is_valid(slot).then_some(slot)
    }

    /// The value of element `index`; `None` for NULL.
    #[inline(always)]
    fn get(&self, index: usize) -> Option<T> {
        match self.plain {
            Some(values) => Some(values[index]),
            None => self.values.get(self.parent.slot(index)),
        }
    }
}

/// The rows and the elements of the LIST field `list`.
fn list_field(list: &Vector) -> Result<(Elements<'_, ListEntry>, &Vector)> {
    let (child, _) = list.list_child().ok_or_else(malformed_vector)?;
    Ok((Elements::new(Sel::Identity, list), child))
}

/// A VARIANT vector, or one with the layout of a VARIANT, read row by row in place whatever
/// its representation (DuckDB's `UnifiedVariantVectorData`).
#[derive(Clone, Copy, Debug)]
pub struct VariantVectorView<'a> {
    rows: Sel<'a>,
    validity: &'a ValidityMask,
    key_lists: Elements<'a, ListEntry>,
    keys: Elements<'a, StringT>,
    key_strings: &'a Vector,
    child_lists: Elements<'a, ListEntry>,
    child_keys: Elements<'a, u32>,
    child_values: Elements<'a, u32>,
    value_lists: Elements<'a, ListEntry>,
    type_ids: Elements<'a, u8>,
    byte_offsets: Elements<'a, u32>,
    data: Elements<'a, StringT>,
    data_strings: &'a Vector,
}

impl<'a> VariantVectorView<'a> {
    pub fn new(vector: &'a Vector) -> Result<Self> {
        let [keys, children, values, data] = vector.struct_children().ok_or_else(malformed_vector)? else {
            return Err(malformed_vector());
        };
        let (key_lists, key_strings) = list_field(keys)?;
        let (child_lists, children) = list_field(children)?;
        let (value_lists, values) = list_field(values)?;
        Ok(Self {
            rows: vector.sel(),
            validity: vector.validity(),
            key_lists,
            keys: Elements::new(Sel::Identity, key_strings),
            key_strings,
            child_lists,
            child_keys: Elements::field(children, 0)?,
            child_values: Elements::field(children, 1)?,
            value_lists,
            type_ids: Elements::field(values, 0)?,
            byte_offsets: Elements::field(values, 1)?,
            data: Elements::new(Sel::Identity, data),
            data_strings: data,
        })
    }

    /// The VARIANT in row `row`; `None` for NULL.
    #[inline]
    pub fn row(&'a self, row: usize) -> Option<VariantRow<'a>> {
        let slot = self.rows.slot(row);
        self.validity.is_valid(slot).then(|| self.slot(slot))
    }

    /// Whether row `row` is NULL.
    #[inline]
    pub fn is_null(&self, row: usize) -> bool {
        !self.validity.is_valid(self.rows.slot(row))
    }

    /// The key at `position` of the keys of all rows.
    #[inline]
    fn key_string(&self, position: usize) -> &'a [u8] {
        let keys = &self.keys.values;
        self.key_strings.string_value(&keys.values[keys.slot(position)])
    }

    /// The VARIANT in slot `slot` of the vector's storage, which must not be NULL.
    #[inline]
    fn slot(&'a self, slot: usize) -> VariantRow<'a> {
        VariantRow {
            vector: self,
            slot,
            values: self.value_lists.get(slot).unwrap_or_default(),
        }
    }
}

/// One VARIANT of a [`VariantVectorView`].
#[derive(Clone, Copy, Debug)]
pub struct VariantRow<'a> {
    vector: &'a VariantVectorView<'a>,
    slot: usize,
    values: ListEntry,
}

/// The position in its child vector of element `index` of a list.
#[inline]
fn element(list: ListEntry, index: u32) -> Option<usize> {
    (u64::from(index) < list.length).then(|| (list.offset + u64::from(index)) as usize)
}

impl<'a> VariantRow<'a> {
    #[inline]
    fn key_list(&self) -> ListEntry {
        self.vector.key_lists.get(self.slot).unwrap_or_default()
    }

    #[inline]
    fn child_list(&self) -> ListEntry {
        self.vector.child_lists.get(self.slot).unwrap_or_default()
    }

    /// The payloads of the values.
    #[inline(always)]
    fn payloads(&self) -> &'a [u8] {
        let position = self.vector.data.position(self.slot);
        position.map_or(&[], |position| {
            self.vector
                .data_strings
                .string_value(&self.vector.data.values.values[position])
        })
    }

    /// The keys, whether children use them or not.
    pub fn keys(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + Clone + use<'a> {
        let vector = self.vector;
        self.key_list()
            .range()
            .map(|position| vector.key_string(position))
    }

    /// Entry `index` of the keys.
    #[inline]
    pub fn key_bytes(&self, index: u32) -> Result<&'a [u8]> {
        element(self.key_list(), index)
            .map(|position| self.vector.key_string(position))
            .ok_or_else(|| Error::internal("VARIANT key index out of range"))
    }

    /// The number of entries in `children`.
    pub fn child_count(&self) -> u32 {
        self.child_list().length as u32
    }

    /// The position of value `index` in the values of all rows.
    #[inline(always)]
    fn value_position(&self, index: u32) -> Result<usize> {
        element(self.values, index).ok_or_else(|| Error::internal("VARIANT value index out of range"))
    }

    /// A copy of the row.
    pub fn to_data(&self) -> Result<VariantData> {
        Ok(VariantData {
            keys: self.keys().map(Into::into).collect(),
            children: (0..self.child_count())
                .map(|index| self.child_at(index))
                .collect::<Result<_>>()?,
            values: (0..self.value_count())
                .map(|index| {
                    Ok(VariantEntry {
                        type_id: self.type_tag(index)?,
                        byte_offset: self.byte_offset(index)?,
                    })
                })
                .collect::<Result<_>>()?,
            data: self.payloads().to_vec(),
        })
    }
}

impl VariantAccess for VariantRow<'_> {
    #[inline(always)]
    fn type_tag(&self, value_index: u32) -> Result<u8> {
        let position = self.value_position(value_index)?;
        self.vector.type_ids.get(position).ok_or_else(malformed_vector)
    }

    #[inline(always)]
    fn byte_offset(&self, value_index: u32) -> Result<u32> {
        let position = self.value_position(value_index)?;
        self.vector
            .byte_offsets
            .get(position)
            .ok_or_else(malformed_vector)
    }

    #[inline]
    fn child_at(&self, index: u32) -> Result<VariantChild> {
        let position = element(self.child_list(), index)
            .ok_or_else(|| Error::internal("VARIANT child index out of range"))?;
        Ok(VariantChild {
            keys_index: self.vector.child_keys.get(position),
            values_index: self
                .vector
                .child_values
                .get(position)
                .ok_or_else(malformed_vector)?,
        })
    }

    #[inline]
    fn key(&self, index: u32) -> Result<&[u8]> {
        self.key_bytes(index)
    }

    #[inline]
    fn data(&self) -> &[u8] {
        self.payloads()
    }

    #[inline]
    fn key_count(&self) -> u32 {
        self.key_list().length as u32
    }

    #[inline]
    fn value_count(&self) -> u32 {
        self.values.length as u32
    }
}

/// `VariantUtils::VariantExtract`: each row's VARIANT rooted at the value `path` leads to;
/// NULL where a level is not an OBJECT (ARRAY), lacks the child, or the value is a VARIANT
/// NULL. Like DuckDB's, the result shares the keys, children and data of the input and only
/// remaps value 0 of each row.
pub fn extract(input: &Vector, path: &[VariantPathComponent], count: usize) -> Result<Vector> {
    if let Some(shredded) = input.shredded_data() {
        return shredded.extract(path, count);
    }
    let view = VariantVectorView::new(input)?;
    let rows = if input.is_constant() { count.min(1) } else { count };
    let slots = (0..rows).map(|row| view.rows.slot(row) + 1).max().unwrap_or(0);
    // The value each referenced slot is rooted at; `None` for NULL results.
    let mut roots: Vec<Option<u32>> = vec![None; slots];
    for row in 0..rows {
        if let Some(variant) = view.row(row) {
            roots[view.rows.slot(row)] = variant.find_path(path)?;
        }
    }
    let mut fields = input.struct_children().ok_or_else(malformed_vector)?.to_vec();
    root_values(&mut fields[2], &roots)?;
    let mut result = Vector::flat_with_children(LogicalType::variant(), fields, slots.max(1));
    let nulls: Vec<usize> = (0..slots).filter(|&slot| roots[slot].is_none()).collect();
    result.set_rows_null(&nulls);
    Ok(match input.sel() {
        Sel::Identity => result,
        Sel::Constant => {
            result.make_constant();
            result
        }
        Sel::Indices(indices) => result.slice(&SelectionVector::new(indices.to_vec())),
    })
}

/// Makes the values `roots` the first of their rows in `values`, the `values` field of a VARIANT
/// vector.
fn root_values(values: &mut Vector, roots: &[Option<u32>]) -> Result<()> {
    if roots.iter().flatten().all(|&root| root == 0) {
        return Ok(());
    }
    values.flatten(roots.len());
    let positions: Vec<(usize, usize)> = values
        .values::<ListEntry>()
        .iter()
        .zip(roots)
        .filter_map(|(&entry, &root)| Some((entry.offset as usize, element(entry, root?)?)))
        .collect();
    let (_, count) = values.list_child().ok_or_else(malformed_vector)?;
    let entries = values.list_child_mut().ok_or_else(malformed_vector)?;
    entries.flatten(count);
    let [type_ids, byte_offsets] = entries.struct_children_mut().ok_or_else(malformed_vector)? else {
        return Err(malformed_vector());
    };
    type_ids.flatten(count);
    byte_offsets.flatten(count);
    let type_ids = type_ids.values_mut::<u8>();
    let byte_offsets = byte_offsets.values_mut::<u32>();
    for (root, value) in positions {
        type_ids[root] = type_ids[value];
        byte_offsets[root] = byte_offsets[value];
    }
    Ok(())
}

/// The `keys_index` of a child of an ARRAY, which has no key (`VARIANT_INVALID_KEY`).
pub const ARRAY_CHILD: u32 = u32::MAX;

/// How many keys, children, values and data bytes a VARIANT has.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RowSizes {
    pub(crate) keys: u32,
    pub(crate) children: u32,
    pub(crate) values: u32,
    pub(crate) data: u32,
}

/// Where a row begins in the lists of a [`VariantVectorBuilder`]. It ends where the next one
/// begins.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RowStart {
    pub(crate) keys: usize,
    pub(crate) children: usize,
    pub(crate) values: usize,
    pub(crate) data: usize,
    pub(crate) null: bool,
}

/// Builds a vector with the VARIANT layout. Its lists hold the rows one after the other, so
/// rows cost no allocations of their own.
///
/// Indexes and offsets are those stored in a VARIANT: they count from the start of the row.
#[derive(Debug, Default)]
pub struct VariantVectorBuilder {
    pub(crate) rows: Vec<RowStart>,
    pub(crate) keys: Vec<StringT>,
    /// The bytes of the keys.
    pub(crate) key_heap: StringHeap,
    /// The keys of the children, [`ARRAY_CHILD`] for those without one.
    pub(crate) child_keys: Vec<u32>,
    pub(crate) child_values: Vec<u32>,
    pub(crate) type_ids: Vec<u8>,
    pub(crate) byte_offsets: Vec<u32>,
    pub(crate) data: Vec<u8>,
}

impl VariantVectorBuilder {
    /// A builder for about `rows` rows.
    pub fn with_capacity(rows: usize) -> Self {
        Self {
            rows: Vec::with_capacity(rows),
            type_ids: Vec::with_capacity(rows),
            byte_offsets: Vec::with_capacity(rows),
            ..Self::default()
        }
    }

    /// A builder that has all its rows already, with sizes `sizes`, to be written by index.
    pub(crate) fn with_rows(sizes: &[RowSizes]) -> Self {
        let mut end = RowStart::default();
        let rows = sizes
            .iter()
            .map(|size| {
                let start = end;
                end.keys += size.keys as usize;
                end.children += size.children as usize;
                end.values += size.values as usize;
                end.data += size.data as usize;
                start
            })
            .collect();
        Self {
            rows,
            keys: vec![StringT::default(); end.keys],
            key_heap: StringHeap::default(),
            child_keys: vec![0; end.children],
            child_values: vec![0; end.children],
            type_ids: vec![0; end.values],
            byte_offsets: vec![0; end.values],
            data: vec![0; end.data],
        }
    }

    /// Where the last row begins.
    fn row(&self) -> RowStart {
        self.rows.last().copied().unwrap_or_default()
    }

    /// Begins a row, which ends the one before it.
    pub fn start_row(&mut self) {
        self.rows.push(RowStart {
            keys: self.keys.len(),
            children: self.child_values.len(),
            values: self.type_ids.len(),
            data: self.data.len(),
            null: false,
        });
    }

    /// Adds a NULL row.
    pub fn push_null(&mut self) {
        self.start_row();
        if let Some(row) = self.rows.last_mut() {
            row.null = true;
        }
    }

    /// Makes the last row NULL and drops what it has so far.
    pub fn clear_row(&mut self) {
        let row = self.row();
        self.rows.pop();
        self.keys.truncate(row.keys);
        self.child_keys.truncate(row.children);
        self.child_values.truncate(row.children);
        self.type_ids.truncate(row.values);
        self.byte_offsets.truncate(row.values);
        self.data.truncate(row.data);
        self.push_null();
    }

    /// The number of values of the last row.
    pub fn value_count(&self) -> Result<u32> {
        u32_of(self.type_ids.len() - self.row().values)
    }

    /// Adds a key to the last row; returns its index.
    pub fn push_key(&mut self, key: &[u8]) -> Result<u32> {
        let key = self.key_heap.add(key);
        self.push_key_string(key)
    }

    fn push_key_string(&mut self, key: StringT) -> Result<u32> {
        let index = u32_of(self.keys.len() - self.row().keys)?;
        self.keys.push(key);
        Ok(index)
    }

    /// Adds `count` empty keys to the last row, to be set with [`Self::set_key`]; returns the
    /// index of the first.
    pub(crate) fn push_empty_keys(&mut self, count: usize) -> Result<u32> {
        let end = self.keys.len();
        let index = u32_of(end - self.row().keys)?;
        u32_of(index as usize + count)?;
        self.keys.resize(end + count, StringT::default());
        Ok(index)
    }

    /// Makes `key` key `index` of the last row.
    pub(crate) fn set_key(&mut self, index: u32, key: &[u8]) {
        let position = self.row().keys + index as usize;
        self.keys[position] = self.key_heap.add(key);
    }

    /// Adds `count` children to the last row; returns the index of the first.
    fn push_children(&mut self, count: usize) -> Result<u32> {
        let end = self.child_values.len();
        let index = u32_of(end - self.row().children)?;
        u32_of(index as usize + count)?;
        self.child_values.resize(end + count, 0);
        self.child_keys.resize(end + count, ARRAY_CHILD);
        Ok(index)
    }

    /// Makes child `index` of the last row point at the key and value.
    pub fn set_child(&mut self, index: u32, child: VariantChild) {
        let position = self.row().children + index as usize;
        self.child_keys[position] = child.keys_index.unwrap_or(ARRAY_CHILD);
        self.child_values[position] = child.values_index;
    }

    /// Adds a value of `type_id` to the last row, whose data is appended next.
    fn push_value(&mut self, type_id: VariantLogicalType) -> Result<()> {
        self.byte_offsets.push(u32_of(self.data.len() - self.row().data)?);
        self.type_ids.push(type_id as u8);
        Ok(())
    }

    /// Adds a scalar with the data `payload` to the last row.
    pub fn push_scalar(&mut self, type_id: VariantLogicalType, payload: &[u8]) -> Result<()> {
        self.push_value(type_id)?;
        self.data.extend_from_slice(payload);
        Ok(())
    }

    /// Adds a scalar that is stored as its length and its bytes, like a VARCHAR, to the last row.
    pub fn push_string(&mut self, type_id: VariantLogicalType, bytes: &[u8]) -> Result<()> {
        self.push_value(type_id)?;
        varint_encode(bytes.len() as u64, &mut self.data);
        self.data.extend_from_slice(bytes);
        Ok(())
    }

    /// Adds a DECIMAL to the last row, whose unscaled value is stored in as many of the
    /// little-endian bytes `unscaled` as its width needs.
    pub fn push_decimal(&mut self, width: u8, scale: u8, unscaled: &[u8]) -> Result<()> {
        self.push_value(VariantLogicalType::Decimal)?;
        self.data.extend_from_slice(&[width, scale]);
        self.data
            .extend_from_slice(&unscaled[..decimal_size(width.into())?]);
        Ok(())
    }

    /// Adds an OBJECT or ARRAY to the last row with `count` children, to be set with
    /// [`Self::set_child`]; returns the index of the first.
    pub fn push_container(&mut self, type_id: VariantLogicalType, count: usize) -> Result<u32> {
        self.push_value(type_id)?;
        varint_encode(count as u64, &mut self.data);
        let first_child = self.push_children(count)?;
        if count > 0 {
            varint_encode(first_child.into(), &mut self.data);
        }
        Ok(first_child)
    }

    /// Adds a copy of a VARIANT (`None` for NULL).
    pub fn push_variant(&mut self, row: Option<&VariantData>) {
        let Some(row) = row else {
            self.push_null();
            return;
        };
        self.start_row();
        for key in &row.keys {
            let key = self.key_heap.add(key.as_bytes());
            self.keys.push(key);
        }
        for child in &row.children {
            self.child_keys.push(child.keys_index.unwrap_or(ARRAY_CHILD));
            self.child_values.push(child.values_index);
        }
        for value in &row.values {
            self.type_ids.push(value.type_id);
            self.byte_offsets.push(value.byte_offset);
        }
        self.data.extend_from_slice(&row.data);
    }

    /// The rows as a flat vector of type `ty`, a VARIANT or its unshredded STRUCT.
    pub fn finish(self, ty: &LogicalType) -> Vector {
        let count = self.rows.len();
        let field_type = |index: usize| {
            ty.struct_children()
                .and_then(|fields| fields.get(index))
                .map_or(LogicalType::INVALID, |(_, field)| field.clone())
        };
        let entries = |start: fn(&RowStart) -> usize, end: usize| -> Vec<ListEntry> {
            let ends = self.rows.iter().skip(1).map(start).chain([end]);
            self.rows
                .iter()
                .zip(ends)
                .map(|(row, end)| ListEntry::new(start(row), end - start(row)))
                .collect()
        };
        // A LIST field of STRUCTs of two fields.
        let pairs = |index: usize, entries: &[ListEntry], fields: Vec<Vector>, count: usize| {
            let list = field_type(index);
            let element = list.child_type().cloned().unwrap_or_default();
            let elements = Vector::flat_with_children(element, fields, count.max(1));
            Vector::flat_list(list, entries, elements, count)
        };

        let mut keys = Vector::flat_from_slice(LogicalType::VARCHAR, &self.keys);
        keys.add_heap(self.key_heap);
        let key_entries = entries(|row| row.keys, self.keys.len());
        let keys = Vector::flat_list(field_type(0), &key_entries, keys, self.keys.len());

        let mut keys_index = Vector::flat_from_slice(LogicalType::UINTEGER, &self.child_keys);
        let is_array_child = |&key: &u32| key == ARRAY_CHILD;
        if self.child_keys.iter().any(is_array_child) {
            let words = self
                .child_keys
                .chunks(64)
                .map(|keys| {
                    keys.iter().enumerate().fold(0, |word, (bit, key)| {
                        word | u64::from(!is_array_child(key)) << bit
                    })
                })
                .collect();
            keys_index.set_validity(ValidityMask::from_words(words));
        }
        let values_index = Vector::flat_from_slice(LogicalType::UINTEGER, &self.child_values);
        let child_entries = entries(|row| row.children, self.child_values.len());
        let children = pairs(
            1,
            &child_entries,
            vec![keys_index, values_index],
            self.child_values.len(),
        );

        let type_ids = Vector::flat_from_slice(LogicalType::UTINYINT, &self.type_ids);
        let byte_offsets = Vector::flat_from_slice(LogicalType::UINTEGER, &self.byte_offsets);
        let value_entries = entries(|row| row.values, self.type_ids.len());
        let values = pairs(
            2,
            &value_entries,
            vec![type_ids, byte_offsets],
            self.type_ids.len(),
        );

        let data_entries = entries(|row| row.data, self.data.len());
        let heap = StringHeap::from_bytes(self.data);
        let strings: Vec<StringT> = data_entries
            .iter()
            .map(|entry| heap.string_at(entry.offset as usize, entry.length as usize))
            .collect();
        let mut data = Vector::flat_from_slice(field_type(3), &strings);
        data.add_heap(heap);

        let mut result =
            Vector::flat_with_children(ty.clone(), vec![keys, children, values, data], count.max(1));
        let nulls: Vec<usize> = (0..count).filter(|&row| self.rows[row].null).collect();
        result.set_rows_null(&nulls);
        result
    }
}

fn u32_of(value: usize) -> Result<u32> {
    u32::try_from(value).map_err(|_| Error::internal("VARIANT exceeds 4 GiB"))
}
