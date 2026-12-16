//! Schema keys ([`SchemaKey`]): a schema path held as one value. The type lives in
//! `roastedduck_types`, whose unbound types name their schema by one too.

pub use roastedduck_types::SchemaKey;

#[cfg(test)]
mod tests {
    use super::*;
    use roastedduck_common::ByteString;

    fn expected(path: &[&[u8]]) -> ByteString {
        let parts: Vec<ByteString> = path
            .iter()
            .map(|component| crate::keyword::sql_identifier_bytes(component))
            .collect();
        ByteString::join(&parts, ".")
    }

    /// `display` quotes each component as DuckDB's `SQLIdentifier` does.
    #[test]
    fn display_quotes_like_sql_identifier() {
        let mut names: Vec<Vec<u8>> = crate::keyword::KEYWORDS
            .iter()
            .map(|(keyword, _)| keyword.as_bytes().to_vec())
            .collect();
        for name in ["Main", "a b", "x\"y", "_1", "1a", "caf\u{e9}", "a.b"] {
            names.push(name.as_bytes().to_vec());
        }
        for name in &names {
            let key = SchemaKey::from_path(&[b"a".as_slice(), name.as_slice()]);
            assert_eq!(
                key.display(),
                expected(&[b"a", name]),
                "{}",
                String::from_utf8_lossy(name)
            );
        }
    }
}
