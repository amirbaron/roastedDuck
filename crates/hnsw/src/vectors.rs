//! The vectors of the nodes, with what a metric needs to know of each.

use crate::metric::Metric;

/// A vector and its length. Cosine distances divide by the lengths, which would take twice the
/// work of the product if they were computed for every pair. Zero for the other metrics.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Point<'a> {
    pub vector: &'a [f32],
    pub length: f32,
}

#[derive(Debug)]
pub(crate) struct Vectors {
    dimensions: usize,
    values: Vec<f32>,
    lengths: Vec<f32>,
}

impl Vectors {
    pub fn new(dimensions: usize) -> Self {
        Self {
            dimensions,
            values: Vec::new(),
            lengths: Vec::new(),
        }
    }

    /// No vectors yet, of the same dimensions.
    pub fn like(&self) -> Self {
        Self::new(self.dimensions)
    }

    pub fn from_values(dimensions: usize, values: Vec<f32>, metric: Metric) -> Self {
        let lengths = values
            .chunks_exact(dimensions)
            .map(|vector| metric.point(vector).length)
            .collect();
        Self {
            dimensions,
            values,
            lengths,
        }
    }

    pub fn reserve(&mut self, nodes: usize) {
        let more = nodes.saturating_sub(self.lengths.len());
        self.values.reserve_exact(more * self.dimensions);
        self.lengths.reserve_exact(more);
    }

    pub fn push(&mut self, point: Point<'_>) {
        self.values.extend_from_slice(point.vector);
        self.lengths.push(point.length);
    }

    pub fn replace(&mut self, slot: u32, point: Point<'_>) {
        let slot = slot as usize;
        self.values[slot * self.dimensions..][..self.dimensions].copy_from_slice(point.vector);
        self.lengths[slot] = point.length;
    }

    #[inline]
    pub fn get(&self, slot: u32) -> Point<'_> {
        let slot = slot as usize;
        Point {
            vector: &self.values[slot * self.dimensions..][..self.dimensions],
            length: self.lengths[slot],
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = &[f32]> {
        self.values.chunks_exact(self.dimensions)
    }
}
