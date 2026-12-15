//! Numbers as DuckDB's JSON writer (yyjson) prints them.

use std::fmt::Write as _;

/// Formats a double like yyjson: the shortest round-trip digits, a mandatory decimal
/// point for integral values (`1.0`), plain notation for decimal exponents in `-7..21`
/// and `1.5e300` / `1e-7` style exponents (no `+`) otherwise.
pub fn write_f64(out: &mut String, value: f64) {
    if value.is_nan() {
        out.push_str("NaN");
        return;
    }
    if value.is_infinite() {
        out.push_str(if value < 0.0 { "-Infinity" } else { "Infinity" });
        return;
    }
    if value.is_sign_negative() {
        out.push('-');
    }
    if value == 0.0 {
        out.push_str("0.0");
        return;
    }
    // Rust's `{:e}` yields the shortest round-trip digits as `d.ddde<exp>`.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let digits: String = mantissa.chars().filter(char::is_ascii_digit).collect();
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let dot_pos = exponent + 1;
    let num_digits = digits.len() as i32;

    if -6 < dot_pos && dot_pos <= 21 {
        if dot_pos <= 0 {
            out.push_str("0.");
            out.extend(std::iter::repeat_n('0', (-dot_pos) as usize));
            out.push_str(&digits);
        } else if num_digits <= dot_pos {
            out.push_str(&digits);
            out.extend(std::iter::repeat_n('0', (dot_pos - num_digits) as usize));
            out.push_str(".0");
        } else {
            let (int_part, frac_part) = digits.split_at(dot_pos as usize);
            out.push_str(int_part);
            out.push('.');
            out.push_str(frac_part);
        }
    } else {
        out.push_str(&digits[..1]);
        if num_digits > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let _ = write!(out, "e{exponent}");
    }
}
