//! COPY data in text format (`postgres_text_writer.hpp`). Values were cast to VARCHAR.
use super::nulls::replace_nulls;
use roastedduck_common::Result;
use roastedduck_types::{StringT, Vector};
use std::ops::Range;

pub const TEXT_FOOTER: &[u8] = b"\\.\n";
/// How NULL is written: a backspace, which is escaped within values.
const NULL: u8 = 0x08;

/// Appends rows of VARCHAR columns to `output`.
pub fn append_text_rows(
    columns: &[&Vector],
    rows: Range<usize>,
    null_replacement: Option<&[u8]>,
    output: &mut Vec<u8>,
) -> Result<()> {
    let columns: Vec<_> = columns
        .iter()
        .map(|vector| (*vector, vector.unified::<StringT>()))
        .collect();
    for row in rows {
        for (index, (vector, values)) in columns.iter().enumerate() {
            if index > 0 {
                output.push(b'\t');
            }
            match values.get(row) {
                None => output.push(NULL),
                Some(value) => {
                    let text = vector.string_value(&value);
                    if text.contains(&0) {
                        escape(&replace_nulls(text, null_replacement)?, output);
                    } else {
                        escape(text, output);
                    }
                }
            }
        }
        output.push(b'\n');
    }
    Ok(())
}

fn escape(text: &[u8], output: &mut Vec<u8>) {
    for &byte in text {
        let letter = match byte {
            b'\n' => b'n',
            b'\r' => b'r',
            0x08 => b'b',
            0x0C => b'f',
            b'\t' => b't',
            0x0B => b'v',
            b'\\' | b'"' => byte,
            _ => {
                output.push(byte);
                continue;
            }
        };
        output.extend_from_slice(&[b'\\', letter]);
    }
}

/// Appends an element of an array or a field of a composite value, quoted if it would be
/// read differently without quotes.
pub fn quote_nested(text: &[u8], output: &mut Vec<u8>) {
    let is_space = |byte: Option<&u8>| byte.is_some_and(|byte| byte.is_ascii_whitespace() || *byte == 0x0B);
    let quoted = text.is_empty()
        // An unquoted NULL is not a string.
        || text.eq_ignore_ascii_case(b"NULL")
        || is_space(text.first())
        || is_space(text.last())
        || text.iter().any(|byte| b"\"\\{}(),".contains(byte));
    if !quoted {
        output.extend_from_slice(text);
        return;
    }
    output.push(b'"');
    for &byte in text {
        if matches!(byte, b'"' | b'\\') {
            output.push(b'\\');
        }
        output.push(byte);
    }
    output.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_types::{LogicalType, Value};

    #[test]
    fn values_are_escaped_and_nulls_are_marked() {
        let mut vector = Vector::flat(LogicalType::VARCHAR, 3);
        for (row, value) in ["a\tb\"\\", "\u{8}"].into_iter().enumerate() {
            vector.set_value(row, &Value::varchar(value)).unwrap();
        }
        vector.set_null(2);
        let mut output = Vec::new();
        append_text_rows(&[&vector, &vector], 0..3, None, &mut output).unwrap();
        assert_eq!(output, b"a\\tb\\\"\\\\\ta\\tb\\\"\\\\\n\\b\t\\b\n\x08\t\x08\n");
    }

    #[test]
    fn nested_values_are_quoted_when_needed() {
        let quoted = |text: &[u8]| {
            let mut output = Vec::new();
            quote_nested(text, &mut output);
            output
        };
        assert_eq!(quoted(b"plain text"), b"plain text");
        assert_eq!(quoted(b""), b"\"\"");
        assert_eq!(quoted(b"null"), b"\"null\"");
        assert_eq!(quoted(b" a"), b"\" a\"");
        assert_eq!(quoted(b"a,\"b\\"), b"\"a,\\\"b\\\\\"");
    }
}
