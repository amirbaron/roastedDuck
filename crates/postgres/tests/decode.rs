//! Values that the server sends, whole and damaged.
#![allow(clippy::unwrap_used)]

use roastedduck_common::Result;
use roastedduck_postgres::RowFields;
use roastedduck_postgres::decode::Decoder;
use roastedduck_postgres::encode::append_rows;
use roastedduck_postgres::types::{TypeName, TypeOptions, builtin_type};
use roastedduck_types::{LogicalType, Value, Vector};

fn decoder(name: &str, dimensions: usize) -> (LogicalType, Decoder) {
    let ty = TypeName {
        name: name.into(),
        modifier: -1,
        dimensions,
        ..TypeName::default()
    };
    let (ty, postgres) = builtin_type(&ty, TypeOptions::default()).unwrap();
    let decoder = Decoder::new(&ty, &postgres, true);
    (ty, decoder)
}

/// A row with one field.
fn row(field: &[u8]) -> Vec<u8> {
    let mut row = vec![0, 1];
    row.extend_from_slice(&(field.len() as i32).to_be_bytes());
    row.extend_from_slice(field);
    row
}

fn decode(ty: &LogicalType, decoder: &Decoder, row: &[u8]) -> Result<Value> {
    let mut fields = RowFields::default();
    fields.reset(1);
    fields.split(row, 0, 1)?;
    let mut vector = Vector::flat(ty.clone(), 1);
    decoder.read(fields.batch(row), 0, &mut vector, 0)?;
    Ok(vector.get_value(0))
}

fn encode(value: &Value) -> Result<Vec<u8>> {
    let vector = Vector::constant(value)?;
    let mut bytes = Vec::new();
    append_rows(&[&vector], 0..1, None, &mut bytes)?;
    Ok(bytes)
}

#[test]
fn fields_of_a_fixed_size_are_neither_shorter_nor_longer() {
    for (name, size) in [
        ("bool", 1),
        ("int2", 2),
        ("int4", 4),
        ("int8", 8),
        ("float4", 4),
        ("float8", 8),
        ("date", 4),
        ("timestamp", 8),
        ("timestamptz", 8),
        ("timetz", 12),
        ("interval", 16),
        ("uuid", 16),
    ] {
        let (ty, decoder) = decoder(name, 0);
        for length in 0..=size + 1 {
            let result = decode(&ty, &decoder, &row(&vec![0; length]));
            assert_eq!(result.is_ok(), length == size, "{name}, {length}");
        }
    }
}

#[test]
fn the_shape_of_an_array_is_checked_before_memory_is_reserved() {
    let (ty, decoder) = decoder("_int4", 2);
    // Very many lists that are all empty.
    let mut bytes = Vec::new();
    for number in [2, 0, 23, u32::MAX, 1, 0, 1] {
        bytes.extend_from_slice(&number.to_be_bytes());
    }
    assert!(decode(&ty, &decoder, &row(&bytes)).is_err());

    let inner = Value::list(LogicalType::INTEGER, vec![Value::integer(1), Value::integer(2)]);
    let value = Value::list(LogicalType::list(LogicalType::INTEGER), vec![inner]);
    let bytes = encode(&value).unwrap();
    assert_eq!(decode(&ty, &decoder, &bytes).unwrap(), value);
    let empty = Value::list(
        LogicalType::list(LogicalType::INTEGER),
        vec![Value::list(LogicalType::INTEGER, vec![])],
    );
    assert_eq!(decode(&ty, &decoder, &encode(&empty).unwrap()).unwrap(), empty);
    // Behind the number of fields and the length.
    let field = &bytes[6..];
    // A field without bytes is an empty list.
    for length in 1..field.len() {
        assert!(decode(&ty, &decoder, &row(&field[..length])).is_err(), "{length}");
    }
}

#[test]
fn lists_of_different_lengths_are_no_array() {
    let first = Value::list(LogicalType::INTEGER, vec![Value::integer(1)]);
    for second in [
        Value::list(LogicalType::INTEGER, vec![]),
        Value::null(LogicalType::list(LogicalType::INTEGER)),
    ] {
        let value = Value::list(
            LogicalType::list(LogicalType::INTEGER),
            vec![first.clone(), second],
        );
        assert!(encode(&value).is_err());
    }
}
