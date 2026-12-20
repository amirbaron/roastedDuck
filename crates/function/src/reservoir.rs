//! Weighted sampling shared by TABLESAMPLE and `reservoir_quantile`.
use std::cmp::Ordering;
use std::collections::BinaryHeap;

use crate::random::RandomEngine;

/// A reservoir entry: the negated weight and the index into the sample's selection, in
/// a max-heap whose top is the entry with the smallest weight (DuckDB's
/// `std::priority_queue<std::pair<double, idx_t>>`).
#[derive(Clone, Copy, Debug)]
struct WeightEntry {
    negated_weight: f64,
    index: usize,
}

impl PartialEq for WeightEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for WeightEntry {}

impl PartialOrd for WeightEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for WeightEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.negated_weight
            .total_cmp(&other.negated_weight)
            .then(self.index.cmp(&other.index))
    }
}

/// The weights and skip counters of weighted reservoir sampling (DuckDB's
/// `BaseReservoirSampling`).
#[derive(Debug)]
pub struct BaseReservoirSampling {
    pub random: RandomEngine,
    weights: BinaryHeap<WeightEntry>,
    remaining_skip: u64,
    pub num_entries_seen_total: u64,
}

impl BaseReservoirSampling {
    pub fn new(seed: u64) -> Self {
        Self {
            random: RandomEngine::new(seed),
            weights: BinaryHeap::new(),
            remaining_skip: 0,
            num_entries_seen_total: 0,
        }
    }

    /// Draws how many rows to skip before the next replacement (`SetNextEntry`).
    fn set_next_entry(&mut self) {
        let Some(&top) = self.weights.peek() else {
            return;
        };
        let threshold = -top.negated_weight;
        let r = self.random.next_random32();
        let x_w = r.ln() / threshold.ln();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "idx_t(ceil(x_w))"
        )]
        let next = if x_w >= 1.0 && x_w.is_finite() {
            x_w.ceil() as u64
        } else {
            1
        };
        self.remaining_skip = next;
    }

    pub const ENTRY_SIZE: usize = size_of::<WeightEntry>();

    pub fn weight_count(&self) -> usize {
        self.weights.len()
    }

    pub fn pop_min(&mut self) -> Option<usize> {
        self.weights.pop().map(|entry| entry.index)
    }

    /// Quantiles enter weighted sampling immediately after the first full sample.
    pub fn for_quantile(size: usize) -> Self {
        let mut sample = Self::new(1);
        sample.weights = (0..size)
            .map(|index| WeightEntry {
                negated_weight: -sample.random.next_random(),
                index,
            })
            .collect();
        sample.set_next_entry();
        sample
    }

    /// Consume one non-null aggregate input. DuckDB draws a double for its new key.
    pub fn quantile_slot(&mut self) -> Option<usize> {
        if self.remaining_skip > 0 {
            self.remaining_skip -= 1;
            return None;
        }
        self.replace(RandomEngine::next_random_in)
    }

    /// TABLESAMPLE advances by the offset itself and draws a 32-bit replacement key.
    pub fn next_in_chunk(&mut self, remaining: u64) -> Option<(u64, usize)> {
        let offset = self.remaining_skip;
        if offset >= remaining {
            self.remaining_skip -= remaining;
            return None;
        }
        self.replace(RandomEngine::next_random32_in)
            .map(|index| (offset, index))
    }

    fn replace(&mut self, draw: fn(&mut RandomEngine, f64, f64) -> f64) -> Option<usize> {
        let mut lightest = self.weights.peek_mut()?;
        let index = lightest.index;
        lightest.negated_weight = -draw(&mut self.random, -lightest.negated_weight, 1.0);
        drop(lightest);
        self.set_next_entry();
        Some(index)
    }

    /// Gives every sampled row a weight: the top `count` order statistics of
    /// `num_entries_seen_total` uniform draws, shuffled (`FillWeights`).
    pub fn fill_weights(&mut self, count: usize) {
        if !self.weights.is_empty() {
            return;
        }
        let mut weights = Vec::with_capacity(count);
        let mut bound = 1.0;
        for i in 0..count {
            // A sample of Beta(n - i, 1).
            #[allow(clippy::cast_precision_loss, reason = "double(n - i)")]
            let exponent = 1.0 / (self.num_entries_seen_total - i as u64) as f64;
            bound *= self.random.next_random().powf(exponent);
            weights.push(bound);
        }
        self.random.libcxx_shuffle(&mut weights);
        for (index, weight) in weights.into_iter().enumerate() {
            // Clamped like DuckDB to avoid zero weights from underflow.
            self.weights.push(WeightEntry {
                negated_weight: -weight.max(f64::MIN_POSITIVE),
                index,
            });
        }
        self.set_next_entry();
    }
}
