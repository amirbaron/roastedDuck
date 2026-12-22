//! Decodes the rows of a block into vectors.

use roastedduck_common::{Error, Result, stack};
use roastedduck_types::{
    ListEntry, LogicalType, NativeType, StringHeap, StringT, Uuid, ValidityMask, Vector,
};

/// The errors of the hot paths are boxed, to keep their results small.
pub(super) type Decoded<T> = std::result::Result<T, Box<Error>>;

/// `avro_prefix_error`.
#[cold]
pub(super) fn prefixed(prefix: &str, error: Box<Error>) -> Box<Error> {
    Box::new(Error::new_bytes(
        error.kind(),
        roastedduck_common::byte_format!("{prefix}{}", error.raw_message_bytes()),
    ))
}

#[cold]
fn invalid(message: impl Into<String>) -> Box<Error> {
    Box::new(Error::invalid_input(message.into()))
}

/// Reads Avro's binary encoding.
#[derive(Debug)]
pub(super) struct Input<'a> {
    bytes: &'a [u8],
    position: usize,
    ran_out: bool,
}

impl<'a> Input<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            position: 0,
            ran_out: false,
        }
    }

    /// Goes on at `position` of `bytes`.
    pub(super) fn at(bytes: &'a [u8], position: usize) -> Self {
        Self {
            position,
            ..Self::new(bytes)
        }
    }

    pub(super) fn position(&self) -> usize {
        self.position
    }

    pub(super) fn is_finished(&self) -> bool {
        self.position == self.bytes.len()
    }

    /// Whether a read failed for lack of bytes.
    pub(super) fn ran_out(&self) -> bool {
        self.ran_out
    }

    #[cold]
    fn missing(&mut self, length: usize) -> Box<Error> {
        self.ran_out = true;
        invalid(format!("Cannot read {length} bytes from memory buffer"))
    }

    #[inline]
    pub(super) fn take(&mut self, length: usize) -> Decoded<&'a [u8]> {
        let Some(bytes) = self.bytes[self.position..].get(..length) else {
            return Err(self.missing(length));
        };
        self.position += length;
        Ok(bytes)
    }

    #[inline]
    fn array<const N: usize>(&mut self) -> Decoded<[u8; N]> {
        let Some(bytes) = self.bytes[self.position..].first_chunk::<N>() else {
            return Err(self.missing(N));
        };
        self.position += N;
        Ok(*bytes)
    }

    /// `read_long`: a zigzag variable-length integer.
    #[inline]
    pub(super) fn long(&mut self) -> Decoded<i64> {
        let mut value = match self.bytes.get(self.position) {
            Some(&byte) if byte < 0x80 => {
                self.position += 1;
                u64::from(byte)
            }
            _ => self.long_varint()?,
        };
        let sign = value & 1;
        value >>= 1;
        Ok((value ^ sign.wrapping_neg()) as i64)
    }

    fn long_varint(&mut self) -> Decoded<u64> {
        let mut value = 0;
        for shift in (0..70).step_by(7) {
            let [byte] = self.array()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(invalid("Varint too long"))
    }

    #[inline]
    fn int(&mut self) -> Decoded<i32> {
        i32::try_from(self.long()?).map_err(|_| invalid("Varint out of range for int type"))
    }

    /// `read_bytes`.
    #[inline]
    pub(super) fn bytes(&mut self) -> Decoded<&'a [u8]> {
        let length = self
            .long()
            .map_err(|error| prefixed("Cannot read bytes length: ", error))?;
        match usize::try_from(length) {
            Ok(length) => self.take(length),
            Err(_) => Err(invalid("Cannot allocate buffer for bytes value")),
        }
    }

    /// Calls `item` for each item of an array or map (`kind`), which come in blocks.
    #[inline]
    pub(super) fn blocks(
        &mut self,
        kind: &str,
        mut item: impl FnMut(&mut Self) -> Decoded<()>,
    ) -> Decoded<()> {
        loop {
            let count = self
                .long()
                .map_err(|error| prefixed(&format!("Cannot read {kind} block count: "), error))?;
            if count == 0 {
                return Ok(());
            }
            if count < 0 {
                // The size of the block in bytes, for readers that skip it.
                self.long()
                    .map_err(|error| prefixed(&format!("Cannot read {kind} block size: "), error))?;
            }
            for _ in 0..count.unsigned_abs() {
                item(self)?;
            }
        }
    }
}

/// The bytes a decimal is stored in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DecimalBytes {
    Fixed(usize),
    Variable,
}

/// How the values of a type are read (`AvroType`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Plan {
    /// No value but NULL, and no bytes.
    Null,
    Boolean,
    Int,
    Long,
    /// A 32-bit number whose type has 64 bits.
    IntAsLong,
    /// A 64-bit number whose type has 32 bits.
    LongAsInt,
    /// Milliseconds since midnight or 1970, for a type of microseconds.
    IntMillis,
    LongMillis,
    Float,
    Double,
    String,
    Bytes,
    Fixed(usize),
    Uuid,
    Decimal {
        width: u8,
        bytes: DecimalBytes,
    },
    Enum(usize),
    Record(Vec<Plan>),
    Array(Box<Plan>),
    Map(Box<Plan>),
    /// The branches, with the member of the result each is; NULL without one.
    Union(Vec<(Plan, Option<u8>)>),
}

impl Plan {
    /// The number of branches of a union that are not NULL.
    fn members(branches: &[(Self, Option<u8>)]) -> usize {
        branches.iter().filter(|(_, member)| member.is_some()).count()
    }

    /// The branch of the next value of a union.
    #[inline]
    pub(super) fn branch<'p>(
        branches: &'p [(Self, Option<u8>)],
        input: &mut Input<'_>,
    ) -> Decoded<&'p (Self, Option<u8>)> {
        let tag = input
            .long()
            .map_err(|error| prefixed("Cannot read union discriminant: ", error))?;
        usize::try_from(tag)
            .ok()
            .and_then(|tag| branches.get(tag))
            .ok_or_else(|| invalid(format!("Invalid union discriminant value: ({tag})")))
    }

    /// Reads past a value.
    pub(super) fn skip(&self, input: &mut Input<'_>) -> Decoded<()> {
        match self {
            Self::Null => {}
            Self::Boolean => drop(input.take(1)?),
            Self::Int | Self::IntAsLong | Self::IntMillis => drop(input.int()?),
            Self::Long | Self::LongAsInt | Self::LongMillis | Self::Enum(_) => drop(input.long()?),
            Self::Float => drop(input.take(4)?),
            Self::Double => drop(input.take(8)?),
            Self::String
            | Self::Bytes
            | Self::Decimal {
                bytes: DecimalBytes::Variable,
                ..
            } => drop(input.bytes()?),
            Self::Fixed(size)
            | Self::Decimal {
                bytes: DecimalBytes::Fixed(size),
                ..
            } => drop(input.take(*size)?),
            Self::Uuid => drop(input.take(16)?),
            Self::Record(fields) => stack::grow(|| fields.iter().try_for_each(|field| field.skip(input)))?,
            Self::Array(item) => stack::grow(|| input.blocks("array", |input| item.skip(input)))?,
            Self::Map(value) => stack::grow(|| {
                input.blocks("map", |input| {
                    input.bytes()?;
                    value.skip(input)
                })
            })?,
            Self::Union(branches) => {
                let (branch, _) = Plan::branch(branches, input)?;
                stack::grow(|| branch.skip(input))?;
            }
        }
        Ok(())
    }
}

/// The values of a column of a fixed-width type.
#[derive(Debug)]
pub(super) struct Values<T> {
    values: Vec<T>,
    nulls: Vec<u32>,
}

impl<T> Default for Values<T> {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            nulls: Vec::new(),
        }
    }
}

fn validity(nulls: &mut Vec<u32>, rows: usize) -> ValidityMask {
    let mut mask = ValidityMask::default();
    for row in nulls.drain(..) {
        mask.set_invalid(row as usize, rows);
    }
    mask
}

impl<T: NativeType + Default> Values<T> {
    #[inline]
    fn push(&mut self, value: T) {
        self.values.push(value);
    }

    #[inline]
    fn push_null(&mut self) {
        self.nulls.push(self.values.len() as u32);
        self.values.push(T::default());
    }

    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let rows = self.values.len();
        let mut vector = Vector::flat_for_overwrite(ty.clone(), rows.max(1));
        vector.values_mut::<T>()[..rows].copy_from_slice(&self.values);
        self.values.clear();
        vector.set_validity(validity(&mut self.nulls, rows.max(1)));
        vector
    }
}

/// The values of a VARCHAR or BLOB column.
#[derive(Debug, Default)]
pub(super) struct Strings {
    values: Values<StringT>,
    heap: StringHeap,
}

impl Strings {
    #[inline]
    fn push(&mut self, bytes: &[u8]) {
        let value = self.heap.add(bytes);
        self.values.push(value);
    }

    #[inline]
    fn push_text(&mut self, bytes: &[u8]) -> Decoded<()> {
        if !bytes.is_ascii() && std::str::from_utf8(bytes).is_err() {
            return Err(invalid("Avro file contains invalid unicode string"));
        }
        self.push(bytes);
        Ok(())
    }

    fn finish(&mut self, ty: &LogicalType) -> Vector {
        let mut vector = self.values.finish(ty);
        vector.add_heap(std::mem::take(&mut self.heap));
        vector
    }
}

/// The values read of a column (`ValueReader`).
#[derive(Debug)]
pub(super) enum Column {
    Null(usize),
    Boolean(Values<bool>),
    UInt8(Values<u8>),
    UInt16(Values<u16>),
    UInt32(Values<u32>),
    Int16(Values<i16>),
    Int32(Values<i32>),
    Int64(Values<i64>),
    Int128(Values<i128>),
    Float(Values<f32>),
    Double(Values<f64>),
    Uuid(Values<Uuid>),
    Strings(Strings),
    Struct {
        rows: usize,
        nulls: Vec<u32>,
        fields: Vec<Column>,
    },
    /// An array, also one of the entries of a map.
    List {
        entries: Values<ListEntry>,
        child: Box<Column>,
    },
    Map {
        entries: Values<ListEntry>,
        keys: Strings,
        values: Box<Column>,
        /// The entries that the maps have, once a map repeated a key.
        kept: Option<Vec<Option<u32>>>,
    },
    Union {
        tags: Values<u8>,
        members: Vec<Column>,
    },
}

/// The entries of a map to keep if some of its `keys` are repeated: a key keeps its first
/// place and gets its last value.
fn distinct_entries(keys: &[&[u8]]) -> Option<Vec<u32>> {
    let repeated = if keys.len() <= 8 {
        (1..keys.len()).any(|index| keys[..index].contains(&keys[index]))
    } else {
        let mut seen = std::collections::HashSet::with_capacity(keys.len());
        !keys.iter().all(|key| seen.insert(*key))
    };
    if !repeated {
        return None;
    }
    let mut places = std::collections::HashMap::new();
    let mut kept: Vec<u32> = Vec::new();
    for (index, key) in keys.iter().enumerate() {
        let place = *places.entry(*key).or_insert(kept.len());
        match kept.get_mut(place) {
            Some(entry) => *entry = index as u32,
            None => kept.push(index as u32),
        }
    }
    Some(kept)
}

impl Column {
    pub(super) fn new(plan: &Plan) -> Self {
        match plan {
            Plan::Null => Self::Null(0),
            Plan::Boolean => Self::Boolean(Values::default()),
            Plan::Int | Plan::LongAsInt => Self::Int32(Values::default()),
            Plan::Long | Plan::IntAsLong | Plan::IntMillis | Plan::LongMillis => {
                Self::Int64(Values::default())
            }
            Plan::Float => Self::Float(Values::default()),
            Plan::Double => Self::Double(Values::default()),
            Plan::String | Plan::Bytes | Plan::Fixed(_) => Self::Strings(Strings::default()),
            Plan::Uuid => Self::Uuid(Values::default()),
            Plan::Decimal { width, .. } => match width {
                0..=4 => Self::Int16(Values::default()),
                5..=9 => Self::Int32(Values::default()),
                10..=18 => Self::Int64(Values::default()),
                _ => Self::Int128(Values::default()),
            },
            Plan::Enum(size) => match *size {
                0..=0xff => Self::UInt8(Values::default()),
                0x100..=0xffff => Self::UInt16(Values::default()),
                _ => Self::UInt32(Values::default()),
            },
            Plan::Record(fields) => Self::Struct {
                rows: 0,
                nulls: Vec::new(),
                fields: stack::grow(|| fields.iter().map(Self::new).collect()),
            },
            Plan::Array(item) => Self::List {
                entries: Values::default(),
                child: Box::new(stack::grow(|| Self::new(item))),
            },
            Plan::Map(value) => Self::Map {
                entries: Values::default(),
                keys: Strings::default(),
                values: Box::new(stack::grow(|| Self::new(value))),
                kept: None,
            },
            Plan::Union(branches) => {
                let mut members = stack::grow(|| {
                    branches
                        .iter()
                        .filter(|(_, member)| member.is_some())
                        .map(|(branch, _)| Self::new(branch))
                        .collect::<Vec<_>>()
                });
                match members.len() {
                    0 => Self::Null(0),
                    1 => members.swap_remove(0),
                    _ => Self::Union {
                        tags: Values::default(),
                        members,
                    },
                }
            }
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Null(rows) | Self::Struct { rows, .. } => *rows,
            Self::Boolean(values) => values.values.len(),
            Self::UInt8(values) => values.values.len(),
            Self::UInt16(values) => values.values.len(),
            Self::UInt32(values) => values.values.len(),
            Self::Int16(values) => values.values.len(),
            Self::Int32(values) => values.values.len(),
            Self::Int64(values) => values.values.len(),
            Self::Int128(values) => values.values.len(),
            Self::Float(values) => values.values.len(),
            Self::Double(values) => values.values.len(),
            Self::Uuid(values) => values.values.len(),
            Self::Strings(strings) => strings.values.values.len(),
            Self::List { entries, .. } | Self::Map { entries, .. } => entries.values.len(),
            Self::Union { tags, .. } => tags.values.len(),
        }
    }

    pub(super) fn push_null(&mut self) {
        match self {
            Self::Null(rows) => *rows += 1,
            Self::Boolean(values) => values.push_null(),
            Self::UInt8(values) => values.push_null(),
            Self::UInt16(values) => values.push_null(),
            Self::UInt32(values) => values.push_null(),
            Self::Int16(values) => values.push_null(),
            Self::Int32(values) => values.push_null(),
            Self::Int64(values) => values.push_null(),
            Self::Int128(values) => values.push_null(),
            Self::Float(values) => values.push_null(),
            Self::Double(values) => values.push_null(),
            Self::Uuid(values) => values.push_null(),
            Self::Strings(strings) => strings.values.push_null(),
            Self::Struct { rows, nulls, fields } => {
                nulls.push(*rows as u32);
                *rows += 1;
                stack::grow(|| fields.iter_mut().for_each(Self::push_null));
            }
            Self::List { entries, .. } | Self::Map { entries, .. } => entries.push_null(),
            Self::Union { tags, members } => {
                tags.push_null();
                stack::grow(|| members.iter_mut().for_each(Self::push_null));
            }
        }
    }

    /// Reads a value of `plan`, which this column was made for.
    pub(super) fn read(&mut self, plan: &Plan, input: &mut Input<'_>) -> Decoded<()> {
        let context = |name| move |error| prefixed(name, error);
        match (plan, self) {
            (Plan::Null, column) => column.push_null(),
            (Plan::Boolean, Self::Boolean(values)) => {
                let [byte] = input.array().map_err(context("Cannot read boolean value: "))?;
                values.push(byte != 0);
            }
            (Plan::Int, Self::Int32(values)) => {
                values.push(input.int().map_err(context("Cannot read int value: "))?);
            }
            (Plan::LongAsInt, Self::Int32(values)) => {
                let value = input.long().map_err(context("Cannot read long value: "))?;
                values.push(
                    i32::try_from(value)
                        .map_err(|_| invalid(format!("Avro date is out of range: {value}")))?,
                );
            }
            (Plan::Long, Self::Int64(values)) => {
                values.push(input.long().map_err(context("Cannot read long value: "))?);
            }
            (Plan::IntAsLong, Self::Int64(values)) => {
                values.push(i64::from(
                    input.int().map_err(context("Cannot read int value: "))?,
                ));
            }
            (Plan::IntMillis, Self::Int64(values)) => {
                let millis = input.int().map_err(context("Cannot read int value: "))?;
                values.push(i64::from(millis) * 1000);
            }
            (Plan::LongMillis, Self::Int64(values)) => {
                let millis = input.long().map_err(context("Cannot read long value: "))?;
                values.push(millis.checked_mul(1000).ok_or_else(|| {
                    Box::new(Error::out_of_range(format!(
                        "Overflow in multiplication of INT64 ({millis} * 1000)!"
                    )))
                })?);
            }
            (Plan::Float, Self::Float(values)) => {
                let bytes = input.array().map_err(context("Cannot read float value: "))?;
                values.push(f32::from_le_bytes(bytes));
            }
            (Plan::Double, Self::Double(values)) => {
                let bytes = input.array().map_err(context("Cannot read double value: "))?;
                values.push(f64::from_le_bytes(bytes));
            }
            (Plan::String, Self::Strings(strings)) => {
                strings.push_text(input.bytes().map_err(context("Cannot read string value: "))?)?;
            }
            (Plan::Bytes, Self::Strings(strings)) => {
                strings.push(input.bytes().map_err(context("Cannot read bytes value: "))?);
            }
            (Plan::Fixed(size), Self::Strings(strings)) => {
                strings.push(input.take(*size).map_err(context("Cannot read fixed value: "))?);
            }
            (Plan::Uuid, Self::Uuid(values)) => {
                let bytes = input.array().map_err(context("Cannot read fixed value: "))?;
                values.push(Uuid::from_u128(u128::from_be_bytes(bytes)));
            }
            (Plan::Decimal { width, bytes }, column) => {
                let bytes = match bytes {
                    DecimalBytes::Fixed(size) => {
                        input.take(*size).map_err(context("Cannot read fixed value: "))?
                    }
                    DecimalBytes::Variable => input.bytes().map_err(context("Cannot read bytes value: "))?,
                };
                let value = decimal(bytes, *width)?;
                match column {
                    // The value fits: it has at most `width` digits.
                    Self::Int16(values) => values.push(value as i16),
                    Self::Int32(values) => values.push(value as i32),
                    Self::Int64(values) => values.push(value as i64),
                    Self::Int128(values) => values.push(value),
                    _ => return Err(mismatch()),
                }
            }
            (Plan::Enum(size), column) => {
                let value = input.long().map_err(context("Cannot read enum value: "))?;
                let value = usize::try_from(value)
                    .ok()
                    .filter(|value| value < size)
                    .ok_or_else(|| invalid("Enum value out of range"))?;
                match column {
                    Self::UInt8(values) => values.push(value as u8),
                    Self::UInt16(values) => values.push(value as u16),
                    Self::UInt32(values) => values.push(value as u32),
                    _ => return Err(mismatch()),
                }
            }
            (Plan::Record(plans), Self::Struct { rows, fields, .. }) => {
                *rows += 1;
                stack::grow(|| {
                    plans
                        .iter()
                        .zip(fields)
                        .try_for_each(|(plan, field)| field.read(plan, input))
                })?;
            }
            (Plan::Array(item), Self::List { entries, child }) => {
                let offset = child.len();
                stack::grow(|| input.blocks("array", |input| child.read(item, input)))?;
                entries.push(ListEntry::new(offset, child.len() - offset));
            }
            (
                Plan::Map(value),
                Self::Map {
                    entries,
                    keys,
                    values,
                    kept,
                },
            ) => {
                let first = values.len();
                let mut found = Vec::new();
                stack::grow(|| {
                    input.blocks("map", |input| {
                        let key = input.bytes().map_err(context("Cannot read map key: "))?;
                        keys.push_text(key)?;
                        found.push(key);
                        values.read(value, input)
                    })
                })?;
                let distinct = distinct_entries(&found);
                if distinct.is_some() && kept.is_none() {
                    *kept = Some((0..first as u32).map(Some).collect());
                }
                entries.push(match kept {
                    None => ListEntry::new(first, found.len()),
                    Some(kept) => {
                        let offset = kept.len();
                        let rows = distinct.unwrap_or_else(|| (0..found.len() as u32).collect());
                        kept.extend(rows.into_iter().map(|row| Some(first as u32 + row)));
                        ListEntry::new(offset, kept.len() - offset)
                    }
                });
            }
            (Plan::Union(branches), column) => {
                let (plan, member) = Plan::branch(branches, input)?;
                let Some(member) = member else {
                    column.push_null();
                    return plan.skip(input);
                };
                match column {
                    Self::Union { tags, members } if Plan::members(branches) > 1 => {
                        tags.push(*member);
                        for (index, column) in members.iter_mut().enumerate() {
                            if index != usize::from(*member) {
                                column.push_null();
                            }
                        }
                        stack::grow(|| members[usize::from(*member)].read(plan, input))?;
                    }
                    column => column.read(plan, input)?,
                }
            }
            _ => return Err(mismatch()),
        }
        Ok(())
    }

    /// The vector of type `ty` of the values read, and an empty column for the next ones.
    pub(super) fn finish(&mut self, ty: &LogicalType) -> Result<Vector> {
        Ok(match self {
            Self::Null(rows) => {
                *rows = 0;
                Vector::constant_null(ty.clone())
            }
            Self::Boolean(values) => values.finish(ty),
            Self::UInt8(values) => values.finish(ty),
            Self::UInt16(values) => values.finish(ty),
            Self::UInt32(values) => values.finish(ty),
            Self::Int16(values) => values.finish(ty),
            Self::Int32(values) => values.finish(ty),
            Self::Int64(values) => values.finish(ty),
            Self::Int128(values) => values.finish(ty),
            Self::Float(values) => values.finish(ty),
            Self::Double(values) => values.finish(ty),
            Self::Uuid(values) => values.finish(ty),
            Self::Strings(strings) => strings.finish(ty),
            Self::Struct { rows, nulls, fields } => {
                let count = std::mem::take(rows).max(1);
                let types = ty.struct_children().ok_or_else(|| *mismatch())?;
                let children = stack::grow(|| {
                    fields
                        .iter_mut()
                        .zip(types)
                        .map(|(field, (_, ty))| field.finish(ty))
                        .collect::<Result<Vec<_>>>()
                })?;
                structure(ty, count, children, validity(nulls, count))?
            }
            Self::List { entries, child } => {
                let size = child.len();
                let child_type = ty.child_type().ok_or_else(|| *mismatch())?;
                let child = stack::grow(|| child.finish(child_type))?;
                let mut vector = entries.finish(ty);
                vector.set_list_child(flat(child, size), size);
                vector
            }
            Self::Map {
                entries,
                keys,
                values,
                kept,
            } => {
                let mut size = values.len();
                let entry_type = ty.child_type().ok_or_else(|| *mismatch())?;
                let (key_type, value_type) = ty.map_key_value().ok_or_else(|| *mismatch())?;
                let children = vec![keys.finish(key_type), stack::grow(|| values.finish(value_type))?];
                let mut child = structure(entry_type, size.max(1), children, ValidityMask::default())?;
                if let Some(kept) = kept.take() {
                    size = kept.len();
                    child = child.select_rows(&kept);
                }
                let mut vector = entries.finish(ty);
                vector.set_list_child(child, size);
                vector
            }
            Self::Union { tags, members } => {
                let count = tags.values.len().max(1);
                let types = ty.struct_children().ok_or_else(|| *mismatch())?;
                let mask = validity(&mut tags.nulls.clone(), count);
                let mut children = vec![tags.finish(&LogicalType::UTINYINT)];
                for (member, (_, ty)) in members.iter_mut().zip(&types[1..]) {
                    children.push(stack::grow(|| member.finish(ty))?);
                }
                structure(ty, count, children, mask)?
            }
        })
    }
}

/// Nested vectors address the rows of their children, which rules out constant ones.
fn flat(vector: Vector, rows: usize) -> Vector {
    if vector.is_constant() {
        vector.flattened(rows)
    } else {
        vector
    }
}

fn structure(ty: &LogicalType, rows: usize, children: Vec<Vector>, validity: ValidityMask) -> Result<Vector> {
    let mut vector = Vector::flat(ty.clone(), rows);
    let targets = vector.struct_children_mut().ok_or_else(|| *mismatch())?;
    for (target, child) in targets.iter_mut().zip(children) {
        *target = flat(child, rows);
    }
    vector.set_validity(validity);
    Ok(vector)
}

#[cold]
fn mismatch() -> Box<Error> {
    Box::new(Error::internal("Mismatched Avro type and column"))
}

/// A big-endian two's complement number of at most `width` digits.
fn decimal(bytes: &[u8], width: u8) -> Decoded<i128> {
    let negative = bytes.first().is_some_and(|byte| byte & 0x80 != 0);
    let sign = if negative { 0xff } else { 0 };
    let mut padded = [sign; 16];
    let extra = bytes.len().saturating_sub(padded.len());
    let (extra, digits) = bytes.split_at(extra);
    padded[16 - digits.len()..].copy_from_slice(digits);
    let value = i128::from_be_bytes(padded);
    let fits = extra.iter().all(|byte| *byte == sign) && (value < 0) == negative;
    if !fits || value.unsigned_abs() >= 10u128.pow(u32::from(width)) {
        return Err(invalid(format!(
            "Avro decimal does not fit its precision of {width} digits"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::{Input, decimal, distinct_entries};

    #[test]
    fn reads_variable_length_numbers() {
        for (bytes, value) in [
            (&[0][..], 0),
            (&[1], -1),
            (&[2], 1),
            (&[0x7f], -64),
            (&[0x80, 1], 64),
            (
                &[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1],
                i64::MAX,
            ),
            (
                &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1],
                i64::MIN,
            ),
        ] {
            let mut input = Input::new(bytes);
            assert_eq!(input.long().unwrap(), value);
            assert!(input.is_finished());
        }
        assert!(Input::new(&[0x80; 11]).long().is_err());
        let mut input = Input::new(&[0x80]);
        assert!(input.long().is_err() && input.ran_out());
    }

    #[test]
    fn reads_decimals() {
        assert_eq!(decimal(&[], 1).unwrap(), 0);
        assert_eq!(decimal(&[0xff], 1).unwrap(), -1);
        assert_eq!(decimal(&[0, 0xff], 3).unwrap(), 255);
        assert_eq!(decimal(&[0xff; 40], 38).unwrap(), -1);
        let mut long = [0; 20];
        long[19] = 9;
        assert_eq!(decimal(&long, 1).unwrap(), 9);
        long[19] = 10;
        assert!(decimal(&long, 1).is_err());
        long[3] = 1;
        assert!(decimal(&long, 38).is_err());
        let mut sign_lost = [0; 17];
        sign_lost[1] = 0x80;
        assert!(decimal(&sign_lost, 38).is_err());
    }

    #[test]
    fn keeps_the_last_value_of_a_key() {
        assert_eq!(distinct_entries(&[b"a", b"b", b"c"]), None);
        let keys: [&[u8]; 5] = [b"a", b"b", b"a", b"c", b"b"];
        assert_eq!(distinct_entries(&keys), Some(vec![2, 4, 3]));
        assert_eq!(distinct_entries(&keys.repeat(2)), Some(vec![7, 9, 8]));
    }
}
