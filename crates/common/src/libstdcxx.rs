//! The iteration order of `std::unordered_map` and the hash of `std::string` in GNU's libstdc++,
//! which DuckDB's Linux builds use (`_Hashtable`, `_Prime_rehash_policy`, `_Hash_bytes`).

/// The number of buckets a table grows to: the first of these that is large enough
/// (`__prime_list`; the first allocation asks for more than 11).
#[rustfmt::skip]
const PRIMES: &[usize] = &[
    13, 17, 19, 23, 29, 31, 37, 41, 43, 47, 53, 59, 61, 67, 71, 73, 79, 83, 89, 97, 103, 109, 113, 127, 137,
    139, 149, 157, 167, 179, 193, 199, 211, 227, 241, 257, 277, 293, 313, 337, 359, 383, 409, 439, 467, 503,
    541, 577, 619, 661, 709, 761, 823, 887, 953, 1031, 1109, 1193, 1289, 1381, 1493, 1613, 1741, 1879, 2029,
    2179, 2357, 2549, 2753, 2971, 3209, 3469, 3739, 4027, 4349, 4703, 5087, 5503, 5953, 6427, 6949, 7517,
    8123, 8783, 9497, 10273, 11113, 12011, 12983, 14033, 15173, 16411, 17749, 19183, 20753, 22447, 24281,
    26267, 28411, 30727, 33223, 35933, 38873, 42043, 45481, 49201, 53201, 57557, 62233, 67307, 72817, 78779,
    85229, 92203, 99733, 107_897, 116_731, 126_271, 136_607, 147_793, 159_871, 172_933, 187_091, 202_409,
    218_971, 236_897, 256_279, 277_261, 299_951, 324_503, 351_061, 379_787, 410_857, 444_487, 480_881,
    520_241, 562_841, 608_903, 658_753, 712_697, 771_049, 834_181, 902_483, 976_369, 1_056_323, 1_142_821,
    1_236_397, 1_337_629, 1_447_153, 1_565_659, 1_693_859, 1_832_561, 1_982_627, 2_144_977, 2_320_627,
    2_510_653, 2_716_249, 2_938_679, 3_179_303, 3_439_651, 3_721_303, 4_026_031, 4_355_707, 4_712_381,
    5_098_259, 5_515_729, 5_967_347, 6_456_007, 6_984_629, 7_556_579, 8_175_383, 8_844_859, 9_569_143,
    10_352_717, 11_200_489, 12_117_689, 13_109_983, 14_183_539, 15_345_007, 16_601_593, 17_961_079,
    19_431_899, 21_023_161, 22_744_717, 24_607_243, 26_622_317, 28_802_401, 31_160_981, 33_712_729,
    36_473_443, 39_460_231, 42_691_603, 46_187_573, 49_969_847, 54_061_849, 58_488_943, 63_278_561,
    68_460_391, 74_066_549, 80_131_819, 86_693_767, 93_793_069, 101_473_717, 109_783_337, 118_773_397,
    128_499_677, 139_022_417, 150_406_843, 162_723_577, 176_048_909, 190_465_427, 206_062_531, 222_936_881,
    241_193_053, 260_944_219, 282_312_799, 305_431_229, 330_442_829, 357_502_601, 386_778_277, 418_451_333,
    452_718_089, 489_790_921, 529_899_637, 573_292_817, 620_239_453, 671_030_513, 725_980_837, 785_430_967,
    849_749_479, 919_334_987, 994_618_837, 1_076_067_617, 1_164_186_217, 1_259_520_799, 1_362_662_261,
    1_474_249_943, 1_594_975_441, 1_725_587_117, 1_866_894_511, 2_019_773_507, 2_185_171_673, 2_364_114_217,
    2_557_710_269, 2_767_159_799, 2_993_761_039, 3_238_918_481, 3_504_151_727, 3_791_104_843, 4_101_556_399,
    4_294_967_291,
];

/// No node, or a bucket without nodes.
const NONE: usize = usize::MAX;
/// The position before the first node (`_M_before_begin`).
const BEFORE_BEGIN: usize = usize::MAX - 1;

/// The keys of an `unordered_map`, which knows the order in which the map iterates.
///
/// Like `_Hashtable`, it links all nodes in one list where the nodes of a bucket are neighbours,
/// and each bucket holds the node before its first one.
#[derive(Debug)]
pub struct UnorderedOrder<K> {
    keys: Vec<K>,
    hashes: Vec<u64>,
    /// The node after each node.
    next: Vec<usize>,
    first: usize,
    buckets: Vec<usize>,
}

impl<K> Default for UnorderedOrder<K> {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            hashes: Vec::new(),
            next: Vec::new(),
            first: NONE,
            buckets: Vec::new(),
        }
    }
}

impl<K> UnorderedOrder<K> {
    fn bucket(&self, node: usize) -> usize {
        (self.hashes[node] % self.buckets.len() as u64) as usize
    }

    fn after(&self, node: usize) -> usize {
        if node == BEFORE_BEGIN {
            self.first
        } else {
            self.next[node]
        }
    }

    /// `_M_insert_bucket_begin`: puts `node` first in its bucket, and a bucket that was empty
    /// first in the list.
    fn link(&mut self, node: usize) {
        let bucket = self.bucket(node);
        match self.buckets[bucket] {
            NONE => {
                self.next[node] = self.first;
                self.first = node;
                if self.next[node] != NONE {
                    let moved = self.bucket(self.next[node]);
                    self.buckets[moved] = node;
                }
                self.buckets[bucket] = BEFORE_BEGIN;
            }
            BEFORE_BEGIN => {
                self.next[node] = self.first;
                self.first = node;
            }
            before => {
                self.next[node] = self.next[before];
                self.next[before] = node;
            }
        }
    }

    /// `_M_find_node`.
    fn find(&self, hash: u64, key: &K, equal: impl Fn(&K, &K) -> bool) -> Option<usize> {
        if self.buckets.is_empty() {
            return None;
        }
        let bucket = (hash % self.buckets.len() as u64) as usize;
        let before = self.buckets[bucket];
        if before == NONE {
            return None;
        }
        let mut node = self.after(before);
        while node != NONE && self.bucket(node) == bucket {
            if self.hashes[node] == hash && equal(&self.keys[node], key) {
                return Some(node);
            }
            node = self.next[node];
        }
        None
    }

    /// `_M_need_rehash` and `_M_rehash` before one more node is added.
    fn grow(&mut self) {
        let nodes = self.keys.len() + 1;
        if nodes <= self.buckets.len() {
            return;
        }
        let least = if self.buckets.is_empty() {
            nodes.max(11)
        } else {
            nodes
        };
        let wanted = (least + 1).max(self.buckets.len() * 2);
        let at = PRIMES.partition_point(|&prime| prime < wanted);
        let buckets = PRIMES.get(at).copied().unwrap_or(wanted);
        self.buckets.clear();
        self.buckets.resize(buckets, NONE);
        let mut node = std::mem::replace(&mut self.first, NONE);
        while node != NONE {
            let next = self.next[node];
            self.link(node);
            node = next;
        }
    }

    /// Adds `key` unless the map has it: whether it was added, and its index in [`Self::keys`].
    pub fn insert(&mut self, hash: u64, key: K, equal: impl Fn(&K, &K) -> bool) -> (bool, usize) {
        if let Some(node) = self.find(hash, &key, equal) {
            return (false, node);
        }
        self.grow();
        let node = self.keys.len();
        self.keys.push(key);
        self.hashes.push(hash);
        self.next.push(NONE);
        self.link(node);
        (true, node)
    }

    /// The indexes in [`Self::keys`] in the order in which the map iterates.
    pub fn order(&self) -> Vec<usize> {
        let mut order = Vec::with_capacity(self.keys.len());
        let mut node = self.first;
        while node != NONE {
            order.push(node);
            node = self.next[node];
        }
        order
    }

    /// The keys in the order in which they were added.
    pub fn keys(&self) -> &[K] {
        &self.keys
    }
}

/// `std::hash<std::string>`.
pub fn string_hash(bytes: &[u8]) -> u64 {
    const M: u64 = 0xc6a4_a793_5bd1_e995;
    let mut hash = 0xc70f_6907_u64 ^ (bytes.len() as u64).wrapping_mul(M);
    let (words, tail) = bytes.as_chunks::<8>();
    for word in words {
        let mut key = u64::from_le_bytes(*word);
        key = key.wrapping_mul(M);
        key ^= key >> 47;
        key = key.wrapping_mul(M);
        hash ^= key;
        hash = hash.wrapping_mul(M);
    }
    if !tail.is_empty() {
        for (i, byte) in tail.iter().enumerate() {
            hash ^= u64::from(*byte) << (i * 8);
        }
        hash = hash.wrapping_mul(M);
    }
    hash ^= hash >> 47;
    hash = hash.wrapping_mul(M);
    hash ^ (hash >> 47)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_hash_matches_libstdcxx() {
        let fixture = include_str!("../tests/data/libstdcxx_string_order.tsv");
        for line in fixture.lines() {
            let fields: Vec<_> = line.split_whitespace().collect();
            let expected: u64 = fields[2].parse().expect("a hash");
            assert_eq!(string_hash(fields[1].as_bytes()), expected);
        }
    }

    /// `MurmurHash64`, DuckDB's hash of a 64-bit integer.
    fn murmur_hash(mut value: u64) -> u64 {
        for _ in 0..2 {
            value ^= value >> 32;
            value = value.wrapping_mul(0xd6e8_feb8_6659_fd93);
        }
        value ^ (value >> 32)
    }

    #[test]
    fn iteration_order_matches_duckdb() {
        // `list_distinct([(i * 7919) % 1000 FOR i IN range(n)])` for n = 1..=39 in the shell of
        // DuckDB 2.0.1 for Linux.
        let fixture = include_str!("../tests/data/libstdcxx_list_distinct_2.0.1.txt");
        for (n, line) in (1u64..).zip(fixture.lines()) {
            let mut map = UnorderedOrder::default();
            for value in (0..n).map(|i| i * 7919 % 1000) {
                let added = map.insert(murmur_hash(value), value, |a, b| a == b);
                assert_eq!(added, (true, map.keys().len() - 1));
                assert!(!map.insert(murmur_hash(value), value, |a, b| a == b).0);
            }
            let order: Vec<String> = map
                .order()
                .into_iter()
                .map(|index| map.keys()[index].to_string())
                .collect();
            assert_eq!(order.join(" "), line);
        }
    }
}
