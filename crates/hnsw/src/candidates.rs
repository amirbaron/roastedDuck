//! The two candidate queues of a graph traversal.
//!
//! Both compare distances only. Which of two equally distant candidates wins follows from
//! the exact steps of the reference containers, so those steps are kept.

/// A node and its distance to the vector being searched for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Candidate {
    pub distance: f32,
    pub slot: u32,
}

/// The best candidates, nearest first.
#[derive(Debug, Default)]
pub(crate) struct Nearest(Vec<Candidate>);

impl Nearest {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn as_slice(&self) -> &[Candidate] {
        &self.0
    }

    /// The distance of the worst candidate kept.
    #[inline]
    pub fn radius(&self) -> Option<f32> {
        self.0.last().map(|worst| worst.distance)
    }

    /// `std::lower_bound`: a new candidate goes before the equally distant ones. Spelled out
    /// because NaN distances leave the buffer unordered, where the probe sequence matters.
    #[inline]
    fn position(&self, distance: f32) -> usize {
        let mut first = 0;
        let mut length = self.0.len();
        while length != 0 {
            let half = length / 2;
            if self.0[first + half].distance < distance {
                first += half + 1;
                length -= half + 1;
            } else {
                length = half;
            }
        }
        first
    }

    pub fn insert(&mut self, candidate: Candidate) {
        self.0.insert(self.position(candidate.distance), candidate);
    }

    /// Keeps at most `limit` candidates.
    #[inline]
    pub fn insert_bounded(&mut self, candidate: Candidate, limit: usize) {
        let position = self.position(candidate.distance);
        if position == limit {
            return;
        }
        if self.0.len() == limit {
            self.0.pop();
        }
        self.0.insert(position, candidate);
    }

    /// The diversity heuristic of the paper: keeps a candidate only when no kept one is
    /// nearer to it than the center is.
    pub fn keep_diverse(&mut self, needed: usize, between: impl Fn(u32, u32) -> f32) {
        if self.0.len() < needed {
            return;
        }
        let mut kept = 1;
        for position in 1..self.0.len() {
            if kept == needed {
                break;
            }
            let candidate = self.0[position];
            let near_a_kept_one = self.0[..kept]
                .iter()
                .any(|other| between(candidate.slot, other.slot) < candidate.distance);
            if !near_a_kept_one {
                self.0[kept] = candidate;
                kept += 1;
            }
        }
        self.0.truncate(kept);
    }
}

/// The candidates whose neighbors are still to be visited: a binary heap, nearest first.
#[derive(Debug, Default)]
pub(crate) struct Frontier(Vec<Candidate>);

impl Frontier {
    pub fn clear(&mut self) {
        self.0.clear();
    }

    #[inline]
    pub fn nearest(&self) -> Option<Candidate> {
        self.0.first().copied()
    }

    #[inline]
    pub fn push(&mut self, candidate: Candidate) {
        let mut position = self.0.len();
        self.0.push(candidate);
        while position > 0 {
            let parent = (position - 1) / 2;
            if self.0[parent].distance > candidate.distance {
                self.0[position] = self.0[parent];
                position = parent;
            } else {
                break;
            }
        }
        self.0[position] = candidate;
    }

    #[inline]
    pub fn pop(&mut self) {
        let Some(moved) = self.0.pop() else { return };
        if self.0.is_empty() {
            return;
        }
        let heap = self.0.as_mut_slice();
        let mut position = 0;
        loop {
            let (mut next, mut distance) = (position, moved.distance);
            for child in [2 * position + 1, 2 * position + 2] {
                if child < heap.len() && distance > heap[child].distance {
                    (next, distance) = (child, heap[child].distance);
                }
            }
            if next == position {
                break;
            }
            heap[position] = heap[next];
            position = next;
        }
        heap[position] = moved;
    }
}
