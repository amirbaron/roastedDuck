//! Text rendering and parsing of stored BIGNUM values (DuckDB's `Bignum::BignumToVarchar`
//! and `Bignum::VarcharToBignum`, which the parser's number literals need); the
//! arithmetic and other conversions live in `roastedduck_function::bignum`.
//!
//! A stored bignum is a 3-byte header followed by the big-endian magnitude; for negative
//! numbers the header and every data byte are bit-inverted.

/// Size of the header.
pub const HEADER_SIZE: usize = 3;

/// Appends the decimal text of a stored bignum (the `CPython` base conversion, Knuth's
/// method 1b, as in DuckDB). `Err` for a value shorter than the header plus one byte.
pub fn write_text(bignum: &[u8], out: &mut Vec<u8>) -> Result<(), &'static str> {
    const DECIMAL_BASE: u64 = 1_000_000_000;
    if bignum.len() < HEADER_SIZE + 1 {
        return Err("Invalid blob size.");
    }
    let negative = bignum[0] & 0x80 == 0;
    let mut bytes: Vec<u8> = bignum[HEADER_SIZE..]
        .iter()
        .map(|&byte| if negative { !byte } else { byte })
        .collect();
    let padding = bytes.len().wrapping_neg() & 3;
    bytes.splice(0..0, std::iter::repeat_n(0, padding));
    let mut digits: Vec<u32> = Vec::new();
    for word in bytes.as_chunks::<4>().0 {
        let mut hi = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        for digit in &mut digits {
            let tmp = (u64::from(*digit) << 32) | u64::from(hi);
            hi = (tmp / DECIMAL_BASE) as u32;
            *digit = (tmp - DECIMAL_BASE * u64::from(hi)) as u32;
        }
        while hi != 0 {
            digits.push(hi % DECIMAL_BASE as u32);
            hi /= DECIMAL_BASE as u32;
        }
    }
    if digits.is_empty() {
        digits.push(0);
    }
    if negative {
        out.push(b'-');
    }
    if let Some((last, rest)) = digits.split_last() {
        out.extend_from_slice(last.to_string().as_bytes());
        for digit in rest.iter().rev() {
            out.extend_from_slice(format!("{digit:09}").as_bytes());
        }
    }
    Ok(())
}

/// `Bignum::SetHeader`.
pub fn header(number_of_bytes: usize, negative: bool) -> [u8; 3] {
    let mut header = (number_of_bytes as u32) | 0x0080_0000;
    if negative {
        header = !header;
    }
    [(header >> 16) as u8, (header >> 8) as u8, header as u8]
}

/// The bignum `0` (`Bignum::InitializeBignumZero`).
pub fn zero() -> Vec<u8> {
    let mut result = header(1, false).to_vec();
    result.push(0);
    result
}

/// A bignum from its magnitude bytes (big-endian, as many as given)
/// (`Bignum::FromByteArray`).
pub fn from_magnitude(magnitude: &[u8], negative: bool) -> Vec<u8> {
    let mut result = Vec::with_capacity(HEADER_SIZE + magnitude.len());
    result.extend_from_slice(&header(magnitude.len(), negative));
    result.extend(magnitude.iter().map(|&byte| if negative { !byte } else { byte }));
    result
}

/// `Bignum::VarcharFormatting` followed by `Bignum::EncodeVarcharBignum`: `None` if the text
/// is not a number. A fraction rounds half away from zero (2.0.1).
pub fn from_text(text: &[u8]) -> Option<Vec<u8>> {
    let (start, end, negative, is_zero, round_up) = varchar_formatting(text)?;
    if round_up {
        let mut digits = text[start..end].to_vec();
        increment_decimal(&mut digits);
        return Some(encode(&digits, negative));
    }
    if is_zero || start == end {
        return Some(zero());
    }
    Some(encode(&text[start..end], negative))
}

/// `IncrementDecimalString`: adds one to a decimal digit string.
fn increment_decimal(digits: &mut Vec<u8>) {
    for digit in digits.iter_mut().rev() {
        if *digit == b'9' {
            *digit = b'0';
        } else {
            *digit += 1;
            return;
        }
    }
    digits.insert(0, b'1');
}

/// `Bignum::VarcharFormatting`: the digit range, the sign, whether the value is zero and
/// whether the fraction rounds it up (its first digit is at least 5).
fn varchar_formatting(text: &[u8]) -> Option<(usize, usize, bool, bool, bool)> {
    let first = *text.first()?;
    let mut start = 0;
    let end = text.len();
    let negative = first == b'-';
    if negative || first == b'+' {
        start += 1;
    }
    let mut at_least_one_zero = false;
    while start < end && text[start] == b'0' {
        start += 1;
        at_least_one_zero = true;
    }
    if start == end {
        return at_least_one_zero.then_some((start, end, negative, true, false));
    }
    let mut position = start;
    while position < end && text[position].is_ascii_digit() {
        position += 1;
    }
    if position < end {
        let possible_end = position;
        if text[position] != b'.' {
            return None;
        }
        position += 1;
        let mut digit_after_point = false;
        let decimal_start = position;
        while position < end {
            if !text[position].is_ascii_digit() {
                return None;
            }
            digit_after_point = true;
            position += 1;
        }
        // `ShouldRoundDecimalDigits`: the fraction is at least 0.5.
        let round_up = decimal_start < end && text[decimal_start] >= b'5';
        if possible_end == start {
            if !at_least_one_zero && !digit_after_point {
                return None;
            }
            return Some((start, start, negative, !round_up, round_up));
        }
        return Some((start, possible_end, negative, false, round_up));
    }
    Some((start, end, negative, false, false))
}

/// `Bignum::EncodeBignum` of a digit string without leading zeros.
fn encode(digits_text: &[u8], negative: bool) -> Vec<u8> {
    const MAX_DIGITS: usize = 16;
    const CHUNK: u64 = 10_000_000_000_000_000;
    // Chunks of 16 decimal digits, least significant first.
    let mut digits: Vec<u64> = digits_text
        .rchunks(MAX_DIGITS)
        .map(|chunk| {
            chunk
                .iter()
                .fold(0u64, |value, &c| value * 10 + u64::from(c - b'0'))
        })
        .collect();
    let mut bytes = Vec::new();
    while !digits.is_empty() {
        let mut remainder: u64 = 0;
        let size = digits.len();
        for index in (0..size).rev() {
            digits[index] += remainder * CHUNK;
            remainder = digits[index] % 256;
            digits[index] /= 256;
            if digits[index] == 0 && index == digits.len() - 1 {
                digits.pop();
            }
        }
        bytes.push(remainder as u8);
    }
    bytes.reverse();
    from_magnitude(&bytes, negative)
}
