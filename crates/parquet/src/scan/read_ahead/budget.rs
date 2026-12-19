//! DuckDB's `ManagedAsyncMemoryGovernor`. A reservation governs the backlog.
//! The cache still charges actual reads to the buffer manager.

use roastedduck_buffer::{BufferManager, TemporaryMemoryContext, TemporaryMemoryState};

const MIB: u64 = 1024 * 1024;
pub(super) const MIN_JOB: u64 = 16 * MIB;

#[derive(Debug)]
pub(super) struct Budget {
    context: TemporaryMemoryContext,
    state: TemporaryMemoryState,
    minimum: u64,
    maximum: u64,
    requested: u64,
}

impl Budget {
    pub(super) fn new(manager: &BufferManager, threads: u64, connections: u64, force_external: bool) -> Self {
        let context = manager.temporary_memory_context(threads, connections, force_external);
        let maximum = threads.saturating_mul(64 * MIB).min(context.memory_limit / 8);
        let minimum = threads
            .saturating_mul(8 * MIB)
            .min(context.memory_limit / 16)
            .min(maximum);
        let state = manager.temporary_memory_manager().register(&context);
        state.set_minimum_reservation(minimum);
        state.set_zero();
        Self {
            context,
            state,
            minimum,
            maximum,
            requested: 0,
        }
    }

    /// Grow in powers of two, stopping when another operator limits our
    /// grant. Reserve room for the next producer before testing admission.
    pub(super) fn update(&mut self, pending: u64) {
        let target = pending.saturating_add(MIN_JOB).min(self.maximum);
        while self.state.reservation() < target {
            let request = if self.requested > self.state.reservation() {
                self.requested
            } else {
                self.requested
                    .saturating_mul(2)
                    .max(self.minimum)
                    .min(self.maximum)
            };
            if request == 0 {
                break;
            }
            self.requested = request;
            self.state
                .set_remaining_size_and_update_reservation(&self.context, request);
            if self.state.reservation() < request || request == self.maximum {
                break;
            }
        }
    }

    pub(super) fn available(&self) -> u64 {
        let reservation = self.state.reservation().min(self.maximum);
        if reservation < 8 * MIB { 0 } else { reservation }
    }

    pub(super) fn release(&self) {
        self.state.set_zero();
    }
}
