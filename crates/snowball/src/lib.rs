//! The Snowball stemmers of DuckDB's fts extension, in Rust.
//!
//! `scripts/snowball-generate.py` translates the algorithms and the list of names from the C sources that
//! the extension compiles. Words are bytes, so embedded NUL bytes and Snowball's own reading of UTF-8 are
//! kept.

mod algorithms;
mod registry;
mod runtime;

use roastedduck_common::{Error, Result, byte_format};
use runtime::SnowballEnv;

pub use registry::SUPPORTED_STEMMERS;

/// Stems a word. The algorithm `none` returns it unchanged; the other names are case-sensitive C strings
/// for Snowball and end at a NUL byte.
pub fn stem(input: &[u8], algorithm: &[u8]) -> Result<Vec<u8>> {
    if algorithm == b"none" {
        return Ok(input.to_vec());
    }
    let name = algorithm.split(|&b| b == 0).next().unwrap_or_default();
    let Ok(index) = registry::STEMMERS.binary_search_by(|(known, _)| known.as_bytes().cmp(name)) else {
        return Err(Error::invalid_input(byte_format!(
            "Unrecognized stemmer '{algorithm}'. Supported stemmers are: ['{}'], or use 'none' for no stemming",
            SUPPORTED_STEMMERS.join("', '")
        )));
    };
    if input.len() > i32::MAX as usize {
        return Err(Error::invalid_input(
            "Snowball input exceeds the supported byte length",
        ));
    }
    let mut env = SnowballEnv::new(input);
    if (registry::STEMMERS[index].1)(&mut env) < 0 {
        return Err(Error::internal("Snowball slice invalid"));
    }
    env.current.truncate(env.limit as usize);
    Ok(env.current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porter_and_identity_boundaries() -> Result<()> {
        assert_eq!(stem(b"information", b"porter")?, b"inform");
        assert_eq!(
            stem(b"information information", b"porter")?,
            b"information inform"
        );
        assert_eq!(stem(b"information ", b"porter")?, b"information ");
        assert_eq!(stem(b"", b"porter")?, b"");
        assert_eq!(stem("🦆".as_bytes(), b"porter")?, "🦆".as_bytes());
        assert_eq!(stem(b"\x00\xffinformation", b"none")?, b"\x00\xffinformation");
        assert_eq!(stem(b"information", b"porter\x00suffix")?, b"inform");
        assert!(stem(b"information", b"none\x00suffix").is_err());
        assert!(stem(b"information", b"PORTER").is_err());
        for unavailable in [b"german2".as_slice(), b"lovins"] {
            assert!(stem(b"information", unavailable).is_err());
        }
        Ok(())
    }

    #[test]
    fn aliases_and_arbitrary_bytes_do_not_require_string_boundaries() -> Result<()> {
        for (name, _) in registry::STEMMERS {
            for input in [
                b"\x00information".as_slice(),
                b"\xff\x80\xc0\x80information",
                "привет😀".as_bytes(),
                b"",
            ] {
                stem(input, name.as_bytes())?;
            }
        }
        Ok(())
    }
}
