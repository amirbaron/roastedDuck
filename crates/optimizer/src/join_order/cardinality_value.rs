//! Scaled products for DuckDB's CardinalityValue. A large equality join
//! can overflow both the numerator and the denominator, even though the
//! quotient is a perfectly ordinary row count.
use std::ops::{Div, Mul};

#[derive(Debug, Clone, Copy)]
pub(super) struct Product {
    // Zero, or in [1, 2). Inputs are row counts or positive domain factors.
    significand: f64,
    exponent: i64,
}

impl Product {
    pub const ONE: Self = Self {
        significand: 1.0,
        exponent: 0,
    };

    pub fn new(value: f64) -> Self {
        if value == 0.0 {
            return Self {
                significand: 0.0,
                exponent: 0,
            };
        }
        debug_assert!(value.is_normal() && value > 0.0);
        let bits = value.to_bits();
        Self {
            significand: f64::from_bits((bits & ((1 << 52) - 1)) | 1.0f64.to_bits()),
            exponent: (bits >> 52) as i64 - 1023,
        }
    }

    pub fn is_zero(self) -> bool {
        self.significand == 0.0
    }

    pub fn value(self) -> f64 {
        match self.exponent {
            _ if self.is_zero() => 0.0,
            ..=-1076 => 0.0,
            -1075..=-1023 => {
                (self.significand * f64::MIN_POSITIVE) * 2.0_f64.powi((self.exponent + 1022) as i32)
            }
            -1022..=1023 => self.significand * f64::from_bits(((self.exponent + 1023) as u64) << 52),
            _ => f64::INFINITY,
        }
    }

    pub fn rows(self) -> u64 {
        if self.is_zero() {
            0
        } else {
            (self.value() as u64).max(1)
        }
    }
}

impl Mul for Product {
    type Output = Self;

    fn mul(self, other: Self) -> Self {
        let mut result = Self::new(self.significand * other.significand);
        result.exponent += self.exponent + other.exponent;
        result
    }
}

impl Mul<f64> for Product {
    type Output = Self;

    fn mul(self, factor: f64) -> Self {
        self * Self::new(factor)
    }
}

impl Div for Product {
    type Output = Self;

    fn div(self, other: Self) -> Self {
        debug_assert!(!other.is_zero());
        let mut result = Self::new(self.significand / other.significand);
        result.exponent += self.exponent - other.exponent;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divide_before_rounding_or_saturating() {
        let factor = Product::new((1u64 << 60) as f64);
        let domain = (0..19).fold(Product::ONE, |d, _| d * factor);
        assert_eq!(domain.value(), f64::INFINITY);
        assert_eq!(domain.rows(), u64::MAX);
        assert_eq!((domain * factor / domain).rows(), 1u64 << 60);
        let tiny = Product::ONE / domain;
        assert_eq!(tiny.value(), 0.0);
        assert_eq!(tiny.rows(), 1);
        assert_eq!((tiny * domain).value(), 1.0);
        assert_eq!((Product::new(0.0) * domain).rows(), 0);
    }
}
