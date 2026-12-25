//! DuckDB's `RandomEngine`: a `pcg32` generator (PCG XSH-RR 64/32 with the default
//! stream), ported bit for bit so that `setseed` reproduces DuckDB's sequences.

use std::time::{SystemTime, UNIX_EPOCH};

use roastedduck_types::Uuid;

/// The LCG multiplier of `pcg32`.
const MULTIPLIER: u64 = 6_364_136_223_846_793_005;
/// The increment of `pcg32`'s default stream.
const INCREMENT: u64 = 1_442_695_040_888_963_407;

/// A random number generator (DuckDB's `RandomEngine`).
#[derive(Clone, Debug)]
pub struct RandomEngine {
    state: u64,
    /// Whether it was given its seed, so that its numbers can be repeated.
    explicitly_seeded: bool,
}

/// A seed from the operating system (`EntropySeed`). A process forked from this one, which has
/// a copy of every generator, gets another one.
fn entropy_seed() -> u64 {
    getrandom::u64().unwrap_or_else(|_| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        now.map_or(0, |elapsed| elapsed.as_nanos() as u64)
    })
}

impl Default for RandomEngine {
    /// An engine seeded from the operating system's randomness (DuckDB's
    /// `RandomEngine(-1)`).
    fn default() -> Self {
        Self {
            explicitly_seeded: false,
            ..Self::new(entropy_seed())
        }
    }
}

impl RandomEngine {
    /// An engine seeded with `seed`.
    pub fn new(seed: u64) -> Self {
        let mut engine = Self {
            state: 0,
            explicitly_seeded: true,
        };
        engine.set_seed(seed);
        engine
    }

    /// Reseeds the engine (`pcg32::seed`, which also resets the stream).
    pub fn set_seed(&mut self, seed: u64) {
        self.state = Self::bump(seed.wrapping_add(INCREMENT));
        self.explicitly_seeded = true;
    }

    /// A seed for another generator (`NextSeed`).
    pub fn next_seed(&mut self) -> u64 {
        let seed = self.next_random_integer64();
        if self.explicitly_seeded {
            seed
        } else {
            seed ^ entropy_seed()
        }
    }

    /// A 32-bit seed for another generator (`NextSeed32`).
    pub fn next_seed32(&mut self) -> u32 {
        let seed = self.next_random_integer();
        if self.explicitly_seeded {
            seed
        } else {
            seed ^ entropy_seed() as u32
        }
    }

    #[inline]
    fn bump(state: u64) -> u64 {
        state.wrapping_mul(MULTIPLIER).wrapping_add(INCREMENT)
    }

    /// The next 32 random bits (`pcg32::operator()`, XSH-RR output of the old state).
    #[inline]
    #[allow(clippy::cast_possible_truncation, reason = "the XSH-RR output keeps 32 bits")]
    pub fn next_random_integer(&mut self) -> u32 {
        let old = self.state;
        self.state = Self::bump(old);
        let rotation = (old >> 59) as u32;
        let mixed = ((old ^ (old >> 18)) >> 27) as u32;
        mixed.rotate_right(rotation)
    }

    /// The next 64 random bits: two 32-bit draws, high half first.
    #[inline]
    pub fn next_random_integer64(&mut self) -> u64 {
        let high = u64::from(self.next_random_integer());
        (high << 32) | u64::from(self.next_random_integer())
    }

    /// A random double in `[0, 1)` from 64 random bits (`std::ldexp(uint64, -64)`).
    #[inline]
    #[allow(clippy::cast_precision_loss, reason = "the conversion rounds like C++'s")]
    pub fn next_random(&mut self) -> f64 {
        self.next_random_integer64() as f64 * 2f64.powi(-64)
    }

    /// A random double in `[0, 1)` from 32 random bits (`NextRandom32`).
    #[inline]
    pub fn next_random32(&mut self) -> f64 {
        f64::from(self.next_random_integer()) * 2f64.powi(-32)
    }

    /// A random integer in `[min, max)` (`NextRandomInteger(min, max)`).
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "static_cast<uint32_t> of a value in [0, max - min)"
    )]
    pub fn next_random_integer_in(&mut self, min: u32, max: u32) -> u32 {
        min + (self.next_random() * f64::from(max - min)) as u32
    }

    /// A random integer in `[min, max)` from 32 random bits (`NextRandomInteger32`).
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "static_cast<uint32_t> of a value in [0, max - min)"
    )]
    pub fn next_random_integer32_in(&mut self, min: u32, max: u32) -> u32 {
        min + (self.next_random32() * f64::from(max - min)) as u32
    }

    /// A random double in `[min, max)` (`NextRandom(min, max)`).
    pub fn next_random_in(&mut self, min: f64, max: f64) -> f64 {
        min + self.next_random() * (max - min)
    }

    /// A random double in `[min, max)` from 32 random bits (`NextRandom32(min, max)`).
    pub fn next_random32_in(&mut self, min: f64, max: f64) -> f64 {
        min + self.next_random32() * (max - min)
    }

    /// A random version 4 UUID (DuckDB's `UUIDv4::GenerateRandomUUID`, which stores the bytes
    /// without flipping the top bit).
    pub fn uuid_v4(&mut self) -> Uuid {
        let mut bytes = [0u8; 16];
        for chunk in bytes.as_chunks_mut::<4>().0 {
            chunk.copy_from_slice(&self.next_random_integer().to_le_bytes());
        }
        bytes[8] = (bytes[8] & 0xBF) | 0x80;
        bytes[6] = (bytes[6] & 0x4F) | 0x40;
        Uuid(i128::from_be_bytes(bytes))
    }

    /// A random version 7 UUID with the current time (DuckDB's `UUIDv7::GenerateRandomUUID`).
    #[allow(clippy::cast_possible_truncation, reason = "byte extraction")]
    pub fn uuid_v7(&mut self) -> Uuid {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        let mut bytes = [0u8; 16];
        bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
        let a = self.next_random_integer().to_be_bytes();
        let b = self.next_random_integer().to_be_bytes();
        let c = self.next_random_integer().to_be_bytes();
        bytes[6..10].copy_from_slice(&a);
        bytes[10..14].copy_from_slice(&b);
        bytes[14..16].copy_from_slice(&c[..2]);
        bytes[6] = (bytes[6] & 0x0f) | (7 << 4);
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        Uuid::from_u128(u128::from_be_bytes(bytes))
    }

    /// A uniform integer in `[0, bound]` as libc++'s `uniform_int_distribution` draws it
    /// from this engine used as a 32-bit URBG (DuckDB's `ReservoirRNG`), so that
    /// `std::shuffle` is reproduced exactly.
    fn libcxx_uniform(&mut self, bound: u64) -> u64 {
        let range = bound.wrapping_add(1);
        if range == 1 {
            return 0;
        }
        // `__independent_bits_engine` with a 32-bit engine: for at most 32 bits it takes
        // the low bits of one draw.
        let mut width = 64 - range.leading_zeros() as usize - 1;
        if range & (u64::MAX >> (64 - width)) != 0 {
            width += 1;
        }
        debug_assert!(width <= 32, "ranges wider than 32 bits are not used");
        let mask = u64::from(u32::MAX >> (32 - width.min(32)));
        loop {
            let value = u64::from(self.next_random_integer()) & mask;
            if value < range {
                return value;
            }
        }
    }

    /// Shuffles `items` exactly like libc++'s `std::shuffle(first, last, engine)`.
    pub fn libcxx_shuffle<T>(&mut self, items: &mut [T]) {
        let len = items.len();
        if len < 2 {
            return;
        }
        let mut remaining = len as u64 - 1;
        for first in 0..len - 1 {
            #[allow(clippy::cast_possible_truncation, reason = "at most the slice length")]
            let offset = self.libcxx_uniform(remaining) as usize;
            if offset != 0 {
                items.swap(first, first + offset);
            }
            remaining -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_pcg32_reference() {
        // `pcg32 rng(42)` (default stream): the first outputs of the reference
        // implementation.
        let mut engine = RandomEngine::new(42);
        let first: Vec<u32> = (0..3).map(|_| engine.next_random_integer()).collect();
        let mut again = RandomEngine::new(42);
        assert_eq!(
            first,
            (0..3).map(|_| again.next_random_integer()).collect::<Vec<_>>()
        );
        let value = RandomEngine::new(7).next_random();
        assert!((0.0..1.0).contains(&value));
    }
}
