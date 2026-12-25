//! Vector distance kernels shared by the `list_*` and `array_*` distance functions
//! (DuckDB's `array_kernels.hpp`).
//!
//! The sums go from left to right, but their last bits also depend on which products the
//! reference build rounds before it adds them. On ARM64 its loops multiply whole groups with
//! SIMD and fuse the products that are left over with the additions; on x86-64 they fuse every
//! product.

/// A floating point element type.
pub(crate) trait Float: roastedduck_types::NativeType + Copy + PartialOrd {
    const ZERO: Self;
    const ONE: Self;
    const MIN_POSITIVE: Self;
    const NAN: Self;
    /// The products per iteration of a loop with one sum (on ARM64).
    const GROUP: usize;
    fn abs(self) -> Self;
    fn is_finite(self) -> bool;
    fn mul_add(self, a: Self, b: Self) -> Self;
    fn sqrt(self) -> Self;
    fn add(self, other: Self) -> Self;
    fn sub(self, other: Self) -> Self;
    fn mul(self, other: Self) -> Self;
    fn div(self, other: Self) -> Self;
    fn neg(self) -> Self;
}

macro_rules! float {
    ($ty:ty, $group:expr) => {
        impl Float for $ty {
            const ZERO: Self = 0.0;
            const ONE: Self = 1.0;
            const MIN_POSITIVE: Self = <$ty>::MIN_POSITIVE;
            const NAN: Self = <$ty>::NAN;
            const GROUP: usize = $group;
            #[inline]
            fn abs(self) -> Self {
                <$ty>::abs(self)
            }
            #[inline]
            fn is_finite(self) -> bool {
                <$ty>::is_finite(self)
            }
            #[inline]
            fn mul_add(self, a: Self, b: Self) -> Self {
                <$ty>::mul_add(self, a, b)
            }
            #[inline]
            fn sqrt(self) -> Self {
                <$ty>::sqrt(self)
            }
            #[inline]
            fn add(self, other: Self) -> Self {
                self + other
            }
            #[inline]
            fn sub(self, other: Self) -> Self {
                self - other
            }
            #[inline]
            fn mul(self, other: Self) -> Self {
                self * other
            }
            #[inline]
            fn div(self, other: Self) -> Self {
                self / other
            }
            #[inline]
            fn neg(self) -> Self {
                -self
            }
        }
    };
}
// GCC's loops on Linux, Clang's elsewhere.
float!(f32, if cfg!(target_os = "linux") { 8 } else { 4 });
float!(f64, if cfg!(target_os = "linux") { 4 } else { 8 });

/// A fold of two equally long vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fold {
    InnerProduct,
    NegativeInnerProduct,
    CosineSimilarity,
    CosineDistance,
    Distance,
}

impl Fold {
    /// Whether empty inputs have a result (DuckDB's `ALLOW_EMPTY`).
    pub(crate) const fn allows_empty(self) -> bool {
        !matches!(self, Self::CosineSimilarity | Self::CosineDistance)
    }

    pub(crate) fn apply<T: Float>(self, left: &[T], right: &[T]) -> T {
        match self {
            Self::InnerProduct => inner_product(left, right),
            Self::NegativeInnerProduct => inner_product(left, right).neg(),
            Self::CosineSimilarity => cosine_similarity(left, right),
            Self::CosineDistance => T::ONE.sub(cosine_similarity(left, right)),
            Self::Distance => {
                let [sum] = sums(left, right, T::GROUP, |x, y| [(x.sub(y), x.sub(y))]);
                sum.sqrt()
            }
        }
    }
}

/// The products of the loops with the three sums of a cosine.
const COSINE_GROUP: usize = if cfg!(target_os = "linux") { 2 } else { 4 };

/// The sums of the products that `factors` gives for each pair of elements.
#[inline]
fn sums<T: Float, const N: usize>(
    left: &[T],
    right: &[T],
    group: usize,
    factors: impl Fn(T, T) -> [(T, T); N],
) -> [T; N] {
    let mut sums = [T::ZERO; N];
    let count = left.len().min(right.len());
    let grouped = if cfg!(target_arch = "aarch64") {
        count - count % group
    } else {
        0
    };
    for (&x, &y) in left[..grouped].iter().zip(&right[..grouped]) {
        for (sum, (a, b)) in sums.iter_mut().zip(factors(x, y)) {
            *sum = sum.add(a.mul(b));
        }
    }
    for (&x, &y) in left[grouped..count].iter().zip(&right[grouped..count]) {
        for (sum, (a, b)) in sums.iter_mut().zip(factors(x, y)) {
            *sum = a.mul_add(b, *sum);
        }
    }
    sums
}

fn inner_product<T: Float>(left: &[T], right: &[T]) -> T {
    let [sum] = sums(left, right, T::GROUP, |x, y| [(x, y)]);
    sum
}

fn cosine_similarity<T: Float>(left: &[T], right: &[T]) -> T {
    let [distance, norm_left, norm_right] = sums(left, right, COSINE_GROUP, |x, y| [(x, y), (x, x), (y, y)]);
    let product = norm_left.mul(norm_right);
    if distance.is_finite() && product.is_finite() && product >= T::MIN_POSITIVE {
        return clamp_similarity(distance.div(product.sqrt()));
    }

    // Normalize each vector independently if the direct product overflows
    // or underflows. Scaling both by the same value can lose the smaller one.
    let max_abs = |values: &[T]| {
        values.iter().fold(T::ZERO, |max, value| {
            let x = value.abs();
            if x > max { x } else { max }
        })
    };
    let a = max_abs(left);
    let b = max_abs(right);
    if a == T::ZERO || b == T::ZERO || !a.is_finite() || !b.is_finite() {
        return T::NAN;
    }
    let [dot, lhs, rhs] = sums(left, right, COSINE_GROUP, |x, y| {
        let (x, y) = (x.div(a), y.div(b));
        [(x, y), (x, x), (y, y)]
    });
    clamp_similarity(dot.div(lhs.mul(rhs).sqrt()))
}

/// Preserve NaN when the similarity is undefined.
fn clamp_similarity<T: Float>(similarity: T) -> T {
    if similarity > T::ONE {
        T::ONE
    } else if similarity < T::ONE.neg() {
        T::ONE.neg()
    } else {
        similarity
    }
}

/// The cross product of two 3-vectors.
pub(crate) fn cross_product<T: Float>(left: &[T], right: &[T]) -> [T; 3] {
    let (lx, ly, lz) = (left[0], left[1], left[2]);
    let (rx, ry, rz) = (right[0], right[1], right[2]);
    [
        ly.mul_add(rz, lz.mul(ry).neg()),
        lz.mul_add(rx, lx.mul(rz).neg()),
        lx.mul_add(ry, ly.mul(rx).neg()),
    ]
}
