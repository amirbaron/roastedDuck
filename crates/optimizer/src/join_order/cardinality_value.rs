//! Estimated row counts beyond the range of a double (DuckDB's `CardinalityValue`). A large
//! equality join can overflow both the product of its inputs and that of its domains, even
//! though the quotient is an ordinary row count. Both are kept, scaled, up to the final
//! division, so that equal estimates of different plans stay equal.

use std::cmp::Ordering;
use std::ops::{Div, Mul, MulAssign};

/// `significand * 2^exponent`, the significand zero or in `[0.5, 1)` as `frexp` returns it.
#[derive(Clone, Copy, Debug)]
struct Product {
    significand: f64,
    exponent: i64,
}

impl Product {
    const MANTISSA: u64 = (1 << 52) - 1;

    /// Values are row counts, domain sizes and selectivities, and products of significands.
    fn new(value: f64) -> Self {
        if value == 0.0 {
            return Self {
                significand: 0.0,
                exponent: 0,
            };
        }
        debug_assert!(value.is_normal() && value > 0.0);
        let bits = value.to_bits();
        Self {
            significand: f64::from_bits((bits & Self::MANTISSA) | 0.5f64.to_bits()),
            exponent: (bits >> 52) as i64 - 1022,
        }
    }

    fn scale(self, factor: f64) -> Self {
        let mut result = Self::new(self.significand * factor);
        if result.significand != 0.0 {
            result.exponent += self.exponent;
        }
        result
    }

    fn compare(self, other: Self) -> Ordering {
        if self.significand == 0.0 || other.significand == 0.0 || self.exponent == other.exponent {
            return self.significand.total_cmp(&other.significand);
        }
        self.exponent.cmp(&other.exponent)
    }
}

impl Mul for Product {
    type Output = Self;

    fn mul(self, other: Self) -> Self {
        let mut result = self.scale(other.significand);
        if result.significand != 0.0 {
            result.exponent += other.exponent;
        }
        result
    }
}

/// An estimated number of rows or a selectivity, both possibly fractional.
#[derive(Clone, Copy, Debug)]
pub struct CardinalityValue {
    numerator: Product,
    /// A significand; its exponent is part of the numerator's.
    denominator: f64,
}

impl CardinalityValue {
    pub fn new(value: f64) -> Self {
        Self::fraction(Product::new(value), Product::new(1.0))
    }

    pub fn one() -> Self {
        Self::new(1.0)
    }

    fn fraction(mut numerator: Product, denominator: Product) -> Self {
        numerator.exponent -= denominator.exponent;
        Self {
            numerator,
            denominator: denominator.significand,
        }
    }

    pub fn is_zero(self) -> bool {
        self.numerator.significand == 0.0
    }

    /// The value as a double: infinity beyond its range, so that costs do not tie.
    pub fn as_f64(self) -> f64 {
        if self.is_zero() {
            return 0.0;
        }
        let quotient = Product::new(self.numerator.significand / self.denominator);
        let exponent = quotient.exponent + self.numerator.exponent;
        let power = |exponent: i64| f64::from_bits(((exponent + 1023) as u64) << 52);
        match exponent {
            1025.. => f64::INFINITY,
            // 2^1024 itself is out of range.
            -1021.. => quotient.significand * 2.0 * power(exponent - 1),
            -1074.. => quotient.significand * power(exponent + 64) * power(-64),
            _ => 0.0,
        }
    }

    /// The value as a row count. A positive estimate does not become an empty input.
    pub fn rows(self) -> u64 {
        let value = self.as_f64();
        if value < 1.0 {
            return u64::from(!self.is_zero());
        }
        value as u64
    }

    pub fn min(self, other: Self) -> Self {
        if self < other { self } else { other }
    }

    pub fn max(self, other: Self) -> Self {
        if self > other { self } else { other }
    }
}

impl From<f64> for CardinalityValue {
    fn from(value: f64) -> Self {
        Self::new(value)
    }
}

impl Mul for CardinalityValue {
    type Output = Self;

    fn mul(self, other: Self) -> Self {
        Self::fraction(
            self.numerator * other.numerator,
            Product::new(self.denominator * other.denominator),
        )
    }
}

impl MulAssign for CardinalityValue {
    fn mul_assign(&mut self, other: Self) {
        *self = *self * other;
    }
}

impl Div for CardinalityValue {
    type Output = Self;

    fn div(self, other: Self) -> Self {
        debug_assert!(!other.is_zero());
        Self::fraction(
            self.numerator.scale(other.denominator),
            other.numerator.scale(self.denominator),
        )
    }
}

impl PartialEq for CardinalityValue {
    fn eq(&self, other: &Self) -> bool {
        self.partial_cmp(other) == Some(Ordering::Equal)
    }
}

impl PartialOrd for CardinalityValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        let left = self.numerator.scale(other.denominator);
        let right = other.numerator.scale(self.denominator);
        Some(left.compare(right))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divides_before_rounding_or_saturating() {
        let factor = CardinalityValue::new((1u64 << 60) as f64);
        let domain = (0..19).fold(CardinalityValue::one(), |product, _| product * factor);
        assert_eq!(domain.as_f64(), f64::INFINITY);
        assert_eq!(domain.rows(), u64::MAX);
        assert_eq!((domain * factor / domain).rows(), 1 << 60);
        let tiny = CardinalityValue::one() / domain;
        assert_eq!((tiny.as_f64(), tiny.rows()), (0.0, 1));
        assert_eq!((tiny * domain).as_f64(), 1.0);
        assert_eq!((CardinalityValue::new(0.0) * domain).rows(), 0);
        assert!(tiny < CardinalityValue::one() && CardinalityValue::new(0.0) < tiny);
    }

    #[test]
    fn converts_as_a_double_does() {
        for value in [0.0, 0.2, 1.0, 3.5, 1e300, f64::MAX, f64::MIN_POSITIVE] {
            assert_eq!(CardinalityValue::new(value).as_f64(), value);
        }
        let small = CardinalityValue::new(f64::MIN_POSITIVE);
        let half = small / CardinalityValue::new(4.0);
        assert_eq!(half.as_f64(), f64::MIN_POSITIVE / 4.0);
        let third = CardinalityValue::one() / CardinalityValue::new(3.0);
        assert_eq!((third * CardinalityValue::new(3.0)).as_f64(), 1.0);
        assert_eq!(CardinalityValue::new(10.0), CardinalityValue::new(30.0) * third);
    }
}
