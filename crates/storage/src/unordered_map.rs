//! A map from block ids that iterates in the order of DuckDB's `unordered_map<block_id_t, T>`.
//!
//! DuckDB writes some of its maps to the database file in iteration order (the multi-use
//! blocks of the free list, the list of metadata blocks) and picks the metadata block to
//! fill next as the first one of `MetadataManager::blocks` with free space. That order is
//! the hash table's, so the map keeps its keys in a replica of libc++'s table
//! ([`UnorderedOrder`]; `std::hash` of an integer is the integer) and its values beside
//! them. Files written by roastedDuck then list blocks as the reference builds of DuckDB
//! (libc++) do; DuckDB built with libstdc++ lists them in another order, which readers do
//! not depend on.

use roastedduck_buffer::BlockId;
use roastedduck_common::libcxx::UnorderedOrder;

/// See the module documentation.
#[derive(Clone, Debug)]
pub struct BlockIdMap<V> {
    order: UnorderedOrder<BlockId>,
    /// The value of the key in each slot of `order`.
    values: Vec<Option<V>>,
}

impl<V> Default for BlockIdMap<V> {
    fn default() -> Self {
        Self {
            order: UnorderedOrder::default(),
            values: Vec::new(),
        }
    }
}

/// `std::hash<int64_t>` of libc++.
#[allow(clippy::cast_sign_loss, reason = "the hash is the key's bits")]
const fn hash(key: BlockId) -> u64 {
    key as u64
}

#[allow(clippy::trivially_copy_pass_by_ref, reason = "UnorderedOrder compares keys by reference")]
fn same(a: &BlockId, b: &BlockId) -> bool {
    a == b
}

impl<V> BlockIdMap<V> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    fn slot(&self, key: BlockId) -> Option<usize> {
        self.order.position(hash(key), &key, same)
    }

    pub fn contains_key(&self, key: BlockId) -> bool {
        self.slot(key).is_some()
    }

    pub fn get(&self, key: BlockId) -> Option<&V> {
        self.slot(key).and_then(|slot| self.values[slot].as_ref())
    }

    pub fn get_mut(&mut self, key: BlockId) -> Option<&mut V> {
        self.slot(key).and_then(|slot| self.values[slot].as_mut())
    }

    /// The value of `key`, inserted as `default()` first if missing (`map[key]`).
    pub fn entry_or_insert_with(&mut self, key: BlockId, default: impl FnOnce() -> V) -> &mut V {
        let (_, slot) = self.order.insert(hash(key), key, same);
        if self.values.len() <= slot {
            self.values.resize_with(slot + 1, || None);
        }
        // A new key's slot has no value yet (a reused slot's was taken when it was erased).
        self.values[slot].get_or_insert_with(default)
    }

    /// Sets `key` to `value` (`map[key] = value`): an existing entry keeps its place.
    pub fn insert(&mut self, key: BlockId, value: V) {
        let (_, slot) = self.order.insert(hash(key), key, same);
        if self.values.len() <= slot {
            self.values.resize_with(slot + 1, || None);
        }
        self.values[slot] = Some(value);
    }

    /// Removes `key` (`erase`), returning its value; the other keys keep their order.
    pub fn remove(&mut self, key: BlockId) -> Option<V> {
        let slot = self.slot(key)?;
        self.order.remove(hash(key), &key, same);
        self.values[slot].take()
    }

    /// Removes every entry (`clear`); the table keeps its bucket count.
    pub fn clear(&mut self) {
        self.order.clear();
        self.values.clear();
    }

    /// The entries in iteration order.
    pub fn iter(&self) -> impl Iterator<Item = (BlockId, &V)> + '_ {
        self.order
            .order()
            .into_iter()
            .filter_map(|slot| self.values[slot].as_ref().map(|value| (self.order.keys()[slot], value)))
    }

    pub fn keys(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> + '_ {
        self.iter().map(|(_, value)| value)
    }

    /// A copy as libc++'s copy constructor makes it: the same order and bucket count (none
    /// when empty).
    #[must_use]
    pub fn copy(&self) -> Self
    where
        V: Clone,
    {
        if self.is_empty() {
            return Self::default();
        }
        self.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys<V>(map: &BlockIdMap<V>) -> Vec<BlockId> {
        map.keys().collect()
    }

    /// The orders a libc++ `unordered_map<int64_t, uint32_t>` shows for the same steps
    /// (clang++ on macOS).
    #[test]
    fn iterates_as_libcxx() {
        let mut map = BlockIdMap::new();
        for key in [0, 1, 4] {
            map.insert(key, 1u32);
        }
        assert_eq!(keys(&map), [4, 1, 0]);
        assert_eq!(map.order.bucket_count(), 5);
        map.insert(5, 1);
        map.insert(2, 1);
        assert_eq!(keys(&map), [2, 4, 1, 5, 0]);
        assert_eq!(map.remove(5), Some(1));
        assert_eq!(keys(&map), [2, 4, 1, 0]);
        for key in [3, 7, 11, 6, 100, 13] {
            map.insert(key, 1);
        }
        assert_eq!(keys(&map), [6, 7, 3, 13, 2, 4, 100, 1, 11, 0]);
        assert_eq!(map.order.bucket_count(), 11);
        map.remove(0);
        map.remove(6);
        assert_eq!(keys(&map), [7, 3, 13, 2, 4, 100, 1, 11]);
        *map.entry_or_insert_with(4, || 0) += 1;
        assert_eq!(map.get(4), Some(&2));
        assert!(!map.contains_key(6));
        let copy = map.copy();
        assert_eq!(keys(&copy), keys(&map));
        assert_eq!(copy.order.bucket_count(), 11);
        map.clear();
        map.insert(3, 1);
        assert_eq!(keys(&map), [3]);
        assert_eq!(map.order.bucket_count(), 11);
    }
}
