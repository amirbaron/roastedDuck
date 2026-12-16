//! `substring`/`substr` and `substring_grapheme` (DuckDB's `substring.cpp`).

use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_function::{BindInput, FunctionData, FunctionErrors, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, StringT, Vector, VectorKind};
use unicode_segmentation::UnicodeSegmentation;

use crate::scalar::executor::{Str, StrOut, binary, ternary};

const SUPPORTED_UPPER_BOUND: i64 = u32::MAX as i64;
const SUPPORTED_LOWER_BOUND: i64 = -SUPPORTED_UPPER_BOUND - 1;

/// Whether `byte` starts a UTF-8 character (DuckDB's `IsCharacter`).
#[inline]
pub(crate) fn is_character(byte: u8) -> bool {
    byte & 0xc0 != 0x80
}

/// DuckDB's `AssertInSupportedRange`.
fn check_range(input_size: usize, offset: i64, length: i64) -> Result<()> {
    if input_size as u64 > SUPPORTED_UPPER_BOUND as u64 {
        return Err(Error::out_of_range(format!(
            "Substring input size is too large (> {SUPPORTED_UPPER_BOUND})"
        )));
    }
    if offset < SUPPORTED_LOWER_BOUND {
        return Err(Error::out_of_range(format!(
            "Substring offset outside of supported range (< {SUPPORTED_LOWER_BOUND})"
        )));
    }
    if offset > SUPPORTED_UPPER_BOUND {
        return Err(Error::out_of_range(format!(
            "Substring offset outside of supported range (> {SUPPORTED_UPPER_BOUND})"
        )));
    }
    if length < SUPPORTED_LOWER_BOUND {
        return Err(Error::out_of_range(format!(
            "Substring length outside of supported range (< {SUPPORTED_LOWER_BOUND})"
        )));
    }
    if length > SUPPORTED_UPPER_BOUND {
        return Err(Error::out_of_range(format!(
            "Substring length outside of supported range (> {SUPPORTED_UPPER_BOUND})"
        )));
    }
    Ok(())
}

/// The byte (or character) range of a substring (DuckDB's `SubstringStartEnd`), or `None`
/// for an empty result.
fn start_end(offset: i64, mut length: i64) -> Option<(i64, i64)> {
    // DuckDB 2.0.1's `SubstringStartEnd`: the window before clamping to the input.
    if length == 0 {
        return None;
    }
    let mut start = match offset.cmp(&0) {
        std::cmp::Ordering::Greater => offset - 1,
        std::cmp::Ordering::Less => offset,
        std::cmp::Ordering::Equal => {
            // Offset 0 starts one character before the first one.
            length -= 1;
            if length <= 0 {
                return None;
            }
            0
        }
    };
    let end;
    if length > 0 {
        end = start + length;
    } else {
        end = start;
        start += length;
    }
    Some((start, end))
}

/// DuckDB 2.0.1's `SubstringASCIIBounds`: the window clamped to an input of
/// `input_size` units (counted from the end for a negative offset), `None` if empty.
fn ascii_bounds(input_size: i64, offset: i64, length: i64) -> Option<(i64, i64)> {
    let (mut start, mut end) = start_end(offset, length)?;
    if offset < 0 {
        start += input_size;
        end += input_size;
    }
    let start = start.clamp(0, input_size);
    let end = end.clamp(0, input_size);
    (start < end).then_some((start, end))
}

/// The substring of `input` counted in bytes (DuckDB's `SubstringASCII`).
pub(crate) fn substring_ascii(input: &[u8], offset: i64, length: i64) -> Result<&[u8]> {
    check_range(input.len(), offset, length)?;
    Ok(match ascii_bounds(input.len() as i64, offset, length) {
        Some((start, end)) => &input[start as usize..end as usize],
        None => &[],
    })
}

/// The substring of `input` counted in code points (DuckDB's `SubstringUnicode`).
pub(crate) fn substring_unicode(input: &[u8], offset: i64, length: i64) -> Result<&[u8]> {
    let input_size = input.len();
    check_range(input_size, offset, length)?;
    if length == 0 {
        return Ok(&[]);
    }
    let negative = offset < 0;
    let offset = offset - 1;
    let (start_pos, end_pos);
    if negative {
        let (start, end) = if length < 0 {
            (-offset - length, -offset)
        } else {
            (-offset, -offset - length)
        };
        let mut start_index = 0;
        let mut end_index = if end <= 0 { Some(input_size) } else { None };
        let mut current = 0i64;
        for i in (1..=input_size).rev() {
            if is_character(input[i - 1]) {
                current += 1;
                if current == start {
                    start_index = i;
                    break;
                } else if current == end {
                    end_index = Some(i);
                }
            }
        }
        while start_index < input_size && !is_character(input[start_index]) {
            start_index += 1;
        }
        let Some(mut end_index) = end_index else {
            return Ok(&[]);
        };
        while end_index < input_size && !is_character(input[end_index]) {
            end_index += 1;
        }
        start_pos = start_index;
        end_pos = end_index;
    } else {
        let (start, end) = if length < 0 {
            ((offset + length).max(0), offset)
        } else {
            (offset.max(0), offset + length)
        };
        let mut start_index = None;
        let mut end_index = input_size;
        let mut current = 0i64;
        for (i, &byte) in input.iter().enumerate() {
            if is_character(byte) {
                if current == start {
                    start_index = Some(i);
                } else if current == end {
                    end_index = i;
                    break;
                }
                current += 1;
            }
        }
        let Some(start_index) = start_index else {
            return Ok(&[]);
        };
        if end == 0 || end <= start {
            return Ok(&[]);
        }
        start_pos = start_index;
        end_pos = end_index;
    }
    Ok(input.get(start_pos..end_pos.max(start_pos)).unwrap_or_default())
}

/// The substring of `input` counted in grapheme clusters (DuckDB's `SubstringGrapheme`).
pub(crate) fn substring_grapheme(input: &[u8], offset: i64, length: i64) -> Result<&[u8]> {
    check_range(input.len(), offset, length)?;
    // DuckDB 2.0.1's `SubstringGrapheme`: the window as if the input were ASCII first.
    let Some((mut start, mut end)) = ascii_bounds(input.len() as i64, offset, length) else {
        return Ok(&[]);
    };
    // The characters that determine the window: counted from the end, one before the window
    // (a prepended character) to the end; from the start, up to one after the window (a
    // combining character).
    let (ascii_start, ascii_end) = if offset < 0 {
        (usize::try_from(start - 1).unwrap_or(0), input.len())
    } else {
        (0, usize::try_from(end + 1).map_or(input.len(), |end| end.min(input.len())))
    };
    if input[ascii_start..ascii_end].is_ascii() {
        return Ok(&input[start as usize..end as usize]);
    }
    let text = String::from_utf8_lossy(input);
    let clusters: Vec<usize> = text.grapheme_indices(true).map(|(index, _)| index).collect();
    if offset < 0 {
        // Counted from the end: the window in grapheme clusters.
        let Some((cluster_start, cluster_end)) = ascii_bounds(clusters.len() as i64, offset, length) else {
            return Ok(&[]);
        };
        start = cluster_start;
        end = cluster_end;
    }
    let (Ok(start), Ok(end)) = (usize::try_from(start), usize::try_from(end)) else {
        return Ok(&[]);
    };
    let Some(&start_pos) = clusters.get(start) else {
        return Ok(&[]);
    };
    let end_pos = clusters.get(end).copied().unwrap_or(input.len());
    Ok(input.get(start_pos..end_pos).unwrap_or_default())
}

type Substring = for<'a> fn(&'a [u8], i64, i64) -> Result<&'a [u8]>;

/// The value of a constant, non-NULL BIGINT argument.
fn constant_bigint(vector: &Vector) -> Option<i64> {
    if vector.is_constant() {
        vector.unified::<i64>().get(0)
    } else {
        None
    }
}

/// `substring` with a constant offset and length (the common case): the results point
/// into the input strings instead of being copied, like DuckDB's `string_t` results that
/// reference their input. Returns `false` (doing nothing) for other argument shapes.
fn substring_references(args: &DataChunk, op: Substring, result: &mut Vector) -> Result<bool> {
    let input = args.column(0);
    if input.kind() == VectorKind::Sequence {
        return Ok(false);
    }
    let Some(offset) = constant_bigint(args.column(1)) else {
        return Ok(false);
    };
    let length = if args.column_count() > 2 {
        match constant_bigint(args.column(2)) {
            Some(length) => length,
            None => return Ok(false),
        }
    } else {
        i64::from(u32::MAX)
    };
    let constant = input.is_constant();
    let rows = if constant { 1 } else { args.len() };
    let strings = input.unified::<StringT>();
    result.reset_flat(rows);
    let mut nulls = Vec::new();
    for (row, slot) in result.values_mut::<StringT>()[..rows].iter_mut().enumerate() {
        let index = strings.slot(row);
        if !strings.validity.is_valid(index) {
            nulls.push(row);
            continue;
        }
        let part = op(input.string_value(&strings.values[index]), offset, length)?;
        // SAFETY: `part` lies within a string of `input`; `result` keeps the heaps of
        // `input` alive (`add_heap_references` below), and short parts are copied inline.
        *slot = unsafe { StringT::from_raw(part) };
    }
    result.add_heap_references(input);
    if !nulls.is_empty() {
        let validity = result.validity_mut();
        for row in nulls {
            validity.set_invalid(row, rows);
        }
    }
    if constant {
        result.make_constant();
    }
    Ok(true)
}

/// Whether a substring offset and length are in the range the kernel supports, so that it
/// cannot throw (DuckDB's `SubstringInSupportedRange`).
pub(crate) fn substring_in_supported_range(offset: i64, length: i64) -> bool {
    (SUPPORTED_LOWER_BOUND..=SUPPORTED_UPPER_BOUND).contains(&offset)
        && (SUPPORTED_LOWER_BOUND..=SUPPORTED_UPPER_BOUND).contains(&length)
}

/// DuckDB's `SubstringBind`: a call with a constant offset and length in the supported
/// range cannot throw.
fn bind_substring(
    function: &mut ScalarFunction,
    input: &BindInput<'_>,
) -> Result<Option<Arc<dyn FunctionData>>> {
    let constant = |index: usize| -> Result<Option<i64>> {
        match input.constants.get(index).and_then(Option::as_ref) {
            Some(value) if !value.is_null() => crate::values::as_bigint(value).map(Some),
            _ => Ok(None),
        }
    };
    let Some(offset) = constant(1)? else {
        return Ok(None);
    };
    let length = if input.argument_types.len() == 3 {
        let Some(length) = constant(2)? else {
            return Ok(None);
        };
        length
    } else {
        i64::from(u32::MAX)
    };
    if substring_in_supported_range(offset, length) {
        function.errors = FunctionErrors::CannotError;
    }
    Ok(None)
}

fn substring_set(name: &str, op: Substring) -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new(name);
    set.add(
        ScalarFunction::new(
            name,
            vec![LogicalType::VARCHAR, LogicalType::BIGINT, LogicalType::BIGINT],
            LogicalType::VARCHAR,
            move |args, _, result| {
                if substring_references(args, op, result)? {
                    return Ok(());
                }
                ternary::<Str, i64, i64, StrOut>(args, result, |input, offset, length, out| {
                    out.extend_from_slice(op(input, offset, length)?);
                    Ok(true)
                })
            },
        )
        .with_bind(bind_substring),
    );
    set.add(
        ScalarFunction::new(
            name,
            vec![LogicalType::VARCHAR, LogicalType::BIGINT],
            LogicalType::VARCHAR,
            move |args, _, result| {
                if substring_references(args, op, result)? {
                    return Ok(());
                }
                binary::<Str, i64, StrOut>(args, result, |input, offset, out| {
                    out.extend_from_slice(op(input, offset, i64::from(u32::MAX))?);
                    Ok(true)
                })
            },
        )
        .with_bind(bind_substring),
    );
    // Throws if the offset or the length is out of the supported range.
    set.fallible()
}

/// The `substring` set (alias `substr`).
pub fn substring_functions() -> ScalarFunctionSet {
    substring_set("substring", substring_unicode)
}

/// The `substring_grapheme` set.
pub fn substring_grapheme_functions() -> ScalarFunctionSet {
    substring_set("substring_grapheme", substring_grapheme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_substrings_match_duckdb() {
        assert_eq!(substring_unicode(b"hello", 2, 3).unwrap(), b"ell");
        assert_eq!(substring_unicode(b"hello", -3, 2).unwrap(), b"ll");
        assert_eq!(substring_unicode(b"hello", 0, 2).unwrap(), b"h");
        assert_eq!(substring_unicode(b"hello", 3, -2).unwrap(), b"he");
        assert_eq!(
            substring_unicode("héllo".as_bytes(), 2, 2).unwrap(),
            "él".as_bytes()
        );
        assert_eq!(substring_unicode(b"hello", 10, 2).unwrap(), b"");
    }
}
