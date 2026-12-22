//! DECIMAL as NUMERIC: base-10000 digits on both sides of the decimal point.

/// Appends the length and the value of a decimal with `scale` digits after its point. All
/// of those digits are written, also trailing zeros.
pub(super) fn write(value: i128, scale: u8, output: &mut Vec<u8>) {
    let magnitude = value.unsigned_abs();
    // Values of up to 18 digits take the quick path of 64-bit division.
    let mut digits = [0u16; 21];
    let (integral, count) = match u64::try_from(magnitude) {
        Ok(magnitude) if scale < 16 => split_u64(magnitude, scale, &mut digits),
        _ => split_u128(magnitude, scale, &mut digits),
    };
    let sign: u16 = if value < 0 { 0x4000 } else { 0 };
    output.extend_from_slice(&((8 + count * 2) as i32).to_be_bytes());
    output.extend_from_slice(&(count as u16).to_be_bytes());
    output.extend_from_slice(&(integral as i16 - 1).to_be_bytes());
    output.extend_from_slice(&sign.to_be_bytes());
    output.extend_from_slice(&u16::from(scale).to_be_bytes());
    // The digits were found from the last to the first.
    for digit in digits[..count].iter().rev() {
        output.extend_from_slice(&digit.to_be_bytes());
    }
}

/// How many digits the fraction has, and the factor that fills its last one up.
fn fraction(scale: u8) -> (usize, u32) {
    let count = usize::from(scale).div_ceil(4);
    (count, 10u32.pow((count * 4 - usize::from(scale)) as u32))
}

/// Stores the digits in reverse and returns the number of integral and of all digits.
fn split_u64(value: u64, scale: u8, digits: &mut [u16; 21]) -> (usize, usize) {
    let (fractional, factor) = fraction(scale);
    let power = 10u64.pow(u32::from(scale));
    let mut rest = (value % power) * u64::from(factor);
    for digit in &mut digits[..fractional] {
        *digit = (rest % 10_000) as u16;
        rest /= 10_000;
    }
    let mut rest = value / power;
    let mut count = fractional;
    while rest > 0 {
        digits[count] = (rest % 10_000) as u16;
        rest /= 10_000;
        count += 1;
    }
    (count - fractional, count)
}

fn split_u128(value: u128, scale: u8, digits: &mut [u16; 21]) -> (usize, usize) {
    let (fractional, factor) = fraction(scale);
    let power = 10u128.pow(u32::from(scale));
    let mut rest = value % power;
    // Filling up the last digit first would overflow at a scale of 38.
    let divisor = u128::from(10_000 / factor);
    for (index, digit) in digits[..fractional].iter_mut().enumerate() {
        if index == 0 {
            *digit = (rest % divisor) as u16 * factor as u16;
            rest /= divisor;
        } else {
            *digit = (rest % 10_000) as u16;
            rest /= 10_000;
        }
    }
    let mut rest = value / power;
    let mut count = fractional;
    while rest > 0 {
        digits[count] = (rest % 10_000) as u16;
        rest /= 10_000;
        count += 1;
    }
    (count - fractional, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(value: i128, scale: u8) -> (i32, i16, u16, Vec<u16>) {
        let mut bytes = Vec::new();
        write(value, scale, &mut bytes);
        let word = |index: usize| u16::from_be_bytes([bytes[index], bytes[index + 1]]);
        let length = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        assert_eq!(length as usize, bytes.len() - 4);
        assert_eq!(word(10), u16::from(scale));
        let digits = (12..bytes.len()).step_by(2).map(word).collect();
        (i32::from(word(4)), word(6).cast_signed(), word(8), digits)
    }

    #[test]
    fn digits_are_grouped_around_the_point() {
        assert_eq!(parts(1_234_567, 2), (3, 1, 0, vec![1, 2345, 6700]));
        assert_eq!(parts(-5, 1), (1, -1, 0x4000, vec![5000]));
        assert_eq!(parts(0, 0), (0, -1, 0, vec![]));
        assert_eq!(parts(100, 2), (2, 0, 0, vec![1, 0]));
        let widest = 10i128.pow(38) - 1;
        assert_eq!(parts(widest, 0).3, [&[99][..], &[9999; 9]].concat());
        assert_eq!(parts(widest, 38).3, [&[9999; 9][..], &[9900]].concat());
        assert_eq!(parts(widest, 38).1, -1);
        assert_eq!(parts(widest, 1).3, [&[9][..], &[9999; 9], &[9000]].concat());
    }
}
