//! String literals (DuckDB's `StringLiteralParseResult::ToExpression` and the parts of
//! `Literal`, `src/parser/literal.cpp`, that turn literal text into a value).

use super::prelude::*;
use crate::peg::parse_result::SpecialStringCharacter;

/// `StringLiteralParseResult::ToExpression`: the constant a string literal stands for.
/// `N'..'` is a cast to VARCHAR, `X'..'` a BLOB of its hex digits (`Literal::Hex`),
/// `B'..'` a BIT string (`Literal::Bit`) and `E'..'` decodes its backslash escapes.
pub(crate) fn string_literal_expression(text: &str, string_type: SpecialStringCharacter) -> Result<ParsedExpression> {
    match string_type {
        SpecialStringCharacter::Standard => Ok(ParsedExpression::constant(Value::varchar(text))),
        SpecialStringCharacter::NationalString => Ok(ParsedExpression::cast(
            ParsedExpression::constant(Value::varchar(text)),
            LogicalType::VARCHAR,
        )),
        SpecialStringCharacter::HexadecimalString => {
            if !text.len().is_multiple_of(2) {
                return Err(Error::parser(
                    "Hex string literal must have an even number of hex digits",
                ));
            }
            if let Some(c) = text.chars().find(|c| !c.is_ascii_hexdigit()) {
                return Err(Error::parser(format!(
                    "Hex string literal contains a non-hexadecimal character '{c}'"
                )));
            }
            let digit = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
            let bytes: Vec<u8> = text
                .as_bytes()
                .chunks(2)
                .map(|pair| digit(pair[0]) * 16 + digit(pair[1]))
                .collect();
            Ok(ParsedExpression::constant(Value::blob(&bytes)))
        }
        SpecialStringCharacter::BitString => {
            if let Some(c) = text.chars().find(|c| *c != '0' && *c != '1') {
                return Err(Error::parser(format!(
                    "Bit string literal contains a non-binary character '{c}'"
                )));
            }
            let mut bits = Vec::new();
            roastedduck_types::bit::parse_text(text.as_bytes(), &mut bits)
                .map_err(|error| Error::new_bytes(ErrorKind::Conversion, error.into_bytes()))?;
            Ok(ParsedExpression::constant(Value::bytes(LogicalType::BIT, &bits)))
        }
        SpecialStringCharacter::EscapeString => escape_string_expression(text),
    }
}

/// The `E'..'` case: decodes `\b \f \n \t \r \\ \'`, octal `\ooo` and hex `\xhh` escapes.
fn escape_string_expression(text: &str) -> Result<ParsedExpression> {
    let source = text.as_bytes();
    let mut escaped: Vec<u8> = Vec::with_capacity(source.len());
    let mut i = 0;
    while i < source.len() {
        if source[i] != b'\\' || i + 1 >= source.len() {
            escaped.push(source[i]);
            i += 1;
            continue;
        }
        i += 1;
        match source[i] {
            b'b' => escaped.push(0x08),
            b'f' => escaped.push(0x0c),
            b'0'..=b'7' => {
                let start = i;
                let mut end = start + 1;
                while end < source.len() && end - start < 3 && (b'0'..=b'7').contains(&source[end]) {
                    end += 1;
                }
                let value = source[start..end]
                    .iter()
                    .fold(0u32, |acc, digit| acc * 8 + u32::from(digit - b'0'));
                escaped.push(value as u8);
                i = end - 1;
            }
            b'x' => {
                let start = i + 1;
                let mut end = start;
                while end < source.len() && end - start < 2 && source[end].is_ascii_hexdigit() {
                    end += 1;
                }
                if end > start {
                    let value = source[start..end]
                        .iter()
                        .fold(0u32, |acc, digit| acc * 16 + (*digit as char).to_digit(16).unwrap_or(0));
                    escaped.push(value as u8);
                    i = end - 1;
                } else {
                    escaped.push(b'x');
                }
            }
            b'n' => escaped.push(b'\n'),
            b't' => escaped.push(b'\t'),
            b'r' => escaped.push(b'\r'),
            other => escaped.push(other),
        }
        i += 1;
    }
    if escaped.contains(&0) {
        return Err(Error::parser("Null character not permitted in escape string literal"));
    }
    match std::str::from_utf8(&escaped) {
        Ok(text) => Ok(ParsedExpression::constant(Value::varchar(text))),
        Err(error) => {
            // `Utf8Proc::Analyze`'s reason
            let reason = match roastedduck_common::utf8::analyze(&escaped) {
                roastedduck_common::utf8::UnicodeType::Invalid(
                    roastedduck_common::utf8::UnicodeInvalidReason::InvalidUnicode,
                ) => "invalid unicode codepoint",
                _ => "byte mismatch",
            };
            Err(Error::parser(format!(
                "Invalid UTF-8 in escape string literal at byte offset {}: {reason}",
                error.valid_up_to()
            )))
        }
    }
}
