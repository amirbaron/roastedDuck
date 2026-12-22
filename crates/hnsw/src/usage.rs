//! The memory the reference implementation reports for the same index. Its size is part of
//! the output of `pragma_hnsw_index_info`, so it is computed the way it allocates.

/// An arena allocator that doubles its arenas, by its sizes only.
#[derive(Clone, Debug)]
pub(crate) struct Arenas {
    alignment: usize,
    capacity: usize,
    used: usize,
    /// Unused bytes: padding, and the ends of the arenas before the last one.
    pub wasted: usize,
    /// All arenas together.
    pub total: usize,
}

impl Arenas {
    const FIRST: usize = 4 * 1024 * 1024;
    const HEAD: usize = 16;

    pub fn new(alignment: usize) -> Self {
        Self {
            alignment,
            capacity: Self::FIRST,
            used: Self::HEAD.next_multiple_of(alignment),
            wasted: 0,
            total: 0,
        }
    }

    /// The unused end of the last arena.
    pub fn free(&self) -> usize {
        if self.total == 0 {
            0
        } else {
            self.capacity - self.used
        }
    }

    pub fn allocate(&mut self, bytes: usize) {
        let padded = bytes.next_multiple_of(self.alignment);
        if self.total == 0 || self.used + padded >= self.capacity {
            self.wasted += self.free();
            self.capacity = 2 * self.capacity.max(padded.next_power_of_two());
            self.used = Self::HEAD.next_multiple_of(self.alignment);
            self.total += self.capacity;
        }
        self.wasted += padded - bytes;
        self.used += padded;
    }
}
