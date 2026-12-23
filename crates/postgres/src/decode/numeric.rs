//! NUMERIC: groups of four decimal digits with the position of the first one.
use super::out_of_buffer;
use roastedduck_common::{Error, Result};

const NEGATIVE: u16 = 0x4000;
const NAN: u16 = 0xC000;
const INFINITY: u16 = 0xD000;
const NEGATIVE_INFINITY: u16 = 0xF000;

pub(super) struct Digits<'a> {
    /// Big-endian base-10000 digits.
    groups: &'a [[u8; 2]],
    /// The power of 10000 of the first group.
    weight: i32,
    sign: u16,
}

impl<'a> Digits<'a> {
    pub(super) fn parse(bytes: &'a [u8]) -> Result<Self> {
        let (header, digits) = bytes
            .split_at_checked(8)
            .ok_or_else(|| out_of_buffer("ReadInteger"))?;
        let part = |index: usize| u16::from_be_bytes([header[index], header[index + 1]]);
        let sign = part(4);
        if !matches!(sign, 0 | NEGATIVE | NAN | INFINITY | NEGATIVE_INFINITY) {
            return Err(Error::not_implemented("Postgres numeric NA/Inf"));
        }
        let groups = digits
            .as_chunks::<2>()
            .0
            .get(..part(0) as usize)
            .ok_or_else(|| out_of_buffer("ReadInteger"))?;
        Ok(Self {
            groups,
            weight: i32::from(part(2).cast_signed()),
            sign,
        })
    }

    fn groups(&self) -> impl Iterator<Item = u16> + '_ {
        self.groups.iter().map(|group| u16::from_be_bytes(*group))
    }

    fn special(&self) -> Option<&'static str> {
        match self.sign {
            NAN => Some("NaN"),
            INFINITY => Some("Infinity"),
            NEGATIVE_INFINITY => Some("-Infinity"),
            _ => None,
        }
    }

    /// The value as an integer with `scale` digits after the decimal point.
    pub(super) fn to_decimal(&self, width: u8, scale: u8, special_as_null: bool) -> Result<Option<i128>> {
        if let Some(name) = self.special() {
            return if special_as_null {
                Ok(None)
            } else {
                Err(Error::invalid_input(format!("Unsupported NUMERIC value: {name}")))
            };
        }
        // The power of ten of the last group's last digit, counted from the scale. The digits
        // after the scale are zeros.
        let exponent = (self.weight + 1 - self.groups.len() as i32) * 4 + i32::from(scale);
        let overflow = || Error::invalid_input("PostgreSQL numeric exceeds declared precision");
        let mut value: i128 = 0;
        let last = self.groups.len().saturating_sub(1);
        for (index, group) in self.groups().enumerate() {
            let (factor, digits) = if index == last && exponent < 0 {
                let cut = power_of_ten(exponent.unsigned_abs().min(4));
                (10_000 / cut, i128::from(group) / cut)
            } else {
                (10_000, i128::from(group))
            };
            value = value
                .checked_mul(factor)
                .and_then(|value| value.checked_add(digits))
                .ok_or_else(overflow)?;
        }
        if exponent > 0 && value != 0 {
            value = 10i128
                .checked_pow(exponent as u32)
                .and_then(|power| value.checked_mul(power))
                .ok_or_else(overflow)?;
        }
        if value >= power_of_ten(u32::from(width)) {
            return Err(overflow());
        }
        Ok(Some(if self.sign == NEGATIVE { -value } else { value }))
    }

    /// The nearest DOUBLE.
    pub(super) fn to_double(&self) -> Result<f64> {
        match self.sign {
            NAN => return Ok(f64::NAN),
            INFINITY => return Ok(f64::INFINITY),
            NEGATIVE_INFINITY => return Ok(f64::NEG_INFINITY),
            _ => {}
        }
        let mut exponent = (self.weight + 1 - self.groups.len() as i32) * 4;
        let mut significand = 0u64;
        // Up to 15 digits and a small power of ten are exact, and so is their quotient or
        // product but for one rounding.
        let small = self.groups.len() <= 4 && self.groups().all(|group| group < 10_000);
        if small {
            for group in self.groups() {
                significand = significand * 10_000 + u64::from(group);
            }
            while exponent < 0 && significand != 0 && significand.is_multiple_of(10) {
                significand /= 10;
                exponent += 1;
            }
            if significand < 1 << 53 && exponent.abs() <= 22 {
                let power = POWERS[exponent.unsigned_abs() as usize];
                let value = significand as f64;
                let value = if exponent < 0 {
                    value / power
                } else {
                    value * power
                };
                return Ok(self.signed(value));
            }
        }
        // All digits take part in one rounding.
        let mut text = String::with_capacity(self.groups.len() * 4 + 8);
        for group in self.groups() {
            if group >= 10_000 {
                return Err(Error::invalid_input(format!(
                    "Invalid Postgres numeric digit: {group}"
                )));
            }
            for divisor in [1000, 100, 10, 1] {
                text.push(char::from(b'0' + (group / divisor % 10) as u8));
            }
        }
        if text.is_empty() {
            return Ok(0.0);
        }
        let exponent = (self.weight + 1 - self.groups.len() as i32) * 4;
        text.push('e');
        text.push_str(&exponent.to_string());
        text.parse()
            .map(|value| self.signed(value))
            .map_err(|_| Error::invalid_input("Could not convert Postgres numeric to DOUBLE"))
    }

    fn signed(&self, value: f64) -> f64 {
        if self.sign == NEGATIVE { -value } else { value }
    }
}

const POWERS: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18,
    1e19, 1e20, 1e21, 1e22,
];

fn power_of_ten(exponent: u32) -> i128 {
    10i128.pow(exponent)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numeric(sign: u16, weight: i16, scale: u16, groups: &[u16]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for part in [groups.len() as u16, weight as u16, sign, scale] {
            bytes.extend_from_slice(&part.to_be_bytes());
        }
        for group in groups {
            bytes.extend_from_slice(&group.to_be_bytes());
        }
        bytes
    }

    #[test]
    fn decimals_are_scaled() {
        let decimal = |bytes: &[u8], width, scale| {
            Digits::parse(bytes)
                .unwrap()
                .to_decimal(width, scale, true)
                .unwrap()
        };
        // 12345.67
        let bytes = numeric(0, 1, 2, &[1, 2345, 6700]);
        assert_eq!(decimal(&bytes, 10, 2), Some(1_234_567));
        assert_eq!(decimal(&bytes, 10, 4), Some(123_456_700));
        // 10000000, whose zero groups are left out
        assert_eq!(
            decimal(&numeric(NEGATIVE, 1, 0, &[1000]), 18, 0),
            Some(-10_000_000)
        );
        // 0.00001
        assert_eq!(decimal(&numeric(0, -2, 5, &[1000]), 18, 5), Some(1));
        assert_eq!(decimal(&numeric(0, 0, 0, &[]), 4, 2), Some(0));
        assert_eq!(decimal(&numeric(NAN, 0, 0, &[]), 4, 2), None);
        let widest = numeric(
            0,
            9,
            0,
            &[99, 9999, 9999, 9999, 9999, 9999, 9999, 9999, 9999, 9999],
        );
        assert_eq!(decimal(&widest, 38, 0), Some(10i128.pow(38) - 1));
        let smallest = numeric(0, -10, 38, &[100]);
        assert_eq!(decimal(&smallest, 38, 38), Some(1));
        assert!(Digits::parse(&bytes).unwrap().to_decimal(6, 2, true).is_err());
        let error = Digits::parse(&numeric(INFINITY, 0, 0, &[]))
            .unwrap()
            .to_decimal(4, 2, false);
        assert!(
            error
                .unwrap_err()
                .to_string()
                .contains("Unsupported NUMERIC value: Infinity")
        );
    }

    #[test]
    fn doubles_are_rounded_once() {
        let double = |bytes: &[u8]| Digits::parse(bytes).unwrap().to_double().unwrap();
        assert_eq!(double(&numeric(0, 0, 1, &[1, 1000])), 1.1);
        assert_eq!(double(&numeric(NEGATIVE, 8, 0, &[1])), -1e32);
        assert_eq!(double(&numeric(0, -1, 4, &[1])), 0.0001);
        // 123456789012345678.9
        let long = numeric(0, 4, 1, &[12, 3456, 7890, 1234, 5678, 9000]);
        assert_eq!(double(&long), 123_456_789_012_345_678.9);
        assert_eq!(double(&numeric(0, 0, 0, &[])), 0.0);
        assert!(double(&numeric(NAN, 0, 0, &[])).is_nan());
        assert!(
            Digits::parse(&numeric(0, 0, 0, &[10_000]))
                .unwrap()
                .to_double()
                .is_err()
        );
        assert!(Digits::parse(&[0; 7]).is_err());
    }
}
