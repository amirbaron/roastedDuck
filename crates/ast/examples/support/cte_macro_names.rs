//! Frozen C++ CTE, recursive CTE, macro and lambda byte-name codecs.
use roastedduck_ast::{
    CommonTableExpressionMap, ExpressionType, LambdaRefExpression, MacroFunction, ParsedExpression,
    ParsedExpressionKind, QueryNode,
};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_serde::binary::{BinaryDeserializer, BinarySerializer};
use roastedduck_serde::{Deserialize, Deserializer, SerializationOptions, Serialize, Serializer};
fn decode(hex: &str) -> Result<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return Err(Error::invalid_input("odd oracle hex length"));
    }
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(
            |pair| match (char::from(pair[0]).to_digit(16), char::from(pair[1]).to_digit(16)) {
                (Some(a), Some(b)) => Ok((a * 16 + b) as u8),
                _ => Err(Error::invalid_input("invalid oracle hex")),
            },
        )
        .collect()
}
fn read<T: Deserialize>(encoded: &[u8]) -> Result<T> {
    let mut reader = BinaryDeserializer::new(encoded);
    reader.begin()?;
    let value: T = (&mut reader as &mut dyn Deserializer).read_property(100, "payload")?;
    reader.end()?;
    Ok(value)
}

fn check_wire<T: Serialize>(value: &T, encoded: &[u8]) -> Result<()> {
    let mut writer = BinarySerializer::new(SerializationOptions {
        // The frozen C++ records are DuckDB 1.5.6's default: storage version v0.10.2.
        compatibility: roastedduck_serde::StorageCompatibility::from_index(
            roastedduck_serde::StorageVersion::V0_10_2,
        ),
        ..SerializationOptions::default()
    });
    writer.begin();
    (&mut writer as &mut dyn Serializer).write_property(100, "payload", value)?;
    writer.end();
    assert_eq!(writer.bytes(), encoded, "native AST wire round trip");
    Ok(())
}

fn check<T: Deserialize + Serialize>(
    encoded: &[u8],
    expected: &[u8],
    render: impl FnOnce(&T) -> Result<ByteString>,
) -> Result<()> {
    let value = read(encoded)?;
    check_wire(&value, encoded)?;
    assert_eq!(render(&value)?.as_bytes(), expected, "native AST name/rendering");
    Ok(())
}
pub fn compare(line: &str) -> Result<()> {
    let fields: Vec<_> = line.split('\t').collect();
    let name = ByteString::from(decode(fields[1])?);
    let encoded = decode(fields[2])?;
    let expected = decode(fields[3])?;
    match fields[0] {
        "cte" => check::<CommonTableExpressionMap>(&encoded, &expected, |map| {
            let (key, info) = map
                .map
                .iter()
                .next()
                .ok_or_else(|| Error::invalid_input("missing CTE in native oracle"))?;
            assert_eq!(key, &name);
            assert_eq!(info.aliases, vec![name]);
            Ok(key.clone())
        }),
        "lambda" => {
            // The 1.5.6 writer captured a reference to slot 3. Keep checking
            // every byte, including the alias and non-UTF-8 column name.
            let mut expr = ParsedExpression::new(
                ExpressionType::LambdaRef,
                ParsedExpressionKind::LambdaRef(LambdaRefExpression {
                    lambda_idx: 3,
                    column_name: name.clone(),
                }),
            );
            assert_eq!(name.as_bytes(), expected);
            expr.alias = name;
            check_wire(&expr, &encoded)?;
            // In 2.0.1 ParsedExpression::VerifyDeserialized rejects binder-only
            // references in both native and JSON input.
            let error = read::<ParsedExpression>(&encoded).expect_err("accepted a standalone lambda reference");
            assert_eq!(error.kind(), ErrorKind::Serialization);
            assert_eq!(
                error.raw_message(),
                "Failed to deserialize LAMBDA_REF expression: lambda references cannot be deserialized"
            );
            Ok(())
        }
        "macro" => check::<MacroFunction>(&encoded, &expected, |function| {
            let (key, _) = function
                .default_parameters
                .iter()
                .next()
                .ok_or_else(|| Error::invalid_input("missing default in native oracle"))?;
            assert_eq!(key, &name);
            Ok(key.clone())
        }),
        "recursive" => check::<QueryNode>(&encoded, &expected, |node| Ok(node.to_sql_bytes())),
        _ => Err(Error::invalid_input("unknown native AST oracle kind")),
    }
}
