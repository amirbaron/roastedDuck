//! DuckDB's scalar hash functions (`common/types/hash.hpp` and `hash.cpp`), bit for bit:
//! vector hashing builds on them (`roastedduck_row::hash`), and so does every container
//! DuckDB orders by hash (`LogicalDependencyHashFunction`, ...).

const MULTIPLIER: u64 = 0xd6e8_feb8_6659_fd93;

/// Avalanche mix of a 64-bit value (`MurmurHash64`; `Hash<T>` of a value of at most 64
/// bits).
#[inline]
pub const fn murmur_hash64(mut x: u64) -> u64 {
    x ^= x >> 32;
    x = x.wrapping_mul(MULTIPLIER);
    x ^= x >> 32;
    x = x.wrapping_mul(MULTIPLIER);
    x ^ (x >> 32)
}

/// Hash of a byte string (`Hash(const char *, size_t)`, also used for VARCHAR/BLOB, and
/// `Hash(const char *)` of a NUL-terminated string).
#[inline]
pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut h = 0xe17a_1465 ^ (bytes.len() as u64).wrapping_mul(0xc6a4_a793_5bd1_e995);
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for &block in chunks {
        h ^= u64::from_le_bytes(block);
        h = h.wrapping_mul(MULTIPLIER);
    }
    if !remainder.is_empty() {
        // The remainder zero-padded to 8 bytes, read without a `memcpy` call: from the
        // (overlapping) last 8 bytes when there are that many, byte by byte otherwise.
        let block = if let Some(last) = bytes.last_chunk::<8>() {
            u64::from_le_bytes(*last) >> (8 * (8 - remainder.len()))
        } else {
            remainder.iter().enumerate().fold(0u64, |block, (index, &byte)| {
                block | (u64::from(byte) << (8 * index))
            })
        };
        h ^= block;
        h = h.wrapping_mul(MULTIPLIER);
    }
    murmur_hash64(h)
}
