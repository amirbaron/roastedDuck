//! The neighbor lists of the nodes.
//!
//! A list is a count and its slots. The slots of the base level lie next to each other; the
//! lists of the upper levels, which few nodes have, are in a second array. All words are
//! atomic, so that a parallel build can read a list while another thread changes it. Such a
//! reader may see a mixture of the old and the new list: every word below a published count
//! is a node of that level, which is all that a traversal needs.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[derive(Debug)]
pub(crate) struct Links {
    m: usize,
    m0: usize,
    levels: Vec<i16>,
    base: Vec<AtomicU32>,
    upper: Vec<AtomicU32>,
    /// Where the lists of a node start in `upper`.
    upper_starts: Vec<usize>,
    /// One bit per node.
    locks: Vec<AtomicU64>,
}

/// The neighbor list of one node on one level.
#[derive(Clone, Copy)]
pub(crate) struct List<'a>(&'a [AtomicU32]);

impl<'a> List<'a> {
    #[inline]
    pub fn len(self) -> usize {
        self.0[0].load(Ordering::Acquire) as usize
    }

    #[inline]
    pub fn capacity(self) -> usize {
        self.0.len() - 1
    }

    #[inline]
    pub fn iter(self) -> impl Iterator<Item = u32> + 'a {
        self.0[1..=self.len()]
            .iter()
            .map(|slot| slot.load(Ordering::Relaxed))
    }

    pub fn push(self, slot: u32) {
        let length = self.len();
        self.0[length + 1].store(slot, Ordering::Relaxed);
        self.0[0].store(length as u32 + 1, Ordering::Release);
    }

    pub fn replace(self, slots: impl Iterator<Item = u32>) {
        let mut length = 0;
        for (word, slot) in self.0[1..].iter().zip(slots) {
            word.store(slot, Ordering::Relaxed);
            length += 1;
        }
        self.0[0].store(length, Ordering::Release);
    }

    /// The words as they are in a file, with zeros in the unused ones. Here those can have slots of
    /// an earlier and longer list, which another thread may still be reading.
    pub fn words(self) -> impl Iterator<Item = u32> + 'a {
        let unused = self.capacity() - self.len();
        std::iter::once(self.len() as u32)
            .chain(self.iter())
            .chain(std::iter::repeat_n(0, unused))
    }
}

/// Keeps the list of one node from being changed by two threads.
pub(crate) struct ListLock<'a> {
    word: &'a AtomicU64,
    bit: u64,
}

impl Drop for ListLock<'_> {
    fn drop(&mut self) {
        self.word.fetch_and(!self.bit, Ordering::Release);
    }
}

impl Links {
    pub fn new(m: usize, m0: usize) -> Self {
        Self {
            m,
            m0,
            levels: Vec::new(),
            base: Vec::new(),
            upper: Vec::new(),
            upper_starts: Vec::new(),
            locks: Vec::new(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.levels.len()
    }

    pub fn reserve(&mut self, nodes: usize) {
        let more = nodes.saturating_sub(self.len());
        self.levels.reserve_exact(more);
        self.upper_starts.reserve_exact(more);
        self.base.reserve_exact(more * (self.m0 + 1));
    }

    /// Adds a node without neighbors.
    pub fn add(&mut self, level: i16) {
        self.levels.push(level);
        self.base
            .extend(std::iter::repeat_with(AtomicU32::default).take(self.m0 + 1));
        self.upper_starts.push(self.upper.len());
        self.upper
            .extend(std::iter::repeat_with(AtomicU32::default).take(level as usize * (self.m + 1)));
        self.locks
            .resize_with(self.levels.len().div_ceil(64), AtomicU64::default);
    }

    pub fn level(&self, slot: u32) -> i16 {
        self.levels[slot as usize]
    }

    #[inline]
    pub fn list(&self, slot: u32, level: i16) -> List<'_> {
        let slot = slot as usize;
        if level == 0 {
            let start = slot * (self.m0 + 1);
            List(&self.base[start..=start + self.m0])
        } else {
            let start = self.upper_starts[slot] + (level as usize - 1) * (self.m + 1);
            List(&self.upper[start..=start + self.m])
        }
    }

    /// Lists are changed in a few hundred instructions, so a waiting thread spins.
    pub fn lock(&self, slot: u32) -> ListLock<'_> {
        let word = &self.locks[slot as usize / 64];
        let bit = 1 << (slot % 64);
        while word.fetch_or(bit, Ordering::Acquire) & bit != 0 {
            while word.load(Ordering::Relaxed) & bit != 0 {
                std::hint::spin_loop();
            }
        }
        ListLock { word, bit }
    }
}
