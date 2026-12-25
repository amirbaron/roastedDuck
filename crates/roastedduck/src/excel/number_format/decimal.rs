//! Decimal text of numbers. The digits are produced one by one from a scaled number, so they are
//! not always the closest ones; workbooks show the same digits in DuckDB and `LibreOffice`.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Notation {
    /// `123.46`
    Fixed,
    /// `1.23E+002`
    Scientific,
}

/// More digits than these are zeros.
const MAX_DIGITS: usize = 15;

/// Half a unit of the last digit, by the number of digits.
const HALF_UNITS: [f64; 16] = [
    5.0e+0, 0.5e+0, 0.5e-1, 0.5e-2, 0.5e-3, 0.5e-4, 0.5e-5, 0.5e-6, 0.5e-7, 0.5e-8, 0.5e-9, 0.5e-10, 0.5e-11,
    0.5e-12, 0.5e-13, 0.5e-14,
];

const CORRECTIONS: [f64; 16] = [
    0.0, 9e-1, 9e-2, 9e-3, 9e-4, 9e-5, 9e-6, 9e-7, 9e-8, 9e-9, 9e-10, 9e-11, 9e-12, 9e-13, 9e-14, 9e-15,
];

const POWERS: [f64; 17] = [
    1.0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
];
const NEGATIVE_POWERS: [f64; 17] = [
    1.0, 1e-1, 1e-2, 1e-3, 1e-4, 1e-5, 1e-6, 1e-7, 1e-8, 1e-9, 1e-10, 1e-11, 1e-12, 1e-13, 1e-14, 1e-15,
    1e-16,
];

fn power_of_ten(exponent: i32) -> f64 {
    let powers = if exponent < 0 { NEGATIVE_POWERS } else { POWERS };
    powers
        .get(exponent.unsigned_abs() as usize)
        .copied()
        .unwrap_or_else(|| 10f64.powf(f64::from(exponent)))
}

fn magnitude(number: f64) -> i32 {
    if number > 0.0 {
        number.log10().floor() as i32
    } else {
        0
    }
}

/// The text of a number that is not negative, with a point as the decimal separator
/// (`doubleToString`).
pub(super) fn decimal_text(number: f64, notation: Notation, decimals: i32, trim_zeros: bool) -> Vec<u8> {
    if number.is_nan() {
        return b"NaN".to_vec();
    }
    if number.is_infinite() {
        return b"INF".to_vec();
    }
    let is_fixed = notation == Notation::Fixed;
    let mut exponent = magnitude(number);
    let mut rest = if number > 0.0 {
        number / power_of_ten(exponent)
    } else {
        number
    };

    let mut digits = decimals + 1 + if is_fixed { exponent } else { 0 };
    if let Ok(index) = usize::try_from(digits) {
        rest += HALF_UNITS[index.min(MAX_DIGITS)];
        if rest >= 10.0 {
            rest = 1.0;
            exponent += 1;
            digits += i32::from(is_fixed);
        }
    }

    let mut text = Vec::new();
    let mut has_point = false;
    // How many digits are left of the point.
    let mut whole = if !is_fixed {
        1
    } else if exponent < 0 {
        text.push(b'0');
        if decimals > 0 {
            text.push(b'.');
            has_point = true;
        }
        let zeros = if digits <= 0 { decimals } else { -exponent - 1 };
        text.extend(std::iter::repeat_n(b'0', zeros.max(0) as usize));
        0
    } else {
        exponent + 1
    };

    let mut position = 0;
    while digits > 0 {
        if position < MAX_DIGITS {
            let digit = if digits == 1 && position > 0 && position < 14 {
                (rest + CORRECTIONS[MAX_DIGITS - position]).floor() as i32
            } else {
                (rest + 1e-15) as i32
            };
            if digit >= 10 {
                has_point |= carry(&mut text, is_fixed, &mut exponent);
                rest = 0.0;
            } else {
                text.push(b'0' + digit as u8);
                rest = (rest - f64::from(digit)) * 10.0;
            }
        } else {
            text.push(b'0');
        }
        position += 1;
        digits -= 1;
        if digits > 0 && whole > 0 {
            whole -= 1;
            if whole == 0 {
                text.push(b'.');
                has_point = true;
            }
        }
    }

    if !has_point && is_fixed {
        text.extend(std::iter::repeat_n(b'0', (whole - 1).max(0) as usize));
    }
    if trim_zeros && has_point {
        while text.last() == Some(&b'0') {
            text.pop();
        }
        if text.last() == Some(&b'.') {
            text.pop();
        }
    }
    if !is_fixed {
        if text.is_empty() {
            text.push(b'1');
        }
        let sign = if exponent < 0 { '-' } else { '+' };
        text.extend_from_slice(format!("E{sign}{:03}", exponent.unsigned_abs()).as_bytes());
    }
    text
}

/// Adds one to the digits written so far, for a digit that came out as ten, and appends a zero.
/// Returns whether a decimal point was written.
fn carry(text: &mut Vec<u8>, is_fixed: bool, exponent: &mut i32) -> bool {
    if text.is_empty() {
        if is_fixed {
            text.extend_from_slice(b"10");
            return false;
        }
        text.extend_from_slice(b"1.0");
        *exponent += 1;
        return true;
    }
    for position in (0..text.len()).rev() {
        match text[position] {
            b'.' => {}
            b'9' if position == 0 && is_fixed => {
                text[0] = b'0';
                text.insert(0, b'1');
            }
            b'9' if position == 0 => {
                text[0] = b'1';
                *exponent += 1;
            }
            b'9' => text[position] = b'0',
            _ => {
                text[position] += 1;
                break;
            }
        }
    }
    text.push(b'0');
    false
}

/// Rounds a number that is not negative (`rtl_math_round`).
pub(super) fn round(number: f64, decimals: usize) -> f64 {
    if number == 0.0 {
        return number;
    }
    if decimals > 20 || (decimals > 0 && number > f64::MAX / 1e20) {
        return number;
    }
    let factor = power_of_ten(decimals as i32);
    let scaled = number * factor;
    let index = match 15 - magnitude(scaled) {
        index @ 2..=15 => index as usize,
        index if index > 15 => 15,
        _ => 0,
    };
    (scaled + 0.5 + CORRECTIONS[index]).floor() / factor
}
