//! Fills the `{{name}}` placeholders of the SQL templates in `sql/`, which are duckdb-fts' own files.

use roastedduck_common::{ByteString, Error, Result, byte_format};
use roastedduck_types::identifier::{sql_identifier_bytes, write_quoted_bytes};

/// The template with each placeholder replaced once; the values are not searched for placeholders.
pub(super) fn render(template: &str, values: &[(&str, ByteString)]) -> Result<ByteString> {
    let mut sql = ByteString::new();
    let mut rest = template;
    while let Some((text, after)) = rest.split_once("{{") {
        sql.push_bytes(text);
        let (name, after) = after
            .split_once("}}")
            .ok_or_else(|| Error::internal("Malformed placeholder in SQL template"))?;
        let (_, value) = values
            .iter()
            .find(|(key, _)| *key == name)
            .ok_or_else(|| Error::internal(byte_format!("Missing binding '{name}' for SQL template")))?;
        sql.push_bytes(value);
        rest = after;
    }
    sql.push_bytes(rest);
    Ok(sql)
}

/// A name as SQL, quoted if it needs to be.
pub(super) fn identifier(name: &[u8]) -> ByteString {
    sql_identifier_bytes(name)
}

pub(super) fn string(text: &[u8]) -> ByteString {
    write_quoted_bytes(text, b'\'')
}

pub(super) fn boolean(value: bool) -> ByteString {
    if value { "true" } else { "false" }.into()
}
