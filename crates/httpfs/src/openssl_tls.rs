//! OpenSSL transport for pinned UREQ3.5. Without a `ca_cert_file`, Apple's native trust
//! supplements the certificates of the system's files, as `CURLSSLOPT_NATIVE_CA` does.
use std::fmt;
use std::io::{self, Read, Write};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use openssl::ssl::{HandshakeError, Ssl, SslConnector, SslMethod, SslStream, SslVerifyMode, SslVersion};
#[cfg(target_vendor = "apple")]
use openssl::x509::X509StoreContextRef;
use openssl::x509::store::X509StoreBuilder;
use openssl::x509::{X509, X509VerifyResult};
use ureq::Error;
use ureq::unversioned::transport::time::{Duration, Instant};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport, TransportAdapter,
};

use crate::certificates::Certificates;
use crate::parameters::Route;

#[derive(Debug)]
pub(super) struct CertificateError {
    pub hostname: bool,
}
impl fmt::Display for CertificateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TLS certificate validation failed")
    }
}
impl std::error::Error for CertificateError {}

#[derive(Debug)]
pub(super) struct CertificateFileError;
impl fmt::Display for CertificateFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SSL certificate loading failed")
    }
}
impl std::error::Error for CertificateFileError {}

/// The server and this client did not agree on a session.
#[derive(Debug)]
pub(super) struct HandshakeFailure(String);
impl fmt::Display for HandshakeFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TLS handshake failed: {}", self.0)
    }
}
impl std::error::Error for HandshakeFailure {}

struct Context {
    connector: SslConnector,
    #[cfg(target_vendor = "apple")]
    hostname: openssl::ex_data::Index<openssl::ssl::Ssl, String>,
}

pub(super) struct TlsConnector {
    route: Route,
    certificates: Arc<Certificates>,
    context: OnceLock<Context>,
}
impl fmt::Debug for TlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenSslTlsConnector")
            .field("route", &self.route)
            .finish_non_exhaustive()
    }
}
fn error(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::Other(Box::new(error))
}
fn handshake_failure(cause: impl fmt::Display) -> Error {
    error(HandshakeFailure(cause.to_string()))
}

impl TlsConnector {
    pub(super) fn new(route: Route, certificates: Arc<Certificates>) -> Self {
        Self {
            route,
            certificates,
            context: OnceLock::new(),
        }
    }

    /// A TLS session, before its handshake, with the server `domain`.
    pub(super) fn session(&self, domain: &str) -> Result<Ssl, Error> {
        let built;
        let context = if let Some(context) = self.context.get() {
            context
        } else {
            match self.route.bundle(&self.certificates) {
                Ok(bundle) => {
                    let context = self.build(bundle.as_deref())?;
                    self.context.get_or_init(|| context)
                }
                // Only the SDKs that open the file themselves say so. A request that a redirect
                // brought here finds no server to trust, until the file can be read.
                Err(_) if self.route.opens_certificates => return Err(error(CertificateFileError)),
                Err(_) => {
                    built = self.build(None)?;
                    &built
                }
            }
        };
        let mut config = context.connector.configure().map_err(error)?;
        config.set_verify_hostname(self.route.verify);
        let ssl = config.into_ssl(domain).map_err(error)?;
        #[cfg(target_vendor = "apple")]
        let ssl = {
            let mut ssl = ssl;
            ssl.set_ex_data(context.hostname, domain.to_owned());
            ssl
        };
        Ok(ssl)
    }

    fn build(&self, bundle: Option<&[u8]>) -> Result<Context, Error> {
        let mut builder = SslConnector::builder(SslMethod::tls_client()).map_err(error)?;
        builder
            .set_min_proto_version(Some(SslVersion::TLS1_2))
            .map_err(error)?;
        // The vendored OpenSSL build path must not become a release trust path.
        let mut store = X509StoreBuilder::new().map_err(error)?;
        if self.route.verify
            && let Some(bundle) = bundle
        {
            match X509::stack_from_pem(bundle) {
                Ok(certificates) if !certificates.is_empty() => {
                    for certificate in certificates {
                        store.add_cert(certificate).map_err(error)?;
                    }
                }
                _ if self.route.httplib => {}
                _ => return Err(error(CertificateFileError)),
            }
        }
        builder.set_cert_store(store.build());
        #[cfg(target_vendor = "apple")]
        let hostname = openssl::ssl::Ssl::new_ex_index::<String>().map_err(error)?;
        if self.route.verify {
            #[cfg(target_vendor = "apple")]
            {
                // A `ca_cert_file` names all there is to trust.
                let native_roots = self.route.ca.is_empty();
                builder.set_verify_callback(SslVerifyMode::PEER, move |valid, store| {
                    valid || native_roots && native_trust(store, hostname)
                });
            }
            #[cfg(not(target_vendor = "apple"))]
            builder.set_verify(SslVerifyMode::PEER);
        } else {
            builder.set_verify(SslVerifyMode::NONE);
        }
        Ok(Context {
            connector: builder.build(),
            #[cfg(target_vendor = "apple")]
            hostname,
        })
    }
}

#[cfg(target_vendor = "apple")]
fn native_trust(
    store: &X509StoreContextRef,
    hostname: openssl::ex_data::Index<openssl::ssl::Ssl, String>,
) -> bool {
    // Only supplement missing trust anchors. Expiry, signatures, key usage and
    // hostname failures remain failures; the platform also checks the full chain.
    if !matches!(store.error().as_raw(), 2 | 18 | 19 | 20 | 21) {
        return false;
    }
    let Some(domain) = openssl::x509::X509StoreContext::ssl_idx()
        .ok()
        .and_then(|index| store.ex_data(index))
        .and_then(|ssl| ssl.ex_data(hostname))
    else {
        return false;
    };
    let Some(chain) = store.chain() else {
        return false;
    };
    let mut certs = Vec::new();
    for cert in chain {
        let Ok(der) = cert.to_der() else {
            return false;
        };
        let Ok(cert) = security_framework::certificate::SecCertificate::from_der(&der) else {
            return false;
        };
        certs.push(cert);
    }
    if certs.is_empty() {
        return false;
    }
    let policy = security_framework::policy::SecPolicy::create_ssl(
        security_framework::secure_transport::SslProtocolSide::SERVER,
        Some(domain),
    );
    let Ok(trust) = security_framework::trust::SecTrust::create_with_certificates(&certs, &[policy]) else {
        return false;
    };
    trust.evaluate_with_error().is_ok()
}

impl<In: Transport> Connector<In> for TlsConnector {
    type Out = Either<In, TlsTransport>;
    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, Error> {
        let Some(transport) = chained else {
            return Ok(None);
        };
        if !details.needs_tls() || transport.is_tls() {
            return Ok(Some(Either::A(transport)));
        }
        let authority = details
            .uri
            .authority()
            .ok_or_else(|| Error::BadUri("TLS URL has no authority".into()))?;
        let domain = authority.host().trim_start_matches('[').trim_end_matches(']');
        let ssl = self.session(domain)?;
        let mut inner = TransportAdapter::new(transport.boxed(), Arc::clone(&details.current_time));
        let mut timeout = details.timeout;
        if let (Duration::Exact(after), Instant::Exact(start), Instant::Exact(now)) =
            (timeout.after, details.now, (details.current_time)())
        {
            timeout.after = Duration::Exact(after.saturating_sub(now.saturating_duration_since(start)));
        }
        inner.set_timeout(timeout);
        let captured = Arc::new(Mutex::new(None));
        let adapter = Capture {
            inner,
            captured: Arc::clone(&captured),
        };
        let stream = match ssl.connect(adapter) {
            Ok(stream) => stream,
            Err(HandshakeError::Failure(mid) | HandshakeError::WouldBlock(mid)) => {
                if let Some(error) = captured.lock().unwrap_or_else(PoisonError::into_inner).take() {
                    return Err(match error {
                        Error::Io(cause) => handshake_failure(cause),
                        error => error,
                    });
                }
                let verify = mid.ssl().verify_result();
                if verify != X509VerifyResult::OK {
                    return Err(error(CertificateError {
                        hostname: matches!(verify.as_raw(), 62 | 64),
                    }));
                }
                return Err(handshake_failure(mid.error()));
            }
            Err(HandshakeError::SetupFailure(e)) => return Err(error(e)),
        };
        Ok(Some(Either::B(TlsTransport {
            stream,
            buffers: LazyBuffers::new(
                details.config.input_buffer_size(),
                details.config.output_buffer_size(),
            ),
        })))
    }
}

struct Capture {
    inner: TransportAdapter,
    captured: Arc<Mutex<Option<Error>>>,
}
impl Capture {
    fn capture(&self, e: io::Error) -> io::Error {
        let kind = e.kind();
        let text = e.to_string();
        match e.into_inner() {
            Some(cause) => match cause.downcast::<Error>() {
                Ok(e) => {
                    *self.captured.lock().unwrap_or_else(PoisonError::into_inner) = Some(*e);
                    io::Error::other("HTTP transport failed")
                }
                Err(cause) => io::Error::new(kind, cause),
            },
            None => io::Error::new(kind, text),
        }
    }
    fn take(&self) -> Result<(), Error> {
        self.captured
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .map_or(Ok(()), Err)
    }
}
impl Read for Capture {
    fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
        let result = self.inner.read(b);
        result.map_err(|e| self.capture(e))
    }
}
impl Write for Capture {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        let result = self.inner.write(b);
        result.map_err(|e| self.capture(e))
    }
    fn flush(&mut self) -> io::Result<()> {
        let result = self.inner.flush();
        result.map_err(|e| self.capture(e))
    }
}

pub(super) struct TlsTransport {
    stream: SslStream<Capture>,
    buffers: LazyBuffers,
}
impl fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenSslTlsTransport").finish_non_exhaustive()
    }
}
impl Transport for TlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }
    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        self.stream.get_mut().inner.set_timeout(timeout);
        let result = self.stream.write_all(&self.buffers.output()[..amount]);
        self.stream.get_ref().take()?;
        result.map_err(Error::Io)
    }
    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        self.stream.get_mut().inner.set_timeout(timeout);
        let result = self.stream.read(self.buffers.input_append_buf());
        self.stream.get_ref().take()?;
        let amount = result.map_err(Error::Io)?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }
    fn is_open(&mut self) -> bool {
        self.stream.get_mut().inner.get_mut().is_open()
    }
    fn is_tls(&self) -> bool {
        true
    }
}
