//! The number of a condition such as `[>=1,000]` (`ImpSvNumberInputScan`).

/// The value of an unsigned number without an exponent, whose digits are `whole` and `fraction`.
fn value(whole: &[u8], fraction: &[u8]) -> f64 {
    let digits = |digits: &[u8]| {
        digits
            .iter()
            .fold(0.0, |number, digit| number * 10.0 + f64::from(digit - b'0'))
    };
    let fraction_value = digits(fraction);
    if fraction_value == 0.0 {
        digits(whole)
    } else {
        digits(whole) + fraction_value * 10f64.powi(-(fraction.len() as i32))
    }
}

/// Text that is no plain number, for example a percentage or a date, is `None`.
pub(super) fn parse(text: &[u8]) -> Option<f64> {
    if text.is_empty() || text.len() > 308 {
        return None;
    }
    let (mut rest, sign, is_parenthesized) = match text[0] {
        b'+' => (&text[1..], Some(1.0), false),
        b'-' => (&text[1..], Some(-1.0), false),
        b'(' => (&text[1..], Some(-1.0), true),
        _ => (text, None, false),
    };
    let take_digits = |rest: &mut &[u8]| {
        let count = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
        let (digits, others) = rest.split_at(count);
        *rest = others;
        digits.to_vec()
    };

    // The digits between the separators, of which at most one is a point.
    let mut parts: Vec<Vec<u8>> = Vec::new();
    let mut groups = 0;
    let mut has_point = false;
    let starts_with_point = rest.first() == Some(&b'.');
    if starts_with_point {
        rest = &rest[1..];
        has_point = true;
    }
    parts.push(take_digits(&mut rest));
    if parts[0].is_empty() {
        return None;
    }
    while let [separator @ (b',' | b'.'), next, ..] = rest
        && next.is_ascii_digit()
    {
        if *separator == b'.' && has_point {
            return None;
        }
        rest = &rest[1..];
        let digits = take_digits(&mut rest);
        if *separator == b',' {
            if digits.len() != 3 {
                return None;
            }
            groups += 1;
        } else {
            has_point = true;
        }
        parts.push(digits);
    }
    if starts_with_point && parts.len() > 1 {
        return None;
    }

    let mut exponent = None;
    if let [b'E' | b'e', others @ ..] = rest {
        let (sign, others) = match others {
            [b'-', others @ ..] => ("-", others),
            [b'+', others @ ..] => ("", others),
            _ => ("", others),
        };
        rest = others;
        let digits = take_digits(&mut rest);
        if digits.is_empty() {
            return None;
        }
        exponent = Some(format!("{sign}{}", String::from_utf8(digits).ok()?));
    }

    if rest == b"." && !has_point {
        rest = &[];
    }
    let is_negative = match (sign, rest) {
        (_, []) if !is_parenthesized => sign == Some(-1.0),
        (_, [b')']) if is_parenthesized => true,
        (None, [b'-']) => true,
        (None, [b'+']) => false,
        _ => return None,
    };

    let (whole, fraction) = if starts_with_point {
        (Vec::new(), parts[0].clone())
    } else {
        (parts[..=groups].concat(), parts[groups + 1..].concat())
    };
    let number = if let Some(exponent) = exponent {
        let [whole, fraction] = [whole, fraction].map(|digits| String::from_utf8(digits).unwrap_or_default());
        let number = format!("0{whole}.{fraction}0E{exponent}").parse::<f64>().ok()?;
        let is_zero = whole.bytes().chain(fraction.bytes()).all(|digit| digit == b'0');
        // `std::stod` rejects numbers outside the range of normal ones.
        if !is_zero && !number.is_normal() {
            return None;
        }
        number
    } else {
        value(&whole, &fraction)
    };
    Some(if is_negative { -number } else { number })
}
