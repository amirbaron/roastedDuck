//! The certificate authorities that HTTPS connections trust.
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::file_system;

use crate::io_error;

/// Where the systems DuckDB runs on keep them.
const USUAL_FILES: [&str; 5] = [
    // Arch, Debian and Gentoo
    "/etc/ssl/certs/ca-certificates.crt",
    // Red Hat 7
    "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
    // Red Hat 6
    "/etc/pki/tls/certs/ca-bundle.crt",
    // openSUSE
    "/etc/ssl/ca-bundle.pem",
    // Alpine and macOS
    "/etc/ssl/cert.pem",
];

/// The content of a PEM file, or nothing if this system has none of the usual ones.
pub(crate) type Bundle = Option<Arc<[u8]>>;

/// The certificate files a database has read (`HTTPFSUtil::certificate_bundles`), by the
/// value of `ca_cert_file`.
#[derive(Debug, Default)]
pub(crate) struct Certificates(Mutex<HashMap<String, Bundle>>);

impl Certificates {
    /// The bundle in `file`, or in the first of the usual files if it is empty. The database's
    /// settings have to allow the access (`HTTPFSUtil::GetCertificateBundle`).
    pub(crate) fn bundle(&self, file: &str) -> Result<Bundle> {
        let known = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(file)
            .cloned();
        if let Some(bundle) = known {
            return Ok(bundle);
        }
        let bundle = if file.is_empty() {
            usual_bundle()?
        } else {
            file_system::verify_can_access_file(file)?;
            Some(read(file)?)
        };
        let mut bundles = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        bundles.insert(file.to_owned(), bundle.clone());
        Ok(bundle)
    }
}

/// The first of the usual files. One that the settings do not allow is passed over, and only an
/// error if no other is left.
fn usual_bundle() -> Result<Bundle> {
    let mut refused = Vec::new();
    for file in USUAL_FILES {
        if file_system::verify_can_access_file(file).is_err() {
            refused.push(file);
        } else if std::path::Path::new(file).exists() {
            return read(file).map(Some);
        }
    }
    if refused.is_empty() {
        return Ok(None);
    }
    Err(Error::new(
        ErrorKind::Permission,
        format!(
            "Cannot read a CA certificate bundle: file system access is restricted by configuration. Add one of {} to \
         allowed_paths, point ca_cert_file at an allowed file, or disable server certificate verification",
            refused.join(", ")
        ),
    ))
}

/// The bundle a client that opens the file itself uses, as the SDK of Azure does: no setting
/// of the database applies.
pub(crate) fn unrestricted_bundle(file: &str) -> Result<Bundle> {
    if !file.is_empty() {
        return read(file).map(Some);
    }
    let usual = USUAL_FILES
        .iter()
        .find(|file| std::path::Path::new(file).exists());
    usual.map(|file| read(file)).transpose()
}

fn read(path: &str) -> Result<Arc<[u8]>> {
    let reason = |error: &std::io::Error| roastedduck_common::os_error_text(error);
    let mut file = std::fs::File::open(path)
        .map_err(|error| io_error(format!("Cannot open file \"{path}\": {}", reason(&error))))?;
    let mut content = Vec::new();
    file.read_to_end(&mut content)
        .map_err(|error| io_error(format!("Could not read from file \"{path}\": {}", reason(&error))))?;
    Ok(content.into())
}
