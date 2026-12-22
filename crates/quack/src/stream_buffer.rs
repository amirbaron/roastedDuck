//! Hands the batches of a stream from those who make them to those who use them
//! (`QuackClaimBuffer`).
//!
//! The batches of a stream are numbered from 1 without gaps, but arrive in any order: many
//! threads make them, and many requests carry them. A consumer that needs the order claims
//! the next number and waits for that batch alone; one that does not takes whatever is
//! there. A full buffer holds the producers back, which is how a slow client slows down the
//! query it reads.
//!
//! Both sides either wait on the buffer or leave a [`Wake`] and come back when it is called,
//! so that a scheduler's thread is never held by a slow peer.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use roastedduck_common::{Error, ErrorKind};

/// Called once when a wait may be over; calling it too early does no harm.
pub type Wake = Box<dyn FnOnce() + Send>;

/// How long a wait lasts before the waiting side looks whether it was cancelled.
const WAIT_SLICE: Duration = Duration::from_millis(200);

/// What a consumer wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claim {
    /// The batch with this number.
    Batch(u64),
    /// Any batch.
    Any,
}

/// What a consumer gets.
#[derive(Debug)]
pub enum Pop<T> {
    Batch(u64, T),
    /// The batch is not there yet.
    Empty,
    /// The stream ended, and the batch is not part of it.
    Finished,
    Failed(Error),
}

/// What became of a batch.
#[derive(Debug)]
pub enum Push<T> {
    Taken,
    /// The stream has the batch already, because the client repeated a request, or it is
    /// closed.
    Dropped,
    /// There is no room now.
    Full(T),
}

/// The numbers up to some number, and a few above it (`QuackDenseIndexSet`).
#[derive(Debug, Default)]
pub struct DenseSet {
    /// Every number from 1 to this one is in the set.
    contiguous: u64,
    above: BTreeSet<u64>,
}

impl DenseSet {
    pub fn contains(&self, index: u64) -> bool {
        index <= self.contiguous || self.above.contains(&index)
    }

    pub fn insert(&mut self, index: u64) {
        if self.contains(index) {
            return;
        }
        self.above.insert(index);
        while self.above.remove(&(self.contiguous + 1)) {
            self.contiguous += 1;
        }
    }

    /// The highest number that has all the numbers below it.
    pub const fn contiguous(&self) -> u64 {
        self.contiguous
    }
}

/// See the module documentation.
#[derive(Debug)]
pub struct StreamBuffer<T> {
    state: Mutex<State<T>>,
    /// Signal a batch to those who wait for it. With one condition for all, each batch would
    /// wake every request of a client that reads far ahead.
    arrived: [Condvar; 32],
    /// Signals room, and the end.
    has_room: Condvar,
    /// The bytes the buffer holds before producers have to wait; 0 for no limit.
    capacity: u64,
}

struct State<T> {
    next_claim: u64,
    batches: BTreeMap<u64, (T, u64)>,
    bytes: u64,
    /// Every batch that ever came, to drop the ones a client repeats.
    seen: DenseSet,
    pushed: u64,
    finished: bool,
    error: Option<Error>,
    /// Consumers that wait for one batch, for any batch, and producers that wait for room.
    waiting: Vec<(Claim, Wake)>,
    waiting_for_room: Vec<Wake>,
}

impl<T> std::fmt::Debug for State<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("batches", &self.batches.len())
            .field("bytes", &self.bytes)
            .field("pushed", &self.pushed)
            .field("finished", &self.finished)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<T> State<T> {
    /// Whether there is room for `bytes` more. The next batch a consumer waits for always
    /// fits, because nothing else would ever make room.
    fn fits(&self, index: u64, bytes: u64, capacity: u64) -> bool {
        capacity == 0
            || self.bytes + bytes <= capacity
            || self
                .batches
                .first_key_value()
                .is_none_or(|(&first, _)| first > index)
    }

    fn is_closed(&self) -> bool {
        self.finished || self.error.is_some()
    }

    fn is_ready(&self, claim: Claim) -> bool {
        self.is_closed()
            || match claim {
                Claim::Batch(index) => self.batches.contains_key(&index),
                Claim::Any => !self.batches.is_empty(),
            }
    }

    /// Adds a batch that fits, and returns whom to wake.
    fn add(&mut self, index: u64, batch: T, bytes: u64) -> Option<Wake> {
        self.seen.insert(index);
        self.batches.insert(index, (batch, bytes));
        self.bytes += bytes;
        self.pushed += 1;
        // One batch is work for one consumer.
        let waiter = self
            .waiting
            .iter()
            .position(|(claim, _)| matches!(claim, Claim::Any) || *claim == Claim::Batch(index));
        waiter.map(|position| self.waiting.swap_remove(position).1)
    }

    /// Everyone who waits, when the stream closes.
    fn all_waiting(&mut self) -> Vec<Wake> {
        let consumers = self.waiting.drain(..).map(|(_, wake)| wake);
        consumers.chain(self.waiting_for_room.drain(..)).collect()
    }
}

impl<T> StreamBuffer<T> {
    pub const fn new(capacity: u64) -> Self {
        Self {
            state: Mutex::new(State {
                next_claim: 1,
                batches: BTreeMap::new(),
                bytes: 0,
                seen: DenseSet {
                    contiguous: 0,
                    above: BTreeSet::new(),
                },
                pushed: 0,
                finished: false,
                error: None,
                waiting: Vec::new(),
                waiting_for_room: Vec::new(),
            }),
            arrived: [const { Condvar::new() }; 32],
            has_room: Condvar::new(),
            capacity,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Where to wait for a batch.
    fn arrival(&self, claim: Claim) -> &Condvar {
        let place = match claim {
            Claim::Batch(index) => index as usize % self.arrived.len(),
            Claim::Any => 0,
        };
        &self.arrived[place]
    }

    /// Tells about a new batch, after the lock is gone.
    fn announce(&self, index: u64, wake: Option<Wake>) {
        self.arrival(Claim::Batch(index)).notify_all();
        self.arrival(Claim::Any).notify_all();
        if let Some(wake) = wake {
            wake();
        }
    }

    /// Tells everyone about the end, after the lock is gone.
    fn announce_end(&self, wakes: Vec<Wake>) {
        for arrived in &self.arrived {
            arrived.notify_all();
        }
        self.has_room.notify_all();
        for wake in wakes {
            wake();
        }
    }

    /// The next batch nobody claimed.
    pub fn claim(&self) -> Claim {
        let mut state = self.lock();
        let index = state.next_claim;
        state.next_claim += 1;
        Claim::Batch(index)
    }

    /// Adds a batch if there is room. If not, `wake` may leave a call for when there is.
    pub fn try_push(&self, index: u64, batch: T, bytes: u64, wake: impl FnOnce() -> Option<Wake>) -> Push<T> {
        let mut state = self.lock();
        if state.is_closed() || state.seen.contains(index) {
            return Push::Dropped;
        }
        if !state.fits(index, bytes, self.capacity) {
            state.waiting_for_room.extend(wake());
            return Push::Full(batch);
        }
        let wake = state.add(index, batch, bytes);
        drop(state);
        self.announce(index, wake);
        Push::Taken
    }

    /// Adds a batch, waiting for room until the stream closes.
    pub fn push(&self, index: u64, batch: T, bytes: u64) {
        let mut state = self.lock();
        while !state.is_closed() && !state.seen.contains(index) && !state.fits(index, bytes, self.capacity) {
            state = self.has_room.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        if state.is_closed() || state.seen.contains(index) {
            return;
        }
        let wake = state.add(index, batch, bytes);
        drop(state);
        self.announce(index, wake);
    }

    /// Takes the claimed batch if it is there.
    pub fn pop(&self, claim: Claim) -> Pop<T> {
        let mut state = self.lock();
        if let Some(error) = &state.error {
            return Pop::Failed(error.clone());
        }
        let entry = match claim {
            Claim::Batch(index) => state.batches.remove_entry(&index),
            Claim::Any => state.batches.pop_first(),
        };
        let Some((index, (batch, bytes))) = entry else {
            return if state.finished { Pop::Finished } else { Pop::Empty };
        };
        state.bytes -= bytes;
        let wakes = std::mem::take(&mut state.waiting_for_room);
        drop(state);
        self.has_room.notify_all();
        for wake in wakes {
            wake();
        }
        Pop::Batch(index, batch)
    }

    /// Calls `wake` when the claimed batch may be there. Returns false, without keeping
    /// `wake`, if [`Self::pop`] has an answer already.
    pub fn wake_when_ready(&self, claim: Claim, wake: impl FnOnce() -> Wake) -> bool {
        let mut state = self.lock();
        if state.is_ready(claim) {
            return false;
        }
        state.waiting.push((claim, wake()));
        true
    }

    /// Waits a moment for the claimed batch; the caller then pops, and looks whether it was
    /// cancelled.
    pub fn wait(&self, claim: Claim) {
        let state = self.lock();
        if !state.is_ready(claim) {
            drop(self.arrival(claim).wait_timeout(state, WAIT_SLICE));
        }
    }

    /// Ends the stream. If `total` is known, a stream of fewer batches is an error rather
    /// than a short result.
    pub fn finish(&self, total: Option<u64>) {
        let mut state = self.lock();
        if let Some(total) = total
            && state.error.is_none()
            && state.pushed != total
        {
            state.error = Some(Error::new(
                ErrorKind::Io,
                format!(
                    "Quack stream ended with {} of {total} batches received",
                    state.pushed
                ),
            ));
        }
        state.finished = true;
        let wakes = state.all_waiting();
        drop(state);
        self.announce_end(wakes);
    }

    /// Ends the stream with an error, unless it has one.
    pub fn fail(&self, error: Error) {
        let mut state = self.lock();
        state.error.get_or_insert(error);
        state.finished = true;
        let wakes = state.all_waiting();
        drop(state);
        self.announce_end(wakes);
    }

    pub fn error(&self) -> Option<Error> {
        self.lock().error.clone()
    }

    /// Whether the stream ended, well or not.
    pub fn is_finished(&self) -> bool {
        self.lock().finished
    }

    /// Whether the stream ended and every batch was taken.
    pub fn is_exhausted(&self) -> bool {
        let state = self.lock();
        state.finished && state.batches.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    fn counter() -> (Arc<AtomicUsize>, impl Fn() -> Wake) {
        let count = Arc::new(AtomicUsize::new(0));
        let shared = Arc::clone(&count);
        (count, move || {
            let count = Arc::clone(&shared);
            Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            }) as Wake
        })
    }

    fn popped(pop: Pop<&'static str>) -> Option<(u64, &'static str)> {
        match pop {
            Pop::Batch(index, batch) => Some((index, batch)),
            _ => None,
        }
    }

    #[test]
    fn a_claim_gets_its_batch_whatever_the_order() {
        let buffer = StreamBuffer::new(0);
        let (first, second) = (buffer.claim(), buffer.claim());
        let (woken, wake) = counter();
        assert!(buffer.wake_when_ready(first, &wake));
        buffer.push(2, "b", 1);
        assert_eq!(woken.load(Ordering::SeqCst), 0);
        assert!(matches!(buffer.pop(first), Pop::Empty));
        buffer.push(1, "a", 1);
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        assert!(!buffer.wake_when_ready(first, &wake));
        assert_eq!(popped(buffer.pop(second)), Some((2, "b")));
        assert_eq!(popped(buffer.pop(first)), Some((1, "a")));
        buffer.finish(Some(2));
        assert!(matches!(buffer.pop(Claim::Any), Pop::Finished));
    }

    #[test]
    fn a_full_buffer_takes_the_next_batch_but_no_other() {
        let buffer = StreamBuffer::new(10);
        let (woken, wake) = counter();
        assert!(matches!(buffer.try_push(5, "e", 100, || None), Push::Taken));
        assert!(matches!(
            buffer.try_push(6, "f", 1, || Some(wake())),
            Push::Full("f")
        ));
        assert!(matches!(buffer.try_push(4, "d", 100, || None), Push::Taken));
        assert_eq!(popped(buffer.pop(Claim::Any)), Some((4, "d")));
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        assert_eq!(popped(buffer.pop(Claim::Any)), Some((5, "e")));
        assert!(matches!(buffer.try_push(6, "f", 1, || None), Push::Taken));
    }

    #[test]
    fn repeated_batches_are_dropped_and_missing_ones_an_error() {
        let buffer = StreamBuffer::new(0);
        buffer.push(1, "a", 1);
        assert!(popped(buffer.pop(Claim::Any)).is_some());
        assert!(matches!(buffer.try_push(1, "a", 1, || None), Push::Dropped));
        buffer.finish(Some(2));
        let Pop::Failed(error) = buffer.pop(Claim::Any) else {
            panic!("a lost batch must fail the stream");
        };
        assert_eq!(
            error.raw_message(),
            "Quack stream ended with 1 of 2 batches received"
        );
    }

    #[test]
    fn closing_wakes_every_waiter() {
        let buffer = Arc::new(StreamBuffer::new(1));
        buffer.push(1, "a", 1);
        let pusher = std::thread::spawn({
            let buffer = Arc::clone(&buffer);
            move || buffer.push(2, "b", 1)
        });
        let (woken, wake) = counter();
        assert!(buffer.wake_when_ready(Claim::Batch(7), &wake));
        buffer.fail(Error::invalid_input("stop"));
        pusher.join().unwrap();
        assert_eq!(woken.load(Ordering::SeqCst), 1);
        assert!(matches!(buffer.try_push(3, "c", 1, || None), Push::Dropped));
    }

    #[test]
    fn dense_sets_grow_from_the_front() {
        let mut set = DenseSet::default();
        for index in [2, 3, 1, 5, 5] {
            set.insert(index);
        }
        assert_eq!(set.contiguous(), 3);
        assert!(set.contains(5) && !set.contains(4));
    }
}
