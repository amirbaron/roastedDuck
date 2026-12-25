//! The nodes one traversal has seen.

/// One stamp per node. Starting a traversal changes the stamp instead of clearing the set.
#[derive(Debug, Default)]
pub(crate) struct Visits {
    stamps: Vec<u8>,
    current: u8,
}

impl Visits {
    pub fn start(&mut self, nodes: usize) {
        if self.stamps.len() < nodes {
            self.stamps.resize(nodes, 0);
        }
        self.current = self.current.wrapping_add(1);
        if self.current == 0 {
            self.stamps.fill(0);
            self.current = 1;
        }
    }

    /// Returns whether the node is new.
    #[inline]
    pub fn insert(&mut self, slot: u32) -> bool {
        std::mem::replace(&mut self.stamps[slot as usize], self.current) != self.current
    }
}
