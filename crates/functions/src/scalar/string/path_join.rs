//! DuckDB 2.0.1's `path_join`, `overlay` and `hive_partition_component`
//! (`src/function/scalar/string/{path_join,overlay,hive_partition_component}.cpp`).

use std::borrow::Cow;

use roastedduck_common::path::Path;
use roastedduck_common::Result;
use roastedduck_function::{NullHandling, ScalarFunction, ScalarFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, Vector};

use crate::scalar::executor::{ScalarOutput, Str, StrOut, addressable, str_at, variadic};

/// `PathJoinFunction`: the first path joined with each further one (`Path::Join`); NULL if
/// any is NULL, an error for incompatible paths.
fn path_join(args: &DataChunk, result: &mut Vector) -> Result<()> {
    variadic::<Str, StrOut>(args, result, false, |paths, out| {
        let mut path = Path::from_string(paths[0].unwrap_or_default())?;
        for next in &paths[1..] {
            path = path.join_str(next.unwrap_or_default())?;
        }
        out.extend_from_slice(&path.to_bytes());
        Ok(true)
    })
}

/// `PathJoinFun`: `path_join(path VARCHAR, args VARCHAR...)`.
pub fn path_join_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "path_join",
        vec![LogicalType::VARCHAR],
        LogicalType::VARCHAR,
        |args: &DataChunk, _: &mut roastedduck_function::FunctionState, result: &mut Vector| {
            path_join(args, result)
        },
    );
    function.varargs = Some(LogicalType::VARCHAR);
    // Throws if the joined paths are incompatible (`SetFallible`).
    function.set_fallible();
    let mut set = ScalarFunctionSet::new("path_join");
    set.add(function);
    set
}

/// `IsCharacter`: the byte starts a UTF-8 character.
fn is_character(byte: u8) -> bool {
    byte & 0xC0 != 0x80
}

/// `CharPosToByte`: the byte offset of the 1-based character `char_pos` (0 at or before
/// the first, the size past the end).
fn char_pos_to_byte(data: &[u8], char_pos: i64) -> usize {
    if char_pos <= 1 {
        return 0;
    }
    let mut current = 1;
    for (i, &byte) in data.iter().enumerate() {
        if is_character(byte) {
            if current == char_pos {
                return i;
            }
            current += 1;
        }
    }
    data.len()
}

/// `OverlayFunction`: `string` with `count` characters from `start` (default: as many as
/// the replacement has; a negative count also means that) replaced by `replacement`.
fn overlay(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let columns: Vec<Cow<'_, Vector>> = args
        .columns()
        .iter()
        .map(|column| addressable(column, count))
        .collect();
    let starts = columns[2].unified::<i64>();
    let counts = columns.get(3).map(|column| column.unified::<i64>());
    StrOut::write(result, count, |row, out| {
        let (Some(input), Some(replacement), Some(start)) = (
            str_at(&columns[0], row),
            str_at(&columns[1], row),
            starts.get(row),
        ) else {
            return Ok(false);
        };
        #[allow(clippy::cast_possible_wrap, reason = "a character count")]
        let mut char_count = replacement.iter().filter(|&&byte| is_character(byte)).count() as i64;
        if let Some(counts) = &counts {
            let Some(requested) = counts.get(row) else {
                return Ok(false);
            };
            if requested >= 0 {
                char_count = requested;
            }
        }
        let byte_start = char_pos_to_byte(input, start);
        let end_pos = if char_count > 0 && start > i64::MAX - char_count {
            i64::MAX
        } else {
            start.wrapping_add(char_count)
        };
        // `end_pos >= start`, so the end never precedes the start.
        let byte_end = char_pos_to_byte(input, end_pos);
        out.extend_from_slice(&input[..byte_start]);
        out.extend_from_slice(replacement);
        out.extend_from_slice(&input[byte_end..]);
        Ok(true)
    })
}

/// `OverlayFun`: `overlay(string, replacement, start[, count])`.
pub fn overlay_functions() -> ScalarFunctionSet {
    let mut set = ScalarFunctionSet::new("overlay");
    for arguments in [
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR, LogicalType::BIGINT],
        vec![
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            LogicalType::BIGINT,
            LogicalType::BIGINT,
        ],
    ] {
        set.add(ScalarFunction::new(
            "overlay",
            arguments,
            LogicalType::VARCHAR,
            |args: &DataChunk, _: &mut roastedduck_function::FunctionState, result: &mut Vector| {
                overlay(args, result)
            },
        ));
    }
    set
}

/// `HivePartitioning::DEFAULT_PARTITION_NAME`.
const DEFAULT_PARTITION_NAME: &[u8] = b"__HIVE_DEFAULT_PARTITION__";

/// `HivePartitioning::EscapeValue`: URL-encoded; a value that equals the NULL directory
/// name (case-insensitively) gets its first character percent-encoded.
fn escape_value(input: &[u8]) -> Result<Vec<u8>> {
    const HEX_DIGIT: &[u8; 16] = b"0123456789ABCDEF";
    let mut result = Vec::new();
    super::encode::url_encode_into(input, &mut result)?;
    if !result.eq_ignore_ascii_case(DEFAULT_PARTITION_NAME) {
        return Ok(result);
    }
    let first = result[0];
    let mut escaped = vec![b'%', HEX_DIGIT[usize::from(first >> 4)], HEX_DIGIT[usize::from(first & 15)]];
    escaped.extend_from_slice(&result[1..]);
    Ok(escaped)
}

/// `hive_partition_component(name, value)` of one partition column: `name=value`, both
/// URL-encoded, with the default partition name for a NULL value.
pub fn hive_partition_component_bytes(name: &[u8], value: &roastedduck_types::Value) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    super::encode::url_encode_into(name, &mut out)?;
    out.push(b'=');
    if value.is_null() {
        out.extend_from_slice(DEFAULT_PARTITION_NAME);
    } else {
        out.extend_from_slice(&escape_value(&value.to_varchar_bytes()?)?);
    }
    Ok(out)
}

/// `HivePartitionComponentFunction`: `name=value`, both URL-encoded, with the default
/// partition name for a NULL value.
fn hive_partition_component(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let names = addressable(args.column(0), count);
    let values = addressable(args.column(1), count);
    StrOut::write(result, count, |row, out| {
        let name = names.get_value(row);
        let value = values.get_value(row);
        super::encode::url_encode_into(&name.to_varchar_bytes()?, out)?;
        out.push(b'=');
        if value.is_null() {
            out.extend_from_slice(DEFAULT_PARTITION_NAME);
        } else {
            out.extend_from_slice(&escape_value(&value.to_varchar_bytes()?)?);
        }
        Ok(true)
    })
}

/// `HivePartitionComponentFun`: `hive_partition_component(name VARCHAR, value ANY)`.
pub fn hive_partition_component_functions() -> ScalarFunctionSet {
    let mut function = ScalarFunction::new(
        "hive_partition_component",
        vec![LogicalType::VARCHAR, LogicalType::ANY],
        LogicalType::VARCHAR,
        |args: &DataChunk, _: &mut roastedduck_function::FunctionState, result: &mut Vector| {
            hive_partition_component(args, result)
        },
    );
    // A NULL partition value has a directory of its own.
    function.null_handling = NullHandling::Special;
    let mut set = ScalarFunctionSet::new("hive_partition_component");
    set.add(function);
    set
}
