//! Native parser statement codecs checked against frozen C++ DuckDB 2.0.1 (`legacy_parser`
//! extension; records written by `tools/cpp-records`, `statements`).
use roastedduck_ast::{CopyInfo, ParseInfo, SqlStatementKind};
use roastedduck_common::{Error, Result};
use roastedduck_serde::{
    Deserialize, Deserializer, SerializationOptions, Serialize, Serializer,
    binary::{BinaryDeserializer, BinarySerializer},
};
fn unhex(text: &str) -> Result<Vec<u8>> {
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return Err(Error::invalid_input("odd oracle hex length"));
    }
    pairs
        .iter()
        .map(|pair| {
            let digit = |byte| match byte {
                b'0'..=b'9' => Ok(byte - b'0'),
                b'a'..=b'f' => Ok(byte - b'a' + 10),
                _ => Err(Error::invalid_input("invalid oracle hex digit")),
            };
            Ok(digit(pair[0])? * 16 + digit(pair[1])?)
        })
        .collect()
}
/// The records are written at storage version v0.10.2.
fn fixture_options() -> SerializationOptions {
    SerializationOptions {
        compatibility: roastedduck_serde::StorageCompatibility::from_index(
            roastedduck_serde::StorageVersion::V0_10_2,
        ),
        ..SerializationOptions::default()
    }
}
fn wire<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut writer = BinarySerializer::new(fixture_options());
    writer.begin();
    (&mut writer as &mut dyn Serializer).write_property(100, "payload", value)?;
    writer.end();
    Ok(writer.into_bytes())
}
fn round_trip<T: Serialize + Deserialize>(bytes: &[u8]) -> Result<()> {
    let mut reader = BinaryDeserializer::new(bytes);
    reader.begin()?;
    let value: T = (&mut reader as &mut dyn Deserializer).read_property(100, "payload")?;
    reader.end()?;
    if wire(&value)? != bytes {
        return Err(Error::internal("native statement read/write round trip differs"));
    }
    Ok(())
}
fn copy_round_trip(bytes: &[u8]) -> Result<()> {
    let mut reader = BinaryDeserializer::new(bytes);
    reader.begin()?;
    let deserializer = &mut reader as &mut dyn Deserializer;
    let value: ParseInfo = deserializer.read_property(100, "payload")?;
    let names: Vec<roastedduck_common::ByteString> = deserializer.read_property(101, "parsed_names")?;
    reader.end()?;
    let mut writer = BinarySerializer::new(fixture_options());
    writer.begin();
    let serializer = &mut writer as &mut dyn Serializer;
    serializer.write_property(100, "payload", &value)?;
    serializer.write_property(101, "parsed_names", &names)?;
    writer.end();
    if writer.bytes() != bytes {
        return Err(Error::internal("native COPY codec round trip differs"));
    }
    Ok(())
}
fn copy_wire(value: &CopyInfo) -> Result<Vec<u8>> {
    let mut writer = BinarySerializer::new(fixture_options());
    writer.begin();
    let serializer = &mut writer as &mut dyn Serializer;
    serializer.write_property(100, "payload", &ParseInfo::Copy(Box::new(value.clone())))?;
    let names: Vec<_> = value.parsed_options.iter().map(|(name, _)| name).collect();
    serializer.write_property(101, "parsed_names", &names)?;
    writer.end();
    Ok(writer.into_bytes())
}
pub fn compare(line: &str) -> Result<()> {
    let fields: Vec<_> = line.split('\t').collect();
    if fields.len() < 3 {
        return Err(Error::invalid_input("invalid statement oracle record"));
    }
    let query = unhex(fields[1])?;
    let result = roastedduck_parser::legacy::parse_bytes(&query);
    if fields[0] == "error" {
        let error = result
            .err()
            .ok_or_else(|| Error::internal("C++ rejected, Rust accepted"))?;
        if !crate::error_json::matches(&error.into_json().to_bytes(), &unhex(fields[2])?) {
            return Err(Error::internal(
                "native statement exception bytes/metadata differ",
            ));
        }
        return Ok(());
    }
    let statements = result?;
    if fields[0] == "count" {
        if statements.len().to_string() != fields[2] {
            return Err(Error::internal("statement count differs"));
        }
        return Ok(());
    }
    let [statement] = statements.as_slice() else {
        return Err(Error::internal("expected one statement"));
    };
    let (kind, actual) = match &statement.kind {
        SqlStatementKind::Select(value) => ("select", wire(value)?),
        SqlStatementKind::Create(value) => ("create", wire(value)?),
        SqlStatementKind::Alter(value) => ("alter", wire(&ParseInfo::Alter(value.clone()))?),
        SqlStatementKind::Copy(value) => ("copy", copy_wire(value)?),
        _ => return Err(Error::internal("unexpected statement kind")),
    };
    if kind != fields[0] {
        return Err(Error::internal("native statement kind differs"));
    }
    let expected = unhex(fields[2])?;
    if actual != expected {
        let hex = |bytes: &[u8]| {
            bytes
                .iter()
                .flat_map(|&byte| {
                    [
                        b"0123456789abcdef"[usize::from(byte >> 4)],
                        b"0123456789abcdef"[usize::from(byte & 15)],
                    ]
                })
                .map(char::from)
                .collect::<String>()
        };
        return Err(Error::internal(format!(
            "native statement wire differs: expected {} actual {}",
            hex(&expected),
            hex(&actual)
        )));
    }
    match kind {
        "select" => round_trip::<roastedduck_ast::SelectStatement>(&expected)?,
        "create" => round_trip::<roastedduck_ast::CreateInfo>(&expected)?,
        "alter" => round_trip::<ParseInfo>(&expected)?,
        "copy" => copy_round_trip(&expected)?,
        _ => unreachable!(),
    }
    if statement.query.as_bytes() != unhex(fields[3])? {
        return Err(Error::internal("native statement source differs"));
    }
    Ok(())
}
