//! Raw and nested access used by row-format code (scatter/gather, sort key decoding).
//!
//! These methods expose a vector's storage below the typed [`Vector::values`] API: the
//! raw slot bytes (any fixed-width physical type, including INTERVAL), the children of
//! nested vectors for in-place construction, and a way to keep foreign memory alive for
//! strings that point into it.

use std::any::Any;
use std::ptr::NonNull;
use std::sync::Arc;

use super::{Aux, Repr, StringHeap, Vector};
use crate::buffer::{KeepAlive, RawBuffer};
use crate::{ListEntry, LogicalType, NativeType, TypeInfo};

impl Vector {
    /// A flat STRUCT vector of `capacity` rows whose fields are `children`, or a flat ARRAY
    /// vector whose only child holds the elements: a reader that has the children allocates
    /// nothing for them.
    pub fn flat_with_children(ty: LogicalType, children: Vec<Self>, capacity: usize) -> Self {
        let mut vector = Self::flat(ty, 0);
        let storage = vector.storage_mut();
        storage.capacity = capacity;
        match &mut storage.aux {
            Aux::Struct(slots) if slots.len() == children.len() => *slots = children,
            Aux::Array(slot) => {
                if let Some(child) = children.into_iter().next() {
                    **slot = child;
                }
            }
            _ => debug_assert!(false, "a STRUCT with its fields or an ARRAY with its elements"),
        }
        vector
    }

    /// A flat vector of the slot values `values`, all valid. `ty` has the physical type `T`.
    pub fn flat_from_slice<T: NativeType>(ty: LogicalType, values: &[T]) -> Self {
        let mut vector = Self::flat_for_overwrite(ty, values.len().max(1));
        vector.values_mut::<T>()[..values.len()].copy_from_slice(values);
        vector
    }

    /// A flat LIST vector whose rows have the elements `entries` of `child`, of which the first
    /// `child_count` are in use.
    pub fn flat_list(ty: LogicalType, entries: &[ListEntry], child: Self, child_count: usize) -> Self {
        let mut vector = Self::flat(ty, 0);
        vector.resize(entries.len().max(1));
        vector.values_mut::<ListEntry>()[..entries.len()].copy_from_slice(entries);
        vector.set_list_child(child, child_count);
        vector
    }

    /// The raw bytes of the data buffer, `capacity() * width` long.
    ///
    /// Dictionary vectors expose their child's buffer (index it through [`Vector::sel`]);
    /// sequence vectors share the expansion used by the unified format.
    pub fn data_bytes(&self) -> &[u8] {
        let data = &self.storage().data;
        // SAFETY: the buffer owns `len` initialised (zeroed or written) bytes and lives as
        // long as `self`.
        unsafe { std::slice::from_raw_parts(data.as_ptr(), data.len()) }
    }

    /// Mutable raw bytes of the data buffer. Dictionaries and sequences are flattened
    /// first; a shared buffer is copied (copy-on-write).
    pub fn data_bytes_mut(&mut self) -> &mut [u8] {
        let buffer = Arc::make_mut(&mut self.storage_mut().data);
        let len = buffer.len();
        // SAFETY: `make_mut` guarantees unique access to the `len` owned bytes.
        unsafe { std::slice::from_raw_parts_mut(buffer.as_mut_ptr(), len) }
    }

    /// Rows the vector can hold. Unlike [`Vector::capacity`] this also covers STRUCT and
    /// ARRAY vectors, whose own data buffer is empty, through their children.
    pub fn row_capacity(&self) -> usize {
        match &self.storage().aux {
            Aux::Struct(children) => children.iter().map(Vector::row_capacity).min().unwrap_or(0),
            Aux::Array(child) => match self.ty.info() {
                Some(TypeInfo::Array(info)) if info.size > 0 => child.row_capacity() / info.size as usize,
                _ => 0,
            },
            _ => self.capacity(),
        }
    }

    /// The data buffer for writing in place, or null for vectors whose slots live in their
    /// children (STRUCT and ARRAY parents) (DuckDB's `FlatVector::GetData`). Dictionaries
    /// and sequences are flattened first. Like DuckDB's, the buffer is shared with the
    /// vectors that reference it (clones of this one), which see writes through the
    /// pointer; it stays valid until the vector is restructured or dropped.
    pub fn data_ptr_mut(&mut self) -> *mut u8 {
        let data = &mut self.storage_mut().data;
        if data.len() == 0 {
            return std::ptr::null_mut();
        }
        if data.is_borrowed() {
            *data = Arc::new((**data).clone());
        }
        data.as_ptr().cast_mut()
    }

    /// The validity words for writing in place, covering the vector's capacity, or `None`
    /// while every row is valid (DuckDB's `FlatVector::Validity(vector).GetData()`).
    pub fn validity_words_mut(&mut self) -> Option<&mut [u64]> {
        let storage = self.storage_mut();
        storage.validity.writable_words(storage.capacity.max(1))
    }

    /// The validity words, materialised (all valid) to cover the vector's capacity
    /// (DuckDB's `ValidityMask::EnsureWritable`).
    pub fn ensure_validity_writable(&mut self) -> &mut [u64] {
        let storage = self.storage_mut();
        storage.validity.ensure_writable(storage.capacity.max(1))
    }

    /// Empties the vector for reuse as a flat vector of `capacity` rows (DuckDB's
    /// `Vector::ResetFromCache`): every slot is valid again, string vectors let go of
    /// their heaps and lists of their elements. A flat vector keeps a data buffer it owns
    /// alone, so pointers into it stay valid; string slots are cleared, as they would
    /// otherwise point into the released heaps.
    pub fn reset_from_cache(&mut self, capacity: usize) {
        let reusable = match &mut self.repr {
            Repr::Flat(flat) => flat.capacity >= capacity && Arc::get_mut(&mut flat.data).is_some_and(|data| !data.is_borrowed()),
            _ => false,
        };
        if !reusable {
            *self = Self::flat(self.ty.clone(), capacity);
            return;
        }
        let Repr::Flat(flat) = &mut self.repr else {
            unreachable!("checked to be flat above")
        };
        flat.validity = crate::ValidityMask::all_valid();
        match &mut flat.aux {
            Aux::Strings(heaps) => {
                heaps.clear();
                if let Some(data) = Arc::get_mut(&mut flat.data) {
                    // SAFETY: the buffer is uniquely owned and `len` bytes long; all zero
                    // bytes is the empty inline string.
                    unsafe { std::ptr::write_bytes(data.as_mut_ptr(), 0, data.len()) };
                }
            }
            Aux::List { child, size } => {
                let child_capacity = child.capacity();
                child.reset_from_cache(child_capacity);
                *size = 0;
            }
            Aux::Struct(children) => {
                for child in children {
                    let child_capacity = child.capacity();
                    child.reset_from_cache(child_capacity);
                }
            }
            Aux::Array(child) => {
                let child_capacity = child.capacity();
                child.reset_from_cache(child_capacity);
            }
            Aux::External { .. } => flat.aux = Aux::None,
            Aux::None => {}
        }
    }

    /// Sets how many rows of a LIST/MAP vector's child are in use.
    pub fn set_list_size(&mut self, size: usize) {
        if let Aux::List { size: used, .. } = &mut self.storage_mut().aux {
            *used = size;
        }
    }

    /// Reads the values of this flat vector in place from `data`, which `owner` keeps alive;
    /// a write to the vector copies them first.
    ///
    /// # Safety
    /// `data` must hold a value of the vector's physical type for every slot, be aligned for
    /// that type and stay unchanged as long as `owner` lives.
    pub unsafe fn borrow_values(&mut self, data: NonNull<u8>, owner: Arc<dyn Any + Send + Sync>) {
        let storage = self.storage_mut();
        // SAFETY: guaranteed by the caller; the buffer the vector has is as long.
        storage.data = Arc::new(unsafe { RawBuffer::borrowed(data, storage.data.len(), owner) });
    }

    /// Keeps `owner` alive as long as this vector (or any clone of it) exists.
    ///
    /// Used when `StringT` values are written that point into memory owned elsewhere
    /// (e.g. a pinned buffer-managed block), so the strings stay valid without being
    /// copied. Applies to every string-carrying descendant of nested vectors.
    pub fn add_keep_alive(&mut self, owner: Arc<dyn Any + Send + Sync>) {
        self.retain_owner(owner, false);
    }

    /// Imported columns can be referenced independently of the data chunk,
    /// including a child of a nested vector. Retain the producer on every leaf.
    pub fn retain_import_owner(&mut self, owner: Arc<dyn Any + Send + Sync>) {
        self.retain_owner(owner, true);
    }

    fn retain_owner(&mut self, owner: Arc<dyn Any + Send + Sync>, fixed_width: bool) {
        match &mut self.storage_mut().aux {
            Aux::Strings(heaps) => {
                let heap = StringHeap {
                    keep_alive: Some(KeepAlive(owner)),
                    ..StringHeap::default()
                };
                // Keep our own appendable heap last.
                let own = heaps.pop();
                heaps.push(Arc::new(heap));
                heaps.extend(own);
            }
            Aux::List { child, .. } | Aux::Array(child) => child.retain_owner(owner, fixed_width),
            Aux::Struct(children) => {
                for child in children {
                    child.retain_owner(Arc::clone(&owner), fixed_width);
                }
            }
            slot @ Aux::None if fixed_width => *slot = Aux::External { _owner: KeepAlive(owner) },
            Aux::None | Aux::External { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StringT, Value};

    #[test]
    fn resize_keeps_values_and_grows_struct_children() {
        let ty = LogicalType::struct_type(vec![("a".into(), LogicalType::INTEGER)]);
        let mut vector = Vector::flat(ty, 2);
        vector.struct_children_mut().unwrap()[0].values_mut::<i32>()[1] = 7;
        vector.resize(100);
        let child = &vector.struct_children().unwrap()[0];
        assert!(child.capacity() >= 100);
        assert_eq!(child.values::<i32>()[1], 7);
    }

    #[test]
    fn list_children_are_writable_in_place() {
        let mut list = Vector::flat(LogicalType::list(LogicalType::BIGINT), 2);
        let child = list.list_child_mut().unwrap();
        child.resize(3);
        child.values_mut::<i64>()[..3].copy_from_slice(&[1, 2, 3]);
        list.set_list_size(3);
        list.values_mut::<ListEntry>()[0] = ListEntry { offset: 0, length: 2 };
        list.values_mut::<ListEntry>()[1] = ListEntry { offset: 2, length: 1 };
        let (child, size) = list.list_child().unwrap();
        assert_eq!(size, 3);
        assert_eq!(child.get_value(2), Value::bigint(3));
    }

    #[test]
    fn keep_alive_owns_foreign_string_memory() {
        let owner: Arc<Vec<u8>> = Arc::new(b"a string that is definitely not inlined".to_vec());
        let mut vector = Vector::flat(LogicalType::VARCHAR, 1);
        // SAFETY: the bytes live in `owner`, which the vector keeps alive below.
        let string = unsafe { StringT::from_raw(&owner[..]) };
        vector.values_mut::<StringT>()[0] = string;
        vector.add_keep_alive(owner.clone());
        drop(owner);
        assert_eq!(vector.string_bytes(0), b"a string that is definitely not inlined");
        assert_eq!(vector.data_bytes().len(), 16);
    }
}
