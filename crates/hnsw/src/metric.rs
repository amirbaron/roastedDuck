//! Distances between `f32` vectors.
//!
//! The graph depends on every bit of a distance: one other rounding can choose another
//! neighbor, and then the index of a database file differs. The kernels therefore add in
//! the order of the compiled kernels of the reference extension: sixteen lanes, then four,
//! then one coordinate at a time.

#![allow(clippy::inline_always, reason = "the kernels vectorize only as one function")]

use crate::vectors::Point;

/// The distance an index is built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    /// Squared Euclidean distance.
    L2Squared,
    Cosine,
    /// One minus the inner product.
    InnerProduct,
}

impl Metric {
    /// The distance the graph orders its candidates by.
    pub fn distance(self, left: &[f32], right: &[f32]) -> f32 {
        let (left, right) = (self.point(left), self.point(right));
        match self {
            Self::L2Squared => L2Squared::distance(left, right),
            Self::Cosine => Cosine::distance(left, right),
            Self::InnerProduct => InnerProduct::distance(left, right),
        }
    }

    pub(crate) fn point(self, vector: &[f32]) -> Point<'_> {
        let length = if self == Self::Cosine {
            Squares::reduce(vector, vector).sqrt()
        } else {
            0.0
        };
        Point { vector, length }
    }
}

/// A metric chosen at compile time, so that the kernels are inlined into the traversals.
pub(crate) trait Kernel {
    fn distance(left: Point<'_>, right: Point<'_>) -> f32;
}

pub(crate) struct L2Squared;
pub(crate) struct Cosine;
pub(crate) struct InnerProduct;
/// The squared length of a vector, as the product of the vector with itself.
struct Squares;

const LANES: usize = 4;
const WIDE: usize = 4 * LANES;

type Lanes = [f32; LANES];

/// The compiled kernels start their first lane at `first` and the others at negative zero,
/// the neutral element of an addition.
#[inline]
fn start(first: f32) -> Lanes {
    [first, -0.0, -0.0, -0.0]
}

#[inline]
fn sum(lanes: Lanes) -> f32 {
    lanes[0] + lanes[1] + lanes[2] + lanes[3]
}

/// Folds the totals of the wide loop into one block, and that one into a number.
#[inline]
fn sum_wide(blocks: &[Lanes; LANES]) -> f32 {
    let mut folded = [0.0; LANES];
    for (lane, folded) in folded.iter_mut().enumerate() {
        *folded = blocks[1][lane] + blocks[0][lane] + blocks[2][lane] + blocks[3][lane];
    }
    sum(folded)
}

/// One product added to a sum, with the rounding of the target of the official extension:
/// only the ARM compiler fuses it.
#[inline(always)]
fn add_product(total: f32, left: f32, right: f32) -> f32 {
    if cfg!(target_arch = "aarch64") {
        left.mul_add(right, total)
    } else {
        total + left * right
    }
}

/// A sum over the pairs of coordinates of two vectors.
trait Sum {
    /// Adds a block of pairs, each to its own lane.
    fn add<const L: usize>(totals: &mut [f32; L], left: &[f32; L], right: &[f32; L]);

    #[inline(always)]
    fn reduce(left: &[f32], right: &[f32]) -> f32 {
        let mut total = 0.0;
        let (left_wide, left) = left.as_chunks::<WIDE>();
        let (right_wide, right) = right.as_chunks::<WIDE>();
        if !left_wide.is_empty() {
            let mut blocks = [start(-0.0); LANES];
            blocks[0] = start(total);
            for (left, right) in left_wide.iter().zip(right_wide) {
                let (left, right) = (left.as_chunks().0, right.as_chunks().0);
                for ((totals, left), right) in blocks.iter_mut().zip(left).zip(right) {
                    Self::add::<LANES>(totals, left, right);
                }
            }
            total = sum_wide(&blocks);
        }
        let (left_blocks, left) = left.as_chunks::<LANES>();
        let (right_blocks, right) = right.as_chunks::<LANES>();
        if !left_blocks.is_empty() {
            let mut totals = start(total);
            for (left, right) in left_blocks.iter().zip(right_blocks) {
                Self::add(&mut totals, left, right);
            }
            total = sum(totals);
        }
        let mut total = [total];
        for (&left, &right) in left.iter().zip(right) {
            Self::add(&mut total, &[left], &[right]);
        }
        total[0]
    }
}

impl Sum for L2Squared {
    #[inline(always)]
    fn add<const L: usize>(totals: &mut [f32; L], left: &[f32; L], right: &[f32; L]) {
        for lane in 0..L {
            let difference = left[lane] - right[lane];
            totals[lane] += difference * difference;
        }
    }
}

impl Sum for InnerProduct {
    #[inline(always)]
    fn add<const L: usize>(totals: &mut [f32; L], left: &[f32; L], right: &[f32; L]) {
        for lane in 0..L {
            totals[lane] = add_product(totals[lane], left[lane], right[lane]);
        }
    }
}

impl Sum for Squares {
    #[inline(always)]
    fn add<const L: usize>(totals: &mut [f32; L], left: &[f32; L], right: &[f32; L]) {
        for lane in 0..L {
            totals[lane] += left[lane] * right[lane];
        }
    }
}

impl Kernel for L2Squared {
    #[inline]
    fn distance(left: Point<'_>, right: Point<'_>) -> f32 {
        Self::reduce(left.vector, right.vector)
    }
}

impl Kernel for InnerProduct {
    #[inline]
    fn distance(left: Point<'_>, right: Point<'_>) -> f32 {
        1.0 - Self::reduce(left.vector, right.vector)
    }
}

impl Kernel for Cosine {
    #[inline]
    fn distance(left: Point<'_>, right: Point<'_>) -> f32 {
        match (left.length == 0.0, right.length == 0.0) {
            (true, true) => 0.0,
            (false, false) => {
                1.0 - InnerProduct::reduce(left.vector, right.vector) / (left.length * right.length)
            }
            _ => 1.0,
        }
    }
}
