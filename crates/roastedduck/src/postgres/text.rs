//! Values in PostgreSQL's text format as vectors (`postgres_text_reader.cpp`).
use roastedduck_common::{Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_function::cast::{CastFunctionSet, CastParameters, cast_vector};
use roastedduck_postgres::Batch;
use roastedduck_postgres::types::{Annotation, PostgresType};
use roastedduck_types::{DataChunk, ListEntry, LogicalType, LogicalTypeId as L, StringT, Vector};

/// The columns in which the texts of a chunk are collected.
pub(super) fn columns(count: usize) -> DataChunk {
    DataChunk::with_types(&vec![LogicalType::VARCHAR; count], STANDARD_VECTOR_SIZE)
}

pub(super) fn read(batch: Batch<'_>, chunk: &mut DataChunk, offset: usize) {
    for column in 0..chunk.column_count() {
        let vector = chunk.column_mut(column);
        for row in 0..batch.rows() {
            set_text(vector, offset + row, batch.get(row, column));
        }
    }
}

pub(super) fn set_text(vector: &mut Vector, row: usize, text: Option<&[u8]>) {
    match text {
        Some(text) => {
            let text = vector.add_string(text);
            vector.values_mut::<StringT>()[row] = text;
        }
        None => vector.set_null(row),
    }
}

/// Converts the first `count` texts of `source` to `ty`.
pub(super) fn convert(
    source: &Vector,
    ty: &LogicalType,
    postgres: &PostgresType,
    count: usize,
) -> Result<Vector> {
    match postgres.annotation {
        Annotation::Ctid => return ctids(source, count),
        Annotation::HexBlob => return bytes(source, ty, count, |text| hex(text, b"")),
        _ => {}
    }
    match ty.id() {
        L::List => lists(source, ty, postgres, count),
        L::Struct => structs(source, ty, postgres, count),
        L::Blob => bytes(source, ty, count, |text| hex(text, b"\\x")),
        L::Geometry => bytes(source, ty, count, |text| {
            roastedduck_types::geometry::from_binary(&hex(text, b"")?, true)?
                .ok_or_else(|| Error::invalid_input("Failed to parse geometry from WKB - invalid format"))
        }),
        _ if source.logical_type() == ty => Ok(source.clone()),
        _ => cast_vector(
            &CastFunctionSet::new(),
            source,
            ty,
            count,
            &mut CastParameters::default(),
        ),
    }
}

fn text_of(source: &Vector, row: usize) -> Option<&[u8]> {
    (!source.is_null(row)).then(|| source.string_bytes(row))
}

fn bytes(
    source: &Vector,
    ty: &LogicalType,
    count: usize,
    decode: impl Fn(&[u8]) -> Result<Vec<u8>>,
) -> Result<Vector> {
    let mut target = Vector::flat(ty.clone(), count);
    for row in 0..count {
        let value = text_of(source, row).map(&decode).transpose()?;
        set_text(&mut target, row, value.as_deref());
    }
    Ok(target)
}

fn hex(text: &[u8], prefix: &[u8]) -> Result<Vec<u8>> {
    let digits = text
        .strip_prefix(prefix)
        .ok_or_else(|| Error::invalid_input("Incorrect blob format - expected \\x... for blob"))?;
    if !digits.len().is_multiple_of(2) {
        return Err(Error::invalid_input("Blob size must be modulo 2 (\\xAA)"));
    }
    let digit = |byte: u8| char::from(byte).to_digit(16);
    digits
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[high, low]| match (digit(*high), digit(*low)) {
            (Some(high), Some(low)) => Ok((high << 4 | low) as u8),
            _ => Err(Error::invalid_input(format!(
                "Invalid character in HEX WKB string: '{}{}'",
                char::from(*high),
                char::from(*low)
            ))),
        })
        .collect()
}

fn lists(source: &Vector, ty: &LogicalType, postgres: &PostgresType, count: usize) -> Result<Vector> {
    let child = ty
        .child_type()
        .ok_or_else(|| Error::internal("Postgres list without child type"))?;
    let child_type = postgres.children.first().cloned().unwrap_or_default();
    let delimiter = if child_type.annotation == Annotation::Box {
        b';'
    } else {
        b','
    };
    let mut target = Vector::flat(ty.clone(), count);
    let mut elements: Vec<Option<Vec<u8>>> = Vec::new();
    for row in 0..count {
        let Some(text) = text_of(source, row) else {
            target.set_null(row);
            continue;
        };
        let offset = elements.len();
        if is_shape(postgres.annotation) {
            elements.extend(coordinates(text));
        } else if text != b"{}" {
            split(text, (b'{', delimiter, b'}'), |element| {
                elements.push(element);
                Ok(())
            })?;
        }
        target.values_mut::<ListEntry>()[row] = ListEntry::new(offset, elements.len() - offset);
    }
    let size = elements.len();
    let mut texts = Vector::flat(LogicalType::VARCHAR, size);
    for (row, element) in elements.iter().enumerate() {
        set_text(&mut texts, row, element.as_deref());
    }
    let converted = convert(&texts, child, &child_type, size)?;
    if let Some(elements) = target.list_child_mut() {
        *elements = converted;
    }
    target.set_list_size(size);
    Ok(target)
}

/// Shapes other than points and lines are not written as lists of their coordinates.
fn is_shape(annotation: Annotation) -> bool {
    use Annotation::{Box, Circle, LineSegment, Path, Polygon};
    matches!(annotation, LineSegment | Box | Path | Polygon | Circle)
}

fn coordinates(text: &[u8]) -> impl Iterator<Item = Option<Vec<u8>>> {
    text.split(|byte| b"()[]<>,".contains(byte))
        .filter(|number| !number.is_empty())
        .map(|number| Some(number.to_vec()))
}

fn structs(source: &Vector, ty: &LogicalType, postgres: &PostgresType, count: usize) -> Result<Vector> {
    let fields = ty.struct_children().unwrap_or_default();
    let mut texts: Vec<_> = fields
        .iter()
        .map(|_| Vector::flat(LogicalType::VARCHAR, count))
        .collect();
    let mut target = Vector::flat(ty.clone(), count);
    for row in 0..count {
        let Some(text) = text_of(source, row) else {
            target.set_null(row);
            for field in &mut texts {
                field.set_null(row);
            }
            continue;
        };
        let mut index = 0;
        split(text, (b'(', b',', b')'), |field| {
            let Some(column) = texts.get_mut(index) else {
                return Err(Error::invalid_input(format!(
                    "Too many columns in data for parsing struct - string {} - expected {}",
                    String::from_utf8_lossy(field.as_deref().unwrap_or_default()),
                    fields.len()
                )));
            };
            set_text(column, row, field.as_deref());
            index += 1;
            Ok(())
        })?;
        if index != fields.len() {
            return Err(Error::invalid_input(format!(
                "Missing columns in data for parsing struct - expected {} but got {index}",
                fields.len()
            )));
        }
    }
    for (index, ((_, field), texts)) in fields.iter().zip(&texts).enumerate() {
        let child_type = postgres.children.get(index).cloned().unwrap_or_default();
        let converted = convert(texts, field, &child_type, count)?;
        if let Some(children) = target.struct_children_mut() {
            children[index] = converted;
        }
    }
    Ok(target)
}

fn ctids(source: &Vector, count: usize) -> Result<Vector> {
    let mismatch = || Error::invalid_input("CTID mismatch - expected (page_index, row_in_page)");
    let mut target = Vector::flat(LogicalType::BIGINT, count);
    for row in 0..count {
        let Some(text) = text_of(source, row) else {
            target.set_null(row);
            continue;
        };
        let mut numbers = Vec::with_capacity(2);
        split(text, (b'(', b',', b')'), |number| {
            let number = number.unwrap_or_default();
            let number = std::str::from_utf8(&number)
                .ok()
                .and_then(|n| n.parse::<i64>().ok());
            numbers.push(number.ok_or_else(mismatch)?);
            Ok(())
        })?;
        let [page, position] = numbers[..] else {
            return Err(mismatch());
        };
        target.values_mut::<i64>()[row] = (page << 16) + position;
    }
    Ok(target)
}

/// Splits the text of an array or of a composite value into those of its elements.
///
/// NULL is written as `NULL` in an array and as nothing in a composite value, where the
/// unquoted text `NULL` is a string. A nested array keeps its quotes, as it is split again;
/// everything else that holds a delimiter is in quotes.
fn split(
    text: &[u8],
    (start, delimiter, end): (u8, u8, u8),
    mut add: impl FnMut(Option<Vec<u8>>) -> Result<()>,
) -> Result<()> {
    let [first, inner @ .., last] = text else {
        return Err(invalid(text, start, end));
    };
    if *first != start || *last != end {
        return Err(invalid(text, start, end));
    }
    let is_array = start == b'{';
    let null: &[u8] = if is_array { b"NULL" } else { b"" };
    let mut finish = |element: &mut Vec<u8>, quoted: &mut bool| {
        let element = std::mem::take(element);
        let is_null = !std::mem::take(quoted) && element == null;
        add((!is_null).then_some(element))
    };
    let mut element = Vec::new();
    let mut depth = 0;
    // Whether the current element is or was in quotes.
    let mut in_quotes = false;
    let mut quoted = false;
    let mut bytes = inner.iter().copied().peekable();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' | b'\\' if depth > 0 => {
                element.push(byte);
                if byte == b'"' {
                    in_quotes = !in_quotes;
                } else {
                    element.extend(bytes.next());
                }
            }
            // A quote is escaped, or doubled in composite values.
            b'"' if in_quotes && !is_array && bytes.next_if_eq(&b'"').is_some() => element.push(b'"'),
            b'"' => {
                in_quotes = !in_quotes;
                quoted = true;
            }
            b'\\' => element.extend(bytes.next()),
            _ if in_quotes => element.push(byte),
            b'{' if is_array => {
                depth += 1;
                element.push(byte);
            }
            b'}' if is_array => {
                if depth == 0 {
                    return Err(Error::invalid_input(format!(
                        "Failed to convert list {} - mismatch in brackets",
                        String::from_utf8_lossy(text)
                    )));
                }
                depth -= 1;
                element.push(byte);
            }
            _ if byte == delimiter && depth == 0 => finish(&mut element, &mut quoted)?,
            _ => element.push(byte),
        }
    }
    finish(&mut element, &mut quoted)
}

fn invalid(text: &[u8], start: u8, end: u8) -> Error {
    Error::invalid_input(format!(
        "Invalid Postgres list - expected {}...{} - got {}",
        char::from(start),
        char::from(end),
        String::from_utf8_lossy(text)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(text: &str, brackets: (u8, u8, u8)) -> Result<Vec<Option<String>>> {
        let mut parts = Vec::new();
        split(text.as_bytes(), brackets, |part| {
            parts.push(part.map(|part| String::from_utf8(part).unwrap()));
            Ok(())
        })?;
        Ok(parts)
    }

    #[test]
    fn composite_values_keep_empty_fields_and_doubled_quotes() {
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(
            parts(r#"(1,,"",NULL,"a ""b"" \\ (c",{1,2})"#, (b'(', b',', b')')).unwrap(),
            [
                some("1"),
                None,
                some(""),
                some("NULL"),
                some(r#"a "b" \ (c"#),
                some("{1"),
                some("2}")
            ]
        );
    }

    #[test]
    fn arrays_keep_nested_ones_together() {
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(
            parts(r#"{{1,"x,}"},NULL,"NULL","a,\"b",c(d}"#, (b'{', b',', b'}')).unwrap(),
            [
                some(r#"{1,"x,}"}"#),
                None,
                some("NULL"),
                some("a,\"b"),
                some("c(d")
            ]
        );
        assert!(parts("{1,2", (b'{', b',', b'}')).is_err());
        assert!(parts("{1}}", (b'{', b',', b'}')).is_err());
    }
}
