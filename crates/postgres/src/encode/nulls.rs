//! NUL bytes, which PostgreSQL's text types cannot store.
use roastedduck_common::{Error, Result};

/// The text with its NUL bytes replaced (`pg_null_byte_replacement`).
pub fn replace_nulls(text: &[u8], replacement: Option<&[u8]>) -> Result<Vec<u8>> {
    let replacement = replacement.ok_or_else(|| {
        Error::invalid_input(
            "Attempting to write a VARCHAR value with a NULL-byte. Postgres does not support NULL-bytes in VARCHAR values.\n* SET pg_null_byte_replacement='' to remove NULL bytes or replace them with another character",
        )
    })?;
    let mut result = Vec::with_capacity(text.len());
    for (index, part) in text.split(|byte| *byte == 0).enumerate() {
        if index > 0 {
            result.extend_from_slice(replacement);
        }
        result.extend_from_slice(part);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_nul_byte_is_replaced() {
        assert_eq!(replace_nulls(b"\0a\0\0b", Some(b"--")).unwrap(), b"--a----b");
        assert_eq!(replace_nulls(b"a\0", Some(b"")).unwrap(), b"a");
        assert!(replace_nulls(b"a\0", None).is_err());
    }
}
