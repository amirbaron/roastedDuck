//! The key and the certificate of an HTTPS server (`SslKeyGenerator`).

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;

use openssl::asn1::Asn1Time;
use openssl::bn::BigNum;
use openssl::error::ErrorStack;
use openssl::hash::MessageDigest;
use openssl::nid::Nid;
use openssl::pkey::PKey;
use openssl::rsa::Rsa;
use openssl::x509::{X509, X509NameBuilder, X509Ref};
use roastedduck_common::{Error, ErrorKind, Result, os_error_text};

const RSA_KEY_BITS: u32 = 4096;

/// How long a generated certificate is valid, unless asked otherwise.
pub const DEFAULT_DAYS_VALID: u32 = 3650;

fn io_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Io, message.into())
}

/// Generates a key and a certificate for `localhost` that it signs itself. Clients trust such
/// a certificate by its fingerprint.
pub fn generate_key_pair(certificate_file: &Path, key_file: &Path, days_valid: u32) -> Result<()> {
    let failed = |error: ErrorStack| io_error(format!("Failed to generate a certificate: {error}"));
    let (key, certificate) = generate(days_valid).map_err(failed)?;
    write_new(key_file, &key)?;
    write_new(certificate_file, &certificate)
}

fn generate(days_valid: u32) -> Result<(Vec<u8>, Vec<u8>), ErrorStack> {
    let key = PKey::from_rsa(Rsa::generate(RSA_KEY_BITS)?)?;
    let mut name = X509NameBuilder::new()?;
    name.append_entry_by_nid(Nid::COMMONNAME, "localhost")?;
    let name = name.build();
    let mut certificate = X509::builder()?;
    let serial = BigNum::from_u32(1)?.to_asn1_integer()?;
    certificate.set_serial_number(&serial)?;
    let (not_before, not_after) = (Asn1Time::days_from_now(0)?, Asn1Time::days_from_now(days_valid)?);
    certificate.set_not_before(&not_before)?;
    certificate.set_not_after(&not_after)?;
    certificate.set_subject_name(&name)?;
    certificate.set_issuer_name(&name)?;
    certificate.set_pubkey(&key)?;
    certificate.sign(&key, MessageDigest::sha256())?;
    Ok((key.private_key_to_pem_pkcs8()?, certificate.build().to_pem()?))
}

/// Writes a file that only its owner may read. It appears complete under its name, so that
/// neither another user nor a server that starts now sees a part of it. (DuckDB writes the
/// key first and takes the permissions of others away afterwards.)
fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut partial = path.as_os_str().to_owned();
    partial.push(format!(".{}.tmp", std::process::id()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&partial).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&partial, path)
    });
    written.map_err(|error| {
        let _ = std::fs::remove_file(&partial);
        io_error(format!(
            "Failed to write \"{}\": {}",
            path.display(),
            os_error_text(&error)
        ))
    })
}

/// The SHA-256 fingerprint of a certificate, as `openssl x509 -fingerprint` prints it.
pub fn fingerprint(certificate: &X509Ref) -> Result<String> {
    let digest = certificate
        .digest(MessageDigest::sha256())
        .map_err(|_| io_error("Failed to compute certificate fingerprint"))?;
    let digits: Vec<String> = digest.iter().map(|byte| format!("{byte:02X}")).collect();
    Ok(digits.join(":"))
}

/// The fingerprint of the first certificate in a PEM file.
pub fn file_fingerprint(certificate_file: &Path) -> Result<String> {
    let path = certificate_file.display();
    let bytes = std::fs::read(certificate_file)
        .map_err(|_| io_error(format!("Failed to open certificate file {path}")))?;
    let certificate = X509::from_pem(&bytes)
        .map_err(|_| io_error(format!("Failed to read a PEM certificate from {path}")))?;
    fingerprint(&certificate)
}
