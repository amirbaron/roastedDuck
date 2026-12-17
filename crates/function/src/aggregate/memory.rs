//! The memory of aggregate states that grow with their input (DuckDB allocates it from the
//! `ArenaAllocator` of the states' owner, whose chunks come from the buffer allocator).
//!
//! The owner of a set of states (a hash table, the states of an ungrouped aggregate) holds a
//! [`StateMemory`] and passes it in [`super::AggregateInput::memory`]; a state that grows
//! charges the bytes it allocated ([`super::AggregateInput::charge`]). Charges are reserved
//! from the buffer manager in chunks that grow like the arena's (2 KiB doubling to 16 MiB,
//! at least the request), under the `ALLOCATOR` tag: they count against `memory_limit`, can
//! evict other buffers, and fail with the buffer manager's "Out of Memory Error: failed to
//! allocate data of size ..." when nothing more fits. As with an arena, nothing is returned
//! before the owner drops the [`StateMemory`] together with its states.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use roastedduck_buffer::{
    ARENA_ALLOCATOR_INITIAL_CAPACITY, ARENA_ALLOCATOR_MAX_CAPACITY, BufferManager, MemoryReservation, MemoryTag,
};
use roastedduck_common::Result;

/// The charged memory of a set of aggregate states; see the module documentation.
pub struct StateMemory {
    manager: BufferManager,
    /// Bytes the states charged.
    charged: AtomicU64,
    /// Bytes reserved from the buffer manager (at least `charged` unless a reservation
    /// failed); read without the lock on the fast path.
    reserved: AtomicU64,
    chunks: Mutex<Chunks>,
}

struct Chunks {
    reservations: Vec<MemoryReservation>,
    /// The size of the next chunk.
    next: u64,
}

impl std::fmt::Debug for StateMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateMemory")
            .field("charged", &self.charged.load(Ordering::Relaxed))
            .field("reserved", &self.reserved.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl StateMemory {
    /// The memory of states owned under `manager`.
    pub fn new(manager: BufferManager) -> Self {
        Self {
            manager,
            charged: AtomicU64::new(0),
            reserved: AtomicU64::new(0),
            chunks: Mutex::new(Chunks {
                reservations: Vec::new(),
                next: ARENA_ALLOCATOR_INITIAL_CAPACITY as u64 * 2,
            }),
        }
    }

    /// Charges `bytes` a state allocated; fails with an out-of-memory error when the
    /// buffer manager cannot reserve them.
    pub fn charge(&self, bytes: usize) -> Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let charged = self.charged.fetch_add(bytes as u64, Ordering::Relaxed) + bytes as u64;
        if charged <= self.reserved.load(Ordering::Acquire) {
            return Ok(());
        }
        self.reserve(charged)
    }

    /// Bytes charged so far.
    pub fn charged(&self) -> u64 {
        self.charged.load(Ordering::Relaxed)
    }

    /// Reserves chunks until `charged` bytes are covered (`ArenaAllocator::AllocateData` of a
    /// new chunk).
    #[cold]
    fn reserve(&self, charged: u64) -> Result<()> {
        let mut chunks = self.chunks.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut reserved = self.reserved.load(Ordering::Acquire);
        while reserved < charged {
            let size = chunks.next.max(charged - reserved);
            let reservation = self.manager.reserve_tagged(MemoryTag::Allocator, size)?;
            chunks.reservations.push(reservation);
            reserved += size;
            self.reserved.store(reserved, Ordering::Release);
            chunks.next = (chunks.next * 2).min(ARENA_ALLOCATOR_MAX_CAPACITY as u64);
        }
        Ok(())
    }
}
