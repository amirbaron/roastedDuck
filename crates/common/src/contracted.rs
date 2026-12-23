//! Multiply-adds with the rounding of the reference build.
//!
//! C++ compilers may contract `a * b + c` into one fused instruction, which rounds once
//! instead of twice and so can change the last digit of a result. DuckDB's builds do this where
//! the baseline of the target has the instruction: on ARM64, not on x86-64. Where a result of
//! DuckDB depends on it, the port writes the operation with [`ContractedMulAdd`]. Rust never
//! contracts on its own, and `f64::mul_add` always fuses, on x86-64 by a slow library call.

/// Floating point numbers with a multiply-add that is fused where DuckDB's compilers fuse it.
pub trait ContractedMulAdd: Sized {
    /// `self * factor + addend`, rounded once on ARM64 and twice elsewhere.
    #[must_use]
    fn contracted_mul_add(self, factor: Self, addend: Self) -> Self;
}

macro_rules! contracted_mul_add {
    ($($float:ty),*) => {$(
        impl ContractedMulAdd for $float {
            #[inline(always)]
            #[allow(clippy::disallowed_methods, reason = "the one place that fuses")]
            fn contracted_mul_add(self, factor: Self, addend: Self) -> Self {
                if cfg!(target_arch = "aarch64") {
                    self.mul_add(factor, addend)
                } else {
                    self * factor + addend
                }
            }
        }
    )*};
}
contracted_mul_add!(f32, f64);

#[cfg(test)]
mod tests {
    use super::ContractedMulAdd;

    #[test]
    fn rounds_once_on_arm_only() {
        // (1 + e)^2 - (1 + 2e) is e^2, which a rounded product loses.
        let value = 1.0 + f64::EPSILON;
        let rest = value.contracted_mul_add(value, -(1.0 + 2.0 * f64::EPSILON));
        let expected = if cfg!(target_arch = "aarch64") {
            f64::EPSILON * f64::EPSILON
        } else {
            0.0
        };
        assert_eq!(rest.to_bits(), expected.to_bits());
    }
}
