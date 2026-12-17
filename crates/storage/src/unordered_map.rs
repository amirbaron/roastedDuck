//! A map from block ids that iterates in the order of DuckDB's `unordered_map<block_id_t, T>`
//! as libc++ builds it.
//!
//! DuckDB writes some of its maps to the database file in iteration order (the multi-use
//! blocks of the free list, the list of metadata blocks) and picks the metadata block to
//! fill next as the first one of `MetadataManager::blocks` with free space. That order is
//! the hash table's: libc++ keeps one singly linked list of nodes in which every bucket's
//! nodes are adjacent, puts a node of an empty bucket at the front of the list and a node of
//! a used bucket at the front of its bucket's run, and regroups the list when it grows the
//! bucket array (to a prime size). This map replays those steps over a slab of nodes, so a
//! file written by roastedDuck lists its blocks in the order the reference builds of DuckDB
//! (libc++, on macOS) do. `std::hash` of an integer is the integer itself there.

use roastedduck_buffer::BlockId;

/// No node / an empty bucket.
const NIL: usize = usize::MAX;
/// The list head (`__first_node_`), the predecessor of the first node.
const BEFORE_BEGIN: usize = usize::MAX - 1;

#[derive(Clone, Debug)]
struct Node<V> {
    key: BlockId,
    value: V,
    next: usize,
}

/// See the module documentation.
#[derive(Clone, Debug)]
pub struct BlockIdMap<V> {
    nodes: Vec<Option<Node<V>>>,
    /// Unused slots of `nodes`.
    vacant: Vec<usize>,
    /// The first node of the list.
    head: usize,
    /// For every bucket, the node before its first node (`__bucket_list_`).
    buckets: Vec<usize>,
    len: usize,
}

impl<V> Default for BlockIdMap<V> {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            vacant: Vec::new(),
            head: NIL,
            buckets: Vec::new(),
            len: 0,
        }
    }
}

/// `std::hash<int64_t>` of libc++.
#[allow(clippy::cast_sign_loss, reason = "the hash is the key's bits")]
const fn hash(key: BlockId) -> usize {
    key as usize
}

/// `__constrain_hash`: the bucket of a hash.
const fn constrain_hash(hash: usize, bucket_count: usize) -> usize {
    if bucket_count & (bucket_count - 1) == 0 {
        hash & (bucket_count - 1)
    } else if hash < bucket_count {
        hash
    } else {
        hash % bucket_count
    }
}

/// `__is_hash_power2`.
const fn is_hash_power2(bucket_count: usize) -> bool {
    bucket_count > 2 && bucket_count & (bucket_count - 1) == 0
}

/// `__next_hash_pow2`.
const fn next_hash_pow2(n: usize) -> usize {
    if n < 2 { n } else { 1 << (usize::BITS - (n - 1).leading_zeros()) }
}

/// `__next_prime`: the smallest prime of at least `n`.
fn next_prime(n: usize) -> usize {
    let is_prime = |candidate: usize| {
        if candidate < 2 {
            return false;
        }
        let mut divisor = 2;
        while divisor * divisor <= candidate {
            if candidate.is_multiple_of(divisor) {
                return false;
            }
            divisor += 1;
        }
        true
    };
    if n == 0 {
        return 0;
    }
    (n..).find(|&candidate| is_prime(candidate)).unwrap_or(n)
}

/// `ceil(float(count) / max_load_factor())` with the default load factor of 1.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "libc++ computes the bucket count in float"
)]
fn min_buckets(count: usize) -> usize {
    (count as f32).ceil() as usize
}

impl<V> BlockIdMap<V> {
    pub fn new() -> Self {
        Self::default()
    }

    pub const fn len(&self) -> usize {
        self.len
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn node(&self, index: usize) -> &Node<V> {
        self.nodes[index].as_ref().expect("a linked node")
    }

    fn node_mut(&mut self, index: usize) -> &mut Node<V> {
        self.nodes[index].as_mut().expect("a linked node")
    }

    /// The node after `index` (`BEFORE_BEGIN` for the list head).
    fn next_of(&self, index: usize) -> usize {
        if index == BEFORE_BEGIN { self.head } else { self.node(index).next }
    }

    fn set_next(&mut self, index: usize, next: usize) {
        if index == BEFORE_BEGIN {
            self.head = next;
        } else {
            self.node_mut(index).next = next;
        }
    }

    fn bucket_of(&self, index: usize) -> usize {
        constrain_hash(hash(self.node(index).key), self.buckets.len())
    }

    /// The node holding `key` (`find`).
    fn find(&self, key: BlockId) -> Option<usize> {
        let bucket_count = self.buckets.len();
        if bucket_count == 0 || self.len == 0 {
            return None;
        }
        let key_hash = hash(key);
        let bucket = constrain_hash(key_hash, bucket_count);
        let before = self.buckets[bucket];
        if before == NIL {
            return None;
        }
        let mut current = self.next_of(before);
        while current != NIL {
            let node = self.node(current);
            let node_hash = hash(node.key);
            if node_hash != key_hash && constrain_hash(node_hash, bucket_count) != bucket {
                break;
            }
            if node.key == key {
                return Some(current);
            }
            current = node.next;
        }
        None
    }

    pub fn contains_key(&self, key: BlockId) -> bool {
        self.find(key).is_some()
    }

    pub fn get(&self, key: BlockId) -> Option<&V> {
        self.find(key).map(|index| &self.node(index).value)
    }

    pub fn get_mut(&mut self, key: BlockId) -> Option<&mut V> {
        self.find(key).map(|index| &mut self.node_mut(index).value)
    }

    /// Sets `key` to `value` (`map[key] = value`): an existing entry keeps its place, a new
    /// one goes where libc++ links it.
    pub fn insert(&mut self, key: BlockId, value: V) {
        if let Some(index) = self.find(key) {
            self.node_mut(index).value = value;
            return;
        }
        self.insert_new(key, value);
    }

    /// The value of `key`, inserted as `default()` first if missing (`map[key]`).
    pub fn entry_or_insert_with(&mut self, key: BlockId, default: impl FnOnce() -> V) -> &mut V {
        let index = match self.find(key) {
            Some(index) => index,
            None => self.insert_new(key, default()),
        };
        &mut self.node_mut(index).value
    }

    /// Links a node for a key not in the map (`__emplace_unique_key_args`).
    fn insert_new(&mut self, key: BlockId, value: V) -> usize {
        let mut bucket_count = self.buckets.len();
        if min_buckets(self.len + 1) > bucket_count {
            self.rehash(
                (2 * bucket_count + usize::from(!is_hash_power2(bucket_count)))
                    .max(min_buckets(self.len + 1)),
            );
            bucket_count = self.buckets.len();
        }
        let node = Node {
            key,
            value,
            next: NIL,
        };
        let index = match self.vacant.pop() {
            Some(slot) => {
                self.nodes[slot] = Some(node);
                slot
            }
            None => {
                self.nodes.push(Some(node));
                self.nodes.len() - 1
            }
        };
        let bucket = constrain_hash(hash(key), bucket_count);
        let before = self.buckets[bucket];
        if before == NIL {
            // A new bucket: the node goes to the front of the list.
            let next = self.head;
            self.node_mut(index).next = next;
            self.head = index;
            self.buckets[bucket] = BEFORE_BEGIN;
            if next != NIL {
                let next_bucket = self.bucket_of(next);
                self.buckets[next_bucket] = index;
            }
        } else {
            // The front of its bucket's run.
            let next = self.next_of(before);
            self.node_mut(index).next = next;
            self.set_next(before, index);
        }
        self.len += 1;
        index
    }

    /// `__rehash_unique`.
    fn rehash(&mut self, mut n: usize) {
        if n == 1 {
            n = 2;
        } else if n & (n - 1) != 0 {
            n = next_prime(n);
        }
        let bucket_count = self.buckets.len();
        if n > bucket_count {
            self.do_rehash(n);
        } else if n < bucket_count {
            let needed = min_buckets(self.len);
            n = n.max(if is_hash_power2(bucket_count) {
                next_hash_pow2(needed)
            } else {
                next_prime(needed)
            });
            if n < bucket_count {
                self.do_rehash(n);
            }
        }
    }

    /// `__do_rehash<true>`: regroups the list over `bucket_count` buckets.
    fn do_rehash(&mut self, bucket_count: usize) {
        self.buckets = vec![NIL; bucket_count];
        if bucket_count == 0 {
            return;
        }
        let mut previous = BEFORE_BEGIN;
        let mut current = self.head;
        if current == NIL {
            return;
        }
        let mut previous_bucket = self.bucket_of(current);
        self.buckets[previous_bucket] = previous;
        previous = current;
        current = self.next_of(current);
        while current != NIL {
            let bucket = self.bucket_of(current);
            if bucket == previous_bucket {
                previous = current;
            } else if self.buckets[bucket] == NIL {
                self.buckets[bucket] = previous;
                previous = current;
                previous_bucket = bucket;
            } else {
                // Move the node to the front of its bucket's run.
                let after = self.next_of(current);
                self.set_next(previous, after);
                let run_before = self.buckets[bucket];
                let run_first = self.next_of(run_before);
                self.set_next(current, run_first);
                self.set_next(run_before, current);
            }
            current = self.next_of(previous);
        }
    }

    /// Removes `key` (`erase`), returning its value; the other nodes keep their order.
    pub fn remove(&mut self, key: BlockId) -> Option<V> {
        let current = self.find(key)?;
        let bucket_count = self.buckets.len();
        let bucket = self.bucket_of(current);
        let mut previous = self.buckets[bucket];
        while self.next_of(previous) != current {
            previous = self.next_of(previous);
        }
        let next = self.node(current).next;
        if (previous == BEFORE_BEGIN || self.bucket_of(previous) != bucket)
            && (next == NIL || self.bucket_of(next) != bucket)
        {
            self.buckets[bucket] = NIL;
        }
        if next != NIL {
            let next_bucket = constrain_hash(hash(self.node(next).key), bucket_count);
            if next_bucket != bucket {
                self.buckets[next_bucket] = previous;
            }
        }
        self.set_next(previous, next);
        self.len -= 1;
        self.vacant.push(current);
        self.nodes[current].take().map(|node| node.value)
    }

    /// Removes every entry (`clear`); the bucket array keeps its size.
    pub fn clear(&mut self) {
        if self.len == 0 {
            return;
        }
        self.nodes.clear();
        self.vacant.clear();
        self.head = NIL;
        self.buckets.fill(NIL);
        self.len = 0;
    }

    /// The entries in iteration order.
    pub fn iter(&self) -> impl Iterator<Item = (BlockId, &V)> + '_ {
        let mut current = self.head;
        std::iter::from_fn(move || {
            if current == NIL {
                return None;
            }
            let node = self.node(current);
            current = node.next;
            Some((node.key, &node.value))
        })
    }

    pub fn keys(&self) -> impl Iterator<Item = BlockId> + '_ {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl Iterator<Item = &V> + '_ {
        self.iter().map(|(_, value)| value)
    }

    /// A copy as libc++'s copy constructor makes it: the same order and bucket count, no
    /// buckets when empty.
    pub fn copy(&self) -> Self
    where
        V: Clone,
    {
        if self.len == 0 {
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
        assert_eq!(map.buckets.len(), 5);
        map.insert(5, 1);
        map.insert(2, 1);
        assert_eq!(keys(&map), [2, 4, 1, 5, 0]);
        assert_eq!(map.remove(5), Some(1));
        assert_eq!(keys(&map), [2, 4, 1, 0]);
        for key in [3, 7, 11, 6, 100, 13] {
            map.insert(key, 1);
        }
        assert_eq!(keys(&map), [6, 7, 3, 13, 2, 4, 100, 1, 11, 0]);
        assert_eq!(map.buckets.len(), 11);
        map.remove(0);
        map.remove(6);
        assert_eq!(keys(&map), [7, 3, 13, 2, 4, 100, 1, 11]);
        assert_eq!(map.get(4), Some(&1));
        assert!(!map.contains_key(6));
        let copy = map.copy();
        assert_eq!(keys(&copy), keys(&map));
        assert_eq!(copy.buckets.len(), 11);
        map.clear();
        map.insert(3, 1);
        assert_eq!(keys(&map), [3]);
        assert_eq!(map.buckets.len(), 11);
    }

    #[test]
    fn primes() {
        assert_eq!(next_prime(0), 0);
        assert_eq!(next_prime(2), 2);
        assert_eq!(next_prime(4), 5);
        assert_eq!(next_prime(11), 11);
        assert_eq!(next_prime(12), 13);
        assert_eq!(next_prime(212), 223);
    }
}
