//! Secrets: random tokens, and what is derived from them or compared with them.

use openssl::hash::MessageDigest;
use openssl::pkey::PKey;
use openssl::sign::Signer;
use roastedduck_common::{Error, Result};

/// The random bytes of a token: 128 bits.
const TOKEN_BYTES: usize = 16;

/// Hex digits of `bytes`, in the upper case DuckDB writes them.
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    bytes
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 15])
        .map(|digit| char::from(DIGITS[usize::from(digit)]))
        .collect()
}

fn failed(error: &openssl::error::ErrorStack) -> Error {
    Error::internal(format!("Quack: a cryptographic operation failed: {error}"))
}

/// A token of a server or the id of a connection (`QuackRandomToken`). Both come from the
/// random generator directly, so that knowing one is no help in guessing another.
pub fn random_token() -> Result<String> {
    let mut bytes = [0; TOKEN_BYTES];
    openssl::rand::rand_bytes(&mut bytes).map_err(|error| failed(&error))?;
    Ok(hex(&bytes))
}

/// `HMAC-SHA256(key, client_id)`: names a client across its connections without giving its id
/// away (`ComputeClientHash`).
pub fn client_hash(key: &str, client_id: &str) -> Result<String> {
    let sign = || {
        let key = PKey::hmac(key.as_bytes())?;
        let mut signer = Signer::new(MessageDigest::sha256(), &key)?;
        signer.sign_oneshot_to_vec(client_id.as_bytes())
    };
    sign().map(|digest| hex(&digest)).map_err(|error| failed(&error))
}

/// Whether two secrets are equal, in a time that does not tell how much of them is.
pub fn secrets_equal(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len() && openssl::memcmp::eq(left, right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_hex() {
        let (first, second) = (random_token().unwrap(), random_token().unwrap());
        assert_eq!(first.len(), 32);
        assert!(
            first
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'A'..=b'F').contains(&c))
        );
        assert_ne!(first, second);
    }

    #[test]
    fn hashes_a_client_id() {
        // RFC 4231, test case 2.
        assert_eq!(
            client_hash("Jefe", "what do ya want for nothing?").unwrap(),
            "5BDCC146BF60754E6A042426089575C75A003F089D2739839DEC58B964EC3843"
        );
    }

    #[test]
    fn compares_secrets() {
        assert!(secrets_equal(b"token", b"token"));
        assert!(!secrets_equal(b"token", b"tokem"));
        assert!(!secrets_equal(b"token", b"toke"));
    }
}
