//! Arrays, composite values and the geometric types that are lists of coordinates.
use super::{Decoder, Fields};
use crate::rows::{Field, out_of_buffer};
use roastedduck_common::{Error, Result};
use roastedduck_types::{ListEntry, LogicalType, Vector};

/// How many coordinates a geometric value has.
#[derive(Clone, Copy, Debug)]
pub(super) enum Shape {
    Fixed(usize),
    /// A flag for closed paths, and then the number of points.
    Path,
    /// The number of points.
    Polygon,
}

/// Reads the parts of one value.
struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
    end: usize,
}

impl<'a> Cursor<'a> {
    fn new(fields: Fields<'a>, field: Field) -> Self {
        Self {
            bytes: fields.bytes,
            position: field.start,
            end: field.start + field.length as usize,
        }
    }
    fn u8(&mut self) -> Result<u8> {
        self.take::<1>().map(|[byte]| byte)
    }
    fn u32(&mut self) -> Result<u32> {
        self.take().map(u32::from_be_bytes)
    }
    fn f64(&mut self) -> Result<f64> {
        self.take().map(f64::from_be_bytes)
    }
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let value = self.bytes[self.position..self.end]
            .first_chunk::<N>()
            .ok_or_else(|| out_of_buffer("ReadInteger"))?;
        self.position += N;
        Ok(*value)
    }
    /// A length and that many bytes.
    fn field(&mut self) -> Result<Field> {
        let length = self.u32()?.cast_signed();
        let field = Field {
            start: self.position,
            length,
        };
        let end = self.position + length.max(0) as usize;
        if end > self.end {
            return Err(out_of_buffer("ReadString"));
        }
        self.position = end;
        Ok(field)
    }
    fn remaining(&self) -> usize {
        self.end - self.position
    }
}

/// Makes room for `count` more elements in a list vector and returns the number it has.
fn reserve(vector: &mut Vector, count: usize) -> usize {
    let (capacity, size) = vector
        .list_child()
        .map_or((0, 0), |(child, size)| (child.row_capacity(), size));
    if size + count > capacity
        && let Some(child) = vector.list_child_mut()
    {
        child.resize((size + count).max(capacity * 2));
    }
    size
}

fn set_entry(vector: &mut Vector, row: usize, offset: usize, length: usize) {
    vector.values_mut::<ListEntry>()[row] = ListEntry::new(offset, length);
}

pub(super) fn coordinates(
    shape: Shape,
    fields: Fields<'_>,
    vector: &mut Vector,
    offset: usize,
) -> Result<()> {
    for row in 0..fields.len() {
        let field = fields.get(row);
        if field.length < 0 {
            vector.set_null(offset + row);
            continue;
        }
        let mut cursor = Cursor::new(fields, field);
        let count = match shape {
            _ if field.length == 0 => 0,
            Shape::Fixed(count) => count,
            Shape::Path => {
                cursor.u8()?;
                cursor.u32()? as usize * 2
            }
            Shape::Polygon => cursor.u32()? as usize * 2,
        };
        if count > cursor.remaining() / 8 {
            return Err(out_of_buffer("ReadInteger"));
        }
        let size = reserve(vector, count);
        if let Some(child) = vector.list_child_mut() {
            for value in &mut child.values_mut::<f64>()[size..size + count] {
                *value = cursor.f64()?;
            }
        }
        set_entry(vector, offset + row, size, count);
        vector.set_list_size(size + count);
    }
    Ok(())
}

/// How many elements Postgres allows in an array.
const MAX_ELEMENTS: usize = 0x7ff_ffff;

pub(super) fn arrays(
    ty: &LogicalType,
    element: &Decoder,
    dimensions: usize,
    fields: Fields<'_>,
    vector: &mut Vector,
    offset: usize,
) -> Result<()> {
    let mut elements = Vec::new();
    // The elements of all rows are decoded together, after those that are already there.
    for row in 0..fields.len() {
        let field = fields.get(row);
        if field.length < 0 {
            vector.set_null(offset + row);
            continue;
        }
        let size = vector.list_child().map_or(0, |(_, size)| size);
        if field.length == 0 {
            set_entry(vector, offset + row, size, 0);
            continue;
        }
        if field.length < 12 {
            return Err(Error::invalid_input(format!(
                "Postgres binary reader - expected at least 12 bytes for an array header of type {ty}, got {}",
                field.length
            )));
        }
        let mut cursor = Cursor::new(fields, field);
        let actual = cursor.u32()? as usize;
        // Whether there are NULLs, and the type of the elements.
        cursor.u32()?;
        cursor.u32()?;
        if actual == 0 {
            set_entry(vector, offset + row, size, 0);
            continue;
        }
        if actual != dimensions {
            return Err(Error::invalid_input(format!(
                "Expected an array with {dimensions} dimensions, but this array has {actual} dimensions. The array stored in Postgres does not match the schema. Postgres does not enforce that arrays match the provided schema but DuckDB requires this.\nSet pg_array_as_varchar=true to read the array as a varchar instead."
            )));
        }
        let mut lengths = Vec::with_capacity(actual);
        let mut count = 1usize;
        // Lists without elements take no bytes, but they take memory here.
        let mut most = 0;
        for _ in 0..actual {
            let length = cursor.u32()? as usize;
            // Its lower bound: lists start at 1.
            cursor.u32()?;
            count = count.saturating_mul(length);
            most = most.max(count);
            lengths.push(length);
        }
        if count > cursor.remaining() / 4 || most > MAX_ELEMENTS {
            return Err(out_of_buffer("ReadInteger"));
        }
        add_lists(vector, offset + row, 1, &lengths);
        for _ in 0..count {
            elements.push(cursor.field()?);
        }
    }
    let mut leaf = vector;
    for _ in 1..dimensions {
        let Some(child) = leaf.list_child_mut() else {
            return Err(Error::internal(
                "Postgres array has fewer dimensions than its type",
            ));
        };
        leaf = child;
    }
    let size = leaf.list_child().map_or(0, |(_, size)| size) - elements.len();
    if let Some(child) = leaf.list_child_mut()
        && !elements.is_empty()
    {
        let elements = Fields {
            bytes: fields.bytes,
            all: &elements,
            first: 0,
            stride: 1,
        };
        element.decode(elements, child, size)?;
    }
    Ok(())
}

/// Gives `count` lists from `row` the first of the lengths, and their elements the next
/// ones. The innermost elements are left to be decoded.
fn add_lists(vector: &mut Vector, row: usize, count: usize, lengths: &[usize]) {
    let Some((&length, inner)) = lengths.split_first() else {
        return;
    };
    let size = reserve(vector, count * length);
    for list in 0..count {
        set_entry(vector, row + list, size + list * length, length);
    }
    vector.set_list_size(size + count * length);
    if !inner.is_empty()
        && let Some(child) = vector.list_child_mut()
    {
        add_lists(child, size, count * length, inner);
    }
}

pub(super) fn composites(
    children: &[Decoder],
    fields: Fields<'_>,
    vector: &mut Vector,
    offset: usize,
) -> Result<()> {
    let mut parts = Vec::with_capacity(fields.len() * children.len());
    for row in 0..fields.len() {
        let field = fields.get(row);
        if field.length < 0 {
            vector.set_null(offset + row);
            // The fields of a NULL value are NULL as well.
            parts.extend(children.iter().map(|_| field));
            continue;
        }
        let mut cursor = Cursor::new(fields, field);
        let count = cursor.u32()? as usize;
        if count != children.len() {
            return Err(Error::internal(format!(
                "Mismatch in entry count: expected {} but got {count}",
                children.len()
            )));
        }
        for _ in 0..count {
            // The type of the field.
            cursor.u32()?;
            parts.push(cursor.field()?);
        }
    }
    let Some(vectors) = vector.struct_children_mut() else {
        return Err(Error::internal(
            "Postgres composite value read into a scalar vector",
        ));
    };
    if parts.is_empty() {
        return Ok(());
    }
    for (index, (child, vector)) in children.iter().zip(vectors).enumerate() {
        let column = Fields {
            bytes: fields.bytes,
            all: &parts,
            first: index,
            stride: children.len(),
        };
        child.decode(column, vector, offset)?;
    }
    Ok(())
}
